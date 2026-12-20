/**
 * Integration tests for the Pi extension (src/index.ts) via its single Rust binary bridge.
 *
 * Drives a real loopback HTTP relay server and live Rust CLI bridge calls
 * without monkey-patching global.fetch.
 *
 * Run: npx tsx --test src/index.test.ts
 */

import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import type { ExtensionAPI } from '@earendil-works/pi-coding-agent';
import {
  installedChromeControllerBinary,
  resolveChromeControllerBinary,
} from '../scripts/binary-path.js';
import chromeControllerPiExtension, { resolveBinary } from './index.ts';

const TEST_API_KEY = 'test-key-0123456789abcdef01234567';
const ENV_KEYS = [
  'CHROME_CONTROLLER_URL',
  'CHROME_CONTROLLER_API_KEY',
  'CHROME_CONTROLLER_SOCKET',
  'CHROME_CONTROLLER_INSTANCE',
  'CHROME_CONTROLLER_ALLOW_RELAY',
  'HTTP_PORT',
] as const;

const savedEnv = Object.fromEntries(ENV_KEYS.map((k) => [k, process.env[k]]));

test.beforeEach(() => {
  for (const key of ENV_KEYS) delete process.env[key];
  // Point IPC at a path that cannot exist so relay tests never touch a live native host.
  process.env.CHROME_CONTROLLER_SOCKET = `/nonexistent/chrome-controller-index-test-${process.pid}.sock`;
  process.env.CHROME_CONTROLLER_INSTANCE = `pi-index-test-${process.pid}`;
  process.env.CHROME_CONTROLLER_API_KEY = TEST_API_KEY;
});

test.after(() => {
  for (const key of ENV_KEYS) {
    if (savedEnv[key] === undefined) delete process.env[key];
    else process.env[key] = savedEnv[key];
  }
});

interface MockTool {
  name: string;
  execute: (...args: unknown[]) => Promise<unknown>;
}

interface MockPI {
  tools: Record<string, MockTool>;
  registerTool(tool: MockTool): void;
}

function makeMockPi(): MockPI {
  const tools: Record<string, MockTool> = {};
  return {
    tools,
    registerTool(tool: MockTool) {
      tools[tool.name] = tool;
    },
  };
}

type CapturedRelayRequest = {
  method: string;
  url: string;
  body: Record<string, unknown> | undefined;
};

async function withRelayServer<T>(
  handler: (req: CapturedRelayRequest) => { status?: number; body: unknown },
  fn: (requests: CapturedRelayRequest[]) => Promise<T>,
): Promise<T> {
  const requests: CapturedRelayRequest[] = [];
  const server = http.createServer((req, res) => {
    const chunks: Buffer[] = [];
    req.on('data', (chunk: Buffer) => chunks.push(chunk));
    req.on('end', () => {
      const raw = Buffer.concat(chunks).toString('utf8');
      const parsedBody = raw ? (JSON.parse(raw) as Record<string, unknown>) : undefined;
      const entry: CapturedRelayRequest = {
        method: req.method ?? 'GET',
        url: req.url ?? '/',
        body: parsedBody,
      };
      requests.push(entry);
      const reply = handler(entry);
      res.writeHead(reply.status ?? 200, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify(reply.body));
    });
  });
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
  const addr = server.address() as { port: number };
  process.env.CHROME_CONTROLLER_URL = `http://127.0.0.1:${addr.port}`;
  try {
    return await fn(requests);
  } finally {
    await new Promise<void>((resolve) => server.close(() => resolve()));
  }
}

test('extension registers all expected tools', () => {
  const pi = makeMockPi();
  chromeControllerPiExtension(pi as unknown as ExtensionAPI);
  const expected = [
    'chrome_controller_health',
    'chrome_query_tabs',
    'chrome_create_tab',
    'chrome_select_tab',
    'chrome_release_tab',
    'chrome_cleanup_ai_tabs',
    'chrome_mouse',
    'chrome_type_text',
    'chrome_batch',
    'chrome_screenshot',
    'chrome_capture_video',
    'chrome_evaluate',
    'chrome_extract_content',
    'chrome_extract_regions',
    'chrome_console_logs',
    'chrome_click',
    'chrome_fill',
    'chrome_select_option',
    'chrome_snapshot_elements',
    'chrome_get_page_errors',
  ];
  for (const name of expected) {
    assert.ok(name in pi.tools, `Missing tool: ${name}`);
  }
});

