/**
 * CNSA 2.0 / Post-Quantum Cryptography (PQC) IPC transport and policy verification.
 *
 * Implements the wire-compatible companion to `secure-clipboard-mcp`:
 * - SHA-384 canonical length-prefixed transcript hashing, HMAC-SHA384, HKDF-SHA384
 * - AES-256-GCM AEAD with explicit header AAD binding (`scm-blob-aad-v1`)
 * - Hybrid KEM: ML-KEM-1024 (FIPS 203) + X25519 (RFC 7748) via HKDF-SHA384
 * - Hybrid Signatures: ML-DSA-87 (FIPS 204) + strict Ed25519 (RFC 8032)
 * - Stateless Hash-Based Root Signatures: SLH-DSA-SHA2-256f (FIPS 205)
 * - Dual-signed Policy Manifests with monotonic anti-downgrade & anti-replay
 */

import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import {
  createCipheriv,
  createDecipheriv,
  createHash,
  createHmac,
  hkdfSync,
  randomBytes,
  timingSafeEqual,
} from 'node:crypto';
import { ml_kem1024 } from '@noble/post-quantum/ml-kem.js';
import { ml_dsa87 } from '@noble/post-quantum/ml-dsa.js';
import { slh_dsa_sha2_256f } from '@noble/post-quantum/slh-dsa.js';
import { ed25519, x25519 } from '@noble/curves/ed25519.js';

export const CURRENT_PROTOCOL_VERSION = 1;
export const SHA384_DIGEST_LEN = 48;
export const AES256_KEY_LEN = 32;
export const AES_GCM_NONCE_LEN = 12;
export const AES_GCM_TAG_LEN = 16;

export const MLKEM_1024_EK_LEN = 1568;
export const MLKEM_1024_CT_LEN = 1568;
export const MLDSA_87_PK_LEN = 2592;
export const MLDSA_87_SIG_LEN = 4627;
export const SLHDSA_SHA2_256F_PK_LEN = 64;
export const SLHDSA_SHA2_256F_SIG_LEN = 49856;
export const SLHDSA_SHA2_256F_SEED_LEN = 96;
export const MAX_AEAD_CIPHERTEXT_BYTES = 64 * 1024 * 1024 + AES_GCM_TAG_LEN;
export const MAX_POLICY_FILE_BYTES = 1024 * 1024;
export const MAX_KEY_FILE_BYTES = 65536;

const HYBRID_KEM_DOMAIN = Buffer.from('secure-clipboard-mcp/hybrid-kem/v1', 'utf8');
const HYBRID_KEM_HKDF_INFO = Buffer.from('secure-clipboard-mcp/cnsa2/hybrid-kem-ss/v1', 'utf8');
const HYBRID_SIG_DOMAIN = Buffer.from('secure-clipboard-mcp/hybrid-sig/v1', 'utf8');
const SLH_DSA_ROOT_DOMAIN = Buffer.from('secure-clipboard-mcp/slh-dsa-root/v1', 'utf8');
const POLICY_DIGEST_DOMAIN = Buffer.from('secure-clipboard-mcp/policy-manifest/v1', 'utf8');
const BLOB_AAD_PREFIX = Buffer.from('scm-blob-aad-v1', 'utf8');

export const IPC_HANDSHAKE_DOMAIN = Buffer.from('secure-clipboard-mcp/ipc-pqc-handshake/v1', 'utf8');
export const IPC_KEM_CTX_DOMAIN = Buffer.from('secure-clipboard-mcp/ipc-pqc-kem-ctx/v1', 'utf8');
export const IPC_FINISH_DOMAIN = Buffer.from('secure-clipboard-mcp/ipc-pqc-finish/v1', 'utf8');
export const IPC_FRAME_AAD_DOMAIN = Buffer.from('secure-clipboard-mcp/ipc-pqc-frame/v1', 'utf8');
export const IPC_KDF_C2S_INFO = Buffer.from('secure-clipboard-mcp/ipc-c2s-aes256gcm/v1', 'utf8');
export const IPC_KDF_S2C_INFO = Buffer.from('secure-clipboard-mcp/ipc-s2c-aes256gcm/v1', 'utf8');
export const IPC_KDF_FINISH_INFO = Buffer.from('secure-clipboard-mcp/ipc-finish-mac/v1', 'utf8');

export const CRYPTO_SUITE_CNSA2 = 'cnsa2_hybrid_pqc_v1' as const;
export const AEAD_PROFILE_AES256_GCM = 'aes256_gcm' as const;
export const HASH_PROFILE_SHA384 = 'sha384' as const;
export const SLH_DSA_PROFILE_256F = 'slh_dsa_sha2_256f' as const;

export type CryptoSuite = typeof CRYPTO_SUITE_CNSA2 | string;
export type AeadProfile = typeof AEAD_PROFILE_AES256_GCM | string;
export type HashProfile = typeof HASH_PROFILE_SHA384 | string;
export type SlhDsaProfile = typeof SLH_DSA_PROFILE_256F | string;
export type IpcTransportPolicy = 'cnsa2_strict' | 'compatibility_local_unix';

export type PqcErrorCode =
  | 'downgrade_rejected'
  | 'signature_invalid'
  | 'decrypt_failed'
  | 'invalid_key'
  | 'invalid_length'
  | 'policy_violation'
  | 'sequence_mismatch'
  | 'serialization';

/** Fail-closed cryptographic or policy error raised by the CNSA 2.0 IPC layer. */
export class PqcError extends Error {
  readonly code: PqcErrorCode;

  constructor(code: PqcErrorCode, message: string) {
    super(message);
    this.name = 'PqcError';
    this.code = code;
  }
}

export interface SealedBlob {
  version: number;
  profile: AeadProfile;
  nonce: number[];
  ciphertext: number[];
}

export interface HybridKemPublicKey {
  suite: CryptoSuite;
  mlkem_ek: number[];
  x25519_pk: number[];
}

export interface HybridKemCiphertext {
  suite: CryptoSuite;
  mlkem_ct: number[];
  x25519_ephemeral_pk: number[];
}

export interface HybridVerifyingKey {
  suite: CryptoSuite;
  ml_dsa_pk: number[];
  ed25519_pk: number[];
}

export interface HybridSignature {
  suite: CryptoSuite;
  ml_dsa_sig: number[];
  ed25519_sig: number[];
}

export interface HybridSigningKeySeed {
  suite: CryptoSuite;
  ml_dsa_seed: number[];
  ed25519_seed: number[];
}

export interface SlhDsaRootVerifyingKey {
  profile: SlhDsaProfile;
  vk_bytes: number[];
}

export interface SlhDsaRootSignature {
  profile: SlhDsaProfile;
  sig_bytes: number[];
}

export interface SlhDsaRootKeySeed {
  profile: SlhDsaProfile;
  seed_hex: string;
}

export interface AntiDowngradeFloor {
  min_protocol_version: number;
  min_policy_seq: number;
  require_hybrid_kem: boolean;
  require_hybrid_sig: boolean;
  require_aes_256_gcm: boolean;
  require_sha384: boolean;
  require_slh_dsa_root: boolean;
  allowed_suites: CryptoSuite[];
}

export interface PersistedPolicyFloor {
  min_protocol_version: number;
  min_policy_seq: number;
  ipc_policy: IpcTransportPolicy;
}

export interface PolicyManifestBody {
  protocol_version: number;
  policy_seq: number;
  issued_at_ms: number;
  suite: CryptoSuite;
  aead: AeadProfile;
  hash: HashProfile;
  ipc_policy: IpcTransportPolicy;
  floor: AntiDowngradeFloor;
  operational_signer: HybridVerifyingKey;
  slh_dsa_root: SlhDsaRootVerifyingKey;
  pinned_peer_auth_pk: HybridVerifyingKey | null;
}

export interface SignedPolicyManifest {
  body: PolicyManifestBody;
  hybrid_signature: HybridSignature;
  slh_dsa_root_signature: SlhDsaRootSignature;
}

export interface IpcClientHello {
  protocol_version: number;
  min_protocol_version: number;
  required_suite: CryptoSuite;
  aead: AeadProfile;
  hash: HashProfile;
  client_nonce: number[];
  client_auth_vk: HybridVerifyingKey;
  client_eph_kem_pk: HybridKemPublicKey;
}

export interface IpcServerHello {
  protocol_version: number;
  selected_suite: CryptoSuite;
  aead: AeadProfile;
  hash: HashProfile;
  server_nonce: number[];
  server_auth_vk: HybridVerifyingKey;
  kem_ciphertext: HybridKemCiphertext;
  policy_manifest: SignedPolicyManifest | null;
  server_signature: HybridSignature;
}

export interface IpcClientFinish {
  transcript_hash: number[];
  confirmation_mac: number[];
  client_signature: HybridSignature;
}

export interface IpcEncryptedFrame {
  seq: number;
  blob: SealedBlob;
}

export interface PqcSessionKeys {
  c2sKey: Uint8Array;
  s2cKey: Uint8Array;
  finishMacKey: Uint8Array;
  transcriptHash: Uint8Array;
}

export interface PqcClientConfig {
  policy: IpcTransportPolicy;
  floor: AntiDowngradeFloor;
  minPolicySeq: number;
  pinnedPeerAuthVk: HybridVerifyingKey | null;
  pinnedRootVk: SlhDsaRootVerifyingKey | null;
  clientAuthKp: HybridSigningKeypair | null;
  floorFilePath: string | null;
}

export interface PqcServerConfig {
  policy: IpcTransportPolicy;
  floor: AntiDowngradeFloor;
  serverAuthKp: HybridSigningKeypair | null;
  policyManifest: SignedPolicyManifest | null;
  pinnedClientVks: HybridVerifyingKey[] | null;
  rootVk: SlhDsaRootVerifyingKey | null;
}

function isPlainRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
}

function parseSafeInt(value: unknown, label: string, min = 0, max = Number.MAX_SAFE_INTEGER): number {
  if (typeof value !== 'number' || !Number.isSafeInteger(value) || value < min || value > max) {
    throw new PqcError('serialization', `Invalid ${label}: expected safe integer in [${min}, ${max}]`);
  }
  return value;
}

function parseBool(value: unknown, label: string): boolean {
  if (typeof value !== 'boolean') {
    throw new PqcError('serialization', `Invalid ${label}: expected boolean`);
  }
  return value;
}

function parseByteArray(value: unknown, exactLen: number | null, label: string, maxLen = 10 * 1024 * 1024): Uint8Array {
  if (!Array.isArray(value)) {
    throw new PqcError('serialization', `Invalid ${label}: expected byte array`);
  }
  if (exactLen !== null && value.length !== exactLen) {
    throw new PqcError('invalid_length', `Invalid ${label} length: expected ${exactLen}, got ${value.length}`);
  }
  if (value.length > maxLen) {
    throw new PqcError('invalid_length', `Invalid ${label} length: exceeds ${maxLen} bytes`);
  }
  const out = Buffer.allocUnsafe(value.length);
  for (let i = 0; i < value.length; i += 1) {
    const b = value[i];
    if (typeof b !== 'number' || (b | 0) !== b || b < 0 || b > 255) {
      throw new PqcError('serialization', `Invalid byte in ${label} at index ${i}`);
    }
    out[i] = b;
  }
  return out;
}

export function zeroizeBytes(buf: Uint8Array | null | undefined): void {
  if (buf) buf.fill(0);
}

export function constantTimeEqual(a: Uint8Array, b: Uint8Array): boolean {
  if (a.length !== b.length) return false;
  return timingSafeEqual(a, b);
}

export function isAllZeroBytes(bytes: Uint8Array): boolean {
  let acc = 0;
  for (let i = 0; i < bytes.length; i += 1) acc |= bytes[i];
  return acc === 0;
}

export function encodeHex(bytes: Uint8Array): string {
  return Buffer.from(bytes).toString('hex');
}

export function decodeHex(hex: string, expectedBytes?: number): Uint8Array {
  const trimmed = hex.trim();
  if (trimmed.length % 2 !== 0 || !/^[0-9a-fA-F]*$/.test(trimmed)) {
    throw new PqcError('invalid_key', 'Invalid hexadecimal encoding');
  }
  if (expectedBytes !== undefined && trimmed.length !== expectedBytes * 2) {
    throw new PqcError('invalid_length', `Expected ${expectedBytes * 2} hex chars, got ${trimmed.length}`);
  }
  return new Uint8Array(Buffer.from(trimmed, 'hex'));
}

function u16Be(val: number): Buffer {
  const b = Buffer.allocUnsafe(2);
  b.writeUInt16BE(val, 0);
  return b;
}

function u32Be(val: number): Buffer {
  const b = Buffer.allocUnsafe(4);
  b.writeUInt32BE(val, 0);
  return b;
}

function u64Be(val: number | bigint): Buffer {
  const b = Buffer.allocUnsafe(8);
  b.writeBigUInt64BE(typeof val === 'bigint' ? val : BigInt(val), 0);
  return b;
}

function suiteIdByte(suite: CryptoSuite): number {
  return suite === CRYPTO_SUITE_CNSA2 ? 0x21 : 0x00;
}

function aeadIdByte(aead: AeadProfile): number {
  return aead === AEAD_PROFILE_AES256_GCM ? 0x01 : 0x00;
}

function hashIdByte(hash: HashProfile): number {
  return hash === HASH_PROFILE_SHA384 ? 0x01 : 0x00;
}

function slhDsaIdByte(profile: SlhDsaProfile): number {
  return profile === SLH_DSA_PROFILE_256F ? 0x01 : 0x00;
}

function ipcPolicyIdByte(policy: IpcTransportPolicy): number {
  return policy === 'cnsa2_strict' ? 0x02 : 0x01;
}

export function ipcPolicyRank(policy: IpcTransportPolicy): number {
  return policy === 'cnsa2_strict' ? 2 : 1;
}

export function ipcPolicyCliString(policy: IpcTransportPolicy): string {
  return policy === 'cnsa2_strict' ? 'cnsa2-strict' : 'compatibility-local-unix';
}

