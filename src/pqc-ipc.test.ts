/**
 * Tests for CNSA 2.0 / Post-Quantum IPC transport, SLH-DSA root trust manifest pinning,
 * anti-downgrade ratchet, key authorization, filesystem fail-closed checks, and CLI.
 *
 * Run: npx tsx --test src/pqc-ipc.test.ts
 */

import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { sendIpcRequest, IpcError } from './ipc-client.js';
import { NativeMessagingHost } from './native-host.js';
import { runPqcCli } from './pqc-cli.js';
import {
  AEAD_PROFILE_AES256_GCM,
  aes256GcmOpen,
  aes256GcmSeal,
  authorizeClientVerifyingKey,
  cnsa2StrictFloor,
  CRYPTO_SUITE_CNSA2,
  CURRENT_PROTOCOL_VERSION,
  encodeHex,
  ensureProvisionedPqcStore,
  HASH_PROFILE_SHA384,
  hybridKemEncapsulate,
  HybridKemKeypair,
  HybridSigningKeypair,
  loadPqcClientConfig,
  loadPqcServerConfig,
  PqcError,
  PqcIpcClientSession,
  PqcIpcServerSession,
  resetAcceptedManifestSeqCacheForTests,
  signPolicyManifest,
  SlhDsaRootKeypair,
  slhDsaRootVerifyingKeyHex,
  verifyHybridSignature,
  verifySignedPolicyManifest,
} from './pqc-ipc.js';

const TEST_ENV_KEYS = [
  'CHROME_CONTROLLER_PQC_DIR',
  'CHROME_CONTROLLER_IPC_POLICY',
  'CHROME_CONTROLLER_ROOT_VK',
  'CHROME_CONTROLLER_PEER_AUTH_VK',
  'CHROME_CONTROLLER_MIN_POLICY_SEQ',
  'CHROME_CONTROLLER_POLICY_FLOOR_FILE',
  'CHROME_CONTROLLER_POLICY_MANIFEST',
  'CHROME_CONTROLLER_CLIENT_KEY_FILE',
  'CHROME_CONTROLLER_SERVER_KEY_FILE',
  'CHROME_CONTROLLER_PINNED_CLIENT_VKS',
  'CHROME_CONTROLLER_SOCKET',
] as const;

async function withCleanPqcEnv(overrides: Record<string, string | undefined>, fn: () => void | Promise<void>): Promise<void> {
  const prev = Object.fromEntries(TEST_ENV_KEYS.map((k) => [k, process.env[k]]));
  for (const k of TEST_ENV_KEYS) delete process.env[k];
  for (const [k, v] of Object.entries(overrides)) {
    if (v === undefined) delete process.env[k];
    else process.env[k] = v;
  }
  try {
    await fn();
  } finally {
    for (const k of TEST_ENV_KEYS) {
      if (prev[k] === undefined) delete process.env[k];
      else process.env[k] = prev[k];
    }
  }
}

test('AES-256-GCM rejects tampered ciphertext, AAD mismatch, and downgraded profiles', () => {
  const key = Buffer.alloc(32, 0x42);
  const aad = Buffer.from('test-aad-v1', 'utf8');
  const sealed = aes256GcmSeal(key, aad, Buffer.from('synthetic-pqc-secret', 'utf8'));
  assert.strictEqual(aes256GcmOpen(key, aad, sealed).toString('utf8'), 'synthetic-pqc-secret');

  assert.throws(() => aes256GcmOpen(key, Buffer.from('wrong-aad', 'utf8'), sealed), /AEAD decryption/);

  const tamperedCt = structuredClone(sealed);
  tamperedCt.ciphertext[0] ^= 0xff;
  assert.throws(() => aes256GcmOpen(key, aad, tamperedCt), /AEAD decryption/);

  const downgradedProfile = { ...structuredClone(sealed), profile: 'aes128_gcm' };
  assert.throws(() => aes256GcmOpen(key, aad, downgradedProfile), (err: unknown) => {
    return err instanceof PqcError && err.code === 'downgrade_rejected';
  });

  const downgradedVer = { ...structuredClone(sealed), version: 0 };
  assert.throws(() => aes256GcmOpen(key, aad, downgradedVer), (err: unknown) => {
    return err instanceof PqcError && err.code === 'downgrade_rejected';
  });
});

