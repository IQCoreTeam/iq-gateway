import { createPublicKey, verify } from "node:crypto";
import { lstat, readFile, rm } from "node:fs/promises";
import { resolve, sep } from "node:path";
import { BorshInstructionCoder } from "@coral-xyz/anchor";
import { contract } from "@iqlabs-official/solana-sdk";
import type { VersionedTransactionResponse } from "@solana/web3.js";
import bs58 from "bs58";
import type { Priority } from "../rpc-queue";
import { isValidPublicKey } from "../../utils";

export const IQLABS_PROGRAM_ID = "9KLLchQVJpGkw4jPuUmnvqESdR7mtNCYr3qS4iQLabs";
export const COMPUTE_BUDGET_PROGRAM_ID = "ComputeBudget111111111111111111111111111111";
export const POST_CHUNK_DISCRIMINATOR = Uint8Array.from([209, 8, 101, 123, 165, 205, 108, 54]);
export const MAX_TX_V1_SIZE = 4096;
export const MAX_LEGACY_TX_SIZE = 1232;
export const SIGS_FOR_ADDRESS_PAGE_SIZE = 1000;
export const SIGS_FOR_ADDRESS_EXTRA_PAGES = 2;
export const STATUS_BATCH_SIZE = 200;

const V1_VERSION_BYTE = 0x81;
const V0_MESSAGE_PREFIX = 0x80;
const CONFIG_BIT_PRIORITY_FEE = 0x3;
const MAX_ACCOUNTS = 64;
const MAX_INSTRUCTIONS = 64;
const SIGNATURE_LEN = 64;
const MAX_STAGED_CHUNKS = 100_000;
const ED25519_SPKI_PREFIX = Buffer.from("302a300506032b6570032100", "hex");
const ALLOWED_PROGRAMS = new Set([IQLABS_PROGRAM_ID, COMPUTE_BUDGET_PROGRAM_ID]);
const CODE_IN_INSTRUCTION_NAMES = new Set([
  "user_inventory_code_in",
  "user_inventory_code_in_for_free",
  "db_code_in",
  "db_instruction_code_in",
  "wallet_connection_code_in",
]);

const instructionCoder = new BorshInstructionCoder(contract.IQ_IDL);
const utf8Decoder = new TextDecoder("utf-8", { fatal: true });

export interface VerifiedStagedChunkTx {
  format: "v1" | "legacy";
  txSig: string;
  feePayer: string;
  userPubkey: string;
  sessionPda: string;
  index: number;
  chunk: string;
  method: number;
  decodeBreak: number;
}

export interface FinalizedSessionPointer {
  sessionPda: string;
  totalChunks: number;
  writerPubkey: string;
  metadata: string;
}

export interface SignatureStatusLike {
  err: unknown;
  confirmationStatus?: string | null;
}

export interface ConfirmedSignatureInfoLike extends SignatureStatusLike {
  signature: string;
}

export interface StagedIngestRpc {
  getTransaction(
    sig: string,
    priority?: Priority,
  ): Promise<VersionedTransactionResponse | null>;
  getSignaturesForAddress?(
    address: string,
    options?: { limit?: number; before?: string },
    priority?: Priority,
  ): Promise<ConfirmedSignatureInfoLike[]>;
  getSignatureStatuses(
    sigs: string[],
    priority?: Priority,
  ): Promise<Array<SignatureStatusLike | null>>;
}

export interface StagedMediaResult {
  body: unknown;
  chunks: readonly string[];
  metadata: string;
  sessionPda: string;
  writerPubkey: string;
  totalChunks: number;
  sigAddressPages: number;
  statusBatches: number;
  cleanup: () => Promise<void>;
}

export class StagedVerifyError extends Error {
  readonly kind: "malformed" | "tampered" | "mismatch" | "unlanded";
  constructor(kind: "malformed" | "tampered" | "mismatch" | "unlanded", message: string) {
    super(message);
    this.name = "StagedVerifyError";
    this.kind = kind;
  }
}

const stagedStats = {
  attempts: 0,
  verified: 0,
  fallbacks: 0,
  missingChunkFallbacks: 0,
  rejectedTampered: 0,
  rejectedMismatch: 0,
  rejectedUnlanded: 0,
  totalChunksVerified: 0,
  totalSigAddressPages: 0,
  totalStatusBatches: 0,
  getTransactionChunkReads: 0,
};

