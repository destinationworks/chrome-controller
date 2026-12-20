/**
 * Thin Pi / Antigravity extension entry point for Chrome Controller.
 *
 * Registers all chrome_* tools with the Pi agent runtime and delegates every
 * IPC / PQC / relay / wait-budget / extraction operation to the single
 * `chrome-controller` Rust binary (`chrome-controller call`).
 */

import type { ExtensionAPI } from '@earendil-works/pi-coding-agent';
import { Type } from 'typebox';
import { spawn } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(__dirname, '..');
const MAX_IPC_TIMEOUT_MS = 2 ** 31 - 1;
const MAX_BRIDGE_STDOUT_BYTES = 64 * 1024 * 1024;
const MAX_BRIDGE_STDERR_BYTES = 1024 * 1024;
const MOUSE_ACTIONS = new Set(['move', 'press', 'release', 'click']);
const MOUSE_BUTTONS = new Set(['left', 'middle', 'right', 'none']);

type ChromeAction = {
  action: string;
  [key: string]: unknown;
};

type ChromeResponse = {
  success?: boolean;
  result?: unknown;
  results?: unknown;
  error?: string;
  extensionConnected?: boolean;
  pendingRequests?: number;
  mode?: string;
};

export type ChromeControllerPiOptions = {
  /**
   * Fixed wait for the native host's answer to every IPC request. Leave unset
   * in normal usage so the Rust binary derives request budgets dynamically.
   */
  ipcTimeoutMs?: number;
};

function isExecutableFile(candidate: string): boolean {
  try {
    if (!fs.statSync(candidate).isFile()) return false;
    if (process.platform !== 'win32') {
      fs.accessSync(candidate, fs.constants.X_OK);
    }
    return true;
  } catch {
    return false;
  }
}

export function resolveBinary(): string {
  const override = process.env.CHROME_CONTROLLER_BIN?.trim();
  if (override) return override;
  const exe = process.platform === 'win32' ? 'chrome-controller.exe' : 'chrome-controller';
  const candidates = [
    path.join(REPO_ROOT, 'target', 'release', exe),
    path.join(os.homedir(), '.chrome-controller', 'bin', exe),
    path.join(REPO_ROOT, 'target', 'debug', exe),
  ];
  for (const candidate of candidates) {
    if (isExecutableFile(candidate)) return candidate;
  }
  return exe;
}

function assertValidIpcTimeoutOption(timeoutMs: number): void {
  if (!Number.isInteger(timeoutMs) || timeoutMs < 1 || timeoutMs > MAX_IPC_TIMEOUT_MS) {
    throw new RangeError(`IPC timeout must be an integer between 1 and ${MAX_IPC_TIMEOUT_MS} ms, got ${timeoutMs}`);
  }
}

function textResult(value: unknown) {
  return {
    content: [{ type: 'text' as const, text: JSON.stringify(value) }],
    details: value && typeof value === 'object' ? (value as Record<string, unknown>) : { value },
  };
}

