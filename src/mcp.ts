/**
 * MCP (Model Context Protocol) server for Chrome Controller.
 *
 * Translates MCP tool calls into Native Messaging IPC or HTTP commands.
 */

import http from 'node:http';
import { describeIpcFailure, IpcError as TransportIpcError, sendIpcRequest, type IpcResponse } from './ipc-client.js';
import { getSocketPath } from './native-host.js';
import { HEALTH_CHROME_WAIT_MS, HOST_LOCAL_WAIT_MS, ipcClientTimeoutMs, withChromeWait } from './chrome-wait.js';
import { buildExtractContentExpression, buildExtractRegionsExpression, isNativeOnlyRequest } from './tool-helpers.js';
import { ALLOWED_BATCH_ACTIONS, BATCH_CDP_METHODS } from './server.js';
import { probeHost, type ProbeResult, type HostState } from './watchdog.js';
import {
  normalizeInstanceName,
  readDiscovery,
  validateRelayApiKey,
} from './discovery.js';

export { readDiscovery } from './discovery.js';

const DEFAULT_HTTP_PORT = 8898;

export const HOST_STATE_REMEDIATION: Record<Exclude<HostState, 'alive'> | 'extensionSilent', string> = {
  wedged:
    'The native host process is alive but its event loop is stuck, so it accepts connections and answers nothing. ' +
    'Run `npm run watchdog -- --recover` to clear it (SIGTERM is swallowed in this state and SIGKILL is required), ' +
    'then re-enable the extension at chrome://extensions to make Chrome spawn a fresh host.',
  'stale-socket':
    'A dead host left its socket file behind. The next host start removes it automatically; ' +
    're-enable the extension at chrome://extensions to spawn one.',
  down:
    'No native host is running. Re-enable the extension at chrome://extensions so Chrome spawns it, ' +
    'and confirm the host manifest is registered with `npm run install-host <EXTENSION_ID>`.',
  extensionSilent:
    'The extension service worker is not responding. Toggle the extension off and on at chrome://extensions ' +
    '(Web Store installs have no Reload button, but the enable toggle restarts the service worker).',
};
export const SOCKET_PATH = getSocketPath();

function relayPort(value: string | undefined, fallback: number): number {
  const port = value === undefined ? fallback : Number(value);
  if (!Number.isSafeInteger(port) || port < 1 || port > 65535) {
    throw new Error('Chrome Controller relay HTTP port must be an integer from 1 to 65535');
  }
  return port;
}

export function getConfig(): { httpPort: number; apiKey: string } {
  const instance = normalizeInstanceName(process.env.CHROME_CONTROLLER_INSTANCE || 'default');
  const discovery = readDiscovery(instance);
  if (process.env.API_KEY) {
    return {
      httpPort: relayPort(process.env.HTTP_PORT, discovery?.httpPort ?? DEFAULT_HTTP_PORT),
      apiKey: validateRelayApiKey(process.env.API_KEY),
    };
  }
  if (process.env.HTTP_PORT) {
    const httpPort = relayPort(process.env.HTTP_PORT, DEFAULT_HTTP_PORT);
    if (discovery?.httpPort === httpPort) return { httpPort, apiKey: discovery.apiKey };
    throw new Error('RELAY_CONFIG_UNAVAILABLE: HTTP_PORT requires API_KEY or a matching private discovery file');
  }
  if (discovery) return { httpPort: discovery.httpPort, apiKey: discovery.apiKey };
  throw new Error('RELAY_CONFIG_UNAVAILABLE: no private Chrome Controller discovery file or explicit API_KEY is available');
}

export const HEALTH_PROBE_TIMEOUT_MS = HOST_LOCAL_WAIT_MS;
/** The host's wait for Chrome during a health check. The IPC client's wait is
 *  derived from it (see chrome-wait.ts), so the host's definitive "Chrome did
 *  not answer" always wins the race against the client's ambiguous timeout. */
export { HEALTH_CHROME_WAIT_MS };

/**
 * Builds the health report. A wedged host keeps its socket bound and answers
 * nothing, so the host is probed first and Chrome is only consulted once the
 * host is known to be responsive -- otherwise this tool hangs and still cannot
 * say which side failed.
 */
function extractProfilesFromHostInfo(info: unknown): unknown[] | undefined {
  if (!info || typeof info !== 'object' || Array.isArray(info)) return undefined;
  const profiles = (info as { profiles?: unknown }).profiles;
  return Array.isArray(profiles) ? profiles : undefined;
}