export function getStagedChunkDir(): string | null {
  const dir = process.env.IQ_STAGED_CHUNK_DIR?.trim();
  return dir && dir.length > 0 ? dir : null;
}

export function getStagedIngestStats() {
  return {
    enabled: getStagedChunkDir() !== null,
    ...stagedStats,
  };
}

export function resetStagedIngestStats(): void {
  stagedStats.attempts = 0;
  stagedStats.verified = 0;
  stagedStats.fallbacks = 0;
  stagedStats.missingChunkFallbacks = 0;
  stagedStats.rejectedTampered = 0;
  stagedStats.rejectedMismatch = 0;
  stagedStats.rejectedUnlanded = 0;
  stagedStats.totalChunksVerified = 0;
  stagedStats.totalSigAddressPages = 0;
  stagedStats.totalStatusBatches = 0;
  stagedStats.getTransactionChunkReads = 0;
}

function readShortU16(bytes: Uint8Array, state: { offset: number }): number {
  if (state.offset >= bytes.length) {
    throw new StagedVerifyError("malformed", "truncated short_u16");
  }
  const b0 = bytes[state.offset++];
  if (b0 < 0x80) return b0;

  if (state.offset >= bytes.length) {
    throw new StagedVerifyError("malformed", "truncated short_u16 byte 1");
  }
  const b1 = bytes[state.offset++];
  if (b1 === 0) {
    throw new StagedVerifyError("malformed", "non-canonical short_u16");
  }
  if (b1 < 0x80) return (b0 & 0x7f) | (b1 << 7);

  if (state.offset >= bytes.length) {
    throw new StagedVerifyError("malformed", "truncated short_u16 byte 2");
  }
  const b2 = bytes[state.offset++];
  if (b2 === 0 || b2 > 0x03) {
    throw new StagedVerifyError("malformed", "non-canonical or overflowing short_u16");
  }
  return (b0 & 0x7f) | ((b1 & 0x7f) << 7) | (b2 << 14);
}

function popcount32(x: number): number {
  let v = x >>> 0;
  let c = 0;
  while (v !== 0) {
    c += v & 1;
    v >>>= 1;
  }
  return c;
}

function verifyEd25519Signatures(
  accountKeys: Uint8Array[],
  signaturesBytes: Uint8Array,
  numRequiredSignatures: number,
  messageBytes: Uint8Array,
): void {
  for (let s = 0; s < numRequiredSignatures; s++) {
    const pubkey = accountKeys[s];
    const sig = signaturesBytes.subarray(s * SIGNATURE_LEN, (s + 1) * SIGNATURE_LEN);
    let keyObj;
    try {
      keyObj = createPublicKey({
        key: Buffer.concat([ED25519_SPKI_PREFIX, pubkey]),
        format: "der",
        type: "spki",
      });
    } catch {
      throw new StagedVerifyError("tampered", `signer ${s} public key is not valid Ed25519`);
    }
    const ok = verify(null, messageBytes, keyObj, sig);
    if (!ok) {
      throw new StagedVerifyError("tampered", `Ed25519 signature ${s} verification failed`);
    }
  }
}

interface ParsedInstruction {
  progIdx: number;
  acctIndices: Uint8Array;
  data: Uint8Array;
}