test('chrome_controller_health calls /health endpoint', async () => {
  const pi = makeMockPi();
  chromeControllerPiExtension(pi as unknown as ExtensionAPI);

  await withRelayServer(
    () => ({ body: { success: true, extensionConnected: true } }),
    async (requests) => {
      const result = (await pi.tools['chrome_controller_health'].execute(
        'call_1',
        {},
        undefined,
      )) as { content: Array<{ text: string }> };
      assert.equal(requests[0].method, 'GET');
      assert.equal(requests[0].url, '/health');
      assert.ok(result.content[0].text.includes('extensionConnected'));
    },
  );
});

test('relay mode rejects non-loopback controller URLs before HTTP', async () => {
  const pi = makeMockPi();
  chromeControllerPiExtension(pi as unknown as ExtensionAPI);
  process.env.CHROME_CONTROLLER_URL = 'https://attacker.example';
  await assert.rejects(
    () => pi.tools['chrome_controller_health'].execute('call-remote', {}, undefined),
    /loopback URL/,
  );
});

test('chrome_query_tabs returns short response by default and full when requested', async () => {
  const pi = makeMockPi();
  chromeControllerPiExtension(pi as unknown as ExtensionAPI);

  await withRelayServer(
    () => ({
      body: {
        success: true,
        result: [
          {
            id: 1,
            title: 'Tab 1',
            url: 'http://example.com',
            active: true,
            windowId: 1,
            width: 800,
            height: 600,
            extra: 'data',
          },
        ],
      },
    }),
    async () => {
      const resultShort = (await pi.tools['chrome_query_tabs'].execute(
        'call_1',
        {},
        undefined,
      )) as { content: Array<{ text: string }> };
      const shortData = JSON.parse(resultShort.content[0].text) as {
        result: Array<Record<string, unknown>>;
      };
      assert.deepEqual(shortData.result[0], {
        id: 1,
        title: 'Tab 1',
        url: 'http://example.com',
        active: true,
        windowId: 1,
      });
      assert.equal('width' in shortData.result[0], false);

      const resultFull = (await pi.tools['chrome_query_tabs'].execute(
        'call_2',
        { mode: 'full' },
        undefined,
      )) as { content: Array<{ text: string }> };
      const fullData = JSON.parse(resultFull.content[0].text) as {
        result: Array<Record<string, unknown>>;
      };
      assert.ok('width' in fullData.result[0]);
      assert.ok('extra' in fullData.result[0]);
    },
  );
});

test('chrome_screenshot saves PNG, JPEG, WebP, and nested data files', async () => {
  const pi = makeMockPi();
  chromeControllerPiExtension(pi as unknown as ExtensionAPI);
  const createdFiles: string[] = [];

  try {
    await withRelayServer(
      () => ({
        body: {
          success: true,
          result: {
            success: true,
            data: { data: Buffer.from('mock_image_data').toString('base64') },
            format: 'png',
          },
        },
      }),
      async () => {
        const res = (await pi.tools['chrome_screenshot'].execute(
          'call_1',
          { tabId: 123 },
          undefined,
        )) as { content: Array<{ text: string }> };
        const parsed = JSON.parse(res.content[0].text) as { success: boolean; path: string };
        createdFiles.push(path.dirname(parsed.path));
        assert.equal(parsed.success, true);
        const expectedPrefix = path.join(os.tmpdir(), 'chrome-controller-shot-');
        assert.ok(
          parsed.path.startsWith(expectedPrefix),
          `expected screenshot path under ${expectedPrefix}, got ${parsed.path}`,
        );
        assert.match(path.basename(parsed.path), /^browser_last_screenshot_\d+\.png$/);
        if (process.platform !== 'win32') {
          assert.equal(fs.statSync(path.dirname(parsed.path)).mode & 0o777, 0o700);
          assert.equal(fs.statSync(parsed.path).mode & 0o777, 0o600);
        }
        assert.equal(fs.readFileSync(parsed.path, 'utf8'), 'mock_image_data');
      },
    );

    await withRelayServer(
      () => ({
        body: {
          success: true,
          result: { data: Buffer.from('img').toString('base64'), format: 'jpeg' },
        },
      }),
      async () => {
        const res = (await pi.tools['chrome_screenshot'].execute(
          'call_2',
          { tabId: 1, format: 'jpeg', quality: 85 },
          undefined,
        )) as { content: Array<{ text: string }> };
        const parsed = JSON.parse(res.content[0].text) as { path: string };
        createdFiles.push(path.dirname(parsed.path));
        assert.ok(parsed.path.endsWith('.jpg'));
        assert.equal(fs.readFileSync(parsed.path, 'utf8'), 'img');
      },
    );

    await withRelayServer(
      () => ({
        body: {
          success: true,
          result: { data: { data: Buffer.from('nested').toString('base64') }, format: 'webp' },
        },
      }),
      async () => {
        const res = (await pi.tools['chrome_screenshot'].execute(
          'call_3',
          { tabId: 1, format: 'webp' },
          undefined,
        )) as { content: Array<{ text: string }> };
        const parsed = JSON.parse(res.content[0].text) as { path: string };
        createdFiles.push(path.dirname(parsed.path));
        assert.ok(parsed.path.endsWith('.webp'));
        assert.equal(fs.readFileSync(parsed.path, 'utf8'), 'nested');
      },
    );
  } finally {
    for (const p of createdFiles) {
      fs.rmSync(p, { recursive: true, force: true });
    }
  }
});