export async function buildHealthReport(
  probe: () => Promise<ProbeResult>,
  queryTabs: () => Promise<unknown>,
  fetchHostStatus?: () => Promise<unknown>,
): Promise<Record<string, unknown>> {
  let host: ProbeResult;
  try {
    host = await probe();
  } catch (error) {
    return {
      success: false,
      hostState: 'unknown',
      extensionConnected: false,
      detail: `Could not probe the native host: ${(error as Error).message}`,
      remediation: HOST_STATE_REMEDIATION.down,
    };
  }

  if (host.state !== 'alive') {
    return {
      success: false,
      hostState: host.state,
      extensionConnected: false,
      detail: host.detail,
      remediation: HOST_STATE_REMEDIATION[host.state],
    };
  }

  try {
    const result = await queryTabs();
    let profiles = extractProfilesFromHostInfo(host.liveness);
    if (!profiles && fetchHostStatus) {
      try {
        profiles = extractProfilesFromHostInfo(await fetchHostStatus());
      } catch {
        // Older hosts may not implement hostStatus; ignore safely.
      }
    }
    return {
      success: true,
      hostState: 'alive',
      extensionConnected: true,
      ...(profiles ? { profiles } : {}),
      result,
    };
  } catch (error) {
    let profiles = extractProfilesFromHostInfo(host.liveness);
    if (!profiles && fetchHostStatus) {
      try {
        profiles = extractProfilesFromHostInfo(await fetchHostStatus());
      } catch {
        // Older hosts may not implement hostStatus; ignore safely.
      }
    }
    return {
      success: false,
      hostState: 'alive',
      extensionConnected: false,
      ...(profiles ? { profiles } : {}),
      detail: `Native host is healthy but Chrome did not answer: ${(error as Error).message}`,
      remediation: HOST_STATE_REMEDIATION.extensionSilent,
    };
  }
}

/**
 * The host answered `{ success: false }`. This is not a transport failure: its
 * message is the command's real result (e.g. Chrome refusing to script the
 * Web Store), so it is surfaced verbatim and never replayed over the relay.
 */
export class HostRejectedError extends Error {
  readonly kind = 'rejected';

  constructor(message: string) {
    super(message);
    this.name = 'HostRejectedError';
  }
}

/**
 * What sendCommand rejects with on the IPC path: a transport failure
 * (see ipc-client.ts for its kinds) or the host's own rejection.
 */
export type IpcError = TransportIpcError | HostRejectedError;

const RELAY_HINT = 'set CHROME_CONTROLLER_ALLOW_RELAY=1 or HTTP_PORT';

/** Turns a raw IPC failure into the message an operator or agent acts on. */
function describeMcpIpcFailure(error: TransportIpcError, socketPath: string, nativeOnly: boolean): TransportIpcError {
  // The relay hint would be wrong here: enabling the relay cannot help.
  if (error.kind === 'unavailable' && nativeOnly) {
    return new TransportIpcError('unavailable',
      `NATIVE_IPC_UNAVAILABLE: Native Messaging IPC at ${socketPath} is unavailable (${error.message}). ` +
      'This action carries sensitive data and is never sent over the relay.');
  }
  return describeIpcFailure(error, socketPath, RELAY_HINT);
}

/** Resolves the host's result, or rejects with its `success: false` answer. */
function unwrapHostAnswer(answer: IpcResponse, socketPath: string): unknown {
  if (typeof answer.success !== 'boolean') {
    // The host was reached, so this is labelled like any other protocol error.
    throw describeMcpIpcFailure(
      new TransportIpcError('protocol', 'returned a malformed response without a boolean success'), socketPath, false);
  }
  if (!answer.success) throw new HostRejectedError(typeof answer.error === 'string' ? answer.error : 'IPC command failed');
  return answer.result;
}

/**
 * Sends one request over IPC. Resolves with the host's raw answer, or with
 * `undefined` when the socket could not be reached and the relay may be used
 * instead. Every other failure is thrown: the host may already have run the
 * command, so replaying it over the relay could run it twice.
 */
async function tryIpc(
  socketPath: string,
  payload: Record<string, unknown>,
  ipcTimeoutMs: number,
  mayRelay: boolean,
  nativeOnly: boolean,
): Promise<IpcResponse | undefined> {
  try {
    return await sendIpcRequest(socketPath, payload, ipcTimeoutMs);
  } catch (ipcErr) {
    // An invalid timeout or unserializable payload is a caller bug, not a transport failure.
    if (!(ipcErr instanceof TransportIpcError)) throw ipcErr;
    if (ipcErr.kind !== 'unavailable' || !mayRelay) throw describeMcpIpcFailure(ipcErr, socketPath, nativeOnly);
    console.error(`[chrome-controller-mcp] Native Messaging IPC unavailable (${ipcErr.message}), falling back to HTTP relay...`);
    return undefined;
  }
}

/**
 * Sends one command to Chrome over Native Messaging IPC, or the relay when
 * enabled. The IPC wait is derived from the host's own deadline for this
 * request. `ipcTimeoutMs` overrides it only for tests of the transport itself:
 * a shorter client wait is exactly what replaces the host's definitive answer
 * with an ambiguous NATIVE_IPC_TIMEOUT, so tools never pass it.
 */