function extractPostChunkInstruction(
  accountKeys: Uint8Array[],
  numRequiredSignatures: number,
  instructions: ParsedInstruction[],
): {
  userPubkey: string;
  sessionPda: string;
  index: number;
  chunk: string;
  method: number;
  decodeBreak: number;
} {
  const accountB58 = accountKeys.map((k) => bs58.encode(k));
  let matched: {
    userPubkey: string;
    sessionPda: string;
    index: number;
    chunk: string;
    method: number;
    decodeBreak: number;
  } | null = null;

  for (const ix of instructions) {
    const programId = accountB58[ix.progIdx];
    if (!ALLOWED_PROGRAMS.has(programId)) {
      throw new StagedVerifyError("mismatch", `disallowed program ${programId} in staged tx`);
    }
    if (programId !== IQLABS_PROGRAM_ID) continue;
    if (ix.data.length < 18) continue;

    let discMatch = true;
    for (let i = 0; i < 8; i++) {
      if (ix.data[i] !== POST_CHUNK_DISCRIMINATOR[i]) {
        discMatch = false;
        break;
      }
    }
    if (!discMatch) continue;

    if (ix.acctIndices.length < 2) {
      throw new StagedVerifyError("malformed", "post_chunk missing user/session accounts");
    }
    const userIdx = ix.acctIndices[0];
    const sessionIdx = ix.acctIndices[1];
    if (userIdx >= numRequiredSignatures) {
      throw new StagedVerifyError("mismatch", "post_chunk user account is not a tx signer");
    }

    const view = new DataView(ix.data.buffer, ix.data.byteOffset, ix.data.byteLength);
    const index = view.getUint32(8, true);
    const chunkLen = view.getUint32(12, true);
    if (16 + chunkLen + 2 !== ix.data.length) {
      throw new StagedVerifyError("malformed", "post_chunk Borsh length mismatch");
    }

    let chunk: string;
    try {
      chunk = utf8Decoder.decode(ix.data.subarray(16, 16 + chunkLen));
    } catch {
      throw new StagedVerifyError("malformed", "post_chunk payload is invalid UTF-8");
    }
    const method = ix.data[16 + chunkLen];
    const decodeBreak = ix.data[17 + chunkLen];

    if (matched !== null) {
      throw new StagedVerifyError("malformed", "multiple post_chunk instructions in one staged tx");
    }
    matched = {
      userPubkey: accountB58[userIdx],
      sessionPda: accountB58[sessionIdx],
      index,
      chunk,
      method,
      decodeBreak,
    };
  }

  if (!matched) {
    throw new StagedVerifyError("mismatch", "staged tx contains no IQLabs post_chunk instruction");
  }
  return matched;
}

/**
 * Strictly parse a raw signed Solana wire transaction (SIMD-0296/0385 txv1 0x81
 * OR legacy < 0x80), cryptographically verify every Ed25519 signature over the
 * exact serialized message bytes via node:crypto, enforce the IQLabs program
 * allowlist, and extract the post_chunk instruction payload.
 */