test('chrome_evaluate truncates large strings by default, respects untruncated, and forwards options', async () => {
  const pi = makeMockPi();
  chromeControllerPiExtension(pi as unknown as ExtensionAPI);
  const largeString = 'x'.repeat(60000);

  await withRelayServer(
    () => ({ body: { success: true, result: { result: { type: 'string', value: largeString } } } }),
    async (requests) => {
      const truncated = (await pi.tools['chrome_evaluate'].execute(
        'call_1',
        { tabId: 123, expression: 'document.body.innerHTML' },
        undefined,
      )) as { content: Array<{ text: string }> };
      const p1 = JSON.parse(truncated.content[0].text) as { result: { result: { value: string } } };
      assert.ok(p1.result.result.value.includes('[TRUNCATED'));
      assert.ok(p1.result.result.value.length < 60000);

      const full = (await pi.tools['chrome_evaluate'].execute(
        'call_2',
        { tabId: 123, expression: 'document.body.innerHTML', untruncated: true },
        undefined,
      )) as { content: Array<{ text: string }> };
      const p2 = JSON.parse(full.content[0].text) as { result: { result: { value: string } } };
      assert.equal(p2.result.result.value.length, 60000);
      assert.ok(!p2.result.result.value.includes('[TRUNCATED'));

      await pi.tools['chrome_evaluate'].execute(
        'call_3',
        { tabId: 1, expression: 'x', returnByValue: false, awaitPromise: false },
        undefined,
      );
      assert.equal(requests[2].body?.returnByValue, false);
      assert.equal(requests[2].body?.awaitPromise, false);
    },
  );
});

test('chrome_mouse builds expected debugger sequences for click, move, press, release', async () => {
  const pi = makeMockPi();
  chromeControllerPiExtension(pi as unknown as ExtensionAPI);

  await withRelayServer(
    () => ({ body: { success: true, result: {} } }),
    async (requests) => {
      await pi.tools['chrome_mouse'].execute('c1', { tabId: 5, type: 'click', x: 100, y: 200 }, undefined);
      await pi.tools['chrome_mouse'].execute('c2', { tabId: 1, type: 'move', x: 0, y: 0 }, undefined);
      await pi.tools['chrome_mouse'].execute('c3', { tabId: 1, type: 'press', x: 10, y: 20 }, undefined);
      await pi.tools['chrome_mouse'].execute('c4', { tabId: 1, type: 'release', x: 10, y: 20 }, undefined);
      await pi.tools['chrome_mouse'].execute(
        'c5',
        { tabId: 1, type: 'click', x: 50, y: 50, button: 'right' },
        undefined,
      );

      const clickActions = requests[0].body?.actions as Array<{ action?: string }>;
      assert.equal(requests[0].body?.mode, 'sequential');
      assert.equal(clickActions.length, 4);
      assert.equal(clickActions[0].action, 'ensureDebugger');

      const moveActions = requests[1].body?.actions as Array<{ commandParams: Record<string, unknown> }>;
      assert.equal(moveActions.length, 2);
      assert.equal(moveActions[1].commandParams.type, 'mouseMoved');
      assert.equal(moveActions[1].commandParams.button, 'none');

      const pressActions = requests[2].body?.actions as Array<{ commandParams: Record<string, unknown> }>;
      assert.equal(pressActions.length, 2);
      assert.equal(pressActions[1].commandParams.type, 'mousePressed');

      const releaseActions = requests[3].body?.actions as Array<{ commandParams: Record<string, unknown> }>;
      assert.equal(releaseActions.length, 2);
      assert.equal(releaseActions[1].commandParams.type, 'mouseReleased');

      const rightClickActions = requests[4].body?.actions as Array<{ commandParams: Record<string, unknown> }>;
      assert.equal(rightClickActions[rightClickActions.length - 1].commandParams.type, 'mouseReleased');
      assert.equal(rightClickActions[rightClickActions.length - 1].commandParams.button, 'right');
    },
  );
});

