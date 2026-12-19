import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import {
  REPO_ROOT,
  installedChromeControllerBinary,
  resolveChromeControllerBinary,
} from './binary-path.js';

function isExecutableRegularFile(filePath) {
  try {
    if (!fs.lstatSync(filePath).isFile()) return false;
    fs.accessSync(filePath, fs.constants.X_OK);
    return true;
  } catch {
    return false;
  }
}

const bin = resolveChromeControllerBinary();
const launcherPath = path.join(REPO_ROOT, 'scripts', 'native-host-launcher.sh');
const userArgs = process.argv.slice(2);
const installedBin = installedChromeControllerBinary();
const hasLauncherFlag = userArgs.some((a) => a === '--launcher' || a.startsWith('--launcher='));
const hasInstalledBin = isExecutableRegularFile(installedBin);
const wantsHelp = userArgs.includes('--help') || userArgs.includes('-h');
const useDefaultRepoLauncher = !hasLauncherFlag && !hasInstalledBin;
const releaseBin = path.join(
  REPO_ROOT,
  'target',
  'release',
  process.platform === 'win32' ? 'chrome-controller.exe' : 'chrome-controller',
);
if (!wantsHelp && !hasLauncherFlag && hasInstalledBin) {
  try {
    const installedStat = fs.lstatSync(installedBin);
    const releaseStat = fs.statSync(releaseBin);
    if (releaseStat.isFile() && releaseStat.mtimeMs > installedStat.mtimeMs) {
      console.warn(
        `Warning: ${releaseBin} is newer than ${installedBin}; run \`npm run reinstall\` to update the installed binary.`,
      );
    }
  } catch {
    // No local release build to compare against.
  }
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