export function parseAndVerifyStagedChunkTx(raw: Uint8Array): VerifiedStagedChunkTx {
  if (raw.length === 0 || raw.length > MAX_TX_V1_SIZE) {
    throw new StagedVerifyError("malformed", `invalid raw tx length ${raw.length}`);
  }

  const first = raw[0];
  let format: "v1" | "legacy";
  let numRequiredSignatures: number;
  let accountKeys: Uint8Array[];
  let instructions: ParsedInstruction[];
  let messageBytes: Uint8Array;
  let signaturesBytes: Uint8Array;

  if (first === V1_VERSION_BYTE) {
    format = "v1";
    if (raw.length < 42) {
      throw new StagedVerifyError("malformed", "txv1 truncated header");
    }
    numRequiredSignatures = raw[1];
    const numReadonlySigned = raw[2];
    const numReadonlyUnsigned = raw[3];
    if (numRequiredSignatures === 0) {
      throw new StagedVerifyError("malformed", "txv1 zero required signatures");
    }

    const view = new DataView(raw.buffer, raw.byteOffset, raw.byteLength);
    const configMask = view.getUint32(4, true);
    const feeBits = configMask & CONFIG_BIT_PRIORITY_FEE;
    if (feeBits !== 0 && feeBits !== CONFIG_BIT_PRIORITY_FEE) {
      throw new StagedVerifyError("malformed", "txv1 invalid priority fee config mask");
    }
    if ((configMask & ~0x1f) !== 0) {
      throw new StagedVerifyError("malformed", "txv1 unknown config mask bits");
    }

    const numInstructions = raw[40];
    const numAccounts = raw[41];
    if (numAccounts > MAX_ACCOUNTS || numInstructions > MAX_INSTRUCTIONS) {
      throw new StagedVerifyError("malformed", "txv1 account/instruction count exceeds 64");
    }
    if (numRequiredSignatures > numAccounts) {
      throw new StagedVerifyError("malformed", "txv1 required signatures exceed account count");
    }
    if (numReadonlySigned >= numRequiredSignatures) {
      throw new StagedVerifyError("malformed", "txv1 fee payer must be writable signer");
    }
    if (numReadonlyUnsigned > numAccounts - numRequiredSignatures) {
      throw new StagedVerifyError("malformed", "txv1 readonly unsigned exceeds unsigned accounts");
    }

    let offset = 42;
    const accountsEnd = offset + numAccounts * 32;
    if (accountsEnd > raw.length) {
      throw new StagedVerifyError("malformed", "txv1 truncated account keys");
    }
    accountKeys = [];
    for (let i = 0; i < numAccounts; i++) {
      accountKeys.push(raw.subarray(offset + i * 32, offset + (i + 1) * 32));
    }
    offset = accountsEnd;

    const configBytesLen = popcount32(configMask) * 4;
    if (offset + configBytesLen > raw.length) {
      throw new StagedVerifyError("malformed", "txv1 truncated config values");
    }
    offset += configBytesLen;

    const ixHeadersLen = numInstructions * 4;
    if (offset + ixHeadersLen > raw.length) {
      throw new StagedVerifyError("malformed", "txv1 truncated instruction headers");
    }
    const ixHeadersStart = offset;
    offset += ixHeadersLen;

    instructions = [];
    for (let i = 0; i < numInstructions; i++) {
      const hOff = ixHeadersStart + i * 4;
      const progIdx = raw[hOff];
      const acctCount = raw[hOff + 1];
      const dataLen = view.getUint16(hOff + 2, true);
      if (progIdx >= numAccounts) {
        throw new StagedVerifyError("malformed", "txv1 instruction program index out of bounds");
      }
      if (offset + acctCount + dataLen > raw.length) {
        throw new StagedVerifyError("malformed", "txv1 truncated instruction payload");
      }
      const acctIndices = raw.subarray(offset, offset + acctCount);
      for (let j = 0; j < acctIndices.length; j++) {
        if (acctIndices[j] >= numAccounts) {
          throw new StagedVerifyError("malformed", "txv1 instruction account index out of bounds");
        }
      }
      const data = raw.subarray(offset + acctCount, offset + acctCount + dataLen);
      offset += acctCount + dataLen;
      instructions.push({ progIdx, acctIndices, data });
    }

    const sigsLen = numRequiredSignatures * SIGNATURE_LEN;
    if (offset + sigsLen !== raw.length) {
      throw new StagedVerifyError("malformed", "txv1 signature section size mismatch");
    }
    messageBytes = raw.subarray(0, offset);
    signaturesBytes = raw.subarray(offset);
  } else if (first < V0_MESSAGE_PREFIX) {
    format = "legacy";
    const state = { offset: 0 };
    const sigCount = readShortU16(raw, state);
    if (sigCount === 0) {
      throw new StagedVerifyError("malformed", "legacy tx zero signatures");
    }
    const sigStart = state.offset;
    const msgStart = sigStart + sigCount * SIGNATURE_LEN;
    if (msgStart >= raw.length) {
      throw new StagedVerifyError("malformed", "legacy truncated signatures");
    }
    signaturesBytes = raw.subarray(sigStart, msgStart);
    messageBytes = raw.subarray(msgStart);
    state.offset = msgStart;

    if (raw[state.offset] === V0_MESSAGE_PREFIX) {
      throw new StagedVerifyError("mismatch", "v0 ALT transactions are unsupported");
    }
    if (raw[state.offset] > V0_MESSAGE_PREFIX) {
      throw new StagedVerifyError("malformed", "unsupported versioned message prefix");
    }
    if (raw.length > MAX_LEGACY_TX_SIZE) {
      throw new StagedVerifyError("malformed", "legacy tx exceeds 1232 byte limit");
    }
    if (state.offset + 3 > raw.length) {
      throw new StagedVerifyError("malformed", "legacy truncated message header");
    }
    numRequiredSignatures = raw[state.offset++];
    const numReadonlySigned = raw[state.offset++];
    const numReadonlyUnsigned = raw[state.offset++];
    if (numRequiredSignatures !== sigCount) {
      throw new StagedVerifyError("malformed", "legacy signature count mismatch");
    }
    if (numReadonlySigned >= numRequiredSignatures) {
      throw new StagedVerifyError("malformed", "legacy fee payer must be writable signer");
    }

    const numAccounts = readShortU16(raw, state);
    if (numAccounts < sigCount) {
      throw new StagedVerifyError("malformed", "legacy account count smaller than signers");
    }
    if (numReadonlyUnsigned > numAccounts - sigCount) {
      throw new StagedVerifyError("malformed", "legacy readonly unsigned exceeds unsigned accounts");
    }
    const accountsEnd = state.offset + numAccounts * 32;
    if (accountsEnd + 32 > raw.length) {
      throw new StagedVerifyError("malformed", "legacy truncated accounts or blockhash");
    }
    accountKeys = [];
    for (let i = 0; i < numAccounts; i++) {
      accountKeys.push(raw.subarray(state.offset + i * 32, state.offset + (i + 1) * 32));
    }
    state.offset = accountsEnd + 32; // skip recent blockhash

    const numInstructions = readShortU16(raw, state);
    instructions = [];
    for (let i = 0; i < numInstructions; i++) {
      if (state.offset >= raw.length) {
        throw new StagedVerifyError("malformed", "legacy truncated instruction");
      }
      const progIdx = raw[state.offset++];
      if (progIdx >= numAccounts) {
        throw new StagedVerifyError("malformed", "legacy program index out of bounds");
      }
      const acctLen = readShortU16(raw, state);
      if (state.offset + acctLen > raw.length) {
        throw new StagedVerifyError("malformed", "legacy truncated instruction accounts");
      }
      const acctIndices = raw.subarray(state.offset, state.offset + acctLen);
      for (let j = 0; j < acctIndices.length; j++) {
        if (acctIndices[j] >= numAccounts) {
          throw new StagedVerifyError("malformed", "legacy account index out of bounds");
        }
      }
      state.offset += acctLen;

      const dataLen = readShortU16(raw, state);
      if (state.offset + dataLen > raw.length) {
        throw new StagedVerifyError("malformed", "legacy truncated instruction data");
      }
      const data = raw.subarray(state.offset, state.offset + dataLen);
      state.offset += dataLen;
      instructions.push({ progIdx, acctIndices, data });
    }
    if (state.offset !== raw.length) {
      throw new StagedVerifyError("malformed", "legacy tx has trailing bytes");
    }
  } else {
    throw new StagedVerifyError("malformed", `unsupported leading byte 0x${first.toString(16)}`);
  }

  // Cryptographically verify every Ed25519 signature before trusting any payload byte.
  verifyEd25519Signatures(accountKeys, signaturesBytes, numRequiredSignatures, messageBytes);

  const postChunk = extractPostChunkInstruction(accountKeys, numRequiredSignatures, instructions);
  const txSig = bs58.encode(signaturesBytes.subarray(0, SIGNATURE_LEN));
  const feePayer = bs58.encode(accountKeys[0]);

  return {
    format,
    txSig,
    feePayer,
    userPubkey: postChunk.userPubkey,
    sessionPda: postChunk.sessionPda,
    index: postChunk.index,
    chunk: postChunk.chunk,
    method: postChunk.method,
    decodeBreak: postChunk.decodeBreak,
  };
}

