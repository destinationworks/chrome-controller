import net from 'node:net';
import fs from 'node:fs';
import path from 'node:path';
import os from 'node:os';
import { randomBytes } from 'node:crypto';
import {
  buildGuardedExtractionExpression,
  buildGuardedInjectionExpression,
} from './secure-extraction.js';
import { normalizeInstanceName, readDiscovery } from './discovery.js';
import {
  chromeWaitMs,
  HOST_LOCAL_WAIT_MS,
  PEER_FORWARD_MARGIN_MS,
  peerForwardTimeoutMs,
  PROFILE_PROBE_WAIT_MS,
  routedRequestBudgetMs,
  ROUTING_COLLISION_GRACE_MS,
  ROUTING_PROBE_WAIT_MS,
} from './chrome-wait.js';
import { ALLOWED_BATCH_ACTIONS, BATCH_CDP_METHODS } from './batch-constants.js';
import { getSocketPath, SOCKET_PATH } from './socket-path.js';
import {
  loadPqcClientConfig,
  loadPqcServerConfig,
  PqcIpcClientSession,
  PqcIpcServerSession,
  type PqcClientConfig,
  type PqcServerConfig,
} from './pqc-ipc.js';

export { getSocketPath, SOCKET_PATH };

export function ensureSocketDir(socketPath: string): void {
  if (process.platform !== 'win32') {
    const dir = path.dirname(socketPath);
    fs.mkdirSync(dir, { recursive: true, mode: 0o700 });
    const stats = fs.lstatSync(dir);
    if (stats.isSymbolicLink() || !stats.isDirectory()) {
      throw new Error(`Native Host socket directory must be a real directory: ${dir}`);
    }
    if (typeof process.getuid === 'function' && stats.uid !== process.getuid()) {
      throw new Error(`Native Host socket directory is not owned by the current user: ${dir}`);
    }
    fs.chmodSync(dir, 0o700);
  }
}

export function pidFilePathForSocket(socketPath: string): string {
  if (process.platform === 'win32') {
    return path.join(os.homedir(), '.chrome-controller', 'run', 'chrome-controller.pid');
  }
  return path.join(path.dirname(socketPath), 'chrome-controller.pid');
}

export function readHostPid(socketPath: string): number | null {
  try {
    const raw = fs.readFileSync(pidFilePathForSocket(socketPath), 'utf8').trim();
    const pid = Number(raw);
    return Number.isSafeInteger(pid) && pid > 0 ? pid : null;
  } catch {
    return null;
  }
}

interface SocketIdentity {
  dev: number;
  ino: number;
}

function removeSocketIfOwned(socketPath: string, identity: SocketIdentity): void {
  if (process.platform === 'win32') return;
  try {
    const stats = fs.lstatSync(socketPath);
    if (stats.isSymbolicLink() || (!stats.isSocket() && !stats.isFile())) return;
    if (stats.dev !== identity.dev || stats.ino !== identity.ino) return;
    fs.unlinkSync(socketPath);
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code !== 'ENOENT') {
      console.error(`Error cleaning up owned socket ${socketPath}:`, error);
    }
  }
}

async function prepareSocketPath(socketPath: string): Promise<'bind' | 'join'> {
  if (process.platform === 'win32') return 'bind';
  let initialStats: fs.Stats;
  try {
    initialStats = fs.lstatSync(socketPath);
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === 'ENOENT') return 'bind';
    throw error;
  }
  if (initialStats.isSymbolicLink() || !initialStats.isSocket()) {
    throw new Error(`Refusing to replace unexpected Native Host socket path: ${socketPath}`);
  }
  if (typeof process.getuid === 'function' && initialStats.uid !== process.getuid()) {
    throw new Error(`Native Host socket is not owned by the current user: ${socketPath}`);
  }

  return new Promise<'bind' | 'join'>((resolve, reject) => {
    const probe = net.connect({ path: socketPath });
    const timeout = setTimeout(() => {
      probe.destroy();
      reject(new Error(`Native Host socket state is indeterminate: ${socketPath}`));
    }, 500);
    probe.once('connect', () => {
      clearTimeout(timeout);
      probe.destroy();
      resolve('join');
    });
    probe.once('error', (error: NodeJS.ErrnoException) => {
      clearTimeout(timeout);
      probe.destroy();
      if (error.code !== 'ECONNREFUSED' && error.code !== 'ENOENT') {
        reject(error);
        return;
      }
      try {
        const currentStats = fs.lstatSync(socketPath);
        if (currentStats.dev !== initialStats.dev || currentStats.ino !== initialStats.ino) {
          throw new Error(`Native Host socket changed during stale-path validation: ${socketPath}`);
        }
        fs.unlinkSync(socketPath);
      } catch (unlinkError) {
        if ((unlinkError as NodeJS.ErrnoException).code !== 'ENOENT') {
          reject(unlinkError as Error);
          return;
        }
      }
      resolve('bind');
    });
  });
}

export function cleanupStaleSocket(socketPath: string): void {
  if (process.platform !== 'win32') {
    try {
      const stats = fs.lstatSync(socketPath);
      if (stats.isSocket() || stats.isFile()) {
        if (typeof process.getuid === 'function' && stats.uid !== process.getuid()) {
          console.error(`Socket at ${socketPath} is owned by UID ${stats.uid}, not current UID ${process.getuid()}`);
          return;
        }
        fs.unlinkSync(socketPath);
      }
    } catch (err: unknown) {
      if ((err as NodeJS.ErrnoException).code !== 'ENOENT') {
        console.error(`Error cleaning up stale socket ${socketPath}:`, err);
      }
    }
  }
}

export interface NativeMessage {
  id?: number;
  action?: string;
  [key: string]: unknown;
}

const REDACTED_SECRET = '[SECURE_CLIPBOARD_REDACTED]';
const MIN_DERIVED_SECRET_LENGTH = 4;
const MAX_SENSITIVE_GUARDS = 64;
const MAX_SENSITIVE_VALUE_BYTES = 1024 * 1024;
const MAX_GUARD_TTL_SECONDS = 24 * 60 * 60;
const MAX_NATIVE_MESSAGE_BYTES = 64 * 1024 * 1024; // Chrome's 64MB Native Messaging frame limit

interface SensitiveOutputGuard {
  value: string;
  patterns: string[];
  replacement: string;
  expiresAt: number;
}

function sensitivePatterns(value: string): string[] {
  const patterns = [value, JSON.stringify(value)];
  const bytes = Buffer.from(value, 'utf8');
  if (bytes.length >= MIN_DERIVED_SECRET_LENGTH) {
    const standardBase64 = bytes.toString('base64');
    const urlSafeBase64 = standardBase64.replace(/\+/g, '-').replace(/\//g, '_');
    const hex = bytes.toString('hex');
    const percentEncoded = Array.from(bytes, (byte) =>
      /[A-Za-z0-9._~-]/.test(String.fromCharCode(byte))
        ? String.fromCharCode(byte)
        : `%${byte.toString(16).padStart(2, '0').toUpperCase()}`
    ).join('');
    const percentEncodedLower = percentEncoded.replace(/%[0-9A-F]{2}/g, (token) => token.toLowerCase());
    const wrap = (encoded: string, width: number, separator: string): string =>
      encoded.match(new RegExp(`.{1,${width}}`, 'g'))?.join(separator) || encoded;
    patterns.push(
      standardBase64,
      standardBase64.replace(/=+$/, ''),
      urlSafeBase64,
      urlSafeBase64.replace(/=+$/, ''),
      hex,
      hex.toUpperCase(),
      percentEncoded,
      percentEncodedLower,
      Array.from(value).reverse().join(''),
    );
    for (const encoded of [
      standardBase64,
      standardBase64.replace(/=+$/, ''),
      urlSafeBase64,
      urlSafeBase64.replace(/=+$/, ''),
    ]) {
      for (const width of [64, 76, 80]) {
        patterns.push(wrap(encoded, width, '\n'), wrap(encoded, width, '\r\n'));
      }
    }
  }
  return [...new Set(patterns)].sort((a, b) => b.length - a.length || a.localeCompare(b));
}

function safeReplacement(patterns: readonly string[]): string {
  if (!patterns.some((pattern) => REDACTED_SECRET.includes(pattern))) return REDACTED_SECRET;
  for (let codePoint = 0xe000; codePoint <= 0xf8ff; codePoint += 1) {
    const candidate = String.fromCodePoint(codePoint).repeat(3);
    if (!patterns.some((pattern) => candidate.includes(pattern) || pattern.includes(candidate))) return candidate;
  }
  return '\ufffd\ufffd\ufffd';
}

function redactString(value: string, patterns: readonly string[], replacement: string): string {
  let output = value;
  for (const pattern of patterns) {
    if (pattern && output.includes(pattern)) output = output.split(pattern).join(replacement);
  }
  return output;
}

/** Recursively sanitize browser/controller JSON before it crosses the local IPC boundary. */
export function redactSensitiveOutput(
  value: unknown,
  patterns: readonly string[],
  replacement = safeReplacement(patterns),
): unknown {
  if (typeof value === 'string') return redactString(value, patterns, replacement);
  if (typeof value === 'number' && patterns.includes(String(value))) return replacement;
  if (Array.isArray(value)) return value.map((item) => redactSensitiveOutput(item, patterns, replacement));
  if (value && typeof value === 'object') {
    const sanitized: Record<string, unknown> = Object.create(null) as Record<string, unknown>;
    for (const [key, item] of Object.entries(value)) {
      sanitized[redactString(key, patterns, replacement)] = redactSensitiveOutput(item, patterns, replacement);
    }
    return sanitized;
  }
  return value;
}

function stripInternalSensitiveParams(params: Record<string, unknown>): Record<string, unknown> {
  const sanitized = { ...params };
  delete sanitized.sensitive;
  delete sanitized.guardValue;
  delete sanitized.guardTtlSeconds;
  return sanitized;
}

const MAX_LINE_BYTES = 10 * 1024 * 1024; // 10MB line buffer cap
const PROFILE_ID_PATTERN = /^[A-Za-z0-9._-]{1,64}$/;

export type HostRole = 'starting' | 'leader' | 'peer' | 'closed';

export interface ProfileInfo {
  profileId: string;
  role: 'leader' | 'peer';
  pid: number;
  extensionId: string | null;
  startedAt: number;
}

interface PendingPeerRequest {
  resolve: (value: unknown) => void;
  reject: (error: Error) => void;
  timer: NodeJS.Timeout;
}

interface PeerConnection {
  connId: number;
  profileId: string;
  pid: number;
  extensionId: string | null;
  startedAt: number;
  socket: net.Socket;
  pqcSession: PqcIpcServerSession | null;
  pending: Map<number, PendingPeerRequest>;
}

function writeIpcJson(
  socket: net.Socket,
  session: PqcIpcServerSession | PqcIpcClientSession | null,
  payload: Record<string, unknown>,
): void {
  if (socket.destroyed || !socket.writable) return;
  if (session) {
    socket.write(session.encryptOutgoingFrameLine(payload));
  } else {
    socket.write(JSON.stringify(payload) + '\n');
  }
}

type TargetRef =
  | { kind: 'local'; profileId: string }
  | { kind: 'peer'; profileId: string; peer: PeerConnection };

/** One profile's answer to "is this tab yours?". */
interface TabProbe {
  exists: boolean;
  indeterminate?: boolean;
  reason?: string;
}

function isTabProbe(value: unknown): value is TabProbe {
  return isPlainRecord(value) &&
    typeof value.exists === 'boolean' &&
    (value.indeterminate === undefined || typeof value.indeterminate === 'boolean') &&
    (value.reason === undefined || typeof value.reason === 'string');
}

/**
 * Leader-to-peer request, never sent to Chrome or accepted from an IPC client:
 * the peer answers "is this tab yours?" for a guarded action, falling back to
 * metadata-only admission when its own output lock refuses hasTab.
 */
const GUARDED_OWNERSHIP_PROBE = '__probeGuardedTarget';

// The extension's and the host's refusals of non-sensitive output while a
// protected tab or a guarded action holds the lock (browserOutputLock).
const OUTPUT_LOCK_PATTERN = /^Browser output is locked/;

// Chrome requests whose answers carry only ids, flags and counts, never page
// data, so one that lands during a guarded action cannot carry its secret.
// Routing abandons slow ones of these; they must not hold guarded actions off.
const METADATA_ONLY_ACTIONS = new Set(['hasTab', 'getProfileSummary', 'preflightSecretTarget']);

function createTargetScore(summary: Record<string, unknown>): number {
  if (summary.hasFocusedWindow === true) return 3;
  if (Number(summary.windowCount) > 0) return 2;
  if (Number(summary.tabCount) > 0) return 1;
  return 0;
}

/**
 * Collects routing probes run in parallel. Settles when every probe has
 * answered, or `graceMs` after the first answer `isDecisive` accepts; a probe
 * still running then reads as undefined. With no `isDecisive` it waits for all.
 * Each probe bounds itself with its own timeout.
 */
function settleRoutingProbes<T>(
  probes: Array<Promise<T>>,
  isDecisive: ((value: T) => boolean) | null,
  graceMs: number,
): Promise<Array<T | undefined>> {
  const results: Array<T | undefined> = new Array(probes.length).fill(undefined);
  if (probes.length === 0) return Promise.resolve(results);
  return new Promise((resolve) => {
    let pending = probes.length;
    let graceTimer: NodeJS.Timeout | null = null;
    let settled = false;
    const finish = () => {
      if (settled) return;
      settled = true;
      if (graceTimer) clearTimeout(graceTimer);
      resolve(results.slice());
    };
    const record = (index: number, value: T | undefined) => {
      if (settled) return;
      results[index] = value;
      pending -= 1;
      if (pending === 0) {
        finish();
      } else if (isDecisive && !graceTimer && value !== undefined && isDecisive(value)) {
        graceTimer = setTimeout(finish, graceMs);
      }
    };
    probes.forEach((probe, index) => {
      probe.then((value) => record(index, value), () => record(index, undefined));
    });
  });
}

function extractExtensionIdFromArgv(argv: readonly string[] = process.argv): string | null {
  for (const arg of argv) {
    const match = /^chrome-extension:\/\/([a-p]{32})\/?$/i.exec(arg);
    if (match) return match[1].toLowerCase();
  }
  return null;
}

function isPlainRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
}