function isNativeOnly(action: string, params: Record<string, unknown>): boolean {
  return isNativeOnlyRequest(action, params);
}

export async function sendCommand(
  action: string,
  requestParams: Record<string, unknown> = {},
  ipcTimeoutMs?: number,
): Promise<unknown> {
  const params = withChromeWait(action, requestParams);
  const allowRelay = process.env.CHROME_CONTROLLER_ALLOW_RELAY === '1' || Boolean(process.env.HTTP_PORT);
  const nativeOnly = isNativeOnly(action, params);
  const socketPath = getSocketPath();

  if (!process.env.HTTP_PORT || nativeOnly) {
    const answer = await tryIpc(socketPath, { action, ...params }, ipcTimeoutMs ?? ipcClientTimeoutMs(action, params), allowRelay && !nativeOnly, nativeOnly);
    if (answer) return unwrapHostAnswer(answer, socketPath);
  }

  const { httpPort: HTTP_PORT, apiKey: API_KEY } = getConfig();
  return new Promise((resolve, reject) => {
    const data = JSON.stringify({ ...params, action });
    const req = http.request(
      {
        hostname: '127.0.0.1',
        port: HTTP_PORT,
        path: '/',
        method: 'POST',
        headers: {
          'Content-Type': 'application/json',
          'x-api-key': API_KEY,
          'Content-Length': Buffer.byteLength(data),
        },
      },
      (res) => {
        let body = '';
        res.on('data', (chunk: Buffer) => { body += chunk.toString(); });
        res.on('end', () => {
          try {
            const parsed = JSON.parse(body) as { success?: boolean; result?: unknown; error?: string; results?: unknown };
            // The relay answers a batch with the BatchResult itself, not wrapped in
            // `result`, and with 207 when an item failed; IPC returns the same
            // BatchResult as its result. Either way the caller gets it whole.
            if (action === 'batch' && (res.statusCode === 200 || res.statusCode === 207) && Array.isArray(parsed.results)) {
              resolve(parsed);
            } else if (res.statusCode === 200 && parsed.success) {
              resolve(parsed.result);
            } else {
              reject(new Error(parsed.error ?? `HTTP ${res.statusCode}`));
            }
          } catch (e) {
            reject(new Error(`Failed to parse response: ${(e as Error).message}`));
          }
        });
      }
    );
    req.on('error', reject);
    req.write(data);
    req.end();
  });
}

/** The batch chrome_type_text sends: attach the debugger, then insert the text over CDP. */
export function buildTypeTextBatch(args: Record<string, unknown>): Record<string, unknown> {
  return {
    mode: 'sequential',
    ...(args.profileId !== undefined ? { profileId: args.profileId } : {}),
    actions: [
      { action: 'ensureDebugger', tabId: args.tabId },
      {
        action: 'sendCommand',
        tabId: args.tabId,
        method: 'Input.insertText',
        commandParams: {
          text: args.text,
          animateTyping: !args.instant,
          typingDelayMs: args.typingDelayMs ?? 50,
          sound: args.sound !== false,
        },
      },
    ],
  };
}

/** The batch chrome_mouse sends: attach the debugger, then dispatch the mouse events over CDP. */
export function buildMouseBatch(args: Record<string, unknown>): Record<string, unknown> {
  const mouseType = (args.type ?? args.action ?? 'click') as string;
  const button = (args.button as string) ?? (mouseType === 'move' ? 'none' : 'left');
  const clickCount = (args.clickCount as number) || 1;
  const event = (commandParams: Record<string, unknown>) => ({
    action: 'sendCommand',
    tabId: args.tabId,
    method: 'Input.dispatchMouseEvent',
    commandParams,
  });
  const move = event({ type: 'mouseMoved', x: args.x, y: args.y, button: 'none' });
  const press = event({ type: 'mousePressed', x: args.x, y: args.y, button, clickCount });
  const release = event({ type: 'mouseReleased', x: args.x, y: args.y, button, clickCount });
  const actions =
    mouseType === 'move' ? [move] :
    mouseType === 'press' ? [press] :
    mouseType === 'release' ? [release] :
    [move, press, release];
  return {
    mode: 'sequential',
    ...(args.profileId !== undefined ? { profileId: args.profileId } : {}),
    actions: [{ action: 'ensureDebugger', tabId: args.tabId }, ...actions],
  };
}

