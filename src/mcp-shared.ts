/**
 * Zero-external-dependency shared helpers and constants for the MCP server and
 * its lazy-loaded runtime.
 */

import {
  normalizeInstanceName,
  readDiscovery,
  validateRelayApiKey,
} from './discovery.js';

const DEFAULT_HTTP_PORT = 8898;

export const HOST_STATE_REMEDIATION: Record<'wedged' | 'stale-socket' | 'down' | 'extensionSilent', string> = {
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
