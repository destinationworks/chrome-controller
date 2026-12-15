/**
 * MCP (Model Context Protocol) server for Chrome Controller.
 *
 * Startup (`initialize`, `ping`, `tools/list`) uses zero external dependencies
 * and zero heavy transport modules so stdio handshakes complete immediately even
 * under heavy system contention. IPC, PQC crypto, watchdog probes, and HTTP
 * relay logic are loaded lazily on the first tool call via `./mcp-runtime.js`.
 */

import { HEALTH_CHROME_WAIT_MS, HOST_LOCAL_WAIT_MS } from './chrome-wait.js';
import { ALLOWED_BATCH_ACTIONS, BATCH_CDP_METHODS } from './batch-constants.js';
import { SOCKET_PATH } from './socket-path.js';
import {
  buildMouseBatch,
  buildTypeTextBatch,
  getConfig,
  HOST_STATE_REMEDIATION,
  HostRejectedError,
} from './mcp-shared.js';
import type { IpcError } from './mcp-runtime.js';
import type { ProbeResult } from './watchdog.js';

export { readDiscovery } from './discovery.js';
export {
  buildMouseBatch,
  buildTypeTextBatch,
  getConfig,
  HOST_STATE_REMEDIATION,
  HostRejectedError,
  SOCKET_PATH,
};
export type { IpcError };

export const HEALTH_PROBE_TIMEOUT_MS = HOST_LOCAL_WAIT_MS;
/** The host's wait for Chrome during a health check. The IPC client's wait is
 *  derived from it (see chrome-wait.ts), so the host's definitive "Chrome did
 *  not answer" always wins the race against the client's ambiguous timeout. */
export { HEALTH_CHROME_WAIT_MS };

type McpRuntimeModule = typeof import('./mcp-runtime.js');
let runtimePromise: Promise<McpRuntimeModule> | null = null;

function loadMcpRuntime(): Promise<McpRuntimeModule> {
  if (!runtimePromise) {
    runtimePromise = import('./mcp-runtime.js').catch((error) => {
      runtimePromise = null;
      throw error;
    });
  }
  return runtimePromise;
}

export async function buildHealthReport(
  probe: () => Promise<ProbeResult>,
  queryTabs: () => Promise<unknown>,
  fetchHostStatus?: () => Promise<unknown>,
): Promise<Record<string, unknown>> {
  const runtime = await loadMcpRuntime();
  return runtime.buildHealthReport(probe, queryTabs, fetchHostStatus);
}

export async function sendCommand(
  action: string,
  requestParams: Record<string, unknown> = {},
  ipcTimeoutMs?: number,
): Promise<unknown> {
  const runtime = await loadMcpRuntime();
  return runtime.sendCommand(action, requestParams, ipcTimeoutMs);
}