export function parseIpcPolicyFlag(raw: string): IpcTransportPolicy {
  switch (raw.trim().toLowerCase()) {
    case 'cnsa2-strict':
    case 'cnsa2_strict':
    case 'strict':
    case 'pqc-required':
      return 'cnsa2_strict';
    case 'compatibility-local-unix':
    case 'compatibility_local_unix':
    case 'legacy':
      return 'compatibility_local_unix';
    default:
      throw new PqcError('policy_violation', `Unrecognized IPC policy '${raw}'; failing closed`);
  }
}

export function validateIpcPolicyFloor(floorPolicy: IpcTransportPolicy, candidate: IpcTransportPolicy): void {
  if (ipcPolicyRank(candidate) < ipcPolicyRank(floorPolicy)) {
    throw new PqcError(
      'downgrade_rejected',
      `IPC policy '${ipcPolicyCliString(candidate)}' weakens persisted floor '${ipcPolicyCliString(floorPolicy)}'`,
    );
  }
}

/** Deterministic canonical binary frame hasher using SHA-384 with explicit length prefixes. */
export class CanonicalSha384Hasher {
  private readonly hasher = createHash('sha384');

  constructor(domain: Uint8Array) {
    this.pushU64(domain.length);
    this.hasher.update(domain);
  }

  pushU8(val: number): void {
    this.hasher.update(Uint8Array.of(val & 0xff));
  }

  pushBool(val: boolean): void {
    this.pushU8(val ? 1 : 0);
  }

  pushU32(val: number): void {
    this.hasher.update(u32Be(val));
  }

  pushU64(val: number | bigint): void {
    this.hasher.update(u64Be(val));
  }

  pushBytes(bytes: Uint8Array): void {
    this.pushU64(bytes.length);
    this.hasher.update(bytes);
  }

  finalize(): Uint8Array {
    return new Uint8Array(this.hasher.digest());
  }
}

export function sha384Domain(domain: Uint8Array, parts: readonly Uint8Array[]): Uint8Array {
  const h = new CanonicalSha384Hasher(domain);
  h.pushU64(parts.length);
  for (const part of parts) {
    h.pushBytes(part);
  }
  return h.finalize();
}

export function hmacSha384(key: Uint8Array, data: Uint8Array): Uint8Array {
  if (key.length === 0) throw new PqcError('invalid_key', 'HMAC key cannot be empty');
  return new Uint8Array(createHmac('sha384', key).update(data).digest());
}

export function hmacSha384Verify(key: Uint8Array, data: Uint8Array, expectedTag: Uint8Array): void {
  if (expectedTag.length !== SHA384_DIGEST_LEN) {
    throw new PqcError('signature_invalid', 'Invalid HMAC-SHA384 tag length');
  }
  const computed = hmacSha384(key, data);
  const ok = constantTimeEqual(computed, expectedTag);
  zeroizeBytes(computed);
  if (!ok) {
    throw new PqcError('signature_invalid', 'HMAC-SHA384 verification failed');
  }
}

export function hkdfSha384(
  salt: Uint8Array,
  ikm: Uint8Array,
  info: Uint8Array,
  outLen: number,
): Uint8Array {
  if (!Number.isInteger(outLen) || outLen < 0 || outLen > 255 * SHA384_DIGEST_LEN) {
    throw new PqcError('invalid_length', 'HKDF expansion length out of bounds');
  }
  if (outLen === 0) return new Uint8Array(0);
  const actualSalt = salt.length === 0 ? new Uint8Array(SHA384_DIGEST_LEN) : salt;
  const derived = hkdfSync('sha384', ikm, actualSalt, info, outLen);
  return new Uint8Array(derived);
}

export function cnsa2StrictFloor(minPolicySeq = 1): AntiDowngradeFloor {
  return {
    min_protocol_version: CURRENT_PROTOCOL_VERSION,
    min_policy_seq: minPolicySeq,
    require_hybrid_kem: true,
    require_hybrid_sig: true,
    require_aes_256_gcm: true,
    require_sha384: true,
    require_slh_dsa_root: true,
    allowed_suites: [CRYPTO_SUITE_CNSA2],
  };
}

export function validateSuiteAgainstFloor(
  floor: AntiDowngradeFloor,
  protocolVersion: number,
  suite: CryptoSuite,
  aead: AeadProfile,
  hash: HashProfile,
): void {
  if (protocolVersion < floor.min_protocol_version) {
    throw new PqcError(
      'downgrade_rejected',
      `Protocol version ${protocolVersion} below floor ${floor.min_protocol_version}`,
    );
  }
  if (protocolVersion > CURRENT_PROTOCOL_VERSION) {
    throw new PqcError(
      'downgrade_rejected',
      `Unsupported future protocol version ${protocolVersion} (max ${CURRENT_PROTOCOL_VERSION})`,
    );
  }
  if (suite !== CRYPTO_SUITE_CNSA2 || !floor.allowed_suites.includes(suite)) {
    throw new PqcError('downgrade_rejected', `Suite '${suite}' not permitted by policy floor`);
  }
  if (aead !== AEAD_PROFILE_AES256_GCM) {
    throw new PqcError('downgrade_rejected', 'AES-256-GCM is required');
  }
  if (hash !== HASH_PROFILE_SHA384) {
    throw new PqcError('downgrade_rejected', 'SHA-384 is required');
  }
}

export function validateMonotonicFloor(enforced: AntiDowngradeFloor, candidate: AntiDowngradeFloor): void {
  if (candidate.min_protocol_version < enforced.min_protocol_version) {
    throw new PqcError('downgrade_rejected', 'Embedded floor weakens min_protocol_version');
  }
  if (candidate.min_policy_seq < enforced.min_policy_seq) {
    throw new PqcError('downgrade_rejected', 'Embedded floor weakens min_policy_seq');
  }
  if (
    (enforced.require_hybrid_kem && !candidate.require_hybrid_kem) ||
    (enforced.require_hybrid_sig && !candidate.require_hybrid_sig) ||
    (enforced.require_aes_256_gcm && !candidate.require_aes_256_gcm) ||
    (enforced.require_sha384 && !candidate.require_sha384) ||
    (enforced.require_slh_dsa_root && !candidate.require_slh_dsa_root)
  ) {
    throw new PqcError('downgrade_rejected', 'Embedded floor weakens cryptographic requirement flags');
  }
  if (
    candidate.allowed_suites.length === 0 ||
    !candidate.allowed_suites.every((s) => enforced.allowed_suites.includes(s) && s === CRYPTO_SUITE_CNSA2)
  ) {
    throw new PqcError('downgrade_rejected', 'Embedded floor widens or empties allowed_suites');
  }
}

function effectiveBlobAad(aad: Uint8Array, version: number, profileByte: number): Buffer {
  return Buffer.concat([BLOB_AAD_PREFIX, u16Be(version), Uint8Array.of(profileByte), u64Be(aad.length), aad]);
}

function aes256GcmSealBytes(
  key: Uint8Array,
  aad: Uint8Array,
  plaintext: Uint8Array,
): { nonce: Buffer; combined: Buffer } {
  if (key.length !== AES256_KEY_LEN) {
    throw new PqcError('invalid_key', 'AES-256-GCM requires a 32-byte key');
  }
  const nonce = randomBytes(AES_GCM_NONCE_LEN);
  const cipher = createCipheriv('aes-256-gcm', key, nonce);
  cipher.setAAD(effectiveBlobAad(aad, 1, aeadIdByte(AEAD_PROFILE_AES256_GCM)));
  const encrypted = Buffer.concat([cipher.update(plaintext), cipher.final()]);
  const tag = cipher.getAuthTag();
  return { nonce, combined: Buffer.concat([encrypted, tag]) };
}

function byteArrayJsonLength(bytes: Uint8Array): number {
  let total = 2 + Math.max(0, bytes.length - 1);
  for (let i = 0; i < bytes.length; i += 1) {
    const b = bytes[i];
    total += b >= 100 ? 3 : b >= 10 ? 2 : 1;
  }
  return total;
}

function writeByteArrayJsonInto(bytes: Uint8Array, out: Buffer, startPos: number): number {
  out[startPos] = 91;
  let pos = startPos + 1;
  for (let i = 0; i < bytes.length; i += 1) {
    if (i > 0) out[pos++] = 44;
    const b = bytes[i];
    if (b >= 100) {
      out[pos++] = 48 + ((b / 100) | 0);
      out[pos++] = 48 + (((b / 10) | 0) % 10);
      out[pos++] = 48 + (b % 10);
    } else if (b >= 10) {
      out[pos++] = 48 + ((b / 10) | 0);
      out[pos++] = 48 + (b % 10);
    } else {
      out[pos++] = 48 + b;
    }
  }
  out[pos++] = 93;
  return pos;
}

function encodeEncryptedFrameLine(seq: number, key: Uint8Array, aad: Uint8Array, plaintext: Buffer): Buffer {
  const { nonce, combined } = aes256GcmSealBytes(key, aad, plaintext);
  const prefix = `{"seq":${seq},"blob":{"version":1,"profile":"${AEAD_PROFILE_AES256_GCM}","nonce":`;
  const mid = ',"ciphertext":';
  const suffix = '}}\n';
  const totalLen =
    Buffer.byteLength(prefix, 'ascii') +
    byteArrayJsonLength(nonce) +
    Buffer.byteLength(mid, 'ascii') +
    byteArrayJsonLength(combined) +
    Buffer.byteLength(suffix, 'ascii');
  const out = Buffer.allocUnsafe(totalLen);
  let pos = out.write(prefix, 0, 'ascii');
  pos = writeByteArrayJsonInto(nonce, out, pos);
  pos += out.write(mid, pos, 'ascii');
  pos = writeByteArrayJsonInto(combined, out, pos);
  out.write(suffix, pos, 'ascii');
  return out;
}

/** Encrypt and authenticate `plaintext` with AES-256-GCM and explicit version/profile AAD binding. */
export function aes256GcmSeal(key: Uint8Array, aad: Uint8Array, plaintext: Uint8Array): SealedBlob {
  const { nonce, combined } = aes256GcmSealBytes(key, aad, plaintext);
  return {
    version: 1,
    profile: AEAD_PROFILE_AES256_GCM,
    nonce: Array.from(nonce),
    ciphertext: Array.from(combined),
  };
}

/** Decrypt and authenticate a `SealedBlob` using AES-256-GCM, failing closed on downgrade or tag error. */
export function aes256GcmOpen(key: Uint8Array, aad: Uint8Array, rawBlob: unknown): Buffer {
  if (key.length !== AES256_KEY_LEN) {
    throw new PqcError('invalid_key', 'AES-256-GCM requires a 32-byte key');
  }
  if (!isPlainRecord(rawBlob)) {
    throw new PqcError('serialization', 'Invalid SealedBlob object');
  }
  const version = parseSafeInt(rawBlob.version, 'blob.version', 0, 65535);
  const profile = typeof rawBlob.profile === 'string' ? rawBlob.profile : '';
  if (version !== 1 || profile !== AEAD_PROFILE_AES256_GCM) {
    throw new PqcError('downgrade_rejected', 'Unsupported or downgraded AEAD sealed blob profile');
  }
  const nonce = parseByteArray(rawBlob.nonce, AES_GCM_NONCE_LEN, 'blob.nonce');
  const combined = parseByteArray(rawBlob.ciphertext, null, 'blob.ciphertext', MAX_AEAD_CIPHERTEXT_BYTES);
  if (combined.length < AES_GCM_TAG_LEN) {
    throw new PqcError('decrypt_failed', 'Ciphertext shorter than GCM authentication tag');
  }
  const ct = combined.subarray(0, combined.length - AES_GCM_TAG_LEN);
  const tag = combined.subarray(combined.length - AES_GCM_TAG_LEN);
  try {
    const decipher = createDecipheriv('aes-256-gcm', key, nonce);
    decipher.setAAD(effectiveBlobAad(aad, version, aeadIdByte(AEAD_PROFILE_AES256_GCM)));
    decipher.setAuthTag(tag);
    return Buffer.concat([decipher.update(ct), decipher.final()]);
  } catch {
    throw new PqcError('decrypt_failed', 'AEAD decryption or authentication tag verification failed');
  }
}

function combineHybridKemSecrets(
  context: Uint8Array,
  mlkemEk: Uint8Array,
  x25519Pk: Uint8Array,
  mlkemCt: Uint8Array,
  x25519EphPk: Uint8Array,
  mlkemSs: Uint8Array,
  x25519Ss: Uint8Array,
): Uint8Array {
  const transcript = sha384Domain(HYBRID_KEM_DOMAIN, [context, mlkemEk, x25519Pk, mlkemCt, x25519EphPk]);
  const ikm = new Uint8Array(mlkemSs.length + x25519Ss.length + transcript.length);
  ikm.set(mlkemSs, 0);
  ikm.set(x25519Ss, mlkemSs.length);
  ikm.set(transcript, mlkemSs.length + x25519Ss.length);
  try {
    return hkdfSha384(transcript, ikm, HYBRID_KEM_HKDF_INFO, AES256_KEY_LEN);
  } finally {
    zeroizeBytes(ikm);
  }
}

export function parseHybridKemPublicKey(raw: unknown): {
  value: HybridKemPublicKey;
  mlkemEk: Uint8Array;
  x25519Pk: Uint8Array;
} {
  if (!isPlainRecord(raw)) throw new PqcError('serialization', 'Invalid HybridKemPublicKey');
  const suite = typeof raw.suite === 'string' ? raw.suite : '';
  if (suite !== CRYPTO_SUITE_CNSA2) {
    throw new PqcError('downgrade_rejected', 'Hybrid KEM recipient suite mismatch');
  }
  const mlkemEk = parseByteArray(raw.mlkem_ek, MLKEM_1024_EK_LEN, 'hybridKemPk.mlkem_ek');
  const x25519Pk = parseByteArray(raw.x25519_pk, 32, 'hybridKemPk.x25519_pk');
  if (isAllZeroBytes(x25519Pk)) {
    throw new PqcError('invalid_key', 'Rejected all-zero X25519 public key');
  }
  return {
    value: { suite: CRYPTO_SUITE_CNSA2, mlkem_ek: Array.from(mlkemEk), x25519_pk: Array.from(x25519Pk) },
    mlkemEk,
    x25519Pk,
  };
}