function parsePositiveInt(val: unknown): number | null {
  if (typeof val === "number" && Number.isInteger(val) && val > 0) return val;
  if (typeof val === "string" && /^\d+$/.test(val)) {
    const n = Number.parseInt(val, 10);
    return Number.isSafeInteger(n) && n > 0 ? n : null;
  }
  if (val && typeof val === "object" && "toNumber" in val && typeof (val as { toNumber: () => number }).toNumber === "function") {
    try {
      const n = (val as { toNumber: () => number }).toNumber();
      return Number.isSafeInteger(n) && n > 0 ? n : null;
    } catch {
      return null;
    }
  }
  return null;
}

/**
 * Extract the canonical (sessionPda, totalChunks, writerPubkey, metadata) from a
 * confirmed/finalized on-chain code_in transaction (e.g. user_inventory_code_in).
 */
export function extractFinalizedSessionPointer(
  tx: VersionedTransactionResponse,
): FinalizedSessionPointer | null {
  if (!tx || tx.meta?.err !== null) return null;

  const message = tx.transaction.message;
  const accountKeys = message.getAccountKeys();
  const writerPubkey = accountKeys.get(0)?.toBase58();
  if (!writerPubkey || !isValidPublicKey(writerPubkey)) return null;

  for (const ix of message.compiledInstructions) {
    const programId = accountKeys.get(ix.programIdIndex)?.toBase58();
    if (programId !== IQLABS_PROGRAM_ID) continue;

    let decoded: ReturnType<typeof instructionCoder.decode>;
    try {
      decoded = instructionCoder.decode(Buffer.from(ix.data));
    } catch {
      continue;
    }
    if (!decoded || !CODE_IN_INSTRUCTION_NAMES.has(decoded.name)) continue;

    const userAccount = accountKeys.get(ix.accountKeyIndexes[0])?.toBase58();
    if (userAccount !== writerPubkey) return null;

    const data = decoded.data as {
      on_chain_path?: unknown;
      metadata?: unknown;
      session?: { seq?: unknown; total_chunks?: unknown } | null;
    };
    const onChainPath = typeof data.on_chain_path === "string" ? data.on_chain_path : "";
    const metadata = typeof data.metadata === "string" ? data.metadata : "";
    if (!isValidPublicKey(onChainPath)) return null;

    // All 5 code_in instructions place the optional session PDA at account index 4.
    if (ix.accountKeyIndexes.length > 4) {
      const sessionAccount = accountKeys.get(ix.accountKeyIndexes[4])?.toBase58();
      if (sessionAccount && sessionAccount !== IQLABS_PROGRAM_ID && sessionAccount !== onChainPath) {
        return null;
      }
    }

    const sessionTotal = data.session ? parsePositiveInt(data.session.total_chunks) : null;
    let metaTotal: number | null = null;
    try {
      const parsedMeta = JSON.parse(metadata) as { total_chunks?: unknown };
      metaTotal = parsePositiveInt(parsedMeta?.total_chunks);
    } catch {
      // metadata is not required to be JSON when SessionFinalize supplies total_chunks
    }

    if (sessionTotal !== null && metaTotal !== null && sessionTotal !== metaTotal) {
      return null;
    }
    const totalChunks = sessionTotal ?? metaTotal;
    if (totalChunks === null || totalChunks > MAX_STAGED_CHUNKS) return null;

    return {
      sessionPda: onChainPath,
      totalChunks,
      writerPubkey,
      metadata,
    };
  }

  return null;
}

