/**
 * Native Messaging IPC tests for the Pi extension (src/index.ts -> chrome-controller binary).
 *
 * Tests real subprocess execution of the Rust bridge binary against:
 * - compatibility Unix socket servers (for fault injection: partial/invalid JSON, timeouts, EPIPE, split UTF-8),
 * - an isolated loopback HTTP relay tracker (to prove when fallback is or is not invoked), and
 * - a live `chrome-controller native-host` process speaking full CNSA 2.0 PQC with a scripted Chrome child.
 *
 * Run: npx tsx --test src/index-ipc.test.ts
 */

import test from 'node:test';
import assert from 'node:assert/strict';
import { execFileSync, spawn, type ChildProcess } from 'node:child_process';
import fs from 'node:fs';
import http from 'node:http';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import type { ExtensionAPI } from '@earendil-works/pi-coding-agent';
import { resolveChromeControllerBinary } from '../scripts/binary-path.js';
import chromeControllerPiExtension from './index.ts';

const RUST_BIN = resolveChromeControllerBinary();
const TEST_API_KEY = 'test-key-0123456789abcdef01234567';
const IPC_TIMEOUT_MS = 1000;
const HEALTH_CHROME_WAIT_MS = (
  JSON.parse(
    execFileSync(RUST_BIN, ['call', '--op', 'chrome-wait'], {
      input: JSON.stringify({ action: 'queryTabs', params: {} }),
      encoding: 'utf8',
    }),
  ) as { healthChromeWaitMs: number }
).healthChromeWaitMs;

const ENV_KEYS = [
  'CHROME_CONTROLLER_SOCKET',
  'CHROME_CONTROLLER_URL',
  'CHROME_CONTROLLER_ALLOW_RELAY',
  'CHROME_CONTROLLER_API_KEY',
  'CHROME_CONTROLLER_INSTANCE',
  'CHROME_CONTROLLER_PQC_DIR',
  'CHROME_CONTROLLER_IPC_POLICY',
  'HTTP_PORT',
  'API_KEY',
] as const;

const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'pi-ipc-'));
const emptyPqcDir = path.join(tmpDir, 'empty-pqc');
fs.mkdirSync(emptyPqcDir, { recursive: true });
fs.chmodSync(emptyPqcDir, 0o700);
const savedEnv = Object.fromEntries(ENV_KEYS.map((key) => [key, process.env[key]]));

let socketCounter = 0;
let relayServer: http.Server | undefined;
let relayPort = 0;
let relayCalls: string[] = [];
const cleanups = new Set<() => Promise<void>>();

test.before(async () => {
  relayServer = http.createServer((req, res) => {
    relayCalls.push(req.url ?? '/');
    res.writeHead(200, { 'Content-Type': 'application/json' });
    res.end(JSON.stringify({ success: true, result: 'from-relay', extensionConnected: true }));
  });
  await new Promise<void>((resolve) => relayServer!.listen(0, '127.0.0.1', resolve));
  relayPort = (relayServer.address() as { port: number }).port;
});

test.beforeEach(() => {
  for (const key of ENV_KEYS) delete process.env[key];
  process.env.CHROME_CONTROLLER_INSTANCE = `pi-ipc-test-${process.pid}`;
  process.env.CHROME_CONTROLLER_IPC_POLICY = 'compatibility-local-unix';
  process.env.CHROME_CONTROLLER_PQC_DIR = emptyPqcDir;
  relayCalls = [];
});

test.afterEach(async () => {
  await Promise.all([...cleanups].map((fn) => fn()));
  cleanups.clear();
});

test.after(async () => {
  if (relayServer) {
    await new Promise<void>((resolve) => relayServer!.close(() => resolve()));
  }
  for (const key of ENV_KEYS) {
    if (savedEnv[key] === undefined) delete process.env[key];
    else process.env[key] = savedEnv[key];
  }
  fs.rmSync(tmpDir, { recursive: true, force: true });
});