export function parseHybridKemCiphertext(raw: unknown): {
  value: HybridKemCiphertext;
  mlkemCt: Uint8Array;
  x25519EphPk: Uint8Array;
} {
  if (!isPlainRecord(raw)) throw new PqcError('serialization', 'Invalid HybridKemCiphertext');
  const suite = typeof raw.suite === 'string' ? raw.suite : '';
  if (suite !== CRYPTO_SUITE_CNSA2) {
    throw new PqcError('downgrade_rejected', 'Hybrid KEM ciphertext suite mismatch');
  }
  const mlkemCt = parseByteArray(raw.mlkem_ct, MLKEM_1024_CT_LEN, 'kemCiphertext.mlkem_ct');
  const x25519EphPk = parseByteArray(raw.x25519_ephemeral_pk, 32, 'kemCiphertext.x25519_ephemeral_pk');
  if (isAllZeroBytes(x25519EphPk)) {
    throw new PqcError('invalid_key', 'Rejected all-zero ephemeral X25519 public key');
  }
  return {
    value: {
      suite: CRYPTO_SUITE_CNSA2,
      mlkem_ct: Array.from(mlkemCt),
      x25519_ephemeral_pk: Array.from(x25519EphPk),
    },
    mlkemCt,
    x25519EphPk,
  };
}

function pushHybridKemPublicKeyCanonical(pk: HybridKemPublicKey, h: CanonicalSha384Hasher): void {
  h.pushU8(suiteIdByte(pk.suite));
  h.pushBytes(Uint8Array.from(pk.mlkem_ek));
  h.pushBytes(Uint8Array.from(pk.x25519_pk));
}

function pushHybridKemCiphertextCanonical(ct: HybridKemCiphertext, h: CanonicalSha384Hasher): void {
  h.pushU8(suiteIdByte(ct.suite));
  h.pushBytes(Uint8Array.from(ct.mlkem_ct));
  h.pushBytes(Uint8Array.from(ct.x25519_ephemeral_pk));
}

/** Ephemeral or long-term Hybrid KEM keypair (`ML-KEM-1024` + `X25519`). */
export class HybridKemKeypair {
  private readonly mlkemSk: Uint8Array;
  private readonly mlkemEk: Uint8Array;
  private readonly x25519Sk: Uint8Array;
  private readonly x25519Pk: Uint8Array;

  private constructor(mlkemSk: Uint8Array, mlkemEk: Uint8Array, x25519Sk: Uint8Array, x25519Pk: Uint8Array) {
    this.mlkemSk = mlkemSk;
    this.mlkemEk = mlkemEk;
    this.x25519Sk = x25519Sk;
    this.x25519Pk = x25519Pk;
  }

  static generate(): HybridKemKeypair {
    const mlkem = ml_kem1024.keygen();
    const xkp = x25519.keygen();
    if (isAllZeroBytes(xkp.publicKey)) {
      zeroizeBytes(mlkem.secretKey);
      zeroizeBytes(xkp.secretKey);
      throw new PqcError('invalid_key', 'Generated all-zero X25519 public key');
    }
    return new HybridKemKeypair(mlkem.secretKey, mlkem.publicKey, xkp.secretKey, xkp.publicKey);
  }

  publicKey(): HybridKemPublicKey {
    return {
      suite: CRYPTO_SUITE_CNSA2,
      mlkem_ek: Array.from(this.mlkemEk),
      x25519_pk: Array.from(this.x25519Pk),
    };
  }

  decapsulate(context: Uint8Array, rawCt: unknown): Uint8Array {
    const { mlkemCt, x25519EphPk } = parseHybridKemCiphertext(rawCt);
    let mlkemSs: Uint8Array | undefined;
    let x25519Ss: Uint8Array | undefined;
    try {
      mlkemSs = ml_kem1024.decapsulate(mlkemCt, this.mlkemSk);
      x25519Ss = x25519.getSharedSecret(this.x25519Sk, x25519EphPk);
      if (isAllZeroBytes(x25519Ss)) {
        throw new PqcError('invalid_key', 'X25519 shared secret is all-zero');
      }
      return combineHybridKemSecrets(
        context,
        this.mlkemEk,
        this.x25519Pk,
        mlkemCt,
        x25519EphPk,
        mlkemSs,
        x25519Ss,
      );
    } finally {
      zeroizeBytes(mlkemSs);
      zeroizeBytes(x25519Ss);
    }
  }

  destroy(): void {
    zeroizeBytes(this.mlkemSk);
    zeroizeBytes(this.x25519Sk);
  }
}

export function hybridKemEncapsulate(
  context: Uint8Array,
  rawRecipientPk: unknown,
): { ciphertext: HybridKemCiphertext; sharedSecret: Uint8Array } {
  const { mlkemEk, x25519Pk } = parseHybridKemPublicKey(rawRecipientPk);
  const ephX = x25519.keygen();
  let mlkemSs: Uint8Array | undefined;
  let x25519Ss: Uint8Array | undefined;
  try {
    const { cipherText: mlkemCt, sharedSecret } = ml_kem1024.encapsulate(mlkemEk);
    mlkemSs = sharedSecret;
    x25519Ss = x25519.getSharedSecret(ephX.secretKey, x25519Pk);
    if (isAllZeroBytes(x25519Ss)) {
      throw new PqcError('invalid_key', 'X25519 shared secret is all-zero');
    }
    const combined = combineHybridKemSecrets(
      context,
      mlkemEk,
      x25519Pk,
      mlkemCt,
      ephX.publicKey,
      mlkemSs,
      x25519Ss,
    );
    return {
      ciphertext: {
        suite: CRYPTO_SUITE_CNSA2,
        mlkem_ct: Array.from(mlkemCt),
        x25519_ephemeral_pk: Array.from(ephX.publicKey),
      },
      sharedSecret: combined,
    };
  } catch (err) {
    if (err instanceof PqcError) throw err;
    throw new PqcError('invalid_key', `Hybrid KEM encapsulation failed: ${(err as Error).message}`);
  } finally {
    zeroizeBytes(ephX.secretKey);
    zeroizeBytes(mlkemSs);
    zeroizeBytes(x25519Ss);
  }
}

export function parseHybridVerifyingKey(raw: unknown): HybridVerifyingKey {
  if (!isPlainRecord(raw)) throw new PqcError('serialization', 'Invalid HybridVerifyingKey');
  const suite = typeof raw.suite === 'string' ? raw.suite : '';
  if (suite !== CRYPTO_SUITE_CNSA2) {
    throw new PqcError('downgrade_rejected', 'Hybrid verifying key suite mismatch');
  }
  const mlDsaPk = parseByteArray(raw.ml_dsa_pk, MLDSA_87_PK_LEN, 'hybridVk.ml_dsa_pk');
  const edPk = parseByteArray(raw.ed25519_pk, 32, 'hybridVk.ed25519_pk');
  return {
    suite: CRYPTO_SUITE_CNSA2,
    ml_dsa_pk: Array.from(mlDsaPk),
    ed25519_pk: Array.from(edPk),
  };
}

export function parseHybridSignature(raw: unknown): HybridSignature {
  if (!isPlainRecord(raw)) throw new PqcError('serialization', 'Invalid HybridSignature');
  const suite = typeof raw.suite === 'string' ? raw.suite : '';
  if (suite !== CRYPTO_SUITE_CNSA2) {
    throw new PqcError('downgrade_rejected', 'Hybrid signature suite mismatch');
  }
  const mlDsaSig = parseByteArray(raw.ml_dsa_sig, MLDSA_87_SIG_LEN, 'hybridSig.ml_dsa_sig');
  const edSig = parseByteArray(raw.ed25519_sig, 64, 'hybridSig.ed25519_sig');
  return {
    suite: CRYPTO_SUITE_CNSA2,
    ml_dsa_sig: Array.from(mlDsaSig),
    ed25519_sig: Array.from(edSig),
  };
}

export function hybridVerifyingKeysEqual(a: HybridVerifyingKey, b: HybridVerifyingKey): boolean {
  if (a.suite !== b.suite) return false;
  return (
    constantTimeEqual(Uint8Array.from(a.ml_dsa_pk), Uint8Array.from(b.ml_dsa_pk)) &&
    constantTimeEqual(Uint8Array.from(a.ed25519_pk), Uint8Array.from(b.ed25519_pk))
  );
}

export function hybridVerifyingKeyFingerprint(vk: HybridVerifyingKey): Uint8Array {
  return sha384Domain(HYBRID_SIG_DOMAIN, [
    Uint8Array.of(suiteIdByte(vk.suite)),
    Uint8Array.from(vk.ml_dsa_pk),
    Uint8Array.from(vk.ed25519_pk),
  ]);
}

function pushHybridVerifyingKeyCanonical(vk: HybridVerifyingKey, h: CanonicalSha384Hasher): void {
  h.pushU8(suiteIdByte(vk.suite));
  h.pushBytes(Uint8Array.from(vk.ml_dsa_pk));
  h.pushBytes(Uint8Array.from(vk.ed25519_pk));
}

function pushHybridSignatureCanonical(sig: HybridSignature, h: CanonicalSha384Hasher): void {
  h.pushU8(suiteIdByte(sig.suite));
  h.pushBytes(Uint8Array.from(sig.ml_dsa_sig));
  h.pushBytes(Uint8Array.from(sig.ed25519_sig));
}

export function verifyHybridSignature(
  vk: HybridVerifyingKey,
  domain: Uint8Array,
  message: Uint8Array,
  rawSig: unknown,
): void {
  const sig = parseHybridSignature(rawSig);
  if (vk.suite !== CRYPTO_SUITE_CNSA2 || sig.suite !== CRYPTO_SUITE_CNSA2) {
    throw new PqcError('downgrade_rejected', 'Hybrid signature suite mismatch');
  }
  const digest = sha384Domain(HYBRID_SIG_DOMAIN, [domain, message]);
  const mlDsaPk = Uint8Array.from(vk.ml_dsa_pk);
  const mlDsaSig = Uint8Array.from(sig.ml_dsa_sig);
  const edPk = Uint8Array.from(vk.ed25519_pk);
  const edSig = Uint8Array.from(sig.ed25519_sig);

  let mlDsaOk = false;
  try {
    mlDsaOk = ml_dsa87.verify(mlDsaSig, digest, mlDsaPk, { context: domain });
  } catch {
    mlDsaOk = false;
  }
  if (!mlDsaOk) {
    throw new PqcError('signature_invalid', 'ML-DSA-87 verification failed');
  }

  // Match ed25519-dalek::verify_strict: RFC 8032 canonical decoding + reject small-order A and R.
  let edOk = false;
  try {
    const pointA = ed25519.Point.fromBytes(edPk, false);
    const pointR = ed25519.Point.fromBytes(edSig.subarray(0, 32), false);
    if (!pointA.isSmallOrder() && !pointR.isSmallOrder()) {
      edOk = ed25519.verify(edSig, digest, edPk, { zip215: false });
    }
  } catch {
    edOk = false;
  }
  if (!edOk) {
    throw new PqcError('signature_invalid', 'Ed25519 verification failed');
  }
}

/** Hybrid signing keypair (`ML-DSA-87` + `Ed25519`). */
export class HybridSigningKeypair {
  private readonly mlDsaSk: Uint8Array;
  private readonly mlDsaPk: Uint8Array;
  private readonly ed25519Sk: Uint8Array;
  private readonly ed25519Pk: Uint8Array;
  private readonly mlDsaSeed: Uint8Array;
  private readonly ed25519Seed: Uint8Array;

  private constructor(
    mlDsaSeed: Uint8Array,
    ed25519Seed: Uint8Array,
    mlDsaSk: Uint8Array,
    mlDsaPk: Uint8Array,
    ed25519Sk: Uint8Array,
    ed25519Pk: Uint8Array,
  ) {
    this.mlDsaSeed = mlDsaSeed;
    this.ed25519Seed = ed25519Seed;
    this.mlDsaSk = mlDsaSk;
    this.mlDsaPk = mlDsaPk;
    this.ed25519Sk = ed25519Sk;
    this.ed25519Pk = ed25519Pk;
  }

  static generate(): HybridSigningKeypair {
    const mlDsaSeed = randomBytes(32);
    const edSeed = randomBytes(32);
    return HybridSigningKeypair.fromSeedBundle({
      suite: CRYPTO_SUITE_CNSA2,
      ml_dsa_seed: Array.from(mlDsaSeed),
      ed25519_seed: Array.from(edSeed),
    });
  }

  static fromSeedBundle(raw: unknown): HybridSigningKeypair {
    if (!isPlainRecord(raw)) throw new PqcError('serialization', 'Invalid HybridSigningKeySeed');
    const suite = typeof raw.suite === 'string' ? raw.suite : '';
    if (suite !== CRYPTO_SUITE_CNSA2) {
      throw new PqcError('downgrade_rejected', 'Hybrid signing seed suite mismatch');
    }
    const mlDsaSeed = parseByteArray(raw.ml_dsa_seed, 32, 'seed.ml_dsa_seed');
    const edSeed = parseByteArray(raw.ed25519_seed, 32, 'seed.ed25519_seed');
    const mlDsa = ml_dsa87.keygen(mlDsaSeed);
    const edPk = ed25519.getPublicKey(edSeed);
    return new HybridSigningKeypair(
      mlDsaSeed,
      edSeed,
      mlDsa.secretKey,
      mlDsa.publicKey,
      new Uint8Array(edSeed),
      edPk,
    );
  }

  exportSeedBundle(): HybridSigningKeySeed {
    return {
      suite: CRYPTO_SUITE_CNSA2,
      ml_dsa_seed: Array.from(this.mlDsaSeed),
      ed25519_seed: Array.from(this.ed25519Seed),
    };
  }

  verifyingKey(): HybridVerifyingKey {
    return {
      suite: CRYPTO_SUITE_CNSA2,
      ml_dsa_pk: Array.from(this.mlDsaPk),
      ed25519_pk: Array.from(this.ed25519Pk),
    };
  }