export async function handleMcpToolCall(
  toolName: string,
  args: Record<string, unknown> = {},
  runCommand: (action: string, params?: Record<string, unknown>) => Promise<unknown> = sendCommand,
) {
  const withProfile = (params: Record<string, unknown>): Record<string, unknown> =>
    args.profileId !== undefined ? { ...params, profileId: args.profileId } : params;

  if (toolName === 'chrome_controller_health') {
    const report = await buildHealthReport(
      () => probeHost(getSocketPath(), HEALTH_PROBE_TIMEOUT_MS),
      () => runCommand('queryTabs', { timeoutMs: HEALTH_CHROME_WAIT_MS }),
      () => runCommand('hostStatus'),
    );
    return { content: [{ type: 'text', text: JSON.stringify(report, null, 2) }] };
  }

  if (toolName === 'chrome_query_tabs') {
    const result = await runCommand('queryTabs', withProfile({ queryInfo: args.queryInfo ?? {} }));
    return { content: [{ type: 'text', text: JSON.stringify(result, null, 2) }] };
  }

  if (toolName === 'chrome_create_tab') {
    const result = await runCommand(
      'createTab',
      withProfile({
        url: args.url,
        active: args.active,
        ...(args.windowId !== undefined ? { windowId: args.windowId } : {}),
      }),
    );
    return { content: [{ type: 'text', text: JSON.stringify(result, null, 2) }] };
  }

  if (toolName === 'chrome_select_tab') {
    const result = await runCommand('selectTab', withProfile({ tabId: args.tabId, activate: args.activate }));
    return { content: [{ type: 'text', text: JSON.stringify(result, null, 2) }] };
  }

  if (toolName === 'chrome_release_tab') {
    const result = await runCommand('releaseTab', withProfile({ tabId: args.tabId, reason: args.reason }));
    return { content: [{ type: 'text', text: JSON.stringify(result, null, 2) }] };
  }

  if (toolName === 'chrome_click') {
    const result = await runCommand('clickSelector', withProfile({ tabId: args.tabId, selector: args.selector, elementId: args.elementId }));
    return { content: [{ type: 'text', text: JSON.stringify(result, null, 2) }] };
  }

  if (toolName === 'chrome_fill') {
    const result = await runCommand('fillSelector', withProfile({ tabId: args.tabId, selector: args.selector, elementId: args.elementId, text: args.text }));
    return { content: [{ type: 'text', text: JSON.stringify(result, null, 2) }] };
  }

  if (toolName === 'chrome_select_option') {
    const result = await runCommand('selectOption', withProfile({ tabId: args.tabId, selector: args.selector, elementId: args.elementId, value: args.value }));
    return { content: [{ type: 'text', text: JSON.stringify(result, null, 2) }] };
  }

  if (toolName === 'chrome_snapshot_elements') {
    const result = await runCommand('snapshotElements', withProfile({ tabId: args.tabId, showOverlay: args.showOverlay }));
    return { content: [{ type: 'text', text: JSON.stringify(result, null, 2) }] };
  }

  if (toolName === 'chrome_get_page_errors') {
    const result = await runCommand('getPageErrors', withProfile({ tabId: args.tabId }));
    return { content: [{ type: 'text', text: JSON.stringify(result, null, 2) }] };
  }

  if (toolName === 'chrome_screenshot') {
    const data = await runCommand('captureScreenshot', withProfile({ tabId: args.tabId, screenshotOptions: { format: args.format ?? 'png', quality: args.quality } }));
    return { content: [{ type: 'text', text: JSON.stringify(data, null, 2) }] };
  }

  if (toolName === 'chrome_capture_video') {
    const data = await runCommand('captureVideo', withProfile({ tabId: args.tabId, fps: args.fps, duration: args.duration, format: args.format, quality: args.quality }));
    return { content: [{ type: 'text', text: JSON.stringify(data, null, 2) }] };
  }

  if (toolName === 'chrome_evaluate') {
    const data = await runCommand('evaluateOnPage', withProfile({ tabId: args.tabId, expression: args.expression, returnByValue: args.returnByValue !== false, awaitPromise: args.awaitPromise !== false }));
    return { content: [{ type: 'text', text: JSON.stringify(data, null, 2) }] };
  }

  if (toolName === 'chrome_batch') {
    const result = await runCommand('batch', withProfile({ mode: args.mode, stopOnError: args.stopOnError, actions: args.actions }));
    return { content: [{ type: 'text', text: JSON.stringify(result, null, 2) }] };
  }

  if (toolName === 'chrome_type_text') {
    const result = await runCommand('batch', buildTypeTextBatch(args));
    return { content: [{ type: 'text', text: JSON.stringify(result, null, 2) }] };
  }

  if (toolName === 'chrome_mouse') {
    const result = await runCommand('batch', buildMouseBatch(args));
    return { content: [{ type: 'text', text: JSON.stringify(result, null, 2) }] };
  }

  if (toolName === 'chrome_extract_content') {
    const expression = buildExtractContentExpression(args);
    const data = await runCommand('evaluateOnPage', withProfile({ tabId: args.tabId, expression, returnByValue: true, awaitPromise: true }));
    return { content: [{ type: 'text', text: JSON.stringify(data, null, 2) }] };
  }

  if (toolName === 'chrome_extract_regions') {
    const expression = buildExtractRegionsExpression(args);
    const data = await runCommand('evaluateOnPage', withProfile({ tabId: args.tabId, expression, returnByValue: true, awaitPromise: true }));
    return { content: [{ type: 'text', text: JSON.stringify(data, null, 2) }] };
  }

  if (toolName === 'chrome_console_logs') {
    const result = await runCommand('getConsoleLogs', withProfile({ tabId: args.tabId, timeoutMs: args.timeoutMs ?? 2000 }));
    return { content: [{ type: 'text', text: JSON.stringify(result, null, 2) }] };
  }

  if (toolName === 'chrome_cleanup_ai_tabs') {
    const result = await runCommand('cleanupManagedTabs', withProfile({ closeTabs: args.closeTabs === true, windowId: args.windowId }));
    return { content: [{ type: 'text', text: JSON.stringify(result, null, 2) }] };
  }

  throw new Error(`Unknown MCP tool: ${toolName}`);
}

