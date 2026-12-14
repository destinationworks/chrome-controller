/**
 * Client side of the Native Messaging IPC socket. Every transport failure is
 * an IpcError whose `kind` says whether the request could have reached the
 * host, because that decides whether a caller may replay it over the HTTP
 * relay. Used by the Pi extension (index.ts) and the MCP server (mcp.ts).
 */

import fs from 'node:fs';
import net from 'node:net';
import {
  loadPqcClientConfig,
  PqcError,
  PqcIpcClientSession,
  type PqcClientConfig,
} from './pqc-ipc.js';

/**
 * Why an IPC round-trip failed. Only `unavailable` means the request never
 * reached the host; every other kind means the host received it, so the
 * command may already have run in Chrome and must not be replayed elsewhere.
 * - `unavailable`: the connection could not be opened (ENOENT, ECONNREFUSED, ...).
 * - `timeout`: the host missed its own deadline for the request. Clients wait
 *   past that deadline (see chrome-wait.ts), and a host waiting on a slow
 *   Chrome answers with its own timeout first, so this points to a wedged host.
 * - `protocol`: the connection closed, reset, or returned garbage before a
 *   complete answer.
 * A host answer of `{ success: false }` is not a failure here: it is the
 * command's real result and is resolved like any other answer.
 */
export type IpcFailureKind = 'unavailable' | 'timeout' | 'protocol';

export class IpcError extends Error {
  readonly kind: IpcFailureKind;

  constructor(kind: IpcFailureKind, message: string) {
    super(message);
    this.name = 'IpcError';
    this.kind = kind;
  }
}

/** One newline-terminated JSON answer from the host. */
export type IpcResponse = {
  success?: boolean;
  result?: unknown;
  error?: string;
  [key: string]: unknown;
};

/** setTimeout clamps anything outside this range to ~1ms. */
const MAX_TIMEOUT_MS = 2 ** 31 - 1;

export function assertValidIpcTimeout(timeoutMs: number): void {
  if (!Number.isInteger(timeoutMs) || timeoutMs < 1 || timeoutMs > MAX_TIMEOUT_MS) {
    throw new RangeError(`IPC timeout must be an integer between 1 and ${MAX_TIMEOUT_MS} ms, got ${timeoutMs}`);
  }
}

/**
 * Sends one request line and resolves with the host's first answer line,
 * whatever its `success` value. Rejects with IpcError, or with the signal's
 * reason when `signal` aborts (before connecting, the request is never sent).
 */