  sign(domain: Uint8Array, message: Uint8Array): HybridSignature {
    const digest = sha384Domain(HYBRID_SIG_DOMAIN, [domain, message]);
    const mlDsaSig = ml_dsa87.sign(digest, this.mlDsaSk, { context: domain });
    const edSig = ed25519.sign(digest, this.ed25519Sk);
    return {
      suite: CRYPTO_SUITE_CNSA2,
      ml_dsa_sig: Array.from(mlDsaSig),
      ed25519_sig: Array.from(edSig),
    };
  }

  destroy(): void {
    zeroizeBytes(this.mlDsaSk);
    zeroizeBytes(this.ed25519Sk);
    zeroizeBytes(this.mlDsaSeed);
    zeroizeBytes(this.ed25519Seed);
  }
}

export function parseSlhDsaRootVerifyingKey(raw: unknown): SlhDsaRootVerifyingKey {
  if (!isPlainRecord(raw)) throw new PqcError('serialization', 'Invalid SlhDsaRootVerifyingKey');
  const profile = typeof raw.profile === 'string' ? raw.profile : '';
  if (profile !== SLH_DSA_PROFILE_256F) {
    throw new PqcError('downgrade_rejected', 'SLH-DSA profile mismatch');
  }
  const vkBytes = parseByteArray(raw.vk_bytes, SLHDSA_SHA2_256F_PK_LEN, 'slhDsaVk.vk_bytes');
  return { profile: SLH_DSA_PROFILE_256F, vk_bytes: Array.from(vkBytes) };
}

export function parseSlhDsaRootVerifyingKeyHex(hex: string): SlhDsaRootVerifyingKey {
  const vkBytes = decodeHex(hex, SLHDSA_SHA2_256F_PK_LEN);
  return { profile: SLH_DSA_PROFILE_256F, vk_bytes: Array.from(vkBytes) };
}

export function slhDsaRootVerifyingKeyHex(vk: SlhDsaRootVerifyingKey): string {
  return encodeHex(Uint8Array.from(vk.vk_bytes));
}

export function slhDsaRootFingerprint(vk: SlhDsaRootVerifyingKey): Uint8Array {
  return sha384Domain(SLH_DSA_ROOT_DOMAIN, [Uint8Array.from(vk.vk_bytes)]);
}

export function slhDsaRootVerifyingKeysEqual(a: SlhDsaRootVerifyingKey, b: SlhDsaRootVerifyingKey): boolean {
  if (a.profile !== b.profile) return false;
  return constantTimeEqual(Uint8Array.from(a.vk_bytes), Uint8Array.from(b.vk_bytes));
}

export function parseSlhDsaRootSignature(raw: unknown): SlhDsaRootSignature {
  if (!isPlainRecord(raw)) throw new PqcError('serialization', 'Invalid SlhDsaRootSignature');
  const profile = typeof raw.profile === 'string' ? raw.profile : '';
  if (profile !== SLH_DSA_PROFILE_256F) {
    throw new PqcError('downgrade_rejected', 'SLH-DSA signature profile mismatch');
  }
  const sigBytes = parseByteArray(raw.sig_bytes, SLHDSA_SHA2_256F_SIG_LEN, 'slhDsaSig.sig_bytes');
  return { profile: SLH_DSA_PROFILE_256F, sig_bytes: Array.from(sigBytes) };
}

export function verifySlhDsaRootSignature(
  vk: SlhDsaRootVerifyingKey,
  domain: Uint8Array,
  message: Uint8Array,
  rawSig: unknown,
): void {
  const sig = parseSlhDsaRootSignature(rawSig);
  if (vk.profile !== SLH_DSA_PROFILE_256F || sig.profile !== SLH_DSA_PROFILE_256F) {
    throw new PqcError('downgrade_rejected', 'SLH-DSA profile mismatch');
  }
  const digest = sha384Domain(SLH_DSA_ROOT_DOMAIN, [domain, message]);
  let ok = false;
  try {
    ok = slh_dsa_sha2_256f.verify(Uint8Array.from(sig.sig_bytes), digest, Uint8Array.from(vk.vk_bytes));
  } catch {
    ok = false;
  }
  if (!ok) {
    throw new PqcError('signature_invalid', 'SLH-DSA verification failed');
  }
}

/** FIPS 205 SLH-DSA-SHA2-256f root signing keypair. */
export class SlhDsaRootKeypair {
  private readonly seed: Uint8Array;
  private readonly sk: Uint8Array;
  private readonly vk: Uint8Array;

  private constructor(seed: Uint8Array, sk: Uint8Array, vk: Uint8Array) {
    this.seed = seed;
    this.sk = sk;
    this.vk = vk;
  }

  static generate(): SlhDsaRootKeypair {
    const seed = randomBytes(SLHDSA_SHA2_256F_SEED_LEN);
    return SlhDsaRootKeypair.fromSeedHex(encodeHex(seed));
  }

  static fromSeedHex(seedHex: string): SlhDsaRootKeypair {
    const seed = decodeHex(seedHex, SLHDSA_SHA2_256F_SEED_LEN);
    const kp = slh_dsa_sha2_256f.keygen(seed);
    return new SlhDsaRootKeypair(seed, kp.secretKey, kp.publicKey);
  }

  exportSeedBundle(): SlhDsaRootKeySeed {
    return {
      profile: SLH_DSA_PROFILE_256F,
      seed_hex: encodeHex(this.seed),
    };
  }

  verifyingKey(): SlhDsaRootVerifyingKey {
    return {
      profile: SLH_DSA_PROFILE_256F,
      vk_bytes: Array.from(this.vk),
    };
  }

  sign(domain: Uint8Array, message: Uint8Array): SlhDsaRootSignature {
    const digest = sha384Domain(SLH_DSA_ROOT_DOMAIN, [domain, message]);
    const sig = slh_dsa_sha2_256f.sign(digest, this.sk);
    return {
      profile: SLH_DSA_PROFILE_256F,
      sig_bytes: Array.from(sig),
    };
  }

  destroy(): void {
    zeroizeBytes(this.seed);
    zeroizeBytes(this.sk);
  }
}

function parseAntiDowngradeFloor(raw: unknown): AntiDowngradeFloor {
  if (!isPlainRecord(raw)) throw new PqcError('serialization', 'Invalid AntiDowngradeFloor');
  const minProtocolVersion = parseSafeInt(raw.min_protocol_version, 'floor.min_protocol_version', 0, 0xffffffff);
  const minPolicySeq = parseSafeInt(raw.min_policy_seq, 'floor.min_policy_seq', 0);
  const requireHybridKem = parseBool(raw.require_hybrid_kem, 'floor.require_hybrid_kem');
  const requireHybridSig = parseBool(raw.require_hybrid_sig, 'floor.require_hybrid_sig');
  const requireAes256Gcm = parseBool(raw.require_aes_256_gcm, 'floor.require_aes_256_gcm');
  const requireSha384 = parseBool(raw.require_sha384, 'floor.require_sha384');
  const requireSlhDsaRoot = parseBool(raw.require_slh_dsa_root, 'floor.require_slh_dsa_root');
  if (!Array.isArray(raw.allowed_suites)) {
    throw new PqcError('serialization', 'Invalid floor.allowed_suites');
  }
  const allowedSuites = raw.allowed_suites.map((item) => {
    if (typeof item !== 'string') throw new PqcError('serialization', 'Invalid suite entry in allowed_suites');
    return item;
  });
  return {
    min_protocol_version: minProtocolVersion,
    min_policy_seq: minPolicySeq,
    require_hybrid_kem: requireHybridKem,
    require_hybrid_sig: requireHybridSig,
    require_aes_256_gcm: requireAes256Gcm,
    require_sha384: requireSha384,
    require_slh_dsa_root: requireSlhDsaRoot,
    allowed_suites: allowedSuites,
  };
}

function parseWireIpcPolicy(raw: unknown): IpcTransportPolicy {
  if (raw === 'cnsa2_strict' || raw === 'compatibility_local_unix') return raw;
  throw new PqcError('downgrade_rejected', `Unsupported wire IPC policy: ${String(raw)}`);
}

export function parsePolicyManifestBody(raw: unknown): PolicyManifestBody {
  if (!isPlainRecord(raw)) throw new PqcError('serialization', 'Invalid PolicyManifestBody');
  const protocolVersion = parseSafeInt(raw.protocol_version, 'body.protocol_version', 0, 0xffffffff);
  const policySeq = parseSafeInt(raw.policy_seq, 'body.policy_seq', 0);
  const issuedAtMs = parseSafeInt(raw.issued_at_ms, 'body.issued_at_ms', 0);
  const suite = typeof raw.suite === 'string' ? raw.suite : '';
  const aead = typeof raw.aead === 'string' ? raw.aead : '';
  const hash = typeof raw.hash === 'string' ? raw.hash : '';
  const ipcPolicy = parseWireIpcPolicy(raw.ipc_policy);
  const floor = parseAntiDowngradeFloor(raw.floor);
  const operationalSigner = parseHybridVerifyingKey(raw.operational_signer);
  const slhDsaRoot = parseSlhDsaRootVerifyingKey(raw.slh_dsa_root);
  const pinnedPeerAuthPk =
    raw.pinned_peer_auth_pk === null || raw.pinned_peer_auth_pk === undefined
      ? null
      : parseHybridVerifyingKey(raw.pinned_peer_auth_pk);
  return {
    protocol_version: protocolVersion,
    policy_seq: policySeq,
    issued_at_ms: issuedAtMs,
    suite,
    aead,
    hash,
    ipc_policy: ipcPolicy,
    floor,
    operational_signer: operationalSigner,
    slh_dsa_root: slhDsaRoot,
    pinned_peer_auth_pk: pinnedPeerAuthPk,
  };
}

export function policyManifestCanonicalDigest(body: PolicyManifestBody): Uint8Array {
  const h = new CanonicalSha384Hasher(POLICY_DIGEST_DOMAIN);
  h.pushU32(body.protocol_version);
  h.pushU64(body.policy_seq);
  h.pushU64(body.issued_at_ms);
  h.pushU8(suiteIdByte(body.suite));
  h.pushU8(aeadIdByte(body.aead));
  h.pushU8(hashIdByte(body.hash));
  h.pushU8(ipcPolicyIdByte(body.ipc_policy));

  h.pushU32(body.floor.min_protocol_version);
  h.pushU64(body.floor.min_policy_seq);
  h.pushBool(body.floor.require_hybrid_kem);
  h.pushBool(body.floor.require_hybrid_sig);
  h.pushBool(body.floor.require_aes_256_gcm);
  h.pushBool(body.floor.require_sha384);
  h.pushBool(body.floor.require_slh_dsa_root);
  h.pushU64(body.floor.allowed_suites.length);
  for (const s of body.floor.allowed_suites) {
    h.pushU8(suiteIdByte(s));
  }

  pushHybridVerifyingKeyCanonical(body.operational_signer, h);
  h.pushU8(slhDsaIdByte(body.slh_dsa_root.profile));
  h.pushBytes(Uint8Array.from(body.slh_dsa_root.vk_bytes));
  if (body.pinned_peer_auth_pk) {
    h.pushU8(1);
    pushHybridVerifyingKeyCanonical(body.pinned_peer_auth_pk, h);
  } else {
    h.pushU8(0);
  }
  return h.finalize();
}

export function parseSignedPolicyManifest(raw: unknown): SignedPolicyManifest {
  if (!isPlainRecord(raw)) throw new PqcError('serialization', 'Invalid SignedPolicyManifest');
  return {
    body: parsePolicyManifestBody(raw.body),
    hybrid_signature: parseHybridSignature(raw.hybrid_signature),
    slh_dsa_root_signature: parseSlhDsaRootSignature(raw.slh_dsa_root_signature),
  };
}

export function signPolicyManifest(
  body: PolicyManifestBody,
  opKeypair: HybridSigningKeypair,
  rootKeypair: SlhDsaRootKeypair,
): SignedPolicyManifest {
  if (!hybridVerifyingKeysEqual(body.operational_signer, opKeypair.verifyingKey())) {
    throw new PqcError('invalid_key', 'Manifest operational_signer does not match keypair');
  }
  if (!slhDsaRootVerifyingKeysEqual(body.slh_dsa_root, rootKeypair.verifyingKey())) {
    throw new PqcError('invalid_key', 'Manifest slh_dsa_root does not match root keypair');
  }
  const digest = policyManifestCanonicalDigest(body);
  return {
    body,
    hybrid_signature: opKeypair.sign(POLICY_DIGEST_DOMAIN, digest),
    slh_dsa_root_signature: rootKeypair.sign(POLICY_DIGEST_DOMAIN, digest),
  };
}

export function verifySignedPolicyManifest(
  manifest: SignedPolicyManifest,
  enforcedFloor: AntiDowngradeFloor,
  pinnedRootVk: SlhDsaRootVerifyingKey,
  minAcceptedSeq: number,
): Uint8Array {
  if (manifest.body.policy_seq < enforcedFloor.min_policy_seq) {
    throw new PqcError(
      'downgrade_rejected',
      `policy_seq ${manifest.body.policy_seq} below floor ${enforcedFloor.min_policy_seq}`,
    );
  }
  if (manifest.body.policy_seq < minAcceptedSeq) {
    throw new PqcError(
      'downgrade_rejected',
      `Rollback detected: policy_seq ${manifest.body.policy_seq} < min_accepted_seq ${minAcceptedSeq}`,
    );
  }
  validateSuiteAgainstFloor(
    enforcedFloor,
    manifest.body.protocol_version,
    manifest.body.suite,
    manifest.body.aead,
    manifest.body.hash,
  );
  validateMonotonicFloor(enforcedFloor, manifest.body.floor);

  if (!slhDsaRootVerifyingKeysEqual(manifest.body.slh_dsa_root, pinnedRootVk)) {
    throw new PqcError(
      'signature_invalid',
      'SLH-DSA root verifying key does not match pinned trusted root',
    );
  }

  const digest = policyManifestCanonicalDigest(manifest.body);
  verifySlhDsaRootSignature(pinnedRootVk, POLICY_DIGEST_DOMAIN, digest, manifest.slh_dsa_root_signature);
  verifyHybridSignature(manifest.body.operational_signer, POLICY_DIGEST_DOMAIN, digest, manifest.hybrid_signature);
  return digest;
}