export async function handleMcpToolCall(
  toolName: string,
  args: Record<string, unknown> = {},
  runCommand?: (action: string, params?: Record<string, unknown>) => Promise<unknown>,
) {
  const runtime = await loadMcpRuntime();
  return runtime.handleMcpToolCall(toolName, args, runCommand);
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

export const MCP_TOOLS = [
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
];

const SUPPORTED_PROTOCOL_VERSIONS = [
  '2025-11-25',
  '2025-06-18',
  '2025-03-26',
  '2024-11-05',
  '2024-10-07',
] as const;
const LATEST_PROTOCOL_VERSION = SUPPORTED_PROTOCOL_VERSIONS[0];
const SERVER_INFO = { name: 'chrome-controller', version: '1.3.3' };
const MAX_STDIN_BUFFER_BYTES = 64 * 1024 * 1024;

type JsonRpcId = string | number | null;

interface JsonRpcResponse {
  jsonrpc: '2.0';
  id: JsonRpcId;
  result?: unknown;
  error?: { code: number; message: string; data?: unknown };
}

function isPlainObject(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
}

function isValidJsonRpcId(id: unknown): id is JsonRpcId {
  return id === null || typeof id === 'string' || (typeof id === 'number' && Number.isFinite(id));
}

function jsonRpcError(id: JsonRpcId, code: number, message: string): JsonRpcResponse {
  return { jsonrpc: '2.0', id, error: { code, message } };
}

export function createMcpMessageHandler(
  toolCallHandler: typeof handleMcpToolCall = handleMcpToolCall,
): (rawLine: string) => Promise<JsonRpcResponse | undefined> {
  return async (rawLine: string): Promise<JsonRpcResponse | undefined> => {
    const trimmed = rawLine.trim();
    if (!trimmed) return undefined;

    let parsed: unknown;
    try {
      parsed = JSON.parse(trimmed);
    } catch {
      return jsonRpcError(null, -32700, 'Parse error');
    }

    if (!isPlainObject(parsed)) {
      return jsonRpcError(null, -32600, 'Invalid Request');
    }

    const hasId = Object.prototype.hasOwnProperty.call(parsed, 'id') && parsed.id !== undefined;
    const id: JsonRpcId = hasId && isValidJsonRpcId(parsed.id) ? parsed.id : null;

    if (parsed.jsonrpc !== '2.0' || typeof parsed.method !== 'string' || parsed.method.length === 0) {
      return jsonRpcError(id, -32600, 'Invalid Request');
    }
    if (hasId && !isValidJsonRpcId(parsed.id)) {
      return jsonRpcError(null, -32600, 'Invalid Request');
    }

    if (!hasId) {
      // Notifications (e.g. notifications/initialized, notifications/cancelled) receive no reply.
      return undefined;
    }

    const method = parsed.method;
    const params = parsed.params;

    if (method === 'initialize') {
      if (params !== undefined && !isPlainObject(params)) {
        return jsonRpcError(id, -32602, 'Invalid params');
      }
      const requested =
        isPlainObject(params) && typeof params.protocolVersion === 'string'
          ? params.protocolVersion
          : undefined;
      const protocolVersion =
        requested && (SUPPORTED_PROTOCOL_VERSIONS as readonly string[]).includes(requested)
          ? requested
          : LATEST_PROTOCOL_VERSION;
      return {
        jsonrpc: '2.0',
        id,
        result: {
          protocolVersion,
          capabilities: { tools: {} },
          serverInfo: SERVER_INFO,
        },
      };
    }

    if (method === 'ping') {
      if (params !== undefined && !isPlainObject(params)) {
        return jsonRpcError(id, -32602, 'Invalid params');
      }
      return { jsonrpc: '2.0', id, result: {} };
    }

    if (method === 'tools/list') {
      if (params !== undefined && !isPlainObject(params)) {
        return jsonRpcError(id, -32602, 'Invalid params');
      }
      return { jsonrpc: '2.0', id, result: { tools: MCP_TOOLS } };
    }

    if (method === 'tools/call') {
      if (!isPlainObject(params) || typeof params.name !== 'string' || params.name.length === 0) {
        return jsonRpcError(id, -32602, 'Invalid params: tool name must be a non-empty string');
      }
      if (params.arguments !== undefined && !isPlainObject(params.arguments)) {
        return jsonRpcError(id, -32602, 'Invalid params: tool arguments must be an object');
      }
      try {
        const result = await toolCallHandler(params.name, params.arguments ?? {});
        return { jsonrpc: '2.0', id, result };
      } catch (error) {
        const message = error instanceof Error ? error.message : String(error);
        return {
          jsonrpc: '2.0',
          id,
          result: {
            isError: true,
            content: [{ type: 'text', text: `Error: ${message}` }],
          },
        };
      }
    }

    return jsonRpcError(id, -32601, `Method not found: ${method}`);
  };
}

export function startStdioMcpServer(
  stdin: NodeJS.ReadableStream = process.stdin,
  stdout: NodeJS.WritableStream = process.stdout,
  toolCallHandler: typeof handleMcpToolCall = handleMcpToolCall,
  options?: { maxBufferBytes?: number },
): { close: () => void } {
  const maxBufferBytes = options?.maxBufferBytes ?? MAX_STDIN_BUFFER_BYTES;
  const handleLine = createMcpMessageHandler(toolCallHandler);
  let chunks: Buffer<ArrayBufferLike>[] = [];
  let bufferedBytes = 0;
  let discardingOversizedLine = false;
  let closed = false;

  const sendResponse = (response: JsonRpcResponse) => {
    if (closed) return;
    try {
      stdout.write(`${JSON.stringify(response)}\n`);
    } catch {
      // Ignore write failures when stdout closes while an in-flight call finishes.
    }
  };

  const dispatchLine = (line: string) => {
    void handleLine(line)
      .then((response) => {
        if (response !== undefined) sendResponse(response);
      })
      .catch((error: unknown) => {
        console.error('[chrome-controller-mcp] Unhandled message error:', error);
      });
  };

  const onData = (chunk: Buffer | string) => {
    const chunkBuf = typeof chunk === 'string' ? Buffer.from(chunk, 'utf8') : chunk;
    let offset = 0;
    while (offset < chunkBuf.length) {
      const nlIndex = chunkBuf.indexOf(0x0a, offset);
      if (discardingOversizedLine) {
        if (nlIndex === -1) return;
        discardingOversizedLine = false;
        offset = nlIndex + 1;
        continue;
      }

      if (nlIndex === -1) {
        const tail = offset === 0 ? chunkBuf : chunkBuf.subarray(offset);
        if (bufferedBytes + tail.length > maxBufferBytes) {
          chunks = [];
          bufferedBytes = 0;
          discardingOversizedLine = true;
          sendResponse(jsonRpcError(null, -32600, 'Message exceeds maximum buffer size'));
          return;
        }
        chunks.push(tail);
        bufferedBytes += tail.length;
        return;
      }

      const segment = chunkBuf.subarray(offset, nlIndex);
      offset = nlIndex + 1;
      if (bufferedBytes + segment.length > maxBufferBytes) {
        chunks = [];
        bufferedBytes = 0;
        sendResponse(jsonRpcError(null, -32600, 'Message exceeds maximum buffer size'));
        continue;
      }

      const lineBuf = chunks.length === 0 ? segment : Buffer.concat([...chunks, segment]);
      chunks = [];
      bufferedBytes = 0;
      const line = lineBuf.toString('utf8').replace(/\r$/, '');
      dispatchLine(line);
    }
  };

  const onEnd = () => {
    if (discardingOversizedLine) {
      discardingOversizedLine = false;
      chunks = [];
      bufferedBytes = 0;
      return;
    }
    if (bufferedBytes > 0) {
      const trailing = Buffer.concat(chunks).toString('utf8').replace(/\r$/, '');
      chunks = [];
      bufferedBytes = 0;
      if (trailing.trim()) dispatchLine(trailing);
    }
  };

  const onStdinError = () => {
    // Client disconnecting stdio should not crash the process before cleanup.
  };

  const close = () => {
    if (closed) return;
    closed = true;
    stdin.off('data', onData);
    stdin.off('end', onEnd);
    stdin.off('error', onStdinError);
    stdout.off('error', onStdoutError);
    if (stdin.listenerCount('data') === 0) {
      stdin.pause();
    }
    chunks = [];
    bufferedBytes = 0;
  };

  const onStdoutError = () => {
    close();
  };

  stdin.on('data', onData);
  stdin.on('end', onEnd);
  stdin.on('error', onStdinError);
  stdout.on('error', onStdoutError);

  return { close };
}

async function main(): Promise<void> {
  startStdioMcpServer();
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