test('Hybrid KEM + Hybrid Signatures + SLH-DSA policy manifest reject tampering and key confusion', () => {
  const ctx = Buffer.from('kem-context-1', 'utf8');
  const kemKp = HybridKemKeypair.generate();
  try {
    const pk = kemKp.publicKey();
    const enc = hybridKemEncapsulate(ctx, pk);
    const dec = kemKp.decapsulate(ctx, enc.ciphertext);
    assert.deepStrictEqual(Buffer.from(enc.sharedSecret), Buffer.from(dec));

    const wrongCtxDec = kemKp.decapsulate(Buffer.from('wrong-ctx', 'utf8'), enc.ciphertext);
    assert.notDeepStrictEqual(Buffer.from(wrongCtxDec), Buffer.from(dec));
    const zeroX25519 = structuredClone(pk);
    zeroX25519.x25519_pk.fill(0);
    assert.throws(() => hybridKemEncapsulate(ctx, zeroX25519), /all-zero X25519/);
  } finally {
    kemKp.destroy();
  }

  const opKp = HybridSigningKeypair.generate();
  const rootKp = SlhDsaRootKeypair.generate();
  try {
    const domain = Buffer.from('test-hybrid-sig/v1', 'utf8');
    const msg = Buffer.from('payload-data', 'utf8');
    const sig = opKp.sign(domain, msg);
    verifyHybridSignature(opKp.verifyingKey(), domain, msg, sig);

    const flippedMlDsa = structuredClone(sig);
    flippedMlDsa.ml_dsa_sig[10] ^= 0x01;
    assert.throws(() => verifyHybridSignature(opKp.verifyingKey(), domain, msg, flippedMlDsa), /ML-DSA-87/);

    const flippedEd = structuredClone(sig);
    flippedEd.ed25519_sig[5] ^= 0x01;
    assert.throws(() => verifyHybridSignature(opKp.verifyingKey(), domain, msg, flippedEd), /Ed25519/);

    const manifest = signPolicyManifest(
      {
        protocol_version: CURRENT_PROTOCOL_VERSION,
        policy_seq: 3,
        issued_at_ms: Date.now(),
        suite: CRYPTO_SUITE_CNSA2,
        aead: AEAD_PROFILE_AES256_GCM,
        hash: HASH_PROFILE_SHA384,
        ipc_policy: 'cnsa2_strict',
        floor: cnsa2StrictFloor(2),
        operational_signer: opKp.verifyingKey(),
        slh_dsa_root: rootKp.verifyingKey(),
        pinned_peer_auth_pk: opKp.verifyingKey(),
      },
      opKp,
      rootKp,
    );
    verifySignedPolicyManifest(manifest, cnsa2StrictFloor(2), rootKp.verifyingKey(), 2);

    const wrongRoot = SlhDsaRootKeypair.generate();
    try {
      assert.throws(
        () => verifySignedPolicyManifest(manifest, cnsa2StrictFloor(2), wrongRoot.verifyingKey(), 2),
        /does not match pinned trusted root/i,
      );
    } finally {
      wrongRoot.destroy();
    }

    const tamperedManifest = structuredClone(manifest);
    tamperedManifest.body.policy_seq = 4;
    assert.throws(
      () => verifySignedPolicyManifest(tamperedManifest, cnsa2StrictFloor(2), rootKp.verifyingKey(), 2),
      /ML-DSA-87|SLH-DSA/,
    );
  } finally {
    opKp.destroy();
    rootKp.destroy();
  }
});

