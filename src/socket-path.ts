/**
 * Native Messaging IPC socket path resolution.
 *
 * Kept separate from native-host.ts so callers that only need the socket path
 * do not eagerly import the native host and PQC crypto module tree.
 */

import os from 'node:os';
import path from 'node:path';

export function getSocketPath(): string {
  if (process.platform === 'win32') {
    return '\\\\.\\pipe\\chrome-controller-ipc';
  }
  if (process.env.CHROME_CONTROLLER_SOCKET) {
    return process.env.CHROME_CONTROLLER_SOCKET;
  }
  if (process.env.XDG_RUNTIME_DIR) {
    return path.join(process.env.XDG_RUNTIME_DIR, 'chrome-controller', 'run.sock');
  }
  return path.join(os.homedir(), '.chrome-controller', 'run', 'chrome-controller.sock');
}

export const SOCKET_PATH = getSocketPath();