test('chrome_batch forwards action/mode and stamps wait onto timed batch items', async () => {
  const pi = makeMockPi();
  chromeControllerPiExtension(pi as unknown as ExtensionAPI);

  await withRelayServer(
    () => ({ body: { success: true, result: {} } }),
    async (requests) => {
      await pi.tools['chrome_batch'].execute(
        'c1',
        { mode: 'parallel', actions: [{ action: 'queryTabs' }, { action: 'createTab', url: 'https://example.com' }] },
        undefined,
      );
      assert.equal(requests[0].body?.action, 'batch');
      assert.equal(requests[0].body?.mode, 'parallel');
      assert.equal((requests[0].body?.actions as unknown[]).length, 2);

      await pi.tools['chrome_batch'].execute(
        'c2',
        {
          mode: 'sequential',
          actions: [{ action: 'getConsoleLogs', tabId: 1, timeoutMs: 300 }, { action: 'queryTabs' }],
        },
        undefined,
      );
      assert.deepEqual(requests[1].body?.actions, [
        { action: 'getConsoleLogs', tabId: 1, timeoutMs: 300, requestTimeoutMs: 15300 },
        { action: 'queryTabs' },
      ]);
    },
  );
});

test('tab, video, typing, console, DOM interaction, and content extraction tools send exact payloads', async () => {
  const pi = makeMockPi();
  chromeControllerPiExtension(pi as unknown as ExtensionAPI);

  await withRelayServer(
    () => ({ body: { success: true, result: { ok: true } } }),
    async (requests) => {
      await pi.tools['chrome_create_tab'].execute('c1', { url: 'https://example.com' }, undefined);
      await pi.tools['chrome_select_tab'].execute('c2', { tabId: 99 }, undefined);
      await pi.tools['chrome_release_tab'].execute('c3', { tabId: 77, reason: 'done' }, undefined);
      await pi.tools['chrome_cleanup_ai_tabs'].execute('c4', { closeTabs: true, windowId: 9 }, undefined);
      await pi.tools['chrome_capture_video'].execute('c5', { tabId: 10 }, undefined);
      await pi.tools['chrome_capture_video'].execute(
        'c6',
        { tabId: 10, fps: 10, duration: 5, format: 'png', quality: 95 },
        undefined,
      );
      await pi.tools['chrome_type_text'].execute('c7', { tabId: 3, text: 'hello' }, undefined);
      await pi.tools['chrome_type_text'].execute('c8', { tabId: 3, text: 'hello', instant: true }, undefined);
      await pi.tools['chrome_console_logs'].execute('c9', { tabId: 1, timeoutMs: 3000 }, undefined);
      await pi.tools['chrome_console_logs'].execute('c10', { tabId: 1 }, undefined);
      await pi.tools['chrome_click'].execute('c11', { tabId: 7, selector: '#go' }, undefined);
      await pi.tools['chrome_fill'].execute('c12', { tabId: 7, selector: '#q', text: 'v' }, undefined);
      await pi.tools['chrome_select_option'].execute('c13', { tabId: 7, selector: '#s', value: 'o' }, undefined);
      await pi.tools['chrome_snapshot_elements'].execute('c14', { tabId: 7 }, undefined);
      await pi.tools['chrome_get_page_errors'].execute('c15', { tabId: 7 }, undefined);

      assert.equal(requests[0].body?.action, 'createTab');
      assert.equal(requests[0].body?.url, 'https://example.com');
      assert.equal(requests[1].body?.action, 'selectTab');
      assert.equal(requests[1].body?.tabId, 99);
      assert.equal(requests[2].body?.action, 'releaseTab');
      assert.equal(requests[2].body?.tabId, 77);
      assert.equal(requests[2].body?.reason, 'done');
      assert.equal(requests[3].body?.action, 'cleanupManagedTabs');
      assert.equal(requests[3].body?.closeTabs, true);
      assert.equal(requests[3].body?.windowId, 9);
      assert.equal(requests[4].body?.fps, 5);
      assert.equal(requests[4].body?.duration, 3);
      assert.equal(requests[4].body?.format, 'jpeg');
      assert.equal(requests[4].body?.quality, 80);
      assert.equal(requests[5].body?.fps, 10);
      assert.equal(requests[5].body?.quality, 95);

      const typeDefault = requests[6].body?.actions as Array<{ method?: string; commandParams?: Record<string, unknown> }>;
      assert.equal(typeDefault[1].method, 'Input.insertText');
      assert.equal(typeDefault[1].commandParams?.sound, true);
      assert.equal(typeDefault[1].commandParams?.animateTyping, true);

      const typeInstant = requests[7].body?.actions as Array<{ commandParams?: Record<string, unknown> }>;
      assert.equal(typeInstant[1].commandParams?.animateTyping, false);

      assert.equal(requests[8].body?.requestTimeoutMs, 18000);
      assert.equal(requests[9].body?.timeoutMs, 2000);
      assert.equal(requests[9].body?.requestTimeoutMs, 17000);
      assert.equal(requests[10].body?.action, 'clickSelector');
      assert.equal(requests[10].body?.tabId, 7);
      assert.equal(requests[10].body?.selector, '#go');
      assert.equal(requests[11].body?.action, 'fillSelector');
      assert.equal(requests[11].body?.tabId, 7);
      assert.equal(requests[11].body?.selector, '#q');
      assert.equal(requests[11].body?.text, 'v');
      assert.equal(requests[12].body?.action, 'selectOption');
      assert.equal(requests[12].body?.tabId, 7);
      assert.equal(requests[12].body?.selector, '#s');
      assert.equal(requests[12].body?.value, 'o');
      assert.equal(requests[13].body?.action, 'snapshotElements');
      assert.equal(requests[13].body?.tabId, 7);
      assert.equal(requests[14].body?.action, 'getPageErrors');
      assert.equal(requests[14].body?.tabId, 7);
    },
  );
});

