/**
 * Unit tests for the MCP server (src/mcp.ts).
 *
 * Run: npx tsx --test src/mcp.test.ts
 */

import test from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import * as net from 'node:net';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { PassThrough } from 'node:stream';
import {
  readDiscovery,
  getConfig,
  sendCommand,
  buildMouseBatch,
  buildTypeTextBatch,
  buildHealthReport,
  handleMcpToolCall,
  HOST_STATE_REMEDIATION,
  HEALTH_PROBE_TIMEOUT_MS,
  HEALTH_CHROME_WAIT_MS,
  HostRejectedError,
  MCP_TOOLS,
  createMcpMessageHandler,
  startStdioMcpServer,
  type IpcError,
} from './mcp.js';
import { removeDiscovery, writeDiscovery } from './discovery.js';
import { execFileSync, spawn } from 'node:child_process';
import { createChromeControllerServer, ALLOWED_BATCH_ACTIONS, BATCH_CDP_METHODS } from './server.js';
import { Client } from '@modelcontextprotocol/sdk/client/index.js';
import { StdioClientTransport } from '@modelcontextprotocol/sdk/client/stdio.js';
import { WebSocket } from 'ws';
import { setEnv, startLargeAnswerHost, startScriptedChrome } from '../test/scripted-chrome.ts';
import { loadPqcServerConfig, PqcIpcServerSession, type PqcServerConfig } from './pqc-ipc.js';
import {
  attachPqcFakeServer,
  createTestPqcEnv,
  warmupTestPqc,
  type PqcFakeResponder,
  type TestPqcEnv,
} from '../test/pqc-test-helper.ts';

const TEST_API_KEY = 'test-key-0123456789abcdef01234567';

let mcpPqcEnv: TestPqcEnv | null = null;
let mcpPqcCfg: PqcServerConfig | null = null;
let prevMcpPqcDir: string | undefined;

test.before(() => {
  prevMcpPqcDir = process.env.CHROME_CONTROLLER_PQC_DIR;
  mcpPqcEnv = createTestPqcEnv('mcp-pqc-');
  process.env.CHROME_CONTROLLER_PQC_DIR = mcpPqcEnv.pqcDir;
  warmupTestPqc(mcpPqcEnv.pqcDir);
  mcpPqcCfg = loadPqcServerConfig(mcpPqcEnv.pqcDir, false);
});

test.after(() => {
  mcpPqcCfg?.serverAuthKp?.destroy();
  mcpPqcCfg = null;
  if (prevMcpPqcDir === undefined) delete process.env.CHROME_CONTROLLER_PQC_DIR;
  else process.env.CHROME_CONTROLLER_PQC_DIR = prevMcpPqcDir;
  mcpPqcEnv?.cleanup();
  mcpPqcEnv = null;
});

function testDiscovery(httpPort: number, apiKey = TEST_API_KEY) {
  return {
    httpPort,
    wsPort: httpPort === 65535 ? 65534 : httpPort + 1,
    apiKey,
    pid: process.pid,
    startedAt: new Date().toISOString(),
  };
}

// ── readDiscovery tests ──────────────────────────────────────────────────────

test('readDiscovery returns null for non-existent file', () => {
  const result = readDiscovery('nonexistent-instance');
  assert.strictEqual(result, null);
});

test('readDiscovery returns parsed data for valid file', () => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'mcp-test-'));
  const instancePath = path.join(tmpDir, 'test-discovery.json');
  const discoveryData = testDiscovery(9999);
  fs.writeFileSync(instancePath, JSON.stringify(discoveryData));

  // Monkey-patch DISCOVERY_DIR indirectly: we can't, so write to actual ~/.chrome-controller
  const testInstance = 'mcp-test-' + process.pid + '-' + Date.now();
  writeDiscovery(testInstance, discoveryData);

  try {
    const result = readDiscovery(testInstance);
    assert.deepStrictEqual(result, discoveryData);
  } finally {
    removeDiscovery(testInstance);
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

test('readDiscovery returns null for malformed JSON', () => {
  const testInstance = 'mcp-test-malformed-' + process.pid + '-' + Date.now();
  const discoveryDir = path.join(os.homedir(), '.chrome-controller');
  fs.mkdirSync(discoveryDir, { recursive: true, mode: 0o700 });
  fs.writeFileSync(path.join(discoveryDir, `${testInstance}.json`), 'not-json{{{', { mode: 0o600 });

  try {
    const result = readDiscovery(testInstance);
    assert.strictEqual(result, null);
  } finally {
    fs.rmSync(path.join(discoveryDir, `${testInstance}.json`), { force: true });
  }
});

// ── getConfig tests ─────────────────────────────────────────────────────────

test('getConfig fails closed when no env or private discovery exists', () => {
  const origHttpPort = process.env.HTTP_PORT;
  const origApiKey = process.env.API_KEY;
  const origInstance = process.env.CHROME_CONTROLLER_INSTANCE;

  delete process.env.HTTP_PORT;
  delete process.env.API_KEY;
  process.env.CHROME_CONTROLLER_INSTANCE = 'mcp-test-no-discovery-' + process.pid + '-' + Date.now();

  try {
    assert.throws(() => getConfig(), /RELAY_CONFIG_UNAVAILABLE/);
  } finally {
    if (origHttpPort !== undefined) process.env.HTTP_PORT = origHttpPort;
    else delete process.env.HTTP_PORT;
    if (origApiKey !== undefined) process.env.API_KEY = origApiKey;
    else delete process.env.API_KEY;
    if (origInstance !== undefined) process.env.CHROME_CONTROLLER_INSTANCE = origInstance;
    else delete process.env.CHROME_CONTROLLER_INSTANCE;
  }
});

test('getConfig uses explicit HTTP_PORT and API_KEY env vars', () => {
  const origHttpPort = process.env.HTTP_PORT;
  const origApiKey = process.env.API_KEY;

  process.env.HTTP_PORT = '12345';
  process.env.API_KEY = TEST_API_KEY;

  try {
    const config = getConfig();
    assert.strictEqual(config.httpPort, 12345);
    assert.strictEqual(config.apiKey, TEST_API_KEY);
  } finally {
    if (origHttpPort !== undefined) process.env.HTTP_PORT = origHttpPort;
    else delete process.env.HTTP_PORT;
    if (origApiKey !== undefined) process.env.API_KEY = origApiKey;
    else delete process.env.API_KEY;
  }
});

test('getConfig rejects HTTP_PORT without API_KEY or matching discovery', () => {
  const origHttpPort = process.env.HTTP_PORT;
  const origApiKey = process.env.API_KEY;
  const origInstance = process.env.CHROME_CONTROLLER_INSTANCE;

  process.env.HTTP_PORT = '5555';
  delete process.env.API_KEY;
  process.env.CHROME_CONTROLLER_INSTANCE = 'mcp-test-partial-' + process.pid + '-' + Date.now();

  try {
    assert.throws(() => getConfig(), /RELAY_CONFIG_UNAVAILABLE/);
  } finally {
    if (origHttpPort !== undefined) process.env.HTTP_PORT = origHttpPort;
    else delete process.env.HTTP_PORT;
    if (origApiKey !== undefined) process.env.API_KEY = origApiKey;
    else delete process.env.API_KEY;
    if (origInstance !== undefined) process.env.CHROME_CONTROLLER_INSTANCE = origInstance;
    else delete process.env.CHROME_CONTROLLER_INSTANCE;
  }
});

test('getConfig reads from discovery file for default instance', () => {
  const origHttpPort = process.env.HTTP_PORT;
  const origApiKey = process.env.API_KEY;
  const origInstance = process.env.CHROME_CONTROLLER_INSTANCE;

  delete process.env.HTTP_PORT;
  delete process.env.API_KEY;
  process.env.CHROME_CONTROLLER_INSTANCE = 'mcp-test-default-' + process.pid + '-' + Date.now();

  writeDiscovery(process.env.CHROME_CONTROLLER_INSTANCE, testDiscovery(7777));

  try {
    const config = getConfig();
    assert.strictEqual(config.httpPort, 7777);
    assert.strictEqual(config.apiKey, TEST_API_KEY);
  } finally {
    removeDiscovery(process.env.CHROME_CONTROLLER_INSTANCE);
    if (origHttpPort !== undefined) process.env.HTTP_PORT = origHttpPort;
    else delete process.env.HTTP_PORT;
    if (origApiKey !== undefined) process.env.API_KEY = origApiKey;
    else delete process.env.API_KEY;
    if (origInstance !== undefined) process.env.CHROME_CONTROLLER_INSTANCE = origInstance;
    else delete process.env.CHROME_CONTROLLER_INSTANCE;
  }
});

// ── sendCommand tests ────────────────────────────────────────────────────────

// sendCommand connection-refused test skipped: macOS sometimes does not
// return ECONNREFUSED promptly for arbitrary high ports, causing test hangs.

test('sendCommand sends correct action and params to server', async () => {
  const origApiKey = process.env.API_KEY;
  const origHttpPort = process.env.HTTP_PORT;
  const origInstance = process.env.CHROME_CONTROLLER_INSTANCE;
  const origSocket = process.env.CHROME_CONTROLLER_SOCKET;

  delete process.env.CHROME_CONTROLLER_INSTANCE;
  // HTTP_PORT should bypass IPC; if routing regresses, fail here rather than
  // reaching a developer's live native host.
  process.env.CHROME_CONTROLLER_SOCKET = path.join(os.tmpdir(), `mcp-no-host-${process.pid}.sock`);

  // Spin up a tiny HTTP server to capture the request
  const server = http.createServer((req, res) => {
    let body = '';
    req.on('data', (chunk: Buffer) => { body += chunk.toString(); });
    req.on('end', () => {
      const parsed = JSON.parse(body);
      assert.strictEqual(parsed.action, 'queryTabs');
      assert.strictEqual(parsed.url, 'https://example.com');
      res.writeHead(200, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify({ success: true, result: { tabs: [] } }));
    });
  });

  await new Promise<void>((resolve) => server.listen(0, () => resolve()));
  const port = (server.address() as net.AddressInfo).port;
  process.env.HTTP_PORT = String(port);
  process.env.API_KEY = TEST_API_KEY;

  try {
    const result = await sendCommand('queryTabs', { url: 'https://example.com' });
    assert.deepStrictEqual(result, { tabs: [] });
  } finally {
    server.close();
    if (origHttpPort !== undefined) process.env.HTTP_PORT = origHttpPort;
    else delete process.env.HTTP_PORT;
    if (origApiKey !== undefined) process.env.API_KEY = origApiKey;
    else delete process.env.API_KEY;
    if (origInstance !== undefined) process.env.CHROME_CONTROLLER_INSTANCE = origInstance;
    else delete process.env.CHROME_CONTROLLER_INSTANCE;
    if (origSocket !== undefined) process.env.CHROME_CONTROLLER_SOCKET = origSocket;
    else delete process.env.CHROME_CONTROLLER_SOCKET;
  }
});

test('sendCommand rejects when server returns error response', async () => {
  const origApiKey = process.env.API_KEY;
  const origHttpPort = process.env.HTTP_PORT;
  const origInstance = process.env.CHROME_CONTROLLER_INSTANCE;
  const origSocket = process.env.CHROME_CONTROLLER_SOCKET;

  delete process.env.CHROME_CONTROLLER_INSTANCE;
  // HTTP_PORT should bypass IPC; if routing regresses, fail here rather than
  // reaching a developer's live native host.
  process.env.CHROME_CONTROLLER_SOCKET = path.join(os.tmpdir(), `mcp-no-host-${process.pid}.sock`);

  const server = http.createServer((req, res) => {
    req.resume();
    req.on('end', () => {
      res.writeHead(500, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify({ success: false, error: 'something broke' }));
    });
  });

  await new Promise<void>((resolve) => server.listen(0, () => resolve()));
  const port = (server.address() as net.AddressInfo).port;
  process.env.HTTP_PORT = String(port);
  process.env.API_KEY = TEST_API_KEY;

  try {
    await assert.rejects(
      () => sendCommand('queryTabs'),
      (err: Error) => {
        assert.strictEqual(err.message, 'something broke');
        return true;
      }
    );
  } finally {
    server.close();
    if (origHttpPort !== undefined) process.env.HTTP_PORT = origHttpPort;
    else delete process.env.HTTP_PORT;
    if (origApiKey !== undefined) process.env.API_KEY = origApiKey;
    else delete process.env.API_KEY;
    if (origInstance !== undefined) process.env.CHROME_CONTROLLER_INSTANCE = origInstance;
    else delete process.env.CHROME_CONTROLLER_INSTANCE;
    if (origSocket !== undefined) process.env.CHROME_CONTROLLER_SOCKET = origSocket;
    else delete process.env.CHROME_CONTROLLER_SOCKET;
  }
});

test('sendCommand fails closed with NATIVE_IPC_UNAVAILABLE when IPC is down and relay is disabled', async () => {
  const origHttpPort = process.env.HTTP_PORT;
  const origAllowRelay = process.env.CHROME_CONTROLLER_ALLOW_RELAY;
  const origSocket = process.env.CHROME_CONTROLLER_SOCKET;

  delete process.env.HTTP_PORT;
  delete process.env.CHROME_CONTROLLER_ALLOW_RELAY;
  process.env.CHROME_CONTROLLER_SOCKET = '/tmp/nonexistent-socket-' + Date.now() + '.sock';

  try {
    await assert.rejects(
      () => sendCommand('queryTabs'),
      (err: Error) => {
        assert.ok(err.message.includes('NATIVE_IPC_UNAVAILABLE'));
        return true;
      }
    );
  } finally {
    if (origHttpPort !== undefined) process.env.HTTP_PORT = origHttpPort;
    else delete process.env.HTTP_PORT;
    if (origAllowRelay !== undefined) process.env.CHROME_CONTROLLER_ALLOW_RELAY = origAllowRelay;
    else delete process.env.CHROME_CONTROLLER_ALLOW_RELAY;
    if (origSocket !== undefined) process.env.CHROME_CONTROLLER_SOCKET = origSocket;
    else delete process.env.CHROME_CONTROLLER_SOCKET;
  }
});

test('sendCommand executes successfully over Native Messaging IPC socket', async () => {
  if (process.platform === 'win32') return;

  const tmpBase = fs.mkdtempSync(path.join(os.tmpdir(), 'mcp-ipc-test-'));
  const testSocket = path.join(tmpBase, 'test.sock');
  const origSocket = process.env.CHROME_CONTROLLER_SOCKET;
  process.env.CHROME_CONTROLLER_SOCKET = testSocket;

  const server = net.createServer((client) => {
    client.on('error', () => {});
    attachPqcFakeServer(client, mcpPqcCfg!, (parsed, res) => {
      client.end(res.rawEncode({ success: true, result: { echo: parsed.action, tabs: [{ id: 42 }] } }));
    });
  });

  await new Promise<void>((resolve) => server.listen(testSocket, () => resolve()));

  try {
    const result = await sendCommand('queryTabs', { url: 'https://ipc.test' });
    assert.deepStrictEqual(result, { echo: 'queryTabs', tabs: [{ id: 42 }] });
  } finally {
    server.close();
    if (origSocket !== undefined) process.env.CHROME_CONTROLLER_SOCKET = origSocket;
    else delete process.env.CHROME_CONTROLLER_SOCKET;
    fs.rmSync(tmpBase, { recursive: true, force: true });
  }
});

test('sendCommand dispatches getConsoleLogs and cleanupManagedTabs over IPC', async () => {
  if (process.platform === 'win32') return;

  const tmpBase = fs.mkdtempSync(path.join(os.tmpdir(), 'mcp-ipc-actions-'));
  const testSocket = path.join(tmpBase, 'test.sock');
  const origSocket = process.env.CHROME_CONTROLLER_SOCKET;
  process.env.CHROME_CONTROLLER_SOCKET = testSocket;

  let lastAction = '';
  let lastParams: any = null;

  const server = net.createServer((client) => {
    client.on('error', () => {});
    attachPqcFakeServer(client, mcpPqcCfg!, (parsed, res) => {
      lastAction = String(parsed.action);
      lastParams = parsed;
      client.end(res.rawEncode({ success: true, result: { handled: parsed.action } }));
    });
  });

  await new Promise<void>((resolve) => server.listen(testSocket, () => resolve()));

  try {
    const logsResult = await sendCommand('getConsoleLogs', { tabId: 10, timeoutMs: 1500 });
    assert.strictEqual(lastAction, 'getConsoleLogs');
    assert.strictEqual(lastParams.timeoutMs, 1500);
    assert.deepStrictEqual(logsResult, { handled: 'getConsoleLogs' });

    const cleanupResult = await sendCommand('cleanupManagedTabs', { closeTabs: true, windowId: 5 });
    assert.strictEqual(lastAction, 'cleanupManagedTabs');
    assert.strictEqual(lastParams.closeTabs, true);
    assert.strictEqual(lastParams.windowId, 5);
    assert.deepStrictEqual(cleanupResult, { handled: 'cleanupManagedTabs' });
  } finally {
    server.close();
    if (origSocket !== undefined) process.env.CHROME_CONTROLLER_SOCKET = origSocket;
    else delete process.env.CHROME_CONTROLLER_SOCKET;
    fs.rmSync(tmpBase, { recursive: true, force: true });
  }
});

// ── IPC failure classification ───────────────────────────────────────────────
//
// sendCommand's IPC path rejects for different reasons that need different answers:
// a request that never reached the host (unavailable, safe to relay), a host
// that got the request but did not answer (timeout / protocol, outcome
// unknown), and a host that answered { success: false } (the real result).

// A regression that stops the client timer would otherwise hang CI instead of failing it.
const IPC_TEST = { timeout: 15_000 };

async function withEnv<T>(overrides: Record<string, string | undefined>, fn: () => Promise<T>): Promise<T> {
  const saved = Object.fromEntries(Object.keys(overrides).map((key) => [key, process.env[key]]));
  const apply = (values: Record<string, string | undefined>) => {
    for (const [key, value] of Object.entries(values)) {
      if (value === undefined) delete process.env[key];
      else process.env[key] = value;
    }
  };
  apply(overrides);
  try {
    return await fn();
  } finally {
    apply(saved);
  }
}

function tmpSocketDir(prefix: string): { dir: string; socket: string } {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), prefix));
  return { dir, socket: path.join(dir, 'h.sock') };
}

