import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
export const REPO_ROOT = path.resolve(__dirname, '..');

/**
 * Returns the canonical home-directory install location for `chrome-controller`.
 */
export function installedChromeControllerBinary() {
  const exe = process.platform === 'win32' ? 'chrome-controller.exe' : 'chrome-controller';
  return path.join(os.homedir(), '.chrome-controller', 'bin', exe);
}

/**
 * Resolves the compiled `chrome-controller` Rust binary.
 *
 * Precedence:
 * 1. `CHROME_CONTROLLER_BIN` environment override
 * 2. Local `target/release` build
 * 3. Installed stable copy in `~/.chrome-controller/bin/chrome-controller`
 * 4. Local `target/debug` build
 * 5. Executable name on `PATH`
 */
function isExecutableFile(filePath) {
  try {
    if (!fs.statSync(filePath).isFile()) return false;
    fs.accessSync(filePath, fs.constants.X_OK);
    return true;
  } catch {
    return false;
  }
}

export function resolveChromeControllerBinary() {
  const override = process.env.CHROME_CONTROLLER_BIN?.trim();
  if (override) return override;

  const exe = process.platform === 'win32' ? 'chrome-controller.exe' : 'chrome-controller';
  const candidates = [
    path.join(REPO_ROOT, 'target', 'release', exe),
    installedChromeControllerBinary(),
    path.join(REPO_ROOT, 'target', 'debug', exe),
  ];
  for (const candidate of candidates) {
    if (isExecutableFile(candidate)) return candidate;
  }

  return exe;
}
