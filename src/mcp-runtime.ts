/**
 * Heavy runtime dependencies for executing MCP tool calls (Native Messaging IPC,
 * PQC transport, watchdog probes, HTTP relay). Loaded lazily on first tool call
 * so MCP server startup and discovery (`initialize`, `tools/list`) stay fast.
 */

import http from 'node:http';
import {
  describeIpcFailure,
  IpcError as TransportIpcError,
  sendIpcRequest,
  type IpcResponse,
} from './ipc-client.js';
import { getSocketPath } from './socket-path.js';
import {
  HEALTH_CHROME_WAIT_MS,
  HOST_LOCAL_WAIT_MS,
  ipcClientTimeoutMs,
  withChromeWait,
} from './chrome-wait.js';
import {
  buildExtractContentExpression,
  buildExtractRegionsExpression,
  isNativeOnlyRequest,
} from './tool-helpers.js';
import { probeHost, type ProbeResult } from './watchdog.js';
import {
  buildMouseBatch,
  buildTypeTextBatch,
  getConfig,
  HOST_STATE_REMEDIATION,
  HostRejectedError,
} from './mcp-shared.js';

/**
 * What sendCommand rejects with on the IPC path: a transport failure
 * (see ipc-client.ts for its kinds) or the host's own rejection.
 */
export type IpcError = TransportIpcError | HostRejectedError;

const HEALTH_PROBE_TIMEOUT_MS = HOST_LOCAL_WAIT_MS;
const RELAY_HINT = 'set CHROME_CONTROLLER_ALLOW_RELAY=1 or HTTP_PORT';

function extractProfilesFromHostInfo(info: unknown): unknown[] | undefined {
  if (!info || typeof info !== 'object' || Array.isArray(info)) return undefined;
  const profiles = (info as { profiles?: unknown }).profiles;
  return Array.isArray(profiles) ? profiles : undefined;
}

/**
 * Builds the health report. A wedged host keeps its socket bound and answers
 * nothing, so the host is probed first and Chrome is only consulted once the
 * host is known to be responsive -- otherwise this tool hangs and still cannot
 * say which side failed.
 */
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

function isNativeOnly(action: string, params: Record<string, unknown>): boolean {
  return isNativeOnlyRequest(action, params);
}

/**
 * Sends one command to Chrome over Native Messaging IPC, or the relay when
 * enabled. The IPC wait is derived from the host's own deadline for this
 * request. `ipcTimeoutMs` overrides it only for tests of the transport itself:
 * a shorter client wait is exactly what replaces the host's definitive answer
 * with an ambiguous NATIVE_IPC_TIMEOUT, so tools never pass it.
 */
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
