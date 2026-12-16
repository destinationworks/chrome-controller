/**
 * Unit tests for the Native Messaging host (src/native-host.ts).
 *
 * Run: npx tsx --test src/native-host.test.ts
 */

import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import os from 'node:os';
import net from 'node:net';
import { spawn } from 'node:child_process';
import { pathToFileURL } from 'node:url';
import {
  getSocketPath,
  ensureSocketDir,
  cleanupStaleSocket,
  NativeMessagingHost,
  pidFilePathForSocket,
  readHostPid,
} from './native-host.js';
import { removeDiscovery, writeDiscovery } from './discovery.js';
import { startScriptedChrome } from '../test/scripted-chrome.ts';
import {
  createTestPqcEnv,
  pqcIpcRequest,
  warmupTestPqc,
  type TestPqcEnv,
} from '../test/pqc-test-helper.ts';
import { loadPqcClientConfig, PqcIpcClientSession } from './pqc-ipc.js';

const TEST_API_KEY = 'test-key-0123456789abcdef01234567';

let testPqcEnv: TestPqcEnv | null = null;
let prevPqcDirEnv: string | undefined;

test.before(() => {
  prevPqcDirEnv = process.env.CHROME_CONTROLLER_PQC_DIR;
  testPqcEnv = createTestPqcEnv('nmh-pqc-');
  process.env.CHROME_CONTROLLER_PQC_DIR = testPqcEnv.pqcDir;
  warmupTestPqc(testPqcEnv.pqcDir);
});

test.after(() => {
  if (prevPqcDirEnv === undefined) delete process.env.CHROME_CONTROLLER_PQC_DIR;
  else process.env.CHROME_CONTROLLER_PQC_DIR = prevPqcDirEnv;
  testPqcEnv?.cleanup();
  testPqcEnv = null;
});

async function ipcRequest(socketPath: string, payload: Record<string, unknown>): Promise<Record<string, unknown>> {
  return pqcIpcRequest(socketPath, payload);
}

test('getSocketPath returns per-user private path', () => {
  const origSocket = process.env.CHROME_CONTROLLER_SOCKET;
  delete process.env.CHROME_CONTROLLER_SOCKET;

  try {
    const socketPath = getSocketPath();
    if (process.platform === 'win32') {
      assert.strictEqual(socketPath, '\\\\.\\pipe\\chrome-controller-ipc');
    } else {
      assert.ok(socketPath.includes('.chrome-controller/run') || socketPath.includes('run.sock'));
    }
  } finally {
    if (origSocket !== undefined) process.env.CHROME_CONTROLLER_SOCKET = origSocket;
    else delete process.env.CHROME_CONTROLLER_SOCKET;
  }
});

test('getSocketPath respects CHROME_CONTROLLER_SOCKET env var', () => {
  const origSocket = process.env.CHROME_CONTROLLER_SOCKET;
  const customPath = '/tmp/custom-test-socket.sock';
  process.env.CHROME_CONTROLLER_SOCKET = customPath;

  try {
    assert.strictEqual(getSocketPath(), customPath);
  } finally {
    if (origSocket !== undefined) process.env.CHROME_CONTROLLER_SOCKET = origSocket;
    else delete process.env.CHROME_CONTROLLER_SOCKET;
  }
});

test('ensureSocketDir creates parent directory with 0700 permissions', () => {
  if (process.platform === 'win32') return;

  const tmpBase = fs.mkdtempSync(path.join(os.tmpdir(), 'socket-dir-test-'));
  const testSocket = path.join(tmpBase, 'subdir', 'test.sock');

  try {
    ensureSocketDir(testSocket);
    assert.ok(fs.existsSync(path.dirname(testSocket)));
    const stats = fs.statSync(path.dirname(testSocket));
    assert.strictEqual((stats.mode & 0o777), 0o700);
  } finally {
    fs.rmSync(tmpBase, { recursive: true, force: true });
  }
});

test('cleanupStaleSocket safely removes existing socket', () => {
  if (process.platform === 'win32') return;

  const tmpBase = fs.mkdtempSync(path.join(os.tmpdir(), 'socket-clean-test-'));
  const testSocket = path.join(tmpBase, 'test.sock');

  // Create dummy stale socket file
  fs.writeFileSync(testSocket, 'stale');

  assert.ok(fs.existsSync(testSocket));
  cleanupStaleSocket(testSocket);
  assert.ok(!fs.existsSync(testSocket));

  assert.doesNotThrow(() => cleanupStaleSocket(testSocket));

  fs.rmSync(tmpBase, { recursive: true, force: true });
});

test('ensureSocketDir rejects a symlinked parent directory', () => {
  if (process.platform === 'win32') return;
  const tmpBase = fs.mkdtempSync(path.join(os.tmpdir(), 'socket-symlink-test-'));
  const target = path.join(tmpBase, 'target');
  const link = path.join(tmpBase, 'link');
  fs.mkdirSync(target);
  fs.symlinkSync(target, link);
  try {
    assert.throws(() => ensureSocketDir(path.join(link, 'test.sock')), /real directory/);
  } finally {
    fs.rmSync(tmpBase, { recursive: true, force: true });
  }
});

test('NativeMessagingHost joins a live leader as a peer without disrupting it, and rejects an incompatible active socket', async () => {
  if (process.platform === 'win32') return;
  const tmpBase = fs.mkdtempSync(path.join(os.tmpdir(), 'nmh-active-socket-test-'));
  const testSocket = path.join(tmpBase, 'test.sock');
  const first = new NativeMessagingHost(testSocket);
  await first.ready;
  // @ts-expect-error Access private method for active-listener ownership testing
  first.requestFromChrome = async () => ({ owner: 'first' });
  const second = new NativeMessagingHost(testSocket);
  const incompatibleDir = fs.mkdtempSync(path.join(os.tmpdir(), 'nmh-incompat-socket-test-'));
  const incompatibleSocket = path.join(incompatibleDir, 'incompat.sock');
  const legacyServer = net.createServer((c) => {
    c.on('error', () => { /* blocked peer drops socket once handshake fails */ });
    c.once('data', () => {
      if (!c.destroyed && c.writable) {
        c.write(JSON.stringify({ success: false, error: 'Unknown action: __registerPeer' }) + '\n');
      }
    });
  });
  await new Promise<void>((resolve) => legacyServer.listen(incompatibleSocket, resolve));
  let blocked: NativeMessagingHost | undefined;
  try {
    await second.ready;
    const status = await ipcRequest(testSocket, { id: 1, action: 'hostStatus' });
    assert.strictEqual(status.success, true);
    assert.strictEqual((status.result as Record<string, unknown>).peerCount, 1);

    second.close();
    const response = await ipcRequest(testSocket, { id: 2, action: 'queryTabs' });
    assert.deepEqual(response.result, { owner: 'first' });

    blocked = new NativeMessagingHost(incompatibleSocket);
    await assert.rejects(blocked.ready, /already active/);
    assert.strictEqual(fs.existsSync(incompatibleSocket), true, 'incompatible active socket must stay untouched');
  } finally {
    blocked?.close();
    legacyServer.close();
    second.close();
    first.close();
    fs.rmSync(tmpBase, { recursive: true, force: true });
    fs.rmSync(incompatibleDir, { recursive: true, force: true });
  }
});

test('NativeMessagingHost close before ready cancels listener startup', async () => {
  if (process.platform === 'win32') return;
  const tmpBase = fs.mkdtempSync(path.join(os.tmpdir(), 'nmh-cancel-startup-test-'));
  const testSocket = path.join(tmpBase, 'test.sock');
  const host = new NativeMessagingHost(testSocket);
  queueMicrotask(() => host.close());
  try {
    await assert.rejects(
      Promise.race([
        host.ready,
        new Promise<void>((_, reject) => setTimeout(() => reject(new Error('ready remained pending')), 250)),
      ]),
      /startup was cancelled/,
    );
    assert.equal(fs.existsSync(testSocket), false);
  } finally {
    host.close();
    fs.rmSync(tmpBase, { recursive: true, force: true });
  }
});

test('NativeMessagingHost refuses to replace an unexpected regular file', async () => {
  if (process.platform === 'win32') return;
  const tmpBase = fs.mkdtempSync(path.join(os.tmpdir(), 'nmh-file-collision-test-'));
  const testSocket = path.join(tmpBase, 'test.sock');
  fs.writeFileSync(testSocket, 'do-not-delete');
  const host = new NativeMessagingHost(testSocket);
  try {
    await assert.rejects(host.ready, /Refusing to replace unexpected/);
    assert.equal(fs.readFileSync(testSocket, 'utf8'), 'do-not-delete');
  } finally {
    host.close();
    fs.rmSync(tmpBase, { recursive: true, force: true });
  }
});

test('NativeMessagingHost formats length-prefixed stdout frames', async () => {
  const tmpBase = fs.mkdtempSync(path.join(os.tmpdir(), 'nmh-frame-test-'));
  const testSocket = path.join(tmpBase, 'test.sock');

  const host = new NativeMessagingHost(testSocket);
  await host.ready;

  let capturedData = Buffer.alloc(0);
  const origWrite = process.stdout.write.bind(process.stdout);
  // @ts-expect-error Mocking stdout write for testing
  process.stdout.write = (chunk: Buffer | Uint8Array | string) => {
    const buf = typeof chunk === 'string' ? Buffer.from(chunk) : Buffer.from(chunk);
    capturedData = Buffer.concat([capturedData, buf]);
    return true;
  };

  try {
    const payload = { action: 'testAction', foo: 'bar' };
    host.sendToChrome(payload);

    assert.ok(capturedData.length >= 4);
    const length = capturedData.readUInt32LE(0);
    const body = JSON.parse(capturedData.subarray(4, 4 + length).toString('utf8'));
    assert.deepStrictEqual(body, payload);
  } finally {
    process.stdout.write = origWrite;
    host.close();
    fs.rmSync(tmpBase, { recursive: true, force: true });
  }
});

test('NativeMessagingHost parses fragmented incoming stream frames', async () => {
  const tmpBase = fs.mkdtempSync(path.join(os.tmpdir(), 'nmh-stream-test-'));
  const testSocket = path.join(tmpBase, 'test.sock');

  const host = new NativeMessagingHost(testSocket);
  await host.ready;
  const received: unknown[] = [];

  // Override handleMessageFromChrome to capture parsed messages
  // @ts-expect-error Access private method for testing
  host.handleMessageFromChrome = (msg: unknown) => {
    received.push(msg);
  };

  try {
    const msg1 = { id: 101, result: { success: true } };
    const msg2 = { id: 102, result: { value: 'chunked-data' } };

    const body1 = Buffer.from(JSON.stringify(msg1), 'utf8');
    const header1 = Buffer.alloc(4);
    header1.writeUInt32LE(body1.length, 0);
    const full1 = Buffer.concat([header1, body1]);

    const body2 = Buffer.from(JSON.stringify(msg2), 'utf8');
    const header2 = Buffer.alloc(4);
    header2.writeUInt32LE(body2.length, 0);
    const full2 = Buffer.concat([header2, body2]);

    const stream = Buffer.concat([full1, full2]);

    // Feed the stream in 3-byte chunks to test fragmentation
    for (let i = 0; i < stream.length; i += 3) {
      const chunk = stream.subarray(i, Math.min(i + 3, stream.length));
      // @ts-expect-error Access private field for testing
      host.buffer = Buffer.concat([host.buffer, chunk]);
      // @ts-expect-error Access private method for testing
      host.processBuffer();
    }

    assert.strictEqual(received.length, 2);
    assert.deepStrictEqual(received[0], msg1);
    assert.deepStrictEqual(received[1], msg2);
  } finally {
    host.close();
    fs.rmSync(tmpBase, { recursive: true, force: true });
  }
});

test('NativeMessagingHost IPC server handles requests and enforces 0600 socket permissions', async () => {
  if (process.platform === 'win32') return;

  const tmpBase = fs.mkdtempSync(path.join(os.tmpdir(), 'nmh-ipc-test-'));
  const testSocket = path.join(tmpBase, 'test.sock');

  const host = new NativeMessagingHost(testSocket);
  await host.ready;

  try {
    const stats = fs.statSync(testSocket);
    assert.strictEqual((stats.mode & 0o777), 0o600);

    // Mock requestFromChrome
    // @ts-expect-error Access private method for testing
    host.requestFromChrome = async (action: string, params: Record<string, unknown>) => {
      return { action, params, echo: 'ipc-works' };
    };

    const res = await ipcRequest(testSocket, { action: 'queryTabs', testParam: 123 }) as {
      success: boolean;
      result: { action: string; echo: string };
    };

    assert.strictEqual(res.success, true);
    assert.strictEqual(res.result.action, 'queryTabs');
    assert.strictEqual(res.result.echo, 'ipc-works');
  } finally {
    host.close();
    fs.rmSync(tmpBase, { recursive: true, force: true });
  }
});

test('NativeMessagingHost strips reserved sensitive fields from external IPC requests', async () => {
  if (process.platform === 'win32') return;

  const tmpBase = fs.mkdtempSync(path.join(os.tmpdir(), 'nmh-sensitive-param-test-'));
  const testSocket = path.join(tmpBase, 'test.sock');
  const host = new NativeMessagingHost(testSocket);
  await host.ready;

  try {
    // @ts-expect-error Access private method for IPC-boundary testing
    host.requestFromChrome = async (_action: string, params: Record<string, unknown>) => params;
    const response = await ipcRequest(testSocket, {
      action: 'evaluateOnPage',
      tabId: 42,
      expression: 'window.location.href',
      sensitive: true,
      guardValue: 'SyntheticReservedValue_44!',
      guardTtlSeconds: 300,
    });
    assert.equal(response.success, true);
    assert.equal(response.result.sensitive, undefined);
    assert.equal(response.result.guardValue, undefined);
    assert.equal(response.result.guardTtlSeconds, undefined);
    assert.equal(response.result.tabId, 42);
  } finally {
    host.close();
    fs.rmSync(tmpBase, { recursive: true, force: true });
  }
});