test('chrome_extract_content and chrome_extract_regions sanitize non-numeric parameters', async () => {
  const pi = makeMockPi();
  chromeControllerPiExtension(pi as unknown as ExtensionAPI);

  await withRelayServer(
    () => ({ body: { success: true, result: {} } }),
    async (requests) => {
      await pi.tools['chrome_extract_content'].execute(
        'call_1',
        { tabId: 1, maxDepth: '1; alert(1)' as unknown as number, maxLength: NaN },
        undefined,
      );
      await pi.tools['chrome_extract_regions'].execute(
        'call_2',
        { tabId: 1, minTextLength: '1); alert(2); //' as unknown as number, maxResults: Infinity },
        undefined,
      );
      await pi.tools['chrome_extract_content'].execute(
        'call_3',
        { tabId: 1, maxDepth: null as unknown as number, maxLength: '' as unknown as number },
        undefined,
      );

      const expr0 = String(requests[0].body?.expression);
      const expr1 = String(requests[1].body?.expression);
      const expr2 = String(requests[2].body?.expression);
      assert.ok(!expr0.includes('alert(1)'));
      assert.match(expr0, /const maxDepth = 3;/);
      assert.match(expr0, /const maxLength = 15000;/);
      assert.ok(!expr1.includes('alert(2)'));
      assert.match(expr1, /text\.length < 30/);
      assert.match(expr1, /regions\.length >= 50/);
      assert.match(expr2, /const maxDepth = 3;/);
      assert.match(expr2, /const maxLength = 15000;/);
    },
  );
});

test('HTTP relay errors and failed screenshots fail closed without writing empty files', async () => {
  const pi = makeMockPi();
  chromeControllerPiExtension(pi as unknown as ExtensionAPI);

  await withRelayServer(
    () => ({ status: 503, body: { error: 'Extension not connected' } }),
    async () => {
      await assert.rejects(
        () => pi.tools['chrome_controller_health'].execute('call_1', {}, undefined),
        /Extension not connected/,
      );
    },
  );

  await withRelayServer(
    () => ({ status: 200, body: { success: false, error: 'Tab crashed' } }),
    async () => {
      await assert.rejects(
        () => pi.tools['chrome_screenshot'].execute('call_2', { tabId: 1 }, undefined),
        /Tab crashed/,
      );
    },
  );

  await withRelayServer(
    () => ({ status: 200, body: { success: true, result: { data: '' } } }),
    async () => {
      await assert.rejects(
        () => pi.tools['chrome_screenshot'].execute('call_3', { tabId: 1 }, undefined),
        /no image data/,
      );
    },
  );

  // Multibyte UTF-8 exceeding 64KB pipe chunks decodes cleanly without U+FFFD replacement chars
  const unicodePayload = '🌍🚀Привет'.repeat(12000);
  await withRelayServer(
    () => ({ status: 200, body: { success: true, result: { result: { type: 'string', value: unicodePayload } } } }),
    async () => {
      const res = (await pi.tools['chrome_evaluate'].execute(
        'call_4',
        { tabId: 1, expression: 'x', untruncated: true },
        undefined,
      )) as { content: Array<{ text: string }> };
      const parsed = JSON.parse(res.content[0].text) as { result: { result: { value: string } } };
      assert.equal(parsed.result.result.value, unicodePayload);
      assert.equal(parsed.result.result.value.includes('\uFFFD'), false);
    },
  );
});