function allowRelay(): void {
  process.env.CHROME_CONTROLLER_ALLOW_RELAY = '1';
  process.env.HTTP_PORT = String(relayPort);
  process.env.CHROME_CONTROLLER_API_KEY = TEST_API_KEY;
}

type FakeHost = {
  socketPath: string;
  requests: Record<string, unknown>[];
  clientEnds: () => number;
  close: () => Promise<void>;
};

async function startCompatHost(
  onRequest: (request: Record<string, unknown>, socket: net.Socket, rawBuffer?: Buffer) => void,
): Promise<FakeHost> {
  const socketPath = path.join(tmpDir, `h${socketCounter++}.sock`);
  const requests: Record<string, unknown>[] = [];
  const sockets = new Set<net.Socket>();
  let clientEnds = 0;

  const server = net.createServer({ allowHalfOpen: true }, (socket) => {
    sockets.add(socket);
    socket.on('end', () => { clientEnds++; });
    socket.on('close', () => sockets.delete(socket));
    socket.on('error', () => {});
    let buf = Buffer.alloc(0);
    socket.on('data', (chunk: Buffer) => {
      buf = Buffer.concat([buf, chunk]);
      while (true) {
        const nl = buf.indexOf(0x0a);
        if (nl < 0) break;
        const line = buf.subarray(0, nl).toString('utf8');
        buf = buf.subarray(nl + 1);
        const parsed = JSON.parse(line) as Record<string, unknown>;
        requests.push(parsed);
        onRequest(parsed, socket, buf);
      }
    });
  });

  await new Promise<void>((resolve) => server.listen(socketPath, resolve));
  if (process.platform !== 'win32') fs.chmodSync(socketPath, 0o600);
  process.env.CHROME_CONTROLLER_SOCKET = socketPath;
  const close = () =>
    new Promise<void>((resolve) => {
      for (const s of sockets) s.destroy();
      server.close(() => resolve());
    });
  cleanups.add(close);
  return { socketPath, requests, clientEnds: () => clientEnds, close };
}

type Tool = { execute: (...args: unknown[]) => Promise<{ content: Array<{ text: string }> }> };

function loadTools(ipcTimeoutMs = IPC_TIMEOUT_MS): Record<string, Tool> {
  const tools: Record<string, Tool> = {};
  const pi = { registerTool: (tool: Tool & { name: string }) => { tools[tool.name] = tool; } };
  chromeControllerPiExtension(pi as unknown as ExtensionAPI, { ipcTimeoutMs });
  return tools;
}

function parsed(result: { content: Array<{ text: string }> }): Record<string, unknown> {
  return JSON.parse(result.content[0].text) as Record<string, unknown>;
}

async function staleSocket(): Promise<string> {
  const livePath = path.join(tmpDir, `live${socketCounter++}.sock`);
  const stalePath = path.join(tmpDir, `stale${socketCounter++}.sock`);
  const server = net.createServer();
  await new Promise<void>((resolve) => server.listen(livePath, resolve));
  if (process.platform !== 'win32') fs.chmodSync(livePath, 0o600);
  fs.linkSync(livePath, stalePath);
  if (process.platform !== 'win32') fs.chmodSync(stalePath, 0o600);
  await new Promise<void>((resolve) => server.close(() => resolve()));
  return stalePath;
}

// ── Connect failures: the only case that may use the relay ───────────────────

test('connect failure without relay permission reports NATIVE_IPC_UNAVAILABLE and never touches the relay', async () => {
  process.env.CHROME_CONTROLLER_SOCKET = path.join(tmpDir, 'missing.sock');
  const tools = loadTools();
  await assert.rejects(
    () => tools['chrome_create_tab'].execute('c1', { url: 'https://example.com' }, undefined),
    (err: Error) => {
      assert.match(err.message, /^NATIVE_IPC_UNAVAILABLE: /);
      assert.ok(err.message.includes('missing.sock'));
      return true;
    },
  );
  assert.deepEqual(relayCalls, []);
});

