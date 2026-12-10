import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { createHash, createPrivateKey, sign } from "node:crypto";
import { existsSync } from "node:fs";
import { mkdir, mkdtemp, rm, symlink, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { BN, BorshInstructionCoder } from "@coral-xyz/anchor";
import { contract } from "@iqlabs-official/solana-sdk";
import {
  Keypair,
  PublicKey,
  SystemProgram,
  Transaction,
  TransactionInstruction,
  type VersionedTransactionResponse,
} from "@solana/web3.js";
import bs58 from "bs58";
import { Hono } from "hono";

import "./helpers/cache-fixture";
import {
  formatContentDigest,
  formatIqDigest,
  getDiskCache,
  getMediaDiskMeta,
  lookupDedupEntry,
  streamMediaToDisk,
} from "../src/cache";
import {
  IQLABS_PROGRAM_ID,
  POST_CHUNK_DISCRIMINATOR,
  SIGS_FOR_ADDRESS_EXTRA_PAGES,
  SIGS_FOR_ADDRESS_PAGE_SIZE,
  STATUS_BATCH_SIZE,
  getStagedIngestStats,
  parseAndVerifyStagedChunkTx,
  resetStagedIngestStats,
  tryReadVerifiedStagedMedia,
  type ConfirmedSignatureInfoLike,
  type SignatureStatusLike,
  type StagedIngestRpc,
} from "../src/chain/solana/staged-ingest";
import {
  getPrewarmStats,
  loadMedia,
  mediaCache,
  mediaRouter,
  prewarmMedia,
  resetPrewarmState,
  type MediaChain,
} from "../src/routes/media";

const PROGRAM_PUBKEY = new PublicKey(IQLABS_PROGRAM_ID);
const instructionCoder = new BorshInstructionCoder(contract.IQ_IDL);
const ED25519_PKCS8_PREFIX = Buffer.from("302e020100300506032b657004220420", "hex");

function signEd25519(secretKey64: Uint8Array, message: Uint8Array): Buffer {
  const seed = Buffer.from(secretKey64.subarray(0, 32));
  const privKey = createPrivateKey({
    key: Buffer.concat([ED25519_PKCS8_PREFIX, seed]),
    format: "der",
    type: "pkcs8",
  });
  return sign(null, message, privKey);
}

function buildPostChunkIx(
  user: PublicKey,
  session: PublicKey,
  index: number,
  chunk: string,
  method = 0,
  decodeBreak = 0,
): TransactionInstruction {
  const chunkBytes = Buffer.from(chunk, "utf8");
  const data = Buffer.alloc(8 + 4 + 4 + chunkBytes.length + 2);
  Buffer.from(POST_CHUNK_DISCRIMINATOR).copy(data, 0);
  data.writeUInt32LE(index, 8);
  data.writeUInt32LE(chunkBytes.length, 12);
  chunkBytes.copy(data, 16);
  data[16 + chunkBytes.length] = method;
  data[17 + chunkBytes.length] = decodeBreak;

  return new TransactionInstruction({
    programId: PROGRAM_PUBKEY,
    keys: [
      { pubkey: user, isSigner: true, isWritable: true },
      { pubkey: session, isSigner: false, isWritable: true },
    ],
    data,
  });
}

function buildSignedV1Tx(
  signer: Keypair,
  instructions: TransactionInstruction[],
  recentBlockhash: string,
): { raw: Buffer; signature: string } {
  const legacy = new Transaction();
  legacy.add(
    ...instructions.map(
      (ix) => new TransactionInstruction({ keys: ix.keys, programId: ix.programId }),
    ),
  );
  legacy.recentBlockhash = recentBlockhash;
  legacy.feePayer = signer.publicKey;
  const msg = legacy.compileMessage();

  const headers: Buffer[] = [];
  const payloads: Buffer[] = [];
  for (const [n, ix] of msg.instructions.entries()) {
    const data = Buffer.from(instructions[n]!.data);
    const header = Buffer.alloc(4);
    header.writeUInt8(ix.programIdIndex, 0);
    header.writeUInt8(ix.accounts.length, 1);
    header.writeUInt16LE(data.length, 2);
    headers.push(header);
    payloads.push(Buffer.from(ix.accounts), data);
  }

  const configMask = Buffer.alloc(4);
  configMask.writeUInt32LE((1 << 2) | (1 << 3), 0);
  const cuLimit = Buffer.alloc(4);
  cuLimit.writeUInt32LE(200_000, 0);
  const loadedLimit = Buffer.alloc(4);
  loadedLimit.writeUInt32LE(32 * 1024 * 1024, 0);

  const message = Buffer.concat([
    Buffer.from([
      0x81,
      msg.header.numRequiredSignatures,
      msg.header.numReadonlySignedAccounts,
      msg.header.numReadonlyUnsignedAccounts,
    ]),
    configMask,
    Buffer.from(bs58.decode(msg.recentBlockhash)),
    Buffer.from([msg.instructions.length, msg.accountKeys.length]),
    ...msg.accountKeys.map((k) => k.toBuffer()),
    cuLimit,
    loadedLimit,
    ...headers,
    ...payloads,
  ]);

  const sig = signEd25519(signer.secretKey, message);
  return {
    raw: Buffer.concat([message, sig]),
    signature: bs58.encode(sig),
  };
}

function buildSignedLegacyTx(
  signer: Keypair,
  instructions: TransactionInstruction[],
  recentBlockhash: string,
): { raw: Buffer; signature: string } {
  const tx = new Transaction({
    recentBlockhash,
    feePayer: signer.publicKey,
  }).add(...instructions);
  tx.sign(signer);
  const raw = tx.serialize();
  return { raw, signature: bs58.encode(tx.signature as Buffer) };
}

function makeFinalizedSrcTxResponse(
  writer: Keypair,
  sessionPda: PublicKey,
  totalChunks: number,
  seq = 0,
): { srcSig: string; txResponse: VersionedTransactionResponse } {
  const blockhash = bs58.encode(Buffer.alloc(32, 7));
  const userInventory = Keypair.generate().publicKey;
  const receiver = Keypair.generate().publicKey;
  const metadata = JSON.stringify({
    filetype: "video/mp4",
    method: 0,
    filename: "sample.mp4",
    total_chunks: totalChunks,
  });

  const data = instructionCoder.encode("user_inventory_code_in", {
    on_chain_path: sessionPda.toBase58(),
    metadata,
    session: { seq: new BN(seq), total_chunks: totalChunks },
  });

  const ix = new TransactionInstruction({
    programId: PROGRAM_PUBKEY,
    keys: [
      { pubkey: writer.publicKey, isSigner: true, isWritable: true },
      { pubkey: userInventory, isSigner: false, isWritable: true },
      { pubkey: SystemProgram.programId, isSigner: false, isWritable: false },
      { pubkey: receiver, isSigner: false, isWritable: true },
      { pubkey: sessionPda, isSigner: false, isWritable: true },
    ],
    data,
  });

  const tx = new Transaction({ recentBlockhash: blockhash, feePayer: writer.publicKey }).add(ix);
  tx.sign(writer);
  const srcSig = bs58.encode(tx.signature as Buffer);
  const compiled = tx.compileMessage();

  const txResponse = {
    slot: 123456,
    blockTime: Math.floor(Date.now() / 1000),
    meta: { err: null },
    transaction: {
      signatures: [srcSig],
      message: {
        getAccountKeys: () => ({
          get: (idx: number) => compiled.accountKeys[idx],
        }),
        compiledInstructions: compiled.instructions.map((ci) => ({
          programIdIndex: ci.programIdIndex,
          accountKeyIndexes: ci.accounts,
          data: bs58.decode(ci.data),
        })),
      },
    },
  } as unknown as VersionedTransactionResponse;

  return { srcSig, txResponse };
}

async function waitFor(check: () => boolean | Promise<boolean>, maxMs = 2000): Promise<void> {
  const deadline = Date.now() + maxMs;
  while (Date.now() < deadline) {
    if (await check()) return;
    await new Promise((resolve) => setTimeout(resolve, 10));
  }
  expect(await check()).toBe(true);
}

let tempStageDir = "";
const prevStageEnv = process.env.IQ_STAGED_CHUNK_DIR;

beforeEach(async () => {
  tempStageDir = await mkdtemp(join(tmpdir(), "iq-gw-staged-test-"));
  process.env.IQ_STAGED_CHUNK_DIR = tempStageDir;
  mediaCache.clear();
  resetPrewarmState();
  resetStagedIngestStats();
});

afterEach(async () => {
  await waitFor(() => getPrewarmStats().active === 0 && getPrewarmStats().pending === 0);
  if (prevStageEnv === undefined) delete process.env.IQ_STAGED_CHUNK_DIR;
  else process.env.IQ_STAGED_CHUNK_DIR = prevStageEnv;
  if (tempStageDir) {
    await rm(tempStageDir, { recursive: true, force: true }).catch(() => {});
  }
});

describe("Cryptographically Verified Staged Ingest (Zero getTransaction chunk reads)", () => {
  test("happy path: verifies txv1 and legacy chunks via Ed25519 + batched getSignatureStatuses with 0 getTransaction chunk reads", async () => {
    const writer = Keypair.generate();
    const sessionPda = Keypair.generate().publicKey;
    const blockhash = bs58.encode(Buffer.alloc(32, 0x11));

    // Create a 205-chunk payload to exercise multi-batch getSignatureStatuses (ceil(205/200) = 2 batches)
    // and mix both txv1 (0x81) and legacy (< 0x80) chunk transactions in the same session.
    const rawMp4 = Buffer.alloc(2400);
    for (let i = 0; i < rawMp4.length; i++) rawMp4[i] = (i * 31 + 7) & 0xff;
    const dataUrl = `data:video/mp4;base64,${rawMp4.toString("base64")}`;
    const totalChunks = 205;
    const baseLen = Math.floor(dataUrl.length / totalChunks);
    const chunks: string[] = [];
    for (let i = 0; i < totalChunks; i++) {
      const start = i * baseLen;
      const end = i === totalChunks - 1 ? dataUrl.length : (i + 1) * baseLen;
      chunks.push(dataUrl.slice(start, end));
    }
    expect(chunks.join("")).toBe(dataUrl);

    const sessionDir = join(tempStageDir, sessionPda.toBase58());
    await mkdir(sessionDir, { recursive: true });

    const landedSigs = new Set<string>();
    for (let i = 0; i < totalChunks; i++) {
      const ix = buildPostChunkIx(writer.publicKey, sessionPda, i, chunks[i]!);
      const built =
        i % 2 === 0
          ? buildSignedV1Tx(writer, [ix], blockhash)
          : buildSignedLegacyTx(writer, [ix], blockhash);
      landedSigs.add(built.signature);
      await writeFile(join(sessionDir, `${i}.tx`), built.raw);
    }

    const { srcSig, txResponse } = makeFinalizedSrcTxResponse(writer, sessionPda, totalChunks);

    const getTxCalls: string[] = [];
    const statusBatches: number[] = [];
    let fallbackChainReads = 0;

    const mockRpc: StagedIngestRpc = {
      getTransaction: async (sig) => {
        getTxCalls.push(sig);
        return sig === srcSig ? txResponse : null;
      },
      getSignatureStatuses: async (sigs) => {
        statusBatches.push(sigs.length);
        return sigs.map((s) =>
          landedSigs.has(s) ? { err: null, confirmationStatus: "finalized" } : null,
        );
      },
    };

    const chain: MediaChain = {
      kind: "solana",
      network: "solana",
      readSingleRow: async () => {
        fallbackChainReads++;
        throw new Error("readSingleRow must not be called when verified staged ingest succeeds");
      },
      readStagedMedia: (id, priority) =>
        tryReadVerifiedStagedMedia(id, mockRpc, { priority }),
    };

    // Trigger via prewarmMedia (identical path to POST /table/:pda/notify).
    expect(prewarmMedia(srcSig, chain)).toBe(true);
    await waitFor(() => getPrewarmStats().active === 0 && getPrewarmStats().completed === 1);

    // Proof assertions:
    // 1. ONLY 1 getTransaction call (for srcSig), ZERO getTransaction chunk reads!
    expect(getTxCalls).toEqual([srcSig]);
    // 2. Exactly ceil(205 / 200) = 2 getSignatureStatuses batches ([200, 5]).
    expect(statusBatches).toEqual([STATUS_BATCH_SIZE, totalChunks - STATUS_BATCH_SIZE]);
    // 3. Zero readSingleRow fallbacks!
    expect(fallbackChainReads).toBe(0);
    // 4. Immutable raw binary disk cache (.bin + .meta.json) populated and staging session folder cleaned up!
    expect((await getDiskCache("media", srcSig, "solana"))?.equals(rawMp4)).toBe(true);
    const diskMeta = await getMediaDiskMeta(srcSig, "solana");
    expect(diskMeta?.mime).toBe("video/mp4");
    expect(diskMeta?.byteLength).toBe(rawMp4.length);
    expect(existsSync(sessionDir)).toBe(false);

    const stats = getStagedIngestStats();
    expect(stats.verified).toBe(1);
    expect(stats.totalChunksVerified).toBe(totalChunks);
    expect(stats.totalStatusBatches).toBe(2);
    expect(stats.getTransactionChunkReads).toBe(0);

    // 5. Cold memory restart serves byte-exact HTTP 206 Range straight from disk cache!
    mediaCache.clear();
    const app = new Hono<{ Variables: { chain: MediaChain } }>();
    app.use("*", async (c, next) => {
      c.set("chain", chain);
      await next();
    });
    app.route("/media", mediaRouter);

    const res206 = await app.request(`/media/${srcSig}`, { headers: { Range: "bytes=10-49" } });
    expect(res206.status).toBe(206);
    expect(res206.headers.get("Content-Type")).toBe("video/mp4");
    expect(res206.headers.get("Content-Range")).toBe(`bytes 10-49/${rawMp4.length}`);
    expect(Buffer.from(await res206.arrayBuffer()).equals(rawMp4.subarray(10, 50))).toBe(true);
    expect(getTxCalls).toEqual([srcSig]);
  });

  test("unlanded, errored, or processed-only staged chunk is refused with zero cache poisoning", async () => {
    const writer = Keypair.generate();
    const blockhash = bs58.encode(Buffer.alloc(32, 0x22));
    const chunks = ["data:video/mp4;base64,", "AQIDBA=="];

    const cases: Array<{ name: string; statusForChunk1: SignatureStatusLike | null }> = [
      { name: "unlanded null status", statusForChunk1: null },
      { name: "on-chain execution error", statusForChunk1: { err: { InstructionError: [0, "Custom"] }, confirmationStatus: "confirmed" } },
      { name: "processed only (below confirmed)", statusForChunk1: { err: null, confirmationStatus: "processed" } },
    ];

    for (const tc of cases) {
      const sessionPda = Keypair.generate().publicKey;
      const sessionDir = join(tempStageDir, sessionPda.toBase58());
      await mkdir(sessionDir, { recursive: true });

      const sigs: string[] = [];
      for (let i = 0; i < chunks.length; i++) {
        const ix = buildPostChunkIx(writer.publicKey, sessionPda, i, chunks[i]!);
        const built = buildSignedV1Tx(writer, [ix], blockhash);
        sigs.push(built.signature);
        await writeFile(join(sessionDir, `${i}.tx`), built.raw);
      }

      const { srcSig, txResponse } = makeFinalizedSrcTxResponse(writer, sessionPda, chunks.length);
      let fallbackCalls = 0;
      const mockRpc: StagedIngestRpc = {
        getTransaction: async (sig) => (sig === srcSig ? txResponse : null),
        getSignatureStatuses: async (batch) =>
          batch.map((s) =>
            s === sigs[0]
              ? { err: null, confirmationStatus: "finalized" }
              : tc.statusForChunk1,
          ),
      };

      const chain: MediaChain = {
        kind: "solana",
        network: "solana",
        readSingleRow: async () => {
          fallbackCalls++;
          return null; // not available on chain -> 404, never cached!
        },
        readStagedMedia: (id, priority) => tryReadVerifiedStagedMedia(id, mockRpc, { priority }),
      };

      const res = await loadMedia(srcSig, chain);
      expect(res.ok, tc.name).toBe(false);
      if (!res.ok) expect(res.status).toBe(404);
      expect(fallbackCalls).toBe(1);
      // Zero cache poisoning: neither memory nor disk cache holds the spoofed media!
      expect(mediaCache.get(`solana:media:${srcSig}`)).toBeNull();
      expect(await getDiskCache("media", srcSig, "solana")).toBeNull();
    }

    expect(getStagedIngestStats().rejectedUnlanded).toBe(cases.length);
    expect(getStagedIngestStats().verified).toBe(0);
  });

  test("disk-tampered byte flip and writer/session/index spoofing are refused by Ed25519 verify", async () => {
    const writer = Keypair.generate();
    const attacker = Keypair.generate();
    const blockhash = bs58.encode(Buffer.alloc(32, 0x33));
    const chunks = ["data:video/mp4;base64,", "AQIDBA=="];

    // 1. Flip 1 payload bit on disk in a txv1 staged file.
    {
      const sessionPda = Keypair.generate().publicKey;
      const sessionDir = join(tempStageDir, sessionPda.toBase58());
      await mkdir(sessionDir, { recursive: true });

      const tx0 = buildSignedV1Tx(
        writer,
        [buildPostChunkIx(writer.publicKey, sessionPda, 0, chunks[0]!)],
        blockhash,
      );
      const tx1 = buildSignedV1Tx(
        writer,
        [buildPostChunkIx(writer.publicKey, sessionPda, 1, chunks[1]!)],
        blockhash,
      );
      const tampered = Buffer.from(tx1.raw);
      // Flip 1 bit inside the signed chunk payload (before the trailing 64-byte signature).
      tampered[tampered.length - 64 - 4] ^= 0x01;

      await writeFile(join(sessionDir, "0.tx"), tx0.raw);
      await writeFile(join(sessionDir, "1.tx"), tampered);

      const { srcSig, txResponse } = makeFinalizedSrcTxResponse(writer, sessionPda, 2);
      let statusRpcCalls = 0;
      const mockRpc: StagedIngestRpc = {
        getTransaction: async (sig) => (sig === srcSig ? txResponse : null),
        getSignatureStatuses: async () => {
          statusRpcCalls++;
          return [];
        },
      };

      const staged = await tryReadVerifiedStagedMedia(srcSig, mockRpc);
      expect(staged).toBeNull();
      // Rejected BEFORE even hitting getSignatureStatuses!
      expect(statusRpcCalls).toBe(0);
      expect(getStagedIngestStats().rejectedTampered).toBe(1);
    }

    // 2. Flip 1 signature bit on disk in a legacy staged file.
    {
      const sessionPda = Keypair.generate().publicKey;
      const sessionDir = join(tempStageDir, sessionPda.toBase58());
      await mkdir(sessionDir, { recursive: true });

      const tx0 = buildSignedLegacyTx(
        writer,
        [buildPostChunkIx(writer.publicKey, sessionPda, 0, chunks[0]!)],
        blockhash,
      );
      const tampered = Buffer.from(tx0.raw);
      tampered[10] ^= 0x80; // flip bit inside leading Ed25519 signature

      await writeFile(join(sessionDir, "0.tx"), tampered);
      const { srcSig, txResponse } = makeFinalizedSrcTxResponse(writer, sessionPda, 1);
      const mockRpc: StagedIngestRpc = {
        getTransaction: async (sig) => (sig === srcSig ? txResponse : null),
        getSignatureStatuses: async () => [],
      };
      expect(await tryReadVerifiedStagedMedia(srcSig, mockRpc)).toBeNull();
      expect(getStagedIngestStats().rejectedTampered).toBe(2);
    }

    // 3. Validly signed chunk by a DIFFERENT attacker keypair (feePayer !== writerPubkey).
    {
      const sessionPda = Keypair.generate().publicKey;
      const sessionDir = join(tempStageDir, sessionPda.toBase58());
      await mkdir(sessionDir, { recursive: true });

      const spoofed = buildSignedV1Tx(
        attacker,
        [buildPostChunkIx(attacker.publicKey, sessionPda, 0, "data:video/mp4;base64,AQIDBA==")],
        blockhash,
      );
      await writeFile(join(sessionDir, "0.tx"), spoofed.raw);

      const { srcSig, txResponse } = makeFinalizedSrcTxResponse(writer, sessionPda, 1);
      const mockRpc: StagedIngestRpc = {
        getTransaction: async (sig) => (sig === srcSig ? txResponse : null),
        getSignatureStatuses: async () => [{ err: null, confirmationStatus: "finalized" }],
      };
      expect(await tryReadVerifiedStagedMedia(srcSig, mockRpc)).toBeNull();
      expect(getStagedIngestStats().rejectedMismatch).toBe(1);
    }

    // 4. Validly signed chunk with mismatched index (index 1 placed inside 0.tx).
    {
      const sessionPda = Keypair.generate().publicKey;
      const sessionDir = join(tempStageDir, sessionPda.toBase58());
      await mkdir(sessionDir, { recursive: true });

      const wrongIdx = buildSignedV1Tx(
        writer,
        [buildPostChunkIx(writer.publicKey, sessionPda, 1, "data:video/mp4;base64,AQIDBA==")],
        blockhash,
      );
      await writeFile(join(sessionDir, "0.tx"), wrongIdx.raw);

      const { srcSig, txResponse } = makeFinalizedSrcTxResponse(writer, sessionPda, 1);
      const mockRpc: StagedIngestRpc = {
        getTransaction: async (sig) => (sig === srcSig ? txResponse : null),
        getSignatureStatuses: async () => [{ err: null, confirmationStatus: "finalized" }],
      };
      expect(await tryReadVerifiedStagedMedia(srcSig, mockRpc)).toBeNull();
      expect(getStagedIngestStats().rejectedMismatch).toBe(2);
    }

    // 5. v0 ALT raw transaction is rejected by parser.
    const v0Raw = Buffer.concat([
      Buffer.from([1]),
      Buffer.alloc(64, 0xaa),
      Buffer.from([0x80, 1, 0, 1, 1]),
      Buffer.alloc(32, 0x11),
      Buffer.alloc(32, 0x22),
      Buffer.from([0, 0]),
    ]);
    expect(() => parseAndVerifyStagedChunkTx(v0Raw)).toThrow("v0 ALT");
  });

  test("missing chunk falls back cleanly to standard chain.readSingleRow and unset env disables staged ingest", async () => {
    const writer = Keypair.generate();
    const sessionPda = Keypair.generate().publicKey;
    const blockhash = bs58.encode(Buffer.alloc(32, 0x44));
    const authenticBody = "data:video/mp4;base64,AQIDBA==";

    const sessionDir = join(tempStageDir, sessionPda.toBase58());
    await mkdir(sessionDir, { recursive: true });
    // Only write 0.tx and 1.tx while session expects 3 chunks (2.tx missing).
    for (let i = 0; i < 2; i++) {
      const built = buildSignedV1Tx(
        writer,
        [buildPostChunkIx(writer.publicKey, sessionPda, i, "part")],
        blockhash,
      );
      await writeFile(join(sessionDir, `${i}.tx`), built.raw);
    }

    const { srcSig, txResponse } = makeFinalizedSrcTxResponse(writer, sessionPda, 3);
    let statusCalls = 0;
    let fallbackReads = 0;
    const mockRpc: StagedIngestRpc = {
      getTransaction: async (sig) => (sig === srcSig ? txResponse : null),
      getSignatureStatuses: async () => {
        statusCalls++;
        return [];
      },
    };

    const chain: MediaChain = {
      kind: "solana",
      network: "solana",
      readSingleRow: async () => {
        fallbackReads++;
        return { body: authenticBody };
      },
      readStagedMedia: (id, priority) => tryReadVerifiedStagedMedia(id, mockRpc, { priority }),
    };

    const res = await loadMedia(srcSig, chain);
    expect(res.ok).toBe(true);
    if (res.ok) {
      expect(res.media.mime).toBe("video/mp4");
      expect([...res.media.bytes!]).toEqual([1, 2, 3, 4]);
      if (res.diskWrite) await res.diskWrite;
    }
    expect(statusCalls).toBe(0);
    expect(fallbackReads).toBe(1);
    expect(getStagedIngestStats().missingChunkFallbacks).toBe(1);

    // Unsetting IQ_STAGED_CHUNK_DIR completely disables staged ingest (0 RPC calls in staged path).
    delete process.env.IQ_STAGED_CHUNK_DIR;
    let disabledRpcCalls = 0;
    const disabledRes = await tryReadVerifiedStagedMedia(srcSig, {
      getTransaction: async () => {
        disabledRpcCalls++;
        return txResponse;
      },
      getSignatureStatuses: async () => {
        disabledRpcCalls++;
        return [];
      },
    });
    expect(disabledRes).toBeNull();
    expect(disabledRpcCalls).toBe(0);
  });

  test("getSignaturesForAddress 1000/page fast-path paginates sessionPda with 0 getSignatureStatuses and 0 getTransaction chunk reads", async () => {
    const writer = Keypair.generate();
    const sessionPda = Keypair.generate().publicKey;
    const blockhash = bs58.encode(Buffer.alloc(32, 0x55));

    // 1,250 chunks exercises 2 pages of getSignaturesForAddress (1000 + 250) with before cursor
    // and confirms 0 getSignatureStatuses calls and 0 getTransaction chunk reads.
    const totalChunks = 1250;
    const rawMp4 = Buffer.alloc(4500);
    for (let i = 0; i < rawMp4.length; i++) rawMp4[i] = (i * 17 + 3) & 0xff;
    const dataUrl = `data:video/mp4;base64,${rawMp4.toString("base64")}`;
    const baseLen = Math.floor(dataUrl.length / totalChunks);
    const chunks: string[] = [];
    for (let i = 0; i < totalChunks; i++) {
      const start = i * baseLen;
      const end = i === totalChunks - 1 ? dataUrl.length : (i + 1) * baseLen;
      chunks.push(dataUrl.slice(start, end));
    }
    expect(chunks.join("")).toBe(dataUrl);

    const sessionDir = join(tempStageDir, sessionPda.toBase58());
    await mkdir(sessionDir, { recursive: true });

    const chunkSigs: string[] = [];
    for (let i = 0; i < totalChunks; i++) {
      const ix = buildPostChunkIx(writer.publicKey, sessionPda, i, chunks[i]!);
      const built = buildSignedV1Tx(writer, [ix], blockhash);
      chunkSigs.push(built.signature);
      await writeFile(join(sessionDir, `${i}.tx`), built.raw);
    }

    const { srcSig, txResponse } = makeFinalizedSrcTxResponse(writer, sessionPda, totalChunks);

    // Simulate newest-first Solana history on sessionPda: finalize tx + chunks (newest->oldest) + create_session.
    const history: ConfirmedSignatureInfoLike[] = [
      { signature: srcSig, err: null, confirmationStatus: "finalized" },
      ...[...chunkSigs].reverse().map((sig, idx) => ({
        signature: sig,
        err: null,
        confirmationStatus: idx % 2 === 0 ? "confirmed" : "finalized",
      })),
      { signature: bs58.encode(Buffer.alloc(64, 0x99)), err: null, confirmationStatus: "finalized" },
    ];

    const getTxCalls: string[] = [];
    const sigAddrCalls: Array<{ address: string; limit?: number; before?: string }> = [];
    let statusCalls = 0;

    const mockRpc: StagedIngestRpc = {
      getTransaction: async (sig) => {
        getTxCalls.push(sig);
        return sig === srcSig ? txResponse : null;
      },
      getSignaturesForAddress: async (address, options) => {
        sigAddrCalls.push({ address, limit: options?.limit, before: options?.before });
        const limit = options?.limit ?? SIGS_FOR_ADDRESS_PAGE_SIZE;
        let startIdx = 0;
        if (options?.before) {
          const found = history.findIndex((h) => h.signature === options.before);
          if (found === -1) return [];
          startIdx = found + 1;
        }
        return history.slice(startIdx, startIdx + limit);
      },
      getSignatureStatuses: async () => {
        statusCalls++;
        throw new Error("getSignatureStatuses must not be called when getSignaturesForAddress confirms all chunks");
      },
    };

    const res = await tryReadVerifiedStagedMedia(srcSig, mockRpc);
    expect(res).not.toBeNull();
    expect(Array.isArray(res!.body)).toBe(true);
    expect(res!.chunks.join("")).toBe(dataUrl);
    expect(res!.sigAddressPages).toBe(2);
    expect(res!.statusBatches).toBe(0);
    expect(getTxCalls).toEqual([srcSig]);
    expect(statusCalls).toBe(0);
    expect(sigAddrCalls.length).toBe(2);
    expect(sigAddrCalls[0]).toEqual({
      address: sessionPda.toBase58(),
      limit: SIGS_FOR_ADDRESS_PAGE_SIZE,
      before: undefined,
    });
    expect(sigAddrCalls[1]).toEqual({
      address: sessionPda.toBase58(),
      limit: SIGS_FOR_ADDRESS_PAGE_SIZE,
      before: history[SIGS_FOR_ADDRESS_PAGE_SIZE - 1]!.signature,
    });

    const stats = getStagedIngestStats();
    expect(stats.verified).toBe(1);
    expect(stats.totalChunksVerified).toBe(totalChunks);
    expect(stats.totalSigAddressPages).toBe(2);
    expect(stats.totalStatusBatches).toBe(0);
    expect(stats.getTransactionChunkReads).toBe(0);
    await res!.cleanup();
  });

  test("getSignaturesForAddress falls back to batched getSignatureStatuses when window exhausted, processed-only, or RPC errors, and rejects err !== null immediately", async () => {
    const writer = Keypair.generate();
    const blockhash = bs58.encode(Buffer.alloc(32, 0x66));
    const chunks = ["data:video/mp4;base64,", "AQID", "BA==", "BQ==", "Bg=="];

    // Case 1: Very active session pushes 2 chunks past ceil(5/1000) + 2 = 3 pages -> automatic getSignatureStatuses fallback confirms them.
    {
      const sessionPda = Keypair.generate().publicKey;
      const sessionDir = join(tempStageDir, sessionPda.toBase58());
      await mkdir(sessionDir, { recursive: true });

      const chunkSigs: string[] = [];
      for (let i = 0; i < chunks.length; i++) {
        const built = buildSignedV1Tx(
          writer,
          [buildPostChunkIx(writer.publicKey, sessionPda, i, chunks[i]!)],
          blockhash,
        );
        chunkSigs.push(built.signature);
        await writeFile(join(sessionDir, `${i}.tx`), built.raw);
      }
      const { srcSig, txResponse } = makeFinalizedSrcTxResponse(writer, sessionPda, chunks.length);

      const expectedMaxPages = Math.ceil(chunks.length / SIGS_FOR_ADDRESS_PAGE_SIZE) + SIGS_FOR_ADDRESS_EXTRA_PAGES;
      let pagesFetched = 0;
      const fallbackBatches: string[][] = [];

      const mockRpc: StagedIngestRpc = {
        getTransaction: async (sig) => (sig === srcSig ? txResponse : null),
        getSignaturesForAddress: async (_addr, opts) => {
          const pageIdx = pagesFetched++;
          const limit = opts?.limit ?? SIGS_FOR_ADDRESS_PAGE_SIZE;
          const page: ConfirmedSignatureInfoLike[] = [];
          // Put only chunks 0, 1, 2 across the first 3 pages; bury chunks 3, 4 beyond maxPages.
          if (pageIdx < 3) {
            page.push({ signature: chunkSigs[pageIdx]!, err: null, confirmationStatus: "confirmed" });
          }
          while (page.length < limit) {
            page.push({
              signature: `noise-${pageIdx}-${page.length}`,
              err: null,
              confirmationStatus: "finalized",
            });
          }
          return page;
        },
        getSignatureStatuses: async (sigs) => {
          fallbackBatches.push(sigs);
          return sigs.map(() => ({ err: null, confirmationStatus: "finalized" }));
        },
      };

      const res = await tryReadVerifiedStagedMedia(srcSig, mockRpc);
      expect(res).not.toBeNull();
      expect(pagesFetched).toBe(expectedMaxPages);
      expect(res!.sigAddressPages).toBe(expectedMaxPages);
      expect(res!.statusBatches).toBe(1);
      // Only the 2 chunks missing from the bounded window were queried via getSignatureStatuses!
      expect(fallbackBatches).toEqual([[chunkSigs[3]!, chunkSigs[4]!]]);
      await res!.cleanup();
    }

    // Case 2: getSignaturesForAddress returns confirmationStatus="processed" -> NOT accepted, falls back to getSignatureStatuses, rejects if still processed.
    {
      const sessionPda = Keypair.generate().publicKey;
      const sessionDir = join(tempStageDir, sessionPda.toBase58());
      await mkdir(sessionDir, { recursive: true });

      const built = buildSignedV1Tx(
        writer,
        [buildPostChunkIx(writer.publicKey, sessionPda, 0, "data:video/mp4;base64,AQIDBA==")],
        blockhash,
      );
      await writeFile(join(sessionDir, "0.tx"), built.raw);
      const { srcSig, txResponse } = makeFinalizedSrcTxResponse(writer, sessionPda, 1);

      const fallbackQueried: string[] = [];
      const mockRpc: StagedIngestRpc = {
        getTransaction: async (sig) => (sig === srcSig ? txResponse : null),
        getSignaturesForAddress: async () => [
          { signature: built.signature, err: null, confirmationStatus: "processed" },
        ],
        getSignatureStatuses: async (sigs) => {
          fallbackQueried.push(...sigs);
          return sigs.map(() => ({ err: null, confirmationStatus: "processed" }));
        },
      };

      const res = await tryReadVerifiedStagedMedia(srcSig, mockRpc);
      expect(res).toBeNull();
      expect(fallbackQueried).toEqual([built.signature]);
      expect(getStagedIngestStats().rejectedUnlanded).toBe(1);
    }

    // Case 3: getSignaturesForAddress returns err !== null -> rejected immediately with 0 getSignatureStatuses calls.
    {
      const sessionPda = Keypair.generate().publicKey;
      const sessionDir = join(tempStageDir, sessionPda.toBase58());
      await mkdir(sessionDir, { recursive: true });

      const built = buildSignedV1Tx(
        writer,
        [buildPostChunkIx(writer.publicKey, sessionPda, 0, "data:video/mp4;base64,AQIDBA==")],
        blockhash,
      );
      await writeFile(join(sessionDir, "0.tx"), built.raw);
      const { srcSig, txResponse } = makeFinalizedSrcTxResponse(writer, sessionPda, 1);

      let statusCalls = 0;
      const mockRpc: StagedIngestRpc = {
        getTransaction: async (sig) => (sig === srcSig ? txResponse : null),
        getSignaturesForAddress: async () => [
          { signature: built.signature, err: { InstructionError: [0, "Custom"] }, confirmationStatus: "confirmed" },
        ],
        getSignatureStatuses: async () => {
          statusCalls++;
          return [];
        },
      };

      const res = await tryReadVerifiedStagedMedia(srcSig, mockRpc);
      expect(res).toBeNull();
      expect(statusCalls).toBe(0);
      expect(getStagedIngestStats().rejectedUnlanded).toBe(2);
    }

    // Case 4: getSignaturesForAddress throws -> falls back cleanly to getSignatureStatuses.
    {
      const sessionPda = Keypair.generate().publicKey;
      const sessionDir = join(tempStageDir, sessionPda.toBase58());
      await mkdir(sessionDir, { recursive: true });

      const built = buildSignedV1Tx(
        writer,
        [buildPostChunkIx(writer.publicKey, sessionPda, 0, "data:video/mp4;base64,AQIDBA==")],
        blockhash,
      );
      await writeFile(join(sessionDir, "0.tx"), built.raw);
      const { srcSig, txResponse } = makeFinalizedSrcTxResponse(writer, sessionPda, 1);

      let statusCalls = 0;
      const mockRpc: StagedIngestRpc = {
        getTransaction: async (sig) => (sig === srcSig ? txResponse : null),
        getSignaturesForAddress: async () => {
          throw new Error("RPC temporary 503");
        },
        getSignatureStatuses: async (sigs) => {
          statusCalls++;
          return sigs.map(() => ({ err: null, confirmationStatus: "confirmed" }));
        },
      };

      const res = await tryReadVerifiedStagedMedia(srcSig, mockRpc);
      expect(res).not.toBeNull();
      expect(res!.sigAddressPages).toBe(0);
      expect(res!.statusBatches).toBe(1);
      expect(statusCalls).toBe(1);
      await res!.cleanup();
    }
  });

  test("rejects symlinked sessionDir pointing outside stageDir", async () => {
    const writer = Keypair.generate();
    const sessionPda = Keypair.generate().publicKey;
    const blockhash = bs58.encode(Buffer.alloc(32, 0x77));
    const built = buildSignedV1Tx(
      writer,
      [buildPostChunkIx(writer.publicKey, sessionPda, 0, "data:video/mp4;base64,AQIDBA==")],
      blockhash,
    );
    const outsideDir = await mkdtemp(join(tmpdir(), "iq-stage-outside-"));
    try {
      await writeFile(join(outsideDir, "0.tx"), built.raw);
      await symlink(outsideDir, join(tempStageDir, sessionPda.toBase58()));
      const { srcSig, txResponse } = makeFinalizedSrcTxResponse(writer, sessionPda, 1);

      const mockRpc: StagedIngestRpc = {
        getTransaction: async (sig) => (sig === srcSig ? txResponse : null),
        getSignaturesForAddress: async () => [
          { signature: built.signature, err: null, confirmationStatus: "finalized" },
        ],
        getSignatureStatuses: async () => [{ err: null, confirmationStatus: "finalized" }],
      };

      const res = await tryReadVerifiedStagedMedia(srcSig, mockRpc);
      expect(res).toBeNull();
      expect(getStagedIngestStats().missingChunkFallbacks).toBe(1);
    } finally {
      await rm(outsideDir, { recursive: true, force: true });
    }
  });

  test("streams multi-chunk base64 staged uploads incrementally across non-4-char-aligned seams and 64 KiB windows without chunks.join()", async () => {
    // 100 KiB + 13 bytes -> > 136 KiB base64 (> 2x 64 KiB streaming decode windows)
    const rawPayload = Buffer.alloc(100 * 1024 + 13);
    for (let i = 0; i < rawPayload.length; i++) {
      rawPayload[i] = (i * 131 + 17) & 0xff;
    }
    const expectedSha = createHash("sha256").update(rawPayload).digest("hex");
    const dataUrl = `data:video/mp4;name=multi.mp4;base64,${rawPayload.toString("base64")}`;
    const commaIdx = dataUrl.indexOf(",");

    // Split across "data:", MIME, comma, empty chunk, and prime-sized non-4-char-aligned
    // base64 seams that cross 65,536-char decode window boundaries mid-chunk.
    const chunkStrings: string[] = [
      dataUrl.slice(0, 2),
      dataUrl.slice(2, 7),
      dataUrl.slice(7, commaIdx - 2),
      dataUrl.slice(commaIdx - 2, commaIdx + 1),
      "",
    ];
    const primeSizes = [3, 7, 13, 997, 1009, 1733, 2111];
    let pos = commaIdx + 1;
    let step = 0;
    while (pos < dataUrl.length) {
      const size = primeSizes[step % primeSizes.length]!;
      chunkStrings.push(dataUrl.slice(pos, pos + size));
      pos += size;
      step++;
    }

    const writer = Keypair.generate();
    const sessionPda = Keypair.generate().publicKey;
    const blockhash = bs58.encode(Buffer.alloc(32, 0x88));
    const sessionDir = join(tempStageDir, sessionPda.toBase58());
    await mkdir(sessionDir, { recursive: true });

    const chunkSigs: string[] = [];
    for (let i = 0; i < chunkStrings.length; i++) {
      const built = buildSignedV1Tx(
        writer,
        [buildPostChunkIx(writer.publicKey, sessionPda, i, chunkStrings[i]!)],
        blockhash,
      );
      chunkSigs.push(built.signature);
      await writeFile(join(sessionDir, `${i}.tx`), built.raw);
    }

    const { srcSig, txResponse } = makeFinalizedSrcTxResponse(writer, sessionPda, chunkStrings.length);
    const mockRpc: StagedIngestRpc = {
      getTransaction: async (sig) => (sig === srcSig ? txResponse : null),
      getSignaturesForAddress: async () =>
        chunkSigs.map((signature) => ({ signature, err: null, confirmationStatus: "finalized" })),
      getSignatureStatuses: async () => {
        throw new Error("should confirm via gSFA");
      },
    };

    const staged = await tryReadVerifiedStagedMedia(srcSig, mockRpc);
    expect(staged).not.toBeNull();
    expect(Array.isArray(staged!.body)).toBe(true);
    expect(staged!.chunks.length).toBe(chunkStrings.length);

    const streamed = await streamMediaToDisk(srcSig, "solana", staged!.body);
    expect(streamed.ok).toBe(true);
    if (streamed.ok) {
      expect(streamed.media.mime).toBe("video/mp4");
      expect(streamed.media.byteLength).toBe(rawPayload.length);
      expect(streamed.media.sha256).toBe(expectedSha);
      expect(Buffer.from(await Bun.file(streamed.media.binPath).arrayBuffer())).toEqual(rawPayload);
    }

    // Serve through GET /media/:id and verify RFC 9530 + dedup parity.
    const app = new Hono<{ Variables: { chain: MediaChain } }>();
    app.use("*", async (c, next) => {
      c.set("chain", {
        kind: "solana",
        network: "solana",
        readSingleRow: async () => {
          throw new Error("should serve from streamed disk cache");
        },
      });
      await next();
    });
    app.route("/media", mediaRouter);

    const res = await app.request(`/media/${srcSig}`);
    expect(res.status).toBe(200);
    expect(res.headers.get("Repr-Digest")).toBe(formatContentDigest(expectedSha));
    expect(res.headers.get("Content-Digest")).toBe(formatContentDigest(expectedSha));
    expect(res.headers.get("X-IQ-Digest")).toBe(formatIqDigest(expectedSha));
    expect(Buffer.from(await res.arrayBuffer())).toEqual(rawPayload);

    const dedup = await lookupDedupEntry(expectedSha, "solana");
    expect(dedup?.txSig).toBe(srcSig);
    expect(dedup?.byteLength).toBe(rawPayload.length);
    await staged!.cleanup();
  });

  test("staged ingest preserves JSON-enveloped payload compatibility", async () => {
    const raw = Buffer.from("json-wrapped-staged-media-bytes");
    const envelope = JSON.stringify({ body: `data:image/png;base64,${raw.toString("base64")}` });
    const writer = Keypair.generate();
    const sessionPda = Keypair.generate().publicKey;
    const blockhash = bs58.encode(Buffer.alloc(32, 0x89));
    const sessionDir = join(tempStageDir, sessionPda.toBase58());
    await mkdir(sessionDir, { recursive: true });

    const c0 = buildSignedV1Tx(
      writer,
      [buildPostChunkIx(writer.publicKey, sessionPda, 0, envelope.slice(0, 15))],
      blockhash,
    );
    const c1 = buildSignedV1Tx(
      writer,
      [buildPostChunkIx(writer.publicKey, sessionPda, 1, envelope.slice(15))],
      blockhash,
    );
    await writeFile(join(sessionDir, "0.tx"), c0.raw);
    await writeFile(join(sessionDir, "1.tx"), c1.raw);

    const { srcSig, txResponse } = makeFinalizedSrcTxResponse(writer, sessionPda, 2);
    const staged = await tryReadVerifiedStagedMedia(srcSig, {
      getTransaction: async (sig) => (sig === srcSig ? txResponse : null),
      getSignaturesForAddress: async () => [
        { signature: c0.signature, err: null, confirmationStatus: "finalized" },
        { signature: c1.signature, err: null, confirmationStatus: "finalized" },
      ],
      getSignatureStatuses: async () => [],
    });
    expect(staged).not.toBeNull();
    const streamed = await streamMediaToDisk(srcSig, "solana", staged!.body);
    expect(streamed.ok).toBe(true);
    if (streamed.ok) {
      expect(Buffer.from(await Bun.file(streamed.media.binPath).arrayBuffer())).toEqual(raw);
    }
    await staged!.cleanup();
  });
});