function runRustBridge<T = ChromeResponse>(
  op: 'request' | 'health' | 'extract-content' | 'extract-regions',
  payload: Record<string, unknown>,
  signal: AbortSignal | undefined,
  ipcTimeoutMs: number | undefined,
): Promise<T> {
  if (signal?.aborted) {
    return Promise.reject((signal.reason as Error) ?? new Error('Aborted'));
  }

  let serializedPayload: string;
  try {
    const encoded = JSON.stringify(payload);
    if (encoded === undefined) {
      return Promise.reject(new Error('Failed to serialize chrome-controller request payload: undefined result'));
    }
    serializedPayload = encoded;
  } catch (err) {
    return Promise.reject(new Error(`Failed to serialize chrome-controller request payload: ${(err as Error).message}`));
  }

  return new Promise<T>((resolve, reject) => {
    const bin = resolveBinary();
    const args = ['call', '--op', op];
    if (ipcTimeoutMs !== undefined) {
      args.push('--ipc-timeout-ms', String(ipcTimeoutMs));
    }
    const child = spawn(bin, args, {
      stdio: ['pipe', 'pipe', 'pipe'],
      env: process.env,
    });

    let settled = false;
    let childClosed = false;
    let killTimer: NodeJS.Timeout | undefined;
    let stdoutBytes = 0;
    let stderrBytes = 0;
    const stdoutChunks: Buffer[] = [];
    const stderrChunks: Buffer[] = [];

    const clearKillTimer = () => {
      if (killTimer !== undefined) {
        clearTimeout(killTimer);
        killTimer = undefined;
      }
    };
    const destroyStreams = () => {
      child.stdin.destroy();
      child.stdout.destroy();
      child.stderr.destroy();
    };
    const terminateChild = () => {
      if (!childClosed) {
        try {
          child.kill('SIGTERM');
        } catch {
          /* ignore */
        }
        if (killTimer === undefined) {
          killTimer = setTimeout(() => {
            if (!childClosed) {
              try {
                child.kill('SIGKILL');
              } catch {
                /* ignore */
              }
            }
          }, 250);
          killTimer.unref?.();
        }
      }
      destroyStreams();
    };
    const cleanup = () => {
      signal?.removeEventListener('abort', onAbort);
    };
    const finishErr = (err: Error) => {
      if (settled) return;
      settled = true;
      cleanup();
      reject(err);
    };
    const finishOk = (val: T) => {
      if (settled) return;
      settled = true;
      cleanup();
      resolve(val);
    };
    const onAbort = () => {
      terminateChild();
      finishErr((signal?.reason as Error) ?? new Error('Aborted'));
    };

    signal?.addEventListener('abort', onAbort, { once: true });
    child.stdin.on('error', () => {});
    child.stdout.on('data', (chunk: Buffer) => {
      if (settled) return;
      stdoutBytes += chunk.length;
      if (stdoutBytes > MAX_BRIDGE_STDOUT_BYTES) {
        terminateChild();
        finishErr(new Error(`chrome-controller response exceeded maximum buffer size (${MAX_BRIDGE_STDOUT_BYTES} bytes)`));
        return;
      }
      stdoutChunks.push(chunk);
    });
    child.stderr.on('data', (chunk: Buffer) => {
      if (stderrBytes >= MAX_BRIDGE_STDERR_BYTES) return;
      const remaining = MAX_BRIDGE_STDERR_BYTES - stderrBytes;
      const slice = chunk.length > remaining ? chunk.subarray(0, remaining) : chunk;
      stderrBytes += slice.length;
      stderrChunks.push(slice);
    });
    child.on('exit', () => {
      childClosed = true;
      clearKillTimer();
    });
    child.on('error', (err) => {
      childClosed = true;
      clearKillTimer();
      finishErr(new Error(`Failed to invoke chrome-controller binary (${bin}): ${err.message}`));
    });
    child.on('close', (code, termSignal) => {
      childClosed = true;
      clearKillTimer();
      if (settled) return;
      const stdout = Buffer.concat(stdoutChunks).toString('utf8');
      const stderr = Buffer.concat(stderrChunks).toString('utf8');
      if (code !== 0) {
        const detail = termSignal
          ? `terminated by signal ${termSignal}`
          : `exit code ${code ?? 'unknown'}`;
        const msg = stderr.trim() || `chrome-controller call (${op}) failed with ${detail}`;
        finishErr(new Error(msg));
        return;
      }
      try {
        finishOk(JSON.parse(stdout) as T);
      } catch (err) {
        finishErr(new Error(`Failed to parse chrome-controller response: ${(err as Error).message}`));
      }
    });

    child.stdin.end(serializedPayload);
  });
}

function decodeStrictBase64(raw: string): Buffer {
  const trimmed = raw.trim();
  if (!trimmed || trimmed.length % 4 !== 0 || !/^[A-Za-z0-9+/]*={0,2}$/.test(trimmed)) {
    throw new Error('Screenshot response contained invalid base64 image data');
  }
  const buf = Buffer.from(trimmed, 'base64');
  if (buf.length === 0 || buf.toString('base64') !== trimmed) {
    throw new Error('Screenshot response contained invalid base64 image data');
  }
  return buf;
}

function debuggerBatch(tabId: number, actions: ChromeAction[], profileId?: string) {
  return {
    action: 'batch',
    mode: 'sequential',
    ...(profileId !== undefined ? { profileId } : {}),
    actions: [
      { action: 'ensureDebugger', tabId },
      ...actions,
    ],
  };
}

const PROFILE_ID_PARAM = Type.Optional(
  Type.String({ description: 'Optional Chrome profile id when targeting a specific Chrome account/profile.' }),
);

function withProfile(payload: ChromeAction | Record<string, unknown>, profileId: unknown): Record<string, unknown> {
  return profileId !== undefined ? { ...payload, profileId } : payload;
}