test('connect failure with relay permission falls back to the relay', async () => {
  process.env.CHROME_CONTROLLER_SOCKET = path.join(tmpDir, 'missing.sock');
  allowRelay();
  const result = parsed(await loadTools()['chrome_create_tab'].execute('c1', { url: 'https://example.com' }, undefined));
  assert.equal(result.result, 'from-relay');
  assert.equal(relayCalls.length, 1);
});

test('a stale socket file (ECONNREFUSED) falls back only when relay is allowed', async () => {
  process.env.CHROME_CONTROLLER_SOCKET = await staleSocket();
  await assert.rejects(
    () => loadTools()['chrome_query_tabs'].execute('c1', {}, undefined),
    { message: /^NATIVE_IPC_UNAVAILABLE: / },
  );
  assert.deepEqual(relayCalls, []);

  allowRelay();
  const result = parsed(await loadTools()['chrome_query_tabs'].execute('c2', { mode: 'full' }, undefined));
  assert.equal(result.result, 'from-relay');
  assert.equal(relayCalls.length, 1);
});

test('relay fallback needs CHROME_CONTROLLER_ALLOW_RELAY to be exactly "1"', async () => {
  process.env.CHROME_CONTROLLER_SOCKET = path.join(tmpDir, 'missing.sock');
  process.env.CHROME_CONTROLLER_API_KEY = TEST_API_KEY;
  for (const value of ['0', 'true', '']) {
    process.env.CHROME_CONTROLLER_ALLOW_RELAY = value;
    await assert.rejects(
      () => loadTools()['chrome_query_tabs'].execute('c1', {}, undefined),
      { message: /^NATIVE_IPC_UNAVAILABLE: / },
      `CHROME_CONTROLLER_ALLOW_RELAY=${JSON.stringify(value)} must not enable relay`,
    );
  }
  assert.deepEqual(relayCalls, []);
});

test('HTTP_PORT alone enables relay fallback to that port', async () => {
  process.env.CHROME_CONTROLLER_SOCKET = path.join(tmpDir, 'missing.sock');
  process.env.HTTP_PORT = String(relayPort);
  process.env.CHROME_CONTROLLER_API_KEY = TEST_API_KEY;
  const result = parsed(await loadTools()['chrome_query_tabs'].execute('c1', { mode: 'full' }, undefined));
  assert.equal(result.result, 'from-relay');
  assert.equal(relayCalls.length, 1);
});

test('a numeric socket path is treated as a path, never as a TCP port', async () => {
  process.env.CHROME_CONTROLLER_SOCKET = '99999';
  await assert.rejects(
    () => loadTools()['chrome_query_tabs'].execute('c1', {}, undefined),
    { message: /^NATIVE_IPC_UNAVAILABLE: / },
  );
});

// ── Failures after the request reached the host: never replayed ──────────────

test('a host that accepts but never answers reports NATIVE_IPC_TIMEOUT and is not replayed over the relay', async () => {
  const host = await startCompatHost(() => {});
  allowRelay();
  const started = Date.now();
  await assert.rejects(
    () => loadTools()['chrome_click'].execute('c1', { tabId: 7, selector: '#buy' }, undefined),
    (err: Error) => {
      assert.match(err.message, /^NATIVE_IPC_TIMEOUT: /);
      assert.match(err.message, new RegExp(`within ${IPC_TIMEOUT_MS}ms`));
      assert.match(err.message, /npm run watchdog/);
      assert.match(err.message, /not retried/);
      return true;
    },
  );
  assert.ok(Date.now() - started >= IPC_TIMEOUT_MS - 30);
  assert.equal(host.requests.length, 1);
  assert.deepEqual(relayCalls, []);
});

test('an unparseable host answer reports NATIVE_IPC_PROTOCOL_ERROR and is not replayed', async () => {
  const host = await startCompatHost((_req, socket) => socket.write('not json\n'));
  allowRelay();
  await assert.rejects(
    () => loadTools()['chrome_fill'].execute('c1', { tabId: 7, selector: '#q', value: 'x' }, undefined),
    { message: /^NATIVE_IPC_PROTOCOL_ERROR: .*unparseable/ },
  );
  assert.equal(host.requests.length, 1);
  assert.deepEqual(relayCalls, []);
});

