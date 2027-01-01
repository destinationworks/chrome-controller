import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import http from 'node:http';
import path from 'node:path';
import test from 'node:test';
import vm from 'node:vm';
import { fileURLToPath } from 'node:url';
import { resolveChromeControllerBinary } from '../scripts/binary-path.js';
import chromeControllerPiExtension from './index.ts';

const RUST_BIN = resolveChromeControllerBinary();

type WaitBridgeResult = {
  chromeWaitMs: number;
  chromeWorkMs: number;
  defaultChromeWaitMs: number;
  maxChromeWaitMs: number;
  frameCaptureAllowanceMs: number;
  keystrokeAllowanceMs: number;
  allowedBatchActions: string[];
  batchCdpMethods: string[];
};

function callWaitBridge(action: string, params: Record<string, unknown> = {}): WaitBridgeResult {
  const out = execFileSync(RUST_BIN, ['call', '--op', 'chrome-wait'], {
    input: JSON.stringify({ action, params }),
    encoding: 'utf8',
  });
  return JSON.parse(out) as WaitBridgeResult;
}

const BRIDGE_CONSTANTS = callWaitBridge('queryTabs', {});
const DEFAULT_CHROME_WAIT_MS = BRIDGE_CONSTANTS.defaultChromeWaitMs;
const MAX_CHROME_WAIT_MS = BRIDGE_CONSTANTS.maxChromeWaitMs;
const FRAME_CAPTURE_ALLOWANCE_MS = BRIDGE_CONSTANTS.frameCaptureAllowanceMs;
const KEYSTROKE_ALLOWANCE_MS = BRIDGE_CONSTANTS.keystrokeAllowanceMs;
const ALLOWED_BATCH_ACTIONS = BRIDGE_CONSTANTS.allowedBatchActions;
const BATCH_CDP_METHODS = BRIDGE_CONSTANTS.batchCdpMethods;

function chromeWaitMs(action: string, params: Record<string, unknown> = {}): number {
  return callWaitBridge(action, params).chromeWaitMs;
}

function chromeWorkMs(action: string, params: Record<string, unknown> = {}): number {
  return callWaitBridge(action, params).chromeWorkMs;
}

function callBatchHelper(kind: 'typeText' | 'mouse', args: Record<string, unknown>): Record<string, unknown> {
  const out = execFileSync(RUST_BIN, ['call', '--op', 'batch-helper'], {
    input: JSON.stringify({ kind, args }),
    encoding: 'utf8',
  });
  return JSON.parse(out) as Record<string, unknown>;
}

function buildTypeTextBatch(args: Record<string, unknown>): Record<string, unknown> {
  return callBatchHelper('typeText', args);
}

function buildMouseBatch(args: Record<string, unknown>): Record<string, unknown> {
  return callBatchHelper('mouse', args);
}

const TEST_API_KEY = 'test-key-0123456789abcdef01234567';
const backgroundPath = path.join(
  path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..'),
  'Chrome Extension',
  'background.js',
);
const backgroundSource = fs.readFileSync(backgroundPath, 'utf8');

type Listener = (...args: any[]) => unknown;

function eventHook() {
  const listeners: Listener[] = [];
  return {
    addListener(listener: Listener) { listeners.push(listener); },
    removeListener(listener: Listener) {
      const index = listeners.indexOf(listener);
      if (index >= 0) listeners.splice(index, 1);
    },
    async emit(...args: unknown[]) {
      await Promise.all(listeners.map((listener) => listener(...args)));
    },
    clear() { listeners.length = 0; },
    hasListeners() { return listeners.length > 0; },
  };
}

function clone<T>(value: T): T {
  return value === undefined ? value : structuredClone(value);
}

function createWorker(
  sharedStorage: Map<string, unknown>,
  options: {
    debuggerSendCommand?: (target: unknown, method: string, params?: unknown) => Promise<unknown>;
    tabsGet?: (tabId: number) => Promise<Record<string, unknown>>;
    tabsQuery?: (queryInfo: Record<string, unknown>) => Promise<Record<string, unknown>[]>;
    tabsRemove?: (tabIds: number | number[]) => Promise<void>;
    tabsCreate?: (opts: Record<string, unknown>) => Promise<Record<string, unknown>>;
    tabsGroup?: (opts: Record<string, unknown>) => Promise<number>;
    tabGroupsQuery?: (queryInfo: Record<string, unknown>) => Promise<Record<string, unknown>[]>;
    tabsSendMessage?: (tabId: number, message: Record<string, unknown>) => Promise<unknown>;
    windowsCreate?: (opts: Record<string, unknown>) => Promise<Record<string, unknown>>;
    windowsGet?: (windowId: number) => Promise<Record<string, unknown>>;
    windowsGetAll?: (opts: Record<string, unknown>) => Promise<Record<string, unknown>[]>;
    debuggerAttach?: (target: unknown, version: string) => Promise<void>;
    debuggerDetach?: (target: unknown) => Promise<void>;
    localStorage?: Map<string, unknown>;
    alarmState?: Map<string, Record<string, unknown>>;
    now?: () => number;
    storageReadsFailing?: boolean;
    storageGetImpl?: (keys: string | string[]) => Promise<Record<string, unknown> | undefined>;
    storageSetImpl?: (values: Record<string, unknown>) => Promise<void>;
    distinctNativePorts?: boolean;
    nativePostMessageImpl?: (message: Record<string, unknown>, portIndex: number) => void;
    wsSendImpl?: (message: string) => void;
    timers?: { setTimeout: (fn: () => void, ms?: number) => unknown; clearTimeout: (id: unknown) => void };
    math?: Math;
  } = {},
) {
  const nativeMessages: Record<string, unknown>[] = [];
  const nativeOnMessage = eventHook();
  const nativeOnDisconnect = eventHook();
  const nativePorts: Array<{
    onMessage: ReturnType<typeof eventHook>;
    onDisconnect: ReturnType<typeof eventHook>;
    postMessage: (message: Record<string, unknown>) => void;
    messages: Record<string, unknown>[];
  }> = [];
  const debuggerOnEvent = eventHook();
  const debuggerOnDetach = eventHook();
  const tabRemoved = eventHook();
  const alarmEvent = eventHook();
  const alarmState = options.alarmState ?? new Map<string, Record<string, unknown>>();
  const startupEvent = eventHook();
  let queryTabsCalls = 0;
  let removeTabCalls = 0;
  let debuggerSendCalls = 0;
  const chromeTouches: string[] = [];
  let nativeConnects = 0;
  let storageWritesFailing = false;
  const consoleErrors: unknown[][] = [];

  const nativePort = {
    onMessage: nativeOnMessage,
    onDisconnect: nativeOnDisconnect,
    postMessage(message: Record<string, unknown>) {
      if (options.nativePostMessageImpl) options.nativePostMessageImpl(message, nativeConnects - 1);
      nativeMessages.push(clone(message));
    },
  };

  class WebSocketMock {
    static readonly CONNECTING = 0;
    static readonly OPEN = 1;
    static readonly CLOSING = 2;
    static readonly CLOSED = 3;
    static readonly instances: WebSocketMock[] = [];
    readonly url: string;
    readyState = WebSocketMock.CONNECTING;
    sent: string[] = [];
    onopen: (() => void) | null = null;
    onmessage: ((event: { data: string }) => Promise<void> | void) | null = null;
    onclose: (() => void) | null = null;
    onerror: ((error: unknown) => void) | null = null;

    constructor(url: string) {
      this.url = url;
      WebSocketMock.instances.push(this);
    }

    open() {
      this.readyState = WebSocketMock.OPEN;
      this.onopen?.();
    }

    send(message: string) {
      if (options.wsSendImpl) options.wsSendImpl(message);
      this.sent.push(message);
    }

    close() {
      this.readyState = WebSocketMock.CLOSED;
      this.onclose?.();
    }
  }

  const chrome = {
    runtime: {
      id: 'a'.repeat(32),
      lastError: undefined,
      onMessage: eventHook(),
      onStartup: startupEvent,
      // Each connect is a fresh port: the previous port's listeners are gone.
      connectNative: () => {
        const portIndex = nativeConnects;
        nativeConnects += 1;
        if (options.distinctNativePorts) {
          const messages: Record<string, unknown>[] = [];
          const port = {
            onMessage: eventHook(),
            onDisconnect: eventHook(),
            messages,
            postMessage(message: Record<string, unknown>) {
              if (options.nativePostMessageImpl) options.nativePostMessageImpl(message, portIndex);
              messages.push(clone(message));
              nativeMessages.push(clone(message));
            },
          };
          nativePorts.push(port);
          return port;
        }
        nativeOnMessage.clear();
        nativeOnDisconnect.clear();
        return nativePort;
      },
    },
    storage: {
      session: {
        async get(key: string | string[]) {
          if (options.storageReadsFailing) throw new Error('synthetic session storage read failure');
          if (options.storageGetImpl) {
            const override = await options.storageGetImpl(key);
            if (override !== undefined) return clone(override);
          }
          if (Array.isArray(key)) {
            const out: Record<string, unknown> = {};
            for (const k of key) {
              if (sharedStorage.has(k)) out[k] = clone(sharedStorage.get(k));
            }
            return out;
          }
          return sharedStorage.has(key) ? { [key]: clone(sharedStorage.get(key)) } : {};
        },
        async set(values: Record<string, unknown>) {
          if (storageWritesFailing) throw new Error('synthetic session storage failure');
          if (options.storageSetImpl) {
            await options.storageSetImpl(clone(values));
          }
          for (const [key, value] of Object.entries(values)) sharedStorage.set(key, clone(value));
        },
        async remove(key: string) {
          if (storageWritesFailing) throw new Error('synthetic session storage failure');
          sharedStorage.delete(key);
        },
      },
      ...(options.localStorage ? {
        local: {
          async get(key: string) {
            return options.localStorage!.has(key) ? { [key]: clone(options.localStorage!.get(key)) } : {};
          },
          async set(values: Record<string, unknown>) {
            for (const [key, value] of Object.entries(values)) options.localStorage!.set(key, clone(value));
          },
        },
      } : {}),
    },
    alarms: {
      onAlarm: alarmEvent,
      async create(name: string, info: Record<string, unknown>) { alarmState.set(name, clone(info)); },
      async clear(name: string) { return alarmState.delete(name); },
      async get(name: string) { return clone(alarmState.get(name)); },
    },
    tabs: {
      onRemoved: tabRemoved,
      async query(queryInfo: Record<string, unknown> = {}) {
        queryTabsCalls += 1;
        return options.tabsQuery ? options.tabsQuery(queryInfo) : [];
      },
      async get(tabId: number) { return options.tabsGet ? options.tabsGet(tabId) : { id: tabId, windowId: 1, title: '', url: '', active: true }; },
      async sendMessage(tabId: number, message: Record<string, unknown>) {
        return options.tabsSendMessage ? options.tabsSendMessage(tabId, message) : { success: true };
      },
      async group(opts: Record<string, unknown>) {
        chromeTouches.push('tabs.group');
        return options.tabsGroup ? options.tabsGroup(opts) : 1;
      },
      async remove(tabIds: number | number[]) {
        removeTabCalls += 1;
        if (options.tabsRemove) await options.tabsRemove(tabIds);
      },
      async update() { chromeTouches.push('tabs.update'); return {}; },
      async create(opts: Record<string, unknown>) {
        return options.tabsCreate ? options.tabsCreate(opts) : {};
      },
    },
    ...(options.windowsCreate || options.windowsGet || options.windowsGetAll ? {
      windows: {
        async create(opts: Record<string, unknown>) {
          return options.windowsCreate ? options.windowsCreate(opts) : {};
        },
        async get(windowId: number) {
          if (options.windowsGet) return options.windowsGet(windowId);
          return { id: windowId, focused: false, type: 'normal' };
        },
        async getAll(opts: Record<string, unknown> = {}) {
          return options.windowsGetAll ? options.windowsGetAll(opts) : [];
        },
      },
    } : {}),
    tabGroups: {
      onRemoved: eventHook(),
      async query(queryInfo: Record<string, unknown> = {}) {
        return options.tabGroupsQuery ? options.tabGroupsQuery(queryInfo) : [];
      },
      async get() { throw new Error('missing group'); },
      async update() { return {}; },
    },
    debugger: {
      onEvent: debuggerOnEvent,
      onDetach: debuggerOnDetach,
      async attach(target: unknown, version: string) {
        chromeTouches.push('debugger.attach');
        if (options.debuggerAttach) await options.debuggerAttach(target, version);
      },
      async detach(target: unknown) {
        if (options.debuggerDetach) await options.debuggerDetach(target);
      },
      async sendCommand(target: unknown, method: string, params?: unknown) {
        debuggerSendCalls += 1;
        return options.debuggerSendCommand ? options.debuggerSendCommand(target, method, params) : {};
      },
    },
  };

  const HostDate = Date;
  class WorkerDate extends HostDate {
    static override now() { return options.now ? options.now() : HostDate.now(); }
  }
  const context = vm.createContext({
    chrome,
    Date: WorkerDate,
    WebSocket: WebSocketMock,
    TextEncoder,
    URL,
    console: { log() {}, warn() {}, error(...args: unknown[]) { consoleErrors.push(args); } },
    setTimeout: options.timers?.setTimeout ?? setTimeout,
    clearTimeout: options.timers?.clearTimeout ?? clearTimeout,
    queueMicrotask,
    structuredClone,
    ...(options.math ? { Math: options.math } : {}),
  });
  vm.runInContext(backgroundSource, context, { filename: backgroundPath });

  return {
    alarmEvent,
    alarmState,
    context,
    debuggerOnDetach,
    debuggerOnEvent,
    debuggerSendCalls: () => debuggerSendCalls,
    chromeTouches: () => [...chromeTouches],
    consoleErrors,
    nativeConnects: () => nativeConnects,
    nativeMessages,
    nativeOnDisconnect,
    nativeOnMessage,
    nativePort,
    nativePorts,
    queryTabsCalls: () => queryTabsCalls,
    removeTabCalls: () => removeTabCalls,
    setStorageWritesFailing(value: boolean) { storageWritesFailing = value; },
    sockets: WebSocketMock.instances,
    startupEvent,
    tabRemoved,
  };
}

async function flushWorkerTasks(): Promise<void> {
  await new Promise<void>((resolve) => setImmediate(resolve));
  await new Promise<void>((resolve) => setImmediate(resolve));
}

const contentActions = ['clickSelector', 'fillSelector', 'selectOption', 'snapshotElements', 'getPageErrors'];

test('content actions reject invalid tab IDs before touching Chrome', async () => {
  for (const action of contentActions) {
    for (const tabId of [undefined, null, 0, -1, 1.5, '42', true, NaN, Infinity, Number.MAX_SAFE_INTEGER + 1]) {
      let sends = 0;
      const worker = createWorker(new Map(), { tabsSendMessage: async () => { sends += 1; return { success: true }; } });
      await flushWorkerTasks();
      await worker.nativeOnMessage.emit({ id: 150, action, tabId, selector: '#message' });
      const reply = worker.nativeMessages.find(message => message.id === 150);
      assert.match(String(reply?.error), /requires a positive integer tabId/, `${action}/${String(tabId)}`);
      assert.equal(sends, 0);
      assert.deepEqual(worker.chromeTouches(), []);
    }
  }
});

test('a missing DOM batch target rejects the whole batch before its first item', async () => {
  for (const mode of ['sequential', 'parallel']) {
    const worker = createWorker(new Map());
    await flushWorkerTasks();
    await worker.nativeOnMessage.emit({ id: 151, action: 'batch', mode, stopOnError: false, actions: [
      { action: 'queryTabs' }, { action: 'clickSelector', selector: '#message' },
      { action: 'sendCommand', tabId: 42, method: 'Input.insertText', commandParams: { text: 'synthetic' } },
    ] });
    const reply = worker.nativeMessages.find(message => message.id === 151);
    assert.match(String(reply?.error), /requires a positive integer tabId/);
    assert.equal(worker.queryTabsCalls(), 0);
    assert.equal(worker.debuggerSendCalls(), 0);
    assert.deepEqual(worker.chromeTouches(), []);
  }
});

test('content actions require an explicit successful content-script acknowledgement', async () => {
  for (const action of contentActions) {
    const canary = 'synthetic-private-content-error';
    for (const outcome of ['unavailable', undefined, null, {}, { success: 'true', value: canary },
      { success: 1, value: canary }, { success: false, error: canary }]) {
      const worker = createWorker(new Map(), { tabsSendMessage: async (_tabId, message) => {
        if (message.action !== action) return { success: true };
        if (outcome === 'unavailable') throw new Error(canary);
        return outcome;
      } });
      await flushWorkerTasks();
      await worker.nativeOnMessage.emit({ id: 152, action, tabId: 42, selector: '#message' });
      const reply = worker.nativeMessages.find(message => message.id === 152);
      assert.match(String(reply?.error), /Content action .* failed/, `${action}/${JSON.stringify(outcome)}`);
      assert.equal(reply?.result, undefined);
      assert.equal(JSON.stringify(reply).includes(canary), false);
    }
  }
});

test('content actions preserve successful empty and populated acknowledgements', async () => {
  for (const action of contentActions) {
    const acknowledgement = { success: true, elements: [], count: 0, value: 'synthetic' };
    const worker = createWorker(new Map(), { tabsSendMessage: async () => acknowledgement });
    await flushWorkerTasks();
    await worker.nativeOnMessage.emit({ id: 153, action, tabId: 42, selector: '#message' });
    const reply = worker.nativeMessages.find(message => message.id === 153);
    assert.equal(reply?.error, undefined);
    assert.deepEqual(reply?.result, acknowledgement);
  }
});