const PROFILE_ID_SCHEMA = {
  type: 'string',
  description: 'Optional Chrome profile id (from chrome_query_tabs or chrome_controller_health) when targeting a specific Chrome account/profile.',
};

const QUERY_INFO_SCHEMA = {
  type: 'object',
  description: 'Chrome tabs.query filter object.',
  properties: {
    active: { type: 'boolean', description: 'Whether the tabs are active in their windows.' },
    pinned: { type: 'boolean', description: 'Whether the tabs are pinned.' },
    audible: { type: 'boolean', description: 'Whether the tabs are audible.' },
    muted: { type: 'boolean', description: 'Whether the tabs are muted.' },
    highlighted: { type: 'boolean', description: 'Whether the tabs are highlighted.' },
    discarded: { type: 'boolean', description: 'Whether the tabs are discarded.' },
    autoDiscardable: { type: 'boolean', description: 'Whether the tabs can be discarded automatically by the browser.' },
    currentWindow: { type: 'boolean', description: 'Whether the tabs are in the current window.' },
    lastFocusedWindow: { type: 'boolean', description: 'Whether the tabs are in the last focused window.' },
    status: { type: 'string', enum: ['unloaded', 'loading', 'complete'], description: 'Tab loading status.' },
    title: { type: 'string', description: 'Match page titles against a pattern.' },
    url: { type: 'string', description: 'Match tabs against a URL pattern.' },
    groupId: { type: 'number', description: 'ID of the group that the tabs are in.' },
    windowId: { type: 'number', description: 'ID of the parent window.' },
    windowType: { type: 'string', enum: ['normal', 'popup', 'panel', 'app', 'devtools'], description: 'Type of window the tabs are in.' },
    index: { type: 'number', description: 'Position of the tabs within their windows.' },
  },
};

