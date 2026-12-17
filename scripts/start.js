#!/usr/bin/env node
/**
 * Automated Chrome Controller relay server startup.
 *
 * Kills stale relay servers, rebuilds the Rust binary if needed, starts `<bin> relay`, and waits for /health.
 * Usage: node scripts/start.js [--no-rebuild]
 */
import { spawn, execFileSync } from 'node:child_process';
import { existsSync, readdirSync, statSync } from 'node:fs';
import { join } from 'node:path';
import { REPO_ROOT, resolveChromeControllerBinary } from './binary-path.js';

const DEFAULT_HTTP_PORT = 8898;
const DEFAULT_WS_PORT = 8899;
const HTTP_PORT = process.env.HTTP_PORT ?? DEFAULT_HTTP_PORT;
const WS_PORT = process.env.WS_PORT ?? DEFAULT_WS_PORT;

for (const [name, value] of [['HTTP_PORT', HTTP_PORT], ['WS_PORT', WS_PORT]]) {
  const port = Number(value);
  if (!Number.isSafeInteger(port) || port < 1 || port > 65535) {
    throw new Error(`${name} must be an integer from 1 to 65535`);
  }
}

const noRebuild = process.argv.includes('--no-rebuild');

function info(msg) {
  console.log(`[chrome-controller] ${msg}`);
}

function checkHealth(url) {
  try {
    const raw = execFileSync('curl', ['-sS', '--fail', '--max-time', '2', url], {
      encoding: 'utf8',
      stdio: ['ignore', 'pipe', 'ignore'],
    });
    const parsed = JSON.parse(raw);
    if (
      parsed &&
      typeof parsed === 'object' &&
      parsed.success === true &&
      typeof parsed.httpPort === 'number' &&
      typeof parsed.wsPort === 'number'
    ) {
      return parsed;
    }
    return null;
  } catch {
    return null;
  }
}

function isRelayPid(pid) {
  try {
    const cmd = execFileSync('ps', ['-o', 'command=', '-p', String(pid)], {
      encoding: 'utf8',
      stdio: ['ignore', 'pipe', 'ignore'],
    }).trim();
    return /\bchrome-controller(?:\.exe)?\b.*\b(?:relay|server)\b/.test(cmd);
  } catch {
    return false;
  }
}

function killPort(port) {
  try {
    const pids = execFileSync('lsof', ['-ti', `tcp:${port}`], {
      encoding: 'utf8',
      stdio: ['ignore', 'pipe', 'ignore'],
    }).trim().split(/\s+/).filter(Boolean);
    for (const pid of pids) {
      if (!/^\d+$/.test(pid)) continue;
      const num = Number(pid);
      if (!isRelayPid(num)) {
        info(`Skipping non-relay PID ${num} listening on port ${port}`);
        continue;
      }
      process.kill(num, 'SIGTERM');
    }
    if (pids.length > 0) info(`Signaled relay process on port ${port}`);
  } catch {
    // nothing running
  }
}

function newestMtime(dir) {
  let latest = 0;
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const full = join(dir, entry.name);
    if (entry.isDirectory()) {
      latest = Math.max(latest, newestMtime(full));
    } else if (entry.name.endsWith('.rs')) {
      latest = Math.max(latest, statSync(full).mtimeMs);
    }
  }
  return latest;
}

function needsRebuild() {
  const bin = resolveChromeControllerBinary();
  if (!existsSync(bin)) return true;
  const binMtime = statSync(bin).mtimeMs;
  const cargoMtime = statSync(join(REPO_ROOT, 'Cargo.toml')).mtimeMs;
  const lockPath = join(REPO_ROOT, 'Cargo.lock');
  const lockMtime = existsSync(lockPath) ? statSync(lockPath).mtimeMs : 0;
  const rustMtime = newestMtime(join(REPO_ROOT, 'rust'));
  return Math.max(cargoMtime, lockMtime, rustMtime) > binMtime;
}

function build() {
  info('Building...');
  execFileSync('npm', ['run', 'build'], { cwd: REPO_ROOT, stdio: 'inherit' });
}

async function main() {
  const existingHealth = checkHealth(`http://127.0.0.1:${HTTP_PORT}/health`);
  const serverRunning = existingHealth !== null;
  const rebuildNeeded = !noRebuild && needsRebuild();

  if (serverRunning && !rebuildNeeded) {
    info('Server already running, build current. OK.');
    return;
  }

  if (serverRunning) {
    info('Stopping existing server...');
    killPort(HTTP_PORT);
    killPort(WS_PORT);
    await new Promise(r => setTimeout(r, 1000));
  }

  if (rebuildNeeded) {
    build();
  } else {
    info('Build up-to-date, skipping.');
  }

  const bin = resolveChromeControllerBinary();
  info(`Starting relay server on port ${HTTP_PORT}...`);
  const server = spawn(bin, ['relay'], {
    cwd: REPO_ROOT,
    stdio: ['inherit', 'inherit', 'inherit'],
    env: { ...process.env, HTTP_PORT: String(HTTP_PORT), WS_PORT: String(WS_PORT) },
    detached: false,
  });

  server.on('exit', (code, signal) => {
    if (code !== 0) {
      console.error(`[chrome-controller] Server exited with code ${code} signal ${signal}`);
      process.exit(code ?? 1);
    }
  });

  info('Waiting for server to become healthy...');
  for (let i = 0; i < 20; i++) {
    await new Promise(r => setTimeout(r, 500));
    const h = checkHealth(`http://127.0.0.1:${HTTP_PORT}/health`);
    if (h) {
      info('Server is healthy!');
      info(`  HTTP: http://127.0.0.1:${HTTP_PORT}`);
      info(`  WS:   ws://127.0.0.1:${WS_PORT}`);
      info('Relay credentials were generated privately and paired through Native Messaging.');
      info('Load the Chrome extension in chrome://extensions to connect.');
      return;
    }
  }
  try {
    server.kill('SIGTERM');
  } catch {
    /* ignore */
  }
  console.error('[chrome-controller] Server did not become healthy in time.');
  process.exit(1);
}

main().catch(err => {
  console.error('[chrome-controller] Startup failed:', err);
  process.exit(1);
});