test('a failed content acknowledgement stops the remaining sequential batch items', async () => {
  const worker = createWorker(new Map(), { tabsSendMessage: async (_tabId, message) =>
    message.action === 'clickSelector' ? { success: false, error: 'synthetic selector failure' } : { success: true },
  });
  await flushWorkerTasks();
  await worker.nativeOnMessage.emit({ id: 154, action: 'batch', mode: 'sequential', actions: [
    { action: 'clickSelector', tabId: 42, selector: '#missing' }, { action: 'queryTabs' },
  ] });
  const reply = worker.nativeMessages.find(message => message.id === 154);
  const result = reply?.result as { success: boolean; results: { success: boolean; error?: string }[] };
  assert.equal(result.success, false);
  assert.equal(result.results.length, 1);
  assert.equal(result.results[0]?.success, false);
  assert.match(String(result.results[0]?.error), /Content action clickSelector failed/);
  assert.equal(worker.queryTabsCalls(), 0);
});

test('optional HUD delivery does not prevent an independent CDP action', async () => {
  const worker = createWorker(new Map(), { tabsSendMessage: async () => { throw new Error('synthetic HUD unavailable'); } });
  await flushWorkerTasks();
  await worker.nativeOnMessage.emit({ id: 155, action: 'ensureDebugger', tabId: 42 });
  const reply = worker.nativeMessages.find(message => message.id === 155);
  assert.equal(reply?.error, undefined);
  assert.deepEqual(reply?.result, { success: true });
  assert.ok(worker.chromeTouches().includes('debugger.attach'));
  await worker.nativeOnMessage.emit({ id: 156, action: 'sendCommand', tabId: 42,
    method: 'Input.insertText', commandParams: { text: 'synthetic' } });
  const inserted = worker.nativeMessages.find(message => message.id === 156);
  assert.equal(inserted?.error, undefined);
  assert.equal(worker.debuggerSendCalls(), 1);
  assert.deepEqual(inserted?.result, {});
});

test('stopOnError false continues after a content failure while retaining aggregate failure', async () => {
  const worker = createWorker(new Map(), { tabsSendMessage: async (_tabId, message) =>
    message.action === 'clickSelector' ? { success: false } : { success: true },
  });
  await flushWorkerTasks();
  await worker.nativeOnMessage.emit({ id: 157, action: 'batch', mode: 'sequential', stopOnError: false, actions: [
    { action: 'clickSelector', tabId: 42, selector: '#missing' }, { action: 'queryTabs' },
  ] });
  const reply = worker.nativeMessages.find(message => message.id === 157);
  const result = reply?.result as { success: boolean; results: { success: boolean; result?: unknown }[] };
  assert.equal(result.success, false);
  assert.equal(result.results.length, 2);
  assert.equal(result.results[0]?.success, false);
  assert.equal(result.results[1]?.success, true);
  assert.deepEqual(result.results[1]?.result, []);
  assert.equal(worker.queryTabsCalls(), 1);
});

test('actual extension worker restores guards across restart and enforces them over native and relay paths', async () => {
  const storage = new Map<string, unknown>();
  const first = createWorker(storage);
  await flushWorkerTasks();
  assert.deepEqual(first.nativeMessages[0], { action: 'getRelayConfig' });

  await first.nativeOnMessage.emit({
    event: 'relayConfig',
    relay: {
      instance: 'default',
      wsPort: 43112,
      apiKey: TEST_API_KEY,
      pid: 1234,
      startedAt: new Date().toISOString(),
    },
  });
  await first.nativeOnMessage.emit({
    id: 1,
    action: 'syntheticSensitiveFailure',
    tabId: 42,
    sensitive: true,
    guardValue: 'synthetic-secret',
    guardTtlSeconds: 300,
  });
  assert.match(String(first.nativeMessages.find((message) => message.id === 1)?.error), /details suppressed/);

  const restarted = createWorker(storage);
  await flushWorkerTasks();
  await restarted.nativeOnMessage.emit({ id: 2, action: 'queryTabs' });
  const nativeBlocked = restarted.nativeMessages.find((message) => message.id === 2);
  assert.match(String(nativeBlocked?.error), /protected secret tab/);
  assert.equal(restarted.queryTabsCalls(), 0);

  await restarted.nativeOnDisconnect.emit();
  await flushWorkerTasks();
  assert.equal(restarted.sockets.length, 1);
  const socket = restarted.sockets[0];
  const relayUrl = new URL(socket.url);
  assert.equal(relayUrl.hostname, '127.0.0.1');
  assert.equal(relayUrl.port, '43112');
  assert.equal(relayUrl.searchParams.get('key'), TEST_API_KEY);
  socket.open();

  await socket.onmessage?.({ data: JSON.stringify({ id: 3, action: 'queryTabs' }) });
  const relayBlocked = socket.sent.map((message) => JSON.parse(message)).find((message) => message.id === 3);
  assert.match(String(relayBlocked?.error), /protected secret tab/);
  assert.equal(restarted.queryTabsCalls(), 0);

  const sentBeforeEvent = socket.sent.length;
  await restarted.debuggerOnEvent.emit({ tabId: 42 }, 'Runtime.consoleAPICalled', { value: 'synthetic-secret' });
  assert.equal(socket.sent.length, sentBeforeEvent);

  await restarted.alarmEvent.emit({ name: 'protected-tab:42' });
  await socket.onmessage?.({ data: JSON.stringify({ id: 4, action: 'queryTabs' }) });
  const stillBlocked = socket.sent.map((message) => JSON.parse(message)).find((message) => message.id === 4);
  assert.match(String(stillBlocked?.error), /protected secret tab/);
  assert.equal(restarted.queryTabsCalls(), 0);

  const guardStorage = storage.get('chromeControllerProtectedTabGuards') as Record<string, number>;
  guardStorage['42'] = Date.now() - 1;
  storage.set('chromeControllerProtectedTabGuards', guardStorage);
  const expired = createWorker(storage);
  await flushWorkerTasks();
  await expired.nativeOnMessage.emit({ id: 5, action: 'queryTabs' });
  assert.deepEqual(expired.nativeMessages.find((message) => message.id === 5)?.result, []);
  assert.equal(expired.queryTabsCalls(), 1);
});

test('guard is durable before an in-flight sensitive page action can outlive its worker', async () => {
  const storage = new Map<string, unknown>();
  const command = Promise.withResolvers<unknown>();
  const first = createWorker(storage, { debuggerSendCommand: () => command.promise });
  await flushWorkerTasks();

  const inFlight = first.nativeOnMessage.emit({
    id: 10,
    action: 'evaluateOnPage',
    tabId: 77,
    expression: 'document.body.textContent',
    returnByValue: true,
    sensitive: true,
    guardTtlSeconds: 300,
  });
  await flushWorkerTasks();
  assert.equal(first.debuggerSendCalls(), 1);

  const restarted = createWorker(storage);
  await flushWorkerTasks();
  await restarted.nativeOnMessage.emit({ id: 11, action: 'queryTabs' });
  assert.match(
    String(restarted.nativeMessages.find((message) => message.id === 11)?.error),
    /protected secret tab/,
  );
  assert.equal(restarted.queryTabsCalls(), 0);

  command.resolve({ result: { value: 'synthetic-secret' } });
  await inFlight;
});

test('short post-completion TTL cannot expire while a sensitive action is still in flight', async () => {
  const storage = new Map<string, unknown>();
  const command = Promise.withResolvers<unknown>();
  let now = 1_000_000;
  const clock = () => now;
  const first = createWorker(storage, { debuggerSendCommand: () => command.promise, now: clock });
  await flushWorkerTasks();

  const inFlight = first.nativeOnMessage.emit({
    id: 15,
    action: 'evaluateOnPage',
    tabId: 78,
    expression: 'document.body.textContent',
    sensitive: true,
    guardTtlSeconds: 1,
  });
  await flushWorkerTasks();
  now += 1_100;

  const restarted = createWorker(storage, { now: clock });
  await flushWorkerTasks();
  await restarted.nativeOnMessage.emit({ id: 16, action: 'queryTabs' });
  assert.match(
    String(restarted.nativeMessages.find((message) => message.id === 16)?.error),
    /protected secret tab/,
  );
  assert.equal(restarted.queryTabsCalls(), 0);

  command.resolve({ result: { value: 'synthetic-secret' } });
  await inFlight;
  const persisted = storage.get('chromeControllerProtectedTabGuards') as Record<string, number>;
  assert.equal(persisted['78'], now + 1_000);
});

test('recovery close remains available while another sensitive action is in flight', async () => {
  const storage = new Map<string, unknown>();
  const command = Promise.withResolvers<unknown>();
  const worker = createWorker(storage, { debuggerSendCommand: () => command.promise });
  await flushWorkerTasks();
  const inFlight = worker.nativeOnMessage.emit({
    id: 17,
    action: 'evaluateOnPage',
    tabId: 79,
    expression: 'document.body.textContent',
    sensitive: true,
    guardTtlSeconds: 300,
  });
  await flushWorkerTasks();

  await worker.nativeOnMessage.emit({
    id: 18,
    action: 'removeTab',
    tabId: 79,
    sensitive: true,
    reason: 'guardedExtractionFailure',
  });
  assert.equal(worker.removeTabCalls(), 1);
  assert.deepEqual(worker.nativeMessages.find((message) => message.id === 18)?.result, { success: true });

  command.resolve({ result: { value: 'synthetic-secret' } });
  await inFlight;
});

test('renewal never shortens a guard and a stale alarm cannot clear it', async () => {
  const storage = new Map<string, unknown>();
  const worker = createWorker(storage);
  await flushWorkerTasks();

  await worker.nativeOnMessage.emit({
    id: 20,
    action: 'syntheticSensitiveFailure',
    tabId: 42,
    sensitive: true,
    guardTtlSeconds: 300,
  });
  const firstExpiry = Number(worker.alarmState.get('protected-tab:42')?.when);

  await worker.nativeOnMessage.emit({
    id: 21,
    action: 'syntheticSensitiveFailure',
    tabId: 42,
    sensitive: true,
    guardTtlSeconds: 1,
  });
  const renewedExpiry = Number(worker.alarmState.get('protected-tab:42')?.when);
  assert.equal(renewedExpiry, firstExpiry);

  await worker.alarmEvent.emit({ name: 'protected-tab:42' });
  assert.equal(Number(worker.alarmState.get('protected-tab:42')?.when), firstExpiry);
  await worker.nativeOnMessage.emit({ id: 22, action: 'queryTabs' });
  assert.match(String(worker.nativeMessages.find((message) => message.id === 22)?.error), /protected secret tab/);
  assert.equal(worker.queryTabsCalls(), 0);
});

test('a sensitive action fails closed before page access when guard persistence fails', async () => {
  const storage = new Map<string, unknown>();
  const worker = createWorker(storage);
  await flushWorkerTasks();
  worker.setStorageWritesFailing(true);

  await worker.nativeOnMessage.emit({
    id: 30,
    action: 'evaluateOnPage',
    tabId: 42,
    expression: 'document.body.textContent',
    sensitive: true,
    guardTtlSeconds: 300,
  });
  assert.match(String(worker.nativeMessages.find((message) => message.id === 30)?.error), /details suppressed/);
  assert.equal(worker.debuggerSendCalls(), 0);
});

test('worker startup fails closed when protected state cannot be restored', async () => {
  const worker = createWorker(new Map<string, unknown>(), { storageReadsFailing: true });
  await flushWorkerTasks();
  await worker.nativeOnMessage.emit({ id: 35, action: 'queryTabs' });
  assert.match(
    String(worker.nativeMessages.find((message) => message.id === 35)?.error),
    /protected-tab state is unavailable/,
  );
  assert.equal(worker.queryTabsCalls(), 0);
});

test('relay revocation closes the old transport and ignores its queued messages', async () => {
  const storage = new Map<string, unknown>();
  const worker = createWorker(storage);
  await flushWorkerTasks();
  await worker.nativeOnMessage.emit({
    event: 'relayConfig',
    relay: {
      instance: 'default',
      wsPort: 43112,
      apiKey: TEST_API_KEY,
      pid: 1234,
      startedAt: new Date().toISOString(),
    },
  });
  await worker.nativeOnDisconnect.emit();
  await flushWorkerTasks();
  const oldSocket = worker.sockets[0];
  oldSocket.open();
  const queuedHandler = oldSocket.onmessage;

  // Reconnect native port so the revocation arrives from a live host port.
  await worker.alarmEvent.emit({ name: 'reconnect' });
  await worker.nativeOnMessage.emit({ event: 'relayConfigUnavailable' });
  assert.equal(oldSocket.readyState, 3);
  assert.equal(oldSocket.onmessage, null);
  await queuedHandler?.({ data: JSON.stringify({ id: 40, action: 'queryTabs' }) });
  assert.equal(worker.queryTabsCalls(), 0);

  await worker.nativeOnDisconnect.emit();
  await flushWorkerTasks();
  assert.equal(worker.sockets.length, 1, 'revoked relay unexpectedly reconnected');
});

test('relay rotation invalidates the old transport before connecting with the new key', async () => {
  const storage = new Map<string, unknown>();
  const worker = createWorker(storage);
  await flushWorkerTasks();
  await worker.nativeOnMessage.emit({
    event: 'relayConfig',
    relay: { instance: 'default', wsPort: 43112, apiKey: TEST_API_KEY, pid: 1, startedAt: new Date().toISOString() },
  });
  await worker.nativeOnDisconnect.emit();
  await flushWorkerTasks();
  const oldSocket = worker.sockets[0];
  oldSocket.open();

  const rotatedKey = 'rotated-key-0123456789abcdef012345';
  // Reconnect native port so the rotated config arrives from a live host port.
  await worker.alarmEvent.emit({ name: 'reconnect' });
  await worker.nativeOnMessage.emit({
    event: 'relayConfig',
    relay: { instance: 'default', wsPort: 43113, apiKey: rotatedKey, pid: 2, startedAt: new Date().toISOString() },
  });
  assert.equal(oldSocket.readyState, 3);
  await worker.nativeOnDisconnect.emit();
  await flushWorkerTasks();
  assert.equal(worker.sockets.length, 2);
  const rotatedUrl = new URL(worker.sockets[1].url);
  assert.equal(rotatedUrl.port, '43113');
  assert.equal(rotatedUrl.searchParams.get('key'), rotatedKey);
});

// ── Working time of long actions vs. the shared timeout budget ─────────────
//
// chrome-wait.ts mirrors the extension's defaults and loops to size the host's
// wait. These run the real worker on a virtual clock, with Chrome's latency set
// to the most the budget allows, to hold the two together: if the extension's
// loops or defaults change, the budget must change with them.

/**
 * A virtual clock for the worker's setTimeout. Time jumps to the next due timer
 * only after every promise chain started so far has settled, so `run` measures
 * exactly the worker's own sleeps plus the injected Chrome latencies.
 */
function virtualClock() {
  let now = 0;
  let nextId = 0;
  const due = new Map<number, { at: number; fn: () => void }>();
  const setTimer = (fn: () => void, ms?: number) => {
    nextId += 1;
    // Browsers run a NaN or negative delay at once.
    due.set(nextId, { at: now + Math.max(0, Number(ms) || 0), fn });
    return nextId;
  };
  return {
    setTimeout: setTimer,
    clearTimeout(id: unknown) { due.delete(id as number); },
    /** A Chrome call that answers `value` after `ms` of virtual time. */
    latency<T>(ms: number, value: T): Promise<T> {
      return new Promise((resolve) => setTimer(() => resolve(value), ms));
    },
    async run(action: Promise<unknown>): Promise<number> {
      let settled = false;
      void action.then(() => { settled = true; }, () => { settled = true; });
      const start = now;
      for (;;) {
        await flushWorkerTasks();
        if (settled) return now - start;
        let nextKey = 0;
        let next: { at: number; fn: () => void } | undefined;
        for (const [key, timer] of due) {
          if (!next || timer.at < next.at) { next = timer; nextKey = key; }
        }
        if (!next) throw new Error('the worker went idle without answering');
        due.delete(nextKey);
        now = next.at;
        next.fn();
      }
    },
  };
}

async function timeNativeAction(
  clock: ReturnType<typeof virtualClock>,
  worker: ReturnType<typeof createWorker>,
  request: Record<string, unknown>,
): Promise<{ elapsed: number; response: Record<string, any> | undefined }> {
  await flushWorkerTasks();
  const elapsed = await clock.run(worker.nativeOnMessage.emit(request));
  return { elapsed, response: worker.nativeMessages.find((message) => message.id === request.id) };
}

test('captureVideo at the slowest frame the budget allows finishes within its budgeted work', async () => {
  for (const params of [{}, { fps: 10, duration: 3 }, { fps: 30, duration: 2 }]) {
    const clock = virtualClock();
    const worker = createWorker(new Map(), {
      timers: clock,
      debuggerSendCommand: (_target, method) => method === 'Page.captureScreenshot'
        ? clock.latency(FRAME_CAPTURE_ALLOWANCE_MS, { data: 'frame' })
        : Promise.resolve({}),
    });
    const request = { id: 1, action: 'captureVideo', tabId: 42, ...params };
    const { elapsed, response } = await timeNativeAction(clock, worker, request);
    const work = chromeWorkMs('captureVideo', request);
    const label = JSON.stringify(params);
    assert.equal(response?.error, undefined, label);
    assert.ok(response?.result.count > 0, `${label}: frames were captured`);
    assert.equal(response?.result.frames.filter((frame: { error?: string }) => frame.error).length, 0, label);
    assert.ok(elapsed <= work, `${label}: took ${elapsed}ms, budgeted ${work}ms`);
    // Tight, not vacuous: only the interval after the last frame goes unspent.
    const intervalMs = Math.round(1000 / response?.result.fps);
    assert.equal(elapsed, work - intervalMs, `${label}: worst case realized`);
  }
});

