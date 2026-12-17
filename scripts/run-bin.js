#!/usr/bin/env node
import { spawnSync } from 'node:child_process';
import { resolveChromeControllerBinary } from './binary-path.js';

const bin = resolveChromeControllerBinary();
const result = spawnSync(bin, process.argv.slice(2), { stdio: 'inherit' });
if (result.error) {
  console.error(`Failed to launch ${bin}: ${result.error.message}`);
  console.error('Run `npm run build` (`cargo build --release && tsc`) first.');
  process.exit(1);
}
process.exit(result.status ?? (result.signal ? 1 : 0));