function chunksStartWithDataUrl(chunks: readonly string[]): boolean {
  const prefix = "data:";
  let matched = 0;
  for (let i = 0; i < chunks.length && matched < prefix.length; i++) {
    const chunk = chunks[i];
    for (let j = 0; j < chunk.length && matched < prefix.length; j++) {
      if (chunk.charCodeAt(j) !== prefix.charCodeAt(matched)) return false;
      matched++;
    }
  }
  return matched === prefix.length;
}

function firstNonWhitespaceChar(chunks: readonly string[]): string {
  for (let i = 0; i < chunks.length; i++) {
    const chunk = chunks[i];
    for (let j = 0; j < chunk.length; j++) {
      const ch = chunk[j];
      if (ch !== " " && ch !== "\t" && ch !== "\n" && ch !== "\r") return ch;
    }
  }
  return "";
}

function normalizeStagedMediaBody(chunks: readonly string[]): unknown {
  if (chunksStartWithDataUrl(chunks)) return chunks;
  if (firstNonWhitespaceChar(chunks) === "{") {
    try {
      const parsed = JSON.parse(chunks.join(""));
      if (parsed && typeof parsed === "object" && !Array.isArray(parsed)) {
        const rec = parsed as Record<string, unknown>;
        return rec.body ?? rec.data;
      }
    } catch {
      // non-JSON raw payload falls through to streamMediaToDisk
    }
  }
  return chunks;
}

function isConfirmedStatus(
  st: { err: unknown; confirmationStatus?: string | null } | null | undefined,
): boolean {
  return (
    st !== null &&
    st !== undefined &&
    st.err === null &&
    (st.confirmationStatus === "confirmed" || st.confirmationStatus === "finalized")
  );
}

/**
 * Cryptographically Verified Staged Ingest (Zero getTransaction chunk reads).
 *
 * Returns null (signaling clean fallback to chain.readSingleRow) whenever:
 * - IQ_STAGED_CHUNK_DIR is unset
 * - srcSig is missing, errored, or not a finalized session pointer
 * - any staged chunk file 0.tx..(totalChunks-1).tx is missing
 * - any staged chunk fails Ed25519 signature verification, program/writer/session/index binding
 * - any chunk txSig is unlanded, errored, or below confirmed in getSignaturesForAddress / getSignatureStatuses
 */