const BATCH_ACTION_ITEM_SCHEMA = {
  type: 'object',
  description: 'One Chrome Controller action payload to execute in the batch.',
  required: ['action'],
  properties: {
    action: {
      type: 'string',
      enum: Array.from(ALLOWED_BATCH_ACTIONS),
      description: 'Allowed Chrome Controller batch action name.',
    },
    profileId: PROFILE_ID_SCHEMA,
    tabId: { type: 'number', description: 'Target Chrome tab id.' },
    url: { type: 'string', description: 'URL for createTab or updateTab.' },
    active: {
      type: 'boolean',
      description: 'Whether the tab or visual highlight is active (createTab, updateTab, visualizeAction).',
    },
    queryInfo: QUERY_INFO_SCHEMA,
    activate: { type: 'boolean', description: 'Whether to activate the tab (selectTab).' },
    funcBody: { type: 'string', description: 'JavaScript function body to execute (executeScript).' },
    requiredVersion: { type: 'string', description: 'Chrome DevTools Protocol version, default 1.3.' },
    selector: { type: 'string', description: 'CSS selector for clickSelector, fillSelector, or selectOption.' },
    elementId: { type: 'number', description: 'Numerical element id tag from snapshotElements.' },
    text: { type: 'string', description: 'Text to fill into an input (fillSelector).' },
    value: { type: 'string', description: 'Option value to select (selectOption).' },
    showOverlay: { type: 'boolean', description: 'Whether to show visual element badges (snapshotElements).' },
    screenshotOptions: {
      type: 'object',
      description: 'Options for captureScreenshot.',
      properties: {
        format: { type: 'string', enum: ['png', 'jpeg', 'webp'], description: 'Image format.' },
        quality: { type: 'number', description: 'Compression quality 0-100.' },
        fromSurface: { type: 'boolean', description: 'Capture from surface rather than view.' },
        captureBeyondViewport: { type: 'boolean', description: 'Capture beyond the viewport.' },
      },
    },
    fps: { type: 'number', description: 'Frames per second (captureVideo).' },
    duration: { type: 'number', description: 'Recording duration in seconds (captureVideo).' },
    format: { type: 'string', enum: ['jpeg', 'png'], description: 'Frame image format (captureVideo).' },
    quality: { type: 'number', description: 'Frame compression quality 0-100 (captureVideo).' },
    reason: { type: 'string', description: 'Reason shown when releasing a tab (releaseTab).' },
    type: { type: 'string', description: 'Visual action type (visualizeAction).' },
    x: { type: 'number', description: 'X coordinate in pixels (visualizeAction).' },
    y: { type: 'number', description: 'Y coordinate in pixels (visualizeAction).' },
    detail: { type: 'string', description: 'Detail text shown in the overlay feed (visualizeAction).' },
    button: { type: 'string', enum: ['none', 'left', 'middle', 'right'], description: 'Mouse button (visualizeAction).' },
    expression: { type: 'string', description: 'JavaScript expression to evaluate (evaluateOnPage).' },
    returnByValue: { type: 'boolean', description: 'Return evaluation result by value (evaluateOnPage).' },
    awaitPromise: { type: 'boolean', description: 'Await returned promises (evaluateOnPage).' },
    timeoutMs: {
      type: 'number',
      description: 'Collection window in ms for getConsoleLogs, or explicit per-item wait in ms.',
    },
    requestTimeoutMs: { type: 'number', description: 'Explicit per-item request timeout in ms (1-120000).' },
    closeTabs: { type: 'boolean', description: 'Close AI Tool tabs instead of releasing them (cleanupManagedTabs).' },
    windowId: { type: 'number', description: 'Target window id (cleanupManagedTabs).' },
    hidden: { type: 'boolean', description: 'Hide or show the page overlay (setOverlayHidden).' },
    method: {
      type: 'string',
      enum: Array.from(BATCH_CDP_METHODS),
      description: 'Allowed CDP input method for sendCommand.',
    },
    commandParams: {
      type: 'object',
      description: 'Parameters for allowed sendCommand CDP methods (Input.insertText or Input.dispatchMouseEvent).',
      properties: {
        text: { type: 'string', description: 'Text to insert (Input.insertText).' },
        animateTyping: { type: 'boolean', description: 'Animate typing character-by-character (Input.insertText).' },
        typingDelayMs: { type: 'number', description: 'Delay per character in ms (Input.insertText).' },
        typingJitterMs: { type: 'number', description: 'Per-character delay jitter in ms (Input.insertText).' },
        sound: { type: 'boolean', description: 'Play typing sound (Input.insertText).' },
        type: {
          type: 'string',
          enum: ['mouseMoved', 'mousePressed', 'mouseReleased', 'mouseWheel'],
          description: 'Mouse event type (Input.dispatchMouseEvent).',
        },
        x: { type: 'number', description: 'X coordinate in pixels (Input.dispatchMouseEvent).' },
        y: { type: 'number', description: 'Y coordinate in pixels (Input.dispatchMouseEvent).' },
        button: {
          type: 'string',
          enum: ['none', 'left', 'middle', 'right'],
          description: 'Mouse button (Input.dispatchMouseEvent).',
        },
        clickCount: { type: 'number', description: 'Click count (Input.dispatchMouseEvent).' },
        modifiers: { type: 'number', description: 'Bit field of pressed modifier keys (Input.dispatchMouseEvent).' },
        buttons: { type: 'number', description: 'Bit field of pressed mouse buttons (Input.dispatchMouseEvent).' },
        deltaX: { type: 'number', description: 'Horizontal wheel delta in CSS pixels (Input.dispatchMouseEvent).' },
        deltaY: { type: 'number', description: 'Vertical wheel delta in CSS pixels (Input.dispatchMouseEvent).' },
      },
    },
  },
};