for (const answer of ['null', '[]', '42', '"ok"', 'true']) {
  test(`a JSON answer that is not an object (${answer}) is a protocol error`, async () => {
    await startCompatHost((_req, socket) => socket.write(answer + '\n'));
    await assert.rejects(
      () => loadTools()['chrome_query_tabs'].execute('c1', {}, undefined),
      { message: /^NATIVE_IPC_PROTOCOL_ERROR: .*not a JSON object.*not retried/ },
    );
  });
}

test('a host that exits mid-request fails fast with NATIVE_IPC_PROTOCOL_ERROR', async () => {
  await startCompatHost((_req, socket) => socket.end());
  allowRelay();
  const started = Date.now();
  await assert.rejects(
    () => loadTools()['chrome_create_tab'].execute('c1', { url: 'https://example.com' }, undefined),
    /NATIVE_IPC_PROTOCOL_ERROR: .*closed the connection without answering/,
  );
  assert.ok(Date.now() - started < IPC_TIMEOUT_MS / 2);
  assert.deepEqual(relayCalls, []);
});

test('a partial answer followed by close or immediate full answer works as specified', async () => {
  await startCompatHost((_req, socket) => socket.end('{"success":tr'));
  await assert.rejects(
    () => loadTools()['chrome_query_tabs'].execute('c1', {}, undefined),
    /NATIVE_IPC_PROTOCOL_ERROR/,
  );

  await startCompatHost((_req, socket) => socket.end(JSON.stringify({ success: true, result: 'last words' }) + '\n'));
  const ok = parsed(await loadTools()['chrome_query_tabs'].execute('c2', { mode: 'full' }, undefined));
  assert.equal(ok.result, 'last words');

  await startCompatHost((_req, socket) => {
    socket.write(
      JSON.stringify({ success: true, result: 'first' }) +
        '\n' +
        JSON.stringify({ success: true, result: 'second' }) +
        '\n',
    );
  });
  const firstOnly = parsed(await loadTools()['chrome_query_tabs'].execute('c3', { mode: 'full' }, undefined));
  assert.equal(firstOnly.result, 'first');
});

test('a connection dropped while writing 8 MB is a protocol error and not replayed', async () => {
  const socketPath = path.join(tmpDir, 'reset.sock');
  const server = net.createServer((socket) => {
    socket.on('error', () => {});
    setTimeout(() => socket.destroy(), 30);
  });
  await new Promise<void>((resolve) => server.listen(socketPath, resolve));
  if (process.platform !== 'win32') fs.chmodSync(socketPath, 0o600);
  cleanups.add(() => new Promise<void>((resolve) => server.close(() => resolve())));
  process.env.CHROME_CONTROLLER_SOCKET = socketPath;
  allowRelay();

  await assert.rejects(
    () =>
      loadTools(5000)['chrome_type_text'].execute(
        'c1',
        { tabId: 1, text: 'x'.repeat(8 * 1024 * 1024), instant: true },
        undefined,
      ),
    (err: Error) => {
      assert.match(err.message, /^NATIVE_IPC_PROTOCOL_ERROR: /);
      return true;
    },
  );
  assert.deepEqual(relayCalls, []);
});

// ── Successful round-trips & chunking ───────────────────────────────────────

test('client closes its side cleanly after receiving an answer', async () => {
  const host = await startCompatHost((_req, socket) => socket.write(JSON.stringify({ success: true, result: [] }) + '\n'));
  await loadTools()['chrome_query_tabs'].execute('c1', {}, undefined);
  for (let i = 0; i < 50 && host.clientEnds() === 0; i++) {
    await new Promise((r) => setTimeout(r, 10));
  }
  assert.equal(host.clientEnds(), 1);
});