function attachLineReader(
  socket: net.Socket,
  onObject: (parsed: Record<string, unknown>) => void,
  onInvalidJson?: () => void,
): void {
  // Incomplete tail of the current line, held as unmerged chunks. Kernel
  // reads arrive in ~8KB pieces, so concatenating the accumulated buffer on
  // every chunk copied O(n^2) bytes: feeding a 10MB line copied ~6.4GB and
  // blocked the event loop for seconds -- itself a wedge, reachable by any
  // local process that can open the socket. Chunks are joined once, when
  // the line is complete.
  let pending: Buffer[] = [];
  let pendingLen = 0;

  const resetPending = () => { pending = []; pendingLen = 0; };

  socket.on('data', (chunk) => {
    const chunkBuffer = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk);
    const lines: Buffer[] = [];
    let offset = 0;
    let newlineIndex: number;

    while ((newlineIndex = chunkBuffer.indexOf(0x0a, offset)) >= 0) {
      const segment = chunkBuffer.subarray(offset, newlineIndex);
      if (pendingLen + segment.length > MAX_LINE_BYTES) {
        resetPending();
        socket.destroy(new Error('IPC line exceeds maximum size limit (10MB)'));
        return;
      }
      lines.push(pendingLen === 0 ? segment : Buffer.concat([...pending, segment]));
      resetPending();
      offset = newlineIndex + 1;
    }

    const tail = chunkBuffer.subarray(offset);
    if (pendingLen + tail.length > MAX_LINE_BYTES) {
      resetPending();
      socket.destroy(new Error('IPC line exceeds maximum size limit (10MB)'));
      return;
    }
    if (tail.length > 0) {
      pending.push(tail);
      pendingLen += tail.length;
    }

    for (const lineBytes of lines) {
      const line = lineBytes.toString('utf8');
      if (!line.trim()) continue;
      let parsed: unknown;
      try {
        parsed = JSON.parse(line);
      } catch {
        onInvalidJson?.();
        continue;
      }
      if (!isPlainRecord(parsed)) {
        onInvalidJson?.();
        continue;
      }
      onObject(parsed);
    }
  });
}

function batchItemsOf(action: string, params: Record<string, unknown>): unknown[] | undefined {
  const hasActions = params.actions !== undefined;
  const hasCommands = params.commands !== undefined;
  if (action !== 'batch') {
    if (hasActions || hasCommands) throw new Error('Only a batch can carry actions or commands');
    return undefined;
  }
  if (!hasActions && !hasCommands) {
    throw new Error('Batch payload must include an actions array');
  }
  if (hasActions && hasCommands) {
    throw new Error('Batch payload must use either actions or commands, not both');
  }
  const items = hasActions ? params.actions : params.commands;
  if (!Array.isArray(items)) {
    throw new Error('Batch payload must include an actions array');
  }
  return items;
}

function annotateTabResult(action: string, result: unknown, profileId: string): unknown {
  if (action === 'queryTabs') {
    if (!Array.isArray(result)) return result;
    return result.map((item) =>
      isPlainRecord(item) ? { ...item, profileId: item.profileId ?? profileId } : item,
    );
  }
  if (action === 'createTab' || action === 'createWindow') {
    if (isPlainRecord(result) && Array.isArray(result.tabs)) {
      return {
        ...result,
        profileId: result.profileId ?? profileId,
        tabs: result.tabs.map((tab) =>
          isPlainRecord(tab) ? { ...tab, profileId: tab.profileId ?? profileId } : tab,
        ),
      };
    }
    if (isPlainRecord(result) && (typeof result.id === 'number' || typeof result.tabId === 'number')) {
      return { ...result, profileId: result.profileId ?? profileId };
    }
  }
  return result;
}

function stripProfileRoutingParam(params: Record<string, unknown>): Record<string, unknown> {
  if (params.profileId === undefined) return params;
  const cleaned = { ...params };
  delete cleaned.profileId;
  return cleaned;
}

function extractTabId(params: Record<string, unknown>): number | null {
  const raw = params.tabId ?? params.targetTabId;
  if (raw === undefined) return null;
  const parsed = Number(raw);
  return Number.isSafeInteger(parsed) && parsed > 0 ? parsed : -1;
}

const TAB_TARGETED_ACTIONS = new Set([
  'selectTab',
  'releaseTab',
  'removeTab',
  'updateTab',
  'executeScript',
  'clickSelector',
  'fillSelector',
  'selectOption',
  'snapshotElements',
  'getPageErrors',
  'attachDebugger',
  'ensureDebugger',
  'detachDebugger',
  'sendCommand',
  'visualizeAction',
  'captureScreenshot',
  'screenshot',
  'captureVideo',
  'evaluateOnPage',
  'getConsoleLogs',
  'extractSecretGuarded',
  'injectSecretGuarded',
  'hasTab',
]);

export class NativeMessagingHost {
  private buffer: Buffer = Buffer.alloc(0);
  private stdinChunks: Buffer[] = [];
  private stdinChunkBytes = 0;
  private expectedLength: number | null = null;
  private pendingRequests = new Map<number, { action: string; resolve: (val: unknown) => void; reject: (err: Error) => void }>();
  private requestIdCounter = 1;
  private ipcServer: net.Server | null = null;
  private rejectIpcStartup: ((error: Error) => void) | null = null;
  private isConnectedToChrome = false;
  private socketPath: string;
  private ipcSocketIdentity: SocketIdentity | null = null;
  private sensitiveOutputGuards: SensitiveOutputGuard[] = [];
  private sensitiveExtractionInProgress = false;
  private browserOutputQuarantined = false;
  private closed = false;
  private pidFileWritten = false;
  private lastChromeMessageAt: number | null = null;
  private role: HostRole = 'starting';
  private profileId: string = `host-${process.pid}-${randomBytes(4).toString('hex')}`;
  private extensionId: string | null = extractExtensionIdFromArgv();
  private peers = new Map<number, PeerConnection>();
  private peerConnIdCounter = 1;
  private peerRequestIdCounter = 1;
  private leaderSocket: net.Socket | null = null;
  private leaderPqcSession: PqcIpcClientSession | null = null;
  private leaderPqcClientCfg: PqcClientConfig | null = null;
  private connectingLeaderSocket: net.Socket | null = null;
  private handshakeTimer: NodeJS.Timeout | null = null;
  private reconnectTimer: NodeJS.Timeout | null = null;
  private reconnectAttempt = 0;
  private readonly pqcDir?: string;
  private readonly autoProvisionPqc: boolean;
  private pqcServerConfig: PqcServerConfig | null = null;
  public readonly startedAt = Date.now();
  public readonly ready: Promise<void>;

  constructor(customSocketPath?: string, options?: { pqcDir?: string }) {
    this.socketPath = customSocketPath || getSocketPath();
    this.pqcDir = options?.pqcDir;
    this.autoProvisionPqc =
      customSocketPath === undefined &&
      !process.env.CHROME_CONTROLLER_SOCKET &&
      !process.env.CHROME_CONTROLLER_PQC_DIR &&
      !options?.pqcDir;
    this.setupStdio();
    this.ready = this.setupIpcOrJoinLeader();
  }

  private setupStdio() {
    process.stdin.on('data', (chunk: Buffer) => {
      const buf = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk);
      if (buf.length > 0) {
        this.stdinChunks.push(buf);
        this.stdinChunkBytes += buf.length;
      }
      this.processBuffer();
    });

    process.stdin.on('end', () => {
      console.error('Chrome Native Messaging stdin closed');
      this.close();
    });

    process.stdin.on('error', (err) => {
      console.error('Chrome Native Messaging stdin error:', err);
    });

    if (typeof process.stdin.unref === 'function') {
      process.stdin.unref();
    }