function pushSignedPolicyManifestCanonical(manifest: SignedPolicyManifest, h: CanonicalSha384Hasher): void {
  const bodyDigest = policyManifestCanonicalDigest(manifest.body);
  h.pushBytes(bodyDigest);
  pushHybridSignatureCanonical(manifest.hybrid_signature, h);
  h.pushU8(slhDsaIdByte(manifest.slh_dsa_root_signature.profile));
  h.pushBytes(Uint8Array.from(manifest.slh_dsa_root_signature.sig_bytes));
}

function parseClientHello(raw: unknown): IpcClientHello {
  if (!isPlainRecord(raw)) throw new PqcError('downgrade_rejected', 'Invalid IpcClientHello');
  const protocolVersion = parseSafeInt(raw.protocol_version, 'clientHello.protocol_version', 0, 0xffffffff);
  const minProtocolVersion = parseSafeInt(raw.min_protocol_version, 'clientHello.min_protocol_version', 0, 0xffffffff);
  const requiredSuite = typeof raw.required_suite === 'string' ? raw.required_suite : '';
  const aead = typeof raw.aead === 'string' ? raw.aead : '';
  const hash = typeof raw.hash === 'string' ? raw.hash : '';
  const clientNonce = parseByteArray(raw.client_nonce, 32, 'clientHello.client_nonce');
  const clientAuthVk = parseHybridVerifyingKey(raw.client_auth_vk);
  const clientEphKemPk = parseHybridKemPublicKey(raw.client_eph_kem_pk);
  return {
    protocol_version: protocolVersion,
    min_protocol_version: minProtocolVersion,
    required_suite: requiredSuite,
    aead,
    hash,
    client_nonce: Array.from(clientNonce),
    client_auth_vk: clientAuthVk,
    client_eph_kem_pk: clientEphKemPk.value,
  };
}

function parseServerHello(raw: unknown): IpcServerHello {
  if (!isPlainRecord(raw)) {
    throw new PqcError('downgrade_rejected', 'Peer did not return a valid CNSA 2.0 ServerHello (possible downgrade attempt)');
  }
  const protocolVersion = parseSafeInt(raw.protocol_version, 'serverHello.protocol_version', 0, 0xffffffff);
  const selectedSuite = typeof raw.selected_suite === 'string' ? raw.selected_suite : '';
  const aead = typeof raw.aead === 'string' ? raw.aead : '';
  const hash = typeof raw.hash === 'string' ? raw.hash : '';
  const serverNonce = parseByteArray(raw.server_nonce, 32, 'serverHello.server_nonce');
  const serverAuthVk = parseHybridVerifyingKey(raw.server_auth_vk);
  const kemCt = parseHybridKemCiphertext(raw.kem_ciphertext);
  const policyManifest =
    raw.policy_manifest === null || raw.policy_manifest === undefined
      ? null
      : parseSignedPolicyManifest(raw.policy_manifest);
  const serverSignature = parseHybridSignature(raw.server_signature);
  return {
    protocol_version: protocolVersion,
    selected_suite: selectedSuite,
    aead,
    hash,
    server_nonce: Array.from(serverNonce),
    server_auth_vk: serverAuthVk,
    kem_ciphertext: kemCt.value,
    policy_manifest: policyManifest,
    server_signature: serverSignature,
  };
}

function parseClientFinish(raw: unknown): IpcClientFinish {
  if (!isPlainRecord(raw)) throw new PqcError('serialization', 'Invalid IpcClientFinish');
  const transcriptHash = parseByteArray(raw.transcript_hash, SHA384_DIGEST_LEN, 'clientFinish.transcript_hash');
  const confirmationMac = parseByteArray(raw.confirmation_mac, SHA384_DIGEST_LEN, 'clientFinish.confirmation_mac');
  const clientSignature = parseHybridSignature(raw.client_signature);
  return {
    transcript_hash: Array.from(transcriptHash),
    confirmation_mac: Array.from(confirmationMac),
    client_signature: clientSignature,
  };
}

interface HandshakeTranscriptInputs {
  clientHello: IpcClientHello;
  serverNonce: Uint8Array;
  serverAuthVk: HybridVerifyingKey;
  selectedVersion: number;
  selectedSuite: CryptoSuite;
  aead: AeadProfile;
  hash: HashProfile;
  policyManifest: SignedPolicyManifest | null;
}

function hashCommonTranscriptFields(inputs: HandshakeTranscriptInputs, h: CanonicalSha384Hasher): void {
  h.pushU32(inputs.selectedVersion);
  h.pushU8(suiteIdByte(inputs.selectedSuite));
  h.pushU8(aeadIdByte(inputs.aead));
  h.pushU8(hashIdByte(inputs.hash));

  h.pushU32(inputs.clientHello.protocol_version);
  h.pushU32(inputs.clientHello.min_protocol_version);
  h.pushU8(suiteIdByte(inputs.clientHello.required_suite));
  h.pushU8(aeadIdByte(inputs.clientHello.aead));
  h.pushU8(hashIdByte(inputs.clientHello.hash));
  h.pushBytes(Uint8Array.from(inputs.clientHello.client_nonce));
  pushHybridVerifyingKeyCanonical(inputs.clientHello.client_auth_vk, h);
  pushHybridKemPublicKeyCanonical(inputs.clientHello.client_eph_kem_pk, h);

  h.pushBytes(inputs.serverNonce);
  pushHybridVerifyingKeyCanonical(inputs.serverAuthVk, h);
}

function hashManifestForTranscript(manifest: SignedPolicyManifest | null, h: CanonicalSha384Hasher): void {
  if (manifest) {
    h.pushU8(1);
    pushSignedPolicyManifestCanonical(manifest, h);
  } else {
    h.pushU8(0);
  }
}

function kemBindingContext(inputs: HandshakeTranscriptInputs): Uint8Array {
  const h = new CanonicalSha384Hasher(IPC_KEM_CTX_DOMAIN);
  hashCommonTranscriptFields(inputs, h);
  hashManifestForTranscript(inputs.policyManifest, h);
  return h.finalize();
}

function computeHandshakeTranscript(inputs: HandshakeTranscriptInputs, kemCt: HybridKemCiphertext): Uint8Array {
  const h = new CanonicalSha384Hasher(IPC_HANDSHAKE_DOMAIN);
  hashCommonTranscriptFields(inputs, h);
  pushHybridKemCiphertextCanonical(kemCt, h);
  hashManifestForTranscript(inputs.policyManifest, h);
  return h.finalize();
}

function deriveIpcSessionKeys(sharedSecret: Uint8Array, transcriptHash: Uint8Array): PqcSessionKeys {
  return {
    c2sKey: hkdfSha384(transcriptHash, sharedSecret, IPC_KDF_C2S_INFO, AES256_KEY_LEN),
    s2cKey: hkdfSha384(transcriptHash, sharedSecret, IPC_KDF_S2C_INFO, AES256_KEY_LEN),
    finishMacKey: hkdfSha384(transcriptHash, sharedSecret, IPC_KDF_FINISH_INFO, SHA384_DIGEST_LEN),
    transcriptHash: new Uint8Array(transcriptHash),
  };
}

function ipcFrameAad(direction: 'c2s' | 's2c', seq: number, transcriptHash: Uint8Array): Buffer {
  return Buffer.concat([
    IPC_FRAME_AAD_DOMAIN,
    Buffer.from(direction, 'ascii'),
    u64Be(seq),
    transcriptHash,
  ]);
}

function zeroizeSessionKeys(keys: PqcSessionKeys | null): void {
  if (!keys) return;
  zeroizeBytes(keys.c2sKey);
  zeroizeBytes(keys.s2cKey);
  zeroizeBytes(keys.finishMacKey);
  zeroizeBytes(keys.transcriptHash);
}

function openAuthenticatedFrame(
  keys: PqcSessionKeys,
  direction: 'c2s' | 's2c',
  expectedRecvSeq: number,
  raw: unknown,
): { payload: Record<string, unknown>; nextSeq: number } {
  if (!isPlainRecord(raw)) {
    throw new PqcError('serialization', 'Invalid IpcEncryptedFrame');
  }
  const seq = parseSafeInt(raw.seq, 'frame.seq', 1);
  if (seq !== expectedRecvSeq) {
    throw new PqcError(
      'sequence_mismatch',
      `IPC sequence mismatch (expected ${expectedRecvSeq}, got ${seq}): possible replay or drop`,
    );
  }
  const nextSeq = expectedRecvSeq + 1;
  if (!Number.isSafeInteger(nextSeq)) {
    throw new PqcError('policy_violation', 'IPC sequence overflow');
  }
  const key = direction === 'c2s' ? keys.c2sKey : keys.s2cKey;
  const aad = ipcFrameAad(direction, seq, keys.transcriptHash);
  const plaintext = aes256GcmOpen(key, aad, raw.blob);
  let parsed: unknown;
  try {
    parsed = JSON.parse(plaintext.toString('utf8'));
  } catch {
    throw new PqcError('serialization', 'Decrypted IPC frame is not valid JSON');
  } finally {
    plaintext.fill(0);
  }
  if (!isPlainRecord(parsed)) {
    throw new PqcError('serialization', 'Decrypted IPC frame must be a JSON object');
  }
  return { payload: parsed, nextSeq };
}

function sealAuthenticatedFrame(
  keys: PqcSessionKeys,
  direction: 'c2s' | 's2c',
  seq: number,
  payload: Record<string, unknown>,
): IpcEncryptedFrame {
  if (!Number.isSafeInteger(seq + 1)) {
    throw new PqcError('policy_violation', 'IPC sequence overflow');
  }
  const key = direction === 'c2s' ? keys.c2sKey : keys.s2cKey;
  const aad = ipcFrameAad(direction, seq, keys.transcriptHash);
  const plaintext = Buffer.from(JSON.stringify(payload), 'utf8');
  try {
    return { seq, blob: aes256GcmSeal(key, aad, plaintext) };
  } finally {
    plaintext.fill(0);
  }
}

function sealAuthenticatedFrameLine(
  keys: PqcSessionKeys,
  direction: 'c2s' | 's2c',
  seq: number,
  payload: Record<string, unknown>,
): Buffer {
  if (!Number.isSafeInteger(seq + 1)) {
    throw new PqcError('policy_violation', 'IPC sequence overflow');
  }
  const key = direction === 'c2s' ? keys.c2sKey : keys.s2cKey;
  const aad = ipcFrameAad(direction, seq, keys.transcriptHash);
  const plaintext = Buffer.from(JSON.stringify(payload), 'utf8');
  try {
    return encodeEncryptedFrameLine(seq, key, aad, plaintext);
  } finally {
    plaintext.fill(0);
  }
}

const ACCEPTED_MANIFEST_SEQ = new Map<string, number>();

export function resetAcceptedManifestSeqCacheForTests(): void {
  ACCEPTED_MANIFEST_SEQ.clear();
}

function checkAndRecordManifestSeq(rootVk: SlhDsaRootVerifyingKey, policySeq: number): void {
  const fp = encodeHex(slhDsaRootFingerprint(rootVk));
  const prev = ACCEPTED_MANIFEST_SEQ.get(fp);
  if (prev !== undefined && policySeq < prev) {
    throw new PqcError(
      'downgrade_rejected',
      `Policy manifest seq ${policySeq} rolled back below session high-water ${prev}`,
    );
  }
  ACCEPTED_MANIFEST_SEQ.set(fp, policySeq);
}

/** Server-side CNSA 2.0 PQC IPC session state machine over line-delimited JSON. */
export class PqcIpcServerSession {
  private readonly serverAuthKp: HybridSigningKeypair;
  private readonly floor: AntiDowngradeFloor;
  private readonly pinnedClientVks: HybridVerifyingKey[] | null;
  private readonly policyManifest: SignedPolicyManifest | null;
  private state: 'awaiting_client_hello' | 'awaiting_client_finish' | 'authenticated' | 'closed' =
    'awaiting_client_hello';
  private pendingClientAuthVk: HybridVerifyingKey | null = null;
  private keys: PqcSessionKeys | null = null;
  private nextSendSeq = 1;
  private expectedRecvSeq = 1;

  constructor(
    serverAuthKp: HybridSigningKeypair,
    floor: AntiDowngradeFloor = cnsa2StrictFloor(),
    pinnedClientVks: HybridVerifyingKey[] | null = null,
    policyManifest: SignedPolicyManifest | null = null,
  ) {
    this.serverAuthKp = serverAuthKp;
    this.floor = floor;
    this.pinnedClientVks = pinnedClientVks;
    this.policyManifest = policyManifest;
  }

  get isAuthenticated(): boolean {
    return this.state === 'authenticated';
  }