export default function chromeControllerPiExtension(pi: ExtensionAPI, options: ChromeControllerPiOptions = {}): void {
  const ipcTimeoutMs = options.ipcTimeoutMs;
  if (ipcTimeoutMs !== undefined) assertValidIpcTimeoutOption(ipcTimeoutMs);

  const request = (payload: ChromeAction | Record<string, unknown>, signal?: AbortSignal) =>
    runRustBridge<ChromeResponse>('request', { request: payload }, signal, ipcTimeoutMs);
  const health = (signal?: AbortSignal) =>
    runRustBridge<ChromeResponse>('health', {}, signal, ipcTimeoutMs);

  // ── Health ──────────────────────────────────────────────────────────────────
  pi.registerTool({
    name: 'chrome_controller_health',
    label: 'Chrome Controller Health',
    description: 'Check whether the local Chrome Controller server or Native Messaging IPC is active and connected.',
    promptSnippet: 'Check the local Chrome Controller bridge state.',
    promptGuidelines: [
      'Use chrome_controller_health before browser-control work when connection state is unknown.',
    ],
    parameters: Type.Object({}),
    async execute(_toolCallId, _params, signal) {
      return textResult(await health(signal));
    },
  });

  // ── Query Tabs ──────────────────────────────────────────────────────────────
  pi.registerTool({
    name: 'chrome_query_tabs',
    label: 'Chrome Query Tabs',
    description: 'List Chrome tabs visible to the Chrome Controller extension.',
    promptSnippet: 'List Chrome tabs through Chrome Controller.',
    promptGuidelines: [
      'Use chrome_query_tabs to find the tabId before selecting, clicking, or typing into Chrome.',
    ],
    parameters: Type.Object({
      queryInfo: Type.Optional(Type.Any({ description: 'Chrome tabs.query filter object.' })),
      mode: Type.Optional(
        Type.Union([Type.Literal('short'), Type.Literal('full')], {
          description: "Response format mode. Defaults to 'short'.",
        })
      ),
      profileId: PROFILE_ID_PARAM,
    }),
    async execute(_toolCallId, params, signal) {
      const data = await request(withProfile({ action: 'queryTabs', queryInfo: params.queryInfo ?? {} }, params.profileId), signal);
      if (params.mode !== 'full' && Array.isArray(data.result)) {
        data.result = (data.result as Record<string, unknown>[]).map((tab) => ({
          id: tab['id'],
          title: tab['title'],
          url: tab['url'],
          active: tab['active'],
          windowId: tab['windowId'],
          ...(tab['profileId'] !== undefined ? { profileId: tab['profileId'] } : {}),
        }));
      }
      return textResult(data);
    },
  });

  // ── Create Tab ──────────────────────────────────────────────────────────────
  pi.registerTool({
    name: 'chrome_create_tab',
    label: 'Chrome Create Tab',
    description: 'Open a URL in Chrome and mark that tab as controlled by Chrome Controller.',
    promptSnippet: 'Open a Chrome tab through Chrome Controller.',
    promptGuidelines: ['Use chrome_create_tab when the task needs a new controlled browser tab.'],
    parameters: Type.Object({
      url: Type.String({ description: 'URL to open.' }),
      active: Type.Optional(Type.Boolean({ description: 'Whether the new tab should become active. Defaults to true.' })),
      windowId: Type.Optional(Type.Number({ description: 'Target Chrome window id.' })),
      profileId: PROFILE_ID_PARAM,
    }),
    async execute(_toolCallId, params, signal) {
      return textResult(await request(withProfile({
        action: 'createTab',
        url: params.url,
        active: params.active,
        ...(params.windowId !== undefined ? { windowId: params.windowId } : {}),
      }, params.profileId), signal));
    },
  });

  // ── Select Tab ──────────────────────────────────────────────────────────────
  pi.registerTool({
    name: 'chrome_select_tab',
    label: 'Chrome Select Tab',
    description: 'Mark a Chrome tab as the controlled tab and optionally activate it.',
    promptSnippet: 'Select the controlled Chrome tab.',
    promptGuidelines: [
      'Use chrome_select_tab before browser actions if a tab exists but is not yet visually marked as controlled.',
    ],
    parameters: Type.Object({
      tabId: Type.Number({ description: 'Chrome tab id.' }),
      activate: Type.Optional(Type.Boolean({ description: 'Whether Chrome should activate the tab. Defaults to true.' })),
      profileId: PROFILE_ID_PARAM,
    }),
    async execute(_toolCallId, params, signal) {
      return textResult(await request(withProfile({ action: 'selectTab', tabId: params.tabId, activate: params.activate }, params.profileId), signal));
    },
  });

  // ── Release Tab ─────────────────────────────────────────────────────────────
  pi.registerTool({
    name: 'chrome_release_tab',
    label: 'Chrome Release Tab',
    description: 'Release the active Chrome Controller marker from a tab.',
    promptSnippet: 'Release Chrome Controller control marker from a tab.',
    promptGuidelines: ['Use chrome_release_tab when control is finished but the tab should stay open.'],
    parameters: Type.Object({
      tabId: Type.Number({ description: 'Chrome tab id.' }),
      reason: Type.Optional(Type.String({ description: 'Short reason shown in the page overlay action feed.' })),
      profileId: PROFILE_ID_PARAM,
    }),
    async execute(_toolCallId, params, signal) {
      return textResult(await request(withProfile({ action: 'releaseTab', tabId: params.tabId, reason: params.reason }, params.profileId), signal));
    },
  });

  // ── Cleanup AI Tabs ─────────────────────────────────────────────────────────
  pi.registerTool({
    name: 'chrome_cleanup_ai_tabs',
    label: 'Chrome Cleanup AI Tabs',
    description: "Release or close tabs in Chrome Controller's AI Tool tab group.",
    promptSnippet: 'Clean up Chrome Controller managed tabs.',
    promptGuidelines: [
      'Use chrome_cleanup_ai_tabs with closeTabs false to clear active markers; use closeTabs true only when the user explicitly wants managed tabs closed.',
    ],
    parameters: Type.Object({
      closeTabs: Type.Optional(Type.Boolean({ description: 'When true, close all tabs in the AI Tool group. Defaults to false.' })),
      windowId: Type.Optional(Type.Number({ description: 'Target window id.' })),
      profileId: PROFILE_ID_PARAM,
    }),
    async execute(_toolCallId, params, signal) {
      return textResult(
        await request(
          withProfile(
            {
              action: 'cleanupManagedTabs',
              closeTabs: params.closeTabs === true,
              ...(params.windowId !== undefined ? { windowId: params.windowId } : {}),
            },
            params.profileId,
          ),
          signal
        )
      );
    },
  });

  // ── High-Level Click ───────────────────────────────────────────────────────
  pi.registerTool({
    name: 'chrome_click',
    label: 'Chrome Click Element',
    description: 'Click an element in Chrome by CSS selector or elementId tag.',
    promptSnippet: 'Click an element in a Chrome tab.',
    promptGuidelines: ['Use chrome_click to click elements by CSS selector or numerical elementId tag from chrome_snapshot_elements.'],
    parameters: Type.Object({
      tabId: Type.Number({ description: 'Chrome tab id.' }),
      selector: Type.Optional(Type.String({ description: 'CSS selector of the element to click.' })),
      elementId: Type.Optional(Type.Number({ description: 'Numerical element ID tag from chrome_snapshot_elements.' })),
      profileId: PROFILE_ID_PARAM,
    }),
    async execute(_toolCallId, params, signal) {
      return textResult(await request(withProfile({ action: 'clickSelector', tabId: params.tabId, selector: params.selector, elementId: params.elementId }, params.profileId), signal));
    },
  });

  // ── High-Level Fill ────────────────────────────────────────────────────────
  pi.registerTool({
    name: 'chrome_fill',
    label: 'Chrome Fill Input',
    description: 'Input text into a field in Chrome by CSS selector or elementId tag.',
    promptSnippet: 'Fill text into an input or textarea field in a Chrome tab.',
    promptGuidelines: ['Use chrome_fill to input text into elements by CSS selector or elementId tag from chrome_snapshot_elements.'],
    parameters: Type.Object({
      tabId: Type.Number({ description: 'Chrome tab id.' }),
      selector: Type.Optional(Type.String({ description: 'CSS selector of input or textarea.' })),
      elementId: Type.Optional(Type.Number({ description: 'Numerical element ID tag from chrome_snapshot_elements.' })),
      text: Type.String({ description: 'Text content to fill into the input field.' }),
      profileId: PROFILE_ID_PARAM,
    }),
    async execute(_toolCallId, params, signal) {
      return textResult(await request(withProfile({ action: 'fillSelector', tabId: params.tabId, selector: params.selector, elementId: params.elementId, text: params.text }, params.profileId), signal));
    },
  });

  // ── High-Level Select Option ───────────────────────────────────────────────
  pi.registerTool({
    name: 'chrome_select_option',
    label: 'Chrome Select Option',
    description: 'Select an option in an HTML <select> dropdown by CSS selector or elementId tag.',
    promptSnippet: 'Select an option in a Chrome dropdown element.',
    promptGuidelines: ['Use chrome_select_option to choose a value in an HTML select dropdown.'],
    parameters: Type.Object({
      tabId: Type.Number({ description: 'Chrome tab id.' }),
      selector: Type.Optional(Type.String({ description: 'CSS selector of select dropdown.' })),
      elementId: Type.Optional(Type.Number({ description: 'Numerical element ID tag from chrome_snapshot_elements.' })),
      value: Type.String({ description: 'Option value to select.' }),
      profileId: PROFILE_ID_PARAM,
    }),
    async execute(_toolCallId, params, signal) {
      return textResult(await request(withProfile({ action: 'selectOption', tabId: params.tabId, selector: params.selector, elementId: params.elementId, value: params.value }, params.profileId), signal));
    },
  });

  // ── Element Snapshotting ───────────────────────────────────────────────────
  pi.registerTool({
    name: 'chrome_snapshot_elements',
    label: 'Chrome Snapshot Elements',
    description: 'Scan interactive elements on the page, label them with numerical badge tags ([1], [2]...), and return element map.',
    promptSnippet: 'Snapshot interactive page elements with visual ID tags.',
    promptGuidelines: ['Use chrome_snapshot_elements before interacting with complex UI pages to easily find element IDs.'],
    parameters: Type.Object({
      tabId: Type.Number({ description: 'Chrome tab id.' }),
      showOverlay: Type.Optional(Type.Boolean({ description: 'Whether to show visual badge overlays on screen. Defaults to true.' })),
      profileId: PROFILE_ID_PARAM,
    }),
    async execute(_toolCallId, params, signal) {
      return textResult(await request(withProfile({ action: 'snapshotElements', tabId: params.tabId, showOverlay: params.showOverlay }, params.profileId), signal));
    },
  });

  // ── Get Page Errors ────────────────────────────────────────────────────────
  pi.registerTool({
    name: 'chrome_get_page_errors',
    label: 'Chrome Get Page Errors',
    description: 'Retrieve uncaught window error and unhandledrejection events captured on the page.',
    promptSnippet: 'Get uncaught window errors and unhandled promise rejections from a Chrome tab page.',
    promptGuidelines: ['Use chrome_get_page_errors for uncaught window error/unhandledrejection events, and chrome_console_logs for page console.error messages.'],
    parameters: Type.Object({
      tabId: Type.Number({ description: 'Chrome tab id.' }),
      profileId: PROFILE_ID_PARAM,
    }),
    async execute(_toolCallId, params, signal) {
      return textResult(await request(withProfile({ action: 'getPageErrors', tabId: params.tabId }, params.profileId), signal));
    },
  });

  // ── Mouse ───────────────────────────────────────────────────────────────────
  pi.registerTool({
    name: 'chrome_mouse',
    label: 'Chrome Mouse',
    description: 'Move, press, release, or click the mouse in a Chrome tab via CDP.',
    promptSnippet: 'Control Chrome mouse movement and clicks.',
    promptGuidelines: ['Use chrome_mouse for real CDP mouse move/click actions.'],
    parameters: Type.Object({
      tabId: Type.Number({ description: 'Chrome tab id.' }),
      type: Type.Optional(
        Type.Union([
          Type.Literal('move'),
          Type.Literal('press'),
          Type.Literal('release'),
          Type.Literal('click'),
        ])
      ),
      action: Type.Optional(
        Type.Union([
          Type.Literal('move'),
          Type.Literal('press'),
          Type.Literal('release'),
          Type.Literal('click'),
        ])
      ),
      x: Type.Number({ description: 'Viewport x coordinate.' }),
      y: Type.Number({ description: 'Viewport y coordinate.' }),
      button: Type.Optional(
        Type.Union([
          Type.Literal('left'),
          Type.Literal('middle'),
          Type.Literal('right'),
          Type.Literal('none'),
        ])
      ),
      clickCount: Type.Optional(Type.Number({ description: 'Click count (integer >= 1). Defaults to 1.' })),
      profileId: PROFILE_ID_PARAM,
    }),
    async execute(_toolCallId, params, signal) {
      const rawType = params.type;
      const rawAction = params.action;
      if (rawType !== undefined && (typeof rawType !== 'string' || !MOUSE_ACTIONS.has(rawType))) {
        throw new Error(`Invalid mouse type: ${String(rawType)}`);
      }
      if (rawAction !== undefined && (typeof rawAction !== 'string' || !MOUSE_ACTIONS.has(rawAction))) {
        throw new Error(`Invalid mouse action: ${String(rawAction)}`);
      }
      if (rawType !== undefined && rawAction !== undefined && rawType !== rawAction) {
        throw new Error(`Conflicting mouse type (${rawType}) and action (${rawAction})`);
      }
      const mouseType = rawType ?? rawAction;
      if (mouseType === undefined) {
        throw new Error('Mouse action/type must be one of: move, press, release, click');
      }
      if (typeof params.x !== 'number' || !Number.isFinite(params.x) || typeof params.y !== 'number' || !Number.isFinite(params.y)) {
        throw new Error('Mouse coordinates x and y must be finite numbers');
      }
      const button = params.button ?? (mouseType === 'move' ? 'none' : 'left');
      if (typeof button !== 'string' || !MOUSE_BUTTONS.has(button)) {
        throw new Error(`Invalid mouse button: ${String(button)}`);
      }
      const clickCount = params.clickCount ?? 1;
      if (typeof clickCount !== 'number' || !Number.isInteger(clickCount) || clickCount < 1) {
        throw new Error(`Invalid mouse clickCount: must be an integer >= 1, got ${String(clickCount)}`);
      }

      const move = {
        action: 'sendCommand',
        tabId: params.tabId,
        method: 'Input.dispatchMouseEvent',
        commandParams: { type: 'mouseMoved', x: params.x, y: params.y, button: 'none' },
      };
      const press = {
        action: 'sendCommand',
        tabId: params.tabId,
        method: 'Input.dispatchMouseEvent',
        commandParams: { type: 'mousePressed', x: params.x, y: params.y, button, clickCount },
      };
      const release = {
        action: 'sendCommand',
        tabId: params.tabId,
        method: 'Input.dispatchMouseEvent',
        commandParams: { type: 'mouseReleased', x: params.x, y: params.y, button, clickCount },
      };

      let actions: ChromeAction[];
      switch (mouseType) {
        case 'move':
          actions = [move];
          break;
        case 'press':
          actions = [press];
          break;
        case 'release':
          actions = [release];
          break;
        case 'click':
          actions = [move, press, release];
          break;
        default:
          throw new Error(`Invalid mouse action: ${String(mouseType)}`);
      }

      return textResult(await request(debuggerBatch(params.tabId, actions, params.profileId), signal));
    },
  });

  // ── Type Text ───────────────────────────────────────────────────────────────
  pi.registerTool({
    name: 'chrome_type_text',
    label: 'Chrome Type Text',
    description: 'Type text into the focused field in a Chrome tab via CDP.',
    promptSnippet: 'Type text into focused Chrome fields.',
    promptGuidelines: ['Use chrome_type_text only after focus is already in the intended input or editor.'],
    parameters: Type.Object({
      tabId: Type.Number({ description: 'Chrome tab id.' }),
      text: Type.String({ description: 'Text to insert into the focused field.' }),
      typingDelayMs: Type.Optional(Type.Number({ description: 'Delay per character in milliseconds. Defaults to 50.' })),
      sound: Type.Optional(Type.Boolean({ description: 'Whether to request typing sounds. Defaults to true.' })),
      instant: Type.Optional(Type.Boolean({ description: 'Whether to insert text instantly without delay. Defaults to false.' })),
      profileId: PROFILE_ID_PARAM,
    }),
    async execute(_toolCallId, params, signal) {
      return textResult(
        await request(
          debuggerBatch(params.tabId, [
            {
              action: 'sendCommand',
              tabId: params.tabId,
              method: 'Input.insertText',
              commandParams: {
                text: params.text,
                animateTyping: !params.instant,
                typingDelayMs: params.typingDelayMs !== undefined ? params.typingDelayMs : 50,
                sound: params.sound !== false,
              },
            },
          ], params.profileId),
          signal
        )
      );
    },
  });

  // ── Batch ───────────────────────────────────────────────────────────────────
  pi.registerTool({
    name: 'chrome_batch',
    label: 'Chrome Batch',
    description: 'Send multiple Chrome Controller actions in one request.',
    promptSnippet: 'Batch Chrome Controller actions in parallel or sequential mode.',
    promptGuidelines: [
      'Use chrome_batch for independent tab/server actions.',
      'Each item needs its own action and target tabId when that action operates on a tab. A batch has no shared tabId.',
    ],
    parameters: Type.Object({
      mode: Type.Optional(Type.Union([Type.Literal('parallel'), Type.Literal('sequential')])),
      stopOnError: Type.Optional(Type.Boolean()),
      actions: Type.Array(Type.Any({ description: 'Action payloads, each with action and its own required parameters, including tabId for tab actions.' })),
      profileId: PROFILE_ID_PARAM,
    }),
    async execute(_toolCallId, params, signal) {
      return textResult(
        await request(
          withProfile(
            {
              action: 'batch',
              mode: params.mode ?? 'parallel',
              stopOnError: params.stopOnError,
              actions: params.actions,
            },
            params.profileId,
          ),
          signal
        )
      );
    },
  });

  // ── Screenshot ──────────────────────────────────────────────────────────────
  pi.registerTool({
    name: 'chrome_screenshot',
    label: 'Chrome Screenshot',
    description: 'Capture a screenshot of a Chrome tab via CDP.',
    promptSnippet: 'Capture a screenshot of a Chrome tab.',
    promptGuidelines: ['Use chrome_screenshot when you need to inspect the visual state of a page.'],
    parameters: Type.Object({
      tabId: Type.Number({ description: 'Chrome tab id.' }),
      format: Type.Optional(
        Type.Union([Type.Literal('png'), Type.Literal('jpeg'), Type.Literal('webp')])
      ),
      quality: Type.Optional(Type.Number({ description: 'Compression quality 0-100.' })),
      profileId: PROFILE_ID_PARAM,
    }),
    async execute(_toolCallId, params, signal) {
      const format = params.format ?? 'png';
      if (format !== 'png' && format !== 'jpeg' && format !== 'webp') {
        throw new Error(`Invalid screenshot format: ${String(format)}. Expected "png", "jpeg", or "webp".`);
      }
      const screenshotOptions: Record<string, unknown> = { format };
      if (params.quality !== undefined) screenshotOptions['quality'] = params.quality;

      const data = await request(
        withProfile({ action: 'captureScreenshot', tabId: params.tabId, screenshotOptions }, params.profileId),
        signal
      );

      if (data.success === false) {
        throw new Error(data.error ?? 'Failed to capture screenshot');
      }
      const result = data.result as { data?: string | { data?: string }; format?: string } | undefined;
      const ext = format === 'jpeg' ? 'jpg' : format;
      const base64Data =
        typeof result?.data === 'string' ? result.data : (result?.data as { data?: string } | undefined)?.data ?? '';
      if (!base64Data) {
        throw new Error('Screenshot response contained no image data');
      }
      const binary = decodeStrictBase64(base64Data);
      const shotDir = fs.mkdtempSync(path.join(os.tmpdir(), 'chrome-controller-shot-'));
      if (process.platform !== 'win32') {
        fs.chmodSync(shotDir, 0o700);
      }
      const filePath = path.join(shotDir, `browser_last_screenshot_${Date.now()}.${ext}`);
      try {
        fs.writeFileSync(filePath, binary, { flag: 'wx', mode: 0o600 });
      } catch (err) {
        fs.rmSync(shotDir, { recursive: true, force: true });
        throw err;
      }

      return textResult({ success: true, path: filePath });
    },
  });

  // ── Capture Video ──────────────────────────────────────────────────────────
  pi.registerTool({
    name: 'chrome_capture_video',
    label: 'Chrome Capture Video',
    description: 'Capture a short video (sequence of screenshots) from a Chrome tab.',
    promptSnippet: 'Capture a short video sequence from a Chrome tab.',
    promptGuidelines: ['Use chrome_capture_video when you need to record visual changes over time.'],
    parameters: Type.Object({
      tabId: Type.Number({ description: 'Chrome tab id.' }),
      fps: Type.Optional(Type.Number({ description: 'Frames per second. Defaults to 5.' })),
      duration: Type.Optional(Type.Number({ description: 'Duration in seconds. Defaults to 3.' })),
      format: Type.Optional(Type.Union([Type.Literal('jpeg'), Type.Literal('png')])),
      quality: Type.Optional(Type.Number({ description: 'Quality 0-100. Defaults to 80.' })),
      profileId: PROFILE_ID_PARAM,
    }),
    async execute(_toolCallId, params, signal) {
      return textResult(
        await request(
          withProfile(
            {
              action: 'captureVideo',
              tabId: params.tabId,
              fps: params.fps ?? 5,
              duration: params.duration ?? 3,
              format: params.format ?? 'jpeg',
              quality: params.quality ?? 80,
            },
            params.profileId,
          ),
          signal
        )
      );
    },
  });

  // ── Evaluate ────────────────────────────────────────────────────────────────
  pi.registerTool({
    name: 'chrome_evaluate',
    label: 'Chrome Evaluate',
    description: 'Evaluate JavaScript on a Chrome tab page using DevTools Protocol.',
    promptSnippet: 'Evaluate custom JavaScript on a Chrome tab page.',
    promptGuidelines: ['Use chrome_evaluate to run arbitrary JS in the page context.'],
    parameters: Type.Object({
      tabId: Type.Number({ description: 'Chrome tab id.' }),
      expression: Type.String({ description: 'JavaScript expression to evaluate.' }),
      returnByValue: Type.Optional(Type.Boolean({ description: 'Return result by value. Defaults to true.' })),
      awaitPromise: Type.Optional(Type.Boolean({ description: 'Await promises. Defaults to true.' })),
      untruncated: Type.Optional(Type.Boolean({ description: 'Return full result without truncation.' })),
      profileId: PROFILE_ID_PARAM,
    }),
    async execute(_toolCallId, params, signal) {
      const data = await request(
        withProfile(
          {
            action: 'evaluateOnPage',
            tabId: params.tabId,
            expression: params.expression,
            returnByValue: params.returnByValue !== false,
            awaitPromise: params.awaitPromise !== false,
          },
          params.profileId,
        ),
        signal
      );

      const response = data as ChromeResponse & { result?: { result?: { type?: string; value?: unknown } } };
      if (
        !params.untruncated &&
        response?.result?.result?.type === 'string' &&
        typeof response.result.result.value === 'string' &&
        response.result.result.value.length > 50000
      ) {
        response.result.result.value =
          response.result.result.value.substring(0, 50000) + '\n...[TRUNCATED. Pass untruncated:true to bypass]';
      }

      return textResult(data);
    },
  });

  // ── Extract Content ─────────────────────────────────────────────────────────
  pi.registerTool({
    name: 'chrome_extract_content',
    label: 'Chrome Extract Content',
    description: 'Extract structured text content from a Chrome tab page.',
    promptSnippet: 'Extract structured page content from a Chrome tab.',
    promptGuidelines: ['Use chrome_extract_content when you need to read page text and structure.'],
    parameters: Type.Object({
      tabId: Type.Number({ description: 'Chrome tab id.' }),
      maxDepth: Type.Optional(Type.Number({ description: 'Max heading depth h1-h6. Defaults to 3.' })),
      maxLength: Type.Optional(Type.Number({ description: 'Max total output length. Defaults to 15000.' })),
      includeLinks: Type.Optional(Type.Boolean({ description: 'Include extracted links. Defaults to true.' })),
      includeTables: Type.Optional(Type.Boolean({ description: 'Include table data. Defaults to true.' })),
      untruncated: Type.Optional(Type.Boolean({ description: 'Return full result without truncation.' })),
      profileId: PROFILE_ID_PARAM,
    }),
    async execute(_toolCallId, params, signal) {
      const data = await runRustBridge(
        'extract-content',
        { args: params as Record<string, unknown> },
        signal,
        ipcTimeoutMs,
      );
      return textResult(data);
    },
  });

  // ── Extract Regions ─────────────────────────────────────────────────────────
  pi.registerTool({
    name: 'chrome_extract_regions',
    label: 'Chrome Extract Regions',
    description: 'Extract visible text regions/containers from a Chrome tab page.',
    promptSnippet: 'Extract content regions from a Chrome tab page.',
    promptGuidelines: ['Use chrome_extract_regions to find repeated content blocks.'],
    parameters: Type.Object({
      tabId: Type.Number({ description: 'Chrome tab id.' }),
      minTextLength: Type.Optional(Type.Number({ description: 'Min text length. Defaults to 30.' })),
      maxResults: Type.Optional(Type.Number({ description: 'Max results. Defaults to 50.' })),
      untruncated: Type.Optional(Type.Boolean({ description: 'Return full text without truncation.' })),
      profileId: PROFILE_ID_PARAM,
    }),
    async execute(_toolCallId, params, signal) {
      const data = await runRustBridge(
        'extract-regions',
        { args: params as Record<string, unknown> },
        signal,
        ipcTimeoutMs,
      );
      return textResult(data);
    },
  });

  // ── Console Logs ────────────────────────────────────────────────────────────
  pi.registerTool({
    name: 'chrome_console_logs',
    label: 'Chrome Console Logs',
    description: 'Capture console log entries from a Chrome tab page.',
    promptSnippet: 'Obtain Chrome JS console logs from a tab page.',
    promptGuidelines: ['Use chrome_console_logs to inspect console output.'],
    parameters: Type.Object({
      tabId: Type.Number({ description: 'Chrome tab id.' }),
      timeoutMs: Type.Optional(Type.Number({ description: 'How long to collect console events.' })),
      profileId: PROFILE_ID_PARAM,
    }),
    async execute(_toolCallId, params, signal) {
      return textResult(
        await request(
          withProfile(
            {
              action: 'getConsoleLogs',
              tabId: params.tabId,
              timeoutMs: params.timeoutMs ?? 2000,
            },
            params.profileId,
          ),
          signal
        )
      );
    },
  });
}
