/**
 * CLI for inspecting and provisioning Chrome Controller CNSA 2.0 PQC IPC identity & pins.
 */

import fs from 'node:fs';
import path from 'node:path';
import {
  authorizeClientVerifyingKey,
  defaultPqcDir,
  encodeHex,
  ensureProvisionedPqcStore,
  hybridVerifyingKeyFingerprint,
  ipcPolicyCliString,
  loadPqcClientConfig,
  loadPqcServerConfig,
  MAX_POLICY_FILE_BYTES,
  parseHybridVerifyingKey,
  readBoundedPrivateFile,
  slhDsaRootFingerprint,
} from './pqc-ipc.js';

function printUsage(): void {
  console.error(
    'Usage:\n' +
      '  chrome-controller-pqc init [--pqc-dir <dir>]\n' +
      '  chrome-controller-pqc status [--pqc-dir <dir>]\n' +
      '  chrome-controller-pqc authorize-client <client-vk.json> [--pqc-dir <dir>]',
  );
}

export function runPqcCli(argv: string[]): number {
  const args = [...argv];
  let pqcDir: string | undefined;
  const dirFlagIdx = args.indexOf('--pqc-dir');
  if (dirFlagIdx >= 0) {
    const val = args[dirFlagIdx + 1];
    if (!val || !val.trim()) {
      console.error('--pqc-dir requires a path');
      return 2;
    }
    pqcDir = val.trim();
    args.splice(dirFlagIdx, 2);
  }

  const cmd = args[0] ?? 'status';
  if (cmd === '--help' || cmd === '-h') {
    printUsage();
    return 0;
  }

  if (cmd === 'init') {
    const store = ensureProvisionedPqcStore(pqcDir ?? defaultPqcDir());
    console.log(
      JSON.stringify(
        {
          ok: true,
          created: store.created,
          pqcDir: store.pqcDir,
          policySeq: store.manifest.body.policy_seq,
          ipcPolicy: ipcPolicyCliString(store.manifest.body.ipc_policy),
          rootVkPath: path.join(store.pqcDir, 'root-vk.hex'),
          rootVkFingerprintPrefix: encodeHex(slhDsaRootFingerprint(store.rootVk)).slice(0, 24),
          serverAuthFingerprintPrefix: encodeHex(hybridVerifyingKeyFingerprint(store.serverAuthVk)).slice(0, 24),
        },
        null,
        2,
      ),
    );
    return 0;
  }

  if (cmd === 'status') {
    const resolvedDir = pqcDir ?? defaultPqcDir();
    const clientCfg = loadPqcClientConfig(resolvedDir);
    const serverCfg = loadPqcServerConfig(resolvedDir, false);
    const result = {
      pqcDir: resolvedDir,
      pqcDirExists: fs.existsSync(resolvedDir),
      clientPolicy: ipcPolicyCliString(clientCfg.policy),
      serverPolicy: ipcPolicyCliString(serverCfg.policy),
      minProtocolVersion: clientCfg.floor.min_protocol_version,
      minPolicySeq: clientCfg.minPolicySeq,
      hasPinnedRootVk: clientCfg.pinnedRootVk !== null,
      hasPinnedPeerAuthVk: clientCfg.pinnedPeerAuthVk !== null,
      hasPolicyManifest: serverCfg.policyManifest !== null,
      pinnedClientCount: serverCfg.pinnedClientVks?.length ?? 0,
      rootVkFingerprintPrefix: clientCfg.pinnedRootVk
        ? encodeHex(slhDsaRootFingerprint(clientCfg.pinnedRootVk)).slice(0, 24)
        : null,
    };
    clientCfg.clientAuthKp?.destroy();
    serverCfg.serverAuthKp?.destroy();
    console.log(JSON.stringify(result, null, 2));
    return 0;
  }

  if (cmd === 'authorize-client') {
    const vkPath = args[1];
    if (!vkPath) {
      printUsage();
      return 2;
    }
    const raw = readBoundedPrivateFile(vkPath, MAX_POLICY_FILE_BYTES, false);
    const vk = parseHybridVerifyingKey(JSON.parse(raw.toString('utf8')));
    const resolvedDir = pqcDir ?? defaultPqcDir();
    authorizeClientVerifyingKey(resolvedDir, vk);
    console.log(
      JSON.stringify(
        {
          ok: true,
          pqcDir: resolvedDir,
          authorizedClientFingerprintPrefix: encodeHex(hybridVerifyingKeyFingerprint(vk)).slice(0, 24),
        },
        null,
        2,
      ),
    );
    return 0;
  }

  printUsage();
  return 2;
}

const isMain = /(?:^|[\\/])pqc-cli\.(?:js|ts)$/.test(process.argv[1] || '');
if (isMain) {
  process.exitCode = runPqcCli(process.argv.slice(2));
}