test('binary resolvers honour CHROME_CONTROLLER_BIN and include ~/.chrome-controller/bin fallback', () => {
  const prevBin = process.env.CHROME_CONTROLLER_BIN;
  const repoRoot = path.resolve(path.dirname(new URL(import.meta.url).pathname), '..');
  const exe = process.platform === 'win32' ? 'chrome-controller.exe' : 'chrome-controller';
  const releaseBin = path.join(repoRoot, 'target', 'release', exe);
  const debugBin = path.join(repoRoot, 'target', 'debug', exe);

  try {
    process.env.CHROME_CONTROLLER_BIN = '/custom/bin/chrome-controller';
    assert.equal(resolveBinary(), '/custom/bin/chrome-controller');
    assert.equal(resolveChromeControllerBinary(), '/custom/bin/chrome-controller');

    // Whitespace-only CHROME_CONTROLLER_BIN is ignored and falls through cleanly.
    process.env.CHROME_CONTROLLER_BIN = '   ';
    const expectedInstalled = path.join(os.homedir(), '.chrome-controller', 'bin', exe);
    assert.equal(installedChromeControllerBinary(), expectedInstalled);

    const resolvedPi = resolveBinary();
    const resolvedScript = resolveChromeControllerBinary();
    assert.equal(resolvedPi, resolvedScript);

    if (fs.existsSync(releaseBin)) {
      assert.equal(resolvedPi, releaseBin);
    } else if (fs.existsSync(expectedInstalled)) {
      assert.equal(resolvedPi, expectedInstalled);
    } else if (fs.existsSync(debugBin)) {
      assert.equal(resolvedPi, debugBin);
    } else {
      assert.equal(resolvedPi, exe);
    }
  } finally {
    if (prevBin === undefined) delete process.env.CHROME_CONTROLLER_BIN;
    else process.env.CHROME_CONTROLLER_BIN = prevBin;
  }
});

test('chrome_create_tab forwards windowId and profileId, and extract_content/mouse/type_text forward profileId', async () => {
  const pi = makeMockPi();
  chromeControllerPiExtension(pi as unknown as ExtensionAPI);

  await withRelayServer(
    () => ({ body: { success: true, result: { ok: true } } }),
    async (requests) => {
      await pi.tools['chrome_create_tab'].execute(
        'p1',
        { url: 'https://example.com', windowId: 42, profileId: 'prof_create' },
        undefined,
      );
      await pi.tools['chrome_extract_content'].execute(
        'p2',
        { tabId: 8, profileId: 'prof_extract' },
        undefined,
      );
      await pi.tools['chrome_mouse'].execute(
        'p3',
        { tabId: 8, type: 'move', x: 12, y: 34, profileId: 'prof_mouse' },
        undefined,
      );
      await pi.tools['chrome_type_text'].execute(
        'p4',
        { tabId: 8, text: 'hi', instant: true, profileId: 'prof_type' },
        undefined,
      );

      assert.equal(requests[0].body?.action, 'createTab');
      assert.equal(requests[0].body?.windowId, 42);
      assert.equal(requests[0].body?.profileId, 'prof_create');
      assert.equal(requests[1].body?.action, 'evaluateOnPage');
      assert.equal(requests[1].body?.profileId, 'prof_extract');
      assert.equal(requests[2].body?.action, 'batch');
      assert.equal(requests[2].body?.profileId, 'prof_mouse');
      assert.equal(requests[3].body?.action, 'batch');
      assert.equal(requests[3].body?.profileId, 'prof_type');
    },
  );
});

test('runRustBridge rejects cleanly when CHROME_CONTROLLER_BIN points to a missing binary', async () => {
  const prevBin = process.env.CHROME_CONTROLLER_BIN;
  const pi = makeMockPi();
  chromeControllerPiExtension(pi as unknown as ExtensionAPI);

  try {
    process.env.CHROME_CONTROLLER_BIN = '/nonexistent/bin';
    await assert.rejects(
      () => pi.tools['chrome_query_tabs'].execute('missing_1', {}, undefined),
      /Failed to invoke chrome-controller binary \(\/nonexistent\/bin\)/,
    );
  } finally {
    if (prevBin === undefined) delete process.env.CHROME_CONTROLLER_BIN;
    else process.env.CHROME_CONTROLLER_BIN = prevBin;
  }
});