test('a 16 MB multi-megabyte answer is read linearly well within timeout', async () => {
  const frame = 'A'.repeat(16 * 1024 * 1024);
  await startCompatHost((_req, socket) => {
    socket.write(JSON.stringify({ success: true, result: frame }) + '\n');
  });
  const started = Date.now();
  const result = parsed(await loadTools(3000)['chrome_query_tabs'].execute('c1', { mode: 'full' }, undefined));
  assert.equal((result.result as string).length, frame.length);
  assert.ok(Date.now() - started < 3000, `took ${Date.now() - started}ms`);
});

test('host success:false answers are returned unchanged and queryTabs short strips extras', async () => {
  const host = await startCompatHost((req, socket) => {
    const body =
      req.action === 'createTab'
        ? { success: false, error: 'The extensions gallery cannot be scripted.' }
        : { success: true, result: [{ id: 3, title: 't', url: 'u', active: true, windowId: 1, extra: 1 }] };
    socket.write(JSON.stringify(body) + '\n');
  });
  allowRelay();
  const tools = loadTools();
  const rejected = parsed(await tools['chrome_create_tab'].execute('c1', { url: 'https://chromewebstore.google.com' }, undefined));
  assert.deepEqual(rejected, { success: false, error: 'The extensions gallery cannot be scripted.' });
  const tabs = parsed(await tools['chrome_query_tabs'].execute('c2', {}, undefined));
  assert.deepEqual(tabs.result, [{ id: 3, title: 't', url: 'u', active: true, windowId: 1 }]);
  assert.deepEqual(host.requests.map((r) => r.action), ['createTab', 'queryTabs']);
  assert.deepEqual(relayCalls, []);
});

test('multibyte UTF-8 split across chunks and multi-chunk JSON decode intact', async () => {
  const title = 'Привет 🌍 世界';
  await startCompatHost((_req, socket) => {
    const bytes = Buffer.from(JSON.stringify({ success: true, result: [{ id: 1, title }] }) + '\n', 'utf8');
    const split = bytes.indexOf(Buffer.from('🌍', 'utf8')) + 2;
    socket.write(bytes.subarray(0, split));
    setTimeout(() => { if (!socket.destroyed) socket.write(bytes.subarray(split)); }, 20);
  });
  const result = parsed(await loadTools()['chrome_query_tabs'].execute('c1', { mode: 'full' }, undefined));
  assert.deepEqual(result.result, [{ id: 1, title }]);
});

test('CHROME_CONTROLLER_URL skips non-sensitive IPC even when a host is listening', async () => {
  const host = await startCompatHost((_req, socket) => {
    socket.write(JSON.stringify({ success: true, result: 'from-ipc' }) + '\n');
  });
  process.env.CHROME_CONTROLLER_URL = `http://127.0.0.1:${relayPort}`;
  process.env.CHROME_CONTROLLER_API_KEY = TEST_API_KEY;
  const result = parsed(await loadTools()['chrome_query_tabs'].execute('c1', { mode: 'full' }, undefined));
  assert.equal(result.result, 'from-relay');
  assert.equal(host.requests.length, 0);
});

// ── Health ───────────────────────────────────────────────────────────────────

test('health probes hostPing first, short-circuits locks/quarantine, and never switches to relay', async () => {
  const host = await startCompatHost((req, socket) => {
    if (req.action === 'hostPing') {
      socket.write(JSON.stringify({ success: true, result: { pong: true, chromeConnected: true } }) + '\n');
    } else {
      socket.write(JSON.stringify({ success: true, result: [] }) + '\n');
    }
  });
  const ok = parsed(await loadTools()['chrome_controller_health'].execute('c1', {}, undefined));
  assert.deepEqual(ok, { success: true, extensionConnected: true, mode: 'NativeMessagingIPC' });
  assert.deepEqual(host.requests, [
    { action: 'hostPing', id: 1 },
    { action: 'queryTabs', timeoutMs: HEALTH_CHROME_WAIT_MS },
  ]);
  assert.deepEqual(relayCalls, []);

  const refusing = await startCompatHost((req, socket) => {
    if (req.action === 'hostPing') {
      socket.write(
        JSON.stringify({
          success: true,
          result: { pong: true, chromeConnected: true, sensitiveExtractionInProgress: true, browserOutputQuarantined: false },
        }) + '\n',
      );
    } else {
      socket.write(JSON.stringify({ success: false, error: 'queryTabs must not run while locked' }) + '\n');
    }
  });
  allowRelay();
  const merged = parsed(await loadTools()['chrome_controller_health'].execute('c2', {}, undefined));
  assert.deepEqual(merged, {
    success: false,
    mode: 'NativeMessagingIPC',
    error: 'Browser output is locked during guarded extraction',
    extensionConnected: true,
    sensitiveExtractionInProgress: true,
    browserOutputQuarantined: false,
  });
  assert.deepEqual(refusing.requests.map((r) => r.action), ['hostPing']);
  assert.deepEqual(relayCalls, []);
});