export async function tryReadVerifiedStagedMedia(
  srcSig: string,
  rpc: StagedIngestRpc,
  options?: { stageDir?: string | null; priority?: Priority },
): Promise<StagedMediaResult | null> {
  const stageDir = options?.stageDir !== undefined ? options.stageDir : getStagedChunkDir();
  if (!stageDir) return null;

  stagedStats.attempts++;
  const priority = options?.priority ?? "interactive";

  // Step (a): Fetch ONLY the single finalized srcSig tx (1 getTransaction call).
  const srcTx = await rpc.getTransaction(srcSig, priority);
  if (!srcTx) {
    stagedStats.fallbacks++;
    return null;
  }
  const pointer = extractFinalizedSessionPointer(srcTx);
  if (!pointer) {
    stagedStats.fallbacks++;
    return null;
  }

  // Step (b): Verify sessionDir and all 0.tx .. (totalChunks-1).tx exist safely inside stageDir.
  const rootResolved = resolve(stageDir);
  const sessionDir = resolve(rootResolved, pointer.sessionPda);
  if (!sessionDir.startsWith(rootResolved + sep)) {
    stagedStats.rejectedMismatch++;
    stagedStats.fallbacks++;
    return null;
  }
  try {
    const dirSt = await lstat(sessionDir);
    if (!dirSt.isDirectory() || dirSt.isSymbolicLink()) {
      stagedStats.missingChunkFallbacks++;
      stagedStats.fallbacks++;
      return null;
    }
  } catch {
    stagedStats.missingChunkFallbacks++;
    stagedStats.fallbacks++;
    return null;
  }

  const chunkPaths: string[] = new Array(pointer.totalChunks);
  for (let i = 0; i < pointer.totalChunks; i++) {
    const filePath = resolve(sessionDir, `${i}.tx`);
    if (!filePath.startsWith(sessionDir + sep)) {
      stagedStats.rejectedMismatch++;
      stagedStats.fallbacks++;
      return null;
    }
    try {
      const st = await lstat(filePath);
      if (!st.isFile() || st.isSymbolicLink() || st.size <= 0 || st.size > MAX_TX_V1_SIZE) {
        stagedStats.missingChunkFallbacks++;
        stagedStats.fallbacks++;
        return null;
      }
    } catch {
      stagedStats.missingChunkFallbacks++;
      stagedStats.fallbacks++;
      return null;
    }
    chunkPaths[i] = filePath;
  }

  // Step (c): Parse and cryptographically verify every staged chunk tx on disk.
  const txSigs: string[] = new Array(pointer.totalChunks);
  const chunks: string[] = new Array(pointer.totalChunks);

  for (let i = 0; i < pointer.totalChunks; i++) {
    let raw: Buffer;
    try {
      raw = await readFile(chunkPaths[i]);
    } catch {
      stagedStats.missingChunkFallbacks++;
      stagedStats.fallbacks++;
      return null;
    }

    let verified: VerifiedStagedChunkTx;
    try {
      verified = parseAndVerifyStagedChunkTx(raw);
    } catch (err) {
      if (err instanceof StagedVerifyError && err.kind === "mismatch") {
        stagedStats.rejectedMismatch++;
      } else {
        stagedStats.rejectedTampered++;
      }
      stagedStats.fallbacks++;
      console.warn(
        `[media:staged] REJECTED src=${srcSig.slice(0, 12)}... chunk=${i}: ${err instanceof Error ? err.message : String(err)}`,
      );
      return null;
    }

    if (
      verified.feePayer !== pointer.writerPubkey ||
      verified.userPubkey !== pointer.writerPubkey ||
      verified.sessionPda !== pointer.sessionPda ||
      verified.index !== i
    ) {
      stagedStats.rejectedMismatch++;
      stagedStats.fallbacks++;
      console.warn(
        `[media:staged] REJECTED mismatch src=${srcSig.slice(0, 12)}... chunk=${i} (feePayer=${verified.feePayer}, session=${verified.sessionPda}, index=${verified.index})`,
      );
      return null;
    }

    txSigs[i] = verified.txSig;
    chunks[i] = verified.chunk;
  }

  // Step (d): Confirm ALL totalChunks txSigs landed on sessionPda on Solana.
  // Fast-path: page getSignaturesForAddress(sessionPda, { limit: 1000 }) up to
  // ceil(totalChunks / 1000) + 2 pages (ZERO getTransaction chunk reads).
  // Any txSig not confirmed in that bounded window falls back automatically to
  // batched getSignatureStatuses (200/batch) before concluding unlanded.
  const remaining = new Set<string>(txSigs);
  let sigAddressPages = 0;
  let statusBatches = 0;

  if (typeof rpc.getSignaturesForAddress === "function") {
    const maxPages =
      Math.ceil(pointer.totalChunks / SIGS_FOR_ADDRESS_PAGE_SIZE) + SIGS_FOR_ADDRESS_EXTRA_PAGES;
    let before: string | undefined;

    for (let page = 0; page < maxPages && remaining.size > 0; page++) {
      let entries: ConfirmedSignatureInfoLike[];
      try {
        entries = await rpc.getSignaturesForAddress(
          pointer.sessionPda,
          before
            ? { limit: SIGS_FOR_ADDRESS_PAGE_SIZE, before }
            : { limit: SIGS_FOR_ADDRESS_PAGE_SIZE },
          priority,
        );
      } catch (err) {
        console.warn(
          `[media:staged] getSignaturesForAddress failed on page ${page} for src=${srcSig.slice(0, 12)}..., falling back to getSignatureStatuses:`,
          err instanceof Error ? err.message : err,
        );
        break;
      }
      sigAddressPages++;

      if (!Array.isArray(entries) || entries.length === 0) break;

      for (const entry of entries) {
        if (!entry || typeof entry.signature !== "string") continue;
        if (!remaining.has(entry.signature)) continue;
        if (entry.err !== null && entry.err !== undefined) {
          stagedStats.rejectedUnlanded++;
          stagedStats.fallbacks++;
          console.warn(
            `[media:staged] REJECTED errored chunk sig=${entry.signature.slice(0, 12)}... src=${srcSig.slice(0, 12)}...`,
          );
          return null;
        }
        if (isConfirmedStatus(entry)) {
          remaining.delete(entry.signature);
        }
      }

      if (remaining.size === 0) break;
      if (entries.length < SIGS_FOR_ADDRESS_PAGE_SIZE) break;

      const lastSig = entries[entries.length - 1]?.signature;
      if (typeof lastSig !== "string" || lastSig.length === 0 || lastSig === before) break;
      before = lastSig;
    }
  }

  if (remaining.size > 0) {
    const missingSigs = txSigs.filter((sig) => remaining.has(sig));
    for (let offset = 0; offset < missingSigs.length; offset += STATUS_BATCH_SIZE) {
      const batch = missingSigs.slice(offset, offset + STATUS_BATCH_SIZE);
      const statuses = await rpc.getSignatureStatuses(batch, priority);
      statusBatches++;

      if (!Array.isArray(statuses) || statuses.length !== batch.length) {
        stagedStats.rejectedUnlanded++;
        stagedStats.fallbacks++;
        console.warn(`[media:staged] REJECTED src=${srcSig.slice(0, 12)}... malformed status response`);
        return null;
      }

      for (let j = 0; j < statuses.length; j++) {
        if (!isConfirmedStatus(statuses[j])) {
          stagedStats.rejectedUnlanded++;
          stagedStats.fallbacks++;
          console.warn(
            `[media:staged] REJECTED unlanded/errored chunk sig=${batch[j].slice(0, 12)}... src=${srcSig.slice(0, 12)}...`,
          );
          return null;
        }
      }
    }
  }

  // Step (e): Stream verified chunk strings directly into streamMediaToDisk
  // without concatenating a giant transient string via chunks.join("").
  const body = normalizeStagedMediaBody(chunks);

  stagedStats.verified++;
  stagedStats.totalChunksVerified += pointer.totalChunks;
  stagedStats.totalSigAddressPages += sigAddressPages;
  stagedStats.totalStatusBatches += statusBatches;

  console.log(
    `[media:staged] src=${srcSig.slice(0, 12)}... session=${pointer.sessionPda.slice(0, 12)}... chunks=${pointer.totalChunks} staged_verified=true getTransaction_chunk_reads=0 sig_address_pages=${sigAddressPages} status_batches=${statusBatches}`,
  );

  return {
    body,
    chunks,
    metadata: pointer.metadata,
    sessionPda: pointer.sessionPda,
    writerPubkey: pointer.writerPubkey,
    totalChunks: pointer.totalChunks,
    sigAddressPages,
    statusBatches,
    cleanup: async () => {
      await rm(sessionDir, { recursive: true, force: true }).catch(() => {});
    },
  };
}