export function sendIpcRequest(
  socketPath: string,
  payload: Record<string, unknown>,
  timeoutMs: number,
  signal?: AbortSignal,
): Promise<IpcResponse> {
  assertValidIpcTimeout(timeoutMs);
  signal?.throwIfAborted();
  // Serialize before connecting so a bad payload rejects instead of throwing
  // from inside the connect callback.
  const serializedPayload = JSON.stringify(payload);
  const pqcCfg: PqcClientConfig = loadPqcClientConfig();

  if (process.platform !== 'win32') {
    try {
      const stats = fs.lstatSync(socketPath);
      if (stats.isSymbolicLink()) {
        pqcCfg.clientAuthKp?.destroy();
        return Promise.reject(
          new IpcError('protocol', `refused symlinked IPC socket at ${socketPath}`),
        );
      }
      if (typeof process.getuid === 'function' && stats.uid !== process.getuid()) {
        pqcCfg.clientAuthKp?.destroy();
        return Promise.reject(
          new IpcError('protocol', `refused IPC socket owned by another user at ${socketPath}`),
        );
      }
    } catch (err) {
      if ((err as NodeJS.ErrnoException).code !== 'ENOENT') {
        pqcCfg.clientAuthKp?.destroy();
        return Promise.reject(new IpcError('unavailable', (err as Error).message));
      }
    }
  }

  return new Promise((resolve, reject) => {
    let connected = false;
    let settled = false;
    let session: PqcIpcClientSession | null = null;
    const settle = (outcome: () => void) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      signal?.removeEventListener('abort', onAbort);
      session?.destroy();
      session = null;
      pqcCfg.clientAuthKp?.destroy();
      outcome();
    };
    const fail = (error: Error) => settle(() => {
      client.destroy();
      reject(error);
    });
    const onAbort = () => fail(signal!.reason as Error);

    // `{ path }` rather than a bare string: net.connect treats a numeric
    // string as a TCP port.
    const client = net.connect({ path: socketPath }, () => {
      connected = true;
      if (pqcCfg.policy === 'compatibility_local_unix') {
        client.write(serializedPayload + '\n');
        return;
      }
      try {
        session = new PqcIpcClientSession(pqcCfg);
        const clientHello = session.startHandshake();
        client.write(JSON.stringify(clientHello) + '\n');
      } catch (err) {
        fail(
          err instanceof PqcError
            ? new IpcError('protocol', `CNSA 2.0 handshake initialization failed (${err.message})`)
            : new IpcError('protocol', `IPC client initialization failed (${(err as Error).message})`),
        );
      }
    });
    // Decode as a stream: a multi-byte character split across two reads
    // would otherwise be turned into replacement characters.
    client.setEncoding('utf8');
    signal?.addEventListener('abort', onAbort, { once: true });

    const timer = setTimeout(() => fail(new IpcError('timeout', `did not answer within ${timeoutMs}ms`)), timeoutMs);

    // Look for the newline only in each new chunk: rescanning the whole
    // buffer is quadratic, and a multi-megabyte answer (video frames) would
    // then take long enough to be reported as a wedged host.
    let chunks: string[] = [];
    const handleLine = (line: string) => {
      let parsed: unknown;
      try {
        parsed = JSON.parse(line);
      } catch {
        fail(new IpcError('protocol', 'returned an unparseable response'));
        return;
      }
      if (parsed === null || typeof parsed !== 'object' || Array.isArray(parsed)) {
        fail(new IpcError('protocol', 'returned a malformed response that is not a JSON object'));
        return;
      }
      if (!session) {
        settle(() => {
          client.end();
          resolve(parsed as IpcResponse);
        });
        return;
      }
      if (!session.isAuthenticated) {
        try {
          const finish = session.processServerHello(parsed);
          client.write(JSON.stringify(finish) + '\n');
          client.write(session.encryptOutgoingFrameLine(payload));
        } catch (err) {
          fail(
            new IpcError(
              'protocol',
              err instanceof PqcError
                ? err.message
                : `CNSA 2.0 handshake failed (${(err as Error).message})`,
            ),
          );
        }
        return;
      }
      try {
        const decrypted = session.decryptIncomingFrame(parsed);
        settle(() => {
          client.end();
          resolve(decrypted as IpcResponse);
        });
      } catch (err) {
        fail(
          new IpcError(
            'protocol',
            err instanceof PqcError
              ? err.message
              : `CNSA 2.0 frame decryption failed (${(err as Error).message})`,
          ),
        );
      }
    };

    client.on('data', (chunk: string) => {
      let offset = 0;
      while (!settled) {
        const newline = chunk.indexOf('\n', offset);
        if (newline < 0) {
          if (offset < chunk.length) chunks.push(offset === 0 ? chunk : chunk.slice(offset));
          return;
        }
        chunks.push(chunk.slice(offset, newline));
        const line = chunks.join('');
        chunks = [];
        offset = newline + 1;
        handleLine(line);
      }
    });

    client.on('error', (err) => {
      if (connected) fail(new IpcError('protocol', `connection failed after the request was sent (${err.message})`));
      else fail(new IpcError('unavailable', err.message));
    });

    // Without this, a host that exits mid-request leaves the client waiting
    // out the full timeout and then blaming a wedge.
    client.on('close', () => fail(new IpcError('protocol', 'closed the connection without answering')));
  });
}

/**
 * Turns a raw IPC failure into the message an operator or agent acts on.
 * `relayHint` names the settings that enable relay fallback for the caller.
 */
export function describeIpcFailure(error: IpcError, socketPath: string, relayHint: string): IpcError {
  const notRetried = 'The command may still have run in Chrome, so it was not retried.';
  switch (error.kind) {
    case 'unavailable':
      return new IpcError('unavailable',
        `NATIVE_IPC_UNAVAILABLE: Native Messaging IPC at ${socketPath} is unavailable (${error.message}). ` +
        `Zero-ports Native Messaging is the primary protocol. Fallback to network relay requires explicit activation (${relayHint}).`);
    case 'timeout':
      return new IpcError('timeout',
        `NATIVE_IPC_TIMEOUT: Native host at ${socketPath} accepted the request but ${error.message}. ` +
        `A healthy host answers a slow Chrome with its own timeout before this, so the host is probably wedged. ` +
        `Run \`npm run watchdog\` to confirm: it probes with hostPing, which the host answers locally without Chrome. ${notRetried}`);
    case 'protocol':
      return new IpcError('protocol',
        `NATIVE_IPC_PROTOCOL_ERROR: Native host at ${socketPath} ${error.message}. ` +
        `Run \`npm run watchdog\` to check whether the host is still alive. ${notRetried}`);
  }
}