test('NativeMessagingHost guards later DOM, accessibility, encoded, and error output', async () => {
  if (process.platform === 'win32') return;

  const tmpBase = fs.mkdtempSync(path.join(os.tmpdir(), 'nmh-secret-guard-test-'));
  const testSocket = path.join(tmpBase, 'test.sock');
  const host = new NativeMessagingHost(testSocket);
  await host.ready;

  const synthetic = 'SyntheticGuardValue_42!';
  const base64 = Buffer.from(synthetic, 'utf8').toString('base64');
  const hex = Buffer.from(synthetic, 'utf8').toString('hex');
  const reversed = Array.from(synthetic).reverse().join('');
  const unicodeSynthetic = '密碼';
  const unicodeBase64 = Buffer.from(unicodeSynthetic, 'utf8').toString('base64');
  const unicodeHex = Buffer.from(unicodeSynthetic, 'utf8').toString('hex');
  const originalConsoleError = console.error;
  const eventLogs: unknown[][] = [];
  console.error = (...args: unknown[]) => { eventLogs.push(args); };

  try {
    // @ts-expect-error Access private method for integration-boundary testing
    host.requestFromChrome = async (action: string, params: Record<string, unknown>) => {
      if (action === 'preflightSecretTarget') return { tabId: params.targetTabId };
      if (action === 'evaluateOnPage') {
        assert.strictEqual(params.sensitive, true, 'guarded evaluation did not suppress extension logs/events');
        const expression = String(params.expression || '');
        const secret = expression.includes('unicode-fixture')
          ? unicodeSynthetic
          : expression.includes('encoded-fixture') ? 'ab~?' : synthetic;
        // This event occurs after page extraction but before the native host knows
        // the value. It must be dropped rather than logged without a pattern.
        // @ts-expect-error Access private method for interval-leak regression
        host.handleMessageFromChrome({ event: 'debuggerEvent', params: { value: secret } });
        return { result: { value: { secret, guard: { guarded: true, masked: 3, residual: 0 } } } };
      }
      if (action === 'explode') {
        throw new Error([
          synthetic,
          base64,
          base64.replace(/=+$/, ''),
          hex,
          hex.toUpperCase(),
          reversed,
        ].join('|'));
      }
      if (action === 'encoded') {
        return {
          standard: 'YWJ+Pw==',
          standardUnpadded: 'YWJ+Pw',
          urlSafe: 'YWJ-Pw==',
          urlSafeUnpadded: 'YWJ-Pw',
          percentLower: 'ab~%3f',
        };
      }
      if (action === 'unicode') {
        return { raw: unicodeSynthetic, base64: unicodeBase64, hex: unicodeHex, reversed: Array.from(unicodeSynthetic).reverse().join('') };
      }
      return {
        dom: { innerText: `Password: ${synthetic}`, encoded: base64, encodedUnpadded: base64.replace(/=+$/, '') },
        accessibility: { role: 'textbox', name: synthetic, value: hex, upperHex: hex.toUpperCase() },
        reversed,
      };
    };

    const extraction = await ipcRequest(testSocket, {
      action: 'extractSecretGuarded',
      tabId: 42,
      expression: 'primary-fixture',
      ttlSeconds: 300,
    });
    assert.strictEqual(extraction.success, true);
    assert.deepStrictEqual(extraction.result, { value: synthetic, masked: 3 });
    assert.strictEqual(eventLogs.length, 0, 'pre-registration debugger event was logged');

    const guarded = await ipcRequest(testSocket, { action: 'inspectPage' });
    assert.strictEqual(guarded.success, true);
    const guardedText = JSON.stringify(guarded);
    for (const forbidden of [synthetic, base64, hex, hex.toUpperCase(), reversed]) {
      assert.ok(!guardedText.includes(forbidden), `guarded output leaked ${forbidden}`);
    }
    assert.match(guardedText, /SECURE_CLIPBOARD_REDACTED/);

    const encodedExtraction = await ipcRequest(testSocket, {
      action: 'extractSecretGuarded',
      tabId: 42,
      expression: 'encoded-fixture',
      ttlSeconds: 300,
    });
    assert.strictEqual(encodedExtraction.success, true);
    const encoded = await ipcRequest(testSocket, { action: 'encoded' });
    for (const forbidden of ['YWJ+Pw==', 'YWJ+Pw', 'YWJ-Pw==', 'YWJ-Pw', 'ab~%3f']) {
      assert.ok(!JSON.stringify(encoded).includes(forbidden), `encoded output leaked ${forbidden}`);
    }

    const unicodeExtraction = await ipcRequest(testSocket, {
      action: 'extractSecretGuarded',
      tabId: 42,
      expression: 'unicode-fixture',
      ttlSeconds: 300,
    });
    assert.strictEqual(unicodeExtraction.success, true);
    const unicode = await ipcRequest(testSocket, { action: 'unicode' });
    for (const forbidden of [unicodeSynthetic, unicodeBase64, unicodeHex, Array.from(unicodeSynthetic).reverse().join('')]) {
      assert.ok(!JSON.stringify(unicode).includes(forbidden), `unicode-derived output leaked ${forbidden}`);
    }

    const failed = await ipcRequest(testSocket, { action: 'explode' });
    assert.strictEqual(failed.success, false);
    for (const forbidden of [synthetic, base64, base64.replace(/=+$/, ''), hex, hex.toUpperCase(), reversed]) {
      assert.ok(!JSON.stringify(failed).includes(forbidden), `error output leaked ${forbidden}`);
    }
    assert.match(String(failed.error), /SECURE_CLIPBOARD_REDACTED/);

    // @ts-expect-error Access private method to verify post-registration event sanitization
    host.handleMessageFromChrome({ event: 'debuggerEvent', params: { value: `${synthetic}|${base64}|${hex.toUpperCase()}|${reversed}` } });
    const eventLogText = JSON.stringify(eventLogs);
    for (const forbidden of [synthetic, base64, hex.toUpperCase(), reversed]) {
      assert.ok(!eventLogText.includes(forbidden), `native event log leaked ${forbidden}`);
    }
    assert.match(eventLogText, /SECURE_CLIPBOARD_REDACTED/);

    const eventCount = eventLogs.length;
    // @ts-expect-error Zero is a valid-looking but unknown response id; it must not be logged as an event.
    host.handleMessageFromChrome({ id: 0, result: { value: synthetic } });
    assert.strictEqual(eventLogs.length, eventCount, 'zero-id late response was logged as an event');
    // @ts-expect-error Simulate a late response whose timed-out request id is tombstoned
    host.handleMessageFromChrome({ id: 999999, result: { value: synthetic } });
    assert.strictEqual(eventLogs.length, eventCount, 'late response was logged as an event');
  } finally {
    console.error = originalConsoleError;
    host.close();
    fs.rmSync(tmpBase, { recursive: true, force: true });
  }
});

test('NativeMessagingHost quarantines output after an indeterminate guarded extraction', async () => {
  if (process.platform === 'win32') return;

  const tmpBase = fs.mkdtempSync(path.join(os.tmpdir(), 'nmh-secret-quarantine-test-'));
  const testSocket = path.join(tmpBase, 'test.sock');
  const host = new NativeMessagingHost(testSocket);
  await host.ready;
  let chromeCalls = 0;
  const originalConsoleError = console.error;
  const eventLogs: unknown[][] = [];
  console.error = (...args: unknown[]) => { eventLogs.push(args); };

  try {
    // @ts-expect-error Access private method for indeterminate-failure testing
    host.requestFromChrome = async (action: string, params: Record<string, unknown>) => {
      chromeCalls += 1;
      if (action === 'preflightSecretTarget') return { tabId: params.targetTabId };
      throw new Error('Synthetic transport timeout with unknown page outcome');
    };
    const extraction = await ipcRequest(testSocket, {
      action: 'extractSecretGuarded',
      tabId: 42,
      expression: 'indeterminate-fixture',
      ttlSeconds: 300,
    });
    assert.strictEqual(extraction.success, false);

    const inspection = await ipcRequest(testSocket, { action: 'inspectPage', tabId: 42 });
    assert.strictEqual(inspection.success, false);
    assert.match(String(inspection.error), /quarantined/);
    assert.strictEqual(chromeCalls, 3, 'quarantined inspection reached Chrome after the close attempt');

    // @ts-expect-error Access private method for quarantine egress regression coverage
    host.handleMessageFromChrome({ event: 'debuggerEvent', params: { value: 'unregistered-secret' } });
    assert.strictEqual(eventLogs.length, 0, 'quarantined unsolicited browser event was logged');
  } finally {
    console.error = originalConsoleError;
    host.close();
    fs.rmSync(tmpBase, { recursive: true, force: true });
  }
});

test('NativeMessagingHost validates TTL and guard capacity before touching Chrome', async () => {
  if (process.platform === 'win32') return;

  const tmpBase = fs.mkdtempSync(path.join(os.tmpdir(), 'nmh-preflight-test-'));
  const testSocket = path.join(tmpBase, 'test.sock');
  const host = new NativeMessagingHost(testSocket);
  await host.ready;
  let chromeCalls = 0;

  try {
    // @ts-expect-error Access private method for boundary testing
    host.requestFromChrome = async () => { chromeCalls += 1; return {}; };

    for (const ttlSeconds of [-1, 0, 1.5, '30', true]) {
      const invalidTtl = await ipcRequest(testSocket, {
        action: 'extractSecretGuarded',
        tabId: 42,
        selector: '#secret',
        ttlSeconds,
      });
      assert.strictEqual(invalidTtl.success, false);
      assert.match(String(invalidTtl.error), /TTL/);
    }
    assert.strictEqual(chromeCalls, 0, 'invalid TTL caused a browser request');

    // Re-registering the same raw value must extend one guard, not consume a
    // second capacity slot (derived encodings are sorted ahead of raw text).
    // @ts-expect-error Access private method for deduplication testing
    host.registerSensitiveOutputGuard('duplicate-capacity-fixture', 300);
    // @ts-expect-error Access private method for deduplication testing
    host.registerSensitiveOutputGuard('duplicate-capacity-fixture', 300);
    // @ts-expect-error Access private state for capacity accounting
    assert.equal(host.sensitiveOutputGuards.length, 1);

    for (let i = 1; i < 64; i += 1) {
      // @ts-expect-error Access private method for capacity preflight testing
      host.registerSensitiveOutputGuard(`capacity-${i}`, 300);
    }
    const atCapacity = await ipcRequest(testSocket, {
      action: 'extractSecretGuarded',
      tabId: 42,
      selector: '#secret',
      ttlSeconds: 300,
    });
    assert.strictEqual(atCapacity.success, false);
    assert.match(String(atCapacity.error), /capacity/);
    assert.strictEqual(chromeCalls, 0, 'guard capacity failure caused a browser request');
  } finally {
    host.close();
    fs.rmSync(tmpBase, { recursive: true, force: true });
  }
});

test('NativeMessagingHost redacts numeric primitives matching a guarded secret', async () => {
  if (process.platform === 'win32') return;

  const tmpBase = fs.mkdtempSync(path.join(os.tmpdir(), 'nmh-numeric-guard-test-'));
  const testSocket = path.join(tmpBase, 'test.sock');
  const host = new NativeMessagingHost(testSocket);
  await host.ready;
  const originalConsoleError = console.error;
  const eventLogs: unknown[][] = [];
  console.error = (...args: unknown[]) => { eventLogs.push(args); };

  try {
    // @ts-expect-error Access private method for primitive redaction testing
    host.registerSensitiveOutputGuard('123456', 300);
    // @ts-expect-error Access private method for primitive redaction testing
    host.handleMessageFromChrome({ event: 'debuggerEvent', params: { value: 123456 } });
    const output = JSON.stringify(eventLogs);
    assert.ok(!output.includes('123456'));
    assert.match(output, /SECURE_CLIPBOARD_REDACTED/);
  } finally {
    console.error = originalConsoleError;
    host.close();
    fs.rmSync(tmpBase, { recursive: true, force: true });
  }
});

test('NativeMessagingHost IPC preserves UTF-8 split across socket chunks', async () => {
  if (process.platform === 'win32') return;

  const tmpBase = fs.mkdtempSync(path.join(os.tmpdir(), 'nmh-utf8-test-'));
  const compatDir = fs.mkdtempSync(path.join(os.tmpdir(), 'nmh-utf8-compat-'));
  fs.chmodSync(compatDir, 0o700);
  const testSocket = path.join(tmpBase, 'test.sock');
  const prevPolicy = process.env.CHROME_CONTROLLER_IPC_POLICY;
  const prevPqcDir = process.env.CHROME_CONTROLLER_PQC_DIR;
  process.env.CHROME_CONTROLLER_IPC_POLICY = 'compatibility-local-unix';
  process.env.CHROME_CONTROLLER_PQC_DIR = compatDir;
  const host = new NativeMessagingHost(testSocket, { pqcDir: compatDir });
  await host.ready;
  const unicode = '密碼🔐';

  try {
    // @ts-expect-error Access private method for transport testing
    host.requestFromChrome = async (_action: string, params: Record<string, unknown>) => params;
    const client = net.connect(testSocket);
    const responsePromise = new Promise<string>((resolve, reject) => {
      const chunks: Buffer[] = [];
      client.on('data', (chunk) => {
        chunks.push(chunk);
        const combined = Buffer.concat(chunks);
        const newline = combined.indexOf(0x0a);
        if (newline >= 0) resolve(combined.subarray(0, newline).toString('utf8'));
      });
      client.on('error', reject);
    });
    await new Promise<void>((resolve) => client.once('connect', resolve));
    const frame = Buffer.from(JSON.stringify({ action: 'echo', unicode }) + '\n', 'utf8');
    const firstMultibyte = frame.indexOf(Buffer.from('密', 'utf8'));
    client.write(frame.subarray(0, firstMultibyte + 1));
    client.write(frame.subarray(firstMultibyte + 1));
    const response = JSON.parse(await responsePromise) as { result: { unicode: string } };
    assert.equal(response.result.unicode, unicode);
    client.destroy();
  } finally {
    host.close();
    if (prevPolicy === undefined) delete process.env.CHROME_CONTROLLER_IPC_POLICY;
    else process.env.CHROME_CONTROLLER_IPC_POLICY = prevPolicy;
    if (prevPqcDir === undefined) delete process.env.CHROME_CONTROLLER_PQC_DIR;
    else process.env.CHROME_CONTROLLER_PQC_DIR = prevPqcDir;
    fs.rmSync(tmpBase, { recursive: true, force: true });
    fs.rmSync(compatDir, { recursive: true, force: true });
  }

  // Also verify UTF-8 preservation end-to-end across encrypted Cnsa2Strict transport.
  const pqcBase = fs.mkdtempSync(path.join(os.tmpdir(), 'nmh-utf8-pqc-'));
  const pqcSocket = path.join(pqcBase, 'test.sock');
  const pqcHost = new NativeMessagingHost(pqcSocket);
  await pqcHost.ready;
  try {
    // @ts-expect-error Access private method for transport testing
    pqcHost.requestFromChrome = async (_action: string, params: Record<string, unknown>) => params;
    const response = await ipcRequest(pqcSocket, { action: 'echo', unicode }) as { result: { unicode: string } };
    assert.equal(response.result.unicode, unicode);
  } finally {
    pqcHost.close();
    fs.rmSync(pqcBase, { recursive: true, force: true });
  }
});

