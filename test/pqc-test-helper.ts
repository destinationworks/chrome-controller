import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { sendIpcRequest } from '../src/ipc-client.ts';
import {
  CURRENT_PROTOCOL_VERSION,
  ensureProvisionedPqcStore,
  HybridSigningKeypair,
  loadPqcServerConfig,
  PqcIpcClientSession,
  PqcIpcServerSession,
  type PqcServerConfig,
} from '../src/pqc-ipc.ts';

export interface TestPqcEnv {
  pqcDir: string;
  cleanup: () => void;
}

function writePrivateJson(filePath: string, value: unknown): void {
  fs.writeFileSync(filePath, JSON.stringify(value) + '\n', { mode: 0o600 });
}

/**
 * Provisions an isolated temporary CNSA 2.0 PQC directory so tests never read
 * or mutate `~/.chrome-controller/pqc`.
 */
export function createTestPqcEnv(
  prefix = 'cc-pqc-test-',
  options: { withManifest?: boolean } = {},
): TestPqcEnv {
  const pqcDir = fs.mkdtempSync(path.join(os.tmpdir(), prefix));
  fs.chmodSync(pqcDir, 0o700);
  if (options.withManifest !== false) {
    ensureProvisionedPqcStore(pqcDir);
  } else {
    const serverKp = HybridSigningKeypair.generate();
    const clientKp = HybridSigningKeypair.generate();
    try {
      writePrivateJson(path.join(pqcDir, 'server-auth-key.json'), serverKp.exportSeedBundle());
      writePrivateJson(path.join(pqcDir, 'server-auth-vk.json'), serverKp.verifyingKey());
      writePrivateJson(path.join(pqcDir, 'client-auth-key.json'), clientKp.exportSeedBundle());
      writePrivateJson(path.join(pqcDir, 'policy-floor.json'), {
        min_protocol_version: CURRENT_PROTOCOL_VERSION,
        min_policy_seq: 1,
        ipc_policy: 'cnsa2_strict',
      });
    } finally {
      serverKp.destroy();
      clientKp.destroy();
    }
  }
  return {
    pqcDir,
    cleanup: () => {
      fs.rmSync(pqcDir, { recursive: true, force: true });
    },
  };
}

/**
 * Warms `@noble/post-quantum` JIT tables once per test suite using `pqcDir`,
 * preventing cold-start JIT overhead from tripping tight sub-second timeout tests.
 */
export function warmupTestPqc(pqcDir: string): void {
  const cfg = loadPqcServerConfig(pqcDir, false);
  const client = new PqcIpcClientSession({
    policy: 'cnsa2_strict',
    floor: cfg.floor,
    minPolicySeq: 1,
    pinnedPeerAuthVk: cfg.serverAuthKp!.verifyingKey(),
    pinnedRootVk: cfg.rootVk,
    clientAuthKp: HybridSigningKeypair.generate(),
    floorFilePath: null,
  });
  const server = new PqcIpcServerSession(
    cfg.serverAuthKp!,
    cfg.floor,
    cfg.pinnedClientVks,
    cfg.policyManifest,
  );
  try {
    const ch = client.startHandshake();
    const sh = server.handleHandshakeObject(ch);
    const fin = client.processServerHello(sh);
    server.handleHandshakeObject(fin);
    const enc = client.encryptOutgoingObject({ action: 'warmup' });
    server.decryptIncomingFrame(enc);
  } finally {
    client.destroy();
    server.destroy();
    cfg.serverAuthKp?.destroy();
  }
}

export async function pqcIpcRequest(
  socketPath: string,
  payload: Record<string, unknown>,
  pqcDir?: string,
  timeoutMs = 15000,
): Promise<Record<string, unknown>> {
  const prev = process.env.CHROME_CONTROLLER_PQC_DIR;
  if (pqcDir !== undefined) process.env.CHROME_CONTROLLER_PQC_DIR = pqcDir;
  try {
    return (await sendIpcRequest(socketPath, payload, timeoutMs)) as Record<string, unknown>;
  } finally {
    if (pqcDir !== undefined) {
      if (prev === undefined) delete process.env.CHROME_CONTROLLER_PQC_DIR;
      else process.env.CHROME_CONTROLLER_PQC_DIR = prev;
    }
  }
}

export interface PqcFakeResponder {
  sendEncrypted: (payload: Record<string, unknown>) => void;
  rawEncode: (payload: Record<string, unknown>) => Buffer;
}

/**
 * Attaches a `Cnsa2Strict` handshake + encrypted JSON line reader to a fake server socket.
 */
export function attachPqcFakeServer(
  client: net.Socket,
  serverCfg: PqcServerConfig,
  onRequest: (request: Record<string, unknown>, responder: PqcFakeResponder) => void,
): void {
  const session = new PqcIpcServerSession(
    serverCfg.serverAuthKp!,
    serverCfg.floor,
    serverCfg.pinnedClientVks,
    serverCfg.policyManifest,
  );
  const responder: PqcFakeResponder = {
    sendEncrypted: (payload) => {
      if (!client.destroyed && client.writable) {
        client.write(session.encryptOutgoingFrameLine(payload));
      }
    },
    rawEncode: (payload) => session.encryptOutgoingFrameLine(payload),
  };

  client.once('close', () => session.destroy());
  let chunks: string[] = [];
  client.setEncoding('utf8');
  client.on('data', (chunk: string) => {
    let offset = 0;
    while (true) {
      const newline = chunk.indexOf('\n', offset);
      if (newline < 0) {
        if (offset < chunk.length) chunks.push(offset === 0 ? chunk : chunk.slice(offset));
        return;
      }
      chunks.push(chunk.slice(offset, newline));
      const line = chunks.join('');
      chunks = [];
      offset = newline + 1;
      if (!line.trim()) continue;
      let parsed: unknown;
      try {
        parsed = JSON.parse(line);
      } catch {
        client.destroy();
        return;
      }
      if (!session.isAuthenticated) {
        try {
          const reply = session.handleHandshakeObject(parsed);
          if (reply && !client.destroyed && client.writable) {
            client.write(JSON.stringify(reply) + '\n');
          }
        } catch {
          client.destroy();
          return;
        }
        continue;
      }
      try {
        const decrypted = session.decryptIncomingFrame(parsed);
        onRequest(decrypted, responder);
      } catch {
        client.destroy();
        return;
      }
    }
  });
}