test('chrome_screenshot rejects invalid base64 and chrome_mouse validates action/type/clickCount/coords', async () => {
  const pi = makeMockPi();
  chromeControllerPiExtension(pi as unknown as ExtensionAPI);

  await withRelayServer(
    () => ({ status: 200, body: { success: true, result: { data: 'not-base64!!!' } } }),
    async () => {
      await assert.rejects(
        () => pi.tools['chrome_screenshot'].execute('b1', { tabId: 1 }, undefined),
        /invalid base64/,
      );
    },
  );

  await withRelayServer(
    () => ({ status: 200, body: { success: true, result: { data: '====' } } }),
    async () => {
      await assert.rejects(
        () => pi.tools['chrome_screenshot'].execute('b2', { tabId: 1 }, undefined),
        /invalid base64/,
      );
    },
  );

  await withRelayServer(
    () => ({ status: 200, body: { success: true, result: {} } }),
    async (requests) => {
      await pi.tools['chrome_mouse'].execute(
        'm1',
        { tabId: 5, action: 'press', x: 10, y: 20, clickCount: 2 },
        undefined,
      );
      const actions = requests[0].body?.actions as Array<{ commandParams?: Record<string, unknown> }>;
      assert.equal(actions[1].commandParams?.type, 'mousePressed');
      assert.equal(actions[1].commandParams?.clickCount, 2);

      await assert.rejects(
        () => pi.tools['chrome_mouse'].execute('m2', { tabId: 5, type: 'mousePressed', x: 1, y: 2 }, undefined),
        /mouse/i,
      );
      await assert.rejects(
        () => pi.tools['chrome_mouse'].execute('m3', { tabId: 5, action: 'bogus', x: 1, y: 2 }, undefined),
        /mouse/i,
      );
      await assert.rejects(
        () => pi.tools['chrome_mouse'].execute('m4', { tabId: 5, type: 'click', x: Number.NaN, y: 2 }, undefined),
        /coordinate|finite/i,
      );
      await assert.rejects(
        () => pi.tools['chrome_mouse'].execute('m5', { tabId: 5, type: 'click', x: 1, y: 2, clickCount: 0 }, undefined),
        /clickCount/i,
      );
      await assert.rejects(
        () => pi.tools['chrome_mouse'].execute('m6', { tabId: 5, type: 'move', action: 'click', x: 1, y: 2 }, undefined),
        /mismatch|match|mouse/i,
      );
    },
  );
});