  /** Processes one handshake JSON object and returns an optional response line payload. */
  handleHandshakeObject(raw: unknown): Record<string, unknown> | null {
    if (this.state === 'awaiting_client_hello') {
      const clientHello = parseClientHello(raw);
      validateSuiteAgainstFloor(
        this.floor,
        clientHello.protocol_version,
        clientHello.required_suite,
        clientHello.aead,
        clientHello.hash,
      );
      if (clientHello.min_protocol_version > CURRENT_PROTOCOL_VERSION) {
        throw new PqcError('downgrade_rejected', 'Client min_protocol_version exceeds server version');
      }
      if (this.pinnedClientVks && this.pinnedClientVks.length > 0) {
        const allowed = this.pinnedClientVks.some((vk) =>
          hybridVerifyingKeysEqual(vk, clientHello.client_auth_vk),
        );
        if (!allowed) {
          throw new PqcError('signature_invalid', 'Client auth verifying key rejected');
        }
      }

      const serverNonce = randomBytes(32);
      const serverAuthVk = this.serverAuthKp.verifyingKey();
      const transcriptInputs: HandshakeTranscriptInputs = {
        clientHello,
        serverNonce,
        serverAuthVk,
        selectedVersion: CURRENT_PROTOCOL_VERSION,
        selectedSuite: CRYPTO_SUITE_CNSA2,
        aead: AEAD_PROFILE_AES256_GCM,
        hash: HASH_PROFILE_SHA384,
        policyManifest: this.policyManifest,
      };
      const kemCtx = kemBindingContext(transcriptInputs);
      const { ciphertext: kemCiphertext, sharedSecret } = hybridKemEncapsulate(
        kemCtx,
        clientHello.client_eph_kem_pk,
      );
      try {
        const transcript = computeHandshakeTranscript(transcriptInputs, kemCiphertext);
        const serverSignature = this.serverAuthKp.sign(IPC_HANDSHAKE_DOMAIN, transcript);
        this.keys = deriveIpcSessionKeys(sharedSecret, transcript);
        this.pendingClientAuthVk = clientHello.client_auth_vk;
        this.state = 'awaiting_client_finish';
        return {
          protocol_version: CURRENT_PROTOCOL_VERSION,
          selected_suite: CRYPTO_SUITE_CNSA2,
          aead: AEAD_PROFILE_AES256_GCM,
          hash: HASH_PROFILE_SHA384,
          server_nonce: Array.from(serverNonce),
          server_auth_vk: serverAuthVk,
          kem_ciphertext: kemCiphertext,
          policy_manifest: this.policyManifest,
          server_signature: serverSignature,
        };
      } finally {
        zeroizeBytes(sharedSecret);
      }
    }

    if (this.state === 'awaiting_client_finish') {
      const finish = parseClientFinish(raw);
      if (!this.keys || !this.pendingClientAuthVk) {
        throw new PqcError('policy_violation', 'Handshake state missing session keys');
      }
      const presentedTranscript = Uint8Array.from(finish.transcript_hash);
      if (!constantTimeEqual(presentedTranscript, this.keys.transcriptHash)) {
        throw new PqcError('signature_invalid', 'Client transcript hash mismatch');
      }
      hmacSha384Verify(
        this.keys.finishMacKey,
        this.keys.transcriptHash,
        Uint8Array.from(finish.confirmation_mac),
      );
      verifyHybridSignature(
        this.pendingClientAuthVk,
        IPC_FINISH_DOMAIN,
        this.keys.transcriptHash,
        finish.client_signature,
      );
      zeroizeBytes(this.keys.finishMacKey);
      this.state = 'authenticated';
      return null;
    }

    throw new PqcError('policy_violation', `Unexpected handshake frame in state ${this.state}`);
  }

  decryptIncomingFrame(raw: unknown): Record<string, unknown> {
    if (this.state !== 'authenticated' || !this.keys) {
      throw new PqcError('policy_violation', 'Cannot decrypt frame before authentication completes');
    }
    const { payload, nextSeq } = openAuthenticatedFrame(this.keys, 'c2s', this.expectedRecvSeq, raw);
    this.expectedRecvSeq = nextSeq;
    return payload;
  }

  encryptOutgoingObject(payload: Record<string, unknown>): IpcEncryptedFrame {
    if (this.state !== 'authenticated' || !this.keys) {
      throw new PqcError('policy_violation', 'Cannot encrypt frame before authentication completes');
    }
    const frame = sealAuthenticatedFrame(this.keys, 's2c', this.nextSendSeq, payload);
    this.nextSendSeq += 1;
    return frame;
  }

  encryptOutgoingFrameLine(payload: Record<string, unknown>): Buffer {
    if (this.state !== 'authenticated' || !this.keys) {
      throw new PqcError('policy_violation', 'Cannot encrypt frame before authentication completes');
    }
    const line = sealAuthenticatedFrameLine(this.keys, 's2c', this.nextSendSeq, payload);
    this.nextSendSeq += 1;
    return line;
  }

  destroy(): void {
    this.state = 'closed';
    zeroizeSessionKeys(this.keys);
    this.keys = null;
  }
}

/** Client-side CNSA 2.0 PQC IPC session state machine over line-delimited JSON. */
export class PqcIpcClientSession {
  private readonly config: PqcClientConfig;
  private readonly clientAuthKp: HybridSigningKeypair;
  private ephKemKp: HybridKemKeypair | null = null;
  private clientHello: IpcClientHello | null = null;
  private keys: PqcSessionKeys | null = null;
  private state: 'init' | 'awaiting_server_hello' | 'authenticated' | 'closed' = 'init';
  private nextSendSeq = 1;
  private expectedRecvSeq = 1;

  constructor(config: PqcClientConfig, clientAuthKp?: HybridSigningKeypair) {
    if (config.policy !== 'cnsa2_strict') {
      throw new PqcError('policy_violation', 'PqcIpcClientSession requires cnsa2_strict policy');
    }
    const kp = clientAuthKp ?? config.clientAuthKp;
    if (!kp) {
      throw new PqcError('policy_violation', 'PqcIpcClientSession requires a client signing keypair');
    }
    this.config = config;
    this.clientAuthKp = kp;
  }

  get isAuthenticated(): boolean {
    return this.state === 'authenticated';
  }

  startHandshake(): IpcClientHello {
    if (this.state !== 'init') {
      throw new PqcError('policy_violation', 'Handshake already started');
    }
    this.ephKemKp = HybridKemKeypair.generate();
    const clientNonce = randomBytes(32);
    this.clientHello = {
      protocol_version: CURRENT_PROTOCOL_VERSION,
      min_protocol_version: this.config.floor.min_protocol_version,
      required_suite: CRYPTO_SUITE_CNSA2,
      aead: AEAD_PROFILE_AES256_GCM,
      hash: HASH_PROFILE_SHA384,
      client_nonce: Array.from(clientNonce),
      client_auth_vk: this.clientAuthKp.verifyingKey(),
      client_eph_kem_pk: this.ephKemKp.publicKey(),
    };
    this.state = 'awaiting_server_hello';
    return this.clientHello;
  }

  processServerHello(raw: unknown): IpcClientFinish {
    if (this.state !== 'awaiting_server_hello' || !this.clientHello || !this.ephKemKp) {
      throw new PqcError('policy_violation', 'Unexpected ServerHello in current handshake state');
    }
    const serverHello = parseServerHello(raw);
    validateSuiteAgainstFloor(
      this.config.floor,
      serverHello.protocol_version,
      serverHello.selected_suite,
      serverHello.aead,
      serverHello.hash,
    );
    if (serverHello.protocol_version < this.clientHello.min_protocol_version) {
      throw new PqcError('downgrade_rejected', 'Server selected protocol version below client minimum');
    }

    if (serverHello.policy_manifest) {
      if (!this.config.pinnedRootVk) {
        throw new PqcError(
          'downgrade_rejected',
          'Server sent policy_manifest without an explicitly pinned SLH-DSA root key',
        );
      }
      verifySignedPolicyManifest(
        serverHello.policy_manifest,
        this.config.floor,
        this.config.pinnedRootVk,
        this.config.minPolicySeq,
      );
      if (serverHello.policy_manifest.body.ipc_policy !== 'cnsa2_strict') {
        throw new PqcError('downgrade_rejected', 'Server manifest attempted to downgrade IPC transport policy');
      }
      checkAndRecordManifestSeq(this.config.pinnedRootVk, serverHello.policy_manifest.body.policy_seq);
      if (this.config.floorFilePath) {
        ratchetPersistedFloor(this.config.floorFilePath, {
          min_protocol_version: serverHello.policy_manifest.body.floor.min_protocol_version,
          min_policy_seq: serverHello.policy_manifest.body.policy_seq,
          ipc_policy: serverHello.policy_manifest.body.ipc_policy,
        });
      }
      if (serverHello.policy_manifest.body.pinned_peer_auth_pk) {
        if (
          !hybridVerifyingKeysEqual(
            serverHello.policy_manifest.body.pinned_peer_auth_pk,
            serverHello.server_auth_vk,
          )
        ) {
          throw new PqcError(
            'signature_invalid',
            'Server auth key does not match SLH-DSA-signed policy manifest',
          );
        }
      } else if (!this.config.pinnedPeerAuthVk) {
        throw new PqcError(
          'downgrade_rejected',
          'Signed manifest lacks pinned_peer_auth_pk and no pinnedPeerAuthVk is configured',
        );
      }
    } else if (this.config.pinnedRootVk) {
      throw new PqcError(
        'downgrade_rejected',
        'SLH-DSA root key pinned but server omitted signed policy manifest',
      );
    } else if (!this.config.pinnedPeerAuthVk) {
      throw new PqcError(
        'downgrade_rejected',
        'Cnsa2Strict IPC requires pinned server identity (pinnedRootVk or pinnedPeerAuthVk)',
      );
    }

    if (
      this.config.pinnedPeerAuthVk &&
      !hybridVerifyingKeysEqual(serverHello.server_auth_vk, this.config.pinnedPeerAuthVk)
    ) {
      throw new PqcError('signature_invalid', 'Server auth verifying key does not match pinned peer key');
    }

    const transcriptInputs: HandshakeTranscriptInputs = {
      clientHello: this.clientHello,
      serverNonce: Uint8Array.from(serverHello.server_nonce),
      serverAuthVk: serverHello.server_auth_vk,
      selectedVersion: serverHello.protocol_version,
      selectedSuite: serverHello.selected_suite,
      aead: serverHello.aead,
      hash: serverHello.hash,
      policyManifest: serverHello.policy_manifest,
    };
    const transcript = computeHandshakeTranscript(transcriptInputs, serverHello.kem_ciphertext);
    verifyHybridSignature(
      serverHello.server_auth_vk,
      IPC_HANDSHAKE_DOMAIN,
      transcript,
      serverHello.server_signature,
    );

    const kemCtx = kemBindingContext(transcriptInputs);
    const sharedSecret = this.ephKemKp.decapsulate(kemCtx, serverHello.kem_ciphertext);
    this.ephKemKp.destroy();
    this.ephKemKp = null;

    try {
      this.keys = deriveIpcSessionKeys(sharedSecret, transcript);
    } finally {
      zeroizeBytes(sharedSecret);
    }

    const confirmationMac = hmacSha384(this.keys.finishMacKey, transcript);
    zeroizeBytes(this.keys.finishMacKey);
    const clientSignature = this.clientAuthKp.sign(IPC_FINISH_DOMAIN, transcript);
    this.state = 'authenticated';

    return {
      transcript_hash: Array.from(transcript),
      confirmation_mac: Array.from(confirmationMac),
      client_signature: clientSignature,
    };
  }

  encryptOutgoingObject(payload: Record<string, unknown>): IpcEncryptedFrame {
    if (this.state !== 'authenticated' || !this.keys) {
      throw new PqcError('policy_violation', 'Cannot encrypt frame before authentication completes');
    }
    const frame = sealAuthenticatedFrame(this.keys, 'c2s', this.nextSendSeq, payload);
    this.nextSendSeq += 1;
    return frame;
  }

  encryptOutgoingFrameLine(payload: Record<string, unknown>): Buffer {
    if (this.state !== 'authenticated' || !this.keys) {
      throw new PqcError('policy_violation', 'Cannot encrypt frame before authentication completes');
    }
    const line = sealAuthenticatedFrameLine(this.keys, 'c2s', this.nextSendSeq, payload);
    this.nextSendSeq += 1;
    return line;
  }

  decryptIncomingFrame(raw: unknown): Record<string, unknown> {
    if (this.state !== 'authenticated' || !this.keys) {
      throw new PqcError('policy_violation', 'Cannot decrypt frame before authentication completes');
    }
    const { payload, nextSeq } = openAuthenticatedFrame(this.keys, 's2c', this.expectedRecvSeq, raw);
    this.expectedRecvSeq = nextSeq;
    return payload;
  }

  destroy(): void {
    this.state = 'closed';
    this.ephKemKp?.destroy();
    this.ephKemKp = null;
    zeroizeSessionKeys(this.keys);
    this.keys = null;
  }
}

// ============================================================================
// Private PQC Directory, Key/Manifest Persistence, and Policy Resolution
// ============================================================================

export function defaultPqcDir(): string {
  const envDir = process.env.CHROME_CONTROLLER_PQC_DIR?.trim();
  if (envDir) return envDir;
  return path.join(os.homedir(), '.chrome-controller', 'pqc');
}

function assertPrivateDir(dir: string): void {
  const stats = fs.lstatSync(dir);
  if (stats.isSymbolicLink() || !stats.isDirectory()) {
    throw new PqcError('policy_violation', `PQC directory must be a real directory: ${dir}`);
  }
  if (typeof process.getuid === 'function' && stats.uid !== process.getuid()) {
    throw new PqcError('policy_violation', `PQC directory is not owned by current user: ${dir}`);
  }
  if (process.platform !== 'win32' && (stats.mode & 0o077) !== 0) {
    throw new PqcError('policy_violation', `PQC directory has insecure permissions: ${dir}`);
  }
}

function ensurePrivateDir(dir: string): void {
  fs.mkdirSync(dir, { recursive: true, mode: 0o700 });
  assertPrivateDir(dir);
  if (process.platform !== 'win32') {
    fs.chmodSync(dir, 0o700);
  }
}

export function readBoundedPrivateFile(
  filePath: string,
  maxBytes: number,
  requirePrivateMode = true,
): Buffer {
  let meta: fs.Stats;
  try {
    meta = fs.lstatSync(filePath);
  } catch (err) {
    throw new PqcError('policy_violation', `Cannot inspect file ${filePath}: ${(err as Error).message}`);
  }
  if (meta.isSymbolicLink() || !meta.isFile()) {
    throw new PqcError('policy_violation', `Refusing symlink or non-regular file at ${filePath}`);
  }
  if (typeof process.getuid === 'function' && meta.uid !== process.getuid()) {
    throw new PqcError('policy_violation', `File ${filePath} is not owned by current user`);
  }
  if (requirePrivateMode && process.platform !== 'win32' && (meta.mode & 0o077) !== 0) {
    throw new PqcError('policy_violation', `File ${filePath} has insecure permissions`);
  }
  if (meta.size > maxBytes) {
    throw new PqcError('policy_violation', `File ${filePath} exceeds ${maxBytes} byte limit`);
  }

  const noFollow = 'O_NOFOLLOW' in fs.constants ? fs.constants.O_NOFOLLOW : 0;
  const fd = fs.openSync(filePath, fs.constants.O_RDONLY | noFollow);
  try {
    const fstat = fs.fstatSync(fd);
    if (!fstat.isFile() || fstat.size > maxBytes) {
      throw new PqcError('policy_violation', `File ${filePath} failed post-open bounds check`);
    }
    const buf = Buffer.allocUnsafe(fstat.size);
    let offset = 0;
    while (offset < fstat.size) {
      const read = fs.readSync(fd, buf, offset, fstat.size - offset, offset);
      if (read === 0) break;
      offset += read;
    }
    return buf.subarray(0, offset);
  } finally {
    fs.closeSync(fd);
  }
}