test('NativeMessagingHost rejects unbounded or non-numeric request timeouts', async () => {
  if (process.platform === 'win32') return;

  const tmpBase = fs.mkdtempSync(path.join(os.tmpdir(), 'nmh-timeout-validation-test-'));
  const testSocket = path.join(tmpBase, 'test.sock');
  const host = new NativeMessagingHost(testSocket);
  await host.ready;
  try {
    await assert.rejects(
      host.requestFromChrome('queryTabs', { timeoutMs: '15000' }),
      /timeout must be an integer/i,
    );
    await assert.rejects(
      host.requestFromChrome('queryTabs', { timeoutMs: 120001 }),
      /timeout must be an integer/i,
    );
  } finally {
    host.close();
    fs.rmSync(tmpBase, { recursive: true, force: true });
  }
});

test('the host waits requestTimeoutMs, the key the relay honours, ahead of timeoutMs', async (t) => {
  if (process.platform === 'win32') return;
  const chrome = await startScriptedChrome('nmh-request-timeout-');
  t.mock.timers.enable({ apis: ['setTimeout'] });
  try {
    const answered = chrome.host.requestFromChrome('queryTabs', { timeoutMs: 1000, requestTimeoutMs: 5000 });
    const first = await chrome.nextRequest();
    t.mock.timers.tick(4999);
    chrome.answer(first.id, 'in time');
    assert.equal(await answered, 'in time');

    const silent = chrome.host.requestFromChrome('queryTabs', { timeoutMs: 1000, requestTimeoutMs: 5000 });
    await chrome.nextRequest();
    t.mock.timers.tick(5000);
    await assert.rejects(silent, /Native Messaging request timed out after 5000ms/);

    await assert.rejects(
      chrome.host.requestFromChrome('queryTabs', { requestTimeoutMs: 120001 }),
      /timeout must be an integer/i,
    );
  } finally {
    chrome.close();
  }
});

test('the host refuses at once an action that cannot finish within its cap, forwarding nothing', async () => {
  if (process.platform === 'win32') return;
  const chrome = await startScriptedChrome('nmh-impossible-');
  const forwarded: unknown[] = [];
  chrome.host.sendToChrome = (payload) => { forwarded.push(payload); };
  try {
    await assert.rejects(
      chrome.host.requestFromChrome('getConsoleLogs', { tabId: 1, timeoutMs: 200000 }),
      /getConsoleLogs needs at least 200000ms of Chrome time, beyond the 120000ms limit/,
    );
    assert.deepEqual(forwarded, [], 'Chrome never starts work the host would abandon');
  } finally {
    chrome.close();
  }
});

test('the host never uses a console-collection window as its wait for Chrome', async (t) => {
  if (process.platform === 'win32') return;
  const chrome = await startScriptedChrome('nmh-console-window-');
  t.mock.timers.enable({ apis: ['setTimeout'] });
  try {
    // The extension answers getConsoleLogs only after collecting for the whole
    // window, so a wait equal to the window always loses the race.
    const logs = chrome.host.requestFromChrome('getConsoleLogs', { tabId: 1, timeoutMs: 2000 });
    const request = await chrome.nextRequest();
    assert.equal(request.timeoutMs, 2000, 'the window still reaches the extension');
    t.mock.timers.tick(2007); // measured on a live Chrome
    chrome.answer(request.id, { logs: [], count: 0 });
    assert.deepEqual(await logs, { logs: [], count: 0 });
  } finally {
    chrome.close();
  }
});

test('NativeMessagingHost guarded injection registers output protection before returning', async () => {
  if (process.platform === 'win32') return;

  const tmpBase = fs.mkdtempSync(path.join(os.tmpdir(), 'nmh-injection-test-'));
  const testSocket = path.join(tmpBase, 'test.sock');
  const host = new NativeMessagingHost(testSocket);
  await host.ready;
  const synthetic = 'SyntheticInjectionValue_73!';

  try {
    // @ts-expect-error Access private method for integration-boundary testing
    host.requestFromChrome = async (action: string, params: Record<string, unknown>) => {
      if (action === 'preflightSecretTarget') return { tabId: params.targetTabId };
      assert.equal(action, 'evaluateOnPage');
      assert.equal(params.sensitive, true);
      assert.equal(params.guardValue, synthetic);
      return { result: { value: { injected: true } } };
    };
    const injection = await ipcRequest(testSocket, {
      action: 'injectSecretGuarded',
      tabId: 42,
      selector: '#password',
      value: synthetic,
      ttlSeconds: 300,
    });
    assert.deepEqual(injection, { success: true, result: { injected: true } });

    const inspected = await ipcRequest(testSocket, { action: 'inspectPage' });
    assert.ok(!JSON.stringify(inspected).includes(synthetic));
  } finally {
    host.close();
    fs.rmSync(tmpBase, { recursive: true, force: true });
  }
});

test('NativeMessagingHost IPC server rejects oversized lines exceeding 10MB', async () => {
  if (process.platform === 'win32') return;

  const tmpBase = fs.mkdtempSync(path.join(os.tmpdir(), 'nmh-cap-test-'));
  const testSocket = path.join(tmpBase, 'test.sock');

  const host = new NativeMessagingHost(testSocket);
  await host.ready;

  try {
    const client = net.connect(testSocket);
    try {
      const terminated = new Promise<void>((resolve) => {
        client.on('close', () => resolve());
        client.on('error', () => resolve());
      });
      await new Promise<void>((resolve, reject) => {
        client.once('connect', () => resolve());
        client.once('error', reject);
      });

      // Feed 1MB at a time, respecting backpressure, and stop the moment the
      // host tears the connection down. Queueing all 11MB up front left the
      // client waiting on an unflushable write buffer for an unbounded time,
      // which made this test flaky rather than testing the host's cap.
      const chunk = Buffer.alloc(1024 * 1024, 'a');
      let destroyed = false;
      client.once('close', () => { destroyed = true; });
      client.once('error', () => { destroyed = true; });

      for (let i = 0; i < 11 && !destroyed; i++) {
        if (!client.write(chunk)) {
          await Promise.race([
            new Promise<void>((resolve) => client.once('drain', () => resolve())),
            terminated,
          ]);
        }
      }

      let timeoutId: NodeJS.Timeout | undefined;
      await Promise.race([
        terminated,
        new Promise((_, reject) => {
          timeoutId = setTimeout(() => reject(new Error('Timeout waiting for socket termination')), 10000);
        }),
      ]);
      if (timeoutId) clearTimeout(timeoutId);
      assert.ok(destroyed, 'host must destroy the connection for an over-cap line');
    } finally {
      client.destroy();
    }
  } finally {
    host.close();
    fs.rmSync(tmpBase, { recursive: true, force: true });
  }
});

test('NativeMessagingHost pairs relay credentials only through the native channel', async () => {
  if (process.platform === 'win32') return;
  const tmpBase = fs.mkdtempSync(path.join(os.tmpdir(), 'nmh-relay-pairing-'));
  const testSocket = path.join(tmpBase, 'test.sock');
  const instance = `native-pairing-${Date.now()}`;
  const previousInstance = process.env.CHROME_CONTROLLER_INSTANCE;
  process.env.CHROME_CONTROLLER_INSTANCE = instance;
  writeDiscovery(instance, {
    httpPort: 43111,
    wsPort: 43112,
    apiKey: TEST_API_KEY,
    pid: process.pid,
    startedAt: new Date().toISOString(),
  });
  const host = new NativeMessagingHost(testSocket);
  await host.ready;
  const sent: Record<string, unknown>[] = [];
  host.sendToChrome = (payload) => { sent.push(payload); };

  try {
    // @ts-expect-error Access private method for native-channel contract testing
    host.handleMessageFromChrome({ action: 'getRelayConfig' });
    assert.equal(sent.length, 1);
    assert.equal(sent[0].event, 'relayConfig');
    assert.deepEqual(sent[0].relay, {
      instance,
      wsPort: 43112,
      apiKey: TEST_API_KEY,
      pid: process.pid,
      startedAt: readDiscoveryStartedAt(instance),
    });
  } finally {
    host.close();
    removeDiscovery(instance);
    fs.rmSync(tmpBase, { recursive: true, force: true });
    if (previousInstance === undefined) delete process.env.CHROME_CONTROLLER_INSTANCE;
    else process.env.CHROME_CONTROLLER_INSTANCE = previousInstance;
  }
});

test('NativeMessagingHost reports relay pairing unavailable for missing or insecure discovery', async () => {
  if (process.platform === 'win32') return;
  const tmpBase = fs.mkdtempSync(path.join(os.tmpdir(), 'nmh-relay-unavailable-'));
  const testSocket = path.join(tmpBase, 'test.sock');
  const instance = `native-unavailable-${Date.now()}`;
  const previousInstance = process.env.CHROME_CONTROLLER_INSTANCE;
  process.env.CHROME_CONTROLLER_INSTANCE = instance;
  const host = new NativeMessagingHost(testSocket);
  await host.ready;
  const sent: Record<string, unknown>[] = [];
  host.sendToChrome = (payload) => { sent.push(payload); };

  try {
    // @ts-expect-error Access private method for native-channel contract testing
    host.handleMessageFromChrome({ action: 'getRelayConfig' });
    assert.equal(sent.at(-1)?.event, 'relayConfigUnavailable');

    writeDiscovery(instance, {
      httpPort: 43111,
      wsPort: 43112,
      apiKey: TEST_API_KEY,
      pid: process.pid,
      startedAt: new Date().toISOString(),
    });
    const discoveryFile = path.join(os.homedir(), '.chrome-controller', `${instance}.json`);
    fs.chmodSync(discoveryFile, 0o644);
    // @ts-expect-error Access private method for insecure-discovery rejection testing
    host.handleMessageFromChrome({ action: 'getRelayConfig' });
    assert.equal(sent.at(-1)?.event, 'relayConfigUnavailable');
  } finally {
    host.close();
    removeDiscovery(instance);
    const discoveryFile = path.join(os.homedir(), '.chrome-controller', `${instance}.json`);
    try { fs.chmodSync(discoveryFile, 0o600); } catch { /* already absent */ }
    removeDiscovery(instance);
    fs.rmSync(tmpBase, { recursive: true, force: true });
    if (previousInstance === undefined) delete process.env.CHROME_CONTROLLER_INSTANCE;
    else process.env.CHROME_CONTROLLER_INSTANCE = previousInstance;
  }
});

function readDiscoveryStartedAt(instance: string): string {
  const raw = fs.readFileSync(path.join(os.homedir(), '.chrome-controller', `${instance}.json`), 'utf8');
  return (JSON.parse(raw) as { startedAt: string }).startedAt;
}

test('hostPing is answered locally and never forwarded to Chrome', async () => {
  const tmpBase = fs.mkdtempSync(path.join(os.tmpdir(), 'nmh-hostping-test-'));
  const testSocket = path.join(tmpBase, 'run.sock');
  const host = new NativeMessagingHost(testSocket);
  await host.ready;

  // Spy on the one path that reaches the browser. Stubbing process.stdout is
  // unreliable here: the test runner writes its own Buffer chunks to stdout.
  const forwarded: unknown[] = [];
  const originalSend = host.sendToChrome.bind(host);
  host.sendToChrome = (payload) => { forwarded.push(payload); originalSend(payload); };

  try {
    const response = await ipcRequest(testSocket, { id: 7, action: 'hostPing' });
    assert.strictEqual(response.success, true);
    const result = response.result as Record<string, unknown>;
    assert.strictEqual(result.pong, true);
    assert.strictEqual(result.pid, process.pid);
    assert.strictEqual(result.pendingRequests, 0);
    // The wedge is only detectable if the probe never depends on the browser.
    assert.deepStrictEqual(forwarded, [], 'hostPing must not forward anything to Chrome');
  } finally {
    host.sendToChrome = originalSend;
    host.close();
    fs.rmSync(tmpBase, { recursive: true, force: true });
  }
});

test('hostPing still answers while browser output is quarantined', async () => {
  const tmpBase = fs.mkdtempSync(path.join(os.tmpdir(), 'nmh-hostping-quarantine-test-'));
  const testSocket = path.join(tmpBase, 'run.sock');
  const host = new NativeMessagingHost(testSocket);
  await host.ready;
  (host as unknown as { browserOutputQuarantined: boolean }).browserOutputQuarantined = true;

  try {
    const ping = await ipcRequest(testSocket, { id: 1, action: 'hostPing' });
    assert.strictEqual(ping.success, true);
    assert.strictEqual((ping.result as Record<string, unknown>).browserOutputQuarantined, true);

    // A quarantined host must still refuse real browser work.
    const blocked = await ipcRequest(testSocket, { id: 2, action: 'queryTabs' });
    assert.strictEqual(blocked.success, false);
    assert.match(String(blocked.error), /quarantined/);
  } finally {
    host.close();
    fs.rmSync(tmpBase, { recursive: true, force: true });
  }
});

test('a PID file write failure rolls back the listener and the socket', async () => {
  if (process.platform === 'win32') return;
  const tmpBase = fs.mkdtempSync(path.join(os.tmpdir(), 'nmh-pid-rollback-'));
  const testSocket = path.join(tmpBase, 'run.sock');

  // A directory at the PID path makes writeFileSync fail with EISDIR after the
  // listener is already bound -- the rollback branch, which nothing else hits.
  fs.mkdirSync(pidFilePathForSocket(testSocket));

  const host = new NativeMessagingHost(testSocket);
  await assert.rejects(host.ready, /PID file write failed/);
  assert.strictEqual(fs.existsSync(testSocket), false, 'rollback must remove the bound socket');

  host.close();
  fs.rmSync(tmpBase, { recursive: true, force: true });
});

test('a second host joining as a peer must not clobber the live leader PID file', async () => {
  if (process.platform === 'win32') return;
  const tmpBase = fs.mkdtempSync(path.join(os.tmpdir(), 'nmh-pid-conflict-test-'));
  const testSocket = path.join(tmpBase, 'run.sock');

  // Spawn the incumbent as a separate process so the PIDs genuinely differ;
  // an in-process second host would write the identical value and prove nothing.
  // Load the host from source via the same tsx loader this test runs under.
  // Requiring dist/ would make the test depend on a prior build, which CI does
  // not have: it runs `npm test` before `npm run build`.
  const hostModule = pathToFileURL(path.resolve('src/native-host.ts')).href;
  const script = path.join(tmpBase, 'incumbent.mjs');
  fs.writeFileSync(script, `
    import { NativeMessagingHost } from ${JSON.stringify(hostModule)};
    const host = new NativeMessagingHost(${JSON.stringify(testSocket)});
    host.ready.then(() => console.log('up')).catch((e) => { console.error(e.message); process.exit(1); });
    setInterval(() => {}, 1000);
  `);
  const incumbent = spawn(process.execPath, ['--import', 'tsx', script]);
  let peer: NativeMessagingHost | undefined;
  try {
    await new Promise<void>((resolve, reject) => {
      incumbent.stdout.on('data', (d: Buffer) => { if (d.toString().includes('up')) resolve(); });
      // The host logs "IPC listening on ..." to stderr on success, so only a
      // non-zero exit counts as failure here.
      incumbent.once('exit', (code) => reject(new Error(`incumbent exited early with code ${code}`)));
      incumbent.once('error', reject);
    });
    assert.strictEqual(readHostPid(testSocket), incumbent.pid);

    peer = new NativeMessagingHost(testSocket);
    await peer.ready;
    assert.strictEqual(readHostPid(testSocket), incumbent.pid, 'joining as a peer must preserve the leader PID');
    peer.close();

    assert.strictEqual(readHostPid(testSocket), incumbent.pid, 'closing a peer must preserve the live leader PID');
    assert.notStrictEqual(incumbent.pid, process.pid);
  } finally {
    peer?.close();
    incumbent.kill('SIGKILL');
    fs.rmSync(tmpBase, { recursive: true, force: true });
  }
});