test('chrome_extract_content and chrome_extract_regions enforce row and maxResults caps at runtime', async () => {
  const pi = makeMockPi();
  chromeControllerPiExtension(pi as unknown as ExtensionAPI);

  await withRelayServer(
    () => ({ body: { success: true, result: {} } }),
    async (requests) => {
      await pi.tools['chrome_extract_content'].execute('e1', { tabId: 1, includeLinks: false }, undefined);
      await pi.tools['chrome_extract_regions'].execute('e2', { tabId: 1, maxResults: 2, minTextLength: 10 }, undefined);
      await pi.tools['chrome_extract_regions'].execute('e3', { tabId: 1, maxResults: 0, minTextLength: 10 }, undefined);

      const contentExpr = String(requests[0].body?.expression);
      const regionsExpr2 = String(requests[1].body?.expression);
      const regionsExpr0 = String(requests[2].body?.expression);

      const rows = Array.from({ length: 30 }, (_, i) => ({
        querySelectorAll: () => [{ innerText: `cell-${i}` }],
      }));
      const fixedRect = { width: 120, height: 24 };
      const zeroRect = { width: 0, height: 0 };
      const headings = [
        { tagName: 'H2', innerText: 'Fixed Header', offsetParent: null, getBoundingClientRect: () => fixedRect, _style: { display: 'block', visibility: 'visible' } },
        { tagName: 'H2', innerText: 'Hidden Header', offsetParent: {}, getBoundingClientRect: () => fixedRect, _style: { display: 'none', visibility: 'visible' } },
      ];
      const tables = [
        { offsetParent: null, getBoundingClientRect: () => fixedRect, _style: { display: 'table', visibility: 'visible' }, querySelectorAll: () => rows },
      ];
      const cards = [
        {
          offsetParent: null,
          className: 'card-fixed',
          innerText: 'fixed card text long enough to extract',
          getBoundingClientRect: () => fixedRect,
          _style: { display: 'block', visibility: 'visible' },
          closest: () => null,
          querySelectorAll: () => [],
        },
        {
          offsetParent: {},
          className: 'card-hidden-vis',
          innerText: 'hidden visibility card text long enough',
          getBoundingClientRect: () => fixedRect,
          _style: { display: 'block', visibility: 'hidden' },
          closest: () => null,
          querySelectorAll: () => [],
        },
        {
          offsetParent: {},
          className: 'card-zero',
          innerText: 'zero rect card text long enough',
          getBoundingClientRect: () => zeroRect,
          _style: { display: 'block', visibility: 'visible' },
          closest: () => null,
          querySelectorAll: () => [],
        },
        ...Array.from({ length: 5 }, (_, i) => ({
          offsetParent: {},
          className: `card-${i}`,
          innerText: `card text number ${i} long enough`,
          getBoundingClientRect: () => fixedRect,
          _style: { display: 'block', visibility: 'visible' },
          closest: () => null,
          querySelectorAll: () => [],
        })),
      ];

      const origDoc = (globalThis as { document?: unknown }).document;
      const origWin = (globalThis as { window?: unknown }).window;
      (globalThis as { window?: unknown }).window = {
        getComputedStyle: (el: { _style?: { display: string; visibility: string } }) =>
          el._style ?? { display: 'block', visibility: 'visible' },
      };
      (globalThis as { document?: unknown }).document = {
        querySelectorAll: (sel: string) => {
          if (sel === 'h1, h2, h3, h4, h5, h6') return headings;
          if (sel === 'table') return tables;
          if (sel.includes('[class*="card"]')) return cards;
          return [];
        },
      };
      try {
        const contentRes = (0, eval)(contentExpr) as { headings: Array<{ text: string }>; tables: unknown[][][] };
        assert.deepEqual(contentRes.headings.map((h) => h.text), ['Fixed Header']);
        assert.equal(contentRes.tables.length, 1);
        assert.equal(contentRes.tables[0].length, 20);

        const regions2 = (0, eval)(regionsExpr2) as Array<{ class: string }>;
        assert.equal(regions2.length, 2);
        assert.equal(regions2[0].class, 'card-fixed');
        assert.equal(regions2[1].class, 'card-0');

        const regions0 = (0, eval)(regionsExpr0) as unknown[];
        assert.equal(regions0.length, 0);
      } finally {
        if (origDoc === undefined) delete (globalThis as { document?: unknown }).document;
        else (globalThis as { document?: unknown }).document = origDoc;
        if (origWin === undefined) delete (globalThis as { window?: unknown }).window;
        else (globalThis as { window?: unknown }).window = origWin;
      }
    },
  );
});

test('runRustBridge rejects circular payloads before spawn and reports signal termination', async () => {
  const prevBin = process.env.CHROME_CONTROLLER_BIN;
  const pi = makeMockPi();
  chromeControllerPiExtension(pi as unknown as ExtensionAPI);
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'pi-bridge-test-'));
  const marker = path.join(tmpDir, 'spawned');
  const stub = path.join(tmpDir, 'stub.sh');
  fs.writeFileSync(stub, `#!/bin/sh\ntouch "${marker}"\nkill -9 $$\n`, { mode: 0o755 });

  try {
    process.env.CHROME_CONTROLLER_BIN = stub;
    const circular: Record<string, unknown> = {};
    circular.self = circular;
    await assert.rejects(
      () => pi.tools['chrome_query_tabs'].execute('circ', { queryInfo: circular }, undefined),
      /serialize/i,
    );
    assert.equal(fs.existsSync(marker), false, 'must not spawn child when payload serialization fails');

    await assert.rejects(
      () => pi.tools['chrome_query_tabs'].execute('sig', {}, undefined),
      /SIGKILL/,
    );
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
    if (prevBin === undefined) delete process.env.CHROME_CONTROLLER_BIN;
    else process.env.CHROME_CONTROLLER_BIN = prevBin;
  }
});

test('chrome_screenshot rejects invalid/path-traversal format before issuing request', async () => {
  const pi = makeMockPi();
  chromeControllerPiExtension(pi as unknown as ExtensionAPI);
  await withRelayServer(
    () => ({ body: { success: true, result: { data: 'AA==' } } }),
    async (requests) => {
      await assert.rejects(
        () => pi.tools['chrome_screenshot'].execute('shot_bad', { tabId: 1, format: 'png/../../pwn' }, undefined),
        /Invalid screenshot format/i,
      );
      assert.equal(requests.length, 0, 'invalid screenshot format must fail before contacting host/relay');
    },
  );
});