test('Cnsa2Strict session state machine enforces replay protection, wrong pin rejection, client authorization, and seq ratchet', () => {
  resetAcceptedManifestSeqCacheForTests();
  const rootKp = SlhDsaRootKeypair.generate();
  const serverKp = HybridSigningKeypair.generate();
  const clientKp = HybridSigningKeypair.generate();
  const rogueClientKp = HybridSigningKeypair.generate();
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'pqc-session-unit-'));
  fs.chmodSync(tmpDir, 0o700);
  const floorFile = path.join(tmpDir, 'floor.json');

  try {
    const manifestSeq5 = signPolicyManifest(
      {
        protocol_version: CURRENT_PROTOCOL_VERSION,
        policy_seq: 5,
        issued_at_ms: Date.now(),
        suite: CRYPTO_SUITE_CNSA2,
        aead: AEAD_PROFILE_AES256_GCM,
        hash: HASH_PROFILE_SHA384,
        ipc_policy: 'cnsa2_strict',
        floor: cnsa2StrictFloor(5),
        operational_signer: serverKp.verifyingKey(),
        slh_dsa_root: rootKp.verifyingKey(),
        pinned_peer_auth_pk: serverKp.verifyingKey(),
      },
      serverKp,
      rootKp,
    );

    const server = new PqcIpcServerSession(
      serverKp,
      cnsa2StrictFloor(5),
      [clientKp.verifyingKey()],
      manifestSeq5,
    );
    const client = new PqcIpcClientSession({
      policy: 'cnsa2_strict',
      floor: cnsa2StrictFloor(1),
      minPolicySeq: 1,
      pinnedPeerAuthVk: serverKp.verifyingKey(),
      pinnedRootVk: rootKp.verifyingKey(),
      clientAuthKp: clientKp,
      floorFilePath: floorFile,
    });

    const ch = client.startHandshake();
    const sh = server.handleHandshakeObject(ch)!;
    const fin = client.processServerHello(sh);
    assert.strictEqual(server.handleHandshakeObject(fin), null);
    assert.strictEqual(client.isAuthenticated, true);
    assert.strictEqual(server.isAuthenticated, true);

    // Frame encryption & replay rejection.
    const f1 = client.encryptOutgoingObject({ action: 'hostPing', id: 1 });
    assert.deepStrictEqual(server.decryptIncomingFrame(f1), { action: 'hostPing', id: 1 });
    assert.throws(() => server.decryptIncomingFrame(f1), (err: unknown) => {
      return err instanceof PqcError && err.code === 'sequence_mismatch';
    });

    const r1 = server.encryptOutgoingObject({ success: true, result: { pong: true } });
    const f2 = client.encryptOutgoingObject({ action: 'queryTabs', id: 2 });
    const dec = client.decryptIncomingFrame(r1);
    assert.deepStrictEqual(dec, { success: true, result: { pong: true } });
    assert.throws(() => client.decryptIncomingFrame(r1), /sequence mismatch/i);

    const tamperedFrame = structuredClone(f2);
    tamperedFrame.blob.ciphertext[0] ^= 0x55;
    assert.throws(() => server.decryptIncomingFrame(tamperedFrame), /AEAD decryption/);

    client.destroy();
    server.destroy();

    // Unauthorized client verifying key must be rejected fail-closed.
    const unauthServer = new PqcIpcServerSession(
      serverKp,
      cnsa2StrictFloor(5),
      [clientKp.verifyingKey()],
      manifestSeq5,
    );
    const rogueClient = new PqcIpcClientSession({
      policy: 'cnsa2_strict',
      floor: cnsa2StrictFloor(1),
      minPolicySeq: 1,
      pinnedPeerAuthVk: serverKp.verifyingKey(),
      pinnedRootVk: rootKp.verifyingKey(),
      clientAuthKp: rogueClientKp,
      floorFilePath: null,
    });
    const rCh = rogueClient.startHandshake();
    assert.throws(() => unauthServer.handleHandshakeObject(rCh), /Client auth verifying key rejected/);
    rogueClient.destroy();
    unauthServer.destroy();

    // Manifest rollback below seq 5 must be rejected by both in-memory cache and floorFile.
    const manifestSeq4 = signPolicyManifest(
      {
        protocol_version: CURRENT_PROTOCOL_VERSION,
        policy_seq: 4,
        issued_at_ms: Date.now(),
        suite: CRYPTO_SUITE_CNSA2,
        aead: AEAD_PROFILE_AES256_GCM,
        hash: HASH_PROFILE_SHA384,
        ipc_policy: 'cnsa2_strict',
        floor: cnsa2StrictFloor(4),
        operational_signer: serverKp.verifyingKey(),
        slh_dsa_root: rootKp.verifyingKey(),
        pinned_peer_auth_pk: serverKp.verifyingKey(),
      },
      serverKp,
      rootKp,
    );
    const staleServer = new PqcIpcServerSession(serverKp, cnsa2StrictFloor(4), null, manifestSeq4);
    const staleClient = new PqcIpcClientSession({
      policy: 'cnsa2_strict',
      floor: cnsa2StrictFloor(1),
      minPolicySeq: 1,
      pinnedPeerAuthVk: serverKp.verifyingKey(),
      pinnedRootVk: rootKp.verifyingKey(),
      clientAuthKp: clientKp,
      floorFilePath: null,
    });
    const sCh = staleClient.startHandshake();
    const sSh = staleServer.handleHandshakeObject(sCh)!;
    assert.throws(() => staleClient.processServerHello(sSh), /rolled back/);
    staleClient.destroy();
    staleServer.destroy();

    // Even in a fresh process (cleared memory cache), persisted floor file enforces min_policy_seq = 5.
    resetAcceptedManifestSeqCacheForTests();
    const persistedFloor = JSON.parse(fs.readFileSync(floorFile, 'utf8')) as { min_policy_seq: number; ipc_policy: string };
    assert.strictEqual(persistedFloor.min_policy_seq, 5);
    assert.strictEqual(persistedFloor.ipc_policy, 'cnsa2_strict');

    // Missing manifest when pinnedRootVk is present fails closed.
    const noManifestServer = new PqcIpcServerSession(serverKp, cnsa2StrictFloor(1), null, null);
    const strictClient = new PqcIpcClientSession({
      policy: 'cnsa2_strict',
      floor: cnsa2StrictFloor(1),
      minPolicySeq: 1,
      pinnedPeerAuthVk: serverKp.verifyingKey(),
      pinnedRootVk: rootKp.verifyingKey(),
      clientAuthKp: clientKp,
      floorFilePath: null,
    });
    const nmCh = strictClient.startHandshake();
    const nmSh = noManifestServer.handleHandshakeObject(nmCh)!;
    assert.throws(() => strictClient.processServerHello(nmSh), /omitted signed policy manifest/);
    strictClient.destroy();
    noManifestServer.destroy();

    // Unpinned client (neither pinnedRootVk nor pinnedPeerAuthVk) fails closed.
    const unpinnedClient = new PqcIpcClientSession({
      policy: 'cnsa2_strict',
      floor: cnsa2StrictFloor(1),
      minPolicySeq: 1,
      pinnedPeerAuthVk: null,
      pinnedRootVk: null,
      clientAuthKp: clientKp,
      floorFilePath: null,
    });
    const upCh = unpinnedClient.startHandshake();
    const upServer = new PqcIpcServerSession(serverKp, cnsa2StrictFloor(1), null, null);
    const upSh = upServer.handleHandshakeObject(upCh)!;
    assert.throws(() => unpinnedClient.processServerHello(upSh), /requires pinned server identity/);
    unpinnedClient.destroy();
    upServer.destroy();
  } finally {
    rootKp.destroy();
    serverKp.destroy();
    clientKp.destroy();
    rogueClientKp.destroy();
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

test('compatibility-local-unix is blocked whenever PQC pins or floor exist, and works only when unpinned', async () => {
  const provisionedDir = fs.mkdtempSync(path.join(os.tmpdir(), 'pqc-downgrade-pinned-'));
  const unpinnedDir = fs.mkdtempSync(path.join(os.tmpdir(), 'pqc-compat-unpinned-'));
  fs.chmodSync(provisionedDir, 0o700);
  fs.chmodSync(unpinnedDir, 0o700);

  try {
    ensureProvisionedPqcStore(provisionedDir);

    // Pinned store must refuse compatibility-local-unix on both client and server.
    await withCleanPqcEnv(
      { CHROME_CONTROLLER_PQC_DIR: provisionedDir, CHROME_CONTROLLER_IPC_POLICY: 'compatibility-local-unix' },
      () => {
        assert.throws(() => loadPqcClientConfig(provisionedDir), /Cannot select compatibility-local-unix/);
        assert.throws(() => loadPqcServerConfig(provisionedDir, false), /Cannot select compatibility-local-unix/);
      },
    );

    // Env pin also blocks compatibility-local-unix even in an empty directory.
    const store = ensureProvisionedPqcStore(provisionedDir);
    await withCleanPqcEnv(
      {
        CHROME_CONTROLLER_PQC_DIR: unpinnedDir,
        CHROME_CONTROLLER_IPC_POLICY: 'compatibility-local-unix',
        CHROME_CONTROLLER_ROOT_VK: slhDsaRootVerifyingKeyHex(store.rootVk),
      },
      () => {
        assert.throws(() => loadPqcClientConfig(unpinnedDir), /Cannot select compatibility-local-unix/);
        assert.throws(() => loadPqcServerConfig(unpinnedDir, false), /Cannot select compatibility-local-unix/);
      },
    );

    // Explicit opt-in compatibility-local-unix succeeds ONLY when completely unpinned & unratcheted.
    await withCleanPqcEnv(
      { CHROME_CONTROLLER_PQC_DIR: unpinnedDir, CHROME_CONTROLLER_IPC_POLICY: 'compatibility-local-unix' },
      () => {
        const cCfg = loadPqcClientConfig(unpinnedDir);
        const sCfg = loadPqcServerConfig(unpinnedDir, false);
        assert.strictEqual(cCfg.policy, 'compatibility_local_unix');
        assert.strictEqual(sCfg.policy, 'compatibility_local_unix');
      },
    );

    // Default (no policy env) defaults to Cnsa2Strict even in an empty unpinned directory,
    // and ratchets policy-floor.json so later compatibility-local-unix attempts are blocked.
    await withCleanPqcEnv({ CHROME_CONTROLLER_PQC_DIR: unpinnedDir }, () => {
      const cfg = loadPqcClientConfig(unpinnedDir);
      assert.strictEqual(cfg.policy, 'cnsa2_strict');
      cfg.clientAuthKp?.destroy();
    });
    await withCleanPqcEnv(
      { CHROME_CONTROLLER_PQC_DIR: unpinnedDir, CHROME_CONTROLLER_IPC_POLICY: 'compatibility-local-unix' },
      () => {
        assert.throws(() => loadPqcClientConfig(unpinnedDir), /Cannot select compatibility-local-unix/);
        assert.throws(() => loadPqcServerConfig(unpinnedDir, false), /Cannot select compatibility-local-unix/);
      },
    );
  } finally {
    fs.rmSync(provisionedDir, { recursive: true, force: true });
    fs.rmSync(unpinnedDir, { recursive: true, force: true });
  }
});

test('end-to-end NativeMessagingHost + sendIpcRequest roundtrips secret extraction/injection over Cnsa2Strict and rejects wrong pins & symlinks', async () => {
  if (process.platform === 'win32') return;
  resetAcceptedManifestSeqCacheForTests();
  const baseDir = fs.mkdtempSync(path.join(os.tmpdir(), 'pqc-e2e-'));
  const hostPqcDir = path.join(baseDir, 'host-pqc');
  const clientPqcDir = path.join(baseDir, 'client-pqc');
  const socketPath = path.join(baseDir, 'run.sock');

  fs.mkdirSync(hostPqcDir, { mode: 0o700 });
  fs.mkdirSync(clientPqcDir, { mode: 0o700 });

  const store = ensureProvisionedPqcStore(hostPqcDir);
  const externalClientKp = HybridSigningKeypair.generate();
  const clientKeyPath = path.join(clientPqcDir, 'client-auth-key.json');
  fs.writeFileSync(clientKeyPath, JSON.stringify(externalClientKp.exportSeedBundle()) + '\n', { mode: 0o600 });
  const externalClientVk = externalClientKp.verifyingKey();
  externalClientKp.destroy();

  // Enforce client pinning on the server by authorizing only externalClientVk.
  authorizeClientVerifyingKey(hostPqcDir, externalClientVk);

  const host = new NativeMessagingHost(socketPath, { pqcDir: hostPqcDir });
  await host.ready;
  const testSecret = 'Synthetic-CNSA2-Secret-9911!';
  // @ts-expect-error Mock Chrome RPC
  host.requestFromChrome = async (action: string, params: Record<string, unknown>) => {
    if (action === 'preflightSecretTarget') return { tabId: params.targetTabId };
    if (action === 'evaluateOnPage') {
      return params.guardValue !== undefined
        ? { result: { value: { injected: true } } }
        : { result: { value: { secret: testSecret, guard: { guarded: true, masked: 1, residual: 0 } } } };
    }
    return { ok: true };
  };

  try {
    // 1. Authorized external client with pinned root + server VK succeeds cleanly.
    await withCleanPqcEnv(
      {
        CHROME_CONTROLLER_PQC_DIR: clientPqcDir,
        CHROME_CONTROLLER_ROOT_VK: slhDsaRootVerifyingKeyHex(store.rootVk),
        CHROME_CONTROLLER_PEER_AUTH_VK: JSON.stringify(store.serverAuthVk),
        CHROME_CONTROLLER_CLIENT_KEY_FILE: clientKeyPath,
      },
      async () => {
        const extracted = await sendIpcRequest(
          socketPath,
          { action: 'extractSecretGuarded', tabId: 42, selector: '#token', ttlSeconds: 60 },
          15000,
        );
        assert.strictEqual(extracted.success, true);
        assert.strictEqual((extracted.result as { value: string }).value, testSecret);

        const injected = await sendIpcRequest(
          socketPath,
          { action: 'injectSecretGuarded', tabId: 42, selector: '#input', value: 'Synthetic-Injected-4422!', ttlSeconds: 60 },
          15000,
        );
        assert.strictEqual(injected.success, true);
      },
    );

    // 2. Unauthorized client key is rejected fail-closed by host.
    const rogueKeyPath = path.join(clientPqcDir, 'rogue-client.json');
    const rogueKp = HybridSigningKeypair.generate();
    fs.writeFileSync(rogueKeyPath, JSON.stringify(rogueKp.exportSeedBundle()) + '\n', { mode: 0o600 });
    rogueKp.destroy();
    await withCleanPqcEnv(
      {
        CHROME_CONTROLLER_PQC_DIR: clientPqcDir,
        CHROME_CONTROLLER_ROOT_VK: slhDsaRootVerifyingKeyHex(store.rootVk),
        CHROME_CONTROLLER_CLIENT_KEY_FILE: rogueKeyPath,
      },
      async () => {
        await assert.rejects(
          () => sendIpcRequest(socketPath, { action: 'hostPing' }, 5000),
          (err: unknown) => err instanceof IpcError && err.kind === 'protocol',
        );
      },
    );

    // 3. Wrong pinned root key causes client to reject ServerHello fail-closed.
    const wrongRoot = SlhDsaRootKeypair.generate();
    const wrongRootHex = slhDsaRootVerifyingKeyHex(wrongRoot.verifyingKey());
    wrongRoot.destroy();
    await withCleanPqcEnv(
      {
        CHROME_CONTROLLER_PQC_DIR: clientPqcDir,
        CHROME_CONTROLLER_ROOT_VK: wrongRootHex,
        CHROME_CONTROLLER_CLIENT_KEY_FILE: clientKeyPath,
      },
      async () => {
        await assert.rejects(
          () => sendIpcRequest(socketPath, { action: 'hostPing' }, 5000),
          (err: unknown) =>
            err instanceof IpcError &&
            err.kind === 'protocol' &&
            /does not match pinned trusted root/i.test(err.message),
        );
      },
    );

    // 4. Plaintext JSON request sent straight to Cnsa2Strict host is rejected and connection closed.
    const plainRes = await new Promise<Record<string, unknown>>((resolve, reject) => {
      const sock = net.connect({ path: socketPath });
      let buf = '';
      sock.on('error', reject);
      sock.on('data', (d) => {
        buf += d.toString('utf8');
        if (buf.includes('\n')) {
          sock.destroy();
          resolve(JSON.parse(buf.slice(0, buf.indexOf('\n'))) as Record<string, unknown>);
        }
      });
      sock.write(JSON.stringify({ id: 9, action: 'hostPing' }) + '\n');
    });
    assert.strictEqual(plainRes.success, false);
    assert.match(String(plainRes.error), /ClientHello|protocol_version|handshake/i);

    // 5. Symlinked IPC socket is refused before connecting.
    const symlinkSock = path.join(baseDir, 'symlink.sock');
    fs.symlinkSync(socketPath, symlinkSock);
    await withCleanPqcEnv(
      {
        CHROME_CONTROLLER_PQC_DIR: hostPqcDir,
      },
      async () => {
        await assert.rejects(
          () => sendIpcRequest(symlinkSock, { action: 'hostPing' }, 5000),
          (err: unknown) => err instanceof IpcError && err.kind === 'protocol' && /symlinked/i.test(err.message),
        );
      },
    );

    // 6. Insecure permissions on server-auth-key.json or symlinked PQC dir fail closed.
    const insecureDir = path.join(baseDir, 'insecure-pqc');
    fs.mkdirSync(insecureDir, { mode: 0o700 });
    ensureProvisionedPqcStore(insecureDir);
    fs.chmodSync(path.join(insecureDir, 'server-auth-key.json'), 0o644);
    assert.throws(() => loadPqcServerConfig(insecureDir, false), /insecure permissions/i);

    const symlinkPqcDir = path.join(baseDir, 'symlink-pqc');
    fs.symlinkSync(hostPqcDir, symlinkPqcDir);
    assert.throws(() => loadPqcServerConfig(symlinkPqcDir, false), /must be a real directory/i);
  } finally {
    host.close();
    fs.rmSync(baseDir, { recursive: true, force: true });
  }
});

test('runPqcCli provisions store, reports status cleanly without exposing private seeds, and authorizes clients', () => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'pqc-cli-test-'));
  const pqcDir = path.join(tmpDir, 'store');
  const clientKp = HybridSigningKeypair.generate();
  const clientVkPath = path.join(tmpDir, 'ext-client-vk.json');
  fs.writeFileSync(clientVkPath, JSON.stringify(clientKp.verifyingKey(), null, 2) + '\n', { mode: 0o600 });
  clientKp.destroy();

  const captured: string[] = [];
  const origLog = console.log;
  console.log = (msg: unknown) => {
    captured.push(String(msg));
  };

  try {
    assert.strictEqual(runPqcCli(['init', '--pqc-dir', pqcDir]), 0);
    const initJson = JSON.parse(captured.join('\n')) as Record<string, unknown>;
    assert.strictEqual(initJson.ok, true);
    assert.strictEqual(initJson.created, true);
    assert.strictEqual(initJson.ipcPolicy, 'cnsa2-strict');
    assert.strictEqual(initJson.policySeq, 1);

    // Second init is idempotent (created: false) and never prints secret seed fields.
    captured.length = 0;
    assert.strictEqual(runPqcCli(['init', '--pqc-dir', pqcDir]), 0);
    const initAgain = JSON.parse(captured.join('\n')) as Record<string, unknown>;
    assert.strictEqual(initAgain.created, false);
    assert.strictEqual(initAgain.rootVkFingerprintPrefix, initJson.rootVkFingerprintPrefix);
    assert.ok(!captured.join('\n').includes('seed'), 'CLI output must never expose key seeds');

    // Authorize external client verifying key.
    captured.length = 0;
    assert.strictEqual(runPqcCli(['authorize-client', clientVkPath, '--pqc-dir', pqcDir]), 0);
    const authJson = JSON.parse(captured.join('\n')) as Record<string, unknown>;
    assert.strictEqual(authJson.ok, true);

    if (process.platform !== 'win32') {
      const authMode = fs.statSync(path.join(pqcDir, 'authorized-clients.json')).mode & 0o777;
      assert.strictEqual(authMode, 0o600);
      const dirMode = fs.statSync(pqcDir).mode & 0o777;
      assert.strictEqual(dirMode, 0o700);
    }

    // Status reports manifest, root pin, and pinned client count = 1.
    captured.length = 0;
    assert.strictEqual(runPqcCli(['status', '--pqc-dir', pqcDir]), 0);
    const statusJson = JSON.parse(captured.join('\n')) as Record<string, unknown>;
    assert.strictEqual(statusJson.clientPolicy, 'cnsa2-strict');
    assert.strictEqual(statusJson.serverPolicy, 'cnsa2-strict');
    assert.strictEqual(statusJson.hasPinnedRootVk, true);
    assert.strictEqual(statusJson.hasPolicyManifest, true);
    assert.strictEqual(statusJson.pinnedClientCount, 1);
    assert.strictEqual(encodeHex(Buffer.from('ab')).length, 4);
  } finally {
    console.log = origLog;
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});