test('IPC flood must not stall concurrent requests (event-loop wedge regression)', async () => {
  if (process.platform === 'win32') return;
  const tmpBase = fs.mkdtempSync(path.join(os.tmpdir(), 'nmh-flood-latency-'));
  const testSocket = path.join(tmpBase, 'run.sock');
  const host = new NativeMessagingHost(testSocket);
  await host.ready;

  const flooder = net.connect(testSocket);
  let floodDone = false;
  const latencies: number[] = [];

  try {
    await new Promise<void>((resolve, reject) => {
      flooder.once('connect', () => resolve());
      flooder.once('error', reject);
    });
    flooder.on('error', () => { floodDone = true; });
    flooder.on('close', () => { floodDone = true; });

    // Feed just under the 10MB cap with no newline, in kernel-sized pieces.
    // Concatenating per chunk copied ~6.4GB here and blocked the loop, so a
    // concurrent client saw multi-second latency on a request that touches
    // nothing. hostPing is answered locally, so any delay is pure loop stall.
    const piece = Buffer.alloc(8192, 'a');
    const pieces = Math.floor((9 * 1024 * 1024) / piece.length);

    const floodStartedAt = Date.now();
    let floodElapsed = 0;
    const flood = (async () => {
      for (let i = 0; i < pieces && !floodDone; i++) {
        if (!flooder.write(piece)) {
          await new Promise<void>((resolve) => flooder.once('drain', () => resolve()));
        }
      }
      floodElapsed = Date.now() - floodStartedAt;
      floodDone = true;
    })();

    while (!floodDone) {
      const startedAt = Date.now();
      const response = await ipcRequest(testSocket, { id: 1, action: 'hostPing' });
      latencies.push(Date.now() - startedAt);
      assert.strictEqual(response.success, true);
    }
    await flood;

    assert.ok(latencies.length > 0, 'expected at least one probe during the flood');
    // Per-request latency alone does not catch this: each individual copy is
    // only milliseconds. The regression is cumulative, so assert the whole
    // flood clears promptly. Concatenating per chunk copies ~6.4GB here and
    // takes 7-8s; the chunk-list reader takes well under a second.
    assert.ok(
      floodElapsed < 3000,
      `absorbing ${pieces * piece.length} bytes took ${floodElapsed}ms; the read path is copying the accumulated buffer per chunk`,
    );
    const worst = Math.max(...latencies);
    assert.ok(worst < 1000, `hostPing stalled ${worst}ms during an IPC flood; the read path is blocking the event loop`);
  } finally {
    flooder.destroy();
    host.close();
    fs.rmSync(tmpBase, { recursive: true, force: true });
  }
});

test('IPC reader accepts a line exactly at the cap and rejects one byte more', async () => {
  if (process.platform === 'win32') return;
  const tmpBase = fs.mkdtempSync(path.join(os.tmpdir(), 'nmh-cap-boundary-'));
  const testSocket = path.join(tmpBase, 'run.sock');
  const host = new NativeMessagingHost(testSocket);
  await host.ready;
  const MAX = 10 * 1024 * 1024;

  try {
    // A line exactly at the cap must still be parsed, not dropped. It is
    // a JSON string rather than an IPC request object, so the host must reject
    // it at the IPC boundary without forwarding anything to Chrome or destroying
    // the connection.
    let forwardedToChrome = 0;
    host.sendToChrome = () => {
      forwardedToChrome += 1;
    };
    const filler = 'x'.repeat(MAX - 2);
    const atCap = Buffer.from(`"${filler}"`, 'utf8');
    assert.strictEqual(atCap.length, MAX);

    const client = net.connect(testSocket);
    try {
      await new Promise<void>((resolve, reject) => {
        client.once('connect', () => resolve());
        client.once('error', reject);
      });
      const replied = new Promise<string>((resolve) => {
        let buf = '';
        client.on('data', (d) => { buf += d.toString('utf8'); if (buf.includes('\n')) resolve(buf.slice(0, buf.indexOf('\n'))); });
      });
      client.write(atCap);
      client.write('\n');
      const response = JSON.parse(await replied) as Record<string, unknown>;
      assert.strictEqual(response.success, false, 'an at-cap line must reach the parser');
      assert.strictEqual(forwardedToChrome, 0, 'non-object JSON must never be forwarded to Chrome');
    } finally {
      client.destroy();
    }

    // One byte over the cap must destroy the connection instead.
    const over = net.connect(testSocket);
    try {
      await new Promise<void>((resolve, reject) => {
        over.once('connect', () => resolve());
        over.once('error', reject);
      });
      const terminated = new Promise<void>((resolve) => {
        over.once('close', () => resolve());
        over.once('error', () => resolve());
      });
      const piece = Buffer.alloc(64 * 1024, 'a');
      let sent = 0;
      let dead = false;
      over.once('close', () => { dead = true; });
      over.once('error', () => { dead = true; });
      while (sent <= MAX && !dead) {
        if (!over.write(piece)) {
          await Promise.race([new Promise<void>((r) => over.once('drain', () => r())), terminated]);
        }
        sent += piece.length;
      }
      await terminated;
      assert.ok(dead, 'an over-cap line must destroy the connection');
    } finally {
      over.destroy();
    }
  } finally {
    host.close();
    fs.rmSync(tmpBase, { recursive: true, force: true });
  }
});

test('hostPing answers during guarded extraction without disturbing it', async () => {
  const tmpBase = fs.mkdtempSync(path.join(os.tmpdir(), 'nmh-hostping-sensitive-'));
  const testSocket = path.join(tmpBase, 'run.sock');
  const host = new NativeMessagingHost(testSocket);
  await host.ready;
  const internals = host as unknown as {
    sensitiveExtractionInProgress: boolean;
    pendingRequests: Map<number, unknown>;
  };

  try {
    internals.sensitiveExtractionInProgress = true;

    const ping = await ipcRequest(testSocket, { id: 1, action: 'hostPing' });
    assert.strictEqual(ping.success, true);
    assert.strictEqual((ping.result as Record<string, unknown>).sensitiveExtractionInProgress, true);

    // Real browser work must still be locked out while a secret is in flight.
    const blocked = await ipcRequest(testSocket, { id: 2, action: 'queryTabs' });
    assert.strictEqual(blocked.success, false);
    assert.match(String(blocked.error), /locked during guarded extraction/);

    // extractSecretGuarded refuses to start while pendingRequests is non-empty,
    // so a polling watchdog must never leave entries behind.
    await Promise.all(
      Array.from({ length: 50 }, (_, i) => ipcRequest(testSocket, { id: i, action: 'hostPing' })),
    );
    assert.strictEqual(internals.pendingRequests.size, 0, 'hostPing must not touch pendingRequests');
  } finally {
    internals.sensitiveExtractionInProgress = false;
    host.close();
    fs.rmSync(tmpBase, { recursive: true, force: true });
  }
});

test('livenessSnapshot exposes only non-sensitive scalar fields', async () => {
  const tmpBase = fs.mkdtempSync(path.join(os.tmpdir(), 'nmh-snapshot-shape-'));
  const testSocket = path.join(tmpBase, 'run.sock');
  const host = new NativeMessagingHost(testSocket);
  await host.ready;
  try {
    // The snapshot is written to the client without sanitizeSensitiveOutput,
    // so its shape is pinned: a future field cannot slip past the sanitizer.
    const snapshot = host.livenessSnapshot();
    assert.deepStrictEqual(Object.keys(snapshot).sort(), [
      'browserOutputQuarantined',
      'chromeConnected',
      'lastChromeMessageAt',
      'pendingRequests',
      'pid',
      'pong',
      'sensitiveExtractionInProgress',
      'startedAt',
      'uptimeMs',
    ]);
    for (const [key, value] of Object.entries(snapshot)) {
      assert.ok(
        value === null || ['boolean', 'number'].includes(typeof value),
        `${key} must be a scalar, got ${typeof value}`,
      );
    }
  } finally {
    host.close();
    fs.rmSync(tmpBase, { recursive: true, force: true });
  }
});

test('PID file is private even when a world-readable file is already there', async () => {
  if (process.platform === 'win32') return;
  const tmpBase = fs.mkdtempSync(path.join(os.tmpdir(), 'nmh-pid-mode-'));
  const testSocket = path.join(tmpBase, 'run.sock');
  const pidPath = pidFilePathForSocket(testSocket);
  // writeFileSync's mode is ignored for an existing file, so a leftover from a
  // previous umask would silently stay world-readable.
  fs.writeFileSync(pidPath, '1\n', { mode: 0o644 });
  fs.chmodSync(pidPath, 0o644);

  const host = new NativeMessagingHost(testSocket);
  await host.ready;
  try {
    assert.strictEqual(fs.statSync(pidPath).mode & 0o777, 0o600);
    assert.strictEqual(readHostPid(testSocket), process.pid);
  } finally {
    host.close();
    fs.rmSync(tmpBase, { recursive: true, force: true });
  }
});

test('PID file write does not follow a symlink planted at its path', async () => {
  if (process.platform === 'win32') return;
  const tmpBase = fs.mkdtempSync(path.join(os.tmpdir(), 'nmh-pid-symlink-'));
  const testSocket = path.join(tmpBase, 'run.sock');
  const target = path.join(tmpBase, 'victim.txt');
  fs.writeFileSync(target, 'untouched\n');
  fs.symlinkSync(target, pidFilePathForSocket(testSocket));

  const host = new NativeMessagingHost(testSocket);
  await host.ready;
  try {
    assert.strictEqual(fs.readFileSync(target, 'utf8'), 'untouched\n', 'symlink target must not be written through');
    assert.strictEqual(fs.lstatSync(pidFilePathForSocket(testSocket)).isSymbolicLink(), false);
    assert.strictEqual(readHostPid(testSocket), process.pid);
  } finally {
    host.close();
    fs.rmSync(tmpBase, { recursive: true, force: true });
  }
});

// A wrong-profile tab must fail admission before any page operation or new guard.
test('guarded target admission failure preserves unrelated guards without quarantining', async () => {
  if (process.platform === 'win32') return;
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'nmh-target-admission-'));
  const socket = path.join(directory, 'test.sock');
  const host = new NativeMessagingHost(socket);
  await host.ready;
  const synthetic = 'ExistingUnrelatedGuard_42!';
  // @ts-expect-error Access private state to establish an unrelated retained guard.
  host.registerSensitiveOutputGuard(synthetic, 300);
  try {
    for (const action of ['extractSecretGuarded', 'injectSecretGuarded']) {
      for (const outcome of ['missing', 'mismatch', 'malformed']) {
        const calls: string[] = [];
        // @ts-expect-error Replace only the Chrome transport.
        host.requestFromChrome = async (command: string, params: Record<string, unknown>) => {
          calls.push(command);
          if (command === 'preflightSecretTarget') {
            assert.deepEqual(params, { targetTabId: 42, sensitive: true });
            if (outcome === 'mismatch') return { tabId: 99 };
            if (outcome === 'malformed') return null;
            throw new Error(synthetic);
          }
          if (command === 'inspectPage') return { text: synthetic };
          throw new Error('Unexpected page action');
        };
        const result = await ipcRequest(socket, { action, tabId: 42, selector: '#secret', value: 'NewSyntheticValue!', ttlSeconds: 300 });
        assert.equal(result.success, false);
        assert.match(String(result.error), /target admission/);
        assert.ok(!JSON.stringify(result).includes(synthetic));
        assert.deepEqual(calls, ['preflightSecretTarget']);
        const health = await ipcRequest(socket, { action: 'hostPing' });
        assert.equal((health.result as Record<string, unknown>).browserOutputQuarantined, false);
        const inspected = await ipcRequest(socket, { action: 'inspectPage' });
        assert.ok(!JSON.stringify(inspected).includes(synthetic));
        assert.match(JSON.stringify(inspected), /SECURE_CLIPBOARD_REDACTED/);
        // @ts-expect-error Admission must not create or remove guards.
        assert.equal(host.sensitiveOutputGuards.length, 1);
      }
    }
  } finally { host.close(); fs.rmSync(directory, { recursive: true, force: true }); }
});


test('target admission holds serialization and preserves quarantine after a later ambiguous failure', async () => {
  if (process.platform === 'win32') return;
  for (const action of ['extractSecretGuarded', 'injectSecretGuarded']) {
    const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'nmh-target-race-'));
    const socket = path.join(directory, 'test.sock');
    const host = new NativeMessagingHost(socket);
    await host.ready;
    const calls: string[] = [];
    let release!: (value: unknown) => void;
    let entered!: () => void;
    const enteredAdmission = new Promise<void>((resolve) => { entered = resolve; });
    try {
      // @ts-expect-error Replace only the Chrome transport, retaining real IPC concurrency.
      host.requestFromChrome = async (command: string) => {
        calls.push(command);
        if (command === 'preflightSecretTarget') {
          entered();
          return new Promise((resolve) => { release = resolve; });
        }
        throw new Error('Synthetic target disappeared after admission');
      };
      const pending = ipcRequest(socket, { action, tabId: 42, selector: '#secret', value: 'SyntheticInjectionValue!', ttlSeconds: 300 });
      await enteredAdmission;
      const blocked = await ipcRequest(socket, { action: 'queryTabs' });
      assert.equal(blocked.success, false);
      assert.match(String(blocked.error), /locked/);
      assert.deepEqual(calls, ['preflightSecretTarget']);
      release({ tabId: 42 });
      const failed = await pending;
      assert.equal(failed.success, false);
      assert.match(String(failed.error), /quarantined/);
      assert.deepEqual(calls, ['preflightSecretTarget', 'evaluateOnPage', 'removeTab']);
      const health = await ipcRequest(socket, { action: 'hostPing' });
      assert.equal((health.result as Record<string, unknown>).browserOutputQuarantined, true);
      assert.equal((health.result as Record<string, unknown>).sensitiveExtractionInProgress, false);
    } finally { host.close(); fs.rmSync(directory, { recursive: true, force: true }); }
  }
});