function writePrivateFileAtomic(filePath: string, data: Uint8Array | string): void {
  try {
    const existing = fs.lstatSync(filePath);
    if (existing.isSymbolicLink()) {
      throw new PqcError('policy_violation', `Refusing to overwrite symlink at ${filePath}`);
    }
  } catch (err) {
    if ((err as NodeJS.ErrnoException).code !== 'ENOENT') throw err;
  }

  const parent = path.dirname(filePath) || '.';
  ensurePrivateDir(parent);
  const base = path.basename(filePath);
  const tmpPath = path.join(parent, `.${base}.tmp.${process.pid}.${randomBytes(8).toString('hex')}`);
  const payload = typeof data === 'string' ? Buffer.from(data, 'utf8') : Buffer.from(data);
  let fd: number | undefined;
  try {
    fd = fs.openSync(tmpPath, fs.constants.O_WRONLY | fs.constants.O_CREAT | fs.constants.O_EXCL, 0o600);
    let written = 0;
    while (written < payload.length) {
      written += fs.writeSync(fd, payload, written, payload.length - written);
    }
    fs.fsyncSync(fd);
    fs.closeSync(fd);
    fd = undefined;
    fs.renameSync(tmpPath, filePath);
    if (process.platform !== 'win32') {
      fs.chmodSync(filePath, 0o600);
    }
  } catch (err) {
    if (fd !== undefined) {
      try { fs.closeSync(fd); } catch { /* ignore cleanup error */ }
    }
    try { fs.unlinkSync(tmpPath); } catch { /* ignore cleanup error */ }
    throw err;
  } finally {
    payload.fill(0);
  }
}

export function initOrLoadHybridSigningKeyFile(filePath: string): HybridSigningKeypair {
  try {
    const meta = fs.lstatSync(filePath);
    if (meta.isSymbolicLink() || !meta.isFile()) {
      throw new PqcError('policy_violation', `Refusing symlinked or non-regular key file ${filePath}`);
    }
    const raw = readBoundedPrivateFile(filePath, MAX_KEY_FILE_BYTES, true);
    try {
      const parsed = JSON.parse(raw.toString('utf8')) as unknown;
      return HybridSigningKeypair.fromSeedBundle(parsed);
    } finally {
      raw.fill(0);
    }
  } catch (err) {
    if ((err as NodeJS.ErrnoException).code !== 'ENOENT') {
      if (err instanceof PqcError) throw err;
      throw new PqcError('policy_violation', `Failed reading key file ${filePath}: ${(err as Error).message}`);
    }
    const kp = HybridSigningKeypair.generate();
    const encoded = JSON.stringify(kp.exportSeedBundle());
    writePrivateFileAtomic(filePath, encoded);
    return kp;
  }
}

function parsePersistedPolicyFloor(raw: unknown): PersistedPolicyFloor {
  if (!isPlainRecord(raw)) throw new PqcError('policy_violation', 'Corrupt persisted policy floor');
  const minProtocolVersion = parseSafeInt(raw.min_protocol_version, 'floor.min_protocol_version', 1, 0xffffffff);
  const minPolicySeq = parseSafeInt(raw.min_policy_seq, 'floor.min_policy_seq', 1);
  const ipcPolicy = parseWireIpcPolicy(raw.ipc_policy);
  return {
    min_protocol_version: minProtocolVersion,
    min_policy_seq: minPolicySeq,
    ipc_policy: ipcPolicy,
  };
}

function loadPersistedFloorIfExists(filePath: string): PersistedPolicyFloor | null {
  try {
    fs.lstatSync(filePath);
  } catch (err) {
    if ((err as NodeJS.ErrnoException).code === 'ENOENT') return null;
    throw new PqcError('policy_violation', `Cannot inspect policy floor ${filePath}: ${(err as Error).message}`);
  }
  const raw = readBoundedPrivateFile(filePath, MAX_POLICY_FILE_BYTES, true);
  try {
    return parsePersistedPolicyFloor(JSON.parse(raw.toString('utf8')));
  } catch (err) {
    if (err instanceof PqcError) throw err;
    throw new PqcError('policy_violation', `Corrupt persisted policy floor ${filePath}: ${(err as Error).message}`);
  }
}

function ratchetPersistedFloor(filePath: string, candidate: PersistedPolicyFloor): void {
  const prev = loadPersistedFloorIfExists(filePath);
  if (prev) {
    validateIpcPolicyFloor(prev.ipc_policy, candidate.ipc_policy);
    if (
      candidate.min_policy_seq <= prev.min_policy_seq &&
      candidate.min_protocol_version <= prev.min_protocol_version &&
      ipcPolicyRank(candidate.ipc_policy) <= ipcPolicyRank(prev.ipc_policy)
    ) {
      return;
    }
    const merged: PersistedPolicyFloor = {
      min_protocol_version: Math.max(prev.min_protocol_version, candidate.min_protocol_version),
      min_policy_seq: Math.max(prev.min_policy_seq, candidate.min_policy_seq),
      ipc_policy:
        ipcPolicyRank(candidate.ipc_policy) >= ipcPolicyRank(prev.ipc_policy)
          ? candidate.ipc_policy
          : prev.ipc_policy,
    };
    writePrivateFileAtomic(filePath, JSON.stringify(merged, null, 2) + '\n');
    return;
  }
  writePrivateFileAtomic(filePath, JSON.stringify(candidate, null, 2) + '\n');
}

export interface ProvisionedPqcStore {
  pqcDir: string;
  rootVk: SlhDsaRootVerifyingKey;
  serverAuthVk: HybridVerifyingKey;
  clientAuthVk: HybridVerifyingKey;
  manifest: SignedPolicyManifest;
  created: boolean;
}

/**
 * Provisions a complete `0700`/`0600` CNSA 2.0 PQC key and signed manifest store in `pqcDir`
 * if it does not yet exist; never overwrites an existing store.
 */
export function ensureProvisionedPqcStore(pqcDir: string = defaultPqcDir()): ProvisionedPqcStore {
  const rootKeyPath = path.join(pqcDir, 'root-key.json');
  const rootVkPath = path.join(pqcDir, 'root-vk.hex');
  const serverKeyPath = path.join(pqcDir, 'server-auth-key.json');
  const serverVkPath = path.join(pqcDir, 'server-auth-vk.json');
  const manifestPath = path.join(pqcDir, 'policy-manifest.json');
  const clientKeyPath = path.join(pqcDir, 'client-auth-key.json');
  const floorPath = path.join(pqcDir, 'policy-floor.json');

  if (fs.existsSync(manifestPath) || fs.existsSync(rootVkPath) || fs.existsSync(serverKeyPath)) {
    assertPrivateDir(pqcDir);
    const rootVkHex = readBoundedPrivateFile(rootVkPath, MAX_KEY_FILE_BYTES, false).toString('utf8');
    const rootVk = parseSlhDsaRootVerifyingKeyHex(rootVkHex);
    const serverKp = initOrLoadHybridSigningKeyFile(serverKeyPath);
    const clientKp = initOrLoadHybridSigningKeyFile(clientKeyPath);
    const manifestRaw = readBoundedPrivateFile(manifestPath, MAX_POLICY_FILE_BYTES, true);
    const manifest = parseSignedPolicyManifest(JSON.parse(manifestRaw.toString('utf8')));
    verifySignedPolicyManifest(manifest, cnsa2StrictFloor(), rootVk, 1);
    const res = {
      pqcDir,
      rootVk,
      serverAuthVk: serverKp.verifyingKey(),
      clientAuthVk: clientKp.verifyingKey(),
      manifest,
      created: false,
    };
    serverKp.destroy();
    clientKp.destroy();
    return res;
  }

  ensurePrivateDir(pqcDir);
  const lockPath = path.join(pqcDir, '.provision.lock');
  let lockFd: number | undefined;
  try {
    lockFd = fs.openSync(lockPath, fs.constants.O_WRONLY | fs.constants.O_CREAT | fs.constants.O_EXCL, 0o600);
  } catch (err) {
    if ((err as NodeJS.ErrnoException).code === 'EEXIST') {
      // Another process is provisioning concurrently; wait briefly and load.
      const deadline = Date.now() + 15_000;
      while (Date.now() < deadline && fs.existsSync(lockPath)) {
        Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 50);
      }
      if (fs.existsSync(manifestPath)) {
        return ensureProvisionedPqcStore(pqcDir);
      }
    }
    throw err;
  }

  const rootKp = SlhDsaRootKeypair.generate();
  const serverKp = HybridSigningKeypair.generate();
  const clientKp = HybridSigningKeypair.generate();
  try {
    const rootVk = rootKp.verifyingKey();
    const serverAuthVk = serverKp.verifyingKey();
    const clientAuthVk = clientKp.verifyingKey();
    const floor = cnsa2StrictFloor(1);
    const manifest = signPolicyManifest(
      {
        protocol_version: CURRENT_PROTOCOL_VERSION,
        policy_seq: 1,
        issued_at_ms: Date.now(),
        suite: CRYPTO_SUITE_CNSA2,
        aead: AEAD_PROFILE_AES256_GCM,
        hash: HASH_PROFILE_SHA384,
        ipc_policy: 'cnsa2_strict',
        floor,
        operational_signer: serverAuthVk,
        slh_dsa_root: rootVk,
        pinned_peer_auth_pk: serverAuthVk,
      },
      serverKp,
      rootKp,
    );

    writePrivateFileAtomic(rootKeyPath, JSON.stringify(rootKp.exportSeedBundle()) + '\n');
    writePrivateFileAtomic(rootVkPath, slhDsaRootVerifyingKeyHex(rootVk) + '\n');
    writePrivateFileAtomic(serverKeyPath, JSON.stringify(serverKp.exportSeedBundle()) + '\n');
    writePrivateFileAtomic(serverVkPath, JSON.stringify(serverAuthVk, null, 2) + '\n');
    writePrivateFileAtomic(manifestPath, JSON.stringify(manifest, null, 2) + '\n');
    writePrivateFileAtomic(clientKeyPath, JSON.stringify(clientKp.exportSeedBundle()) + '\n');
    ratchetPersistedFloor(floorPath, {
      min_protocol_version: CURRENT_PROTOCOL_VERSION,
      min_policy_seq: 1,
      ipc_policy: 'cnsa2_strict',
    });

    return {
      pqcDir,
      rootVk,
      serverAuthVk,
      clientAuthVk,
      manifest,
      created: true,
    };
  } finally {
    rootKp.destroy();
    serverKp.destroy();
    clientKp.destroy();
    if (lockFd !== undefined) {
      try { fs.closeSync(lockFd); } catch { /* ignore */ }
      try { fs.unlinkSync(lockPath); } catch { /* ignore */ }
    }
  }
}

/**
 * Adds a client `HybridVerifyingKey` to `pqcDir/authorized-clients.json` (`0600`) so the native host
 * enforces client-identity pinning in `Cnsa2Strict` mode.
 */
export function authorizeClientVerifyingKey(pqcDir: string, clientVk: HybridVerifyingKey): void {
  const parsedVk = parseHybridVerifyingKey(clientVk);
  ensurePrivateDir(pqcDir);
  const authFile = path.join(pqcDir, 'authorized-clients.json');
  const existing: HybridVerifyingKey[] = [];
  if (fs.existsSync(authFile)) {
    const raw = readBoundedPrivateFile(authFile, MAX_POLICY_FILE_BYTES, true);
    const decoded = JSON.parse(raw.toString('utf8')) as unknown;
    if (!Array.isArray(decoded)) {
      throw new PqcError('policy_violation', `Invalid authorized-clients.json at ${authFile}`);
    }
    for (const item of decoded) {
      existing.push(parseHybridVerifyingKey(item));
    }
  }
  if (!existing.some((vk) => hybridVerifyingKeysEqual(vk, parsedVk))) {
    existing.push(parsedVk);
  }
  writePrivateFileAtomic(authFile, JSON.stringify(existing, null, 2) + '\n');
}

function loadPinnedClientVks(pqcDir: string | null): HybridVerifyingKey[] | null {
  const envRaw = process.env.CHROME_CONTROLLER_PINNED_CLIENT_VKS?.trim();
  if (envRaw) {
    let parsed: unknown;
    try {
      parsed = JSON.parse(envRaw);
    } catch {
      throw new PqcError('policy_violation', 'Invalid CHROME_CONTROLLER_PINNED_CLIENT_VKS JSON');
    }
    const list = Array.isArray(parsed) ? parsed : [parsed];
    if (list.length === 0) {
      throw new PqcError('policy_violation', 'CHROME_CONTROLLER_PINNED_CLIENT_VKS cannot be empty');
    }
    return list.map(parseHybridVerifyingKey);
  }
  if (pqcDir) {
    const authFile = path.join(pqcDir, 'authorized-clients.json');
    if (fs.existsSync(authFile)) {
      const raw = readBoundedPrivateFile(authFile, MAX_POLICY_FILE_BYTES, true);
      const decoded = JSON.parse(raw.toString('utf8')) as unknown;
      if (!Array.isArray(decoded) || decoded.length === 0) {
        throw new PqcError('policy_violation', `Invalid or empty authorized-clients.json at ${authFile}`);
      }
      return decoded.map(parseHybridVerifyingKey);
    }
  }
  return null;
}