test('health handles hostPing failure, wedged host timeout, and allowed missing-host fallback', async () => {
  await startCompatHost((req, socket) => {
    if (req.action === 'hostPing') socket.destroy();
    else socket.write(JSON.stringify({ success: false }) + '\n');
  });
  allowRelay();
  const closedErr = parsed(await loadTools()['chrome_controller_health'].execute('c1', {}, undefined));
  assert.deepEqual(closedErr, {
    success: false,
    hostState: 'error',
    extensionConnected: false,
    mode: 'NativeMessagingIPC',
    error: 'Host closed connection without answering hostPing.',
  });
  assert.deepEqual(relayCalls, []);

  await startCompatHost(() => {});
  allowRelay();
  await assert.rejects(() => loadTools()['chrome_controller_health'].execute('c2', {}, undefined), /NATIVE_IPC_TIMEOUT/);
  assert.deepEqual(relayCalls, []);

  process.env.CHROME_CONTROLLER_SOCKET = path.join(tmpDir, 'missing-health.sock');
  delete process.env.CHROME_CONTROLLER_ALLOW_RELAY;
  delete process.env.HTTP_PORT;
  await assert.rejects(
    () => loadTools()['chrome_controller_health'].execute('c3', {}, undefined),
    { message: /^NATIVE_IPC_UNAVAILABLE: / },
  );
  assert.deepEqual(relayCalls, []);

  allowRelay();
  const relayHealth = parsed(await loadTools()['chrome_controller_health'].execute('c4', {}, undefined));
  assert.equal(relayHealth.extensionConnected, true);
  assert.deepEqual(relayCalls, ['/health']);
});

// ── Abort, validation, budget, sensitivity, profileId ────────────────────────

test('abort signal cancels immediately before start or mid-request without relay replay', async () => {
  const host = await startCompatHost(() => {});
  allowRelay();

  const already = new AbortController();
  already.abort();
  await assert.rejects(
    () => loadTools()['chrome_click'].execute('c1', { tabId: 7, selector: '#buy' }, already.signal),
    { name: 'AbortError' },
  );
  assert.equal(host.requests.length, 0);
  assert.deepEqual(relayCalls, []);

  const mid = new AbortController();
  const started = Date.now();
  const pending = loadTools()['chrome_click'].execute('c2', { tabId: 7, selector: '#buy' }, mid.signal);
  while (host.requests.length === 0) await new Promise((r) => setTimeout(r, 5));
  mid.abort();
  await assert.rejects(pending, { name: 'AbortError' });
  assert.ok(Date.now() - started < IPC_TIMEOUT_MS);
  assert.deepEqual(relayCalls, []);
});

test('invalid ipcTimeoutMs is rejected on extension load', () => {
  const pi = { registerTool: () => {} } as unknown as ExtensionAPI;
  for (const bad of [0, -1, 1.5, Number.NaN, Number.POSITIVE_INFINITY, 2 ** 31]) {
    assert.throws(() => chromeControllerPiExtension(pi, { ipcTimeoutMs: bad }), RangeError, String(bad));
  }
  assert.doesNotThrow(() => chromeControllerPiExtension(pi, { ipcTimeoutMs: 2 ** 31 - 1 }));
});