test('IPC server rejects non-object JSON payloads and missing or non-string actions without calling sendToChrome', async () => {
  if (process.platform === 'win32') return;
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'nmh-ipc-validation-'));
  const socket = path.join(directory, 'test.sock');
  const host = new NativeMessagingHost(socket);
  await host.ready;
  let chromeCalls = 0;
  host.sendToChrome = () => {
    chromeCalls += 1;
  };

  try {
    for (const rawLine of ['"hello"', '123', 'true', 'null', '[1,2,3]']) {
      const client = net.connect({ path: socket });
      try {
        const reply = await new Promise<Record<string, unknown>>((resolve, reject) => {
          let buf = '';
          client.on('error', reject);
          client.on('data', (chunk) => {
            buf += chunk.toString('utf8');
            if (buf.includes('\n')) resolve(JSON.parse(buf.slice(0, buf.indexOf('\n'))));
          });
          client.write(rawLine + '\n');
        });
        assert.equal(reply.success, false, `non-object payload ${rawLine} must be rejected`);
        assert.match(String(reply.error), /Invalid IPC JSON payload|handshake|Expected/i);
      } finally {
        client.destroy();
      }
    }

    for (const badReq of [{ id: 1 }, { id: 2, action: 42 }, { id: 3, action: '   ' }, { id: 4, action: null }]) {
      const reply = await ipcRequest(socket, badReq);
      assert.equal(reply.success, false);
      assert.equal(reply.id, badReq.id);
      assert.match(String(reply.error), /action/i);
    }

    assert.equal(chromeCalls, 0, 'invalid IPC payloads must never be forwarded to Chrome');
  } finally {
    host.close();
    fs.rmSync(directory, { recursive: true, force: true });
  }
});

test('NativeMessagingHost setupStdio handles fragmented frames and rejects oversized incoming frame headers', async () => {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'nmh-frame-cap-'));
  const socket = path.join(directory, 'test.sock');
  const host = new NativeMessagingHost(socket);
  await host.ready;
  const origStdinResume = process.stdin.resume;
  const origStdinOn = process.stdin.on;
  const origStdoutWrite = process.stdout.write;
  const dataListeners: Array<(chunk: Buffer) => void> = [];
  process.stdin.resume = (() => process.stdin) as typeof process.stdin.resume;
  process.stdin.on = ((event: string, listener: (...args: unknown[]) => void) => {
    if (event === 'data') {
      dataListeners.push(listener as (chunk: Buffer) => void);
    }
    return process.stdin;
  }) as typeof process.stdin.on;

  const stdoutFrames: Buffer[] = [];
  process.stdout.write = ((chunk: Uint8Array | string, ...rest: unknown[]) => {
    if (Buffer.isBuffer(chunk) && chunk.length >= 4 && chunk.readUInt32LE(0) === chunk.length - 4) {
      stdoutFrames.push(chunk);
      return true;
    }
    return origStdoutWrite.apply(process.stdout, [chunk, ...rest] as Parameters<typeof process.stdout.write>);
  }) as typeof process.stdout.write;

  try {
    host.setupStdio();
    assert.equal(dataListeners.length, 1);

    // Send an IPC request while feeding Chrome's response across fragmented stdin chunks
    const clientPromise = ipcRequest(socket, { action: 'queryTabs' });
    for (let i = 0; i < 20 && stdoutFrames.length === 0; i += 1) {
      await new Promise((r) => setTimeout(r, 10));
    }
    const rawOut = Buffer.concat(stdoutFrames);
    const outPayload = JSON.parse(rawOut.subarray(4).toString('utf8')) as { id: number };
    const chromeReply = Buffer.from(JSON.stringify({ id: outPayload.id, result: { tabs: ['chunked'] } }), 'utf8');
    const header = Buffer.alloc(4);
    header.writeUInt32LE(chromeReply.length, 0);
    const fullFrame = Buffer.concat([header, chromeReply]);

    // Split header (2+2 bytes) and split payload body across multiple data events
    dataListeners[0](fullFrame.subarray(0, 2));
    dataListeners[0](fullFrame.subarray(2, 10));
    dataListeners[0](fullFrame.subarray(10));

    const ipcReply = await clientPromise;
    assert.equal(ipcReply.success, true);
    assert.deepEqual(ipcReply.result, { tabs: ['chunked'] });

    // Now feed an oversized frame header (> 64MB) across split stdin chunks
    const oversizedHeader = Buffer.alloc(4);
    oversizedHeader.writeUInt32LE(64 * 1024 * 1024 + 1, 0);
    dataListeners[0](oversizedHeader.subarray(0, 2));
    dataListeners[0](oversizedHeader.subarray(2));
    // @ts-expect-error Host must close on oversized frame header
    assert.equal(host.closed, true, 'oversized Chrome frame header must close the host');
    // @ts-expect-error Buffer must be cleared
    assert.equal(host.buffer.length, 0);
  } finally {
    process.stdin.resume = origStdinResume;
    process.stdin.on = origStdinOn;
    process.stdout.write = origStdoutWrite;
    host.close();
    fs.rmSync(directory, { recursive: true, force: true });
  }
});

function setHostProfileIdentity(host: NativeMessagingHost, profileId: string, extensionId = 'a'.repeat(32)): void {
  const internal = host as unknown as {
    handleMessageFromChrome: (msg: Record<string, unknown>) => void;
  };
  internal.handleMessageFromChrome({ action: 'hello', profileId, extensionId });
}