/** Resolves true once `closed` settles, or false after `ms`. */
async function settlesWithin(closed: Promise<void> | undefined, ms: number): Promise<boolean> {
  if (!closed) return false;
  let timer: NodeJS.Timeout | undefined;
  const expired = new Promise<boolean>((resolve) => { timer = setTimeout(() => resolve(false), ms); });
  try {
    return await Promise.race([closed.then(() => true), expired]);
  } finally {
    clearTimeout(timer);
  }
}

/**
 * A fake native host: parses newline-framed requests and lets each test decide
 * how to answer. `disconnects[i]` settles when connection i is closed, which
 * lets tests prove the client releases its socket (the real host never closes
 * a connection itself, so a client that forgets to would leak one per call).
 */
async function startFakeHost(
  onRequest: (client: net.Socket, request: Record<string, unknown>, responder: PqcFakeResponder) => void,
): Promise<{ socket: string; requests: Record<string, unknown>[]; disconnects: Promise<void>[]; close: () => Promise<void> }> {
  const { dir, socket } = tmpSocketDir('mcp-host-');
  const requests: Record<string, unknown>[] = [];
  const disconnects: Promise<void>[] = [];
  const clients = new Set<net.Socket>();
  const server = net.createServer((client) => {
    clients.add(client);
    disconnects.push(new Promise<void>((resolve) => client.once('close', () => resolve())));
    client.on('close', () => clients.delete(client));
    client.on('error', () => {});
    attachPqcFakeServer(client, mcpPqcCfg!, (request, responder) => {
      requests.push(request);
      onRequest(client, request, responder);
    });
  });
  await new Promise<void>((resolve) => server.listen(socket, () => resolve()));
  return {
    socket,
    requests,
    disconnects,
    close: async () => {
      for (const client of clients) client.destroy();
      await new Promise<void>((resolve) => server.close(() => resolve()));
      fs.rmSync(dir, { recursive: true, force: true });
    },
  };
}

/** A fake HTTP relay reachable only through a private discovery file, so HTTP_PORT stays unset and IPC is tried first. */
async function startFakeRelay(): Promise<{ instance: string; port: number; hits: Record<string, unknown>[]; close: () => Promise<void> }> {
  const hits: Record<string, unknown>[] = [];
  const server = http.createServer((req, res) => {
    let body = '';
    req.on('data', (chunk: Buffer) => { body += chunk.toString(); });
    req.on('end', () => {
      hits.push(JSON.parse(body) as Record<string, unknown>);
      res.writeHead(200, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify({ success: true, result: { via: 'relay' } }));
    });
  });
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', () => resolve()));
  const port = (server.address() as net.AddressInfo).port;
  const instance = `mcp-test-relay-${process.pid}-${Date.now()}`;
  writeDiscovery(instance, testDiscovery(port));
  return {
    instance,
    port,
    hits,
    close: async () => {
      removeDiscovery(instance);
      await new Promise<void>((resolve) => server.close(() => resolve()));
    },
  };
}

function relayAllowedEnv(socket: string, instance: string): Record<string, string | undefined> {
  return {
    CHROME_CONTROLLER_SOCKET: socket,
    CHROME_CONTROLLER_ALLOW_RELAY: '1',
    CHROME_CONTROLLER_INSTANCE: instance,
    HTTP_PORT: undefined,
    API_KEY: undefined,
  };
}

/** A socket file whose listener was SIGKILLed, so connecting to it is refused (ECONNREFUSED). */
async function makeStaleSocket(): Promise<{ socket: string; cleanup: () => void }> {
  const { dir, socket } = tmpSocketDir('mcp-stale-');
  const child = spawn(process.execPath, [
    '-e',
    // The path travels as an argument, never spliced into the program text.
    "require('net').createServer(()=>{}).listen(process.argv[1], () => console.log('up'))",
    socket,
  ]);
  const exited = new Promise<void>((resolve) => child.once('exit', () => resolve()));
  await new Promise<void>((resolve, reject) => {
    child.stdout.on('data', (d) => { if (d.toString().includes('up')) resolve(); });
    child.on('error', reject);
    child.once('exit', (code) => reject(new Error(`stale-socket fixture exited before binding (code ${code})`)));
  });
  child.kill('SIGKILL');
  await exited;
  assert.ok(fs.existsSync(socket), 'SIGKILL must leave the socket file behind');
  return { socket, cleanup: () => fs.rmSync(dir, { recursive: true, force: true }) };
}

const NOT_RETRIED = /may still have run in Chrome, so it was not retried/;

test('sendCommand surfaces an application error from the host verbatim instead of NATIVE_IPC_UNAVAILABLE', IPC_TEST, async () => {
  if (process.platform === 'win32') return;
  // Both are answers the host really sends: the first is Chrome refusing to
  // script the Web Store, the second is the host giving up on Chrome.
  const hostErrors = [
    'The extensions gallery cannot be scripted.',
    'Native Messaging request timed out after 15000ms',
  ];
  for (const hostError of hostErrors) {
    const host = await startFakeHost((_client, _req, res) => {
      res.sendEncrypted({ success: false, error: hostError });
    });
    const relay = await startFakeRelay();
    try {
      await withEnv(relayAllowedEnv(host.socket, relay.instance), async () => {
        await assert.rejects(
          () => sendCommand('evaluateOnPage', { tabId: 7 }),
          (err: IpcError) => {
            assert.strictEqual(err.message, hostError, 'the host answer is the result and must not be rewrapped');
            assert.strictEqual(err.kind, 'rejected');
            return true;
          },
        );
      });
      assert.strictEqual(host.requests.length, 1);
      assert.strictEqual(relay.hits.length, 0, 'an answered request must not be retried over the relay');
    } finally {
      await host.close();
      await relay.close();
    }
  }
});

test('sendCommand labels a client-side timeout NATIVE_IPC_TIMEOUT, points at the watchdog, and releases the socket', IPC_TEST, async () => {
  if (process.platform === 'win32') return;
  // Accepts the request and never answers: what a wedged host, or a host
  // still waiting on a slow Chrome, looks like from the client.
  const host = await startFakeHost(() => {});
  const relay = await startFakeRelay();
  try {
    await withEnv(relayAllowedEnv(host.socket, relay.instance), async () => {
      await assert.rejects(
        () => sendCommand('clickSelector', { tabId: 7, selector: '#go' }, 1000),
        (err: IpcError) => {
          assert.strictEqual(err.kind, 'timeout');
          assert.match(err.message, /^NATIVE_IPC_TIMEOUT: /);
          assert.ok(err.message.includes(host.socket));
          assert.match(err.message, /did not answer within 1000ms/);
          assert.match(err.message, /npm run watchdog/);
          assert.match(err.message, NOT_RETRIED);
          assert.doesNotMatch(err.message, /NATIVE_IPC_UNAVAILABLE/);
          return true;
        },
      );
    });
    assert.strictEqual(host.requests.length, 1, 'the request did reach the host');
    assert.strictEqual(relay.hits.length, 0, 'a request the host may still execute must not be replayed over the relay');
    assert.ok(await settlesWithin(host.disconnects[0], 1000), 'a timed-out client must close its connection to a wedged host');
  } finally {
    await host.close();
    await relay.close();
  }
});

test('sendCommand closes its connection after a successful answer', IPC_TEST, async () => {
  if (process.platform === 'win32') return;
  // The real host answers and keeps the connection open, so the client must close it.
  const host = await startFakeHost((_client, _req, res) => {
    res.sendEncrypted({ success: true, result: { ok: 1 } });
  });
  try {
    await withEnv({ CHROME_CONTROLLER_SOCKET: host.socket, HTTP_PORT: undefined }, async () => {
      assert.deepStrictEqual(await sendCommand('queryTabs'), { ok: 1 });
    });
    assert.ok(await settlesWithin(host.disconnects[0], 1000), 'the client must not leak one socket per call');
  } finally {
    await host.close();
  }
});

test('sendCommand reports a host that closes the connection without answering, without waiting for the timeout', IPC_TEST, async () => {
  if (process.platform === 'win32') return;
  const host = await startFakeHost((client) => client.end());
  const relay = await startFakeRelay();
  try {
    await withEnv(relayAllowedEnv(host.socket, relay.instance), async () => {
      const started = Date.now();
      await assert.rejects(
        () => sendCommand('queryTabs', {}, 5000),
        (err: IpcError) => {
          assert.strictEqual(err.kind, 'protocol', 'a closed connection is not a timeout');
          assert.match(err.message, /^NATIVE_IPC_PROTOCOL_ERROR: /);
          assert.match(err.message, /closed the connection without answering/);
          assert.match(err.message, /npm run watchdog/);
          assert.match(err.message, NOT_RETRIED);
          return true;
        },
      );
      assert.ok(Date.now() - started < 2500, 'must fail when the connection closes, not when the 5000ms timer fires');
    });
    assert.strictEqual(relay.hits.length, 0);
  } finally {
    await host.close();
    await relay.close();
  }
});

test('sendCommand reports a truncated answer followed by a close as a protocol error, not a timeout', IPC_TEST, async () => {
  if (process.platform === 'win32') return;
  const host = await startFakeHost((client) => client.end('{"success":true,"res'));
  const relay = await startFakeRelay();
  try {
    await withEnv(relayAllowedEnv(host.socket, relay.instance), async () => {
      const started = Date.now();
      await assert.rejects(
        () => sendCommand('queryTabs', {}, 5000),
        (err: IpcError) => {
          assert.strictEqual(err.kind, 'protocol');
          assert.match(err.message, /closed the connection without answering/);
          assert.match(err.message, NOT_RETRIED);
          return true;
        },
      );
      assert.ok(Date.now() - started < 2500, 'must fail when the connection closes, not when the 5000ms timer fires');
    });
    assert.strictEqual(relay.hits.length, 0);
  } finally {
    await host.close();
    await relay.close();
  }
});

test('sendCommand reports an unparseable host answer as a protocol error and does not relay it', IPC_TEST, async () => {
  if (process.platform === 'win32') return;
  const host = await startFakeHost((client) => client.write('not json at all\n'));
  const relay = await startFakeRelay();
  try {
    await withEnv(relayAllowedEnv(host.socket, relay.instance), async () => {
      await assert.rejects(
        () => sendCommand('queryTabs', {}, 2000),
        (err: IpcError) => {
          assert.strictEqual(err.kind, 'protocol');
          assert.match(err.message, /^NATIVE_IPC_PROTOCOL_ERROR: /);
          assert.match(err.message, /unparseable response/);
          assert.match(err.message, NOT_RETRIED);
          return true;
        },
      );
    });
    assert.strictEqual(relay.hits.length, 0);
  } finally {
    await host.close();
    await relay.close();
  }
});

test('sendCommand reports valid JSON that is not a host answer as a protocol error instead of crashing', IPC_TEST, async () => {
  if (process.platform === 'win32') return;
  // `null` used to throw inside the data handler (reading `.success` of null),
  // crashing the MCP server; `42` and `{}` were reported as host rejections.
  for (const line of ['null', '42', '{}', '"ok"', '[]']) {
    const host = await startFakeHost((client) => client.write(line + '\n'));
    try {
      await withEnv({ CHROME_CONTROLLER_SOCKET: host.socket, HTTP_PORT: undefined }, async () => {
        await assert.rejects(
          () => sendCommand('queryTabs', {}, 2000),
          (err: IpcError) => {
            assert.strictEqual(err.kind, 'protocol', `${line} is not an answer`);
            assert.match(err.message, /returned a malformed response|Invalid frame\.seq/i);
            return true;
          },
        );
      });
    } finally {
      await host.close();
    }
  }
});