test('getConsoleLogs answers only after its whole window, so the window alone can never be the wait', async () => {
  for (const params of [{}, { timeoutMs: 3000 }]) {
    const attachLatencyMs = 1000;
    const clock = virtualClock();
    const worker = createWorker(new Map(), {
      timers: clock,
      debuggerSendCommand: (_target, method) => method === 'Runtime.enable'
        ? clock.latency(attachLatencyMs, {})
        : Promise.resolve({}),
    });
    const request = { id: 1, action: 'getConsoleLogs', tabId: 42, ...params };
    const { elapsed, response } = await timeNativeAction(clock, worker, request);
    const label = JSON.stringify(params);
    assert.deepEqual(response?.result, { logs: [], count: 0 }, label);
    assert.equal(elapsed, chromeWorkMs('getConsoleLogs', request) + attachLatencyMs, `${label}: window plus setup`);
    // What the host used to wait: the window itself, which always loses.
    assert.ok(elapsed > Number(params.timeoutMs ?? 2000), label);
    assert.ok(elapsed < chromeWaitMs('getConsoleLogs', request), `${label}: the host now outwaits it`);
  }
});

test('animated typing at the slowest keystroke the budget allows finishes within its budgeted work', async () => {
  // Every key a pause key, and Math.random at its maximum: the extension's worst case.
  const text = ',.!?;: '.repeat(6);
  for (const typingDelayMs of [undefined, 12, 50, 240]) {
    const clock = virtualClock();
    const math = Object.create(Math) as Math;
    math.random = () => 1 - Number.EPSILON;
    const halfKeystroke = KEYSTROKE_ALLOWANCE_MS / 2;
    const worker = createWorker(new Map(), {
      timers: clock,
      math,
      debuggerSendCommand: (_target, method) => method === 'Input.insertText'
        ? clock.latency(halfKeystroke, {})
        : Promise.resolve({}),
      tabsSendMessage: (_tabId, message) => message.action === 'visualizeAction'
        ? clock.latency(halfKeystroke, {})
        : Promise.resolve({}),
    });
    const request = {
      id: 1,
      action: 'sendCommand',
      tabId: 42,
      method: 'Input.insertText',
      commandParams: { text, animateTyping: true, typingDelayMs, sound: false },
    };
    const { elapsed, response } = await timeNativeAction(clock, worker, request);
    const work = chromeWorkMs('sendCommand', request);
    const label = `typingDelayMs ${String(typingDelayMs)}`;
    assert.equal(response?.error, undefined, label);
    assert.equal(elapsed, work, `${label}: took ${elapsed}ms, budgeted ${work}ms`);
  }
});

test('a batch of long actions finishes within its budgeted work in either mode', async () => {
  for (const mode of ['sequential', 'parallel']) {
    const clock = virtualClock();
    const worker = createWorker(new Map(), {
      timers: clock,
      debuggerSendCommand: (_target, method) => method === 'Page.captureScreenshot'
        ? clock.latency(FRAME_CAPTURE_ALLOWANCE_MS, { data: 'frame' })
        : Promise.resolve({}),
    });
    const request = {
      id: 1,
      action: 'batch',
      mode,
      actions: [
        { action: 'captureVideo', tabId: 42 },
        { action: 'getConsoleLogs', tabId: 42, timeoutMs: 3000 },
      ],
    };
    const { elapsed, response } = await timeNativeAction(clock, worker, request);
    assert.equal(response?.result.success, true, mode);
    const work = chromeWorkMs('batch', request);
    assert.ok(elapsed <= work, `${mode}: took ${elapsed}ms, budgeted ${work}ms`);
    assert.ok(elapsed < DEFAULT_CHROME_WAIT_MS + work, mode);
  }
});

test('a batch of 40 ordinary actions at measured latency fits its per-item allowance', async () => {
  // ~450 ms per ordinary action was measured on a live Chrome, so 40 of them
  // take 18 s: more than one ordinary 15 s round trip.
  const measuredActionMs = 450;
  const clock = virtualClock();
  const worker = createWorker(new Map(), {
    timers: clock,
    debuggerSendCommand: () => clock.latency(measuredActionMs, { data: 'png' }),
  });
  const request = {
    id: 1,
    action: 'batch',
    mode: 'sequential',
    actions: Array.from({ length: 40 }, () => ({ action: 'captureScreenshot', tabId: 42 })),
  };
  const { elapsed, response } = await timeNativeAction(clock, worker, request);
  assert.equal(response?.result.success, true);
  assert.equal(elapsed, 40 * measuredActionMs);
  assert.ok(elapsed > DEFAULT_CHROME_WAIT_MS, 'the ordinary wait alone would not cover it');
  assert.ok(elapsed < chromeWaitMs('batch', request), `took ${elapsed}ms, host waits ${chromeWaitMs('batch', request)}ms`);
});

// ── CDP input commands inside batches ──────────────────────────────────────
//
// chrome_type_text and chrome_mouse (MCP and pi) send their CDP input as
// `sendCommand` items of a batch. The batch allowlist must admit exactly those
// input methods and nothing else of raw CDP.

async function runNativeBatch(batch: Record<string, unknown>) {
  const cdpCalls: { method: string; params: any }[] = [];
  const worker = createWorker(new Map(), {
    debuggerSendCommand: async (_target, method, params) => { cdpCalls.push({ method, params }); return {}; },
  });
  await flushWorkerTasks();
  await worker.nativeOnMessage.emit({ id: 1, action: 'batch', ...batch });
  const response = worker.nativeMessages.find((message) => message.id === 1) as Record<string, any>;
  return { response, cdpCalls, debuggerSendCalls: worker.debuggerSendCalls, chromeTouches: worker.chromeTouches };
}

/** Captures the payload a pi tool sends to the relay. */
async function piPayload(tool: string, params: Record<string, unknown>): Promise<Record<string, unknown>> {
  const tools: Record<string, { execute: (...args: unknown[]) => Promise<unknown> }> = {};
  chromeControllerPiExtension({ registerTool: (t: { name: string; execute: (...args: unknown[]) => Promise<unknown> }) => { tools[t.name] = t; } } as never);
  const saved = {
    url: process.env.CHROME_CONTROLLER_URL,
    key: process.env.CHROME_CONTROLLER_API_KEY,
    inst: process.env.CHROME_CONTROLLER_INSTANCE,
  };
  let sent: Record<string, unknown> | undefined;
  const server = http.createServer((req, res) => {
    const chunks: Buffer[] = [];
    req.on('data', (c: Buffer) => chunks.push(c));
    req.on('end', () => {
      sent = JSON.parse(Buffer.concat(chunks).toString('utf8')) as Record<string, unknown>;
      res.writeHead(200, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify({ success: true, result: {} }));
    });
  });
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
  const addr = server.address() as { port: number };
  process.env.CHROME_CONTROLLER_URL = `http://127.0.0.1:${addr.port}`;
  process.env.CHROME_CONTROLLER_API_KEY = TEST_API_KEY;
  process.env.CHROME_CONTROLLER_INSTANCE = `ext-bg-test-${process.pid}`;
  try {
    await tools[tool].execute('call_1', params, undefined);
  } finally {
    await new Promise<void>((resolve) => server.close(() => resolve()));
    if (saved.url === undefined) delete process.env.CHROME_CONTROLLER_URL; else process.env.CHROME_CONTROLLER_URL = saved.url;
    if (saved.key === undefined) delete process.env.CHROME_CONTROLLER_API_KEY; else process.env.CHROME_CONTROLLER_API_KEY = saved.key;
    if (saved.inst === undefined) delete process.env.CHROME_CONTROLLER_INSTANCE; else process.env.CHROME_CONTROLLER_INSTANCE = saved.inst;
  }
  assert.ok(sent, `${tool} sent nothing`);
  return sent;
}

test('chrome_type_text batches run in the real worker and reach CDP', async () => {
  const payloads = {
    'mcp': buildTypeTextBatch({ tabId: 42, text: 'hi', instant: true }),
    'pi': await piPayload('chrome_type_text', { tabId: 42, text: 'hi', instant: true }),
  };
  for (const [client, batch] of Object.entries(payloads)) {
    const { response, cdpCalls } = await runNativeBatch(batch);
    assert.equal(response?.error, undefined, `${client}: ${String(response?.error)}`);
    assert.equal(response?.result.success, true, `${client}: ${JSON.stringify(response?.result)}`);
    assert.deepEqual(cdpCalls.filter((call) => call.method === 'Input.insertText').map((call) => call.params.text), ['hi'], client);
  }
});

test('chrome_type_text animated typing inside a batch types every character', async () => {
  const { response, cdpCalls } = await runNativeBatch(buildTypeTextBatch({ tabId: 42, text: 'ok', typingDelayMs: 12, sound: false }));
  assert.equal(response?.result.success, true, JSON.stringify(response?.result));
  assert.deepEqual(cdpCalls.filter((call) => call.method === 'Input.insertText').map((call) => call.params.text), ['o', 'k']);
});

test('chrome_mouse batches run in the real worker for every mouse type', async () => {
  const expected: Record<string, string[]> = {
    click: ['mouseMoved', 'mousePressed', 'mouseReleased'],
    move: ['mouseMoved'],
    press: ['mousePressed'],
    release: ['mouseReleased'],
  };
  for (const [type, events] of Object.entries(expected)) {
    const payloads = {
      mcp: buildMouseBatch({ tabId: 42, action: type, x: 10, y: 20 }),
      pi: await piPayload('chrome_mouse', { tabId: 42, type, x: 10, y: 20 }),
    };
    for (const [client, batch] of Object.entries(payloads)) {
      const { response, cdpCalls } = await runNativeBatch(batch);
      const label = `${client} ${type}`;
      assert.equal(response?.result?.success, true, `${label}: ${JSON.stringify(response)}`);
      assert.deepEqual(
        cdpCalls.filter((call) => call.method === 'Input.dispatchMouseEvent').map((call) => call.params.type),
        events,
        label,
      );
    }
  }
});

/** Raw CDP a batch must refuse: other domains, the other Input methods, and
 *  anything that only resembles an admitted method. */
const REFUSED_BATCH_METHODS: unknown[] = [
  'Runtime.evaluate',
  'Page.navigate',
  'Network.getAllCookies',
  undefined,
  // Siblings of the admitted methods: key events, drag data (which can carry
  // file paths), and switching input off are all outside what the tools need.
  'Input.dispatchKeyEvent',
  'Input.dispatchDragEvent',
  'Input.setIgnoreInputEvents',
  'Input.dispatchTouchEvent',
  ['Input.insertText'],
  'input.insertText',
  'Input.insertText ',
  7,
  { toString: 'Input.insertText' },
];

test('a batch still refuses raw CDP beyond the input methods, before touching Chrome', async () => {
  for (const mode of ['sequential', 'parallel']) {
    for (const method of REFUSED_BATCH_METHODS) {
      const { response, debuggerSendCalls, chromeTouches } = await runNativeBatch({
        mode,
        actions: [{ action: 'ensureDebugger', tabId: 42 }, { action: 'sendCommand', tabId: 42, method }],
      });
      const label = `${mode} ${JSON.stringify(method)}`;
      assert.match(String(response?.error), /Batch item 1 sends CDP method .* which batches do not allow/, label);
      assert.equal(debuggerSendCalls(), 0, `${label}: no CDP command ran`);
      assert.deepEqual(chromeTouches(), [], `${label}: the debugger was not attached, nor the tab grouped`);
    }
  }
});

test('the MCP input batches carry exactly what the tools were asked for', () => {
  const mouse = (args: Record<string, unknown>) => buildMouseBatch({ tabId: 42, x: 10, y: 20, ...args }).actions as any[];
  const click = mouse({ action: 'click' });
  assert.deepEqual(click[0], { action: 'ensureDebugger', tabId: 42 });
  assert.deepEqual(click.slice(1).map((item) => item.commandParams), [
    { type: 'mouseMoved', x: 10, y: 20, button: 'none' },
    { type: 'mousePressed', x: 10, y: 20, button: 'left', clickCount: 1 },
    { type: 'mouseReleased', x: 10, y: 20, button: 'left', clickCount: 1 },
  ]);
  assert.ok(click.slice(1).every((item) => item.action === 'sendCommand' && item.tabId === 42 && item.method === 'Input.dispatchMouseEvent'));
  assert.deepEqual(mouse({ type: 'press', button: 'right', clickCount: 2 })[1].commandParams, { type: 'mousePressed', x: 10, y: 20, button: 'right', clickCount: 2 });
  assert.deepEqual(mouse({ type: 'move' })[1].commandParams, { type: 'mouseMoved', x: 10, y: 20, button: 'none' });
  // Matching `type` and `action` is accepted; conflicting or missing values fail closed.
  assert.equal(mouse({ type: 'release', action: 'release' }).length, 2);
  assert.throws(() => mouse({ type: 'release', action: 'click' }), /Conflicting mouse type/);
  assert.throws(() => mouse({}), /Mouse action\/type is required/);

  const typed = (args: Record<string, unknown>) => (buildTypeTextBatch({ tabId: 42, text: 'hi', ...args }).actions as any[])[1];
  assert.deepEqual(typed({}), {
    action: 'sendCommand',
    tabId: 42,
    method: 'Input.insertText',
    commandParams: { text: 'hi', animateTyping: true, typingDelayMs: 50, sound: true },
  });
  assert.deepEqual(typed({ instant: true, typingDelayMs: 20, sound: false }).commandParams, { text: 'hi', animateTyping: false, typingDelayMs: 20, sound: false });
  assert.equal(buildTypeTextBatch({ tabId: 42, text: 'hi' }).mode, 'sequential');
});

