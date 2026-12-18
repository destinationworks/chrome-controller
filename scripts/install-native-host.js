import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import {
  REPO_ROOT,
  installedChromeControllerBinary,
  resolveChromeControllerBinary,
} from './binary-path.js';

const bin = resolveChromeControllerBinary();
const launcherPath = path.join(REPO_ROOT, 'scripts', 'native-host-launcher.sh');
const userArgs = process.argv.slice(2);
const installedBin = installedChromeControllerBinary();
const hasLauncherFlag = userArgs.some((a) => a === '--launcher' || a.startsWith('--launcher='));
const hasInstalledBin = fs.existsSync(installedBin);
const wantsHelp = userArgs.includes('--help') || userArgs.includes('-h');
const useDefaultRepoLauncher = !hasLauncherFlag && !hasInstalledBin;
if (!wantsHelp && !hasLauncherFlag && hasInstalledBin) {
  console.log(
    `Note: Using installed binary at ${installedBin} instead of ${launcherPath} (pass --launcher ${launcherPath} to override).`,
  );
}
const args = [
  'install-host',
  ...userArgs,
  ...(useDefaultRepoLauncher ? ['--launcher', launcherPath] : []),
];

const result = spawnSync(bin, args, { stdio: 'inherit' });
if (result.error) {
  console.error(`Failed to execute ${bin}: ${result.error.message}`);
  console.error('Build the Rust binary first with `npm run build` (`cargo build --release`).');
  process.exit(1);
}
process.exit(result.status ?? 1);