async function main(): Promise<void> {
  const { Server } = await import('@modelcontextprotocol/sdk/server/index.js');
  const { StdioServerTransport } = await import('@modelcontextprotocol/sdk/server/stdio.js');
  const { CallToolRequestSchema, ListToolsRequestSchema } = await import('@modelcontextprotocol/sdk/types.js');

  const server = new Server(
    { name: 'chrome-controller', version: '1.3.3' },
    { capabilities: { tools: {} } }
  );

  server.setRequestHandler(ListToolsRequestSchema, async () => ({
    tools: [
      {
        name: 'chrome_controller_health',
        description: 'Check if the Chrome extension is connected and healthy.',
        inputSchema: { type: 'object', properties: {} },
      },
      {
        name: 'chrome_query_tabs',
        description: 'List visible Chrome tabs across connected profiles.',
        inputSchema: {
          type: 'object',
          properties: {
            queryInfo: QUERY_INFO_SCHEMA,
            profileId: PROFILE_ID_SCHEMA,
          },
        },
      },
      {
        name: 'chrome_create_tab',
        description: 'Open a URL in Chrome.',
        inputSchema: {
          type: 'object',
          properties: {
            url: { type: 'string', description: 'URL to open.' },
            active: { type: 'boolean', description: 'Make active.' },
            windowId: { type: 'number', description: 'Target Chrome window id.' },
            profileId: PROFILE_ID_SCHEMA,
          },
          required: ['url'],
        },
      },
      {
        name: 'chrome_select_tab',
        description: 'Select controlled tab.',
        inputSchema: {
          type: 'object',
          properties: {
            tabId: { type: 'number' },
            activate: { type: 'boolean' },
            profileId: PROFILE_ID_SCHEMA,
          },
          required: ['tabId'],
        },
      },
      {
        name: 'chrome_release_tab',
        description: 'Release controlled tab marker.',
        inputSchema: {
          type: 'object',
          properties: {
            tabId: { type: 'number' },
            reason: { type: 'string' },
            profileId: PROFILE_ID_SCHEMA,
          },
          required: ['tabId'],
        },
      },
      {
        name: 'chrome_click',
        description: 'Click element by CSS selector or elementId tag.',
        inputSchema: {
          type: 'object',
          properties: {
            tabId: { type: 'number' },
            selector: { type: 'string' },
            elementId: { type: 'number' },
            profileId: PROFILE_ID_SCHEMA,
          },
          required: ['tabId'],
        },
      },
      {
        name: 'chrome_fill',
        description: 'Fill text into input/textarea by selector or elementId tag.',
        inputSchema: {
          type: 'object',
          properties: {
            tabId: { type: 'number' },
            selector: { type: 'string' },
            elementId: { type: 'number' },
            text: { type: 'string' },
            profileId: PROFILE_ID_SCHEMA,
          },
          required: ['tabId', 'text'],
        },
      },
      {
        name: 'chrome_select_option',
        description: 'Choose option in dropdown select by selector or elementId tag.',
        inputSchema: {
          type: 'object',
          properties: {
            tabId: { type: 'number' },
            selector: { type: 'string' },
            elementId: { type: 'number' },
            value: { type: 'string' },
            profileId: PROFILE_ID_SCHEMA,
          },
          required: ['tabId', 'value'],
        },
      },
      {
        name: 'chrome_snapshot_elements',
        description: 'Scan interactive page elements with numerical visual tags.',
        inputSchema: {
          type: 'object',
          properties: {
            tabId: { type: 'number' },
            showOverlay: { type: 'boolean' },
            profileId: PROFILE_ID_SCHEMA,
          },
          required: ['tabId'],
        },
      },
      {
        name: 'chrome_get_page_errors',
        description: 'Retrieve trapped window, console.error, and network errors.',
        inputSchema: {
          type: 'object',
          properties: {
            tabId: { type: 'number' },
            profileId: PROFILE_ID_SCHEMA,
          },
          required: ['tabId'],
        },
      },
      {
        name: 'chrome_screenshot',
        description: 'Capture screenshot of Chrome tab via CDP.',
        inputSchema: {
          type: 'object',
          properties: {
            tabId: { type: 'number' },
            format: { type: 'string', enum: ['png', 'jpeg', 'webp'] },
            quality: { type: 'number' },
            profileId: PROFILE_ID_SCHEMA,
          },
          required: ['tabId'],
        },
      },
      {
        name: 'chrome_capture_video',
        description: 'Capture video stream from Chrome tab.',
        inputSchema: {
          type: 'object',
          properties: {
            tabId: { type: 'number' },
            fps: { type: 'number' },
            duration: { type: 'number' },
            format: { type: 'string', enum: ['jpeg', 'png'] },
            quality: { type: 'number' },
            profileId: PROFILE_ID_SCHEMA,
          },
          required: ['tabId'],
        },
      },
      {
        name: 'chrome_evaluate',
        description: 'Evaluate JS in Chrome tab.',
        inputSchema: {
          type: 'object',
          properties: {
            tabId: { type: 'number' },
            expression: { type: 'string' },
            returnByValue: { type: 'boolean' },
            awaitPromise: { type: 'boolean' },
            profileId: PROFILE_ID_SCHEMA,
          },
          required: ['tabId', 'expression'],
        },
      },
      {
        name: 'chrome_batch',
        description: 'Send batch of Chrome actions.',
        inputSchema: {
          type: 'object',
          properties: {
            mode: { type: 'string', enum: ['parallel', 'sequential'] },
            stopOnError: { type: 'boolean' },
            actions: {
              type: 'array',
              description: 'Ordered list of Chrome Controller action payloads to execute.',
              minItems: 1,
              items: BATCH_ACTION_ITEM_SCHEMA,
            },
            profileId: PROFILE_ID_SCHEMA,
          },
          required: ['actions'],
        },
      },
      {
        name: 'chrome_type_text',
        description: 'Type text into focused Chrome field with realistic typing delay or instant mode.',
        inputSchema: {
          type: 'object',
          properties: {
            tabId: { type: 'number', description: 'Chrome tab id.' },
            text: { type: 'string', description: 'Text to insert.' },
            typingDelayMs: { type: 'number', description: 'Delay per character in ms. Default 50.' },
            sound: { type: 'boolean', description: 'Enable typing sounds. Default true.' },
            instant: { type: 'boolean', description: 'Insert instantly without delay. Default false.' },
            profileId: PROFILE_ID_SCHEMA,
          },
          required: ['tabId', 'text'],
        },
      },
      {
        name: 'chrome_mouse',
        description: 'Simulate mouse movement or click in Chrome tab via CDP.',
        inputSchema: {
          type: 'object',
          properties: {
            tabId: { type: 'number', description: 'Chrome tab id.' },
            action: { type: 'string', enum: ['move', 'press', 'release', 'click'], description: 'Mouse action.' },
            x: { type: 'number', description: 'X coordinate in pixels.' },
            y: { type: 'number', description: 'Y coordinate in pixels.' },
            button: { type: 'string', enum: ['none', 'left', 'middle', 'right'], description: 'Mouse button.' },
            clickCount: { type: 'number', description: 'Click count. Default 1.' },
            profileId: PROFILE_ID_SCHEMA,
          },
          required: ['tabId', 'action', 'x', 'y'],
        },
      },
      {
        name: 'chrome_extract_content',
        description: 'Extract structured text content (headings, sections, links, tables) from a Chrome tab.',
        inputSchema: {
          type: 'object',
          properties: {
            tabId: { type: 'number', description: 'Chrome tab id.' },
            maxDepth: { type: 'number', description: 'Max heading depth 1-6. Default 3.' },
            maxLength: { type: 'number', description: 'Max total length. Default 15000.' },
            includeLinks: { type: 'boolean', description: 'Include extracted links. Default true.' },
            includeTables: { type: 'boolean', description: 'Include table data. Default true.' },
            untruncated: { type: 'boolean', description: 'Bypass truncation. Default false.' },
            profileId: PROFILE_ID_SCHEMA,
          },
          required: ['tabId'],
        },
      },
      {
        name: 'chrome_extract_regions',
        description: 'Extract visible text regions/cards from a Chrome tab page.',
        inputSchema: {
          type: 'object',
          properties: {
            tabId: { type: 'number', description: 'Chrome tab id.' },
            minTextLength: { type: 'number', description: 'Min text length. Default 30.' },
            maxResults: { type: 'number', description: 'Max results. Default 50.' },
            untruncated: { type: 'boolean', description: 'Return full text without truncation.' },
            profileId: PROFILE_ID_SCHEMA,
          },
          required: ['tabId'],
        },
      },
      {
        name: 'chrome_console_logs',
        description: 'Capture console log entries from a Chrome tab page.',
        inputSchema: {
          type: 'object',
          properties: {
            tabId: { type: 'number', description: 'Chrome tab id.' },
            timeoutMs: { type: 'number', description: 'Collection window in ms. Default 2000.' },
            profileId: PROFILE_ID_SCHEMA,
          },
          required: ['tabId'],
        },
      },
      {
        name: 'chrome_cleanup_ai_tabs',
        description: 'Clean up or release tabs managed by AI tools.',
        inputSchema: {
          type: 'object',
          properties: {
            closeTabs: { type: 'boolean', description: 'Close tabs instead of releasing. Default false.' },
            windowId: { type: 'number', description: 'Target window id.' },
            profileId: PROFILE_ID_SCHEMA,
          },
        },
      },
    ],
  }));

  server.setRequestHandler(CallToolRequestSchema, async (request) => {
    const { name: toolName, arguments: args = {} } = request.params;

    try {
      return await handleMcpToolCall(toolName, args as Record<string, unknown>);
    } catch (error) {
      return {
        isError: true,
        content: [{ type: 'text', text: `Error: ${(error as Error).message}` }],
      };
    }
  });

  const transport = new StdioServerTransport();
  await server.connect(transport);
}

if (typeof require !== 'undefined' && require.main === module) {
  main().catch((error: Error) => {
    console.error('Fatal error in MCP server:', error);
    process.exit(1);
  });
} else if (import.meta.url.endsWith('/mcp.js') || import.meta.url.endsWith('/mcp.ts')) {
  const isMainModule = process.argv[1]?.replace(/\.js$/, '.ts') === import.meta.url.replace(/\.js$/, '.ts')
    || process.argv[1]?.endsWith('mcp.ts')
    || process.argv[1]?.endsWith('mcp.js');
  if (isMainModule) {
    main().catch((error: Error) => {
      console.error('Fatal error in MCP server:', error);
      process.exit(1);
    });
  }
}