test('chrome_batch budget, over-cap typing refusal, sensitive IPC pinning, and profileId filtering', async () => {
  const host = await startCompatHost((req, socket) => {
    if (req.action === 'queryTabs') {
      socket.write(
        JSON.stringify({
          success: true,
          result: [{ id: 1, title: 'T', url: 'https://a.test', active: true, windowId: 2, profileId: 'prof_1', extra: 'drop' }],
        }) + '\n',
      );
      return;
    }
    socket.write(JSON.stringify({ success: true, result: { ok: true } }) + '\n');
  });
  allowRelay();
  const tools = loadTools();

  const batch = parsed(
    await tools['chrome_batch'].execute(
      'c1',
      { mode: 'sequential', stopOnError: true, actions: [{ action: 'queryTabs' }] },
      undefined,
    ),
  );
  assert.equal(batch.success, true);
  assert.equal(host.requests[0].requestTimeoutMs, 16000);

  await assert.rejects(
    () => tools['chrome_type_text'].execute('c2', { tabId: 1, text: 'x'.repeat(5000) }, undefined),
    /batch needs at least \d+ms of Chrome time, beyond the 120000ms limit/,
  );
  assert.deepEqual(relayCalls, []);

  // Sensitive requests never skip IPC for CHROME_CONTROLLER_URL and never fall back when down.
  process.env.CHROME_CONTROLLER_URL = `http://127.0.0.1:${relayPort}`;
  process.env.CHROME_CONTROLLER_API_KEY = TEST_API_KEY;
  const sensitive = parsed(
    await tools['chrome_batch'].execute(
      'c3',
      { mode: 'sequential', actions: [{ action: 'extractSecretGuarded', tabId: 1 }], stopOnError: true },
      undefined,
    ),
  );
  assert.equal(sensitive.success, true);
  assert.deepEqual(relayCalls, []);

  delete process.env.CHROME_CONTROLLER_URL;
  const tabs = parsed(await tools['chrome_query_tabs'].execute('c4', { profileId: 'prof_1' }, undefined));
  assert.deepEqual(tabs.result, [{ id: 1, title: 'T', url: 'https://a.test', active: true, windowId: 2, profileId: 'prof_1' }]);
  await tools['chrome_click'].execute('c5', { tabId: 1, selector: '#go', profileId: '' }, undefined);
  assert.equal(host.requests[host.requests.length - 1].profileId, '');

  process.env.CHROME_CONTROLLER_URL = `http://127.0.0.1:${relayPort}`;
  process.env.CHROME_CONTROLLER_SOCKET = path.join(tmpDir, 'missing-sensitive.sock');
  await assert.rejects(
    () =>
      tools['chrome_batch'].execute(
        'c6',
        { mode: 'sequential', actions: [{ action: 'injectSecretGuarded', tabId: 1 }], stopOnError: true },
        undefined,
      ),
    /This action carries sensitive data and is never sent over the relay/,
  );
  assert.deepEqual(relayCalls, []);
});

// ── Live CNSA 2.0 PQC round-trip via `chrome-controller native-host` ─────────