test('multi-profile mesh merges queryTabs and routes createTab away from a windowless leader', async () => {
  if (process.platform === 'win32') return;
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'nmh-mesh-create-'));
  const socket = path.join(dir, 'run.sock');
  const leader = new NativeMessagingHost(socket);
  await leader.ready;
  setHostProfileIdentity(leader, 'prof_windowless');
  const peer = new NativeMessagingHost(socket);
  await peer.ready;
  setHostProfileIdentity(peer, 'prof_active');
  await new Promise((r) => setTimeout(r, 30));

  const createCalls: string[] = [];
  // @ts-expect-error Mock Chrome RPC for windowless leader
  leader.requestFromChrome = async (action: string) => {
    if (action === 'getProfileSummary') {
      return { profileId: 'prof_windowless', windowCount: 0, hasFocusedWindow: false, tabCount: 0 };
    }
    if (action === 'queryTabs') return [];
    if (action === 'createTab') {
      createCalls.push('leader');
      throw new Error('No current window');
    }
    return {};
  };
  // @ts-expect-error Mock Chrome RPC for active peer
  peer.requestFromChrome = async (action: string, params: Record<string, unknown>) => {
    if (action === 'getProfileSummary') {
      return { profileId: 'prof_active', windowCount: 1, hasFocusedWindow: true, tabCount: 1 };
    }
    if (action === 'queryTabs') {
      return [{ id: 101, windowId: 7, url: 'https://192.168.8.1/', active: true }];
    }
    if (action === 'createTab') {
      createCalls.push('peer');
      return { id: 102, windowId: 7, url: params.url, active: true };
    }
    return {};
  };

  try {
    const tabsRes = await ipcRequest(socket, { id: 1, action: 'queryTabs' });
    assert.strictEqual(tabsRes.success, true);
    assert.deepStrictEqual(tabsRes.result, [
      { id: 101, windowId: 7, url: 'https://192.168.8.1/', active: true, profileId: 'prof_active' },
    ]);

    const profilesRes = await ipcRequest(socket, { id: 2, action: 'listProfiles' });
    assert.strictEqual(profilesRes.success, true);
    const profiles = (profilesRes.result as { profiles: Array<Record<string, unknown>> }).profiles;
    assert.strictEqual(profiles.length, 2);
    assert.ok(profiles.some((p) => p.profileId === 'prof_windowless' && p.windowCount === 0));
    assert.ok(profiles.some((p) => p.profileId === 'prof_active' && p.hasFocusedWindow === true));

    const created = await ipcRequest(socket, { id: 3, action: 'createTab', url: 'https://router.local' });
    assert.strictEqual(created.success, true);
    assert.deepStrictEqual(created.result, {
      id: 102,
      windowId: 7,
      url: 'https://router.local',
      active: true,
      profileId: 'prof_active',
    });
    assert.deepStrictEqual(createCalls, ['peer'], 'createTab must prefer the active windowed profile');
  } finally {
    peer.close();
    leader.close();
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test('tab-targeted actions auto-route unique tabIds and fail closed when tabId collides across profiles', async () => {
  if (process.platform === 'win32') return;
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'nmh-mesh-tab-route-'));
  const socket = path.join(dir, 'run.sock');
  const leader = new NativeMessagingHost(socket);
  await leader.ready;
  setHostProfileIdentity(leader, 'prof_a');
  const peer = new NativeMessagingHost(socket);
  await peer.ready;
  setHostProfileIdentity(peer, 'prof_b');
  await new Promise((r) => setTimeout(r, 30));

  const clicks: string[] = [];
  // @ts-expect-error Mock Chrome RPC
  leader.requestFromChrome = async (action: string, params: Record<string, unknown>) => {
    if (action === 'hasTab') return { exists: params.tabId === 10 || params.tabId === 99 };
    if (action === 'clickSelector') {
      assert.strictEqual(params.profileId, undefined, 'profileId routing hint must be stripped before Chrome');
      clicks.push(`prof_a:${params.tabId}`);
      return { success: true, profile: 'a' };
    }
    return {};
  };
  // @ts-expect-error Mock Chrome RPC
  peer.requestFromChrome = async (action: string, params: Record<string, unknown>) => {
    if (action === 'hasTab') return { exists: params.tabId === 20 || params.tabId === 99 };
    if (action === 'clickSelector') {
      assert.strictEqual(params.profileId, undefined, 'profileId routing hint must be stripped before Chrome');
      clicks.push(`prof_b:${params.tabId}`);
      return { success: true, profile: 'b' };
    }
    return {};
  };

  try {
    const resB = await ipcRequest(socket, { id: 1, action: 'clickSelector', tabId: 20, selector: '#go' });
    assert.strictEqual(resB.success, true);
    assert.deepStrictEqual(resB.result, { success: true, profile: 'b' });

    const ambiguous = await ipcRequest(socket, { id: 2, action: 'clickSelector', tabId: 99, selector: '#go' });
    assert.strictEqual(ambiguous.success, false);
    assert.match(String(ambiguous.error), /multiple Chrome profiles.*prof_a.*prof_b/);

    const qualified = await ipcRequest(socket, {
      id: 3,
      action: 'clickSelector',
      tabId: 99,
      profileId: 'prof_b',
      selector: '#go',
    });
    assert.strictEqual(qualified.success, true);
    assert.deepStrictEqual(qualified.result, { success: true, profile: 'b' });

    const missing = await ipcRequest(socket, { id: 4, action: 'clickSelector', tabId: 404, selector: '#go' });
    assert.strictEqual(missing.success, false);
    assert.match(String(missing.error), /No tab with id: 404/);

    assert.deepStrictEqual(clicks, ['prof_b:20', 'prof_b:99']);
  } finally {
    peer.close();
    leader.close();
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test('guarded secret operations fail closed on ambiguous tabId and isolate quarantine per profile', async () => {
  if (process.platform === 'win32') return;
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'nmh-mesh-guarded-'));
  const socket = path.join(dir, 'run.sock');
  const leader = new NativeMessagingHost(socket);
  await leader.ready;
  setHostProfileIdentity(leader, 'prof_one');
  const peer = new NativeMessagingHost(socket);
  await peer.ready;
  setHostProfileIdentity(peer, 'prof_two');
  await new Promise((r) => setTimeout(r, 30));

  let leaderSecretCalls = 0;
  // @ts-expect-error Mock Chrome RPC
  leader.requestFromChrome = async (action: string, params: Record<string, unknown>) => {
    if (action === 'hasTab') return { exists: params.tabId === 11 || params.tabId === 55 };
    if (action === 'preflightSecretTarget' || action === 'evaluateOnPage') {
      leaderSecretCalls += 1;
      throw new Error('unexpected leader secret call');
    }
    if (action === 'queryTabs') return [{ id: 11, url: 'https://a.test' }];
    return {};
  };
  // @ts-expect-error Mock Chrome RPC
  peer.requestFromChrome = async (action: string, params: Record<string, unknown>) => {
    if (action === 'hasTab') return { exists: params.tabId === 22 || params.tabId === 55 };
    if (action === 'preflightSecretTarget') return { tabId: params.targetTabId };
    if (action === 'evaluateOnPage') throw new Error('synthetic extraction failure');
    if (action === 'removeTab') throw new Error('cannot close tab');
    return {};
  };

  try {
    const ambiguous = await ipcRequest(socket, {
      id: 1,
      action: 'extractSecretGuarded',
      tabId: 55,
      selector: '#secret',
    });
    assert.strictEqual(ambiguous.success, false);
    assert.match(String(ambiguous.error), /multiple Chrome profiles/);
    assert.strictEqual(leaderSecretCalls, 0);

    // Trigger quarantine on peer (tab 22) without affecting leader (tab 11).
    const failedPeer = await ipcRequest(socket, {
      id: 2,
      action: 'extractSecretGuarded',
      tabId: 22,
      selector: '#secret',
    });
    assert.strictEqual(failedPeer.success, false);
    assert.match(String(failedPeer.error), /quarantined/);

    const leaderStillWorks = await ipcRequest(socket, { id: 3, action: 'queryTabs', profileId: 'prof_one' });
    assert.strictEqual(leaderStillWorks.success, true);
    assert.deepStrictEqual(leaderStillWorks.result, [
      { id: 11, url: 'https://a.test', profileId: 'prof_one' },
    ]);

    const peerQuarantined = await ipcRequest(socket, { id: 4, action: 'queryTabs', profileId: 'prof_two' });
    assert.strictEqual(peerQuarantined.success, false);
    assert.match(String(peerQuarantined.error), /quarantined/);
  } finally {
    peer.close();
    leader.close();
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test('many-to-many-to-many: concurrent agents operate on multiple tabs across 3 profiles without head-of-line blocking', async () => {
  if (process.platform === 'win32') return;
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'nmh-mesh-m2m2m-'));
  const socket = path.join(dir, 'run.sock');
  const leader = new NativeMessagingHost(socket);
  await leader.ready;
  setHostProfileIdentity(leader, 'prof_1');
  const peer2 = new NativeMessagingHost(socket);
  await peer2.ready;
  setHostProfileIdentity(peer2, 'prof_2');
  const peer3 = new NativeMessagingHost(socket);
  await peer3.ready;
  setHostProfileIdentity(peer3, 'prof_3');
  await new Promise((r) => setTimeout(r, 30));

  let releaseSlowTab!: () => void;
  const slowGate = new Promise<void>((resolve) => { releaseSlowTab = resolve; });
  let slowEntered!: () => void;
  const slowEnteredPromise = new Promise<void>((resolve) => { slowEntered = resolve; });

  // @ts-expect-error Mock Chrome RPC
  leader.requestFromChrome = async (action: string, params: Record<string, unknown>) => {
    if (action === 'hasTab') return { exists: params.tabId === 101 || params.tabId === 102 };
    if (action === 'evaluateOnPage' && params.tabId === 101) {
      slowEntered();
      await slowGate;
      return { result: { value: 'p1-tab101-done' } };
    }
    if (action === 'evaluateOnPage') return { result: { value: `p1-tab${params.tabId}-${params.expression}` } };
    return {};
  };
  // @ts-expect-error Mock Chrome RPC
  peer2.requestFromChrome = async (action: string, params: Record<string, unknown>) => {
    if (action === 'hasTab') return { exists: params.tabId === 201 || params.tabId === 202 };
    if (action === 'evaluateOnPage') return { result: { value: `p2-tab${params.tabId}-${params.expression}` } };
    return {};
  };
  // @ts-expect-error Mock Chrome RPC
  peer3.requestFromChrome = async (action: string, params: Record<string, unknown>) => {
    if (action === 'hasTab') return { exists: params.tabId === 301 || params.tabId === 302 };
    if (action === 'evaluateOnPage') return { result: { value: `p3-tab${params.tabId}-${params.expression}` } };
    return {};
  };

  try {
    // Agent 1 starts a slow request on Profile 1 tab 101.
    const slowAgent = ipcRequest(socket, { id: 1, action: 'evaluateOnPage', tabId: 101, expression: 'slow' });
    await slowEnteredPromise;

    // Meanwhile, 6 concurrent agent requests hit tabs across all 3 profiles and finish while slowAgent is blocked.
    const fastResults = await Promise.all([
      ipcRequest(socket, { id: 2, action: 'evaluateOnPage', tabId: 102, expression: 'a2' }),
      ipcRequest(socket, { id: 3, action: 'evaluateOnPage', tabId: 201, expression: 'a3' }),
      ipcRequest(socket, { id: 4, action: 'evaluateOnPage', tabId: 202, expression: 'a4' }),
      ipcRequest(socket, { id: 5, action: 'evaluateOnPage', tabId: 301, expression: 'a5' }),
      ipcRequest(socket, { id: 6, action: 'evaluateOnPage', tabId: 302, expression: 'a6' }),
    ]);
    assert.deepStrictEqual(
      fastResults.map((r) => (r.result as { result: { value: string } }).result.value),
      ['p1-tab102-a2', 'p2-tab201-a3', 'p2-tab202-a4', 'p3-tab301-a5', 'p3-tab302-a6'],
    );

    releaseSlowTab();
    const slowReply = await slowAgent;
    assert.deepStrictEqual(slowReply.result, { result: { value: 'p1-tab101-done' } });
  } finally {
    releaseSlowTab();
    peer3.close();
    peer2.close();
    leader.close();
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test('peer automatically takes over as leader when the incumbent leader closes', async () => {
  if (process.platform === 'win32') return;
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'nmh-mesh-failover-'));
  const socket = path.join(dir, 'run.sock');
  const leader = new NativeMessagingHost(socket);
  await leader.ready;
  setHostProfileIdentity(leader, 'prof_leader');
  const peer = new NativeMessagingHost(socket);
  await peer.ready;
  setHostProfileIdentity(peer, 'prof_promoted');
  // @ts-expect-error Mock Chrome RPC
  peer.requestFromChrome = async (action: string) => {
    if (action === 'queryTabs') return [{ id: 777, url: 'https://survived.test' }];
    return {};
  };

  try {
    leader.close();

    // Poll briefly for jittered re-election (20-120ms).
    let promoted = false;
    for (let i = 0; i < 40; i += 1) {
      await new Promise((r) => setTimeout(r, 25));
      try {
        const res = await ipcRequest(socket, { id: 10, action: 'queryTabs' });
        if (res.success === true) {
          assert.deepStrictEqual(res.result, [{ id: 777, url: 'https://survived.test', profileId: 'prof_promoted' }]);
          promoted = true;
          break;
        }
      } catch {
        // Socket is briefly unavailable during leader handoff.
      }
    }
    assert.strictEqual(promoted, true, 'peer must re-elect itself as leader on the shared socket');
  } finally {
    peer.close();
    leader.close();
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test('cross-profile batch executes parallel and sequential items across profiles and honors stopOnError', async () => {
  if (process.platform === 'win32') return;
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'nmh-mesh-batch-'));
  const socket = path.join(dir, 'run.sock');
  const leader = new NativeMessagingHost(socket);
  await leader.ready;
  setHostProfileIdentity(leader, 'prof_left');
  const peer = new NativeMessagingHost(socket);
  await peer.ready;
  setHostProfileIdentity(peer, 'prof_right');
  await new Promise((r) => setTimeout(r, 30));

  const executed: string[] = [];
  // @ts-expect-error Mock Chrome RPC
  leader.requestFromChrome = async (action: string, params: Record<string, unknown>) => {
    if (action === 'hasTab') return { exists: params.tabId === 1 };
    if (action === 'clickSelector') {
      executed.push(`left:${params.selector}`);
      if (params.selector === '#fail') throw new Error('missing #fail');
      return { ok: 'left' };
    }
    return {};
  };
  // @ts-expect-error Mock Chrome RPC
  peer.requestFromChrome = async (action: string, params: Record<string, unknown>) => {
    if (action === 'hasTab') return { exists: params.tabId === 2 };
    if (action === 'clickSelector') {
      executed.push(`right:${params.selector}`);
      return { ok: 'right' };
    }
    return {};
  };

  try {
    const parallelRes = await ipcRequest(socket, {
      id: 1,
      action: 'batch',
      mode: 'parallel',
      actions: [
        { action: 'clickSelector', tabId: 1, selector: '#a' },
        { action: 'clickSelector', tabId: 2, selector: '#b' },
      ],
    });
    assert.strictEqual(parallelRes.success, true);
    assert.deepStrictEqual(parallelRes.result, {
      mode: 'parallel',
      success: true,
      results: [
        { index: 0, action: 'clickSelector', success: true, result: { ok: 'left' } },
        { index: 1, action: 'clickSelector', success: true, result: { ok: 'right' } },
      ],
    });

    executed.length = 0;
    const seqStopRes = await ipcRequest(socket, {
      id: 2,
      action: 'batch',
      mode: 'sequential',
      stopOnError: true,
      actions: [
        { action: 'clickSelector', tabId: 1, selector: '#fail' },
        { action: 'clickSelector', tabId: 2, selector: '#after' },
      ],
    });
    assert.strictEqual(seqStopRes.success, true);
    const batchResult = seqStopRes.result as { success: boolean; results: Array<Record<string, unknown>> };
    assert.strictEqual(batchResult.success, false);
    assert.strictEqual(batchResult.results.length, 1);
    assert.deepStrictEqual(executed, ['left:#fail']);
  } finally {
    peer.close();
    leader.close();
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test('non-batch actions carrying actions/commands are rejected in multi-profile mode and inside cross-profile batches', async () => {
  if (process.platform === 'win32') return;
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'nmh-mesh-batch-smuggle-'));
  const socket = path.join(dir, 'run.sock');
  const leader = new NativeMessagingHost(socket);
  await leader.ready;
  setHostProfileIdentity(leader, 'prof_l');
  const peer = new NativeMessagingHost(socket);
  await peer.ready;
  setHostProfileIdentity(peer, 'prof_p');
  await new Promise((r) => setTimeout(r, 30));

  let chromeCalls = 0;
  // @ts-expect-error Mock Chrome RPC
  leader.requestFromChrome = async (action: string) => {
    if (action === 'hasTab') return { exists: true };
    chromeCalls += 1;
    return {};
  };
  // @ts-expect-error Mock Chrome RPC
  peer.requestFromChrome = async () => {
    chromeCalls += 1;
    return {};
  };

  try {
    const smuggledTop = await ipcRequest(socket, {
      id: 1,
      action: 'clickSelector',
      tabId: 1,
      actions: [{ action: 'queryTabs' }],
    });
    assert.strictEqual(smuggledTop.success, false);
    assert.match(String(smuggledTop.error), /Only a batch can carry actions or commands/);

    const smuggledNested = await ipcRequest(socket, {
      id: 2,
      action: 'batch',
      mode: 'parallel',
      actions: [
        { action: 'clickSelector', tabId: 1, actions: [{ action: 'queryTabs' }] },
        { action: 'queryTabs' },
      ],
    });
    assert.strictEqual(smuggledNested.success, false);
    assert.match(String(smuggledNested.error), /Only a batch can carry actions or commands/);

    const disallowedSecretBatch = await ipcRequest(socket, {
      id: 3,
      action: 'batch',
      profileId: 'prof_l',
      actions: [{ action: 'extractSecretGuarded', tabId: 1 }],
    });
    assert.strictEqual(disallowedSecretBatch.success, false);
    assert.match(String(disallowedSecretBatch.error), /disallowed action/);

    const conflictingProfileBatch = await ipcRequest(socket, {
      id: 4,
      action: 'batch',
      profileId: 'prof_l',
      actions: [{ action: 'queryTabs', profileId: 'prof_p' }],
    });
    assert.strictEqual(conflictingProfileBatch.success, false);
    assert.match(String(conflictingProfileBatch.error), /conflicting with top-level profileId/);
    assert.strictEqual(chromeCalls, 0);
  } finally {
    peer.close();
    leader.close();
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test('guarded action fails closed on indeterminate peer probe and peerUpdate collision is rejected without split-brain', async () => {
  if (process.platform === 'win32') return;
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'nmh-mesh-collision-'));
  const socket = path.join(dir, 'run.sock');
  const leader = new NativeMessagingHost(socket);
  await leader.ready;
  setHostProfileIdentity(leader, 'prof_leader');
  const peer = new NativeMessagingHost(socket);
  await peer.ready;
  setHostProfileIdentity(peer, 'prof_peer');
  await new Promise((r) => setTimeout(r, 30));

  // Quarantine the peer so it cannot answer hasTab.
  (peer as unknown as { browserOutputQuarantined: boolean }).browserOutputQuarantined = true;
  // @ts-expect-error Mock Chrome RPC
  leader.requestFromChrome = async (action: string, params: Record<string, unknown>) => {
    if (action === 'hasTab') return { exists: params.tabId === 11 };
    if (action === 'preflightSecretTarget') return { tabId: params.targetTabId };
    return {};
  };

  try {
    // Unqualified guarded extraction must fail closed because peer cannot verify absence of collision.
    const unqualified = await ipcRequest(socket, {
      id: 1,
      action: 'extractSecretGuarded',
      tabId: 11,
      selector: '#secret',
    });
    assert.strictEqual(unqualified.success, false);
    assert.match(String(unqualified.error), /Cannot verify unique tabId 11.*pass profileId explicitly/);

    // Now test peerUpdate colliding with leader.profileId: leader must reject and close that peer.
    const spoofedCfg = loadPqcClientConfig(process.env.CHROME_CONTROLLER_PQC_DIR);
    const spoofedSession = new PqcIpcClientSession(spoofedCfg);
    const spoofedPeer = net.connect({ path: socket });
    const rejectedFrame = await new Promise<Record<string, unknown>>((resolve, reject) => {
      let buf = '';
      spoofedPeer.on('error', reject);
      spoofedPeer.on('data', (chunk) => {
        buf += chunk.toString('utf8');
        const lines = buf.split('\n');
        buf = lines.pop() ?? '';
        for (const line of lines) {
          if (!line.trim()) continue;
          const rawMsg = JSON.parse(line) as unknown;
          if (!spoofedSession.isAuthenticated) {
            const finish = spoofedSession.processServerHello(rawMsg);
            spoofedPeer.write(JSON.stringify(finish) + '\n');
            spoofedPeer.write(
              spoofedSession.encryptOutgoingFrameLine({ action: '__registerPeer', profileId: 'prof_temp', pid: 99999 }),
            );
            continue;
          }
          const msg = spoofedSession.decryptIncomingFrame(rawMsg);
          if (msg.type === 'peerRegistered') {
            spoofedPeer.write(
              spoofedSession.encryptOutgoingFrameLine({ type: 'peerUpdate', profileId: 'prof_leader' }),
            );
          } else if (msg.type === 'peerRejected') {
            resolve(msg);
          }
        }
      });
      spoofedPeer.write(JSON.stringify(spoofedSession.startHandshake()) + '\n');
    });
    assert.strictEqual(rejectedFrame.type, 'peerRejected');
    spoofedPeer.destroy();
    spoofedSession.destroy();
    spoofedCfg.clientAuthKp?.destroy();

    const status = await ipcRequest(socket, { id: 2, action: 'hostStatus' });
    const profiles = (status.result as { profiles: Array<{ profileId: string }> }).profiles;
    assert.strictEqual(profiles.filter((p) => p.profileId === 'prof_leader').length, 1);
  } finally {
    peer.close();
    leader.close();
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

// The extension refuses every non-sensitive request, hasTab included, while any
// tab in its profile holds a protected-tab guard (browserOutputLock in
// Chrome Extension/background.js). Its metadata-only admission still answers.
const PROTECTED_TAB_LOCK = 'Browser output is locked while a protected secret tab is active';

function guardedPagePayload(secret: string) {
  return { result: { value: { secret, guard: { guarded: true, residual: 0 }, masked: 1 } } };
}

async function startTwoProfileMesh(prefix: string, leaderProfile: string, peerProfile: string) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), prefix));
  const socket = path.join(dir, 'run.sock');
  const leader = new NativeMessagingHost(socket);
  await leader.ready;
  setHostProfileIdentity(leader, leaderProfile);
  const peer = new NativeMessagingHost(socket);
  await peer.ready;
  setHostProfileIdentity(peer, peerProfile);
  await new Promise((r) => setTimeout(r, 30));
  return {
    socket,
    leader,
    peer,
    close() {
      peer.close();
      leader.close();
      fs.rmSync(dir, { recursive: true, force: true });
    },
  };
}

test('guarded extraction reaches the owning profile while that profile protects another tab', async () => {
  if (process.platform === 'win32') return;
  // Regression (2026-12-16): after any guarded action left a protected tab in a
  // profile, every unqualified guarded action on that profile failed with
  // "Guarded target admission failed" before admission ever ran, because the
  // router's hasTab probe was refused by that profile's own output lock.
  for (const owner of ['leader', 'peer'] as const) {
    const mesh = await startTwoProfileMesh('nmh-mesh-owner-locked-', 'prof_lead', 'prof_peer');
    const calls: string[] = [];
    const owning = async (action: string, params: Record<string, unknown>) => {
      calls.push(`owner:${action}`);
      if (action === 'hasTab') throw new Error(PROTECTED_TAB_LOCK);
      if (action === 'preflightSecretTarget') {
        assert.equal(params.sensitive, true, 'admission probe must use the sensitive admission path');
        return { tabId: params.targetTabId };
      }
      if (action === 'evaluateOnPage') return guardedPagePayload('SyntheticOwnerLockedValue');
      throw new Error(`unexpected owner action ${action}`);
    };
    const other = async (action: string) => {
      calls.push(`other:${action}`);
      if (action === 'hasTab') return { exists: false };
      throw new Error(`unexpected non-owner action ${action}`);
    };
    // @ts-expect-error Mock Chrome RPC
    mesh.leader.requestFromChrome = owner === 'leader' ? owning : other;
    // @ts-expect-error Mock Chrome RPC
    mesh.peer.requestFromChrome = owner === 'peer' ? owning : other;
    try {
      const res = await ipcRequest(mesh.socket, { id: 1, action: 'extractSecretGuarded', tabId: 31, selector: '#key' });
      assert.equal(res.success, true, `${owner}: ${String(res.error)}`);
      assert.equal((res.result as { value?: unknown }).value, 'SyntheticOwnerLockedValue');
      assert.ok(!calls.includes('other:preflightSecretTarget'), `${owner}: a determinate non-owner is not admitted`);
      assert.ok(calls.includes('owner:evaluateOnPage'), `${owner}: the page action ran on the owner`);
    } finally {
      mesh.close();
    }
  }
});

test('guarded routing stays strict when a locked profile cannot prove it lacks the tab', async () => {
  if (process.platform === 'win32') return;
  const mesh = await startTwoProfileMesh('nmh-mesh-other-locked-', 'prof_lead', 'prof_peer');
  let pageActions = 0;
  // @ts-expect-error Mock Chrome RPC: the leader owns tab 41
  mesh.leader.requestFromChrome = async (action: string, params: Record<string, unknown>) => {
    if (action === 'hasTab') return { exists: params.tabId === 41 };
    if (action === 'preflightSecretTarget') return { tabId: params.targetTabId };
    if (action === 'evaluateOnPage') {
      pageActions += 1;
      return guardedPagePayload('SyntheticQualifiedValue');
    }
    throw new Error(`unexpected leader action ${action}`);
  };
  // @ts-expect-error Mock Chrome RPC: the peer is locked by its own protected tab and does not own 41
  mesh.peer.requestFromChrome = async (action: string) => {
    if (action === 'hasTab') throw new Error(PROTECTED_TAB_LOCK);
    if (action === 'preflightSecretTarget') throw new Error('Guarded target admission failed');
    throw new Error(`unexpected peer action ${action}`);
  };
  try {
    const unqualified = await ipcRequest(mesh.socket, { id: 1, action: 'extractSecretGuarded', tabId: 41, selector: '#key' });
    assert.equal(unqualified.success, false);
    assert.match(String(unqualified.error), /Cannot verify unique tabId 41.*prof_peer.*pass profileId explicitly/);
    assert.equal(pageActions, 0, 'no secret operation may start while uniqueness is unproven');

    const qualified = await ipcRequest(mesh.socket, {
      id: 2, action: 'extractSecretGuarded', tabId: 41, selector: '#key', profileId: 'prof_lead',
    });
    assert.equal(qualified.success, true, String(qualified.error));
    assert.equal((qualified.result as { value?: unknown }).value, 'SyntheticQualifiedValue');
    assert.equal(pageActions, 1);
  } finally {
    mesh.close();
  }
});

test('a guarded tab no profile owns fails as a routing failure, not as an admission failure', async () => {
  if (process.platform === 'win32') return;
  const mesh = await startTwoProfileMesh('nmh-mesh-guarded-missing-', 'prof_lead', 'prof_peer');
  const secretCalls: string[] = [];
  const absent = (name: string) => async (action: string) => {
    if (action === 'hasTab') return { exists: false };
    secretCalls.push(`${name}:${action}`);
    throw new Error('unexpected');
  };
  // @ts-expect-error Mock Chrome RPC
  mesh.leader.requestFromChrome = absent('leader');
  // @ts-expect-error Mock Chrome RPC
  mesh.peer.requestFromChrome = absent('peer');
  try {
    const res = await ipcRequest(mesh.socket, { id: 1, action: 'injectSecretGuarded', tabId: 77, selector: '#key', value: 'SyntheticNeverSent' });
    assert.equal(res.success, false);
    assert.match(String(res.error), /Guarded target routing failed: tab 77 was not found in any connected Chrome profile.*no secret operation started/);
    assert.doesNotMatch(String(res.error), /admission/);
    assert.doesNotMatch(String(res.error), /SyntheticNeverSent/);
    assert.deepEqual(secretCalls, []);
  } finally {
    mesh.close();
  }
});

test('tab routing waits for a slow but healthy owner instead of a sub-second probe cap', async () => {
  if (process.platform === 'win32') return;
  // Regression (2026-12-16): with two profiles connected, 7 of 12 routed calls
  // failed with "was not found and could not be checked ... timed out after 800ms"
  // while Chrome answered every probe in 1-7 s under system load.
  const mesh = await startTwoProfileMesh('nmh-mesh-slow-owner-', 'prof_lead', 'prof_peer');
  const SLOW_MS = 1500;
  // @ts-expect-error Mock Chrome RPC
  mesh.leader.requestFromChrome = async (action: string) => {
    if (action === 'hasTab') return { exists: false };
    if (action === 'getProfileSummary') {
      await new Promise((r) => setTimeout(r, SLOW_MS));
      return { windowCount: 1, hasFocusedWindow: false, tabCount: 1 };
    }
    if (action === 'createTab') return { id: 61, windowId: 1 };
    throw new Error(`unexpected leader action ${action}`);
  };
  // @ts-expect-error Mock Chrome RPC: the owner answers every probe slowly
  mesh.peer.requestFromChrome = async (action: string, params: Record<string, unknown>) => {
    if (action === 'hasTab') {
      await new Promise((r) => setTimeout(r, SLOW_MS));
      return { exists: params.tabId === 51 };
    }
    if (action === 'getProfileSummary') {
      await new Promise((r) => setTimeout(r, SLOW_MS));
      return { windowCount: 1, hasFocusedWindow: true, tabCount: 3 };
    }
    if (action === 'clickSelector') return { clicked: params.tabId };
    if (action === 'batch') {
      const items = params.actions as Array<Record<string, unknown>>;
      return { success: items.every((item) => item.action === 'clickSelector' && item.tabId === 51) };
    }
    if (action === 'preflightSecretTarget') return { tabId: params.targetTabId };
    if (action === 'evaluateOnPage') return guardedPagePayload('SyntheticSlowOwnerValue');
    if (action === 'createTab') return { id: 62, windowId: 2 };
    throw new Error(`unexpected peer action ${action}`);
  };
  try {
    const click = await ipcRequest(mesh.socket, { id: 1, action: 'clickSelector', tabId: 51, selector: '#go' });
    assert.equal(click.success, true, String(click.error));
    assert.deepEqual(click.result, { clicked: 51 });

    const guarded = await ipcRequest(mesh.socket, { id: 2, action: 'extractSecretGuarded', tabId: 51, selector: '#key' });
    assert.equal(guarded.success, true, String(guarded.error));
    assert.equal((guarded.result as { value?: unknown }).value, 'SyntheticSlowOwnerValue');

    const batch = await ipcRequest(mesh.socket, {
      id: 3, action: 'batch', actions: [{ action: 'clickSelector', tabId: 51, selector: '#go' }],
    });
    assert.equal(batch.success, true, String(batch.error));
    assert.equal((batch.result as { success?: unknown }).success, true, JSON.stringify(batch.result));

    const created = await ipcRequest(mesh.socket, { id: 4, action: 'createTab', url: 'https://slow.test' });
    assert.equal(created.success, true, String(created.error));
    assert.deepEqual(created.result, { id: 62, windowId: 2, profileId: 'prof_peer' }, 'the focused profile still wins');
  } finally {
    mesh.close();
  }
});

// Chrome scripted below requestFromChrome, so the host's own pendingRequests,
// timers and late-answer handling all run.
type ChromeScript = (msg: Record<string, unknown>) => { delayMs?: number; result?: unknown; error?: string };
function scriptChrome(host: NativeMessagingHost, name: string, log: string[], fn: ChromeScript): void {
  const receive = (host as unknown as { handleMessageFromChrome(m: Record<string, unknown>): void })
    .handleMessageFromChrome.bind(host);
  host.sendToChrome = (payload) => {
    const msg = payload as Record<string, unknown>;
    log.push(`${name}:${String(msg.action)}`);
    const out = fn(msg);
    setTimeout(() => {
      receive(out.error !== undefined ? { id: msg.id, error: out.error } : { id: msg.id, result: out.result });
    }, out.delayMs ?? 0);
  };
}

test('a routing probe left running after an ordinary call does not block a later guarded action', async () => {
  if (process.platform === 'win32') return;
  // Review finding: the collision grace returns while a slow profile's hasTab is
  // still pending; guarded actions refused while any request was pending, so the
  // next guarded call on that host failed for up to a full routing wait.
  const mesh = await startTwoProfileMesh('nmh-mesh-orphan-probe-', 'prof_lead', 'prof_peer');
  const log: string[] = [];
  let releasePage!: () => void;
  const pageHeld = new Promise<void>((resolve) => { releasePage = resolve; });
  scriptChrome(mesh.leader, 'lead', log, (msg) => {
    if (msg.action === 'hasTab') return { delayMs: 3000, result: { exists: false } };
    if (msg.action === 'preflightSecretTarget') return { result: { tabId: msg.targetTabId } };
    if (msg.action === 'evaluateOnPage') return { result: guardedPagePayload('SyntheticAfterOrphanValue') };
    if (msg.action === 'snapshotElements') return { delayMs: 2500, result: { success: true, elements: [] } };
    return { error: `unexpected ${String(msg.action)}` };
  });
  scriptChrome(mesh.peer, 'peer', log, (msg) => {
    if (msg.action === 'hasTab') return { result: { exists: msg.tabId === 51 } };
    if (msg.action === 'clickSelector') return { result: { clicked: msg.tabId } };
    return { error: `unexpected ${String(msg.action)}` };
  });
  const pending = () => (mesh.leader as unknown as { pendingRequests: Map<number, unknown> }).pendingRequests.size;
  try {
    const click = await ipcRequest(mesh.socket, { id: 1, action: 'clickSelector', tabId: 51, selector: '#go' });
    assert.equal(click.success, true, String(click.error));
    assert.equal(pending(), 1, 'the leader probe is still running after the grace');

    const guarded = await ipcRequest(mesh.socket, {
      id: 2, action: 'extractSecretGuarded', tabId: 7, selector: '#k', profileId: 'prof_lead',
    });
    assert.equal(guarded.success, true, String(guarded.error));
    assert.equal((guarded.result as { value?: unknown }).value, 'SyntheticAfterOrphanValue');

    // A request that can return page data still holds guarded actions off.
    const snapshot = ipcRequest(mesh.socket, { id: 3, action: 'snapshotElements', tabId: 8, profileId: 'prof_lead' });
    await new Promise((r) => setTimeout(r, 300));
    const refused = await ipcRequest(mesh.socket, {
      id: 4, action: 'extractSecretGuarded', tabId: 7, selector: '#k', profileId: 'prof_lead',
    });
    assert.equal(refused.success, false);
    assert.match(String(refused.error), /already in progress/);
    releasePage();
    await snapshot;
    await pageHeld;
  } finally {
    await new Promise((r) => setTimeout(r, 3200));
    mesh.close();
  }
});

test('guarded routing waits for every profile, past the collision grace', async () => {
  if (process.platform === 'win32') return;
  for (const lateClaim of [false, true]) {
    const mesh = await startTwoProfileMesh('nmh-mesh-guarded-waits-all-', 'prof_lead', 'prof_peer');
    let peerPageActions = 0;
    // @ts-expect-error Mock Chrome RPC: the owner answers at once
    mesh.leader.requestFromChrome = async (action: string, params: Record<string, unknown>) => {
      if (action === 'hasTab') return { exists: params.tabId === 55 };
      if (action === 'preflightSecretTarget') return { tabId: params.targetTabId };
      if (action === 'evaluateOnPage') return guardedPagePayload('SyntheticWaitAllValue');
      throw new Error(`unexpected leader action ${action}`);
    };
    // @ts-expect-error Mock Chrome RPC: the other profile answers well after the grace
    mesh.peer.requestFromChrome = async (action: string, params: Record<string, unknown>) => {
      if (action === 'hasTab') {
        await new Promise((r) => setTimeout(r, 2000));
        return { exists: lateClaim && params.tabId === 55 };
      }
      peerPageActions += 1;
      throw new Error(`unexpected peer action ${action}`);
    };
    try {
      const res = await ipcRequest(mesh.socket, { id: 1, action: 'extractSecretGuarded', tabId: 55, selector: '#k' });
      if (lateClaim) {
        assert.equal(res.success, false);
        assert.match(String(res.error), /multiple Chrome profiles/);
      } else {
        assert.equal(res.success, true, String(res.error));
        assert.equal((res.result as { value?: unknown }).value, 'SyntheticWaitAllValue');
      }
      assert.equal(peerPageActions, 0);
    } finally {
      mesh.close();
    }
  }
});

test('guarded ownership probes fail closed on wrong, malformed, busy, or doubled answers', async () => {
  if (process.platform === 'win32') return;
  const cases: Array<{
    name: string;
    expect: RegExp;
    setup(mesh: Awaited<ReturnType<typeof startTwoProfileMesh>>, chromeCalls: string[]): void;
  }> = [
    {
      name: 'admission acknowledges a different tab',
      expect: /Guarded target routing failed: tab 91.*prof_lead \(locked by a protected tab; ownership unverified\)/,
      setup(mesh) {
        // @ts-expect-error Mock Chrome RPC
        mesh.leader.requestFromChrome = async (action: string) => {
          if (action === 'hasTab') throw new Error(PROTECTED_TAB_LOCK);
          if (action === 'preflightSecretTarget') return { tabId: 92 };
          throw new Error(`unexpected ${action}`);
        };
        // @ts-expect-error Mock Chrome RPC
        mesh.peer.requestFromChrome = async (action: string) => {
          if (action === 'hasTab') return { exists: false };
          throw new Error(`unexpected ${action}`);
        };
      },
    },
    {
      name: 'peer answers the ownership probe with a malformed result',
      expect: /Cannot verify unique tabId 91.*prof_peer \(invalid ownership answer\)/,
      setup(mesh) {
        // @ts-expect-error Mock Chrome RPC
        mesh.leader.requestFromChrome = async (action: string, params: Record<string, unknown>) => {
          if (action === 'hasTab') return { exists: params.tabId === 91 };
          throw new Error(`unexpected ${action}`);
        };
        (mesh.peer as unknown as { probeGuardedTabLocal: () => Promise<unknown> }).probeGuardedTabLocal =
          async () => ({ exists: 'yes' });
      },
    },
    {
      name: 'peer is running its own guarded action',
      expect: /Cannot verify unique tabId 91.*prof_peer \(a guarded action is in progress\)/,
      setup(mesh, chromeCalls) {
        // @ts-expect-error Mock Chrome RPC
        mesh.leader.requestFromChrome = async (action: string, params: Record<string, unknown>) => {
          if (action === 'hasTab') return { exists: params.tabId === 91 };
          throw new Error(`unexpected ${action}`);
        };
        (mesh.peer as unknown as { sensitiveExtractionInProgress: boolean }).sensitiveExtractionInProgress = true;
        // @ts-expect-error Mock Chrome RPC
        mesh.peer.requestFromChrome = async (action: string) => {
          chromeCalls.push(`peer:${action}`);
          throw new Error(`unexpected ${action}`);
        };
      },
    },
    {
      name: 'two locked profiles both admit the tab',
      expect: /Tab 91 exists in multiple Chrome profiles/,
      setup(mesh) {
        for (const host of [mesh.leader, mesh.peer]) {
          // @ts-expect-error Mock Chrome RPC
          host.requestFromChrome = async (action: string, params: Record<string, unknown>) => {
            if (action === 'hasTab') throw new Error(PROTECTED_TAB_LOCK);
            if (action === 'preflightSecretTarget') return { tabId: params.targetTabId };
            throw new Error(`unexpected ${action}`);
          };
        }
      },
    },
  ];
  for (const c of cases) {
    const mesh = await startTwoProfileMesh('nmh-mesh-probe-checks-', 'prof_lead', 'prof_peer');
    const chromeCalls: string[] = [];
    c.setup(mesh, chromeCalls);
    try {
      const res = await ipcRequest(mesh.socket, { id: 1, action: 'extractSecretGuarded', tabId: 91, selector: '#k' });
      assert.equal(res.success, false, c.name);
      assert.match(String(res.error), c.expect, `${c.name}: ${String(res.error)}`);
      assert.deepEqual(chromeCalls, [], `${c.name}: a busy host never asks Chrome`);
    } finally {
      mesh.close();
    }
  }
});

test('createTab waits for a slow focused profile instead of taking the first answer', async () => {
  if (process.platform === 'win32') return;
  const mesh = await startTwoProfileMesh('nmh-mesh-create-focused-', 'prof_lead', 'prof_peer');
  // @ts-expect-error Mock Chrome RPC: windowless, answers at once
  mesh.leader.requestFromChrome = async (action: string) => {
    if (action === 'getProfileSummary') return { windowCount: 0, hasFocusedWindow: false, tabCount: 0 };
    if (action === 'createTab') return { id: 61, windowId: 1 };
    throw new Error(`unexpected leader action ${action}`);
  };
  // @ts-expect-error Mock Chrome RPC: focused, answers after the grace
  mesh.peer.requestFromChrome = async (action: string) => {
    if (action === 'getProfileSummary') {
      await new Promise((r) => setTimeout(r, 1500));
      return { windowCount: 1, hasFocusedWindow: true, tabCount: 3 };
    }
    if (action === 'createTab') return { id: 62, windowId: 2 };
    throw new Error(`unexpected peer action ${action}`);
  };
  try {
    const created = await ipcRequest(mesh.socket, { id: 1, action: 'createTab', url: 'https://focused.test' });
    assert.equal(created.success, true, String(created.error));
    assert.deepEqual(created.result, { id: 62, windowId: 2, profileId: 'prof_peer' });
  } finally {
    mesh.close();
  }
});

test('a batch routes its createTab items in the same single routing phase as its tab items', async () => {
  if (process.platform === 'win32') return;
  // Review finding: a createTab item used to start a second routing phase with a
  // fresh budget after the batch's own probes, outside the client's wait.
  const mesh = await startTwoProfileMesh('nmh-mesh-batch-create-', 'prof_lead', 'prof_peer');
  const leaderCalls: string[] = [];
  const peerCalls: string[] = [];
  // @ts-expect-error Mock Chrome RPC
  mesh.leader.requestFromChrome = async (action: string) => {
    leaderCalls.push(action);
    if (action === 'hasTab') return { exists: false };
    if (action === 'getProfileSummary') return { windowCount: 1, hasFocusedWindow: false, tabCount: 1 };
    throw new Error(`unexpected leader action ${action}`);
  };
  // @ts-expect-error Mock Chrome RPC
  mesh.peer.requestFromChrome = async (action: string, params: Record<string, unknown>) => {
    peerCalls.push(action);
    if (action === 'hasTab') return { exists: params.tabId === 51 };
    if (action === 'getProfileSummary') return { windowCount: 1, hasFocusedWindow: true, tabCount: 2 };
    if (action === 'batch') {
      const items = params.actions as Array<Record<string, unknown>>;
      return { mode: 'parallel', success: true, results: items.map((item, index) => ({ index, action: item.action, success: true })) };
    }
    throw new Error(`unexpected peer action ${action}`);
  };
  try {
    const res = await ipcRequest(mesh.socket, {
      id: 1,
      action: 'batch',
      actions: [
        { action: 'clickSelector', tabId: 51, selector: '#go' },
        { action: 'createTab', url: 'https://batch.test' },
      ],
    });
    assert.equal(res.success, true, String(res.error));
    assert.equal((res.result as { success?: unknown }).success, true, JSON.stringify(res.result));
    assert.deepEqual(peerCalls.filter((a) => a !== 'hasTab' && a !== 'getProfileSummary'), ['batch'],
      'both items resolved to the focused peer and went over as one batch');
    assert.equal(leaderCalls.filter((a) => a === 'getProfileSummary').length, 1, 'one summary probe per profile');
    assert.equal(peerCalls.filter((a) => a === 'getProfileSummary').length, 1, 'one summary probe per profile');
  } finally {
    mesh.close();
  }
});

test('IPC clients cannot send the leader-to-peer guarded ownership probe', async () => {
  if (process.platform === 'win32') return;
  const mesh = await startTwoProfileMesh('nmh-mesh-probe-internal-', 'prof_lead', 'prof_peer');
  const chromeCalls: string[] = [];
  const record = (name: string) => async (action: string) => {
    chromeCalls.push(`${name}:${action}`);
    if (action === 'hasTab') throw new Error(PROTECTED_TAB_LOCK);
    if (action === 'preflightSecretTarget') return { tabId: 81 };
    return {};
  };
  // @ts-expect-error Mock Chrome RPC
  mesh.leader.requestFromChrome = record('leader');
  // @ts-expect-error Mock Chrome RPC
  mesh.peer.requestFromChrome = record('peer');
  try {
    for (const payload of [
      { id: 1, action: '__probeGuardedTarget', tabId: 81, profileId: 'prof_peer' },
      { id: 2, action: '__probeGuardedTarget', tabId: 81 },
      { id: 3, action: '__probeGuardedTarget', profileId: 'prof_lead', tabId: 81 },
    ]) {
      const res = await ipcRequest(mesh.socket, payload);
      assert.equal(res.success, false, JSON.stringify(payload));
      assert.match(String(res.error), /Unknown action: __probeGuardedTarget/);
    }
    assert.deepEqual(chromeCalls, [], 'the refused probe never reached Chrome');
  } finally {
    mesh.close();
  }
});

test('a leader with a pre-upgrade peer still routes guarded actions through plain hasTab', async () => {
  if (process.platform === 'win32') return;
  const mesh = await startTwoProfileMesh('nmh-mesh-old-peer-', 'prof_lead', 'prof_peer');
  // A peer built before the guarded ownership probe existed answers it as an
  // unknown action, the way its extension does for any action it lacks.
  const internalPeer = mesh.peer as unknown as {
    handleLocalIpcAction(action: string, params: Record<string, unknown>): Promise<unknown>;
    executePeerRequest: (...args: unknown[]) => Promise<void>;
  };
  const originalExecute = internalPeer.executePeerRequest.bind(mesh.peer);
  internalPeer.executePeerRequest = (socket, requestId, action, params, session) => {
    if (typeof action === 'string' && action.startsWith('__')) {
      return originalExecute(socket, requestId, 'unknownAction', params, session);
    }
    return originalExecute(socket, requestId, action, params, session);
  };
  // @ts-expect-error Mock Chrome RPC
  mesh.leader.requestFromChrome = async (action: string) => {
    if (action === 'hasTab') return { exists: false };
    throw new Error(`unexpected leader action ${action}`);
  };
  // @ts-expect-error Mock Chrome RPC
  mesh.peer.requestFromChrome = async (action: string, params: Record<string, unknown>) => {
    if (action === 'unknownAction') throw new Error('Unknown action: __probeGuardedTarget');
    if (action === 'hasTab') return { exists: params.tabId === 71 };
    if (action === 'preflightSecretTarget') return { tabId: params.targetTabId };
    if (action === 'evaluateOnPage') return guardedPagePayload('SyntheticOldPeerValue');
    throw new Error(`unexpected peer action ${action}`);
  };
  try {
    const res = await ipcRequest(mesh.socket, { id: 1, action: 'extractSecretGuarded', tabId: 71, selector: '#key' });
    assert.equal(res.success, true, String(res.error));
    assert.equal((res.result as { value?: unknown }).value, 'SyntheticOldPeerValue');
  } finally {
    mesh.close();
  }
});

test('partial errors in cleanupManagedTabs and setOverlayHidden are surfaced and silent peer does not stall healthy routing beyond 1200ms', async () => {
  if (process.platform === 'win32') return;
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'nmh-mesh-partial-'));
  const socket = path.join(dir, 'run.sock');
  const leader = new NativeMessagingHost(socket);
  await leader.ready;
  setHostProfileIdentity(leader, 'prof_ok');
  const peer = new NativeMessagingHost(socket);
  await peer.ready;
  setHostProfileIdentity(peer, 'prof_slow');
  await new Promise((r) => setTimeout(r, 30));

  // @ts-expect-error Mock Chrome RPC
  leader.requestFromChrome = async (action: string, params: Record<string, unknown>) => {
    if (action === 'hasTab') return { exists: params.tabId === 10 };
    if (action === 'clickSelector') return { clicked: true };
    if (action === 'cleanupManagedTabs') return { success: true, groupCount: 1, tabCount: 2, closedTabs: [], releasedTabs: [10, 11] };
    if (action === 'setOverlayHidden') return { success: true, hidden: true };
    if (action === 'queryTabs' && (params.queryInfo as Record<string, unknown> | undefined)?.windowId === 88) {
      return [{ id: 10, windowId: 88 }];
    }
    if (action === 'createTab') return { id: 12, windowId: 88, url: params.url };
    return {};
  };
  // @ts-expect-error Mock Chrome RPC: peer hangs longer than routing probe cap on hasTab/queryTabs, errors on cleanup/overlay
  peer.requestFromChrome = async (action: string) => {
    if (action === 'hasTab') {
      await new Promise((r) => setTimeout(r, 2500));
      return { exists: false };
    }
    if (action === 'cleanupManagedTabs') throw new Error('peer cleanup failed');
    if (action === 'setOverlayHidden') throw new Error('peer overlay failed');
    if (action === 'queryTabs') return [];
    return {};
  };

  try {
    const cleanup = await ipcRequest(socket, { id: 1, action: 'cleanupManagedTabs' });
    assert.strictEqual(cleanup.success, true);
    const cleanupRes = cleanup.result as Record<string, unknown>;
    assert.strictEqual(cleanupRes.success, false);
    assert.strictEqual(cleanupRes.tabCount, 2);
    assert.match(String((cleanupRes.errors as Record<string, unknown>)?.prof_slow), /peer cleanup failed/);

    const overlay = await ipcRequest(socket, { id: 2, action: 'setOverlayHidden', hidden: true });
    assert.strictEqual(overlay.success, true);
    const overlayRes = overlay.result as Record<string, unknown>;
    assert.strictEqual(overlayRes.success, false);
    assert.match(String((overlayRes.errors as Record<string, unknown>)?.prof_slow), /peer overlay failed/);

    const created = await ipcRequest(socket, { id: 3, action: 'createTab', url: 'https://win.test', windowId: 88 });
    assert.strictEqual(created.success, true);
    assert.deepStrictEqual(created.result, { id: 12, windowId: 88, url: 'https://win.test', profileId: 'prof_ok' });

    const started = Date.now();
    const clickRes = await ipcRequest(socket, { id: 4, action: 'clickSelector', tabId: 10, selector: '#go' });
    const elapsed = Date.now() - started;
    assert.strictEqual(clickRes.success, true);
    assert.deepStrictEqual(clickRes.result, { clicked: true });
    assert.ok(elapsed < 1500, `bounded routing probe took ${elapsed}ms; must not block 3000ms+`);
  } finally {
    peer.close();
    leader.close();
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test('two peers racing during leader failover elect exactly one leader and one peer cleanly', async () => {
  if (process.platform === 'win32') return;
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'nmh-mesh-race-failover-'));
  const socket = path.join(dir, 'run.sock');
  const leader = new NativeMessagingHost(socket);
  await leader.ready;
  setHostProfileIdentity(leader, 'prof_0');
  const peer1 = new NativeMessagingHost(socket);
  await peer1.ready;
  setHostProfileIdentity(peer1, 'prof_1');
  const peer2 = new NativeMessagingHost(socket);
  await peer2.ready;
  setHostProfileIdentity(peer2, 'prof_2');
  await new Promise((r) => setTimeout(r, 30));

  // @ts-expect-error Mock Chrome RPC
  peer1.requestFromChrome = async () => [{ id: 1, url: 'https://one.test' }];
  // @ts-expect-error Mock Chrome RPC
  peer2.requestFromChrome = async () => [{ id: 2, url: 'https://two.test' }];

  try {
    leader.close();
    let elected = false;
    for (let i = 0; i < 60; i += 1) {
      await new Promise((r) => setTimeout(r, 30));
      try {
        const status = await ipcRequest(socket, { id: 9, action: 'hostStatus' });
        const result = status.result as { peerCount?: number; profiles?: unknown[] } | undefined;
        if (status.success && result?.peerCount === 1 && result.profiles?.length === 2) {
          elected = true;
          break;
        }
      } catch {
        // Wait for both peers to finish re-election/rejoin.
      }
    }
    assert.strictEqual(elected, true, 'exactly one peer must become leader and the other must rejoin as peer');

    const tabsRes = await ipcRequest(socket, { id: 10, action: 'queryTabs' });
    assert.strictEqual(tabsRes.success, true);
    assert.strictEqual((tabsRes.result as unknown[]).length, 2);
  } finally {
    peer2.close();
    peer1.close();
    leader.close();
    fs.rmSync(dir, { recursive: true, force: true });
  }
});