test('the extension and the relay admit the same CDP methods in batches', () => {
  const declared = backgroundSource.match(/const BATCH_CDP_METHODS = new Set\((\[[^\]]*\])\);/);
  assert.ok(declared, 'BATCH_CDP_METHODS is declared in background.js');
  const extensionMethods = JSON.parse(declared[1].replace(/'/g, '"')) as string[];
  assert.deepEqual([...extensionMethods].sort(), [...BATCH_CDP_METHODS].sort());
});

// ── Batch allowlist and payload contract ───────────────────────────────────

/** The batch allowlist as the running worker holds it. */
function extensionBatchActions(): string[] {
  const worker = createWorker(new Map());
  return Array.from(vm.runInContext('ALLOWED_BATCH_ACTIONS', worker.context) as Iterable<string>);
}

async function runNative(message: Record<string, unknown>) {
  const worker = createWorker(new Map());
  await flushWorkerTasks();
  await worker.nativeOnMessage.emit({ id: 1, ...message });
  const response = worker.nativeMessages.find((m) => m.id === 1) as Record<string, any>;
  return { response, queryTabsCalls: worker.queryTabsCalls };
}

/** The worker's answer to one native batch. */
async function nativeBatchResponse(batch: Record<string, unknown>) {
  return (await runNativeBatch(batch)).response;
}

test('the extension and the relay admit the same batch actions', () => {
  // No intended differences: an action one side admits and the other refuses
  // makes a batch's fate depend on the transport it took.
  assert.deepEqual(extensionBatchActions().sort(), [...ALLOWED_BATCH_ACTIONS].sort());
});

test('actions kept out of batches stay out, and the gate refuses them', async () => {
  // Each has a handler in the worker, so only the allowlist keeps it out.
  for (const action of ['batch', 'createWindow', 'screenshot']) {
    assert.ok(!extensionBatchActions().includes(action), action);
    const response = await nativeBatchResponse({ actions: [{ action: 'queryTabs' }, { action, tabId: 42, actions: [] }] });
    assert.match(String(response?.error), /Batch item 1 (specifies disallowed action|cannot be a nested batch)/, action);
  }
});

test('every batch-allowlisted action has a handler in the real worker', async () => {
  const actions = extensionBatchActions();
  assert.ok(actions.length > 0);
  for (const action of actions) {
    // Short timings keep getConsoleLogs and captureVideo from waiting, and
    // sendCommand needs a method batches admit.
    const response = await nativeBatchResponse({
      mode: 'sequential',
      actions: [{ action, tabId: 42, timeoutMs: 1, fps: 1, duration: 1, method: 'Input.dispatchMouseEvent', commandParams: { type: 'mouseMoved', x: 1, y: 1 } }],
    });
    assert.equal(response?.error, undefined, `${action}: ${String(response?.error)}`);
    const [item] = response.result.results;
    assert.equal(item.action, action);
    assert.doesNotMatch(String(item.error ?? ''), /Unknown action/, action);
  }
});

test('an unhandled action name is refused by the batch gate, not reported as unknown', async () => {
  for (const action of ['clickElement', 'typeText', 'navigate', 'click', 'type']) {
    const response = await nativeBatchResponse({ actions: [{ action, tabId: 42 }] });
    assert.match(String(response?.error), new RegExp(`disallowed action "${action}"`), action);
  }
});

test('overlay actions work as batch items', async () => {
  const response = await nativeBatchResponse({
    mode: 'sequential',
    actions: [{ action: 'setOverlayHidden', hidden: true }, { action: 'getOverlayState' }],
  });
  assert.equal(response?.result?.success, true, JSON.stringify(response));
  assert.equal(response.result.results[1].result.overlayHidden, true);
});

test('a native batch honours mode and stopOnError', async () => {
  // visualizeAction without a tabId fails in the worker.
  const items = [{ action: 'visualizeAction' }, { action: 'queryTabs' }];
  const stopped = await nativeBatchResponse({ mode: 'sequential', commands: items });
  assert.equal(stopped.result.mode, 'sequential');
  assert.deepEqual(stopped.result.results.map((r: { success: boolean }) => r.success), [false]);
  const continued = await nativeBatchResponse({ mode: 'sequential', stopOnError: false, commands: items });
  assert.deepEqual(continued.result.results.map((r: { success: boolean }) => r.success), [false, true]);
  const parallel = await nativeBatchResponse({ commands: items });
  assert.equal(parallel.result.mode, 'parallel');
  assert.deepEqual(parallel.result.results.map((r: { success: boolean }) => r.success), [false, true]);
});

test('a native batch takes its items from exactly one array under actions or commands', async () => {
  for (const key of ['actions', 'commands']) {
    const response = await nativeBatchResponse({ [key]: [{ action: 'queryTabs' }] });
    assert.equal(response?.result?.success, true, `${key}: ${JSON.stringify(response)}`);
  }
  for (const actions of [false, 0, '', null]) {
    const withCommands = await nativeBatchResponse({ actions, commands: [{ action: 'queryTabs' }] });
    assert.match(String(withCommands?.error), /either actions or commands/, JSON.stringify(actions));
    const alone = await nativeBatchResponse({ actions });
    assert.match(String(alone?.error), /actions array/, JSON.stringify(actions));
  }
  const both = await nativeBatchResponse({ actions: [{ action: 'queryTabs' }], commands: [{ action: 'queryTabs' }] });
  assert.match(String(both?.error), /either actions or commands/);
  assert.match(String((await nativeBatchResponse({}))?.error), /actions array/);
});

test('the worker decides what is a batch the same way the relay does', async () => {
  // No action plus an item list is a batch, as on the relay.
  for (const key of ['actions', 'commands']) {
    const { response, queryTabsCalls } = await runNative({ [key]: [{ action: 'queryTabs' }] });
    assert.equal(response?.result?.success, true, `${key}: ${JSON.stringify(response)}`);
    assert.equal(queryTabsCalls(), 1, key);
  }
  // Any other action carrying an item list is refused before it runs.
  for (const key of ['actions', 'commands']) {
    const { response, queryTabsCalls } = await runNative({ action: 'queryTabs', [key]: [{ action: 'queryTabs' }] });
    assert.match(String(response?.error), /Only a batch can carry/, key);
    assert.equal(queryTabsCalls(), 0, key);
  }
  const nested = await nativeBatchResponse({ actions: [{ action: 'queryTabs', commands: [{ action: 'queryTabs' }] }] });
  assert.match(String(nested.result.results[0].error), /Only a batch can carry/);
});

test('pi chrome_batch runs in the real worker', async () => {
  const body = await piPayload('chrome_batch', { mode: 'sequential', actions: [{ action: 'queryTabs' }] });
  // The worker in users' browsers predates the rule above and runs a body as a
  // batch only when it names action "batch".
  assert.equal(body.action, 'batch');
  const { response, queryTabsCalls } = await runNative(body);
  assert.equal(response?.result?.success, true, JSON.stringify(response));
  assert.equal(queryTabsCalls(), 1);
});

// A CDP stub that records every command and holds any command whose expression
// (or input event type) was passed to hold(), so a guard can land while it waits.
function cdpRecorder() {
  const calls: { method: string; params: Record<string, unknown> }[] = [];
  const held = new Map<string, PromiseWithResolvers<unknown>>();
  return {
    calls,
    hold(expression: string) {
      const gate = Promise.withResolvers<unknown>();
      held.set(expression, gate);
      return gate;
    },
    send(_target: unknown, method: string, params?: unknown) {
      const commandParams = (params ?? {}) as Record<string, unknown>;
      calls.push({ method, params: commandParams });
      const gate = held.get(String(commandParams.expression ?? commandParams.type));
      if (gate) return gate.promise;
      return Promise.resolve({ result: { value: `page:${String(commandParams.expression ?? method)}` } });
    },
    evaluated() {
      return calls.filter((call) => call.method === 'Runtime.evaluate').map((call) => call.params.expression);
    },
    screenshots() {
      return calls.filter((call) => call.method === 'Page.captureScreenshot').length;
    },
  };
}

// Both transports live at once: the native host drops, the worker falls back to
// the relay, and the reconnect alarm fires while that socket is still connecting,
// so the native port comes back too.
async function openRelayBesideNative(worker: ReturnType<typeof createWorker>) {
  await worker.nativeOnMessage.emit({
    event: 'relayConfig',
    relay: { instance: 'default', wsPort: 43112, apiKey: TEST_API_KEY, pid: 1, startedAt: new Date().toISOString() },
  });
  await worker.nativeOnDisconnect.emit();
  await flushWorkerTasks();
  const socket = worker.sockets.at(-1)!;
  await worker.alarmEvent.emit({ name: 'reconnect' });
  assert.equal(worker.nativeConnects(), 2);
  socket.open();
  return socket;
}

function relayReply(socket: ReturnType<typeof createWorker>['sockets'][number], id: number) {
  return socket.sent.map((message) => JSON.parse(message)).find((message) => message.id === id);
}

// Park on a slow read, then read the tab once a guarded extraction has made it
// protected. Natively this reaches the worker whole after the host's request
// timeout has dropped it; the relay splits batches into items, and forwards one
// whole only when `actions` is falsy and `commands` carries the list.
const raceBatch = [
  { action: 'ensureDebugger', tabId: 42 },
  { action: 'evaluateOnPage', tabId: 42, expression: 'slow-read' },
  { action: 'evaluateOnPage', tabId: 42, expression: 'document.body.innerText' },
  { action: 'captureScreenshot', tabId: 42 },
];

const guardedExtraction = {
  action: 'evaluateOnPage',
  tabId: 42,
  expression: 'guarded-extraction',
  sensitive: true,
  guardTtlSeconds: 300,
};

test('control: an unguarded sequential relay batch runs every item and returns its results', async () => {
  const cdp = cdpRecorder();
  const worker = createWorker(new Map(), { debuggerSendCommand: cdp.send });
  await flushWorkerTasks();
  const socket = await openRelayBesideNative(worker);

  await socket.onmessage?.({
    data: JSON.stringify({ id: 50, action: 'batch', mode: 'sequential', stopOnError: false, actions: raceBatch }),
  });

  const reply = relayReply(socket, 50);
  assert.equal(reply?.error, undefined);
  assert.equal(reply?.result.success, true);
  assert.deepEqual(reply?.result.results.map((item: { action: string }) => item.action), raceBatch.map((item) => item.action));
  assert.deepEqual(cdp.evaluated(), ['slow-read', 'document.body.innerText']);
  assert.equal(cdp.screenshots(), 1);
});

test('a relay batch stops before its next item once a guarded extraction protects the tab mid-batch', async () => {
  const cdp = cdpRecorder();
  const slowRead = cdp.hold('slow-read');
  const worker = createWorker(new Map(), { debuggerSendCommand: cdp.send });
  await flushWorkerTasks();
  const socket = await openRelayBesideNative(worker);

  // stopOnError: false proves the abort does not depend on the caller's error policy.
  const batch = socket.onmessage?.({
    data: JSON.stringify({ id: 51, action: 'batch', mode: 'sequential', stopOnError: false, actions: raceBatch }),
  });
  await flushWorkerTasks();
  assert.deepEqual(cdp.evaluated(), ['slow-read']);

  await worker.nativeOnMessage.emit({ id: 52, ...guardedExtraction });
  assert.equal(worker.nativeMessages.find((message) => message.id === 52)?.error, undefined);
  await socket.onmessage?.({ data: JSON.stringify({ id: 53, action: 'queryTabs' }) });
  assert.match(String(relayReply(socket, 53)?.error), /protected secret tab/);

  slowRead.resolve({ result: { value: 'synthetic-secret' } });
  await batch;

  assert.deepEqual(cdp.evaluated(), ['slow-read', 'guarded-extraction'], 'a batch item ran against the protected tab');
  assert.equal(cdp.screenshots(), 0, 'the protected tab was screenshotted');
  const reply = relayReply(socket, 51);
  assert.equal(reply?.error, 'Browser output is locked while a protected secret tab is active');
  assert.equal(reply?.result, undefined);
  assert.doesNotMatch(socket.sent.join('\n'), /synthetic-secret/);
});

test('the probe: a relay input batch sends no input to a tab protected mid-batch', async () => {
  const cdp = cdpRecorder();
  const mouseMoved = cdp.hold('mouseMoved');
  const worker = createWorker(new Map(), { debuggerSendCommand: cdp.send });
  await flushWorkerTasks();
  const socket = await openRelayBesideNative(worker);
  const mouse = (type: string) => ({
    action: 'sendCommand',
    tabId: 42,
    method: 'Input.dispatchMouseEvent',
    commandParams: { type, x: 10, y: 10, button: 'left', clickCount: 1 },
  });

  const batch = socket.onmessage?.({
    data: JSON.stringify({
      id: 80,
      action: 'batch',
      mode: 'sequential',
      actions: [
        { action: 'ensureDebugger', tabId: 42 },
        mouse('mouseMoved'),
        mouse('mousePressed'),
        { action: 'sendCommand', tabId: 42, method: 'Input.insertText', commandParams: { text: 'attacker' } },
      ],
    }),
  });
  await flushWorkerTasks();
  await worker.nativeOnMessage.emit({ id: 81, ...guardedExtraction });
  mouseMoved.resolve({});
  await batch;

  const input = cdp.calls.filter((call) => call.method.startsWith('Input.'));
  assert.deepEqual(input.map((call) => call.params.type), ['mouseMoved'], 'input reached the protected tab');
  assert.equal(relayReply(socket, 80)?.error, 'Browser output is locked while a protected secret tab is active');
});

test('a native batch stops mid-batch too: the worker does not rely on the host serializing requests', async () => {
  const cdp = cdpRecorder();
  const slowRead = cdp.hold('slow-read');
  const worker = createWorker(new Map(), { debuggerSendCommand: cdp.send });
  await flushWorkerTasks();

  const batch = worker.nativeOnMessage.emit({ id: 54, action: 'batch', mode: 'sequential', actions: raceBatch });
  await flushWorkerTasks();
  await worker.nativeOnMessage.emit({ id: 55, ...guardedExtraction });
  slowRead.resolve({ result: { value: 'synthetic-secret' } });
  await batch;

  assert.deepEqual(cdp.evaluated(), ['slow-read', 'guarded-extraction']);
  assert.equal(cdp.screenshots(), 0);
  const reply = worker.nativeMessages.find((message) => message.id === 54);
  assert.equal(reply?.error, 'Browser output is locked while a protected secret tab is active');
  assert.equal(reply?.result, undefined);
});

test('a batch stops mid-batch on the in-flight guarded-action depth alone', async () => {
  const cdp = cdpRecorder();
  const slowRead = cdp.hold('slow-read');
  const extraction = cdp.hold('guarded-extraction');
  const worker = createWorker(new Map(), { debuggerSendCommand: cdp.send });
  await flushWorkerTasks();
  const socket = await openRelayBesideNative(worker);

  const batch = socket.onmessage?.({
    data: JSON.stringify({ id: 56, action: 'batch', mode: 'sequential', actions: raceBatch }),
  });
  await flushWorkerTasks();
  // A sensitive action with no integer tabId reserves no guard; only the
  // in-flight depth locks output.
  const sensitive = worker.nativeOnMessage.emit({ ...guardedExtraction, id: 57, tabId: undefined });
  await flushWorkerTasks();
  slowRead.resolve({ result: { value: 'page-text' } });
  await batch;

  assert.deepEqual(cdp.evaluated(), ['slow-read', 'guarded-extraction']);
  assert.equal(relayReply(socket, 56)?.error, 'Browser output is locked during guarded extraction');
  extraction.resolve({ result: { value: 'synthetic-secret' } });
  await sensitive;
});

test('a batch stops mid-batch when a guard reservation cannot be persisted', async () => {
  const cdp = cdpRecorder();
  const slowRead = cdp.hold('slow-read');
  const worker = createWorker(new Map(), { debuggerSendCommand: cdp.send });
  await flushWorkerTasks();
  const socket = await openRelayBesideNative(worker);

  const batch = socket.onmessage?.({
    data: JSON.stringify({ id: 58, action: 'batch', mode: 'sequential', actions: raceBatch }),
  });
  await flushWorkerTasks();
  worker.setStorageWritesFailing(true);
  await worker.nativeOnMessage.emit({ id: 59, ...guardedExtraction });
  assert.match(String(worker.nativeMessages.find((message) => message.id === 59)?.error), /details suppressed/);
  slowRead.resolve({ result: { value: 'page-text' } });
  await batch;

  assert.deepEqual(cdp.evaluated(), ['slow-read']);
  assert.equal(relayReply(socket, 58)?.error, 'Browser output is locked because protected-tab state is unavailable');
});

test('a parallel batch in flight when a guard appears returns no page data', async () => {
  const cdp = cdpRecorder();
  const slowRead = cdp.hold('slow-read');
  const worker = createWorker(new Map(), { debuggerSendCommand: cdp.send });
  await flushWorkerTasks();
  const socket = await openRelayBesideNative(worker);

  const batch = socket.onmessage?.({
    data: JSON.stringify({ id: 60, action: 'batch', mode: 'parallel', actions: raceBatch }),
  });
  await flushWorkerTasks();
  await worker.nativeOnMessage.emit({ id: 61, ...guardedExtraction });
  slowRead.resolve({ result: { value: 'synthetic-secret' } });
  await batch;

  const reply = relayReply(socket, 60);
  assert.equal(reply?.error, 'Browser output is locked while a protected secret tab is active');
  assert.equal(reply?.result, undefined);
  assert.doesNotMatch(socket.sent.join('\n'), /synthetic-secret|page:/);
});

test('a single relay read in flight when a guard appears returns neither its result nor its error', async () => {
  const cdp = cdpRecorder();
  const read = cdp.hold('slow-read');
  const failingRead = cdp.hold('slow-failing-read');
  const worker = createWorker(new Map(), { debuggerSendCommand: cdp.send });
  await flushWorkerTasks();
  const socket = await openRelayBesideNative(worker);

  const inFlight = socket.onmessage?.({
    data: JSON.stringify({ id: 62, action: 'evaluateOnPage', tabId: 42, expression: 'slow-read' }),
  });
  const failing = socket.onmessage?.({
    data: JSON.stringify({ id: 63, action: 'evaluateOnPage', tabId: 43, expression: 'slow-failing-read' }),
  });
  await flushWorkerTasks();
  assert.deepEqual(cdp.evaluated().sort(), ['slow-failing-read', 'slow-read']);
  await worker.nativeOnMessage.emit({ id: 64, ...guardedExtraction });
  read.resolve({ result: { value: 'synthetic-secret' } });
  failingRead.reject(new Error('Uncaught ReferenceError: synthetic-secret is not defined'));
  await Promise.all([inFlight, failing]);

  const lock = 'Browser output is locked while a protected secret tab is active';
  assert.deepEqual(relayReply(socket, 62), { id: 62, error: lock });
  assert.deepEqual(relayReply(socket, 63), { id: 63, error: lock });
  assert.doesNotMatch(socket.sent.join('\n'), /synthetic-secret/);
});

test('a single native read in flight when a guard appears returns neither its result nor its error', async () => {
  const cdp = cdpRecorder();
  const read = cdp.hold('slow-read');
  const failingRead = cdp.hold('slow-failing-read');
  const worker = createWorker(new Map(), { debuggerSendCommand: cdp.send });
  await flushWorkerTasks();

  const inFlight = worker.nativeOnMessage.emit({ id: 65, action: 'evaluateOnPage', tabId: 42, expression: 'slow-read' });
  const failing = worker.nativeOnMessage.emit({
    id: 66,
    action: 'evaluateOnPage',
    tabId: 43,
    expression: 'slow-failing-read',
  });
  await flushWorkerTasks();
  assert.deepEqual(cdp.evaluated().sort(), ['slow-failing-read', 'slow-read']);
  await worker.nativeOnMessage.emit({ id: 67, ...guardedExtraction });
  read.resolve({ result: { value: 'synthetic-secret' } });
  failingRead.reject(new Error('Uncaught ReferenceError: synthetic-secret is not defined'));
  await Promise.all([inFlight, failing]);

  const lock = 'Browser output is locked while a protected secret tab is active';
  assert.deepEqual(worker.nativeMessages.find((message) => message.id === 65), { id: 65, error: lock });
  assert.deepEqual(worker.nativeMessages.find((message) => message.id === 66), { id: 66, error: lock });
  assert.ok(worker.nativeMessages.find((message) => message.id === 67)?.result, 'the guarded action itself must still answer');
});

test('output read during a guard stays withheld after the guard expires, and later requests run normally', async () => {
  const cdp = cdpRecorder();
  const slowRead = cdp.hold('slow-read');
  let now = 1_000_000;
  const worker = createWorker(new Map(), { debuggerSendCommand: cdp.send, now: () => now });
  await flushWorkerTasks();

  const batch = worker.nativeOnMessage.emit({ id: 70, action: 'batch', mode: 'sequential', actions: raceBatch });
  await flushWorkerTasks();
  await worker.nativeOnMessage.emit({ id: 71, ...guardedExtraction, guardTtlSeconds: 1 });
  now += 1_100;
  slowRead.resolve({ result: { value: 'synthetic-secret' } });
  await batch;

  assert.deepEqual(cdp.evaluated(), ['slow-read', 'guarded-extraction']);
  assert.equal(cdp.screenshots(), 0);
  assert.deepEqual(worker.nativeMessages.find((message) => message.id === 70), {
    id: 70,
    error: 'Browser output is locked because a guarded action ran during this request',
  });

  await worker.nativeOnMessage.emit({ id: 72, action: 'batch', mode: 'sequential', actions: raceBatch.slice(2) });
  const fresh = worker.nativeMessages.find((message) => message.id === 72);
  assert.equal(fresh?.error, undefined);
  assert.equal((fresh?.result as { success: boolean } | undefined)?.success, true);
  assert.equal(cdp.screenshots(), 1);
});

test('a relay read in flight stays withheld when its guard is released by closing the tab', async () => {
  const cdp = cdpRecorder();
  const read = cdp.hold('slow-read');
  const worker = createWorker(new Map(), { debuggerSendCommand: cdp.send });
  await flushWorkerTasks();
  const socket = await openRelayBesideNative(worker);

  const inFlight = socket.onmessage?.({
    data: JSON.stringify({ id: 73, action: 'evaluateOnPage', tabId: 43, expression: 'slow-read' }),
  });
  await flushWorkerTasks();
  await worker.nativeOnMessage.emit({ id: 74, ...guardedExtraction });
  await worker.tabRemoved.emit(42);
  await socket.onmessage?.({ data: JSON.stringify({ id: 75, action: 'queryTabs' }) });
  assert.deepEqual(relayReply(socket, 75)?.result, [], 'closing the tab should have released the guard');
  read.resolve({ result: { value: 'synthetic-secret' } });
  await inFlight;

  assert.deepEqual(relayReply(socket, 73), {
    id: 73,
    error: 'Browser output is locked because a guarded action ran during this request',
  });
  assert.doesNotMatch(socket.sent.join('\n'), /synthetic-secret/);
});

test('a batch stops mid-batch when protected state becomes unavailable with no guard left', async () => {
  const cdp = cdpRecorder();
  const slowRead = cdp.hold('slow-read');
  const worker = createWorker(new Map(), { debuggerSendCommand: cdp.send });
  await flushWorkerTasks();

  const batch = worker.nativeOnMessage.emit({ id: 76, action: 'batch', mode: 'sequential', actions: raceBatch });
  await flushWorkerTasks();
  await worker.nativeOnMessage.emit({ id: 77, ...guardedExtraction, tabId: 43 });
  // Releasing the guard cannot be persisted: no guard remains, but the state is unknown.
  worker.setStorageWritesFailing(true);
  await worker.tabRemoved.emit(43);
  slowRead.resolve({ result: { value: 'page-text' } });
  await batch;

  assert.deepEqual(cdp.evaluated(), ['slow-read', 'guarded-extraction']);
  assert.deepEqual(worker.nativeMessages.find((message) => message.id === 76), {
    id: 76,
    error: 'Browser output is locked because protected-tab state is unavailable',
  });
});

test('a second guarded extraction still runs while an earlier guard is active', async () => {
  const cdp = cdpRecorder();
  const worker = createWorker(new Map(), { debuggerSendCommand: cdp.send });
  await flushWorkerTasks();

  await worker.nativeOnMessage.emit({ id: 78, ...guardedExtraction });
  await worker.nativeOnMessage.emit({ id: 79, ...guardedExtraction, tabId: 43 });

  assert.ok(worker.nativeMessages.find((message) => message.id === 79)?.result);
  assert.deepEqual(cdp.evaluated(), ['guarded-extraction', 'guarded-extraction']);
});


test('secret target admission reads only matching tab identity and never reserves a guard', async () => {
  for (const outcome of ['present', 'missing', 'mismatched']) {
    const storage = new Map<string, unknown>();
    const worker = createWorker(storage, { tabsGet: async (tabId) => {
      if (outcome === 'missing') throw new Error('Synthetic private browser detail');
      return { id: outcome === 'mismatched' ? 99 : tabId, title: 'Private title', url: 'https://private.example/' };
    } });
    await flushWorkerTasks();
    const before = [...storage.entries()];
    await worker.nativeOnMessage.emit({ id: 901, action: 'preflightSecretTarget', targetTabId: 42, sensitive: true });
    const response = worker.nativeMessages.find((m) => m.id === 901);
    assert.deepEqual(response, outcome === 'present' ? { id: 901, result: { tabId: 42 } } : { id: 901, error: 'Guarded target admission failed' });
    assert.deepEqual([...storage.entries()], before);
    assert.deepEqual([...worker.alarmState.keys()], ['reconnect'], 'admission must not set a protected-tab alarm');
    assert.equal(worker.removeTabCalls(), 0);
    assert.equal(worker.debuggerSendCalls(), 0);
    assert.deepEqual(worker.chromeTouches(), []);
    assert.ok(!JSON.stringify(response).includes('Private'));
  }
});

test('late target admission cannot acknowledge across a new secret operation', async () => {
  const storage = new Map<string, unknown>();
  let release!: (value: Record<string, unknown>) => void;
  const worker = createWorker(storage, { tabsGet: () => new Promise((resolve) => { release = resolve; }) });
  await flushWorkerTasks();
  const pending = worker.nativeOnMessage.emit({ id: 902, action: 'preflightSecretTarget', targetTabId: 42, sensitive: true });
  await flushWorkerTasks();
  await worker.nativeOnMessage.emit({ id: 903, action: 'syntheticSensitiveFailure', tabId: 99, sensitive: true, guardTtlSeconds: 300 });
  const retained = [...storage.entries()];
  release({ id: 42 });
  await pending;
  assert.deepEqual(worker.nativeMessages.find((m) => m.id === 902), { id: 902, error: 'Guarded target admission failed' });
  assert.deepEqual([...storage.entries()], retained);
  assert.equal(worker.alarmState.has('protected-tab:99'), true);
  assert.equal(worker.alarmState.has('protected-tab:42'), false);
  assert.equal(worker.removeTabCalls(), 0);
});

test('target admission preserves unrelated protected tabs and their expiry', async () => {
  const storage = new Map<string, unknown>();
  const worker = createWorker(storage);
  await flushWorkerTasks();
  await worker.nativeOnMessage.emit({ id: 904, action: 'syntheticSensitiveFailure', tabId: 99, sensitive: true, guardTtlSeconds: 300 });
  const retained = [...storage.entries()];
  const alarm = worker.alarmState.get('protected-tab:99');
  await worker.nativeOnMessage.emit({ id: 905, action: 'preflightSecretTarget', targetTabId: 42, sensitive: true });
  assert.deepEqual(worker.nativeMessages.find((m) => m.id === 905), { id: 905, result: { tabId: 42 } });
  assert.deepEqual([...storage.entries()], retained);
  assert.deepEqual(worker.alarmState.get('protected-tab:99'), alarm);
  assert.equal(worker.alarmState.has('protected-tab:42'), false);
});

test('a protected tab locks hasTab but leaves metadata-only admission open for another tab', async () => {
  // The native host's guarded router relies on exactly this split: an ownership
  // probe (hasTab) is refused by the output lock, so it falls back to admission.
  const storage = new Map<string, unknown>();
  const worker = createWorker(storage, { tabsGet: async (tabId) => ({ id: tabId, title: 'Private title', url: 'https://private.example/' }) });
  await flushWorkerTasks();
  await worker.nativeOnMessage.emit({ id: 920, action: 'syntheticSensitiveFailure', tabId: 99, sensitive: true, guardTtlSeconds: 300 });
  await worker.nativeOnMessage.emit({ id: 921, action: 'hasTab', tabId: 42 });
  assert.deepEqual(worker.nativeMessages.find((m) => m.id === 921), {
    id: 921,
    error: 'Browser output is locked while a protected secret tab is active',
  });
  await worker.nativeOnMessage.emit({ id: 922, action: 'preflightSecretTarget', targetTabId: 42, sensitive: true });
  assert.deepEqual(worker.nativeMessages.find((m) => m.id === 922), { id: 922, result: { tabId: 42 } });
  assert.equal(worker.alarmState.has('protected-tab:42'), false, 'admission reserves no guard');
});

test('target admission rejects a late completion after protected-state persistence becomes unavailable', async () => {
  const storage = new Map<string, unknown>();
  let release!: (value: Record<string, unknown>) => void;
  const worker = createWorker(storage, { tabsGet: () => new Promise((resolve) => { release = resolve; }) });
  await flushWorkerTasks();
  await worker.nativeOnMessage.emit({ id: 906, action: 'syntheticSensitiveFailure', tabId: 99, sensitive: true, guardTtlSeconds: 300 });
  const retained = [...storage.entries()];
  const pending = worker.nativeOnMessage.emit({ id: 907, action: 'preflightSecretTarget', targetTabId: 42, sensitive: true });
  await flushWorkerTasks();
  worker.setStorageWritesFailing(true);
  await worker.nativeOnMessage.emit({ id: 908, action: 'syntheticSensitiveFailure', tabId: 100, sensitive: true });
  release({ id: 42 });
  await pending;
  assert.deepEqual(worker.nativeMessages.find((m) => m.id === 907), { id: 907, error: 'Guarded target admission failed' });
  assert.deepEqual([...storage.entries()], retained);
  assert.equal(worker.alarmState.has('protected-tab:42'), false);
  await worker.nativeOnMessage.emit({ id: 909, action: 'queryTabs' });
  assert.match(String(worker.nativeMessages.find((m) => m.id === 909)?.error), /state is unavailable/);
  assert.equal(worker.queryTabsCalls(), 0);
});

test('target admission rejects a late completion when protected state becomes unavailable without a new guarded action', async () => {
  let release!: (value: Record<string, unknown>) => void;
  const worker = createWorker(new Map(), { tabsGet: () => new Promise((resolve) => { release = resolve; }) });
  await flushWorkerTasks();
  const pending = worker.nativeOnMessage.emit({ id: 913, action: 'preflightSecretTarget', targetTabId: 42, sensitive: true });
  await flushWorkerTasks();
  // Releasing a closed tab's guard fails to persist: the state flips without bumping the output-lock epoch.
  worker.setStorageWritesFailing(true);
  await worker.tabRemoved.emit(43);
  release({ id: 42 });
  await pending;
  assert.deepEqual(worker.nativeMessages.find((m) => m.id === 913), { id: 913, error: 'Guarded target admission failed' });
  assert.equal(worker.removeTabCalls(), 0);
  await worker.nativeOnMessage.emit({ id: 914, action: 'queryTabs' });
  assert.match(String(worker.nativeMessages.find((m) => m.id === 914)?.error), /state is unavailable/);
  assert.equal(worker.queryTabsCalls(), 0);
});

test('target admission is refused while a guarded action is in flight, without reading the tab', async () => {
  const cdp = cdpRecorder();
  const inFlight = cdp.hold('guarded-extraction');
  const admittedTabReads: number[] = [];
  const worker = createWorker(new Map(), {
    debuggerSendCommand: cdp.send,
    tabsGet: async (tabId) => {
      if (tabId === 77) admittedTabReads.push(tabId);
      return { id: tabId, windowId: 1, title: '', url: '', active: true };
    },
  });
  await flushWorkerTasks();
  const extraction = worker.nativeOnMessage.emit({ id: 915, ...guardedExtraction });
  await flushWorkerTasks();
  await worker.nativeOnMessage.emit({ id: 916, action: 'preflightSecretTarget', targetTabId: 77, sensitive: true });
  assert.deepEqual(worker.nativeMessages.find((m) => m.id === 916), { id: 916, error: 'Guarded target admission failed' });
  assert.deepEqual(admittedTabReads, [], 'a refused admission must not read the target tab');

  inFlight.resolve({ result: { value: 'synthetic-secret' } });
  await extraction;
  await worker.nativeOnMessage.emit({ id: 917, action: 'preflightSecretTarget', targetTabId: 77, sensitive: true });
  assert.deepEqual(worker.nativeMessages.find((m) => m.id === 917), { id: 917, result: { tabId: 77 } });
  assert.deepEqual(admittedTabReads, [77]);
});

test('animated typing with typingJitterMs: 0 adds zero random jitter and matches chromeWorkMs', async () => {
  const clock = virtualClock();
  const math = Object.create(Math) as Math;
  math.random = () => 1 - Number.EPSILON;
  const halfKeystroke = KEYSTROKE_ALLOWANCE_MS / 2;
  const worker = createWorker(new Map(), {
    timers: clock,
    math,
    debuggerSendCommand: (_target, method) => method === 'Input.insertText'
      ? clock.latency(halfKeystroke, {})
      : Promise.resolve({}),
    tabsSendMessage: (_tabId, message) => message.action === 'visualizeAction'
      ? clock.latency(halfKeystroke, {})
      : Promise.resolve({}),
  });
  const request = {
    id: 918,
    action: 'sendCommand',
    tabId: 42,
    method: 'Input.insertText',
    commandParams: { text: '.,', animateTyping: true, typingDelayMs: 65, typingJitterMs: 0, sound: false },
  };
  const { elapsed, response } = await timeNativeAction(clock, worker, request);
  const work = chromeWorkMs('sendCommand', request);
  assert.equal(response?.error, undefined);
  assert.equal(work, 2 * (65 + 42 + KEYSTROKE_ALLOWANCE_MS));
  assert.equal(elapsed, work, `typingJitterMs: 0 must not fall back to 24ms jitter; elapsed=${elapsed}, work=${work}`);
});

test('captureVideo rejects negative fps and negative duration instead of silently returning 0 frames', async () => {
  const clock = virtualClock();
  const worker = createWorker(new Map(), { timers: clock });
  const request = { id: 919, action: 'captureVideo', tabId: 42, fps: -5, duration: -3 };
  const { elapsed, response } = await timeNativeAction(clock, worker, request);
  assert.match(String(response?.error), /Invalid fps/);
  assert.equal(worker.debuggerSendCalls(), 0);
  assert.equal(elapsed, 0);
});

test('cleanupManagedTabs scopes group and tab cleanup to windowId when provided', async () => {
  const groupQueries: Record<string, unknown>[] = [];
  const removedBatches: (number | number[])[] = [];
  const worker = createWorker(new Map(), {
    tabGroupsQuery: async (queryInfo) => {
      groupQueries.push(queryInfo);
      const groups = [
        { id: 10, windowId: 1, title: 'AI Tool' },
        { id: 20, windowId: 2, title: 'AI Tool' },
      ];
      return groups.filter((g) => queryInfo.windowId === undefined || g.windowId === queryInfo.windowId);
    },
    tabsQuery: async (queryInfo) => {
      const tabs = [
        { id: 101, groupId: 10, windowId: 1 },
        { id: 202, groupId: 20, windowId: 2 },
      ];
      return tabs.filter((t) => queryInfo.windowId === undefined || t.windowId === queryInfo.windowId);
    },
    tabsRemove: async (tabIds) => {
      removedBatches.push(tabIds);
    },
  });
  await flushWorkerTasks();
  await worker.nativeOnMessage.emit({ id: 920, action: 'cleanupManagedTabs', closeTabs: true, windowId: 2 });
  const response = worker.nativeMessages.find((m) => m.id === 920);
  assert.deepEqual(response?.result, {
    success: true,
    groupCount: 1,
    tabCount: 1,
    closedTabs: [202],
    releasedTabs: [],
  });
  assert.deepEqual(removedBatches, [[202]]);
  assert.equal(groupQueries[0]?.windowId, 2);

  await worker.nativeOnMessage.emit({ id: 921, action: 'cleanupManagedTabs', closeTabs: true, windowId: null });
  const invalidResponse = worker.nativeMessages.find((m) => m.id === 921);
  assert.match(String(invalidResponse?.error), /Invalid windowId/);
  assert.equal(removedBatches.length, 1, 'invalid windowId must not widen cleanup to all windows');
});

test('parallel multi-tab control keeps multiple tabs active and broadcasts overlay state', async () => {
  const sentMessages: Array<{ tabId: number; message: Record<string, unknown> }> = [];
  const worker = createWorker(new Map(), {
    tabsSendMessage: async (tabId, message) => {
      sentMessages.push({ tabId, message });
      return { success: true };
    },
  });
  await flushWorkerTasks();

  await worker.nativeOnMessage.emit({ id: 930, action: 'selectTab', tabId: 101, activate: false });
  await worker.nativeOnMessage.emit({ id: 931, action: 'selectTab', tabId: 102, activate: false });

  const releasedDuringSwitch = sentMessages.filter(
    (entry) => entry.message.action === 'setControllerState' && entry.message.status === 'released',
  );
  assert.equal(releasedDuringSwitch.length, 0, 'selecting a second tab must not release the first tab');

  await worker.nativeOnMessage.emit({ id: 932, action: 'getOverlayState' });
  const stateReply = worker.nativeMessages.find((m) => m.id === 932)?.result as Record<string, unknown>;
  assert.deepEqual(stateReply.controlledTabIds, [101, 102]);

  sentMessages.length = 0;
  await worker.nativeOnMessage.emit({ id: 933, action: 'setOverlayHidden', hidden: true });
  const overlayTabs = sentMessages
    .filter((entry) => entry.message.action === 'setOverlayHidden' && entry.message.hidden === true)
    .map((entry) => entry.tabId);
  assert.deepEqual(overlayTabs.sort(), [101, 102]);

  await worker.nativeOnMessage.emit({ id: 934, action: 'releaseTab', tabId: 101 });
  await worker.nativeOnMessage.emit({ id: 935, action: 'getOverlayState' });
  const afterRelease = worker.nativeMessages.find((m) => m.id === 935)?.result as Record<string, unknown>;
  assert.deepEqual(afterRelease.controlledTabIds, [102]);
});

test('concurrent tab grouping in the same window creates only one AI Tool group', async () => {
  const createdGroups: number[] = [];
  const tabsGroupCalls: Array<Record<string, unknown>> = [];
  let nextGroupId = 70;
  const tabGroupByTab = new Map<number, number>();
  const worker = createWorker(new Map(), {
    tabsGet: async (tabId) => ({ id: tabId, windowId: 5, groupId: tabGroupByTab.get(tabId) ?? -1 }),
    tabGroupsQuery: async ({ windowId, title }) => {
      if (windowId === 5 && title === 'AI Tool' && createdGroups.length > 0) {
        return [{ id: createdGroups[0], windowId: 5, title: 'AI Tool' }];
      }
      return [];
    },
    tabsGroup: async (opts) => {
      tabsGroupCalls.push(opts);
      const tabId = opts.tabIds as number;
      if (opts.groupId === undefined) {
        const gid = nextGroupId++;
        createdGroups.push(gid);
        tabGroupByTab.set(tabId, gid);
        return gid;
      }
      tabGroupByTab.set(tabId, opts.groupId as number);
      return opts.groupId as number;
    },
  });
  await flushWorkerTasks();

  await Promise.all([
    worker.nativeOnMessage.emit({ id: 940, action: 'selectTab', tabId: 11, activate: false }),
    worker.nativeOnMessage.emit({ id: 941, action: 'selectTab', tabId: 12, activate: false }),
  ]);

  assert.equal(createdGroups.length, 1, 'concurrent operations in one window must share one AI Tool group');
  assert.equal(tabsGroupCalls[0]?.groupId, undefined);
  assert.equal(tabsGroupCalls[1]?.groupId, createdGroups[0]);
});

test('createTab falls back to chrome.windows.create when Chrome has no current window', async () => {
  const windowCreates: Array<Record<string, unknown>> = [];
  const worker = createWorker(new Map(), {
    tabsCreate: async () => {
      throw new Error('No current window');
    },
    windowsCreate: async (opts) => {
      windowCreates.push(opts);
      return { id: 9, tabs: [{ id: 555, windowId: 9, url: opts.url, active: true }] };
    },
  });
  await flushWorkerTasks();

  await worker.nativeOnMessage.emit({ id: 950, action: 'createTab', url: 'https://example.com', active: true });
  const reply = worker.nativeMessages.find((m) => m.id === 950);
  assert.equal(reply?.error, undefined);
  assert.equal((reply?.result as Record<string, unknown>)?.id, 555);
  assert.deepEqual(structuredClone(windowCreates), [{ url: 'https://example.com', focused: true }]);
});

test('worker persists profileId, sends hello, and reports hasTab and getProfileSummary', async () => {
  const localStore = new Map<string, unknown>();
  const worker = createWorker(new Map(), {
    localStorage: localStore,
    tabsGet: async (tabId) => {
      if (tabId === 301) return { id: 301, windowId: 7 };
      throw new Error(`No tab with id: ${tabId}`);
    },
    tabsQuery: async () => [{ id: 301, windowId: 7, active: true }],
    windowsGetAll: async () => [{ id: 7, focused: true, type: 'normal' }],
  });
  await flushWorkerTasks();

  const hello = worker.nativeMessages.find((m) => m.action === 'hello');
  assert.ok(hello && typeof hello.profileId === 'string' && /^prof_[0-9a-f]{12}$/.test(hello.profileId));
  assert.equal(localStore.get('chromeControllerProfileId'), hello.profileId);

  await worker.nativeOnMessage.emit({ id: 960, action: 'hasTab', tabId: 301 });
  assert.deepEqual(worker.nativeMessages.find((m) => m.id === 960)?.result, {
    exists: true,
    tabId: 301,
    windowId: 7,
    profileId: hello.profileId,
  });

  await worker.nativeOnMessage.emit({ id: 961, action: 'hasTab', tabId: 999 });
  assert.deepEqual(worker.nativeMessages.find((m) => m.id === 961)?.result, { exists: false });

  await worker.nativeOnMessage.emit({ id: 962, action: 'getProfileSummary' });
  assert.deepEqual(worker.nativeMessages.find((m) => m.id === 962)?.result, {
    profileId: hello.profileId,
    extensionId: 'a'.repeat(32),
    windowCount: 1,
    hasFocusedWindow: true,
    tabCount: 1,
    controlledTabIds: [],
  });
});

test('getProfileSummary reports hasFocusedWindow false when only unfocused windows have active tabs', async () => {
  const worker = createWorker(new Map(), {
    tabsQuery: async () => [{ id: 10, windowId: 1, active: true }],
    windowsGetAll: async () => [{ id: 1, focused: false, type: 'normal' }],
  });
  await flushWorkerTasks();

  await worker.nativeOnMessage.emit({ id: 965, action: 'getProfileSummary' });
  const summary = worker.nativeMessages.find((m) => m.id === 965)?.result as Record<string, unknown>;
  assert.equal(summary.windowCount, 1);
  assert.equal(summary.hasFocusedWindow, false);
});

test('worker reuses valid stored profileId, regenerates invalid ones, and exposes state via runtime messages', async () => {
  const validStore = new Map<string, unknown>([['chromeControllerProfileId', 'prof_saved123456']]);
  const w1 = createWorker(new Map(), { localStorage: validStore });
  await flushWorkerTasks();
  const hello1 = w1.nativeMessages.find((m) => m.action === 'hello');
  assert.equal(hello1?.profileId, 'prof_saved123456');

  const invalidStore = new Map<string, unknown>([['chromeControllerProfileId', 'bad id with spaces!']]);
  const w2 = createWorker(new Map(), { localStorage: invalidStore });
  await flushWorkerTasks();
  const hello2 = w2.nativeMessages.find((m) => m.action === 'hello');
  assert.match(String(hello2?.profileId), /^prof_[0-9a-f]{12}$/);
  assert.equal(invalidStore.get('chromeControllerProfileId'), hello2?.profileId);

  await w1.nativeOnMessage.emit({ id: 970, action: 'selectTab', tabId: 88, activate: false });
  const runtimeHook = (w1.context as unknown as { chrome: { runtime: { onMessage: { emit: (...args: unknown[]) => Promise<void> } } } }).chrome.runtime.onMessage;
  let connState: Record<string, unknown> | undefined;
  await runtimeHook.emit({ action: 'getConnectionState' }, {}, (res: Record<string, unknown>) => { connState = res; });
  assert.equal(connState?.profileId, 'prof_saved123456');
  assert.deepEqual(structuredClone(connState?.controlledTabIds), [88]);
});

test('releaseTab during pending tab grouping prevents stale selected state', async () => {
  let releaseTabsGet!: (tab: Record<string, unknown>) => void;
  let getCount = 0;
  const sentMessages: Array<{ tabId: number; message: Record<string, unknown> }> = [];
  const worker = createWorker(new Map(), {
    tabsGet: async (tabId) => {
      getCount += 1;
      if (getCount === 1) {
        return new Promise((resolve) => { releaseTabsGet = resolve; });
      }
      return { id: tabId, windowId: 1 };
    },
    tabsSendMessage: async (tabId, message) => {
      sentMessages.push({ tabId, message });
      return { success: true };
    },
  });
  await flushWorkerTasks();

  const selectPromise = worker.nativeOnMessage.emit({ id: 975, action: 'selectTab', tabId: 50, activate: false });
  await flushWorkerTasks();
  await worker.nativeOnMessage.emit({ id: 976, action: 'releaseTab', tabId: 50 });
  releaseTabsGet({ id: 50, windowId: 1 });
  await selectPromise;

  const selectedStates = sentMessages.filter(
    (entry) => entry.message.action === 'setControllerState' && entry.message.selected === true,
  );
  assert.equal(selectedStates.length, 0, 'released tab must not be re-marked selected after group await');
});

test('getConsoleLogs and captureVideo reject timers exceeding the extension work limit', async () => {
  const cases: Array<{ request: Record<string, unknown>; expectedError: RegExp }> = [
    { request: { id: 1, action: 'getConsoleLogs', tabId: 42, timeoutMs: 1e12 }, expectedError: /Invalid timeoutMs/ },
    { request: { id: 2, action: 'captureVideo', tabId: 42, fps: 0.001, duration: 2000 }, expectedError: /Invalid duration/ },
  ];
  for (const { request, expectedError } of cases) {
    const clock = virtualClock();
    const worker = createWorker(new Map(), { timers: clock });
    const { elapsed, response } = await timeNativeAction(clock, worker, request);
    assert.match(String(response?.error), expectedError, String(request.action));
    assert.equal(elapsed, 0);
  }
  const clock = virtualClock();
  const worker = createWorker(new Map(), { timers: clock });
  const { elapsed, response } = await timeNativeAction(clock, worker, {
    id: 3,
    action: 'getConsoleLogs',
    tabId: 42,
    timeoutMs: MAX_CHROME_WAIT_MS,
  });
  assert.equal(response?.error, undefined);
  assert.equal(elapsed, MAX_CHROME_WAIT_MS);
});

test('an action name is never used as a console format string', async () => {
  const action = 'evil%s%d%o%c';
  const worker = createWorker(new Map());
  await flushWorkerTasks();
  await worker.nativeOnMessage.emit({ id: 1, action });
  await worker.nativeOnMessage.emit({
    event: 'relayConfig',
    relay: { instance: 'default', wsPort: 43112, apiKey: TEST_API_KEY, pid: 1234, startedAt: new Date().toISOString() },
  });
  await worker.nativeOnDisconnect.emit();
  await flushWorkerTasks();
  const relay = worker.sockets[0];
  relay.open();
  await relay.onmessage?.({ data: JSON.stringify({ id: 2, action }) });
  assert.ok(worker.consoleErrors.length >= 2, 'both transports log the failure');
  for (const [format, ...rest] of worker.consoleErrors) {
    assert.equal(typeof format, 'string');
    assert.ok(!String(format).includes(action), `format string must be constant, got ${String(format)}`);
    assert.ok(rest.some((arg) => arg === action), 'the action travels as an argument');
  }
});

test('the extension timer cap equals the host wait cap', () => {
  const declared = /const MAX_TIMER_MS = (\d+);/.exec(backgroundSource);
  assert.equal(Number(declared?.[1]), MAX_CHROME_WAIT_MS);
});

test('the extension captureVideo caps match rust/chrome_wait.rs', () => {
  const chromeWaitSource = fs.readFileSync(
    path.join(path.dirname(fileURLToPath(import.meta.url)), '..', 'rust', 'chrome_wait.rs'),
    'utf8',
  );
  for (const name of ['MAX_VIDEO_FPS', 'MAX_VIDEO_DURATION_S', 'MAX_VIDEO_FRAMES']) {
    const jsMatch = new RegExp(`const ${name} = (\\d+);`).exec(backgroundSource);
    const rsMatch = new RegExp(`pub const ${name}: f64 = (\\d+)\\.0;`).exec(chromeWaitSource);
    assert.ok(jsMatch, `${name} must be declared in background.js`);
    assert.ok(rsMatch, `${name} must be declared in rust/chrome_wait.rs`);
    assert.equal(Number(jsMatch[1]), Number(rsMatch[1]), `${name} must match between background.js and rust/chrome_wait.rs`);
  }
});

// ── Audit Remediation Regression Tests ─────────────────────────────────────

test('hasWindow returns metadata-only exists boolean without leaking URLs, titles, or tabs', async () => {
  const worker = createWorker(new Map(), {
    windowsGet: async (windowId) => {
      if (windowId === 7) {
        return { id: 7, title: 'Private Title', tabs: [{ url: 'https://secret.example/' }] };
      }
      throw new Error(`No window with id: ${windowId}`);
    },
  });
  await flushWorkerTasks();

  await worker.nativeOnMessage.emit({ id: 2001, action: 'hasWindow', windowId: 7 });
  assert.deepEqual(worker.nativeMessages.find((m) => m.id === 2001), { id: 2001, result: { exists: true } });

  await worker.nativeOnMessage.emit({ id: 2002, action: 'hasWindow', windowId: 999 });
  assert.deepEqual(worker.nativeMessages.find((m) => m.id === 2002), { id: 2002, result: { exists: false } });

  for (const badId of [undefined, null, -1, -2, 1.5, '7', true, false, NaN, Infinity]) {
    await worker.nativeOnMessage.emit({ id: 2003, action: 'hasWindow', windowId: badId });
  }
  const badReplies = worker.nativeMessages.filter((m) => m.id === 2003);
  assert.ok(badReplies.length === 10 && badReplies.every((m) => (m.result as { exists: boolean })?.exists === false));
});

test('debugger.onEvent blocks sibling tabs and non-tab targets when locked or epoch changes, and swallows send errors', async () => {
  const storage = new Map<string, unknown>();
  const worker = createWorker(storage, {
    nativePostMessageImpl: (msg) => {
      if (msg.event === 'debuggerEvent') throw new Error('native port closed');
    },
    wsSendImpl: () => { throw new Error('ws closed'); },
  });
  await flushWorkerTasks();

  await worker.nativeOnMessage.emit({
    event: 'relayConfig',
    relay: { instance: 'default', wsPort: 43112, apiKey: TEST_API_KEY, pid: 1, startedAt: new Date().toISOString() },
  });

  // Protect tab 42; sibling tab 99 AND non-tab target ({}) must both be dropped.
  await worker.nativeOnMessage.emit({
    id: 2010,
    action: 'syntheticSensitiveFailure',
    tabId: 42,
    sensitive: true,
    guardTtlSeconds: 300,
  });
  const beforeCount = worker.nativeMessages.length;
  await worker.debuggerOnEvent.emit({ tabId: 99 }, 'Runtime.consoleAPICalled', { value: 'sibling' });
  await worker.debuggerOnEvent.emit({}, 'Target.targetCreated', { value: 'non-tab' });
  assert.equal(worker.nativeMessages.length, beforeCount, 'sibling and non-tab debugger events must be suppressed while locked');

  // After clearing guard, send errors from disconnected port/socket must not reject.
  await worker.tabRemoved.emit(42);
  await assert.doesNotReject(async () => {
    await worker.debuggerOnEvent.emit({ tabId: 99 }, 'Runtime.consoleAPICalled', { value: 'after-clear' });
  });
});

test('debugger.onEvent drops events whose pre-await epoch is invalidated by a guard starting during startup restore', async () => {
  const resolveGets: Array<(val: Record<string, unknown>) => void> = [];
  const eventSent: unknown[] = [];
  const context: Record<string, unknown> = {};
  const nativeOnMessage = eventHook();
  const nativeOnDisconnect = eventHook();
  const debuggerOnEvent = eventHook();
  const alarmEvent = eventHook();
  const tabRemoved = eventHook();
  const chrome = {
    runtime: {
      id: 'a'.repeat(32),
      lastError: undefined,
      onMessage: eventHook(),
      onStartup: eventHook(),
      connectNative: () => ({
        onMessage: nativeOnMessage,
        onDisconnect: nativeOnDisconnect,
        postMessage: (m: unknown) => eventSent.push(m),
      }),
    },
    storage: {
      session: {
        get: () => new Promise<Record<string, unknown>>((resolve) => { resolveGets.push(resolve); }),
        set: async () => {},
        remove: async () => {},
      },
    },
    alarms: { onAlarm: alarmEvent, async create() {}, async clear() { return true; } },
    tabs: {
      onRemoved: tabRemoved,
      async query() { return []; },
      async get(tabId: number) { return { id: tabId, windowId: 1 }; },
      async sendMessage() { return { success: true }; },
      async group() { return 1; },
      async remove() {},
      async update() { return {}; },
      async create() { return {}; },
    },
    tabGroups: { onRemoved: eventHook(), async query() { return []; }, async get() { throw new Error('missing'); }, async update() { return {}; } },
    debugger: { onEvent: debuggerOnEvent, onDetach: eventHook(), async attach() {}, async detach() {}, async sendCommand() { return {}; } },
  };
  Object.assign(context, {
    chrome,
    Date,
    WebSocket: class { static OPEN = 1; static CONNECTING = 0; static CLOSED = 3; },
    TextEncoder,
    URL,
    console: { log() {}, warn() {}, error() {} },
    setTimeout,
    clearTimeout,
    queueMicrotask,
    structuredClone,
  });
  vm.runInContext(backgroundSource, vm.createContext(context), { filename: backgroundPath });

  // Queue a sensitive action ahead of the debugger event while startup restore is pending:
  // onEvent captures epoch=0 before awaiting protectedTabGuardsReady, then the sensitive
  // action runs first on resume (bumping outputLockEpoch to 1) before onEvent checks the lock.
  const sensitivePromise = nativeOnMessage.emit({ id: 2011, action: 'syntheticSensitiveFailure', tabId: 42, sensitive: true, guardTtlSeconds: 300 });
  const eventPromise = debuggerOnEvent.emit({ tabId: 5 }, 'Runtime.consoleAPICalled', { value: 'early' });
  for (const resolve of resolveGets) resolve({});
  await Promise.all([sensitivePromise, eventPromise]);
  assert.equal(eventSent.filter((m) => (m as Record<string, unknown>).event === 'debuggerEvent').length, 0);
});

test('stale native port cannot clobber active port or leak replies across colliding request IDs', async () => {
  let releaseOldQuery!: (tabs: Record<string, unknown>[]) => void;
  let queryCount = 0;
  const worker = createWorker(new Map(), {
    distinctNativePorts: true,
    tabsQuery: () => {
      queryCount += 1;
      if (queryCount === 1) {
        return new Promise((resolve) => { releaseOldQuery = resolve; });
      }
      return Promise.resolve([{ id: 2, url: 'https://new-port.example/' }]);
    },
  });
  await flushWorkerTasks();
  assert.equal(worker.nativePorts.length, 1);
  const port1 = worker.nativePorts[0];

  // Confirm handshake on port1
  await port1.onMessage.emit({ event: 'relayConfigUnavailable' });
  const runtimeHook = (worker.context as unknown as { chrome: { runtime: { onMessage: { emit: (...args: unknown[]) => Promise<void> } } } }).chrome.runtime.onMessage;
  let state1: Record<string, unknown> | undefined;
  await runtimeHook.emit({ action: 'getConnectionState' }, {}, (res: Record<string, unknown>) => { state1 = res; });
  assert.equal(state1?.nativeState, 'connected');
  assert.equal(state1?.nativeConnected, true);

  // Start slow request id=77 on port1
  const oldReq = port1.onMessage.emit({ id: 77, action: 'queryTabs' });
  await flushWorkerTasks();

  // Disconnect port1 and reconnect to port2
  await port1.onDisconnect.emit();
  await worker.alarmEvent.emit({ name: 'reconnect' });
  assert.equal(worker.nativePorts.length, 2);
  const port2 = worker.nativePorts[1];

  // Port2 is connecting until first host message arrives
  let state2: Record<string, unknown> | undefined;
  await runtimeHook.emit({ action: 'getConnectionState' }, {}, (res: Record<string, unknown>) => { state2 = res; });
  assert.equal(state2?.nativeState, 'connecting');
  assert.equal(state2?.nativeConnected, false);

  // Stale port1 disconnect and message must NOT clobber port2 or confirm handshake
  await port1.onDisconnect.emit();
  await port1.onMessage.emit({ id: 78, action: 'queryTabs' });
  await runtimeHook.emit({ action: 'getConnectionState' }, {}, (res: Record<string, unknown>) => { state2 = res; });
  assert.equal(state2?.nativeState, 'connecting');

  // Resolving port1's slow request id=77 must NOT post to port2
  releaseOldQuery([{ id: 1, url: 'https://stale-port.example/' }]);
  await oldReq;
  assert.equal(port2.messages.find((m) => m.id === 77), undefined, 'stale port1 reply must not leak onto port2');
  assert.equal(port1.messages.find((m) => m.id === 77), undefined, 'disconnected port1 must not send stale reply');

  // Port2 works independently with colliding id=77
  await port2.onMessage.emit({ id: 77, action: 'queryTabs' });
  assert.deepEqual(port2.messages.find((m) => m.id === 77)?.result, [{ id: 2, url: 'https://new-port.example/' }]);
});

test('initial native postMessage throw clears nativePort, schedules reconnect, and falls back to WS', async () => {
  const worker = createWorker(new Map(), {
    nativePostMessageImpl: (msg, portIndex) => {
      if (portIndex === 0 && msg.action === 'getRelayConfig') throw new Error('port disconnected immediately');
    },
  });
  await flushWorkerTasks();
  const runtimeHook = (worker.context as unknown as { chrome: { runtime: { onMessage: { emit: (...args: unknown[]) => Promise<void> } } } }).chrome.runtime.onMessage;
  let state: Record<string, unknown> | undefined;
  await runtimeHook.emit({ action: 'getConnectionState' }, {}, (res: Record<string, unknown>) => { state = res; });
  assert.equal(state?.nativeState, 'disconnected');
  assert.equal(state?.nativeConnected, false);
  assert.equal(worker.alarmState.has('reconnect'), true);
});

test('persistProtectedTabGuards serializes overlapping storage writes after startup completes', async () => {
  const resolvers: Array<() => void> = [];
  const writtenSnapshots: Array<Record<string, number>> = [];
  let holdWrites = false;
  const storage = new Map<string, unknown>([
    ['chromeControllerProtectedTabGuards', { '20': Date.now() + 60_000 }],
  ]);
  const worker = createWorker(storage, {
    storageSetImpl: (values) => {
      if (holdWrites && 'chromeControllerProtectedTabGuards' in values) {
        writtenSnapshots.push(values.chromeControllerProtectedTabGuards as Record<string, number>);
        return new Promise<void>((resolve) => { resolvers.push(resolve); });
      }
      return Promise.resolve();
    },
  });
  // Finish startup so protectedTabGuardsReady is resolved before concurrent writes begin.
  await flushWorkerTasks();
  holdWrites = true;

  // Trigger two genuinely concurrent guard persist calls not blocked by sensitiveActionDepth:
  // tab 10 reservation + tab 20 unprotect via tabRemoved.
  const p1 = worker.nativeOnMessage.emit({ id: 2020, action: 'syntheticSensitiveFailure', tabId: 10, sensitive: true, guardTtlSeconds: 300 });
  const p2 = worker.tabRemoved.emit(20);
  await flushWorkerTasks();
  assert.equal(resolvers.length, 1, 'second concurrent persist must wait in persistGuardsQueue');
  assert.equal(Object.keys(writtenSnapshots[0]).includes('10'), true);
  // Release writes one by one in FIFO order.
  let steps = 0;
  while (resolvers.length > 0 && steps < 10) {
    steps += 1;
    resolvers.shift()!();
    await flushWorkerTasks();
  }
  await Promise.all([p1, p2]);
  const finalMap = storage.get('chromeControllerProtectedTabGuards') as Record<string, number>;
  assert.ok(finalMap['10'] > Date.now(), 'final persisted snapshot must retain tab 10 guard');
  assert.equal(finalMap['20'], undefined, 'final persisted snapshot must reflect tab 20 removal');
  assert.ok(writtenSnapshots.length >= 2, 'both concurrent writes must have executed serially');
});

test('alarm unprotectTab failure sets protectedTabStateUnavailable and locks output', async () => {
  let now = 1_000_000;
  const worker = createWorker(new Map(), { now: () => now });
  await flushWorkerTasks();
  await worker.nativeOnMessage.emit({ id: 2030, action: 'syntheticSensitiveFailure', tabId: 42, sensitive: true, guardTtlSeconds: 1 });
  now += 2_000;
  worker.setStorageWritesFailing(true);
  await worker.alarmEvent.emit({ name: 'protected-tab:42' });
  await worker.nativeOnMessage.emit({ id: 2031, action: 'queryTabs' });
  assert.match(String(worker.nativeMessages.find((m) => m.id === 2031)?.error), /protected-tab state is unavailable/);
});

test('WS fallback keeps reconnect alarm active and closes socket once native handshake confirms', async () => {
  const worker = createWorker(new Map(), { distinctNativePorts: true });
  await flushWorkerTasks();
  const port1 = worker.nativePorts[0];
  await port1.onMessage.emit({
    event: 'relayConfig',
    relay: { instance: 'default', wsPort: 43112, apiKey: TEST_API_KEY, pid: 1, startedAt: new Date().toISOString() },
  });
  await port1.onDisconnect.emit();
  await flushWorkerTasks();
  const ws = worker.sockets[0];
  ws.open();
  assert.equal(worker.alarmState.has('reconnect'), true, 'reconnect alarm must stay armed while on WS fallback');

  // Reconnect alarm must probe connectNative even while WS is OPEN
  await worker.alarmEvent.emit({ name: 'reconnect' });
  assert.equal(worker.nativePorts.length, 2, 'reconnect alarm must probe native even while WS is open');
  assert.equal(ws.readyState, 1, 'WS stays usable until native handshake confirms');

  // Handshake confirmation closes WS and keeps the reconnect alarm
  const port2 = worker.nativePorts[1];
  await port2.onMessage.emit({
    event: 'relayConfig',
    relay: { instance: 'default', wsPort: 43112, apiKey: TEST_API_KEY, pid: 1, startedAt: new Date().toISOString() },
  });
  assert.equal(ws.readyState, 3, 'WS must close once native handshake confirms');
  assert.equal(worker.alarmState.has('reconnect'), true, 'reconnect alarm outlives the handshake');
});

test('captureVideo validates bounds with ?? and aborts immediately on detach, tab close, fatal CDP error, or output lock', async () => {
  const clock = virtualClock();
  const invalidCases = [
    { fps: 0, duration: 1 },
    { fps: -1, duration: 1 },
    { fps: 31, duration: 1 },
    { fps: NaN, duration: 1 },
    { fps: Infinity, duration: 1 },
    { fps: 5, duration: 0 },
    { fps: 5, duration: -1 },
    { fps: 5, duration: 61 },
    { fps: 30, duration: 11 }, // 330 > 300 frames
    { fps: 5, duration: 1, quality: -1 },
    { fps: 5, duration: 1, quality: 101 },
    { fps: 5, duration: 1, quality: NaN },
    { fps: 5, duration: 1, format: 'bmp' },
  ];
  const worker = createWorker(new Map(), { timers: clock });
  await flushWorkerTasks();
  for (let i = 0; i < invalidCases.length; i += 1) {
    const id = 2100 + i;
    await worker.nativeOnMessage.emit({ id, action: 'captureVideo', tabId: 42, ...invalidCases[i] });
    assert.ok(worker.nativeMessages.find((m) => m.id === id)?.error, JSON.stringify(invalidCases[i]));
  }
  assert.equal(worker.debuggerSendCalls(), 0, 'invalid captureVideo params must fail before CDP');

  // quality: 0 is preserved via ?? (not replaced by 80)
  let capturedQuality: unknown;
  const qWorker = createWorker(new Map(), {
    timers: clock,
    debuggerSendCommand: async (_t, method, params) => {
      if (method === 'Page.captureScreenshot') capturedQuality = (params as Record<string, unknown>).quality;
      return { data: 'ok' };
    },
  });
  await timeNativeAction(clock, qWorker, { id: 2150, action: 'captureVideo', tabId: 42, fps: 1, duration: 1, quality: 0 });
  assert.equal(capturedQuality, 0, 'quality: 0 must not fall back to 80');

  // Fatal CDP error aborts immediately
  let fatalCalls = 0;
  const fatalWorker = createWorker(new Map(), {
    timers: clock,
    debuggerSendCommand: async () => {
      fatalCalls += 1;
      throw new Error('Detached while handling command.');
    },
  });
  const fatal = await timeNativeAction(clock, fatalWorker, { id: 2151, action: 'captureVideo', tabId: 42, fps: 10, duration: 5 });
  assert.match(String(fatal.response?.error), /Detached/);
  assert.equal(fatalCalls, 1, 'captureVideo must abort after fatal CDP error');

  // Debugger detach aborts during sleep without waiting for full duration
  const dClock = virtualClock();
  const detachWorker = createWorker(new Map(), {
    timers: dClock,
    debuggerSendCommand: async (_t, method) => {
      if (method === 'Page.captureScreenshot') {
        void detachWorker.debuggerOnDetach.emit({ tabId: 42 }, 'canceled_by_user');
      }
      return { data: 'frame' };
    },
  });
  const detached = await timeNativeAction(dClock, detachWorker, { id: 2152, action: 'captureVideo', tabId: 42, fps: 1, duration: 10 });
  assert.match(String(detached.response?.error), /detached/i);
  assert.equal(detached.elapsed, 0);

  // Tab close aborts immediately
  const rClock = virtualClock();
  const removeWorker = createWorker(new Map(), {
    timers: rClock,
    debuggerSendCommand: async (_t, method) => {
      if (method === 'Page.captureScreenshot') {
        void removeWorker.tabRemoved.emit(42);
      }
      return { data: 'frame' };
    },
  });
  const removed = await timeNativeAction(rClock, removeWorker, { id: 2153, action: 'captureVideo', tabId: 42, fps: 1, duration: 10 });
  assert.match(String(removed.response?.error), /closed|removed/i);
  assert.equal(removed.elapsed, 0);

  // Guard starting mid-capture aborts and withholds frames
  const lClock = virtualClock();
  const lockWorker = createWorker(new Map(), {
    timers: lClock,
    debuggerSendCommand: async (_t, method) => {
      if (method === 'Page.captureScreenshot') {
        void lockWorker.nativeOnMessage.emit({ id: 2155, action: 'syntheticSensitiveFailure', tabId: 99, sensitive: true, guardTtlSeconds: 300 });
      }
      return { data: 'frame' };
    },
  });
  const locked = await timeNativeAction(lClock, lockWorker, { id: 2154, action: 'captureVideo', tabId: 42, fps: 5, duration: 5 });
  assert.match(String(locked.response?.error), /Browser output is locked/);
  assert.equal(locked.response?.result, undefined);
});

test('getConsoleLogs preserves falsy primitives, caps entries, validates timeoutMs with ??, cleans up on detach, and calls Runtime.disable', async () => {
  const clock = virtualClock();
  const cdpMethods: string[] = [];
  const worker = createWorker(new Map(), {
    timers: clock,
    debuggerSendCommand: async (_t, method) => {
      cdpMethods.push(method);
      if (method === 'Runtime.enable') {
        clock.setTimeout(() => {
          void worker.debuggerOnEvent.emit({ tabId: 42 }, 'Runtime.consoleAPICalled', {
            type: 'log',
            args: [
              { value: 0 },
              { value: false },
              { value: '' },
              { value: null },
              { description: 'Symbol(x)' },
            ],
          });
          // Exceed cap (1000)
          for (let i = 0; i < 1050; i += 1) {
            void worker.debuggerOnEvent.emit({ tabId: 42 }, 'Runtime.consoleAPICalled', {
              type: 'log',
              args: [{ value: i }],
            });
          }
        }, 10);
      }
      return {};
    },
  });

  // Invalid timeoutMs rejected
  for (const bad of [-1, NaN, Infinity, MAX_CHROME_WAIT_MS + 1]) {
    await worker.nativeOnMessage.emit({ id: 2200, action: 'getConsoleLogs', tabId: 42, timeoutMs: bad });
  }
  const badReplies = worker.nativeMessages.filter((m) => m.id === 2200);
  assert.equal(badReplies.length, 4);
  assert.ok(badReplies.every((m) => Boolean(m.error)));

  // timeoutMs: 0 does not fall back to 2000ms
  const zeroRes = await timeNativeAction(clock, worker, { id: 2201, action: 'getConsoleLogs', tabId: 42, timeoutMs: 0 });
  assert.equal(zeroRes.elapsed, 0);
  assert.equal(zeroRes.response?.error, undefined);

  cdpMethods.length = 0;
  const res = await timeNativeAction(clock, worker, { id: 2202, action: 'getConsoleLogs', tabId: 42, timeoutMs: 500 });
  assert.equal(res.response?.error, undefined);
  const logs = res.response?.result.logs as Array<{ arguments: unknown[] }>;
  assert.deepEqual(logs[0].arguments, [0, false, '', null, 'Symbol(x)']);
  assert.equal(logs.length, 1000);
  assert.equal(res.response?.result.count, 1000);
  assert.equal(res.response?.result.truncated, true);
  assert.ok(cdpMethods.includes('Runtime.disable'), 'Runtime.disable must be called in finally');

  // Early cleanup on debugger detach
  const dClock = virtualClock();
  const dMethods: string[] = [];
  const dWorker = createWorker(new Map(), {
    timers: dClock,
    debuggerSendCommand: async (_t, method) => {
      dMethods.push(method);
      if (method === 'Runtime.enable') {
        dClock.setTimeout(() => { void dWorker.debuggerOnDetach.emit({ tabId: 42 }, 'target_closed'); }, 10);
      }
      return {};
    },
  });
  const dRes = await timeNativeAction(dClock, dWorker, { id: 2203, action: 'getConsoleLogs', tabId: 42, timeoutMs: 10000 });
  assert.equal(dRes.elapsed, 10, 'getConsoleLogs must finish immediately on debugger detach');
  assert.ok(!dMethods.includes('Runtime.disable'), 'skip Runtime.disable after detach');

  // Early cleanup on tab close
  const tClock = virtualClock();
  const tWorker = createWorker(new Map(), {
    timers: tClock,
    debuggerSendCommand: async (_t, method) => {
      if (method === 'Runtime.enable') {
        tClock.setTimeout(() => { void tWorker.tabRemoved.emit(42); }, 15);
      }
      return {};
    },
  });
  const tRes = await timeNativeAction(tClock, tWorker, { id: 2204, action: 'getConsoleLogs', tabId: 42, timeoutMs: 10000 });
  assert.equal(tRes.elapsed, 15, 'getConsoleLogs must finish immediately on tab close');
});

test('runBatch enforces non-empty batch and MAX_BATCH = 50', async () => {
  const empty = await nativeBatchResponse({ actions: [] });
  assert.match(String(empty?.error), /at least one/i);
  const tooMany = await nativeBatchResponse({ actions: Array.from({ length: 51 }, () => ({ action: 'queryTabs' })) });
  assert.match(String(tooMany?.error), /50/);
});

test('top-level sendCommand blocks disallowed cookie, file-upload, and browser-close CDP methods', async () => {
  const denied = [
    'Network.getAllCookies',
    'Network.getCookies',
    'Network.setCookie',
    'Network.setCookies',
    'Network.deleteCookies',
    'Network.clearBrowserCookies',
    'Storage.getCookies',
    'Storage.setCookies',
    'Storage.clearCookies',
    'DOM.setFileInputFiles',
    'Browser.close',
    'Browser.crash',
  ];
  const worker = createWorker(new Map());
  await flushWorkerTasks();
  for (let i = 0; i < denied.length; i += 1) {
    const id = 2300 + i;
    await worker.nativeOnMessage.emit({ id, action: 'sendCommand', tabId: 42, method: denied[i] });
    assert.match(String(worker.nativeMessages.find((m) => m.id === id)?.error), /not allowed/i, denied[i]);
  }
  assert.equal(worker.debuggerSendCalls(), 0);
  assert.deepEqual(worker.chromeTouches(), []);
});

test('setControlledTab passes tab info, avoids phantom tabId on failure, and serializes attach/detach', async () => {
  const sentMessages: Array<Record<string, unknown>> = [];
  const worker = createWorker(new Map(), {
    tabsGet: async (tabId) => {
      if (tabId === 999) throw new Error('No tab with id: 999');
      return { id: tabId, windowId: 3, title: 'Docs', url: 'https://example.com/docs', active: true };
    },
    tabsSendMessage: async (_tabId, msg) => {
      sentMessages.push(msg);
      return { success: true };
    },
  });
  await flushWorkerTasks();

  await worker.nativeOnMessage.emit({ id: 2400, action: 'selectTab', tabId: 999, activate: false });
  assert.ok(worker.nativeMessages.find((m) => m.id === 2400)?.error);
  await worker.nativeOnMessage.emit({ id: 2401, action: 'getOverlayState' });
  assert.deepEqual((worker.nativeMessages.find((m) => m.id === 2401)?.result as { controlledTabIds: number[] } | undefined)?.controlledTabIds, []);

  await worker.nativeOnMessage.emit({ id: 2402, action: 'selectTab', tabId: 44, activate: false });
  const stateMsg = sentMessages.find((m) => m.action === 'setControllerState' && m.selected === true);
  assert.deepEqual(structuredClone(stateMsg?.tab), {
    tabId: 44,
    title: 'Docs',
    url: 'https://example.com/docs',
    active: true,
    windowId: 3,
  });

  // Serialized attach/detach ordering
  const order: string[] = [];
  let releaseAttach!: () => void;
  const sWorker = createWorker(new Map(), {
    debuggerAttach: async () => {
      order.push('attach-start');
      await new Promise<void>((resolve) => { releaseAttach = resolve; });
      order.push('attach-end');
    },
    debuggerDetach: async () => {
      order.push('detach-start');
      order.push('detach-end');
    },
  });
  await flushWorkerTasks();
  const a = sWorker.nativeOnMessage.emit({ id: 2403, action: 'attachDebugger', tabId: 55 });
  await flushWorkerTasks();
  const d = sWorker.nativeOnMessage.emit({ id: 2404, action: 'detachDebugger', tabId: 55 });
  await flushWorkerTasks();
  assert.deepEqual(order, ['attach-start'], 'detach must wait for in-flight attach');
  releaseAttach();
  await Promise.all([a, d]);
  assert.deepEqual(order, ['attach-start', 'attach-end', 'detach-start', 'detach-end']);
});

test('HUD typing visualization never forwards raw typed text from background worker', async () => {
  const visualDetails: string[] = [];
  const clock = virtualClock();
  const worker = createWorker(new Map(), {
    timers: clock,
    tabsSendMessage: async (_tabId, msg) => {
      if (msg.action === 'visualizeAction') visualDetails.push(String(msg.detail ?? ''));
      return { success: true };
    },
  });
  await timeNativeAction(clock, worker, {
    id: 2450,
    action: 'sendCommand',
    tabId: 42,
    method: 'Input.insertText',
    commandParams: { text: 's3cr3t', animateTyping: true, typingDelayMs: 12, typingJitterMs: 0, sound: false },
  });
  await worker.nativeOnMessage.emit({
    id: 2451,
    action: 'sendCommand',
    tabId: 42,
    method: 'Input.insertText',
    commandParams: { text: 'top-secret-password' },
  });
  await worker.nativeOnMessage.emit({
    id: 2452,
    action: 'sendCommand',
    tabId: 42,
    method: 'Input.dispatchKeyEvent',
    commandParams: { type: 'keyDown', text: 'P', key: 'P' },
  });
  const combined = visualDetails.join('|');
  assert.doesNotMatch(combined, /s3cr3t|top-secret-password|P/);
});

test('background stores and returns overlayHidden and sanitized hudPosition via runtime messaging', async () => {
  const shared = new Map<string, unknown>();
  const worker = createWorker(shared);
  await flushWorkerTasks();
  const runtimeHook = (worker.context as unknown as { chrome: { runtime: { onMessage: { emit: (...args: unknown[]) => Promise<void> } } } }).chrome.runtime.onMessage;
  let res: Record<string, unknown> | undefined;
  await runtimeHook.emit({ action: 'setOverlayHidden', hidden: true }, {}, (r: Record<string, unknown>) => { res = r; });
  assert.equal(res?.success, true);
  assert.equal(res?.hidden, true);
  await runtimeHook.emit({ action: 'setHudPosition', left: '120px', top: '240px' }, {}, (r: Record<string, unknown>) => { res = r; });
  assert.equal(res?.success, true);
  await runtimeHook.emit({ action: 'setHudPosition', left: 'expression(alert(1))', top: '10px' }, {}, (r: Record<string, unknown>) => { res = r; });
  assert.equal(res?.success, false);
  await runtimeHook.emit({ action: 'getOverlayState' }, {}, (r: Record<string, unknown>) => { res = r; });
  assert.equal(res?.overlayHidden, true);
  assert.deepEqual(structuredClone(res?.hudPosition), { left: '120px', top: '240px' });

  // Simulate MV3 cold restart with delayed storage.session.get for overlay prefs.
  let resolvePrefs: ((v: Record<string, unknown>) => void) | null = null;
  const coldWorker = createWorker(shared, {
    storageGetImpl: async (keys) => {
      if (Array.isArray(keys) && keys.includes('chromeControllerOverlayHidden')) {
        return new Promise((resolve) => { resolvePrefs = resolve; });
      }
      return undefined;
    },
  });
  const coldHook = (coldWorker.context as unknown as { chrome: { runtime: { onMessage: { emit: (...args: unknown[]) => Promise<void> } } } }).chrome.runtime.onMessage;
  const coldReplies: Array<Record<string, unknown>> = [];
  const getPromise = coldHook.emit({ action: 'getOverlayState' }, {}, (r: Record<string, unknown>) => { coldReplies.push(r); });
  await flushWorkerTasks();
  assert.equal(coldReplies.length, 0, 'getOverlayState must await overlayPrefsReady on cold start');
  // Concurrent setOverlayHidden + setHudPosition while startup restore is pending must NOT be clobbered.
  let setRes: Record<string, unknown> | undefined;
  let posRes: Record<string, unknown> | undefined;
  const setPromise = coldHook.emit({ action: 'setOverlayHidden', hidden: false }, {}, (r: Record<string, unknown>) => { setRes = r; });
  const posPromise = coldHook.emit({ action: 'setHudPosition', left: '50px', top: '60px' }, {}, (r: Record<string, unknown>) => { posRes = r; });
  await flushWorkerTasks();
  resolvePrefs!({
    chromeControllerOverlayHidden: true,
    chromeControllerHudPosition: { left: '120px', top: '240px' },
  });
  await Promise.all([getPromise, setPromise, posPromise]);
  await flushWorkerTasks();
  assert.equal(setRes?.hidden, false);
  assert.deepEqual(structuredClone(posRes?.hudPosition), { left: '50px', top: '60px' });
  assert.equal(coldReplies[0]?.overlayHidden, false, 'dirty local write must win over stale startup restore');
  assert.deepEqual(structuredClone(coldReplies[0]?.hudPosition), { left: '50px', top: '60px' }, 'dirty hudPosition must win over stale startup restore');
});

test('getConsoleLogs captures buffered Runtime.enable events, refcounts Runtime.disable, enforces byte cap, and rejects mid-lock', async () => {
  const clock = virtualClock();
  let disableCount = 0;
  let enableCount = 0;
  const worker = createWorker(new Map(), {
    timers: clock,
    debuggerSendCommand: async (_t, method) => {
      if (method === 'Runtime.enable') {
        enableCount += 1;
        // Flush a buffered console event synchronously BEFORE Runtime.enable resolves!
        void worker.debuggerOnEvent.emit({ tabId: 42 }, 'Runtime.consoleAPICalled', {
          type: 'log',
          args: [{ value: 'buffered-before-enable' }],
        });
      }
      if (method === 'Runtime.disable') {
        disableCount += 1;
      }
      return {};
    },
  });
  await flushWorkerTasks();
  const c1 = timeNativeAction(clock, worker, { id: 2501, action: 'getConsoleLogs', tabId: 42, timeoutMs: 200 });
  const c2 = timeNativeAction(clock, worker, { id: 2502, action: 'getConsoleLogs', tabId: 42, timeoutMs: 500 });
  const [r1, r2] = await Promise.all([c1, c2]);
  assert.equal(enableCount, 2);
  assert.equal(disableCount, 1, 'Runtime.disable must only fire when the last concurrent listener exits');
  const logs1 = r1.response?.result.logs as Array<{ arguments: unknown[] }>;
  assert.equal(logs1[0].arguments[0], 'buffered-before-enable');
  assert.equal(r2.response?.error, undefined);

  // Byte cap (MAX_CONSOLE_LOG_BYTES = 1 MiB) marks truncated: true
  const bClock = virtualClock();
  const bWorker = createWorker(new Map(), {
    timers: bClock,
    debuggerSendCommand: async (_t, method) => {
      if (method === 'Runtime.enable') {
        for (let i = 0; i < 4; i += 1) {
          void bWorker.debuggerOnEvent.emit({ tabId: 42 }, 'Runtime.consoleAPICalled', {
            type: 'log',
            args: [{ value: 'X'.repeat(400 * 1024) }],
          });
        }
      }
      return {};
    },
  });
  const bRes = await timeNativeAction(bClock, bWorker, { id: 2503, action: 'getConsoleLogs', tabId: 42, timeoutMs: 50 });
  assert.equal(bRes.response?.result.truncated, true);
  assert.ok((bRes.response?.result.count as number) <= 2);

  // Mid-collection browserOutputLock fails closed
  const lClock = virtualClock();
  const lWorker = createWorker(new Map(), {
    timers: lClock,
    debuggerSendCommand: async (_t, method) => {
      if (method === 'Runtime.enable') {
        lClock.setTimeout(() => {
          void lWorker.nativeOnMessage.emit({ id: 2505, action: 'syntheticSensitiveFailure', tabId: 99, sensitive: true, guardTtlSeconds: 60 });
          void lWorker.debuggerOnEvent.emit({ tabId: 42 }, 'Runtime.consoleAPICalled', { type: 'log', args: [{ value: 'leaked' }] });
        }, 10);
      }
      return {};
    },
  });
  const lRes = await timeNativeAction(lClock, lWorker, { id: 2504, action: 'getConsoleLogs', tabId: 42, timeoutMs: 500 });
  assert.match(String(lRes.response?.error), /locked/i);
});

test('cleanupManagedTabs re-checks output lock, captureVideo rejects zero frames, and sensitive sendCommand skips HUD', async () => {
  let removed: number[] = [];
  const cWorker = createWorker(new Map(), {
    tabGroupsQuery: async () => {
      await cWorker.nativeOnMessage.emit({ id: 2600, action: 'syntheticSensitiveFailure', tabId: 77, sensitive: true, guardTtlSeconds: 60 });
      return [{ id: 1, title: 'AI Tool' }];
    },
    tabsQuery: async () => [{ id: 77, groupId: 1 }],
    tabsRemove: async (ids) => { removed = Array.isArray(ids) ? ids : [ids]; },
  });
  await flushWorkerTasks();
  await cWorker.nativeOnMessage.emit({ id: 2601, action: 'cleanupManagedTabs', closeTabs: true });
  assert.match(String(cWorker.nativeMessages.find((m) => m.id === 2601)?.error), /locked/i);
  assert.equal(removed.length, 0, 'cleanupManagedTabs must not remove tabs after output lock activates');

  const vWorker = createWorker(new Map());
  await flushWorkerTasks();
  await vWorker.nativeOnMessage.emit({ id: 2602, action: 'captureVideo', tabId: 42, fps: 0.1, duration: 1 });
  assert.match(String(vWorker.nativeMessages.find((m) => m.id === 2602)?.error), /between 1 and 300/i);

  const hudMessages: string[] = [];
  const sWorker = createWorker(new Map(), {
    tabsSendMessage: async (_id, msg) => {
      if (msg.action === 'visualizeAction') hudMessages.push(String(msg.type));
      return { success: true };
    },
  });
  await flushWorkerTasks();
  await sWorker.nativeOnMessage.emit({
    id: 2603,
    action: 'sendCommand',
    tabId: 42,
    sensitive: true,
    method: 'Input.insertText',
    commandParams: { text: 'secret', animateTyping: false },
  });
  assert.equal(hudMessages.length, 0, 'sensitive sendCommand must not emit visualizeAction to light DOM');
});

test('independent clients cannot interleave page actions on a tab held by a batch', async () => {
  const cdp = cdpRecorder();
  const hold = cdp.hold('slow-read');
  const worker = createWorker(new Map(), { debuggerSendCommand: cdp.send });
  await flushWorkerTasks();
  const socket = await openRelayBesideNative(worker);
  const read = (tabId: number, expression: string) => ({ action: 'evaluateOnPage', tabId, expression });
  const send = (id: number, tabId: number, expression: string) =>
    worker.nativeOnMessage.emit({ id, ...read(tabId, expression) });
  const batch = socket.onmessage?.({ data: JSON.stringify({
    id: 81, action: 'batch', mode: 'sequential', commands: [read(42, 'slow-read'), read(43, 'later')],
  }) });
  await flushWorkerTasks();
  assert.deepEqual(cdp.evaluated(), ['slow-read']);
  await send(82, 42, 'conflict');
  await worker.nativeOnMessage.emit({ id: 83, action: 'batch', actions: [read(44, 'partial'), read(43, 'collision')] });
  await send(84, 44, 'independent');
  assert.deepEqual(cdp.evaluated(), ['slow-read', 'independent']);
  for (const id of [82, 83]) assert.match(String(worker.nativeMessages.find(m => m.id === id)?.error), /Not started: tab is busy/);
  hold.resolve({});
  await batch;
  assert.equal(relayReply(socket, 81)?.result.success, true);
  await send(85, 42, 'again');
  assert.deepEqual(cdp.evaluated(), ['slow-read', 'independent', 'later', 'again']);
});

test('a failed native command releases its tab for the next client', async () => {
  const cdp = cdpRecorder();
  const hold = cdp.hold('failed');
  const worker = createWorker(new Map(), { debuggerSendCommand: cdp.send });
  await flushWorkerTasks();
  const read = (id: number, expression: string) =>
    worker.nativeOnMessage.emit({ id, action: 'evaluateOnPage', tabId: 42, expression });
  const first = read(91, 'failed');
  await flushWorkerTasks();
  await read(92, 'conflict');
  assert.match(String(worker.nativeMessages.find(m => m.id === 92)?.error), /Not started: tab is busy/);
  hold.reject(new Error('page gone'));
  await first;
  await read(93, 'retry');
  assert.match(String(worker.nativeMessages.find(m => m.id === 91)?.error), /page gone/);
  assert.deepEqual(cdp.evaluated(), ['failed', 'retry']);
});

test('a parallel native batch keeps every tab until the final command settles, even after failure', async () => {
  const cdp = cdpRecorder();
  const failure = cdp.hold('fail');
  const pending = cdp.hold('pending');
  const worker = createWorker(new Map(), { debuggerSendCommand: cdp.send });
  await flushWorkerTasks();
  const socket = await openRelayBesideNative(worker);
  const batch = worker.nativeOnMessage.emit({ id: 94, action: 'batch', mode: 'parallel', actions: [
    { action: 'evaluateOnPage', tabId: 42, expression: 'fail' },
    { action: 'evaluateOnPage', tabId: 43, expression: 'pending' },
  ] });
  await flushWorkerTasks();
  failure.reject(new Error('failed'));
  await flushWorkerTasks();
  const screenshot = { action: 'captureScreenshot', tabId: 42 };
  for (const request of [screenshot, { action: 'batch', actions: [screenshot] }, { action: 'cleanupManagedTabs', closeTabs: true }]) {
    const id = socket.sent.length + 100;
    await socket.onmessage?.({ data: JSON.stringify({ id, ...request }) });
    assert.match(relayReply(socket, id)?.error, /Not started: tab is busy/);
  }
  assert.equal(cdp.screenshots(), 0);
  pending.resolve({});
  await batch;
  assert.equal((worker.nativeMessages.find(m => m.id === 94)?.result as {success: boolean}).success, false);
  await worker.nativeOnMessage.emit({ id: 95, ...screenshot });
  assert.equal(cdp.screenshots(), 1);
});

test('a detach cannot interrupt a page command and cleanup excludes new page actions', async () => {
  const cdp = cdpRecorder();
  const pending = cdp.hold('pending');
  const worker = createWorker(new Map(), { debuggerSendCommand: cdp.send });
  await flushWorkerTasks();
  const run = (id: number, action: string) => worker.nativeOnMessage.emit({ id, action, tabId: 42 });
  const first = worker.nativeOnMessage.emit({ id: 96, action: 'evaluateOnPage', tabId: 42, expression: 'pending' });
  await flushWorkerTasks();
  await run(97, 'detachDebugger');
  assert.match(String(worker.nativeMessages.find(m => m.id === 97)?.error), /Not started: tab is busy/);
  pending.resolve({});
  await first;
  const cleanup = worker.nativeOnMessage.emit({ id: 98, action: 'cleanupManagedTabs' });
  const second = run(99, 'captureScreenshot');
  await Promise.all([cleanup, second]);
  assert.match(String(worker.nativeMessages.find(m => m.id === 99)?.error), /Not started: tab is busy/);
  assert.equal(cdp.screenshots(), 0);
  await run(100, 'captureScreenshot');
  assert.equal(cdp.screenshots(), 1);
});

// Chrome does not run an installed extension's worker when the browser starts. It wakes the
// worker only for an event the worker listens to. A browser that starts without a web page sends
// runtime.onStartup at once; the alarm is the slower second way. See
// docs/leanings/2027-01-02-extension-stays-asleep-after-chrome-restart.md.
test('a Chrome start with no web page open wakes the worker and connects it once', async () => {
  const beforeRestart = createWorker(new Map());
  // Checked before any await: Chrome ignores a listener that is registered later.
  assert.equal(beforeRestart.startupEvent.hasListeners(), true,
    'no runtime.onStartup listener: Chrome leaves the worker asleep and the host is never started');

  const afterRestart = createWorker(new Map());
  await afterRestart.startupEvent.emit();
  await flushWorkerTasks();
  assert.equal(afterRestart.nativeConnects(), 1, 'the start must not open a second native port');
});

// A worker that dies takes its native port with it, so its own onDisconnect never runs. With no
// other event, only an alarm that was already set wakes the next worker.
test('a worker that dies while connected leaves an alarm that reconnects the next one', async () => {
  for (const event of ['relayConfig', 'relayConfigUnavailable']) {
    const alarmState = new Map<string, Record<string, unknown>>();
    const storage = new Map<string, unknown>();
    const connected = createWorker(storage, { alarmState });
    await flushWorkerTasks();
    await connected.nativeOnMessage.emit(event === 'relayConfig' ? {
      event,
      relay: { instance: 'default', wsPort: 43112, apiKey: TEST_API_KEY, pid: 1, startedAt: new Date().toISOString() },
    } : { event });
    await flushWorkerTasks();

    const assertAlarmIsSet = (when: string) => {
      const period = Number(alarmState.get('reconnect')?.periodInMinutes);
      assert.ok(period > 0 && period <= 1, `${event}: no repeating alarm ${when}, so nothing wakes the next worker`);
    };
    assertAlarmIsSet('after the handshake');
    await connected.nativeOnMessage.emit({ id: 1, action: 'queryTabs' });
    await flushWorkerTasks();
    assertAlarmIsSet('after an ordinary request');
    await connected.alarmEvent.emit({ name: 'reconnect' });
    await flushWorkerTasks();
    assertAlarmIsSet('after it fired while connected');
    assert.equal(connected.nativeConnects(), 1, `${event}: the alarm must not open a second port while connected`);

    const next = createWorker(storage, { alarmState });
    await next.alarmEvent.emit({ name: 'reconnect' });
    await flushWorkerTasks();
    assert.equal(next.nativeConnects(), 1, `${event}: the woken worker must not connect twice`);
  }
});

test('a worker that dies before the host answers also leaves the reconnect alarm', async () => {
  const worker = createWorker(new Map());
  await flushWorkerTasks();
  assert.equal(worker.alarmState.has('reconnect'), true);
});