test('live CNSA 2.0 PQC round-trip: Pi -> Rust call -> Rust native-host -> Chrome LE framing', async () => {
  const pqcDir = path.join(tmpDir, 'live-pqc');
  const sockPath = path.join(tmpDir, 'live-host.sock');
  execFileSync(RUST_BIN, ['pqc-setup', 'init', '--pqc-dir', pqcDir], { stdio: 'pipe' });

  delete process.env.CHROME_CONTROLLER_IPC_POLICY;
  process.env.CHROME_CONTROLLER_PQC_DIR = pqcDir;
  process.env.CHROME_CONTROLLER_SOCKET = sockPath;

  const hostProc: ChildProcess = spawn(RUST_BIN, ['native-host'], {
    stdio: ['pipe', 'pipe', 'pipe'],
    env: {
      ...process.env,
      CHROME_CONTROLLER_PQC_DIR: pqcDir,
      CHROME_CONTROLLER_SOCKET: sockPath,
    },
  });
  cleanups.add(
    () =>
      new Promise<void>((resolve) => {
        hostProc.kill('SIGKILL');
        hostProc.once('close', () => resolve());
      }),
  );

  // Scripted Chrome Native Messaging responder speaking 4-byte LE framed JSON on stdin/stdout.
  let outBuf = Buffer.alloc(0);
  hostProc.stdout!.on('data', (chunk: Buffer) => {
    outBuf = Buffer.concat([outBuf, chunk]);
    while (outBuf.length >= 4) {
      const len = outBuf.readUInt32LE(0);
      if (outBuf.length < 4 + len) break;
      const body = outBuf.subarray(4, 4 + len).toString('utf8');
      outBuf = outBuf.subarray(4 + len);
      const req = JSON.parse(body) as { id?: number; action?: string };
      const reply = { id: req.id, result: { livePqc: true, echoAction: req.action } };
      const json = Buffer.from(JSON.stringify(reply), 'utf8');
      const hdr = Buffer.alloc(4);
      hdr.writeUInt32LE(json.length, 0);
      hostProc.stdin!.write(Buffer.concat([hdr, json]));
    }
  });

  // Wait for native-host socket to appear
  for (let i = 0; i < 200 && !fs.existsSync(sockPath); i++) {
    await new Promise((r) => setTimeout(r, 25));
  }
  assert.ok(fs.existsSync(sockPath), 'native-host socket should be created');

  const tools = loadTools(5000);
  const res = parsed(await tools['chrome_query_tabs'].execute('live_1', { mode: 'full' }, undefined));
  assert.equal(res.success, true);
  assert.deepEqual(res.result, { livePqc: true, echoAction: 'queryTabs' });
});

test('pi_bridge rejects ipcTimeoutMs 0, strips op/ipcTimeoutMs, and filters null tabId/profileId', async () => {
  const zeroFlag = await new Promise<number | null>((resolve) => {
    const p = spawn(RUST_BIN, ['call', '--op', 'health', '--ipc-timeout-ms', '0'], { stdio: ['pipe', 'pipe', 'pipe'] });
    p.stdin.end('{}');
    p.once('close', (code) => resolve(code));
  });
  assert.equal(zeroFlag, 2);

  const zeroJson = await new Promise<number | null>((resolve) => {
    const p = spawn(RUST_BIN, ['call', '--op', 'health'], { stdio: ['pipe', 'pipe', 'pipe'] });
    p.stdin.end(JSON.stringify({ ipcTimeoutMs: 0 }));
    p.once('close', (code) => resolve(code));
  });
  assert.equal(zeroJson, 2);

  const host = await startCompatHost((_req, socket) => {
    socket.write(JSON.stringify({ success: true, result: { ok: true } }) + '\n');
  });

  await new Promise<void>((resolve, reject) => {
    const p = spawn(RUST_BIN, ['call'], { stdio: ['pipe', 'pipe', 'pipe'], env: process.env });
    p.stdin.end(JSON.stringify({ op: 'request', ipcTimeoutMs: 1000, action: 'queryTabs' }));
    p.once('close', (code) => (code === 0 ? resolve() : reject(new Error(`exit ${code}`))));
  });
  assert.equal(host.requests[0].op, undefined);
  assert.equal(host.requests[0].ipcTimeoutMs, undefined);

  await new Promise<void>((resolve, reject) => {
    const p = spawn(RUST_BIN, ['call', '--op', 'extract-content'], { stdio: ['pipe', 'pipe', 'pipe'], env: process.env });
    p.stdin.end(JSON.stringify({ args: { tabId: null, profileId: null } }));
    p.once('close', (code) => (code === 0 ? resolve() : reject(new Error(`exit ${code}`))));
  });
  assert.equal('tabId' in host.requests[1], false);
  assert.equal('profileId' in host.requests[1], false);
});