/** Resolves effective client PQC IPC configuration from environment and optional local PQC store. */
export function loadPqcClientConfig(pqcDirOverride?: string): PqcClientConfig {
  let policy: IpcTransportPolicy = 'cnsa2_strict';
  let explicitPolicy: IpcTransportPolicy | null = null;
  const rawPolicy = process.env.CHROME_CONTROLLER_IPC_POLICY;
  if (rawPolicy !== undefined && rawPolicy.trim() !== '') {
    policy = parseIpcPolicyFlag(rawPolicy);
    explicitPolicy = policy;
  }

  let pinnedRootVk: SlhDsaRootVerifyingKey | null = null;
  const rawRootHex = process.env.CHROME_CONTROLLER_ROOT_VK?.trim();
  if (rawRootHex) {
    pinnedRootVk = parseSlhDsaRootVerifyingKeyHex(rawRootHex);
  }

  let pinnedPeerAuthVk: HybridVerifyingKey | null = null;
  const rawPeerVk = process.env.CHROME_CONTROLLER_PEER_AUTH_VK?.trim();
  if (rawPeerVk) {
    try {
      pinnedPeerAuthVk = parseHybridVerifyingKey(JSON.parse(rawPeerVk));
    } catch (err) {
      if (err instanceof PqcError) throw err;
      throw new PqcError('policy_violation', 'Invalid CHROME_CONTROLLER_PEER_AUTH_VK JSON');
    }
  }

  let explicitMinSeq: number | null = null;
  const rawMinSeq = process.env.CHROME_CONTROLLER_MIN_POLICY_SEQ?.trim();
  if (rawMinSeq) {
    const seq = Number(rawMinSeq);
    if (!Number.isSafeInteger(seq) || seq < 1) {
      throw new PqcError('policy_violation', 'CHROME_CONTROLLER_MIN_POLICY_SEQ must be an integer >= 1');
    }
    explicitMinSeq = seq;
  }

  const envFloorPath = process.env.CHROME_CONTROLLER_POLICY_FLOOR_FILE?.trim() || null;
  const envManifestPath = process.env.CHROME_CONTROLLER_POLICY_MANIFEST?.trim() || null;
  const envClientKeyFile = process.env.CHROME_CONTROLLER_CLIENT_KEY_FILE?.trim() || null;

  const pqcDir = pqcDirOverride?.trim() || defaultPqcDir();
  const pqcDirExists = fs.existsSync(pqcDir);
  if (pqcDirExists) {
    assertPrivateDir(pqcDir);
    if (!pinnedRootVk) {
      const storeRootVk = path.join(pqcDir, 'root-vk.hex');
      if (fs.existsSync(storeRootVk)) {
        pinnedRootVk = parseSlhDsaRootVerifyingKeyHex(
          readBoundedPrivateFile(storeRootVk, MAX_KEY_FILE_BYTES, false).toString('utf8'),
        );
      }
    }
    if (!pinnedPeerAuthVk) {
      const storePeerVk = path.join(pqcDir, 'server-auth-vk.json');
      if (fs.existsSync(storePeerVk)) {
        const raw = readBoundedPrivateFile(storePeerVk, MAX_KEY_FILE_BYTES, false);
        pinnedPeerAuthVk = parseHybridVerifyingKey(JSON.parse(raw.toString('utf8')));
      }
    }
  }

  const floorFilePath = envFloorPath ?? (pqcDirExists ? path.join(pqcDir, 'policy-floor.json') : null);
  let persistedFloor: PersistedPolicyFloor | null = null;
  if (floorFilePath) {
    persistedFloor = loadPersistedFloorIfExists(floorFilePath);
  }

  const pqcControlsConfigured = Boolean(
    pinnedRootVk ||
      pinnedPeerAuthVk ||
      explicitMinSeq !== null ||
      envManifestPath ||
      envFloorPath ||
      (persistedFloor && persistedFloor.ipc_policy === 'cnsa2_strict'),
  );

  if (pqcControlsConfigured) {
    if (explicitPolicy === 'compatibility_local_unix') {
      throw new PqcError(
        'downgrade_rejected',
        'Cannot select compatibility-local-unix while PQC pins, policy manifest, or strict floor are active',
      );
    }
    policy = 'cnsa2_strict';
  }

  let minPolicySeq = explicitMinSeq ?? 1;
  const floor = cnsa2StrictFloor(minPolicySeq);
  if (persistedFloor) {
    validateIpcPolicyFloor(persistedFloor.ipc_policy, policy);
    if (persistedFloor.ipc_policy === 'cnsa2_strict') policy = 'cnsa2_strict';
    minPolicySeq = Math.max(minPolicySeq, persistedFloor.min_policy_seq);
    floor.min_policy_seq = minPolicySeq;
    floor.min_protocol_version = Math.max(floor.min_protocol_version, persistedFloor.min_protocol_version);
  }

  let effectiveFloor = floor;
  if (envManifestPath) {
    if (!pinnedRootVk) {
      throw new PqcError(
        'policy_violation',
        'CHROME_CONTROLLER_POLICY_MANIFEST requires pinned CHROME_CONTROLLER_ROOT_VK',
      );
    }
    if (explicitMinSeq === null) {
      throw new PqcError(
        'policy_violation',
        'CHROME_CONTROLLER_POLICY_MANIFEST requires explicit CHROME_CONTROLLER_MIN_POLICY_SEQ',
      );
    }
    const raw = readBoundedPrivateFile(envManifestPath, MAX_POLICY_FILE_BYTES, true);
    const manifest = parseSignedPolicyManifest(JSON.parse(raw.toString('utf8')));
    verifySignedPolicyManifest(manifest, floor, pinnedRootVk, explicitMinSeq);
    if (explicitPolicy === 'cnsa2_strict' && manifest.body.ipc_policy !== 'cnsa2_strict') {
      throw new PqcError('downgrade_rejected', 'Manifest attempted to downgrade IPC policy from cnsa2-strict');
    }
    if (persistedFloor) {
      validateIpcPolicyFloor(persistedFloor.ipc_policy, manifest.body.ipc_policy);
    }
    if (pinnedPeerAuthVk && manifest.body.pinned_peer_auth_pk) {
      if (!hybridVerifyingKeysEqual(manifest.body.pinned_peer_auth_pk, pinnedPeerAuthVk)) {
        throw new PqcError(
          'signature_invalid',
          'Manifest pinned_peer_auth_pk mismatches CHROME_CONTROLLER_PEER_AUTH_VK',
        );
      }
    } else if (!pinnedPeerAuthVk && manifest.body.pinned_peer_auth_pk) {
      pinnedPeerAuthVk = manifest.body.pinned_peer_auth_pk;
    }
    policy = manifest.body.ipc_policy;
    effectiveFloor = manifest.body.floor;
    minPolicySeq = manifest.body.policy_seq;
  }

  if (floorFilePath && (policy === 'cnsa2_strict' || envFloorPath !== null)) {
    ratchetPersistedFloor(floorFilePath, {
      min_protocol_version: effectiveFloor.min_protocol_version,
      min_policy_seq: minPolicySeq,
      ipc_policy: policy,
    });
  }

  let clientAuthKp: HybridSigningKeypair | null = null;
  if (policy === 'cnsa2_strict') {
    if (envClientKeyFile) {
      clientAuthKp = initOrLoadHybridSigningKeyFile(envClientKeyFile);
    } else if (pqcDirExists && fs.existsSync(path.join(pqcDir, 'client-auth-key.json'))) {
      clientAuthKp = initOrLoadHybridSigningKeyFile(path.join(pqcDir, 'client-auth-key.json'));
    } else {
      clientAuthKp = HybridSigningKeypair.generate();
    }
  }

  return {
    policy,
    floor: effectiveFloor,
    minPolicySeq,
    pinnedPeerAuthVk,
    pinnedRootVk,
    clientAuthKp,
    floorFilePath,
  };
}

/** Resolves effective server PQC IPC configuration for `NativeMessagingHost`. */
export function loadPqcServerConfig(pqcDirOverride?: string, autoProvision = false): PqcServerConfig {
  let policy: IpcTransportPolicy = 'cnsa2_strict';
  let explicitPolicy: IpcTransportPolicy | null = null;
  const rawPolicy = process.env.CHROME_CONTROLLER_IPC_POLICY;
  if (rawPolicy !== undefined && rawPolicy.trim() !== '') {
    policy = parseIpcPolicyFlag(rawPolicy);
    explicitPolicy = policy;
  }

  const envRootVkHex = process.env.CHROME_CONTROLLER_ROOT_VK?.trim() || null;
  const envServerKeyFile = process.env.CHROME_CONTROLLER_SERVER_KEY_FILE?.trim() || null;
  const envManifestPath = process.env.CHROME_CONTROLLER_POLICY_MANIFEST?.trim() || null;
  const envFloorPath = process.env.CHROME_CONTROLLER_POLICY_FLOOR_FILE?.trim() || null;
  const envMinSeqRaw = process.env.CHROME_CONTROLLER_MIN_POLICY_SEQ?.trim() || null;

  let rootVk: SlhDsaRootVerifyingKey | null = envRootVkHex
    ? parseSlhDsaRootVerifyingKeyHex(envRootVkHex)
    : null;

  const pqcDir = pqcDirOverride?.trim() || defaultPqcDir();
  const hasExplicitServerFiles = Boolean(envServerKeyFile || envManifestPath);

  if (explicitPolicy === 'compatibility_local_unix') {
    const serverFloor = fs.existsSync(pqcDir)
      ? loadPersistedFloorIfExists(path.join(pqcDir, 'policy-floor.json'))
      : null;
    const pqcDirHasState =
      fs.existsSync(pqcDir) &&
      ((serverFloor !== null && serverFloor.ipc_policy === 'cnsa2_strict') ||
        fs.existsSync(path.join(pqcDir, 'root-vk.hex')) ||
        fs.existsSync(path.join(pqcDir, 'policy-manifest.json')));
    if (hasExplicitServerFiles || rootVk || envFloorPath || envMinSeqRaw || pqcDirHasState) {
      throw new PqcError(
        'downgrade_rejected',
        'Cannot select compatibility-local-unix while PQC keys, pins, manifests, or floor are configured',
      );
    }
    return {
      policy: 'compatibility_local_unix',
      floor: cnsa2StrictFloor(),
      serverAuthKp: null,
      policyManifest: null,
      pinnedClientVks: null,
      rootVk: null,
    };
  }

  if (autoProvision && !hasExplicitServerFiles && !fs.existsSync(path.join(pqcDir, 'server-auth-key.json'))) {
    ensureProvisionedPqcStore(pqcDir);
  }

  const pqcDirExists = fs.existsSync(pqcDir);
  if (pqcDirExists) assertPrivateDir(pqcDir);

  if (!rootVk && pqcDirExists && fs.existsSync(path.join(pqcDir, 'root-vk.hex'))) {
    rootVk = parseSlhDsaRootVerifyingKeyHex(
      readBoundedPrivateFile(path.join(pqcDir, 'root-vk.hex'), MAX_KEY_FILE_BYTES, false).toString('utf8'),
    );
  }

  let serverAuthKp: HybridSigningKeypair;
  if (envServerKeyFile) {
    serverAuthKp = initOrLoadHybridSigningKeyFile(envServerKeyFile);
  } else if (pqcDirExists && fs.existsSync(path.join(pqcDir, 'server-auth-key.json'))) {
    serverAuthKp = initOrLoadHybridSigningKeyFile(path.join(pqcDir, 'server-auth-key.json'));
  } else {
    serverAuthKp = HybridSigningKeypair.generate();
  }

  const floor = cnsa2StrictFloor(envMinSeqRaw ? parseSafeInt(Number(envMinSeqRaw), 'min_policy_seq', 1) : 1);
  const floorPath = envFloorPath ?? (pqcDirExists ? path.join(pqcDir, 'policy-floor.json') : null);
  if (floorPath) {
    const pf = loadPersistedFloorIfExists(floorPath);
    if (pf) {
      validateIpcPolicyFloor(pf.ipc_policy, policy);
      floor.min_policy_seq = Math.max(floor.min_policy_seq, pf.min_policy_seq);
      floor.min_protocol_version = Math.max(floor.min_protocol_version, pf.min_protocol_version);
    }
  }

  let policyManifest: SignedPolicyManifest | null = null;
  const manifestPath =
    envManifestPath ??
    (pqcDirExists && fs.existsSync(path.join(pqcDir, 'policy-manifest.json'))
      ? path.join(pqcDir, 'policy-manifest.json')
      : null);

  if (manifestPath) {
    if (!rootVk) {
      throw new PqcError('policy_violation', 'Policy manifest requires pinned root verifying key');
    }
    const raw = readBoundedPrivateFile(manifestPath, MAX_POLICY_FILE_BYTES, true);
    policyManifest = parseSignedPolicyManifest(JSON.parse(raw.toString('utf8')));
    verifySignedPolicyManifest(policyManifest, floor, rootVk, floor.min_policy_seq);
    if (policyManifest.body.ipc_policy !== 'cnsa2_strict') {
      throw new PqcError('downgrade_rejected', 'Server policy manifest must enforce cnsa2-strict');
    }
    if (
      policyManifest.body.pinned_peer_auth_pk &&
      !hybridVerifyingKeysEqual(policyManifest.body.pinned_peer_auth_pk, serverAuthKp.verifyingKey())
    ) {
      throw new PqcError('signature_invalid', 'Server keypair does not match policy manifest pinned_peer_auth_pk');
    }
  }

  if (floorPath) {
    ratchetPersistedFloor(floorPath, {
      min_protocol_version: floor.min_protocol_version,
      min_policy_seq: policyManifest ? Math.max(floor.min_policy_seq, policyManifest.body.policy_seq) : floor.min_policy_seq,
      ipc_policy: policy,
    });
  }

  const pinnedClientVks = loadPinnedClientVks(pqcDirExists ? pqcDir : null);

  return {
    policy,
    floor,
    serverAuthKp,
    policyManifest,
    pinnedClientVks,
    rootVk,
  };
}