test('sendCommand gives a host rejection without an error string a generic message', IPC_TEST, async () => {
  if (process.platform === 'win32') return;
  for (const answer of [{ success: false }, { success: false, error: { code: 1 } }]) {
    const host = await startFakeHost((_client, _req, res) => res.sendEncrypted(answer));
    try {
      await withEnv({ CHROME_CONTROLLER_SOCKET: host.socket, HTTP_PORT: undefined }, async () => {
        await assert.rejects(
          () => sendCommand('queryTabs', {}, 2000),
          (err: IpcError) => {
            assert.strictEqual(err.kind, 'rejected');
            assert.strictEqual(err.message, 'IPC command failed');
            return true;
          },
        );
      });
    } finally {
      await host.close();
    }
  }
});

test('sendCommand treats a socket error after connecting as a protocol error, not as unavailable', IPC_TEST, async () => {
  if (process.platform === 'win32') return;
  // A host that stops reading and drops the client (as it does for an
  // oversized line, or when it dies mid-request). The request is larger than
  // the socket buffer, so the pending write fails with EPIPE/ECONNRESET after
  // the connection was established. The host may have read part of it, so
  // this must not be mistaken for "never reached the host" and relayed.
  const { dir, socket } = tmpSocketDir('mcp-epipe-');
  const server = net.createServer((client) => {
    client.on('error', () => {});
    const session = new PqcIpcServerSession(
      mcpPqcCfg!.serverAuthKp!,
      mcpPqcCfg!.floor,
      mcpPqcCfg!.pinnedClientVks,
      mcpPqcCfg!.policyManifest,
    );
    let buf = '';
    client.on('data', (chunk) => {
      buf += chunk.toString('utf8');
      const nl = buf.indexOf('\n');
      if (nl < 0) return;
      const msg = JSON.parse(buf.slice(0, nl)) as unknown;
      buf = buf.slice(nl + 1);
      const reply = session.handleHandshakeObject(msg);
      if (reply) {
        client.write(JSON.stringify(reply) + '\n');
        client.pause();
        setTimeout(() => {
          session.destroy();
          client.destroy();
        }, 30);
      }
    });
  });
  await new Promise<void>((resolve) => server.listen(socket, () => resolve()));
  const relay = await startFakeRelay();
  try {
    await withEnv(relayAllowedEnv(socket, relay.instance), async () => {
      await assert.rejects(
        () => sendCommand('evaluateOnPage', { tabId: 7, expression: 'x'.repeat(1024 * 1024) }, 5000),
        (err: IpcError) => {
          assert.strictEqual(err.kind, 'protocol');
          assert.match(err.message, /^NATIVE_IPC_PROTOCOL_ERROR: /);
          assert.match(err.message, /connection failed after the request was sent \(.*(EPIPE|ECONNRESET)/);
          assert.match(err.message, NOT_RETRIED);
          return true;
        },
      );
    });
    assert.strictEqual(relay.hits.length, 0);
  } finally {
    await new Promise<void>((resolve) => server.close(() => resolve()));
    fs.rmSync(dir, { recursive: true, force: true });
    await relay.close();
  }
});

test('sendCommand keeps NATIVE_IPC_UNAVAILABLE for transport failures and says why', IPC_TEST, async () => {
  if (process.platform === 'win32') return;
  const stale = await makeStaleSocket();
  const missing = path.join(os.tmpdir(), `mcp-missing-${process.pid}-${Date.now()}.sock`);
  try {
    for (const [socket, code] of [[missing, 'ENOENT'], [stale.socket, 'ECONNREFUSED']] as const) {
      await withEnv({ CHROME_CONTROLLER_SOCKET: socket, CHROME_CONTROLLER_ALLOW_RELAY: undefined, HTTP_PORT: undefined }, async () => {
        await assert.rejects(
          () => sendCommand('queryTabs'),
          (err: IpcError) => {
            assert.strictEqual(err.kind, 'unavailable');
            assert.match(err.message, /^NATIVE_IPC_UNAVAILABLE: /);
            assert.ok(err.message.includes(socket));
            assert.ok(err.message.includes(code), `the underlying ${code} must be visible`);
            assert.match(err.message, /set CHROME_CONTROLLER_ALLOW_RELAY=1/);
            return true;
          },
        );
      });
    }
  } finally {
    stale.cleanup();
  }
});

test('sendCommand falls back to the relay when the socket is missing or stale', IPC_TEST, async () => {
  if (process.platform === 'win32') return;
  const stale = await makeStaleSocket();
  const missing = path.join(os.tmpdir(), `mcp-missing-${process.pid}-${Date.now()}.sock`);
  const relay = await startFakeRelay();
  try {
    for (const socket of [missing, stale.socket]) {
      await withEnv(relayAllowedEnv(socket, relay.instance), async () => {
        const result = await sendCommand('queryTabs', { queryInfo: { active: true } });
        assert.deepStrictEqual(result, { via: 'relay' });
      });
    }
    assert.strictEqual(relay.hits.length, 2);
    assert.deepStrictEqual(relay.hits[0], { queryInfo: { active: true }, action: 'queryTabs' });
  } finally {
    stale.cleanup();
    await relay.close();
  }
});

test('sendCommand never relays a native-only action, even when IPC is unavailable and the relay is allowed', IPC_TEST, async () => {
  if (process.platform === 'win32') return;
  const missing = path.join(os.tmpdir(), `mcp-missing-${process.pid}-${Date.now()}.sock`);
  const relay = await startFakeRelay();
  try {
    await withEnv(relayAllowedEnv(missing, relay.instance), async () => {
      for (const [action, params] of [
        ['extractSecretGuarded', {}],
        ['injectSecretGuarded', { value: 'not-a-real-secret' }],
        ['evaluateOnPage', { sensitive: true }],
      ] as const) {
        await assert.rejects(
          () => sendCommand(action, params),
          (err: IpcError) => {
            assert.strictEqual(err.kind, 'unavailable', action);
            assert.match(err.message, /^NATIVE_IPC_UNAVAILABLE: /);
            // Suggesting ALLOW_RELAY here would be wrong: it cannot help.
            assert.match(err.message, /never sent over the relay/);
            assert.doesNotMatch(err.message, /CHROME_CONTROLLER_ALLOW_RELAY/);
            return true;
          },
        );
      }
    });
    assert.strictEqual(relay.hits.length, 0);
  } finally {
    await relay.close();
  }
});

// HTTP_PORT routes non-sensitive actions straight to the relay without trying
// IPC. A live fake host proves IPC was not attempted, rather than attempted
// and failed over.
test('sendCommand goes straight to the HTTP relay when HTTP_PORT is set', IPC_TEST, async () => {
  if (process.platform === 'win32') return;
  const host = await startFakeHost((_client, _req, res) => {
    res.sendEncrypted({ success: true, result: { via: 'ipc' } });
  });
  const relay = await startFakeRelay();
  try {
    await withEnv({
      CHROME_CONTROLLER_SOCKET: host.socket,
      CHROME_CONTROLLER_INSTANCE: relay.instance,
      HTTP_PORT: String(relay.port),
      API_KEY: undefined,
    }, async () => {
      assert.deepStrictEqual(await sendCommand('queryTabs'), { via: 'relay' });
    });
    assert.strictEqual(host.requests.length, 0, 'IPC must not be attempted when HTTP_PORT is set');
    assert.strictEqual(relay.hits.length, 1);
  } finally {
    await host.close();
    await relay.close();
  }
});

test('sendCommand decodes a multi-byte character split across IPC reads', IPC_TEST, async () => {
  if (process.platform === 'win32') return;
  const text = 'Привіт, café ☕ done';
  const host = await startFakeHost((client, _req, res) => {
    const bytes = res.rawEncode({ success: true, result: { text } });
    const cut = Math.floor(bytes.length / 2);
    client.write(bytes.subarray(0, cut));
    setTimeout(() => client.end(bytes.subarray(cut)), 25);
  });
  try {
    await withEnv({ CHROME_CONTROLLER_SOCKET: host.socket, HTTP_PORT: undefined }, async () => {
      assert.deepStrictEqual(await sendCommand('extractContent', { tabId: 1 }), { text });
    });
  } finally {
    await host.close();
  }
});

/** IPC only: relay fallback disabled, so a regression that relays fails instead of reaching a real relay. */
function ipcOnlyEnv(socket: string): Record<string, string | undefined> {
  return { CHROME_CONTROLLER_SOCKET: socket, CHROME_CONTROLLER_ALLOW_RELAY: undefined, HTTP_PORT: undefined };
}

/** Gives a connection the client should not have opened time to reach the server. */
const settle = () => new Promise<void>((resolve) => setTimeout(resolve, 50));

test('sendCommand reads a multi-megabyte answer well within the IPC timeout', IPC_TEST, async () => {
  if (process.platform === 'win32') return;
  // Screenshots and video frames are this large. Rescanning the whole buffer
  // for the newline on every read was quadratic: 16 MB took ~5-9 s on macOS,
  // long enough to be reported as a wedged host. The answer is written in
  // paced 8 KB slices so the client sees many small reads on every platform
  // (Linux would otherwise deliver fewer, larger reads and hide the cost).
  const frame = 'A'.repeat(16 * 1024 * 1024);
  const host = await startFakeHost((client, _req, res) => {
    const answer = res.rawEncode({ success: true, result: { data: frame } });
    let offset = 0;
    const writeNext = () => {
      if (offset >= answer.length || client.destroyed) return;
      const slice = answer.subarray(offset, offset + 8192);
      offset += slice.length;
      client.write(slice, () => setImmediate(writeNext));
    };
    writeNext();
  });
  try {
    await withEnv(ipcOnlyEnv(host.socket), async () => {
      const started = Date.now();
      // The IPC timeout is well above the budget, so a slow read reports
      // how slow instead of an ambiguous NATIVE_IPC_TIMEOUT.
      const result = await sendCommand('captureScreenshot', { tabId: 1 }, 12_000) as { data: string };
      const elapsed = Date.now() - started;
      assert.strictEqual(result.data.length, frame.length);
      assert.ok(result.data === frame, 'the answer must arrive intact');
      assert.ok(elapsed < 3000, `took ${elapsed}ms`);
    });
  } finally {
    await host.close();
  }
});

test('sendCommand treats a numeric socket path as a path and never dials a TCP port', IPC_TEST, async () => {
  if (process.platform === 'win32') return;
  // net.connect('8898') dials TCP 127.0.0.1:8898, the relay's port. A live TCP
  // listener on the numeric "path" proves the client does not reach it.
  let tcpConnections = 0;
  const tcp = net.createServer((client) => { tcpConnections++; client.destroy(); });
  await new Promise<void>((resolve) => tcp.listen(0, '127.0.0.1', () => resolve()));
  const port = String((tcp.address() as net.AddressInfo).port);
  try {
    await withEnv(ipcOnlyEnv(port), async () => {
      await assert.rejects(
        () => sendCommand('queryTabs', {}, 2000),
        (err: IpcError) => {
          assert.strictEqual(err.kind, 'unavailable');
          assert.match(err.message, /^NATIVE_IPC_UNAVAILABLE: .*ENOENT/);
          return true;
        },
      );
    });
    await settle();
    assert.strictEqual(tcpConnections, 0);
  } finally {
    await new Promise<void>((resolve) => tcp.close(() => resolve()));
  }
});

test('sendCommand rejects an unserializable payload without connecting to the host', IPC_TEST, async () => {
  if (process.platform === 'win32') return;
  // Serializing inside the connect callback threw there, outside the promise,
  // instead of failing the one tool call.
  const host = await startFakeHost((_client, _req, res) => {
    res.sendEncrypted({ success: true, result: 'should not be reached' });
  });
  try {
    await withEnv(ipcOnlyEnv(host.socket), async () => {
      await assert.rejects(() => sendCommand('evaluateOnPage', { tabId: 1, value: 1n }, 2000), TypeError);
    });
    await settle();
    assert.strictEqual(host.disconnects.length, 0, 'no connection may be opened for a request that cannot be sent');
  } finally {
    await host.close();
  }
});

test('sendCommand rejects an invalid IPC timeout before connecting instead of reporting a host timeout', IPC_TEST, async () => {
  if (process.platform === 'win32') return;
  const host = await startFakeHost(() => {});
  try {
    await withEnv(ipcOnlyEnv(host.socket), async () => {
      for (const timeoutMs of [0, -1, 1.5, Number.NaN, 2 ** 31]) {
        await assert.rejects(() => sendCommand('queryTabs', {}, timeoutMs), RangeError, String(timeoutMs));
      }
    });
    await settle();
    assert.strictEqual(host.disconnects.length, 0);
  } finally {
    await host.close();
  }
});

test('sendCommand reports an object answer without a boolean success as malformed, not as a rejection', IPC_TEST, async () => {
  if (process.platform === 'win32') return;
  const relay = await startFakeRelay();
  try {
    for (const answer of [{ result: 1 }, { success: 'false', error: 'x' }, { success: 1, result: 1 }]) {
      const host = await startFakeHost((_client, _req, res) => res.sendEncrypted(answer));
      try {
        await withEnv(relayAllowedEnv(host.socket, relay.instance), async () => {
          await assert.rejects(
            () => sendCommand('queryTabs', {}, 2000),
            (err: IpcError) => {
              assert.strictEqual(err.kind, 'protocol', JSON.stringify(answer));
              assert.match(err.message, /^NATIVE_IPC_PROTOCOL_ERROR: .*returned a malformed response without a boolean success/);
              assert.match(err.message, NOT_RETRIED);
              return true;
            },
          );
        });
      } finally {
        await host.close();
      }
    }
    assert.strictEqual(relay.hits.length, 0, 'the host was reached, so the request must not be replayed');
  } finally {
    await relay.close();
  }
});

test('sendCommand resolves the host result as-is, including falsy results', IPC_TEST, async () => {
  if (process.platform === 'win32') return;
  // A falsy result (0, '', null, false) is a real answer and must not be
  // mistaken for "no IPC answer" and sent to the relay.
  const relay = await startFakeRelay();
  try {
    for (const result of [0, '', null, false, [], { nested: { ok: true } }]) {
      const host = await startFakeHost((_client, _req, res) => res.sendEncrypted({ success: true, result }));
      try {
        await withEnv(relayAllowedEnv(host.socket, relay.instance), async () => {
          assert.deepStrictEqual(await sendCommand('evaluateOnPage', { tabId: 1 }), result);
        });
        assert.deepStrictEqual(host.requests, [{ action: 'evaluateOnPage', tabId: 1 }]);
      } finally {
        await host.close();
      }
    }
    assert.strictEqual(relay.hits.length, 0);
  } finally {
    await relay.close();
  }
});

test('sendCommand reports a host rejection as a HostRejectedError', IPC_TEST, async () => {
  if (process.platform === 'win32') return;
  const host = await startFakeHost((_client, _req, res) => res.sendEncrypted({ success: false, error: 'nope' }));
  try {
    await withEnv(ipcOnlyEnv(host.socket), async () => {
      await assert.rejects(() => sendCommand('queryTabs', {}, 2000), (err: Error) => {
        assert.ok(err instanceof HostRejectedError);
        assert.strictEqual(err.name, 'HostRejectedError');
        assert.strictEqual(err.message, 'nope');
        return true;
      });
    });
  } finally {
    await host.close();
  }
});

test('sendCommand names the MCP relay settings, not the Pi ones, when IPC is unavailable', IPC_TEST, async () => {
  const missing = path.join(os.tmpdir(), `mcp-missing-${process.pid}-${Date.now()}.sock`);
  await withEnv(ipcOnlyEnv(missing), async () => {
    await assert.rejects(() => sendCommand('queryTabs'), (err: IpcError) => {
      assert.ok(err.message.includes('(set CHROME_CONTROLLER_ALLOW_RELAY=1 or HTTP_PORT)'), err.message);
      assert.doesNotMatch(err.message, /CHROME_CONTROLLER_URL/);
      return true;
    });
  });
});

const NATIVE_ONLY_CASES = [
  ['extractSecretGuarded', {}],
  ['injectSecretGuarded', { value: 'not-a-real-secret' }],
  ['evaluateOnPage', { sensitive: true }],
  ['batch', { actions: [{ action: 'extractSecretGuarded' }] }],
  ['batch', { commands: [{ action: 'injectSecretGuarded', value: 'not-a-real-secret' }] }],
  ['batch', { actions: [{ action: 'evaluateOnPage', sensitive: true }] }],
] as const;

test('sendCommand keeps native-only actions on IPC even when HTTP_PORT routes everything else to the relay', IPC_TEST, async () => {
  if (process.platform === 'win32') return;
  const host = await startFakeHost((_client, _req, res) => res.sendEncrypted({ success: true, result: { via: 'ipc' } }));
  const relay = await startFakeRelay();
  const missing = path.join(os.tmpdir(), `mcp-missing-${process.pid}-${Date.now()}.sock`);
  const httpEnv = (socket: string) => ({
    CHROME_CONTROLLER_SOCKET: socket,
    CHROME_CONTROLLER_INSTANCE: relay.instance,
    HTTP_PORT: String(relay.port),
    API_KEY: undefined,
    CHROME_CONTROLLER_ALLOW_RELAY: undefined,
  });
  try {
    await withEnv(httpEnv(host.socket), async () => {
      for (const [action, params] of NATIVE_ONLY_CASES) {
        assert.deepStrictEqual(await sendCommand(action, params), { via: 'ipc' }, action);
      }
    });
    await withEnv(httpEnv(missing), async () => {
      for (const [action, params] of NATIVE_ONLY_CASES) {
        await assert.rejects(() => sendCommand(action, params), (err: IpcError) => {
          assert.strictEqual(err.kind, 'unavailable', action);
          assert.match(err.message, /never sent over the relay/);
          return true;
        });
      }
    });
    assert.deepStrictEqual(host.requests.map((r) => r.action), NATIVE_ONLY_CASES.map(([action]) => action));
    assert.strictEqual(relay.hits.length, 0, 'sensitive payloads must never reach the relay');
  } finally {
    await host.close();
    await relay.close();
  }
});

test('sendCommand keeps the timeout and protocol labels for a native-only action the host received', IPC_TEST, async () => {
  if (process.platform === 'win32') return;
  const relay = await startFakeRelay();
  try {
    for (const [behaviour, kind, prefix] of [
      [() => {}, 'timeout', /^NATIVE_IPC_TIMEOUT: /],
      [(client: net.Socket) => client.end(), 'protocol', /^NATIVE_IPC_PROTOCOL_ERROR: /],
    ] as const) {
      const host = await startFakeHost(behaviour as (client: net.Socket) => void);
      try {
        await withEnv(relayAllowedEnv(host.socket, relay.instance), async () => {
          await assert.rejects(() => sendCommand('injectSecretGuarded', { value: 'not-a-real-secret' }, 500), (err: IpcError) => {
            assert.strictEqual(err.kind, kind);
            assert.match(err.message, prefix);
            assert.match(err.message, NOT_RETRIED, 'the secret may already have been typed');
            assert.doesNotMatch(err.message, /NATIVE_IPC_UNAVAILABLE|never sent over the relay/);
            return true;
          });
        });
        assert.strictEqual(host.requests.length, 1);
      } finally {
        await host.close();
      }
    }
    assert.strictEqual(relay.hits.length, 0);
  } finally {
    await relay.close();
  }
});

test('buildHealthReport never consults Chrome when the host is not alive', async () => {
  for (const state of ['wedged', 'stale-socket', 'down'] as const) {
    let queried = false;
    const report = await buildHealthReport(
      async () => ({ state, socketPath: '/s', pid: 1, detail: `host is ${state}` }),
      async () => { queried = true; return []; },
    );
    assert.strictEqual(queried, false, `${state} must not hang on a Chrome round-trip`);
    assert.strictEqual(report.success, false);
    assert.strictEqual(report.hostState, state);
    assert.strictEqual(report.extensionConnected, false);
    assert.strictEqual(report.remediation, HOST_STATE_REMEDIATION[state]);
    assert.strictEqual(report.detail, `host is ${state}`);
  }
});

test('buildHealthReport separates a silent extension from a healthy host', async () => {
  const report = await buildHealthReport(
    async () => ({ state: 'alive', socketPath: '/s', pid: 1, detail: 'ok' }),
    async () => { throw new Error('Native Messaging request timed out after 8000ms'); },
  );
  assert.strictEqual(report.success, false);
  assert.strictEqual(report.hostState, 'alive');
  assert.strictEqual(report.extensionConnected, false);
  assert.match(String(report.detail), /host is healthy but Chrome did not answer/);
  assert.match(String(report.detail), /timed out after 8000ms/);
  assert.strictEqual(report.remediation, HOST_STATE_REMEDIATION.extensionSilent);
});

test('buildHealthReport reports success when both sides answer', async () => {
  const report = await buildHealthReport(
    async () => ({ state: 'alive', socketPath: '/s', pid: 1, detail: 'ok' }),
    async () => [{ id: 1, url: 'https://example.test/' }],
  );
  assert.strictEqual(report.success, true);
  assert.strictEqual(report.hostState, 'alive');
  assert.strictEqual(report.extensionConnected, true);
  assert.deepStrictEqual(report.result, [{ id: 1, url: 'https://example.test/' }]);
});

test('buildHealthReport degrades to structured output when the probe itself throws', async () => {
  let queried = false;
  const report = await buildHealthReport(
    async () => { throw new Error('socket path is a symlink'); },
    async () => { queried = true; return []; },
  );
  assert.strictEqual(queried, false);
  assert.strictEqual(report.success, false);
  assert.strictEqual(report.hostState, 'unknown');
  assert.match(String(report.detail), /Could not probe the native host: socket path is a symlink/);
  assert.strictEqual(typeof report.remediation, 'string');
});

test('every non-alive host state has remediation text', () => {
  for (const state of ['wedged', 'stale-socket', 'down'] as const) {
    assert.strictEqual(typeof HOST_STATE_REMEDIATION[state], 'string');
    assert.ok(HOST_STATE_REMEDIATION[state].length > 0);
  }
  assert.ok(HOST_STATE_REMEDIATION.extensionSilent.includes('chrome://extensions'));
});

test('a health check against a silent Chrome reports the host\'s answer, not a client timeout', async (t) => {
  if (process.platform === 'win32') return;
  assert.ok(HEALTH_PROBE_TIMEOUT_MS < HEALTH_CHROME_WAIT_MS);
  const chrome = await startScriptedChrome('mcp-health-wait-');
  t.after(() => chrome.close());
  t.after(setEnv({ CHROME_CONTROLLER_SOCKET: chrome.socketPath, HTTP_PORT: undefined, CHROME_CONTROLLER_ALLOW_RELAY: undefined }));
  t.mock.timers.enable({ apis: ['setTimeout'] });
  // Equal waits race: whichever fires first decides whether the operator sees
  // the ambiguous IPC timeout or the definitive "Chrome did not answer".
  const report = buildHealthReport(
    async () => ({ state: 'alive', detail: 'scripted' } as never),
    () => sendCommand('queryTabs', { timeoutMs: HEALTH_CHROME_WAIT_MS }),
  );
  await chrome.nextRequest();
  t.mock.timers.tick(HEALTH_CHROME_WAIT_MS);
  const result = await report;
  assert.equal(result.hostState, 'alive');
  assert.equal(result.extensionConnected, false);
  assert.match(String(result.detail), /Native Messaging request timed out after 8000ms/);
});

// ── IPC client wait vs. the host's Chrome wait ──────────────────────────────
//
// These drive a real NativeMessagingHost whose Chrome is scripted, with both
// the host's timer and the IPC client's timer on the mocked clock, so each test
// decides which deadline is reached first.

test('a healthy host delivers its own Chrome timeout before the IPC client gives up', async (t) => {
  if (process.platform === 'win32') return;
  const chrome = await startScriptedChrome('mcp-wait-order-');
  const restoreEnv = setEnv({ CHROME_CONTROLLER_SOCKET: chrome.socketPath, HTTP_PORT: undefined, CHROME_CONTROLLER_ALLOW_RELAY: undefined });
  t.mock.timers.enable({ apis: ['setTimeout'] });
  try {
    const outcome = sendCommand('queryTabs').then(() => 'resolved', (error: Error) => error.message);
    await chrome.nextRequest(); // Chrome has the request and never answers.
    t.mock.timers.tick(15000); // the host's default Chrome wait
    const message = await outcome;
    // The host's answer is definitive: the host is fine and Chrome did not answer.
    // A client-side timeout here would instead blame "wedged host or slow Chrome".
    assert.match(message, /Native Messaging request timed out after 15000ms/);
    assert.doesNotMatch(message, /NATIVE_IPC_TIMEOUT/);
  } finally {
    restoreEnv();
    chrome.close();
  }
});

// Wall-clock durations of real actions, measured against a live Chrome through
// the native host (docs/leanings/2026-09-23-ipc-client-gave-up-before-the-host-it-was-waiting-on.md).
const MEASURED_CHROME_WORK: { name: string; action: string; params: Record<string, unknown>; chromeMs: number }[] = [
  { name: 'captureVideo at its defaults (5 fps, 3 s, jpeg)', action: 'captureVideo', params: { tabId: 1 }, chromeMs: 8150 },
  { name: 'captureVideo as png', action: 'captureVideo', params: { tabId: 1, fps: 5, duration: 3, format: 'png' }, chromeMs: 11016 },
  { name: 'captureVideo at 10 fps for 3 s', action: 'captureVideo', params: { tabId: 1, fps: 10, duration: 3 }, chromeMs: 11406 },
  { name: 'captureVideo at 30 fps for 2 s', action: 'captureVideo', params: { tabId: 1, fps: 30, duration: 2 }, chromeMs: 21968 },
  { name: 'getConsoleLogs with its 2 s collection window', action: 'getConsoleLogs', params: { tabId: 1, timeoutMs: 2000 }, chromeMs: 2007 },
  {
    name: 'animated typing of 52 characters at 50 ms',
    action: 'sendCommand',
    params: {
      tabId: 1,
      method: 'Input.insertText',
      commandParams: { text: 'The quick brown fox, jumps over the lazy dog. Again!', animateTyping: true, typingDelayMs: 50, sound: false },
    },
    chromeMs: 10423,
  },
  {
    // chrome_type_text's own shape: the same typing inside a batch, after the
    // ~345 ms ensureDebugger measured on a live Chrome.
    name: 'chrome_type_text\'s batch typing 52 characters at 50 ms',
    action: 'batch',
    params: {
      mode: 'sequential',
      actions: [
        { action: 'ensureDebugger', tabId: 1 },
        {
          action: 'sendCommand',
          tabId: 1,
          method: 'Input.insertText',
          commandParams: { text: 'The quick brown fox, jumps over the lazy dog. Again!', animateTyping: true, typingDelayMs: 50, sound: false },
        },
      ],
    },
    chromeMs: 10423 + 345,
  },
];

for (const { name, action, params, chromeMs } of MEASURED_CHROME_WORK) {
  test(`${name}, answered after the measured ${chromeMs}ms, reaches the caller`, async (t) => {
    if (process.platform === 'win32') return;
    const chrome = await startScriptedChrome('mcp-measured-work-');
    const restoreEnv = setEnv({ CHROME_CONTROLLER_SOCKET: chrome.socketPath, HTTP_PORT: undefined, CHROME_CONTROLLER_ALLOW_RELAY: undefined });
    t.mock.timers.enable({ apis: ['setTimeout'] });
    try {
      const outcome = sendCommand(action, params);
      outcome.catch(() => {}); // still asserted below; avoids an unhandled rejection if setup fails first
      const request = await chrome.nextRequest();
      t.mock.timers.tick(chromeMs);
      chrome.answer(request.id, { finished: action });
      assert.deepStrictEqual(await outcome, { finished: action });
    } finally {
      restoreEnv();
      chrome.close();
    }
  });
}

test('a guarded extraction whose Chrome goes silent gets the host\'s fail-closed answer, not a client timeout', async (t) => {
  if (process.platform === 'win32') return;
  const chrome = await startScriptedChrome('mcp-guarded-wait-');
  const restoreEnv = setEnv({ CHROME_CONTROLLER_SOCKET: chrome.socketPath, HTTP_PORT: undefined, CHROME_CONTROLLER_ALLOW_RELAY: undefined });
  t.mock.timers.enable({ apis: ['setTimeout'] });
  try {
    const outcome = sendCommand('extractSecretGuarded', { tabId: 7, selector: '#token' })
      .then(() => 'resolved', (error: Error) => error.message);
    // Admission may consume nearly its entire wait before acknowledging.
    const admission = await chrome.nextRequest();
    assert.equal(admission.action, 'preflightSecretTarget');
    t.mock.timers.tick(14000);
    chrome.answer(admission.id, { tabId: 7 });
    // The page action gets no answer within the host's ordinary wait...
    const evaluate = await chrome.nextRequest();
    assert.equal(evaluate.action, 'evaluateOnPage');
    t.mock.timers.tick(15000);
    // ...so the host tries to close the tab, which gets no answer either.
    const close = await chrome.nextRequest();
    assert.equal(close.action, 'removeTab');
    t.mock.timers.tick(15000);
    // Only the host knows the tab may still hold the secret; a client timeout
    // would have dropped that instruction on the floor.
    assert.match(await outcome, /Guarded extraction failed and the source tab could not be closed/);
  } finally {
    restoreEnv();
    chrome.close();
  }
});

test('over the relay, an action with work of its own carries its wait; an ordinary one is sent unchanged', async () => {
  const bodies: Record<string, unknown>[] = [];
  const server = http.createServer((req, res) => {
    let body = '';
    req.on('data', (chunk: Buffer) => { body += chunk.toString(); });
    req.on('end', () => {
      bodies.push(JSON.parse(body));
      res.writeHead(200, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify({ success: true, result: {} }));
    });
  });
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', () => resolve()));
  const port = (server.address() as net.AddressInfo).port;
  const restoreEnv = setEnv({ HTTP_PORT: String(port), API_KEY: TEST_API_KEY });
  try {
    await sendCommand('captureVideo', { tabId: 1, fps: 30, duration: 2 });
    await sendCommand('getConsoleLogs', { tabId: 1, timeoutMs: 2000 });
    await sendCommand('queryTabs', { queryInfo: {} });
    // The relay's own default wait (10s) knows nothing of the action.
    // 15 s + 60 frames x (33 ms interval + 1000 ms allowance): past the 21968 ms measured.
    assert.equal(bodies[0].requestTimeoutMs, 76980);
    assert.equal(bodies[1].timeoutMs, 2000, 'the collection window still reaches the extension');
    assert.equal(bodies[1].requestTimeoutMs, 17000);
    assert.deepStrictEqual(bodies[2], { queryInfo: {}, action: 'queryTabs' });
  } finally {
    restoreEnv();
    server.close();
  }
});

test('a 30 MB answer is read within the delivery margin, so a client timeout still means the host missed its deadline', async () => {
  if (process.platform === 'win32') return;
  // Real timers: the host answers at once, so the client's whole budget is the
  // 1 ms wait plus the delivery margin, which must cover reading the answer.
  const bytes = 30 * 1024 * 1024;
  const host = await startLargeAnswerHost('mcp-large-answer-', bytes);
  const restoreEnv = setEnv({ CHROME_CONTROLLER_SOCKET: host.socketPath, HTTP_PORT: undefined, CHROME_CONTROLLER_ALLOW_RELAY: undefined });
  try {
    const result = await sendCommand('queryTabs', { requestTimeoutMs: 1 }) as { data: string };
    assert.equal(result.data.length, bytes);
  } finally {
    restoreEnv();
    host.close();
  }
});

test('over the real relay, a long action inside a batch gets its own wait', async () => {
  // The relay splits a batch and waits for each item separately, so the wait
  // stamped on the batch as a whole never reaches the items.
  const relay = createChromeControllerServer({ httpPort: 0, wsPort: 0, apiKey: TEST_API_KEY, writeDiscoveryFile: false });
  const { httpPort, wsPort } = await relay.ready;
  // A fake extension that, like the real one, answers getConsoleLogs only after
  // its collection window, plus the ~7 ms of setup measured on a live Chrome.
  const extension = await new Promise<WebSocket>((resolve, reject) => {
    const ws = new WebSocket(`ws://127.0.0.1:${wsPort}?key=${TEST_API_KEY}`);
    ws.on('error', reject);
    ws.on('message', (data: Buffer) => {
      const message = JSON.parse(data.toString());
      if (message.id === undefined) return;
      const delayMs = message.action === 'getConsoleLogs' ? Number(message.timeoutMs) + 100 : 0;
      setTimeout(() => ws.send(JSON.stringify({ id: message.id, result: { handled: message.action } })), delayMs);
    });
    ws.on('open', () => setTimeout(() => resolve(ws), 50));
  });
  const restoreEnv = setEnv({ HTTP_PORT: String(httpPort), API_KEY: TEST_API_KEY });
  try {
    const bare = await sendCommand('getConsoleLogs', { tabId: 1, timeoutMs: 300 });
    assert.deepStrictEqual(bare, { handled: 'getConsoleLogs' });
    // The relay answers 200 only when every item succeeded, and 207 (which
    // sendCommand rejects as `HTTP 207`) when any item timed out.
    await sendCommand('batch', {
      mode: 'sequential',
      actions: [{ action: 'getConsoleLogs', tabId: 1, timeoutMs: 300 }, { action: 'queryTabs' }],
    });
  } finally {
    restoreEnv();
    extension.close();
    relay.close();
  }
});

test('a guarded injection whose Chrome goes silent gets the host\'s fail-closed answer, not a client timeout', async (t) => {
  if (process.platform === 'win32') return;
  const chrome = await startScriptedChrome('mcp-guarded-inject-');
  t.after(() => chrome.close());
  t.after(setEnv({ CHROME_CONTROLLER_SOCKET: chrome.socketPath, HTTP_PORT: undefined, CHROME_CONTROLLER_ALLOW_RELAY: undefined }));
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const outcome = sendCommand('injectSecretGuarded', { tabId: 7, selector: '#password', value: 'synthetic-value-9' })
    .then(() => 'resolved', (error: Error) => error.message);
  const admission = await chrome.nextRequest();
  assert.equal(admission.action, 'preflightSecretTarget');
  t.mock.timers.tick(14000);
  chrome.answer(admission.id, { tabId: 7 });
  assert.equal((await chrome.nextRequest()).action, 'evaluateOnPage');
  t.mock.timers.tick(15000);
  assert.equal((await chrome.nextRequest()).action, 'removeTab');
  t.mock.timers.tick(15000);
  assert.match(await outcome, /Guarded injection failed and the target tab could not be closed/);
});

test('a request that cannot finish within the cap is refused before it reaches the host or the relay', async () => {
  if (process.platform === 'win32') return;
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'mcp-fail-fast-'));
  const socketPath = path.join(dir, 'run.sock');
  let connections = 0;
  const host = net.createServer((socket) => {
    connections++;
    socket.end('{"success":true,"result":"typed"}\n');
  });
  await new Promise<void>((resolve) => host.listen(socketPath, resolve));
  const restoreEnv = setEnv({ CHROME_CONTROLLER_SOCKET: socketPath, HTTP_PORT: undefined, CHROME_CONTROLLER_ALLOW_RELAY: '1' });
  try {
    // 5000 animated keystrokes at the default delay need more than 120 s of Chrome time.
    await assert.rejects(
      () => sendCommand('batch', buildTypeTextBatch({ tabId: 1, text: 'x'.repeat(5000) })),
      /^Error: batch needs at least \d+ms of Chrome time, beyond the 120000ms limit/,
    );
    // Never sent: a relay attempt would instead fail on the missing relay config.
    assert.equal(connections, 0);
  } finally {
    restoreEnv();
    await new Promise<void>((resolve) => host.close(() => resolve()));
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test('over the real relay, the input tools get the whole batch result, including a failed item', async () => {
  const relay = createChromeControllerServer({ httpPort: 0, wsPort: 0, apiKey: TEST_API_KEY, writeDiscoveryFile: false });
  await relay.ready;
  const methods: string[] = [];
  // Stands in for the extension: presses fail, everything else succeeds.
  const extension = await new Promise<WebSocket>((resolve, reject) => {
    const ws = new WebSocket(`ws://127.0.0.1:${relay.wsPort}?key=${TEST_API_KEY}`);
    ws.on('error', reject);
    ws.on('message', (data: Buffer | string) => {
      const msg = JSON.parse(data.toString());
      if (msg.action === 'sendCommand') methods.push(`${msg.method} ${msg.commandParams?.type ?? ''}`.trim());
      if (msg.commandParams?.type === 'mousePressed') ws.send(JSON.stringify({ id: msg.id, error: 'Target closed' }));
      else ws.send(JSON.stringify({ id: msg.id, result: { ok: msg.action } }));
    });
    ws.on('open', () => setTimeout(() => resolve(ws), 50));
  });
  const saved = { HTTP_PORT: process.env.HTTP_PORT, API_KEY: process.env.API_KEY, SOCKET: process.env.CHROME_CONTROLLER_SOCKET };
  process.env.HTTP_PORT = String(relay.httpPort);
  process.env.API_KEY = TEST_API_KEY;
  // HTTP_PORT bypasses IPC; if routing regresses, fail rather than reach a live host.
  process.env.CHROME_CONTROLLER_SOCKET = path.join(os.tmpdir(), `mcp-no-host-${process.pid}.sock`);
  try {
    const typed = await sendCommand('batch', buildTypeTextBatch({ tabId: 7, text: 'hi', instant: true })) as { success: boolean; results: unknown[] };
    assert.equal(typed.success, true, JSON.stringify(typed));
    assert.equal(typed.results.length, 2);
    // The tool serializes this; `undefined` would be an invalid MCP tool result.
    assert.equal(typeof JSON.stringify(typed), 'string');

    const clicked = await sendCommand('batch', buildMouseBatch({ tabId: 7, action: 'click', x: 1, y: 2 })) as { success: boolean; results: Array<Record<string, unknown>> };
    assert.equal(clicked.success, false);
    assert.match(JSON.stringify(clicked.results), /Target closed/, 'the failed item keeps its error');
    assert.deepEqual(methods, [
      'Input.insertText',
      'Input.dispatchMouseEvent mouseMoved',
      'Input.dispatchMouseEvent mousePressed',
    ]);
  } finally {
    for (const [key, value] of [['HTTP_PORT', saved.HTTP_PORT], ['API_KEY', saved.API_KEY], ['CHROME_CONTROLLER_SOCKET', saved.SOCKET]] as const) {
      if (value === undefined) delete process.env[key];
      else process.env[key] = value;
    }
    extension.close();
    await new Promise((resolve) => setTimeout(resolve, 50));
    relay.close();
  }
});

test('handleMcpToolCall sanitizes extract parameters and forwards windowId on cleanup', async () => {
  const calls: Array<{ action: string; params?: Record<string, unknown> }> = [];
  const fakeRun = async (action: string, params?: Record<string, unknown>) => {
    calls.push({ action, params });
    return { ok: true };
  };

  await handleMcpToolCall('chrome_extract_content', {
    tabId: 5,
    maxDepth: '2; alert(1)',
    maxLength: null,
  }, fakeRun);
  await handleMcpToolCall('chrome_extract_regions', {
    tabId: 5,
    minTextLength: '',
    maxResults: '10); alert(2)',
  }, fakeRun);
  await handleMcpToolCall('chrome_cleanup_ai_tabs', {
    closeTabs: true,
    windowId: 12,
  }, fakeRun);

  assert.equal(calls.length, 3);
  const contentExpr = String(calls[0].params?.expression);
  assert.ok(!contentExpr.includes('alert(1)'));
  assert.match(contentExpr, /const maxDepth = 3;/);
  assert.match(contentExpr, /const maxLength = 15000;/);

  const regionsExpr = String(calls[1].params?.expression);
  assert.ok(!regionsExpr.includes('alert(2)'));
  assert.match(regionsExpr, /text\.length < 30/);
  assert.match(regionsExpr, /regions\.length >= 50/);

  assert.deepEqual(calls[2], {
    action: 'cleanupManagedTabs',
    params: { closeTabs: true, windowId: 12 },
  });
});

test('handleMcpToolCall forwards profileId and windowId when provided and buildHealthReport surfaces profiles', async () => {
  const calls: Array<{ action: string; params?: Record<string, unknown> }> = [];
  const fakeRun = async (action: string, params?: Record<string, unknown>) => {
    calls.push({ action, params });
    return { ok: true };
  };

  await handleMcpToolCall('chrome_query_tabs', { profileId: 'prof_abc' }, fakeRun);
  await handleMcpToolCall('chrome_create_tab', { url: 'https://example.com', windowId: 4, profileId: 'prof_abc' }, fakeRun);
  await handleMcpToolCall('chrome_click', { tabId: 9, selector: '#ok', profileId: 'prof_abc' }, fakeRun);
  await handleMcpToolCall('chrome_type_text', { tabId: 9, text: 'hi', profileId: 'prof_abc' }, fakeRun);

  assert.deepEqual(calls[0], { action: 'queryTabs', params: { queryInfo: {}, profileId: 'prof_abc' } });
  assert.deepEqual(calls[1], { action: 'createTab', params: { url: 'https://example.com', active: undefined, windowId: 4, profileId: 'prof_abc' } });
  assert.deepEqual(calls[2], { action: 'clickSelector', params: { tabId: 9, selector: '#ok', elementId: undefined, profileId: 'prof_abc' } });
  assert.equal(calls[3].action, 'batch');
  assert.equal(calls[3].params?.profileId, 'prof_abc');

  const report = await buildHealthReport(
    async () => ({ state: 'alive', socketPath: '/s', pid: 1, detail: 'ok' }),
    async () => [{ id: 9, profileId: 'prof_abc' }],
    async () => ({ profiles: [{ profileId: 'prof_abc', role: 'leader' }, { profileId: 'prof_def', role: 'peer' }] }),
  );
  assert.deepStrictEqual(report.profiles, [
    { profileId: 'prof_abc', role: 'leader' },
    { profileId: 'prof_def', role: 'peer' },
  ]);

  const degradedReport = await buildHealthReport(
    async () => ({ state: 'alive', socketPath: '/s', pid: 1, detail: 'ok' }),
    async () => { throw new Error('silent extension'); },
    async () => ({ profiles: [{ profileId: 'prof_abc', role: 'leader' }] }),
  );
  assert.strictEqual(degradedReport.success, false);
  assert.deepStrictEqual(degradedReport.profiles, [{ profileId: 'prof_abc', role: 'leader' }]);

  await handleMcpToolCall('chrome_batch', { mode: 'parallel', actions: [{ action: 'queryTabs' }], profileId: 'prof_abc' }, fakeRun);
  await handleMcpToolCall('chrome_mouse', { tabId: 9, action: 'click', x: 1, y: 2, profileId: 'prof_abc' }, fakeRun);
  await handleMcpToolCall('chrome_cleanup_ai_tabs', { closeTabs: false, profileId: 'prof_abc' }, fakeRun);
  assert.equal(calls[4].params?.profileId, 'prof_abc');
  assert.equal(calls[5].params?.profileId, 'prof_abc');
  assert.deepEqual(calls[6], {
    action: 'cleanupManagedTabs',
    params: { closeTabs: false, windowId: undefined, profileId: 'prof_abc' },
  });
});

// ── MCP tools/list Gemini schema compatibility tests ──────────────────────────

const GEMINI_ALLOWED_SCHEMA_KEYWORDS = new Set([
  'type',
  'description',
  'properties',
  'required',
  'items',
  'enum',
  'nullable',
  'format',
  'minimum',
  'maximum',
  'minItems',
  'maxItems',
  'minLength',
  'maxLength',
  'pattern',
  'propertyOrdering',
  'default',
  'example',
]);

const GEMINI_ALLOWED_TYPES = new Set([
  'object',
  'array',
  'string',
  'number',
  'integer',
  'boolean',
]);

function isPlainObject(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

/**
 * Recursively asserts that a JSON Schema conforms to Google Gemini's
 * FunctionDeclaration.parameters (OpenAPI 3.0 Schema proto) subset:
 * - Root schema must be `type: 'object'` (MCP zero-arg tools like
 *   `chrome_controller_health` may keep root `properties: {}`; nested objects must not)
 * - Only Gemini-supported keywords, each valid for the node's `type`
 * - Single valid `type` string
 * - Every `type: 'array'` defines a valid `items` schema
 * - Every nested `type: 'object'` defines non-empty `properties` with non-empty names
 * - `required` and `propertyOrdering` entries exist in `properties`
 * - `enum` is only used on `type: 'string'` with unique non-empty strings
 */
function assertGeminiCompatibleSchema(
  schema: unknown,
  schemaPath: string,
  options: { isRoot: boolean },
): void {
  assert.ok(isPlainObject(schema), `${schemaPath}: schema must be a plain object`);

  for (const key of Object.keys(schema)) {
    assert.ok(
      GEMINI_ALLOWED_SCHEMA_KEYWORDS.has(key),
      `${schemaPath}: unsupported JSON Schema keyword "${key}" for Gemini`,
    );
  }

  assert.equal(
    typeof schema.type,
    'string',
    `${schemaPath}: "type" must be a single string`,
  );
  assert.ok(
    GEMINI_ALLOWED_TYPES.has(schema.type as string),
    `${schemaPath}: unsupported type "${String(schema.type)}"`,
  );
  if (options.isRoot) {
    assert.equal(schema.type, 'object', `${schemaPath}: root tool inputSchema must have type "object"`);
  }

  if (schema.description !== undefined) {
    assert.equal(typeof schema.description, 'string', `${schemaPath}.description must be a string`);
    assert.ok((schema.description as string).trim().length > 0, `${schemaPath}.description must be non-empty`);
  }

  if (schema.nullable !== undefined) {
    assert.equal(typeof schema.nullable, 'boolean', `${schemaPath}.nullable must be a boolean`);
  }

  if (schema.format !== undefined) {
    assert.ok(
      schema.type === 'string' || schema.type === 'number' || schema.type === 'integer',
      `${schemaPath}.format is only valid on string, number, or integer schemas`,
    );
    assert.equal(typeof schema.format, 'string', `${schemaPath}.format must be a string`);
    assert.ok((schema.format as string).trim().length > 0, `${schemaPath}.format must be non-empty`);
  }

  if (schema.enum !== undefined) {
    assert.equal(schema.type, 'string', `${schemaPath}: "enum" is only allowed when type is "string"`);
    assert.ok(Array.isArray(schema.enum) && schema.enum.length > 0, `${schemaPath}.enum must be a non-empty array`);
    const seen = new Set<string>();
    for (const entry of schema.enum) {
      assert.equal(typeof entry, 'string', `${schemaPath}.enum entries must be strings`);
      assert.ok(entry.trim().length > 0, `${schemaPath}.enum entries must be non-empty`);
      assert.ok(!seen.has(entry), `${schemaPath}.enum contains duplicate value "${entry}"`);
      seen.add(entry);
    }
  }

  if (schema.minimum !== undefined || schema.maximum !== undefined) {
    assert.ok(
      schema.type === 'number' || schema.type === 'integer',
      `${schemaPath}: minimum/maximum are only allowed on number or integer schemas`,
    );
    if (schema.minimum !== undefined) {
      assert.ok(typeof schema.minimum === 'number' && Number.isFinite(schema.minimum), `${schemaPath}.minimum must be a finite number`);
    }
    if (schema.maximum !== undefined) {
      assert.ok(typeof schema.maximum === 'number' && Number.isFinite(schema.maximum), `${schemaPath}.maximum must be a finite number`);
    }
    if (typeof schema.minimum === 'number' && typeof schema.maximum === 'number') {
      assert.ok(schema.minimum <= schema.maximum, `${schemaPath}: minimum must be <= maximum`);
    }
  }

  if (schema.minLength !== undefined || schema.maxLength !== undefined || schema.pattern !== undefined) {
    assert.equal(schema.type, 'string', `${schemaPath}: minLength/maxLength/pattern are only allowed on string schemas`);
    if (schema.minLength !== undefined) {
      assert.ok(
        typeof schema.minLength === 'number' && Number.isSafeInteger(schema.minLength) && schema.minLength >= 0,
        `${schemaPath}.minLength must be a non-negative integer`,
      );
    }
    if (schema.maxLength !== undefined) {
      assert.ok(
        typeof schema.maxLength === 'number' && Number.isSafeInteger(schema.maxLength) && schema.maxLength >= 0,
        `${schemaPath}.maxLength must be a non-negative integer`,
      );
    }
    if (typeof schema.minLength === 'number' && typeof schema.maxLength === 'number') {
      assert.ok(schema.minLength <= schema.maxLength, `${schemaPath}: minLength must be <= maxLength`);
    }
    if (schema.pattern !== undefined) {
      assert.equal(typeof schema.pattern, 'string', `${schemaPath}.pattern must be a string`);
      assert.doesNotThrow(() => new RegExp(schema.pattern as string), `${schemaPath}.pattern must be a valid regex`);
    }
  }

  if (schema.minItems !== undefined || schema.maxItems !== undefined) {
    assert.equal(schema.type, 'array', `${schemaPath}: minItems/maxItems are only allowed on array schemas`);
    if (schema.minItems !== undefined) {
      assert.ok(
        typeof schema.minItems === 'number' && Number.isSafeInteger(schema.minItems) && schema.minItems >= 0,
        `${schemaPath}.minItems must be a non-negative integer`,
      );
    }
    if (schema.maxItems !== undefined) {
      assert.ok(
        typeof schema.maxItems === 'number' && Number.isSafeInteger(schema.maxItems) && schema.maxItems >= 0,
        `${schemaPath}.maxItems must be a non-negative integer`,
      );
    }
    if (typeof schema.minItems === 'number' && typeof schema.maxItems === 'number') {
      assert.ok(schema.minItems <= schema.maxItems, `${schemaPath}: minItems must be <= maxItems`);
    }
  }

  if (schema.propertyOrdering !== undefined) {
    assert.equal(schema.type, 'object', `${schemaPath}.propertyOrdering is only allowed on object schemas`);
  }

  if (schema.type === 'array') {
    assert.ok(
      isPlainObject(schema.items),
      `${schemaPath}.items: missing or non-object field on array schema`,
    );
    assertGeminiCompatibleSchema(schema.items, `${schemaPath}.items`, { isRoot: false });
  }

  if (schema.type === 'object') {
    assert.ok(
      isPlainObject(schema.properties),
      `${schemaPath}.properties: missing or non-object field on object schema`,
    );
    const propEntries = Object.entries(schema.properties);
    // MCP requires zero-argument tools to expose root `{ type: 'object', properties: {} }`.
    // Nested objects must always carry non-empty properties because Gemini rejects empty OBJECT nodes.
    if (!options.isRoot) {
      assert.ok(
        propEntries.length > 0,
        `${schemaPath}.properties: nested OBJECT schema must have non-empty properties for Gemini`,
      );
    }
    for (const [propName, propSchema] of propEntries) {
      assert.ok(propName.trim().length > 0, `${schemaPath}.properties contains an empty property name`);
      assertGeminiCompatibleSchema(propSchema, `${schemaPath}.properties[${propName}]`, { isRoot: false });
    }
    if (schema.required !== undefined) {
      assert.ok(Array.isArray(schema.required), `${schemaPath}.required must be an array`);
      const seenRequired = new Set<string>();
      for (const reqName of schema.required) {
        assert.equal(typeof reqName, 'string', `${schemaPath}.required entries must be strings`);
        assert.ok(!seenRequired.has(reqName), `${schemaPath}.required contains duplicate "${reqName}"`);
        seenRequired.add(reqName);
        assert.ok(
          Object.prototype.hasOwnProperty.call(schema.properties, reqName),
          `${schemaPath}.required references unknown property "${reqName}"`,
        );
      }
    }
    if (schema.propertyOrdering !== undefined) {
      assert.ok(Array.isArray(schema.propertyOrdering), `${schemaPath}.propertyOrdering must be an array`);
      const seenOrder = new Set<string>();
      for (const propName of schema.propertyOrdering) {
        assert.equal(typeof propName, 'string', `${schemaPath}.propertyOrdering entries must be strings`);
        assert.ok(!seenOrder.has(propName), `${schemaPath}.propertyOrdering contains duplicate "${propName}"`);
        seenOrder.add(propName);
        assert.ok(
          Object.prototype.hasOwnProperty.call(schema.properties, propName),
          `${schemaPath}.propertyOrdering references unknown property "${propName}"`,
        );
      }
    }
  }

  if (schema.default !== undefined) {
    assertValueMatchesSchema(schema.default, schema, `${schemaPath}.default`);
  }
  if (schema.example !== undefined) {
    assertValueMatchesSchema(schema.example, schema, `${schemaPath}.example`);
  }
}

function assertValueMatchesSchema(value: unknown, schema: Record<string, unknown>, valuePath: string): void {
  const expectedType = schema.type as string;
  if (expectedType === 'string') {
    assert.equal(typeof value, 'string', `${valuePath} must be a string`);
    if (Array.isArray(schema.enum)) {
      assert.ok(schema.enum.includes(value), `${valuePath} value "${value}" not in enum ${JSON.stringify(schema.enum)}`);
    }
    return;
  }
  if (expectedType === 'number') {
    assert.equal(typeof value, 'number', `${valuePath} must be a number`);
    assert.ok(Number.isFinite(value), `${valuePath} must be finite`);
    return;
  }
  if (expectedType === 'integer') {
    assert.ok(typeof value === 'number' && Number.isSafeInteger(value), `${valuePath} must be an integer`);
    return;
  }
  if (expectedType === 'boolean') {
    assert.equal(typeof value, 'boolean', `${valuePath} must be a boolean`);
    return;
  }
  if (expectedType === 'array') {
    assert.ok(Array.isArray(value), `${valuePath} must be an array`);
    if (typeof schema.minItems === 'number') {
      assert.ok(value.length >= schema.minItems, `${valuePath} must have at least ${schema.minItems} items`);
    }
    if (typeof schema.maxItems === 'number') {
      assert.ok(value.length <= schema.maxItems, `${valuePath} must have at most ${schema.maxItems} items`);
    }
    const itemsSchema = schema.items as Record<string, unknown>;
    value.forEach((item, idx) => assertValueMatchesSchema(item, itemsSchema, `${valuePath}[${idx}]`));
    return;
  }
  if (expectedType === 'object') {
    assert.ok(isPlainObject(value), `${valuePath} must be a plain object`);
    const props = (schema.properties ?? {}) as Record<string, Record<string, unknown>>;
    if (Array.isArray(schema.required)) {
      for (const reqKey of schema.required as string[]) {
        assert.ok(
          value[reqKey] !== undefined,
          `${valuePath} is missing required key "${reqKey}"`,
        );
      }
    }
    for (const [key, entryVal] of Object.entries(value)) {
      if (entryVal === undefined) continue;
      assert.ok(
        Object.prototype.hasOwnProperty.call(props, key),
        `${valuePath} has undocumented property "${key}"`,
      );
      assertValueMatchesSchema(entryVal, props[key], `${valuePath}.${key}`);
    }
  }
}

const MCP_ENTRY_PATH = fileURLToPath(new URL('./mcp.ts', import.meta.url));
const MCP_LIST_TOOLS_TIMEOUT_MS = 15_000;

async function listMcpTools() {
  const transport = new StdioClientTransport({
    command: process.execPath,
    args: ['--import', 'tsx', MCP_ENTRY_PATH],
    stderr: 'pipe',
  });
  let stderrTail = '';
  transport.stderr?.on('data', (chunk: Buffer | string) => {
    stderrTail = (stderrTail + chunk.toString()).slice(-4096);
  });
  const client = new Client(
    { name: 'mcp-schema-test-client', version: '1.0.0' },
    { capabilities: {} },
  );
  try {
    await client.connect(transport, { timeout: MCP_LIST_TOOLS_TIMEOUT_MS });
    return await client.listTools(undefined, { timeout: MCP_LIST_TOOLS_TIMEOUT_MS });
  } catch (error) {
    const detail = stderrTail.trim();
    if (detail) {
      throw new Error(`${(error as Error).message}\nMCP server stderr:\n${detail}`);
    }
    throw error;
  } finally {
    await client.close().catch(() => {});
    await transport.close().catch(() => {});
  }
}

test('assertGeminiCompatibleSchema rejects invalid Gemini schema constructs', () => {
  const invalidSchemas: Array<{ label: string; schema: unknown; isRoot: boolean; match: RegExp }> = [
    { label: 'non-object root schema', schema: { type: 'string' }, isRoot: true, match: /root tool inputSchema must have type "object"/ },
    { label: 'array without items', schema: { type: 'array' }, isRoot: false, match: /\.items: missing/ },
    { label: 'array with empty items', schema: { type: 'array', items: {} }, isRoot: false, match: /"type" must be a single string/ },
    { label: 'array with tuple items', schema: { type: 'array', items: [{ type: 'string' }] }, isRoot: false, match: /\.items: missing or non-object/ },
    { label: 'minItems on non-array', schema: { type: 'string', minItems: 1 }, isRoot: false, match: /minItems\/maxItems are only allowed on array/ },
    { label: 'minItems greater than maxItems', schema: { type: 'array', items: { type: 'string' }, minItems: 3, maxItems: 1 }, isRoot: false, match: /minItems must be <= maxItems/ },
    { label: 'nested object without properties', schema: { type: 'object' }, isRoot: false, match: /\.properties: missing/ },
    { label: 'nested object with empty properties', schema: { type: 'object', properties: {} }, isRoot: false, match: /non-empty properties/ },
    { label: 'empty property name', schema: { type: 'object', properties: { '': { type: 'string' } } }, isRoot: true, match: /empty property name/ },
    { label: 'additionalProperties keyword', schema: { type: 'object', properties: { a: { type: 'string' } }, additionalProperties: false }, isRoot: true, match: /unsupported JSON Schema keyword "additionalProperties"/ },
    { label: 'anyOf keyword', schema: { anyOf: [{ type: 'string' }] }, isRoot: false, match: /unsupported JSON Schema keyword "anyOf"/ },
    { label: 'oneOf keyword', schema: { oneOf: [{ type: 'string' }] }, isRoot: false, match: /unsupported JSON Schema keyword "oneOf"/ },
    { label: '$ref keyword', schema: { $ref: '#/defs/x' }, isRoot: false, match: /unsupported JSON Schema keyword "\$ref"/ },
    { label: 'const keyword', schema: { type: 'string', const: 'x' }, isRoot: false, match: /unsupported JSON Schema keyword "const"/ },
    { label: 'type array', schema: { type: ['string', 'null'] }, isRoot: false, match: /"type" must be a single string/ },
    { label: 'required references unknown property', schema: { type: 'object', properties: { a: { type: 'string' } }, required: ['missing'] }, isRoot: true, match: /unknown property "missing"/ },
    { label: 'enum on non-string', schema: { type: 'number', enum: [1, 2] }, isRoot: false, match: /"enum" is only allowed when type is "string"/ },
    { label: 'empty enum array', schema: { type: 'string', enum: [] }, isRoot: false, match: /enum must be a non-empty array/ },
    { label: 'empty enum string entry', schema: { type: 'string', enum: [''] }, isRoot: false, match: /enum entries must be non-empty/ },
    { label: 'duplicate enum entry', schema: { type: 'string', enum: ['a', 'a'] }, isRoot: false, match: /duplicate value "a"/ },
    { label: 'minimum on string', schema: { type: 'string', minimum: 1 }, isRoot: false, match: /minimum\/maximum are only allowed on number or integer/ },
    { label: 'minimum greater than maximum', schema: { type: 'number', minimum: 10, maximum: 5 }, isRoot: false, match: /minimum must be <= maximum/ },
    { label: 'minLength on number', schema: { type: 'number', minLength: 1 }, isRoot: false, match: /minLength\/maxLength\/pattern are only allowed on string/ },
    { label: 'invalid regex pattern', schema: { type: 'string', pattern: '[' }, isRoot: false, match: /valid regex/ },
    { label: 'propertyOrdering on non-object', schema: { type: 'string', propertyOrdering: ['a'] }, isRoot: false, match: /only allowed on object/ },
    { label: 'propertyOrdering unknown key', schema: { type: 'object', properties: { a: { type: 'string' } }, propertyOrdering: ['b'] }, isRoot: true, match: /propertyOrdering references unknown property "b"/ },
    { label: 'default value type mismatch', schema: { type: 'number', default: 'nope' }, isRoot: false, match: /must be a number/ },
  ];

  for (const { label, schema, isRoot, match } of invalidSchemas) {
    assert.throws(
      () => assertGeminiCompatibleSchema(schema, label, { isRoot }),
      match,
      `Expected validator to reject: ${label}`,
    );
  }
});

test('every MCP tool inputSchema from tools/list satisfies Gemini schema constraints', { timeout: MCP_LIST_TOOLS_TIMEOUT_MS }, async () => {
  const { tools } = await listMcpTools();
  assert.equal(tools.length, 20, `Expected 20 MCP tools, got ${tools.length}`);

  const errors: string[] = [];
  for (const tool of tools) {
    try {
      assert.ok(typeof tool.name === 'string' && tool.name.length > 0, 'tool must have a non-empty name');
      assert.ok(typeof tool.description === 'string' && tool.description.length > 0, `${tool.name} must have a description`);
      assertGeminiCompatibleSchema(tool.inputSchema, `${tool.name}.inputSchema`, { isRoot: true });
    } catch (err) {
      errors.push((err as Error).message);
    }
  }
  assert.deepEqual(errors, [], `Gemini-incompatible MCP tool schemas:\n${errors.join('\n')}`);
});

test('chrome_batch and chrome_query_tabs schemas accurately cover all batch actions, CDP helpers, and query filters', { timeout: MCP_LIST_TOOLS_TIMEOUT_MS }, async () => {
  const { tools } = await listMcpTools();
  const byName = new Map(tools.map((tool) => [tool.name, tool]));

  const batchTool = byName.get('chrome_batch');
  assert.ok(batchTool, 'chrome_batch tool must exist');
  const batchSchema = batchTool.inputSchema as Record<string, unknown>;
  const batchProps = batchSchema.properties as Record<string, Record<string, unknown>>;
  const actionsSchema = batchProps.actions;
  assert.equal(actionsSchema.type, 'array');
  const itemSchema = actionsSchema.items as Record<string, unknown>;
  assert.equal(itemSchema.type, 'object');
  assert.deepEqual(itemSchema.required, ['action']);

  const itemProps = itemSchema.properties as Record<string, Record<string, unknown>>;
  assert.deepEqual(
    new Set(itemProps.action.enum as string[]),
    ALLOWED_BATCH_ACTIONS,
    'chrome_batch action enum must stay in lockstep with ALLOWED_BATCH_ACTIONS',
  );
  assert.deepEqual(
    new Set(itemProps.method.enum as string[]),
    BATCH_CDP_METHODS,
    'chrome_batch method enum must stay in lockstep with BATCH_CDP_METHODS',
  );

  // Representative payloads for every ALLOWED_BATCH_ACTIONS entry plus handleMcpToolCall batch outputs.
  const dispatchedBatches: Array<{ action: string; params?: Record<string, unknown> }> = [];
  const captureRun = async (action: string, params?: Record<string, unknown>) => {
    dispatchedBatches.push({ action, params });
    return { mode: 'sequential', results: [], success: true };
  };
  await handleMcpToolCall('chrome_type_text', { tabId: 7, text: 'hello' }, captureRun);
  for (const mouseAction of ['move', 'press', 'release', 'click'] as const) {
    await handleMcpToolCall('chrome_mouse', { tabId: 7, action: mouseAction, x: 10, y: 20 }, captureRun);
  }
  const helperBatchItems = dispatchedBatches.flatMap((call) => {
    assert.equal(call.action, 'batch');
    return (call.params?.actions ?? []) as Record<string, unknown>[];
  });

  const perActionPayloads: Record<string, unknown>[] = [
    { action: 'createTab', url: 'https://example.com', active: true },
    { action: 'queryTabs', queryInfo: { active: true, currentWindow: true, url: 'https://example.com/*' } },
    { action: 'selectTab', tabId: 1, activate: true },
    { action: 'removeTab', tabId: 1 },
    { action: 'updateTab', tabId: 1, url: 'https://example.com', active: false },
    { action: 'executeScript', tabId: 1, funcBody: 'return document.title;', requiredVersion: '1.3' },
    { action: 'clickSelector', tabId: 1, selector: '#btn', elementId: 2 },
    { action: 'fillSelector', tabId: 1, selector: '#in', elementId: 3, text: 'hi' },
    { action: 'selectOption', tabId: 1, selector: '#sel', elementId: 4, value: 'opt1' },
    { action: 'snapshotElements', tabId: 1, showOverlay: true },
    { action: 'getPageErrors', tabId: 1 },
    { action: 'captureScreenshot', tabId: 1, screenshotOptions: { format: 'png', quality: 90, fromSurface: true, captureBeyondViewport: false } },
    { action: 'captureVideo', tabId: 1, fps: 5, duration: 2, format: 'jpeg', quality: 80 },
    { action: 'releaseTab', tabId: 1, reason: 'done' },
    { action: 'ensureDebugger', tabId: 1, requiredVersion: '1.3' },
    { action: 'attachDebugger', tabId: 1, requiredVersion: '1.3' },
    { action: 'detachDebugger', tabId: 1 },
    { action: 'visualizeAction', tabId: 1, type: 'click', x: 10, y: 20, active: true, detail: 'Click', button: 'left' },
    { action: 'evaluateOnPage', tabId: 1, expression: '1+1', returnByValue: true, awaitPromise: true },
    { action: 'getConsoleLogs', tabId: 1, timeoutMs: 2000 },
    { action: 'cleanupManagedTabs', closeTabs: false, windowId: 1 },
    { action: 'setOverlayHidden', hidden: true },
    { action: 'getOverlayState' },
    { action: 'sendCommand', tabId: 1, method: 'Input.insertText', commandParams: { text: 'a', animateTyping: false, typingDelayMs: 50, typingJitterMs: 0, sound: false } },
    { action: 'sendCommand', tabId: 1, method: 'Input.dispatchMouseEvent', commandParams: { type: 'mousePressed', x: 1, y: 2, button: 'left', clickCount: 1, modifiers: 0, buttons: 1, deltaX: 0, deltaY: 0 } },
    { action: 'queryTabs', requestTimeoutMs: 5000 },
  ];

  const coveredActions = new Set(perActionPayloads.map((p) => p.action as string));
  assert.deepEqual(coveredActions, ALLOWED_BATCH_ACTIONS, 'test must cover every allowed batch action');

  const batchArgs = { mode: 'sequential', stopOnError: true, actions: [...helperBatchItems, ...perActionPayloads] };
  assertValueMatchesSchema(batchArgs, batchSchema, 'chrome_batch.args');
  await handleMcpToolCall('chrome_batch', batchArgs, captureRun);
  assert.deepEqual(dispatchedBatches.at(-1), { action: 'batch', params: batchArgs });

  // Negative schema checks on chrome_batch: rejects empty actions, missing required fields, disallowed actions/methods, and undocumented keys.
  assert.throws(() => assertValueMatchesSchema({}, batchSchema, 'missing-actions'), /missing required key "actions"/);
  assert.throws(() => assertValueMatchesSchema({ actions: [] }, batchSchema, 'empty-actions'), /at least 1 items/);
  assert.throws(() => assertValueMatchesSchema({ actions: [{}] }, batchSchema, 'missing-action-key'), /missing required key "action"/);
  assert.throws(() => assertValueMatchesSchema({ actions: [{ action: 'createWindow' }] }, batchSchema, 'disallowed-action'), /not in enum/);
  assert.throws(() => assertValueMatchesSchema({ actions: [{ action: 'sendCommand', tabId: 1, method: 'Network.enable' }] }, batchSchema, 'disallowed-method'), /not in enum/);
  assert.throws(() => assertValueMatchesSchema({ actions: [{ action: 'queryTabs', unknownParam: 1 }] }, batchSchema, 'unknown-param'), /undocumented property "unknownParam"/);

  const queryTabsTool = byName.get('chrome_query_tabs');
  assert.ok(queryTabsTool, 'chrome_query_tabs tool must exist');
  const queryTabsSchema = queryTabsTool.inputSchema as Record<string, unknown>;
  assertValueMatchesSchema(
    {
      queryInfo: {
        active: true,
        currentWindow: true,
        lastFocusedWindow: false,
        pinned: false,
        audible: false,
        muted: false,
        highlighted: false,
        discarded: false,
        autoDiscardable: true,
        status: 'complete',
        title: 'Example',
        url: 'https://example.com/*',
        groupId: 1,
        windowId: 2,
        windowType: 'normal',
        index: 0,
      },
    },
    queryTabsSchema,
    'chrome_query_tabs.args',
  );

  // Negative schema checks on chrome_query_tabs.
  assert.throws(() => assertValueMatchesSchema({ queryInfo: { status: 'bogus' } }, queryTabsSchema, 'bad-status'), /not in enum/);
  assert.throws(() => assertValueMatchesSchema({ queryInfo: { windowType: 'sidepanel' } }, queryTabsSchema, 'bad-windowType'), /not in enum/);
  assert.throws(() => assertValueMatchesSchema({ queryInfo: { unexpected: true } }, queryTabsSchema, 'bad-query-key'), /undocumented property "unexpected"/);
});

test('MCP startup handshake and tools/list load zero node_modules and zero heavy runtime modules, then tools/call lazily loads runtime', { timeout: 20_000 }, async () => {
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'mcp-startup-isolation-'));
  const outDir = path.join(tmpRoot, 'dist');
  const preloadPath = path.join(tmpRoot, 'preload.mjs');
  const loadedLogPath = path.join(tmpRoot, 'loaded.json');
  const missingSocketPath = path.join(tmpRoot, 'missing.sock');
  const tscBin = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../node_modules/.bin/tsc');
  const tsconfigPath = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../tsconfig.json');
  const repoNodeModules = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../node_modules');

  try {
    fs.symlinkSync(repoNodeModules, path.join(tmpRoot, 'node_modules'), 'dir');
    execFileSync(
      tscBin,
      ['-p', tsconfigPath, '--outDir', outDir, '--declaration', 'false', '--declarationMap', 'false', '--sourceMap', 'false'],
      { stdio: 'pipe' },
    );

    fs.writeFileSync(
      preloadPath,
      [
        "import fs from 'node:fs';",
        "import { registerHooks } from 'node:module';",
        'const loaded = [];',
        'registerHooks({',
        '  load(url, context, nextLoad) {',
        '    loaded.push(url);',
        '    return nextLoad(url, context);',
        '  },',
        '});',
        "process.on('exit', () => {",
        '  const out = process.env.MCP_LOADED_MODULES_OUT;',
        '  if (out) fs.writeFileSync(out, JSON.stringify(loaded));',
        '});',
      ].join('\n'),
    );

    const mcpJsPath = path.join(outDir, 'mcp.js');
    const child = spawn(process.execPath, ['--import', pathToFileURL(preloadPath).href, mcpJsPath], {
      env: { ...process.env, MCP_LOADED_MODULES_OUT: loadedLogPath, CHROME_CONTROLLER_SOCKET: missingSocketPath },
      stdio: ['pipe', 'pipe', 'pipe'],
    });

    let stdoutBuf = '';
    let stderr = '';
    const responses: Array<{ id: number | null; result?: Record<string, unknown>; error?: { code: number } }> = [];
    const waiters: Array<() => void> = [];
    child.stdout.on('data', (chunk: Buffer) => {
      stdoutBuf += chunk.toString();
      while (stdoutBuf.includes('\n')) {
        const idx = stdoutBuf.indexOf('\n');
        const line = stdoutBuf.slice(0, idx).trim();
        stdoutBuf = stdoutBuf.slice(idx + 1);
        if (line) responses.push(JSON.parse(line));
      }
      for (const wake of waiters.splice(0)) wake();
    });
    child.stderr.on('data', (chunk: Buffer) => { stderr += chunk.toString(); });

    const waitForResponseCount = (expected: number) =>
      new Promise<void>((resolve, reject) => {
        if (responses.length >= expected) {
          resolve();
          return;
        }
        const timer = setTimeout(() => reject(new Error(`Timed out waiting for ${expected} responses (got ${responses.length})`)), 5000);
        const check = () => {
          if (responses.length >= expected) {
            clearTimeout(timer);
            resolve();
          } else {
            waiters.push(check);
          }
        };
        waiters.push(check);
      });

    const sendLine = (msg: Record<string, unknown>) => {
      child.stdin.write(`${JSON.stringify(msg)}\n`);
    };

    // Phase 1: startup + discovery must complete without loading runtime/node_modules.
    sendLine({
      jsonrpc: '2.0',
      id: 1,
      method: 'initialize',
      params: { protocolVersion: '2025-11-25', capabilities: {}, clientInfo: { name: 'isolation-test', version: '1.0' } },
    });
    sendLine({ jsonrpc: '2.0', method: 'notifications/initialized' });
    sendLine({ jsonrpc: '2.0', id: 2, method: 'server/discover' });
    sendLine({ jsonrpc: '2.0', id: 3, method: 'ping' });
    sendLine({ jsonrpc: '2.0', id: 4, method: 'tools/list' });
    await waitForResponseCount(4);

    // Phase 2: inspect loaded modules right after tools/list? Verify after exit AND also exercise
    // a real compiled tools/call (chrome_controller_health) in a second short-lived check or here.
    child.stdin.end();
    const exitCode = await new Promise<number | null>((resolve, reject) => {
      child.once('error', reject);
      child.once('close', resolve);
    });
    assert.equal(exitCode, 0, `MCP server exited with ${exitCode}: ${stderr}`);

    assert.equal(responses.length, 4, `Expected 4 responses (notification must produce none), got ${responses.length}`);
    assert.equal(responses[0].id, 1);
    assert.equal(responses[0].result?.protocolVersion, '2025-11-25');
    assert.deepEqual(responses[0].result?.serverInfo, { name: 'chrome-controller', version: '1.3.3' });
    assert.equal(responses[1].id, 2);
    assert.equal(responses[1].error?.code, -32601);
    assert.equal(responses[2].id, 3);
    assert.deepEqual(responses[2].result, {});
    assert.equal(responses[3].id, 4);
    assert.equal((responses[3].result?.tools as unknown[])?.length, MCP_TOOLS.length);

    const loadedUrls = JSON.parse(fs.readFileSync(loadedLogPath, 'utf8')) as string[];
    const fileUrls = loadedUrls.filter((u) => u.startsWith('file://'));
    const nodeModuleUrls = fileUrls.filter((u) => u.includes('/node_modules/'));
    assert.deepEqual(nodeModuleUrls, [], `Expected zero node_modules loaded at startup, got:\n${nodeModuleUrls.join('\n')}`);

    const forbiddenRuntimeFiles = [
      '/mcp-runtime.js',
      '/pqc-ipc.js',
      '/native-host.js',
      '/watchdog.js',
      '/server.js',
      '/ipc-client.js',
      '/tool-helpers.js',
    ];
    for (const forbidden of forbiddenRuntimeFiles) {
      assert.ok(
        !fileUrls.some((u) => u.endsWith(forbidden)),
        `Startup loaded heavy runtime module ${forbidden}: ${fileUrls.join(', ')}`,
      );
    }

    // Phase 3: run compiled dist/mcp.js and exercise chrome_controller_health via tools/call
    // to confirm compiled lazy-loading of mcp-runtime.js works when the host is down.
    const healthOut = execFileSync(
      process.execPath,
      [mcpJsPath],
      {
        env: { ...process.env, CHROME_CONTROLLER_SOCKET: missingSocketPath },
        input: [
          JSON.stringify({ jsonrpc: '2.0', id: 1, method: 'initialize', params: { protocolVersion: '2025-11-25' } }),
          JSON.stringify({ jsonrpc: '2.0', id: 2, method: 'tools/call', params: { name: 'chrome_controller_health', arguments: {} } }),
        ].join('\n') + '\n',
        encoding: 'utf8',
      },
    );
    const healthLines = healthOut.trim().split('\n').map((l) => JSON.parse(l) as { id: number; result?: { content?: Array<{ text: string }> } });
    assert.equal(healthLines.length, 2);
    const report = JSON.parse(healthLines[1].result!.content![0].text) as { success: boolean; hostState: string };
    assert.equal(report.success, false);
    assert.equal(report.hostState, 'down');
  } finally {
    fs.rmSync(tmpRoot, { recursive: true, force: true });
  }
});

test('MCP client stdio transport lazily loads runtime on tools/call and handles both success and tool errors', { timeout: MCP_LIST_TOOLS_TIMEOUT_MS }, async () => {
  const socketDir = fs.mkdtempSync(path.join(os.tmpdir(), 'mcp-stdio-call-'));
  const socketPath = path.join(socketDir, 'ipc.sock');
  const server = net.createServer((socket) => {
    attachPqcFakeServer(socket, mcpPqcCfg!, (req, responder) => {
      responder.sendEncrypted({
        success: true,
        result: [{ id: 42, title: 'Lazy Loaded Tab', actionSeen: req.action }],
      });
    });
  });
  await new Promise<void>((resolve) => server.listen(socketPath, resolve));

  const transport = new StdioClientTransport({
    command: process.execPath,
    args: ['--import', 'tsx', MCP_ENTRY_PATH],
    env: {
      ...process.env,
      CHROME_CONTROLLER_SOCKET: socketPath,
    },
    stderr: 'pipe',
  });
  const client = new Client({ name: 'mcp-lazy-call-client', version: '1.0.0' }, { capabilities: {} });

  try {
    await client.connect(transport, { timeout: MCP_LIST_TOOLS_TIMEOUT_MS });
    await client.ping({ timeout: MCP_LIST_TOOLS_TIMEOUT_MS });

    const okResult = await client.callTool(
      { name: 'chrome_query_tabs', arguments: {} },
      undefined,
      { timeout: MCP_LIST_TOOLS_TIMEOUT_MS },
    );
    assert.notEqual(okResult.isError, true);
    const content = okResult.content as Array<{ type: string; text: string }>;
    assert.equal(content[0].type, 'text');
    const parsed = JSON.parse(content[0].text) as Array<{ id: number; title: string; actionSeen: string }>;
    assert.deepEqual(parsed, [{ id: 42, title: 'Lazy Loaded Tab', actionSeen: 'queryTabs' }]);

    await new Promise<void>((resolve) => server.close(() => resolve()));
    const errResult = await client.callTool(
      { name: 'chrome_query_tabs', arguments: {} },
      undefined,
      { timeout: MCP_LIST_TOOLS_TIMEOUT_MS },
    );
    assert.equal(errResult.isError, true);
    const errContent = errResult.content as Array<{ type: string; text: string }>;
    assert.match(errContent[0].text, /NATIVE_IPC_UNAVAILABLE/);
  } finally {
    await client.close().catch(() => {});
    await transport.close().catch(() => {});
    await new Promise<void>((resolve) => server.close(() => resolve()));
    fs.rmSync(socketDir, { recursive: true, force: true });
  }
});

test('createMcpMessageHandler negotiates protocol versions and rejects invalid JSON-RPC payloads', async () => {
  let called = 0;
  const handle = createMcpMessageHandler(async (name, args) => {
    called += 1;
    return { content: [{ type: 'text', text: `${name}:${JSON.stringify(args)}` }] };
  });

  // Protocol negotiation: known version echoed, unknown version falls back to latest.
  const initKnown = await handle(JSON.stringify({
    jsonrpc: '2.0',
    id: 'init-1',
    method: 'initialize',
    params: { protocolVersion: '2024-11-05' },
  }));
  assert.equal((initKnown?.result as { protocolVersion: string }).protocolVersion, '2024-11-05');

  const initUnknown = await handle(JSON.stringify({
    jsonrpc: '2.0',
    id: 0,
    method: 'initialize',
    params: { protocolVersion: '2099-01-01' },
  }));
  assert.equal(initUnknown?.id, 0);
  assert.equal((initUnknown?.result as { protocolVersion: string }).protocolVersion, '2025-11-25');

  // Non-object params are rejected across initialize, ping, tools/list, and tools/call.
  assert.equal((await handle(JSON.stringify({ jsonrpc: '2.0', id: 3, method: 'initialize', params: ['invalid'] })))?.error?.code, -32602);
  assert.equal((await handle(JSON.stringify({ jsonrpc: '2.0', id: 31, method: 'ping', params: 123 })))?.error?.code, -32602);
  assert.equal((await handle(JSON.stringify({ jsonrpc: '2.0', id: 32, method: 'tools/list', params: 'bad' })))?.error?.code, -32602);

  // Malformed JSON, non-objects, and invalid JSON-RPC envelopes.
  assert.equal((await handle('{not valid json'))?.error?.code, -32700);
  assert.equal((await handle('"a raw json string"'))?.error?.code, -32600);
  assert.equal((await handle('[1, 2, 3]'))?.error?.code, -32600);
  assert.equal((await handle(JSON.stringify({ jsonrpc: '1.0', id: 4, method: 'ping' })))?.error?.code, -32600);
  assert.equal((await handle(JSON.stringify({ jsonrpc: '2.0', id: 5, method: '' })))?.error?.code, -32600);
  assert.equal((await handle(JSON.stringify({ jsonrpc: '2.0', id: { bad: true }, method: 'ping' })))?.error?.code, -32600);
  assert.equal((await handle(JSON.stringify({ jsonrpc: '2.0', id: null, method: 'ping' })))?.id, null);

  // Notifications (including tools/call without id) neither execute handlers nor produce responses.
  assert.equal(await handle(JSON.stringify({ jsonrpc: '2.0', method: 'notifications/initialized' })), undefined);
  assert.equal(await handle(JSON.stringify({ jsonrpc: '2.0', method: 'tools/call', params: { name: 'demo' } })), undefined);
  assert.equal(called, 0);
  assert.equal(await handle('   '), undefined);

  // tools/call validation and error wrapping (including non-Error rejections).
  assert.equal((await handle(JSON.stringify({ jsonrpc: '2.0', id: 6, method: 'tools/call', params: {} })))?.error?.code, -32602);
  assert.equal((await handle(JSON.stringify({ jsonrpc: '2.0', id: 61, method: 'tools/call', params: { name: '' } })))?.error?.code, -32602);
  assert.equal((await handle(JSON.stringify({ jsonrpc: '2.0', id: 7, method: 'tools/call', params: { name: 'ping', arguments: ['not-object'] } })))?.error?.code, -32602);
  assert.equal((await handle(JSON.stringify({ jsonrpc: '2.0', id: 71, method: 'tools/call', params: { name: 'ping', arguments: null } })))?.error?.code, -32602);
  assert.equal((await handle(JSON.stringify({ jsonrpc: '2.0', id: 72, method: 'tools/call', params: { name: 'ping', arguments: 'bad' } })))?.error?.code, -32602);

  const okCall = await handle(JSON.stringify({ jsonrpc: '2.0', id: 8, method: 'tools/call', params: { name: 'demo', arguments: { x: 1 } } }));
  assert.deepEqual(okCall?.result, { content: [{ type: 'text', text: 'demo:{"x":1}' }] });

  const throwingHandle = createMcpMessageHandler(async (name) => {
    if (name === 'null-throw') throw null;
    throw new Error('boom');
  });
  const errCall = await throwingHandle(JSON.stringify({ jsonrpc: '2.0', id: 9, method: 'tools/call', params: { name: 'demo' } }));
  assert.deepEqual(errCall?.result, { isError: true, content: [{ type: 'text', text: 'Error: boom' }] });
  const nullErrCall = await throwingHandle(JSON.stringify({ jsonrpc: '2.0', id: 10, method: 'tools/call', params: { name: 'null-throw' } }));
  assert.deepEqual(nullErrCall?.result, { isError: true, content: [{ type: 'text', text: 'Error: null' }] });
});

test('startStdioMcpServer handles split multi-byte UTF-8, multi-line chunks exceeding maxBufferBytes, oversized-frame recovery, and EOF with in-flight calls', async () => {
  const stdin = new PassThrough();
  const stdout = new PassThrough();
  const lines: string[] = [];
  const waiters: Array<() => void> = [];
  let outBuf = '';
  stdout.on('data', (chunk: Buffer) => {
    outBuf += chunk.toString('utf8');
    while (outBuf.includes('\n')) {
      const idx = outBuf.indexOf('\n');
      lines.push(outBuf.slice(0, idx));
      outBuf = outBuf.slice(idx + 1);
    }
    for (const wake of waiters.splice(0)) wake();
  });

  const waitForLines = (count: number) =>
    new Promise<void>((resolve, reject) => {
      if (lines.length >= count) {
        resolve();
        return;
      }
      const timer = setTimeout(() => reject(new Error(`Timed out waiting for ${count} stdout lines (got ${lines.length})`)), 3000);
      const check = () => {
        if (lines.length >= count) {
          clearTimeout(timer);
          resolve();
        } else {
          waiters.push(check);
        }
      };
      waiters.push(check);
    });

  let releaseInFlight!: () => void;
  const inFlightGate = new Promise<void>((resolve) => { releaseInFlight = resolve; });

  const srv = startStdioMcpServer(
    stdin,
    stdout,
    async (name, args) => {
      if (name === 'slow') await inFlightGate;
      return { content: [{ type: 'text', text: `${name}:${String(args.text)}` }] };
    },
    { maxBufferBytes: 128 },
  );

  try {
    // 1. Split a multi-byte UTF-8 emoji across two chunks with CRLF line ending.
    const msgBuf = Buffer.from(`${JSON.stringify({ jsonrpc: '2.0', id: 1, method: 'tools/call', params: { name: 'echo', arguments: { text: '🚀' } } })}\r\n`, 'utf8');
    const emojiIdx = msgBuf.indexOf(0xf0);
    stdin.write(msgBuf.subarray(0, emojiIdx + 2));
    stdin.write(msgBuf.subarray(emojiIdx + 2));
    await waitForLines(1);

    // 2. Two valid lines in ONE chunk whose combined byte length exceeds maxBufferBytes (128).
    const twoPings =
      `${JSON.stringify({ jsonrpc: '2.0', id: 10, method: 'ping', params: { pad: 'a'.repeat(40) } })}\n` +
      `${JSON.stringify({ jsonrpc: '2.0', id: 11, method: 'ping', params: { pad: 'b'.repeat(40) } })}\n`;
    assert.ok(Buffer.byteLength(twoPings) > 128);
    stdin.write(twoPings);
    await waitForLines(3);

    // 3. Two oversized lines in ONE chunk must BOTH be rejected, followed by a valid ping.
    stdin.write(`${'x'.repeat(150)}\n${'y'.repeat(150)}\n${JSON.stringify({ jsonrpc: '2.0', id: 2, method: 'ping' })}\n`);
    await waitForLines(6);

    // 4. Send an async tools/call without trailing newline and immediately close stdin (EOF)
    //    before the handler resolves; its response must still be written once resolved.
    stdin.end(JSON.stringify({ jsonrpc: '2.0', id: 3, method: 'tools/call', params: { name: 'slow', arguments: { text: 'eof-ok' } } }));
    await new Promise((r) => setTimeout(r, 20));
    assert.equal(lines.length, 6);
    releaseInFlight();
    await waitForLines(7);

    const parsed = lines.map((l) => JSON.parse(l) as { id: number | null; result?: { content?: Array<{ text: string }> }; error?: { code: number } });
    assert.equal(parsed[0].id, 1);
    assert.equal(parsed[0].result?.content?.[0].text, 'echo:🚀');
    assert.equal(parsed[1].id, 10);
    assert.deepEqual(parsed[1].result, {});
    assert.equal(parsed[2].id, 11);
    assert.deepEqual(parsed[2].result, {});
    assert.equal(parsed[3].id, null);
    assert.equal(parsed[3].error?.code, -32600);
    assert.equal(parsed[4].id, null);
    assert.equal(parsed[4].error?.code, -32600);
    assert.equal(parsed[5].id, 2);
    assert.deepEqual(parsed[5].result, {});
    assert.equal(parsed[6].id, 3);
    assert.equal(parsed[6].result?.content?.[0].text, 'slow:eof-ok');
  } finally {
    releaseInFlight();
    srv.close();
  }
});

test('startStdioMcpServer handles stdout error cleanly without throwing', () => {
  const stdin = new PassThrough();
  const stdout = new PassThrough();
  const srv = startStdioMcpServer(stdin, stdout);
  stdout.emit('error', Object.assign(new Error('EPIPE'), { code: 'EPIPE' }));
  stdin.write(`${JSON.stringify({ jsonrpc: '2.0', id: 1, method: 'ping' })}\n`);
  srv.close();
});