    // Mark active connection when process is launched by Chrome
    this.isConnectedToChrome = true;
  }

  private flushStdinChunks(): void {
    if (this.stdinChunks.length === 0) return;
    this.buffer = this.buffer.length === 0
      ? Buffer.concat(this.stdinChunks, this.stdinChunkBytes)
      : Buffer.concat([this.buffer, ...this.stdinChunks], this.buffer.length + this.stdinChunkBytes);
    this.stdinChunks = [];
    this.stdinChunkBytes = 0;
  }

  private processBuffer() {
    while (true) {
      const totalAvailable = this.buffer.length + this.stdinChunkBytes;
      if (this.expectedLength === null) {
        if (totalAvailable < 4) return;
        this.flushStdinChunks();
        this.expectedLength = this.buffer.readUInt32LE(0);
        this.buffer = this.buffer.subarray(4);
        if (this.expectedLength > MAX_NATIVE_MESSAGE_BYTES) {
          console.error(`Chrome Native Messaging frame exceeds maximum size (${this.expectedLength} > ${MAX_NATIVE_MESSAGE_BYTES} bytes)`);
          this.expectedLength = null;
          this.buffer = Buffer.alloc(0);
          this.stdinChunks = [];
          this.stdinChunkBytes = 0;
          this.close();
          return;
        }
      }

      if (this.buffer.length + this.stdinChunkBytes < this.expectedLength) return;
      this.flushStdinChunks();

      const messageBuf = this.buffer.subarray(0, this.expectedLength);
      this.buffer = this.buffer.subarray(this.expectedLength);
      this.expectedLength = null;

      try {
        const msg = JSON.parse(messageBuf.toString('utf8')) as unknown;
        if (!isPlainRecord(msg)) {
          console.error('Ignoring non-object Native Messaging payload from Chrome');
          continue;
        }
        this.handleMessageFromChrome(msg as NativeMessage);
      } catch (err) {
        console.error('Failed to parse JSON from Chrome:', err);
      }
    }
  }

  public sendToChrome(payload: NativeMessage): void {
    const jsonStr = JSON.stringify(payload);
    const bodyBuf = Buffer.from(jsonStr, 'utf8');
    const headerBuf = Buffer.alloc(4);
    headerBuf.writeUInt32LE(bodyBuf.length, 0);

    process.stdout.write(Buffer.concat([headerBuf, bodyBuf]));
  }

  private handleMessageFromChrome(msg: NativeMessage) {
    this.lastChromeMessageAt = Date.now();
    if (msg.id !== undefined) {
      if (!this.pendingRequests.has(msg.id)) return;
      const { resolve, reject } = this.pendingRequests.get(msg.id)!;
      this.pendingRequests.delete(msg.id);
      if (msg.error) reject(new Error(String(msg.error)));
      else resolve(msg.result);
      return;
    }
    if (msg.action === 'getRelayConfig') {
      this.sendRelayConfigToChrome();
      return;
    }
    if (msg.action === 'hello') {
      if (typeof msg.profileId === 'string' && PROFILE_ID_PATTERN.test(msg.profileId)) {
        const nextProfileId = msg.profileId;
        this.profileId = nextProfileId;
        if (this.role !== 'peer') {
          for (const existing of Array.from(this.peers.values())) {
            if (existing.profileId === nextProfileId) {
              this.closePeer(existing, `Peer ${nextProfileId} conflicts with leader profileId`);
            }
          }
        }
      }
      if (typeof msg.extensionId === 'string' && msg.extensionId.length > 0) {
        this.extensionId = msg.extensionId;
      }
      if (this.role === 'peer' && this.leaderSocket && !this.leaderSocket.destroyed && this.leaderSocket.writable) {
        writeIpcJson(this.leaderSocket, this.leaderPqcSession, {
          type: 'peerUpdate',
          profileId: this.profileId,
          extensionId: this.extensionId,
        });
      }
      return;
    }
    if (this.sensitiveExtractionInProgress || this.browserOutputQuarantined) return;
    console.error('Received event from Chrome Extension:', this.sanitizeSensitiveOutput(msg));
  }

  private sendRelayConfigToChrome(): void {
    const instance = normalizeInstanceName(process.env.CHROME_CONTROLLER_INSTANCE || 'default');
    const discovery = readDiscovery(instance);
    if (!discovery) {
      this.sendToChrome({ event: 'relayConfigUnavailable' });
      return;
    }
    this.sendToChrome({
      event: 'relayConfig',
      relay: {
        instance,
        wsPort: discovery.wsPort,
        apiKey: discovery.apiKey,
        pid: discovery.pid,
        startedAt: discovery.startedAt,
      },
    });
  }

  public requestFromChrome(
    action: string,
    params: Record<string, unknown> = {},
    internalSensitive = false,
  ): Promise<unknown> {
    const forwardedParams = internalSensitive
      ? { ...params, sensitive: true }
      : stripInternalSensitiveParams(params);
    let timeoutMs: number;
    try {
      timeoutMs = chromeWaitMs(action, forwardedParams);
    } catch (error) {
      return Promise.reject(error);
    }
    return new Promise((resolve, reject) => {
      const id = this.requestIdCounter++;
      const timer = setTimeout(() => {
        if (this.pendingRequests.has(id)) {
          this.pendingRequests.delete(id);
          reject(new Error(`Native Messaging request timed out after ${timeoutMs}ms`));
        }
      }, timeoutMs);

      this.pendingRequests.set(id, {
        action,
        resolve: (val) => { clearTimeout(timer); resolve(val); },
        reject: (err) => { clearTimeout(timer); reject(err); },
      });

      try {
        this.sendToChrome({ id, action, ...forwardedParams });
      } catch (err) {
        clearTimeout(timer);
        this.pendingRequests.delete(id);
        reject(err instanceof Error ? err : new Error('Failed to send Native Messaging request'));
      }
    });
  }

  private removeExpiredSensitiveGuards(now = Date.now()): void {
    const active: SensitiveOutputGuard[] = [];
    for (const guard of this.sensitiveOutputGuards) {
      if (guard.expiresAt > now) {
        active.push(guard);
      } else {
        guard.value = '';
        guard.patterns.fill('');
      }
    }
    this.sensitiveOutputGuards = active;
  }

  private registerSensitiveOutputGuard(value: unknown, ttlSeconds: unknown): void {
    if (typeof value !== 'string' || value.length === 0) {
      throw new Error('Sensitive output guard requires a non-empty string value');
    }
    if (Buffer.byteLength(value, 'utf8') > MAX_SENSITIVE_VALUE_BYTES) {
      throw new Error('Sensitive output guard value exceeds the maximum size');
    }

    const ttl = this.validateGuardTtl(ttlSeconds);

    this.removeExpiredSensitiveGuards();
    const existing = this.sensitiveOutputGuards.find((guard) => guard.value === value);
    if (existing) {
      existing.expiresAt = Math.max(existing.expiresAt, Date.now() + ttl * 1000);
      return;
    }
    if (this.sensitiveOutputGuards.length >= MAX_SENSITIVE_GUARDS) {
      throw new Error('Sensitive output guard capacity reached');
    }
    const patterns = sensitivePatterns(value);
    this.sensitiveOutputGuards.push({
      value,
      patterns,
      replacement: safeReplacement(patterns),
      expiresAt: Date.now() + ttl * 1000,
    });
  }

  private validateGuardTtl(ttlSeconds: unknown): number {
    const ttl = ttlSeconds === undefined ? 300 : ttlSeconds;
    if (typeof ttl !== 'number' || !Number.isSafeInteger(ttl) || ttl < 1 || ttl > MAX_GUARD_TTL_SECONDS) {
      throw new Error(`Sensitive output guard TTL must be an integer from 1 to ${MAX_GUARD_TTL_SECONDS} seconds`);
    }
    return ttl;
  }

  private assertGuardCapacity(): void {
    this.removeExpiredSensitiveGuards();
    if (this.sensitiveOutputGuards.length >= MAX_SENSITIVE_GUARDS) {
      throw new Error('Sensitive output guard capacity reached');
    }
  }

  private sanitizeSensitiveOutput(value: unknown): unknown {
    this.removeExpiredSensitiveGuards();
    let sanitized = value;
    for (const guard of this.sensitiveOutputGuards) {
      sanitized = redactSensitiveOutput(sanitized, guard.patterns, guard.replacement);
    }
    return sanitized;
  }

  /** A Chrome request is in flight whose answer could carry page data. */
  private hasPendingPageRequests(): boolean {
    for (const pending of this.pendingRequests.values()) {
      if (!METADATA_ONLY_ACTIONS.has(pending.action)) return true;
    }
    return false;
  }

  // Admission sends no value/expression and reserves no tab. A wrong profile or
  // older worker must refuse before entering the uncertain secret-operation path.
  private async admitSecretTarget(tabId: number): Promise<void> {
    this.sensitiveExtractionInProgress = true;
    try {
      const result = await this.requestFromChrome('preflightSecretTarget', { targetTabId: tabId, sensitive: true }, true);
      if (!result || typeof result !== 'object' || (result as { tabId?: unknown }).tabId !== tabId) {
        throw new Error('Unacknowledged target');
      }
    } catch {
      this.sensitiveExtractionInProgress = false;
      throw new Error('Guarded target admission failed; no secret operation started');
    }
  }

  private async extractSecretGuarded(params: Record<string, unknown>): Promise<Record<string, unknown>> {
    if (this.sensitiveExtractionInProgress || this.hasPendingPageRequests()) {
      throw new Error('A guarded extraction or browser request is already in progress');
    }
    const tabId = Number(params.tabId);
    if (!Number.isInteger(tabId) || tabId <= 0) throw new Error('Guarded extraction requires a valid tabId');
    const ttl = this.validateGuardTtl(params.ttlSeconds);
    this.assertGuardCapacity();
    const expression = buildGuardedExtractionExpression(params);

    await this.admitSecretTarget(tabId);
    try {
      const runtimeResult = await this.requestFromChrome('evaluateOnPage', {
        tabId,
        expression,
        returnByValue: true,
        awaitPromise: true,
        sensitive: true,
        guardTtlSeconds: ttl,
      }, true);
      const outer = runtimeResult as { result?: { value?: unknown }; value?: unknown };
      const payload = outer?.result?.value ?? outer?.value;
      if (!payload || typeof payload !== 'object') {
        throw new Error('Guarded extraction returned an invalid response; no handle was created');
      }
      const extracted = payload as { secret?: unknown; guard?: Record<string, unknown> };
      if ((payload as { beforeSecret?: unknown }).beforeSecret === true) {
        throw new Error('Guarded extraction failed before a secret was captured; no handle was created');
      }
      if (typeof extracted.secret !== 'string' || extracted.secret.trim().length === 0) {
        throw new Error('Guarded extraction did not return a non-empty string; no handle was created');
      }

      // Register before validating/returning any remaining page metadata so all
      // subsequent IPC errors and events are sanitized even on fail-closed paths.
      this.registerSensitiveOutputGuard(extracted.secret, params.ttlSeconds);
      const guarded = extracted.guard?.guarded === true;
      const residual = Number(extracted.guard?.residual ?? 1);
      if (!guarded || residual !== 0) {
        throw new Error('Post-extraction page guard could not verify reachable DOM/AX masking; no handle was created');
      }
      return {
        value: extracted.secret,
        masked: Number(extracted.guard?.masked ?? 0),
      };
    } catch {
      let tabClosed = false;
      try {
        await this.requestFromChrome(
          'removeTab',
          { tabId, sensitive: true, reason: 'guardedExtractionFailure' },
          true,
        );
        tabClosed = true;
      } catch {
        this.browserOutputQuarantined = true;
      }
      if (tabClosed) {
        throw new Error('Guarded extraction failed; the source tab was closed and no handle was created');
      }
      throw new Error('Guarded extraction failed and the source tab could not be closed; browser output is quarantined until the tab is closed manually');
    } finally {
      this.sensitiveExtractionInProgress = false;
    }
  }

  private async injectSecretGuarded(params: Record<string, unknown>): Promise<Record<string, unknown>> {
    if (this.sensitiveExtractionInProgress || this.hasPendingPageRequests()) {
      throw new Error('A guarded secret operation or browser request is already in progress');
    }
    const tabId = Number(params.tabId);
    if (!Number.isInteger(tabId) || tabId <= 0) throw new Error('Guarded injection requires a valid tabId');
    if (typeof params.selector !== 'string' || params.selector.length === 0) {
      throw new Error('Guarded injection requires a non-empty selector');
    }
    if (typeof params.value !== 'string' || params.value.length === 0) {
      throw new Error('Guarded injection requires a non-empty string value');
    }
    if (Buffer.byteLength(params.value, 'utf8') > MAX_SENSITIVE_VALUE_BYTES) {
      throw new Error('Guarded injection value exceeds the maximum size');
    }
    const ttl = this.validateGuardTtl(params.ttlSeconds);
    this.removeExpiredSensitiveGuards();
    const alreadyGuarded = this.sensitiveOutputGuards.some((guard) => guard.value === params.value);
    if (!alreadyGuarded) this.assertGuardCapacity();
    const expression = buildGuardedInjectionExpression({ selector: params.selector, value: params.value });
    await this.admitSecretTarget(tabId);
    try {
      this.registerSensitiveOutputGuard(params.value, ttl);
      const runtimeResult = await this.requestFromChrome('evaluateOnPage', {
        tabId,
        expression,
        returnByValue: true,
        awaitPromise: true,
        sensitive: true,
        guardValue: params.value,
        guardTtlSeconds: ttl,
      }, true);
      const outer = runtimeResult as { result?: { value?: unknown }; value?: unknown };
      const payload = outer?.result?.value ?? outer?.value;
      if (!payload || typeof payload !== 'object' || (payload as { injected?: unknown }).injected !== true) {
        throw new Error('Guarded injection could not verify the target value');
      }
      return { injected: true };
    } catch {
      let tabClosed = false;
      try {
        await this.requestFromChrome(
          'removeTab',
          { tabId, sensitive: true, reason: 'guardedInjectionFailure' },
          true,
        );
        tabClosed = true;
      } catch {
        this.browserOutputQuarantined = true;
      }
      if (tabClosed) throw new Error('Guarded injection failed; the target tab was closed');
      throw new Error('Guarded injection failed and the target tab could not be closed; browser output is quarantined until restart');
    } finally {
      this.sensitiveExtractionInProgress = false;
    }
  }

  /**
   * Local liveness snapshot. Deliberately answered by the host itself and never
   * forwarded to Chrome, so a probe can distinguish "host wedged / Chrome gone"
   * from "Chrome is merely slow to answer a real command".
   */
  public livenessSnapshot(): Record<string, unknown> {
    return {
      pong: true,
      pid: process.pid,
      startedAt: this.startedAt,
      uptimeMs: Date.now() - this.startedAt,
      chromeConnected: this.isConnectedToChrome,
      lastChromeMessageAt: this.lastChromeMessageAt,
      pendingRequests: this.pendingRequests.size,
      sensitiveExtractionInProgress: this.sensitiveExtractionInProgress,
      browserOutputQuarantined: this.browserOutputQuarantined,
    };
  }

  private writePidFile(): void {
    const pidPath = pidFilePathForSocket(this.socketPath);
    // writeFileSync's `mode` applies only when it creates the file, and it
    // follows symlinks -- so a pre-existing 0644 file would stay world-readable
    // and a planted symlink would be written through. Remove any leftover first
    // (the socket bind already proved no other host is live) and create
    // exclusively. Unlink removes a symlink itself, never its target.
    try {
      fs.unlinkSync(pidPath);
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== 'ENOENT') throw error;
    }
    fs.writeFileSync(pidPath, `${process.pid}\n`, { mode: 0o600, flag: 'wx' });
    this.pidFileWritten = true;
  }

  private removePidFile(): void {
    if (!this.pidFileWritten) return;
    this.pidFileWritten = false;
    const pidPath = pidFilePathForSocket(this.socketPath);
    try {
      const raw = fs.readFileSync(pidPath, 'utf8').trim();
      if (Number(raw) !== process.pid) return;
      fs.unlinkSync(pidPath);
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== 'ENOENT') {
        console.error(`Error cleaning up PID file ${pidPath}:`, error);
      }
    }
  }

  public hostTopologySnapshot(): Record<string, unknown> {
    const profiles: ProfileInfo[] = [
      {
        profileId: this.profileId,
        role: this.role === 'peer' ? 'peer' : 'leader',
        pid: process.pid,
        extensionId: this.extensionId,
        startedAt: this.startedAt,
      },
      ...Array.from(this.peers.values()).map((peer) => ({
        profileId: peer.profileId,
        role: 'peer' as const,
        pid: peer.pid,
        extensionId: peer.extensionId,
        startedAt: peer.startedAt,
      })),
    ];
    return {
      role: this.role,
      profileId: this.profileId,
      extensionId: this.extensionId,
      peerCount: this.peers.size,
      profiles,
    };
  }

  private getAllTargets(): TargetRef[] {
    return [
      { kind: 'local', profileId: this.profileId },
      ...Array.from(this.peers.values(), (peer) => ({
        kind: 'peer' as const,
        profileId: peer.profileId,
        peer,
      })),
    ];
  }

  private resolveExplicitTarget(profileId: unknown): TargetRef {
    if (typeof profileId !== 'string' || !PROFILE_ID_PATTERN.test(profileId)) {
      throw new Error('Invalid profileId');
    }
    const target = this.getAllTargets().find((entry) => entry.profileId === profileId);
    if (!target) {
      throw new Error(`Unknown Chrome profileId: ${profileId}`);
    }
    return target;
  }

  private async handleLocalIpcAction(action: string, params: Record<string, unknown>): Promise<unknown> {
    if (action === 'hostPing') {
      return this.livenessSnapshot();
    }
    if (action === 'hostStatus') {
      return this.sanitizeSensitiveOutput(this.hostTopologySnapshot());
    }
    if (this.browserOutputQuarantined) {
      throw new Error('Browser output is quarantined after an indeterminate guarded extraction; close the source tab manually before restarting the native host');
    }
    if (this.sensitiveExtractionInProgress) {
      throw new Error('Browser output is locked during guarded extraction');
    }
    if (action === 'extractSecretGuarded') {
      return this.extractSecretGuarded(params);
    }
    if (action === 'injectSecretGuarded') {
      return this.injectSecretGuarded(params);
    }
    const result = await this.requestFromChrome(action, stripInternalSensitiveParams(params));
    return this.sanitizeSensitiveOutput(result);
  }

  private forwardToPeer(
    peer: PeerConnection,
    action: string,
    params: Record<string, unknown>,
    timeoutOverrideMs?: number,
  ): Promise<unknown> {
    if (peer.socket.destroyed || !peer.socket.writable) {
      return Promise.reject(new Error(`Peer profile ${peer.profileId} is not connected`));
    }
    const timeoutMs = timeoutOverrideMs !== undefined
      ? Math.max(1, Math.min(timeoutOverrideMs, peerForwardTimeoutMs(action, params)))
      : peerForwardTimeoutMs(action, params);
    const requestId = this.peerRequestIdCounter++;

    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        if (peer.pending.has(requestId)) {
          peer.pending.delete(requestId);
          reject(new Error(`Peer profile ${peer.profileId} timed out after ${timeoutMs}ms`));
        }
      }, timeoutMs);

      peer.pending.set(requestId, {
        resolve: (val) => { clearTimeout(timer); resolve(val); },
        reject: (err) => { clearTimeout(timer); reject(err); },
        timer,
      });

      try {
        writeIpcJson(peer.socket, peer.pqcSession, {
          type: 'peerRequest',
          requestId,
          action,
          params,
        });
      } catch (err) {
        clearTimeout(timer);
        peer.pending.delete(requestId);
        reject(err instanceof Error ? err : new Error(`Failed to forward request to peer ${peer.profileId}`));
      }
    });
  }

  private invokeOnTarget(
    target: TargetRef,
    action: string,
    params: Record<string, unknown>,
    timeoutOverrideMs?: number,
  ): Promise<unknown> {
    const cleanParams = stripProfileRoutingParam(params);
    if (target.kind === 'local') {
      return this.handleLocalIpcAction(action, cleanParams);
    }
    return this.forwardToPeer(target.peer, action, cleanParams, timeoutOverrideMs);
  }

  /**
   * A routing probe's two clocks: what the profile's host waits for Chrome, and
   * what the leader waits for the answer. A peer starts its clock only once the
   * request arrives, so it gets less, and its definitive answer still lands in time.
   */
  private probeWaits(target: TargetRef, budgetMs: number): { chromeMs: number; answerMs: number } {
    const answerMs = Math.max(50, Math.floor(budgetMs));
    const chromeMs = target.kind === 'peer'
      ? Math.max(50, answerMs - PEER_FORWARD_MARGIN_MS)
      : answerMs;
    return { chromeMs, answerMs };
  }

  private async probeProfileSummary(
    target: TargetRef,
    probeTimeoutMs: number = PROFILE_PROBE_WAIT_MS,
  ): Promise<Record<string, unknown>> {
    const fallbackProfile = target.kind === 'local'
      ? {
          profileId: this.profileId,
          role: this.role === 'peer' ? 'peer' : 'leader',
          pid: process.pid,
          extensionId: this.extensionId,
        }
      : {
          profileId: target.profileId,
          role: 'peer',
          pid: target.peer.pid,
          extensionId: target.peer.extensionId,
        };

    const startedAt = Date.now();
    const first = this.probeWaits(target, probeTimeoutMs);
    try {
      const summary = await this.invokeOnTarget(
        target,
        'getProfileSummary',
        { timeoutMs: first.chromeMs },
        first.answerMs,
      );
      if (isPlainRecord(summary)) {
        return { ...fallbackProfile, ...summary, profileId: target.profileId, responsive: true };
      }
    } catch (error) {
      const msg = (error as Error).message || '';
      if (!/unknown action/i.test(msg)) {
        return { ...fallbackProfile, responsive: false, error: msg };
      }
    }

    const rest = this.probeWaits(target, probeTimeoutMs - (Date.now() - startedAt));
    try {
      const tabs = await this.invokeOnTarget(
        target,
        'queryTabs',
        { timeoutMs: rest.chromeMs },
        rest.answerMs,
      );
      const list = Array.isArray(tabs) ? tabs : [];
      const windowIds = new Set<number>();
      let hasFocusedWindow = false;
      for (const tab of list) {
        if (isPlainRecord(tab)) {
          if (typeof tab.windowId === 'number') windowIds.add(tab.windowId);
          if (tab.active === true) hasFocusedWindow = true;
        }
      }
      return {
        ...fallbackProfile,
        windowCount: windowIds.size,
        hasFocusedWindow,
        tabCount: list.length,
        responsive: true,
      };
    } catch (error) {
      return { ...fallbackProfile, responsive: false, error: (error as Error).message };
    }
  }

  private async probeHasTab(
    target: TargetRef,
    tabId: number,
    probeTimeoutMs: number = ROUTING_PROBE_WAIT_MS,
    guarded = false,
  ): Promise<TabProbe> {
    const startedAt = Date.now();
    const first = this.probeWaits(target, probeTimeoutMs);
    if (guarded) {
      if (target.kind === 'local') return this.probeGuardedTabLocal(tabId, first.chromeMs);
      try {
        const res = await this.forwardToPeer(
          target.peer,
          GUARDED_OWNERSHIP_PROBE,
          { tabId, timeoutMs: first.chromeMs },
          first.answerMs,
        );
        return isTabProbe(res)
          ? res
          : { exists: false, indeterminate: true, reason: 'invalid ownership answer' };
      } catch (error) {
        const msg = (error as Error).message || '';
        if (!/unknown action/i.test(msg)) {
          return { exists: false, indeterminate: true, reason: msg };
        }
        // A peer host from before this probe existed: ask it the plain question.
      }
      return this.probeHasTab(target, tabId, first.answerMs - (Date.now() - startedAt));
    }
    try {
      const res = await this.invokeOnTarget(
        target,
        'hasTab',
        { tabId, timeoutMs: first.chromeMs },
        first.answerMs,
      );
      if (isPlainRecord(res) && typeof res.exists === 'boolean') {
        return { exists: res.exists };
      }
    } catch (error) {
      const msg = (error as Error).message || '';
      if (!/unknown action/i.test(msg)) {
        return { exists: false, indeterminate: true, reason: msg };
      }
    }

    const rest = this.probeWaits(target, probeTimeoutMs - (Date.now() - startedAt));
    try {
      const tabs = await this.invokeOnTarget(
        target,
        'queryTabs',
        { timeoutMs: rest.chromeMs },
        rest.answerMs,
      );
      if (!Array.isArray(tabs)) return { exists: false };
      return { exists: tabs.some((tab) => isPlainRecord(tab) && (tab.id === tabId || tab.tabId === tabId)) };
    } catch (error) {
      return { exists: false, indeterminate: true, reason: (error as Error).message };
    }
  }

  /**
   * This host's own answer to "is this tab yours?" for a guarded action. A
   * protected tab anywhere in the profile makes the extension refuse hasTab, so a
   * refusal by the output lock is followed by metadata-only target admission,
   * which the extension answers while other protected tabs coexist and refuses
   * while a guarded action runs. Admission reserves nothing and reads no page data.
   */
  private async probeGuardedTabLocal(tabId: number, timeoutMs: number): Promise<TabProbe> {
    if (this.browserOutputQuarantined) {
      return { exists: false, indeterminate: true, reason: 'browser output is quarantined' };
    }
    if (this.sensitiveExtractionInProgress) {
      return { exists: false, indeterminate: true, reason: 'a guarded action is in progress' };
    }
    const startedAt = Date.now();
    const plain = await this.probeHasTab({ kind: 'local', profileId: this.profileId }, tabId, timeoutMs);
    if (!plain.indeterminate || !OUTPUT_LOCK_PATTERN.test(plain.reason ?? '')) return plain;
    const remainingMs = Math.floor(timeoutMs - (Date.now() - startedAt));
    if (remainingMs >= 1 && !this.sensitiveExtractionInProgress && !this.browserOutputQuarantined) {
      try {
        const admitted = await this.requestFromChrome(
          'preflightSecretTarget',
          { targetTabId: tabId, sensitive: true, timeoutMs: remainingMs },
          true,
        );
        if (isPlainRecord(admitted) && admitted.tabId === tabId) return { exists: true };
      } catch {
        // Not admitted: absent here, or a guarded action is running. Either way unproven.
      }
    }
    return { exists: false, indeterminate: true, reason: 'locked by a protected tab; ownership unverified' };
  }

  private async resolveUniqueTabTarget(
    targets: TargetRef[],
    tabId: number,
    probeTimeoutMs: number,
    isGuarded: boolean,
  ): Promise<{ target?: TargetRef; error?: Error }> {
    // An ordinary action needs one owner and only a short chance for a collision
    // to show; a guarded action waits for every profile to answer.
    const answers = await settleRoutingProbes(
      targets.map((target) => this.probeHasTab(target, tabId, probeTimeoutMs, isGuarded)),
      isGuarded ? null : (probe) => probe.exists,
      ROUTING_COLLISION_GRACE_MS,
    );
    const probes = answers.map((probe, index) => ({
      target: targets[index],
      probe: probe ?? {
        exists: false,
        indeterminate: true,
        reason: `no answer within ${ROUTING_COLLISION_GRACE_MS}ms after another profile claimed the tab`,
      },
    }));
    const matches = probes.filter((entry) => entry.probe.exists).map((entry) => entry.target);
    const indeterminate = probes.filter((entry) => entry.probe.indeterminate);

    if (matches.length > 1) {
      return {
        error: new Error(
          `Tab ${tabId} exists in multiple Chrome profiles (${matches.map((m) => m.profileId).join(', ')}); pass profileId explicitly`,
        ),
      };
    }
    if (matches.length === 1) {
      if (isGuarded && indeterminate.length > 0) {
        return {
          error: new Error(
            `Cannot verify unique tabId ${tabId} while profile(s) ${indeterminate.map((e) => `${e.target.profileId} (${e.probe.reason || 'unavailable'})`).join(', ')} are locked, quarantined, or unresponsive; pass profileId explicitly`,
          ),
        };
      }
      return { target: matches[0] };
    }
    if (isGuarded) {
      const unanswered = indeterminate.length > 0
        ? ` (unverified: ${indeterminate.map((e) => `${e.target.profileId} (${e.probe.reason || 'unavailable'})`).join(', ')})`
        : '';
      return {
        error: new Error(
          `Guarded target routing failed: tab ${tabId} was not found in any connected Chrome profile that answered${unanswered}; pass profileId explicitly; no secret operation started`,
        ),
      };
    }
    if (indeterminate.length > 0) {
      return {
        error: new Error(
          `Tab ${tabId} was not found and could not be checked on ${indeterminate.map((e) => `${e.target.profileId} (${e.probe.reason || 'unavailable'})`).join(', ')}`,
        ),
      };
    }
    return { error: new Error(`No tab with id: ${tabId}`) };
  }

  private async routeTabAction(
    action: string,
    params: Record<string, unknown>,
    tabId: number,
  ): Promise<unknown> {
    if (tabId <= 0) {
      return this.handleLocalIpcAction(action, stripProfileRoutingParam(params));
    }
    const startedAt = Date.now();
    const overallBudgetMs = routedRequestBudgetMs(action, params);
    const isGuarded = action === 'extractSecretGuarded' || action === 'injectSecretGuarded';
    const resolution = await this.resolveUniqueTabTarget(this.getAllTargets(), tabId, ROUTING_PROBE_WAIT_MS, isGuarded);
    if (resolution.error || !resolution.target) {
      throw resolution.error || new Error(`No tab with id: ${tabId}`);
    }
    const remainingBudgetMs = Math.max(1, overallBudgetMs - (Date.now() - startedAt));
    return this.invokeOnTarget(resolution.target, action, params, remainingBudgetMs);
  }

  /**
   * Which profile should open a new tab or window. The profile that has the
   * requested window wins; otherwise the best-placed responsive profile (focused
   * window, then any window, then any tab). Stops early only on a focused
   * profile, so a fast but windowless profile never beats a slow focused one.
   * Window and summary probes run together inside one routing deadline.
   */
  private async chooseCreateTarget(
    targets: TargetRef[],
    action: string,
    params: Record<string, unknown>,
    routingDeadline: number,
  ): Promise<TargetRef> {
    const budgetMs = () => Math.max(50, routingDeadline - Date.now());
    const summaryBudgetMs = budgetMs();
    const summariesSettled = settleRoutingProbes(
      targets.map((target) => this.probeProfileSummary(target, summaryBudgetMs)),
      (summary) => summary.responsive === true && createTargetScore(summary) === 3,
      ROUTING_COLLISION_GRACE_MS,
    );

    if (action === 'createTab' && Number.isSafeInteger(params.windowId) && Number(params.windowId) >= 0) {
      const windowId = Number(params.windowId);
      const windowBudgetMs = budgetMs();
      const hasWindow = await settleRoutingProbes(
        targets.map(async (target) => {
          const waits = this.probeWaits(target, windowBudgetMs);
          try {
            const tabs = await this.invokeOnTarget(
              target,
              'queryTabs',
              { queryInfo: { windowId }, timeoutMs: waits.chromeMs },
              waits.answerMs,
            );
            return Array.isArray(tabs) && tabs.length > 0;
          } catch {
            return false;
          }
        }),
        (found) => found,
        ROUTING_COLLISION_GRACE_MS,
      );
      const windowMatches = targets.filter((_target, index) => hasWindow[index] === true);
      if (windowMatches.length === 1) return windowMatches[0];
      if (windowMatches.length > 1) {
        throw new Error(
          `Window ${windowId} exists in multiple Chrome profiles (${windowMatches.map((m) => m.profileId).join(', ')}); pass profileId explicitly`,
        );
      }
    }

    const answers = await summariesSettled;
    const responsive = answers
      .map((summary, index) => ({ target: targets[index], summary: summary ?? {}, index }))
      .filter((entry) => entry.summary.responsive === true);
    if (responsive.length === 0) {
      throw new Error('No responsive Chrome profile is available');
    }
    responsive.sort((a, b) => createTargetScore(b.summary) - createTargetScore(a.summary) || a.index - b.index);
    return responsive[0].target;
  }

  private async routeCreateAction(action: string, params: Record<string, unknown>): Promise<unknown> {
    const startedAt = Date.now();
    const overallBudgetMs = routedRequestBudgetMs(action, params);
    const chosen = await this.chooseCreateTarget(this.getAllTargets(), action, params, startedAt + ROUTING_PROBE_WAIT_MS);
    const remainingBudgetMs = Math.max(1, overallBudgetMs - (Date.now() - startedAt));
    const result = await this.invokeOnTarget(chosen, action, params, remainingBudgetMs);
    return annotateTabResult(action, result, chosen.profileId);
  }

  private async routeBatchAction(params: Record<string, unknown>): Promise<unknown> {
    const startedAt = Date.now();
    const overallBudgetMs = routedRequestBudgetMs('batch', params);
    const items = batchItemsOf('batch', params)!;
    const mode = params.mode === 'sequential' ? 'sequential' : 'parallel';
    const stopOnError = params.stopOnError !== false;
    const defaultTarget = params.profileId !== undefined
      ? this.resolveExplicitTarget(params.profileId)
      : undefined;

    const normalized = items.map((item, index) => {
      if (!isPlainRecord(item) || typeof item.action !== 'string') {
        throw new Error(`Batch item ${index} is missing action`);
      }
      if (item.action === 'batch') {
        throw new Error(`Batch item ${index} cannot be a nested batch`);
      }
      if (item.actions !== undefined || item.commands !== undefined) {
        throw new Error('Only a batch can carry actions or commands');
      }
      if (!ALLOWED_BATCH_ACTIONS.has(item.action)) {
        throw new Error(`Batch item ${index} specifies disallowed action "${item.action}"`);
      }
      if (item.action === 'sendCommand' && !BATCH_CDP_METHODS.has(String(item.method))) {
        const method = typeof item.method === 'string' ? item.method : `<${typeof item.method}>`;
        throw new Error(`Batch item ${index} sends CDP method "${method}", which batches do not allow`);
      }
      const { action: itemAction, ...itemParams } = item;
      if (defaultTarget && itemParams.profileId !== undefined) {
        const itemTarget = this.resolveExplicitTarget(itemParams.profileId);
        if (itemTarget !== defaultTarget) {
          throw new Error(
            `Batch item ${index} targets profile ${itemTarget.profileId}, conflicting with top-level profileId ${defaultTarget.profileId}`,
          );
        }
      }
      return { action: itemAction, params: itemParams };
    });

    if (defaultTarget) {
      const cleanItems = normalized.map((item) => ({
        action: item.action,
        ...stripProfileRoutingParam(item.params),
      }));
      const cleanBatch: Record<string, unknown> = {
        ...stripProfileRoutingParam(params),
        actions: cleanItems,
      };
      delete cleanBatch.commands;
      return this.invokeOnTarget(defaultTarget, 'batch', cleanBatch, overallBudgetMs);
    }

    if (this.peers.size === 0) {
      const cleanItems = normalized.map((item) => ({
        action: item.action,
        ...stripProfileRoutingParam(item.params),
      }));
      const cleanBatch: Record<string, unknown> = {
        ...stripProfileRoutingParam(params),
        actions: cleanItems,
      };
      delete cleanBatch.commands;
      return this.handleLocalIpcAction('batch', cleanBatch);
    }

    const targets = this.getAllTargets();
    const uniqueTabIdsToProbe = new Set<number>();
    for (const item of normalized) {
      if (item.params.profileId !== undefined) continue;
      const tabId = extractTabId(item.params);
      if (tabId !== null && tabId > 0) uniqueTabIdsToProbe.add(tabId);
    }

    // Every item that needs routing is routed here, in one phase with one
    // deadline, so the batch never starts a second routing phase the client's
    // wait does not cover.
    const routingDeadline = startedAt + ROUTING_PROBE_WAIT_MS;
    const tabResolutionCache = new Map<number, { target?: TargetRef; error?: Error }>();
    const createResolution = new Map<number, { target?: TargetRef; error?: Error }>();
    await Promise.all([
      ...Array.from(uniqueTabIdsToProbe, async (tabId) => {
        const res = await this.resolveUniqueTabTarget(targets, tabId, ROUTING_PROBE_WAIT_MS, false);
        tabResolutionCache.set(tabId, res);
      }),
      ...normalized.map(async (item, index) => {
        if (item.params.profileId !== undefined) return;
        if (item.action !== 'createTab' && item.action !== 'createWindow') return;
        try {
          createResolution.set(index, {
            target: await this.chooseCreateTarget(targets, item.action, item.params, routingDeadline),
          });
        } catch (error) {
          createResolution.set(index, { error: error as Error });
        }
      }),
    ]);

    const resolvedTargets = new Set<TargetRef>();
    let hasCrossProfileOrBroadcast = false;
    const itemTargets: Array<TargetRef | undefined> = [];

    for (const [index, item] of normalized.entries()) {
      if (item.params.profileId !== undefined) {
        const target = this.resolveExplicitTarget(item.params.profileId);
        itemTargets.push(target);
        resolvedTargets.add(target);
        continue;
      }
      const created = createResolution.get(index);
      if (created) {
        itemTargets.push(created.target);
        if (created.target) resolvedTargets.add(created.target);
        else hasCrossProfileOrBroadcast = true;
        continue;
      }
      const tabId = extractTabId(item.params);
      if (tabId !== null && tabId > 0) {
        const res = tabResolutionCache.get(tabId);
        if (res?.target) {
          itemTargets.push(res.target);
          resolvedTargets.add(res.target);
        } else {
          itemTargets.push(undefined);
          hasCrossProfileOrBroadcast = true;
        }
      } else {
        itemTargets.push(undefined);
        hasCrossProfileOrBroadcast = true;
      }
    }

    if (!hasCrossProfileOrBroadcast && resolvedTargets.size === 1) {
      const [singleTarget] = Array.from(resolvedTargets);
      const cleanItems = normalized.map((item) => ({
        action: item.action,
        ...stripProfileRoutingParam(item.params),
      }));
      const cleanBatch: Record<string, unknown> = {
        ...stripProfileRoutingParam(params),
        actions: cleanItems,
      };
      delete cleanBatch.commands;
      const remainingBudgetMs = Math.max(1, overallBudgetMs - (Date.now() - startedAt));
      return this.invokeOnTarget(singleTarget, 'batch', cleanBatch, remainingBudgetMs);
    }

    const runItem = async (index: number): Promise<unknown> => {
      const { action: itemAction, params: itemParams } = normalized[index];
      const preResolved = itemTargets[index];
      if (preResolved) {
        const remainingBudgetMs = Math.max(1, overallBudgetMs - (Date.now() - startedAt));
        const res = await this.invokeOnTarget(preResolved, itemAction, itemParams, remainingBudgetMs);
        return annotateTabResult(itemAction, res, preResolved.profileId);
      }
      const createErr = createResolution.get(index)?.error;
      if (createErr) throw createErr;
      const tabId = extractTabId(itemParams);
      if (tabId !== null && tabId > 0) {
        const cachedErr = tabResolutionCache.get(tabId)?.error;
        if (cachedErr) throw cachedErr;
      }
      return this.routeIpcAction(itemAction, itemParams);
    };

    if (mode === 'sequential') {
      const results: Array<Record<string, unknown>> = [];
      for (let index = 0; index < normalized.length; index += 1) {
        const itemAction = normalized[index].action;
        try {
          const result = await runItem(index);
          results.push({ index, action: itemAction, success: true, result });
        } catch (err) {
          results.push({ index, action: itemAction, success: false, error: (err as Error).message });
          if (stopOnError) break;
        }
      }
      return { mode, results, success: results.every((entry) => entry.success === true) };
    }

    const settled = await Promise.allSettled(
      normalized.map((_item, index) => runItem(index)),
    );
    const results = settled.map((entry, index) => ({
      index,
      action: normalized[index].action,
      success: entry.status === 'fulfilled',
      ...(entry.status === 'fulfilled'
        ? { result: entry.value }
        : { error: (entry.reason as Error)?.message || String(entry.reason) }),
    }));
    return { mode, results, success: results.every((entry) => entry.success === true) };
  }

  private async routeIpcAction(action: string, params: Record<string, unknown>): Promise<unknown> {
    if (action === GUARDED_OWNERSHIP_PROBE) {
      // Leader-to-peer only: it answers past the output lock.
      throw new Error(`Unknown action: ${action}`);
    }
    if (action === 'hostPing') {
      return this.livenessSnapshot();
    }
    if (action === 'hostStatus') {
      return this.sanitizeSensitiveOutput(this.hostTopologySnapshot());
    }

    if (action !== 'batch' && (params.actions !== undefined || params.commands !== undefined)) {
      throw new Error('Only a batch can carry actions or commands');
    }

    if (action === 'batch') {
      return this.routeBatchAction(params);
    }

    if (params.profileId !== undefined) {
      const target = this.resolveExplicitTarget(params.profileId);
      const res = await this.invokeOnTarget(target, action, params);
      return annotateTabResult(action, res, target.profileId);
    }

    if (action === 'listProfiles') {
      const targets = this.getAllTargets();
      const profiles = await Promise.all(targets.map((target) => this.probeProfileSummary(target)));
      return { profiles };
    }

    if (this.peers.size === 0) {
      const res = await this.handleLocalIpcAction(action, stripProfileRoutingParam(params));
      return annotateTabResult(action, res, this.profileId);
    }

    if (action === 'queryTabs') {
      const targets = this.getAllTargets();
      const settled = await Promise.allSettled(
        targets.map(async (target) => ({
          profileId: target.profileId,
          result: await this.invokeOnTarget(target, 'queryTabs', params),
        })),
      );
      const merged: unknown[] = [];
      let fulfilledCount = 0;
      let firstError: Error | null = null;
      for (const item of settled) {
        if (item.status === 'fulfilled') {
          fulfilledCount += 1;
          const annotated = annotateTabResult('queryTabs', item.value.result, item.value.profileId);
          if (Array.isArray(annotated)) {
            merged.push(...annotated);
          }
        } else if (!firstError) {
          firstError = item.reason instanceof Error ? item.reason : new Error(String(item.reason));
        }
      }
      if (fulfilledCount === 0 && firstError) {
        throw firstError;
      }
      return merged;
    }

    if (action === 'createTab' || action === 'createWindow') {
      return this.routeCreateAction(action, params);
    }

    if (action === 'cleanupManagedTabs') {
      const targets = this.getAllTargets();
      const settled = await Promise.allSettled(
        targets.map(async (target) => ({
          profileId: target.profileId,
          result: await this.invokeOnTarget(target, 'cleanupManagedTabs', params),
        })),
      );
      let groupCount = 0;
      let tabCount = 0;
      const closedTabs: unknown[] = [];
      const releasedTabs: unknown[] = [];
      const byProfile: Record<string, unknown> = {};
      const errors: Record<string, string> = {};
      let fulfilledCount = 0;
      let failedCount = 0;
      let firstError: Error | null = null;
      settled.forEach((item, idx) => {
        const pid = targets[idx].profileId;
        if (item.status === 'fulfilled') {
          fulfilledCount += 1;
          const r = isPlainRecord(item.value.result) ? item.value.result : {};
          groupCount += Number(r.groupCount || 0);
          tabCount += Number(r.tabCount || 0);
          if (Array.isArray(r.closedTabs)) closedTabs.push(...r.closedTabs);
          if (Array.isArray(r.releasedTabs)) releasedTabs.push(...r.releasedTabs);
          byProfile[pid] = item.value.result;
        } else {
          failedCount += 1;
          const err = item.reason instanceof Error ? item.reason : new Error(String(item.reason));
          if (!firstError) firstError = err;
          errors[pid] = err.message;
          byProfile[pid] = { success: false, error: err.message };
        }
      });
      if (fulfilledCount === 0 && firstError) {
        throw firstError;
      }
      return {
        success: failedCount === 0,
        groupCount,
        tabCount,
        closedTabs,
        releasedTabs,
        byProfile,
        ...(failedCount > 0 ? { errors } : {}),
      };
    }

    if (action === 'setOverlayHidden') {
      const targets = this.getAllTargets();
      const settled = await Promise.allSettled(
        targets.map((target) => this.invokeOnTarget(target, 'setOverlayHidden', params)),
      );
      const errors: Record<string, string> = {};
      let firstOk: Record<string, unknown> | undefined;
      let fulfilledCount = 0;
      let firstError: Error | null = null;
      settled.forEach((item, idx) => {
        const pid = targets[idx].profileId;
        if (item.status === 'fulfilled') {
          fulfilledCount += 1;
          if (!firstOk && isPlainRecord(item.value)) firstOk = item.value;
        } else {
          const err = item.reason instanceof Error ? item.reason : new Error(String(item.reason));
          if (!firstError) firstError = err;
          errors[pid] = err.message;
        }
      });
      if (fulfilledCount === 0) {
        throw firstError || new Error('Failed to set overlay state');
      }
      const errCount = Object.keys(errors).length;
      return {
        ...(firstOk || {}),
        success: errCount === 0,
        ...(errCount > 0 ? { errors } : {}),
      };
    }

    if (action === 'getOverlayState') {
      const targets = this.getAllTargets();
      const settled = await Promise.allSettled(
        targets.map(async (target) => ({
          profileId: target.profileId,
          result: await this.invokeOnTarget(target, 'getOverlayState', params),
        })),
      );
      let fulfilledCount = 0;
      let failedCount = 0;
      let firstOk: Record<string, unknown> | undefined;
      const mergedTabIds: number[] = [];
      const profiles = settled.map((item, idx) => {
        const pid = targets[idx].profileId;
        if (item.status === 'fulfilled') {
          fulfilledCount += 1;
          const rec = isPlainRecord(item.value.result) ? item.value.result : {};
          if (!firstOk) firstOk = rec;
          if (Array.isArray(rec.controlledTabIds)) {
            for (const tid of rec.controlledTabIds) {
              if (typeof tid === 'number') mergedTabIds.push(tid);
            }
          }
          return { profileId: pid, ...rec };
        }
        failedCount += 1;
        return { profileId: pid, success: false, error: (item.reason as Error)?.message || String(item.reason) };
      });
      if (fulfilledCount === 0) {
        throw new Error(String((profiles[0] as { error?: string })?.error || 'Failed to read overlay state'));
      }
      return {
        success: failedCount === 0,
        overlayHidden: firstOk?.overlayHidden === true,
        controlledTabId: firstOk?.controlledTabId ?? null,
        controlledTabIds: mergedTabIds,
        profiles,
      };
    }

    const tabId = extractTabId(params);
    if (tabId !== null || TAB_TARGETED_ACTIONS.has(action)) {
      return this.routeTabAction(action, params, tabId ?? -1);
    }

    return this.handleLocalIpcAction(action, stripProfileRoutingParam(params));
  }

  private closePeer(peer: PeerConnection, reason: string): void {
    if (!this.peers.delete(peer.connId)) return;
    for (const { reject, timer } of peer.pending.values()) {
      clearTimeout(timer);
      reject(new Error(reason));
    }
    peer.pending.clear();
    peer.pqcSession?.destroy();
    peer.pqcSession = null;
    if (!peer.socket.destroyed) {
      peer.socket.destroy();
    }
  }

  private acceptPeerRegistration(
    client: net.Socket,
    req: Record<string, unknown>,
    pqcSession: PqcIpcServerSession | null = null,
  ): PeerConnection | null {
    const writeLine = (payload: Record<string, unknown>) => {
      writeIpcJson(client, pqcSession, payload);
    };
    const requestedProfileId = typeof req.profileId === 'string' && PROFILE_ID_PATTERN.test(req.profileId)
      ? req.profileId
      : null;
    if (!requestedProfileId) {
      writeLine({ type: 'peerRejected', success: false, error: 'Invalid peer profileId' });
      client.end();
      client.destroy();
      return null;
    }
    if (requestedProfileId === this.profileId) {
      writeLine({ type: 'peerRejected', success: false, error: 'Peer profileId conflicts with leader profileId' });
      client.end();
      client.destroy();
      return null;
    }

    for (const existing of Array.from(this.peers.values())) {
      if (existing.profileId === requestedProfileId) {
        this.closePeer(existing, `Peer ${requestedProfileId} replaced by a newer connection`);
      }
    }

    const pid = typeof req.pid === 'number' && Number.isSafeInteger(req.pid) && req.pid > 0
      ? req.pid
      : 0;
    const extensionId = typeof req.extensionId === 'string' && req.extensionId.length > 0
      ? req.extensionId
      : null;
    const startedAt = typeof req.startedAt === 'number' && Number.isFinite(req.startedAt)
      ? req.startedAt
      : Date.now();

    const peer: PeerConnection = {
      connId: this.peerConnIdCounter++,
      profileId: requestedProfileId,
      pid,
      extensionId,
      startedAt,
      socket: client,
      pqcSession,
      pending: new Map(),
    };
    this.peers.set(peer.connId, peer);

    const cleanup = () => {
      this.closePeer(peer, `Peer profile ${peer.profileId} disconnected`);
    };
    client.once('close', cleanup);

    writeLine({
      type: 'peerRegistered',
      profileId: peer.profileId,
      leaderProfileId: this.profileId,
    });
    return peer;
  }

  private handlePeerControlFrame(peer: PeerConnection, frame: Record<string, unknown>): void {
    if (frame.type === 'peerUpdate') {
      if (typeof frame.profileId === 'string' && PROFILE_ID_PATTERN.test(frame.profileId)) {
        if (frame.profileId === this.profileId) {
          writeIpcJson(peer.socket, peer.pqcSession, {
            type: 'peerRejected',
            success: false,
            error: 'Peer profileId conflicts with leader profileId',
          });
          this.closePeer(peer, `Peer ${frame.profileId} conflicts with leader profileId`);
          return;
        }
        for (const existing of Array.from(this.peers.values())) {
          if (existing.connId !== peer.connId && existing.profileId === frame.profileId) {
            this.closePeer(existing, `Peer ${frame.profileId} replaced by updated connection`);
          }
        }
        peer.profileId = frame.profileId;
      }
      if (typeof frame.extensionId === 'string' && frame.extensionId.length > 0) {
        peer.extensionId = frame.extensionId;
      }
      return;
    }
    if (frame.type === 'peerResponse') {
      const requestId = Number(frame.requestId);
      const entry = peer.pending.get(requestId);
      if (!entry) return;
      peer.pending.delete(requestId);
      if (frame.success === true) {
        entry.resolve(frame.result);
      } else {
        entry.reject(new Error(typeof frame.error === 'string' ? frame.error : 'Peer request failed'));
      }
    }
  }

  private async handleExternalIpcRequest(
    client: net.Socket,
    req: Record<string, unknown>,
    pqcSession: PqcIpcServerSession | null = null,
  ): Promise<void> {
    const writeLine = (payload: Record<string, unknown>) => {
      writeIpcJson(client, pqcSession, payload);
    };
    const { action, id, ...params } = req;
    if (typeof action !== 'string' || !action.trim()) {
      writeLine({ id, success: false, error: 'IPC request requires a non-empty string action' });
      return;
    }
    try {
      const result = await this.routeIpcAction(action, params);
      writeLine({
        id,
        success: true,
        result,
      });
    } catch (err) {
      writeLine({
        id,
        success: false,
        error: this.sanitizeSensitiveOutput((err as Error).message),
      });
    }
  }

  private async executePeerRequest(
    socket: net.Socket,
    requestId: unknown,
    action: unknown,
    params: Record<string, unknown>,
    pqcSession: PqcIpcClientSession | null = null,
  ): Promise<void> {
    const writeReply = (payload: Record<string, unknown>) => {
      writeIpcJson(socket, pqcSession, { type: 'peerResponse', requestId, ...payload });
    };
    if (typeof action !== 'string' || !action.trim()) {
      writeReply({ success: false, error: 'Peer request requires a non-empty string action' });
      return;
    }
    if (action === GUARDED_OWNERSHIP_PROBE) {
      try {
        const tabId = Number(params.tabId);
        const timeoutMs = Number.isSafeInteger(params.timeoutMs) && Number(params.timeoutMs) > 0
          ? Math.min(Number(params.timeoutMs), ROUTING_PROBE_WAIT_MS)
          : ROUTING_PROBE_WAIT_MS;
        const result = Number.isSafeInteger(tabId) && tabId > 0
          ? await this.probeGuardedTabLocal(tabId, timeoutMs)
          : { exists: false, indeterminate: true, reason: 'invalid tabId' };
        writeReply({ success: true, result: this.sanitizeSensitiveOutput(result) });
      } catch (err) {
        writeReply({ success: false, error: this.sanitizeSensitiveOutput((err as Error).message) });
      }
      return;
    }
    try {
      const result = await this.handleLocalIpcAction(action, params);
      writeReply({ success: true, result });
    } catch (err) {
      writeReply({
        success: false,
        error: this.sanitizeSensitiveOutput((err as Error).message),
      });
    }
  }

  private scheduleLeaderReelection(): void {
    if (this.closed || this.reconnectTimer) return;
    this.role = 'starting';
    const base = Math.min(2000, 20 * 2 ** this.reconnectAttempt);
    const delayMs = base + Math.floor(Math.random() * 100);
    this.reconnectAttempt = Math.min(this.reconnectAttempt + 1, 8);
    this.reconnectTimer = setTimeout(() => {
      this.reconnectTimer = null;
      if (this.closed) return;
      void this.setupIpcOrJoinLeader().catch(() => {
        if (!this.closed) {
          this.scheduleLeaderReelection();
        }
      });
    }, delayMs);
    if (typeof this.reconnectTimer.unref === 'function') {
      this.reconnectTimer.unref();
    }
  }

  private joinLeader(): Promise<void> {
    if (this.closed) {
      return Promise.reject(new Error('Native Host IPC startup was cancelled before joining leader'));
    }
    const socketPath = this.socketPath;
    let pqcClientCfg: PqcClientConfig;
    try {
      pqcClientCfg = loadPqcClientConfig(this.pqcDir);
    } catch (err) {
      return Promise.reject(err);
    }

    return new Promise<void>((resolve, reject) => {
      let registered = false;
      let settled = false;
      let pqcSession: PqcIpcClientSession | null = null;
      const sock = net.connect({ path: socketPath });
      this.connectingLeaderSocket = sock;
      const sentProfileId = this.profileId;
      const sentExtensionId = this.extensionId;

      const clearHandshake = () => {
        if (this.handshakeTimer) {
          clearTimeout(this.handshakeTimer);
          this.handshakeTimer = null;
        }
        if (this.connectingLeaderSocket === sock) {
          this.connectingLeaderSocket = null;
        }
      };

      const cleanupPqc = () => {
        pqcSession?.destroy();
        pqcSession = null;
        if (this.leaderPqcSession) {
          this.leaderPqcSession.destroy();
          this.leaderPqcSession = null;
        }
        pqcClientCfg.clientAuthKp?.destroy();
        if (this.leaderPqcClientCfg === pqcClientCfg) {
          this.leaderPqcClientCfg = null;
        }
      };

      const finishReject = (error: Error) => {
        if (settled) return;
        settled = true;
        clearHandshake();
        cleanupPqc();
        if (!sock.destroyed) sock.destroy();
        reject(error);
      };

      const finishResolve = () => {
        if (settled) return;
        settled = true;
        clearHandshake();
        resolve();
      };

      const handshakeTimer = setTimeout(() => {
        finishReject(new Error(`Native Host socket is already active and did not answer peer registration: ${socketPath}`));
      }, HOST_LOCAL_WAIT_MS);
      if (typeof handshakeTimer.unref === 'function') {
        handshakeTimer.unref();
      }
      this.handshakeTimer = handshakeTimer;

      const sendRegistration = () => {
        writeIpcJson(sock, pqcSession, {
          action: '__registerPeer',
          profileId: this.profileId,
          pid: process.pid,
          extensionId: this.extensionId,
          startedAt: this.startedAt,
        });
      };

      sock.once('connect', () => {
        if (this.closed) {
          finishReject(new Error('Native Host IPC startup was cancelled before peer registration'));
          return;
        }
        if (pqcClientCfg.policy === 'compatibility_local_unix') {
          sendRegistration();
          return;
        }
        try {
          pqcSession = new PqcIpcClientSession(pqcClientCfg);
          sock.write(JSON.stringify(pqcSession.startHandshake()) + '\n');
        } catch (err) {
          finishReject(new Error(`Native Host socket is already active (${(err as Error).message}): ${socketPath}`));
        }
      });

      attachLineReader(
        sock,
        (parsed) => {
          let message = parsed;
          if (pqcSession) {
            if (!pqcSession.isAuthenticated) {
              try {
                const finishMsg = pqcSession.processServerHello(parsed);
                sock.write(JSON.stringify(finishMsg) + '\n');
                sendRegistration();
              } catch (err) {
                finishReject(new Error(`Native Host socket is already active (${(err as Error).message}): ${socketPath}`));
              }
              return;
            }
            try {
              message = pqcSession.decryptIncomingFrame(parsed);
            } catch (err) {
              if (!registered) {
                finishReject(new Error(`Native Host socket is already active (${(err as Error).message}): ${socketPath}`));
              } else {
                sock.destroy(err instanceof Error ? err : new Error(String(err)));
              }
              return;
            }
          }

          if (!registered) {
            if (message.type === 'peerRegistered') {
              registered = true;
              this.role = 'peer';
              this.leaderSocket = sock;
              this.leaderPqcSession = pqcSession;
              this.leaderPqcClientCfg = pqcClientCfg;
              this.reconnectAttempt = 0;
              if (this.profileId !== sentProfileId || this.extensionId !== sentExtensionId) {
                writeIpcJson(sock, pqcSession, {
                  type: 'peerUpdate',
                  profileId: this.profileId,
                  extensionId: this.extensionId,
                });
              }
              finishResolve();
              return;
            }
            const errMsg = typeof message.error === 'string' ? message.error : 'unexpected registration response';
            finishReject(new Error(`Native Host socket is already active (${errMsg}): ${socketPath}`));
            return;
          }

          if (message.type === 'peerRequest') {
            const params = isPlainRecord(message.params) ? message.params : {};
            void this.executePeerRequest(sock, message.requestId, message.action, params, pqcSession);
          }
        },
        () => {
          if (!registered) {
            finishReject(new Error(`Native Host socket is already active and returned invalid registration JSON: ${socketPath}`));
          }
        },
      );

      sock.on('error', (err) => {
        if (!registered) {
          finishReject(new Error(`Native Host socket is already active (${err.message}): ${socketPath}`));
        }
      });

      sock.on('close', () => {
        if (!registered) {
          finishReject(new Error(`Native Host socket is already active and closed peer registration: ${socketPath}`));
          return;
        }
        cleanupPqc();
        if (this.leaderSocket === sock) {
          this.leaderSocket = null;
        }
        if (!this.closed) {
          this.scheduleLeaderReelection();
        }
      });
    });
  }

  private async setupIpcOrJoinLeader(retryOnGoneLeader = true): Promise<void> {
    const socketPath = this.socketPath;
    if (!this.pqcServerConfig) {
      this.pqcServerConfig = loadPqcServerConfig(this.pqcDir, this.autoProvisionPqc);
    }
    ensureSocketDir(socketPath);
    const mode = await prepareSocketPath(socketPath);
    if (this.closed) throw new Error('Native Host IPC startup was cancelled before binding');

    if (mode === 'join') {
      try {
        await this.joinLeader();
        return;
      } catch (error) {
        const msg = (error as Error).message || '';
        if (retryOnGoneLeader && !this.closed && /\b(?:ECONNREFUSED|ENOENT)\b/.test(msg)) {
          return this.setupIpcOrJoinLeader(false);
        }
        throw error;
      }
    }

    try {
      await this.bindLeaderIpcServer();
    } catch (error) {
      const errno = (error as NodeJS.ErrnoException & { code?: string }).code;
      if (errno === 'EADDRINUSE' && !this.closed) {
        try {
          await this.joinLeader();
          return;
        } catch (joinError) {
          const msg = (joinError as Error).message || '';
          if (retryOnGoneLeader && !this.closed && /\b(?:ECONNREFUSED|ENOENT)\b/.test(msg)) {
            return this.setupIpcOrJoinLeader(false);
          }
          throw joinError;
        }
      }
      throw error;
    }
  }

  private bindLeaderIpcServer(): Promise<void> {
    const socketPath = this.socketPath;
    if (this.closed) {
      return Promise.reject(new Error('Native Host IPC startup was cancelled before binding'));
    }
    const serverCfg = this.pqcServerConfig ?? loadPqcServerConfig(this.pqcDir, this.autoProvisionPqc);
    this.pqcServerConfig = serverCfg;

    const server = net.createServer((client) => {
      let peerConn: PeerConnection | null = null;
      let rejectedPeer = false;
      const pqcSession =
        serverCfg.policy === 'cnsa2_strict'
          ? new PqcIpcServerSession(
              serverCfg.serverAuthKp!,
              serverCfg.floor,
              serverCfg.pinnedClientVks,
              serverCfg.policyManifest,
            )
          : null;

      const writePlainLine = (payload: Record<string, unknown>) => {
        if (!client.destroyed && client.writable) {
          client.write(JSON.stringify(payload) + '\n');
        }
      };

      client.on('error', (err) => {
        console.error('IPC client error:', err);
      });
      if (pqcSession) {
        client.once('close', () => {
          pqcSession.destroy();
        });
      }

      attachLineReader(
        client,
        (parsed) => {
          if (rejectedPeer) return;
          let message = parsed;
          if (pqcSession) {
            if (!pqcSession.isAuthenticated) {
              try {
                const reply = pqcSession.handleHandshakeObject(parsed);
                if (reply) writePlainLine(reply);
              } catch (err) {
                rejectedPeer = true;
                writePlainLine({ success: false, error: (err as Error).message });
                client.end();
                client.destroy();
                pqcSession.destroy();
              }
              return;
            }
            try {
              message = pqcSession.decryptIncomingFrame(parsed);
            } catch (err) {
              rejectedPeer = true;
              client.destroy(err instanceof Error ? err : new Error(String(err)));
              pqcSession.destroy();
              return;
            }
          }

          if (peerConn) {
            this.handlePeerControlFrame(peerConn, message);
            return;
          }
          if (message.action === '__registerPeer') {
            peerConn = this.acceptPeerRegistration(client, message, pqcSession);
            if (!peerConn) rejectedPeer = true;
            return;
          }
          void this.handleExternalIpcRequest(client, message, pqcSession);
        },
        () => {
          if (pqcSession && !pqcSession.isAuthenticated) {
            rejectedPeer = true;
            writePlainLine({ success: false, error: 'Invalid IPC JSON payload' });
            client.end();
            client.destroy();
            pqcSession.destroy();
            return;
          }
          if (pqcSession) {
            rejectedPeer = true;
            client.destroy(new Error('Invalid encrypted IPC JSON payload'));
            pqcSession.destroy();
            return;
          }
          writePlainLine({ success: false, error: 'Invalid IPC JSON payload' });
        },
      );
    });
    this.ipcServer = server;

    server.on('error', (err) => {
      console.error('Native Host IPC server error:', err);
    });

    return new Promise<void>((resolve, reject) => {
      let settled = false;
      const resolveStartup = () => {
        if (settled) return;
        settled = true;
        this.rejectIpcStartup = null;
        resolve();
      };
      const rejectStartup = (error: Error) => {
        if (settled) return;
        settled = true;
        this.rejectIpcStartup = null;
        reject(error);
      };
      this.rejectIpcStartup = rejectStartup;
      const handleStartupError = (error: NodeJS.ErrnoException) => {
        try { server.close(); } catch { /* ignore cleanup error */ }
        if (this.ipcServer === server) {
          this.ipcServer = null;
        }
        const wrapped = new Error(`Native Host IPC listener failed: ${error.message}`) as NodeJS.ErrnoException;
        wrapped.code = error.code;
        rejectStartup(wrapped);
      };
      server.once('error', handleStartupError);
      server.listen(socketPath, () => {
        server.removeListener('error', handleStartupError);
        try {
          if (process.platform !== 'win32') {
            fs.chmodSync(socketPath, 0o600);
            const stats = fs.lstatSync(socketPath);
            if (!stats.isSocket()) throw new Error('Native Host IPC path is not a socket');
            this.ipcSocketIdentity = { dev: stats.dev, ino: stats.ino };
          }
        } catch (error) {
          try { server.close(); } catch { /* ignore cleanup error */ }
          if (this.ipcServer === server) this.ipcServer = null;
          rejectStartup(new Error(`Native Host IPC permission setup failed: ${(error as Error).message}`));
          return;
        }
        if (this.closed) {
          try { server.close(); } catch { /* ignore cleanup error */ }
          if (this.ipcServer === server) this.ipcServer = null;
          if (this.ipcSocketIdentity) {
            removeSocketIfOwned(socketPath, this.ipcSocketIdentity);
            this.ipcSocketIdentity = null;
          }
          rejectStartup(new Error('Native Host IPC startup was cancelled after binding'));
          return;
        }
        try {
          this.writePidFile();
        } catch (error) {
          try { server.close(); } catch { /* ignore cleanup error */ }
          if (this.ipcServer === server) this.ipcServer = null;
          if (this.ipcSocketIdentity) {
            removeSocketIfOwned(socketPath, this.ipcSocketIdentity);
            this.ipcSocketIdentity = null;
          }
          rejectStartup(new Error(`Native Host PID file write failed: ${(error as Error).message}`));
          return;
        }
        this.role = 'leader';
        this.reconnectAttempt = 0;
        console.error(`Native Host IPC listening on ${socketPath}`);
        resolveStartup();
      });
    });
  }

  public close() {
    this.closed = true;
    this.role = 'closed';
    if (this.handshakeTimer) {
      clearTimeout(this.handshakeTimer);
      this.handshakeTimer = null;
    }
    if (this.connectingLeaderSocket) {
      if (!this.connectingLeaderSocket.destroyed) {
        this.connectingLeaderSocket.destroy();
      }
      this.connectingLeaderSocket = null;
    }
    if (this.reconnectTimer) {
      clearTimeout(this.reconnectTimer);
      this.reconnectTimer = null;
    }
    this.rejectIpcStartup?.(new Error('Native Host IPC startup was cancelled by close'));
    for (const { reject } of this.pendingRequests.values()) {
      reject(new Error('Native Messaging host is closing'));
    }
    this.pendingRequests.clear();
    if (this.leaderSocket) {
      if (!this.leaderSocket.destroyed) {
        this.leaderSocket.destroy();
      }
      this.leaderSocket = null;
    }
    this.leaderPqcSession?.destroy();
    this.leaderPqcSession = null;
    this.leaderPqcClientCfg?.clientAuthKp?.destroy();
    this.leaderPqcClientCfg = null;
    this.pqcServerConfig?.serverAuthKp?.destroy();
    this.pqcServerConfig = null;
    for (const peer of Array.from(this.peers.values())) {
      this.closePeer(peer, 'Native Messaging leader is closing');
    }
    this.peers.clear();
    for (const guard of this.sensitiveOutputGuards) {
      guard.value = '';
      guard.patterns.fill('');
    }
    this.sensitiveOutputGuards = [];
    if (this.ipcServer) {
      if (typeof (this.ipcServer as any).closeAllConnections === 'function') {
        (this.ipcServer as any).closeAllConnections();
      }
      try { this.ipcServer.close(); } catch { /* listener may not have finished binding */ }
      this.ipcServer = null;
      if (this.ipcSocketIdentity) {
        removeSocketIfOwned(this.socketPath, this.ipcSocketIdentity);
        this.ipcSocketIdentity = null;
      }
    }
    this.removePidFile();
    process.stdin.pause();
    process.stdin.removeAllListeners('data');
    process.stdin.removeAllListeners('end');
    process.stdin.removeAllListeners('error');
  }
}

// Instantiate native host if launched directly
const isMain = /(?:^|[\\/])native-host\.(?:js|ts)$/.test(process.argv[1] || '');
if (isMain) {
  const host = new NativeMessagingHost();

  void host.ready.catch((error) => {
    console.error(`Native Messaging host startup failed: ${(error as Error).message}`);
    host.close();
    process.exitCode = 1;
  });

  // Exit is guaranteed even if cleanup throws: a shutdown that never reached
  // process.exit() left signal-proof hosts alive holding the IPC socket.
  //
  // NOTE: this cannot rescue a wedged event loop. Registering a JS signal
  // handler replaces the default terminate action, so if the loop stops
  // turning the handler never runs and SIGTERM is swallowed entirely. Only
  // SIGKILL, or the watchdog's escalation (scripts/watchdog), recovers that.
  const shutdown = (signal: string) => {
    try {
      host.close();
    } catch (error) {
      console.error(`Native Messaging host shutdown cleanup failed on ${signal}:`, error);
    } finally {
      process.exit(0);
    }
  };

  process.on('SIGINT', () => shutdown('SIGINT'));
  process.on('SIGTERM', () => shutdown('SIGTERM'));
}
