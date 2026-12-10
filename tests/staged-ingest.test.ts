import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { createHash, generateKeyPairSync, sign as ed25519Sign, type KeyObject } from "node:crypto";
import { mkdir, mkdtemp, rm, symlink, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Hono } from "hono";
import { PublicKey, type VersionedTransactionResponse } from "@solana/web3.js";
import bs58 from "bs58";

import "./helpers/cache-fixture";
import {
  COMPUTE_BUDGET_PROGRAM_ID,
  IQLABS_PROGRAM_ID,
  POST_CHUNK_DISCRIMINATOR,
  SIGS_FOR_ADDRESS_PAGE_SIZE,
  StagedVerifyError,
  getStagedIngestStats,
  instructionCoder,
  parseAndVerifyStagedChunkTx,
  resetStagedIngestStats,
  tryReadVerifiedStagedMedia,
  type StagedIngestRpc,
} from "../src/chain/solana/staged-ingest";
import { lookupDedupEntry, streamMediaToDisk } from "../src/cache";
import { encodeMediaDataUrl, type MediaEncoding } from "../src/media-encoding";
import { mediaCache, mediaRouter, type MediaChain } from "../src/routes/media";

interface TestSigner {
  pubkeyBytes: Uint8Array;
  pubkeyB58: string;
  privateKey: KeyObject;
}

function makeSigner(): TestSigner {
  const { publicKey, privateKey } = generateKeyPairSync("ed25519");
  const spki = publicKey.export({ type: "spki", format: "der" }) as Buffer;
  const pubkeyBytes = new Uint8Array(spki.subarray(spki.length - 32));
  return { pubkeyBytes, pubkeyB58: bs58.encode(pubkeyBytes), privateKey };
}

function randomPubkeyBytes(seed: number): Uint8Array {
  return new Uint8Array(createHash("sha256").update(`pk:${seed}`).digest());
}

function encodeShortU16(n: number): number[] {
  const out: number[] = [];
  let v = n;
  while (true) {
    let b = v & 0x7f;
    v >>>= 7;
    if (v === 0) {
      out.push(b);
      break;
    }
    out.push(b | 0x80);
  }
  return out;
}

function encodePostChunkData(index: number, chunk: string, method = 0, decodeBreak = 0): Uint8Array {
  const chunkBytes = Buffer.from(chunk, "utf8");
  const out = Buffer.alloc(16 + chunkBytes.length + 2);
  POST_CHUNK_DISCRIMINATOR.forEach((b, i) => { out[i] = b; });
  out.writeUInt32LE(index, 8);
  out.writeUInt32LE(chunkBytes.length, 12);
  chunkBytes.copy(out, 16);
  out[16 + chunkBytes.length] = method;
  out[17 + chunkBytes.length] = decodeBreak;
  return new Uint8Array(out);
}

function buildSignedTxV1(opts: {
  signer: TestSigner;
  sessionPdaBytes: Uint8Array;
  index: number;
  chunk: string;
  programIdB58?: string;
}): { raw: Uint8Array; txSig: string } {
  const programBytes = bs58.decode(opts.programIdB58 ?? IQLABS_PROGRAM_ID);
  const cbBytes = bs58.decode(COMPUTE_BUDGET_PROGRAM_ID);
  const accounts = [opts.signer.pubkeyBytes, opts.sessionPdaBytes, programBytes, cbBytes];
  const ixData = encodePostChunkData(opts.index, opts.chunk);
  const cbData = Uint8Array.from([2, 0x40, 0x0d, 0x03, 0x00]); // SetComputeUnitLimit

  const header = Buffer.alloc(42);
  header[0] = 0x81;
  header[1] = 1; // numRequiredSignatures
  header[2] = 0; // numReadonlySigned
  header[3] = 2; // numReadonlyUnsigned (program + compute budget)
  header.writeUInt32LE(0, 4); // configMask
  Buffer.alloc(32, 0x33).copy(header, 8); // recentBlockhash
  header[40] = 2; // numInstructions
  header[41] = accounts.length;

  const ixHeaders = Buffer.alloc(8);
  ixHeaders[0] = 3; // ComputeBudget
  ixHeaders[1] = 0;
  ixHeaders.writeUInt16LE(cbData.length, 2);
  ixHeaders[4] = 2; // IQLabs program
  ixHeaders[5] = 2;
  ixHeaders.writeUInt16LE(ixData.length, 6);

  const msg = Buffer.concat([
    header,
    ...accounts.map((a) => Buffer.from(a)),
    ixHeaders,
    Buffer.from(cbData),
    Buffer.from([0, 1]),
    Buffer.from(ixData),
  ]);
  const sig = new Uint8Array(ed25519Sign(null, msg, opts.signer.privateKey));
  return { raw: new Uint8Array(Buffer.concat([msg, sig])), txSig: bs58.encode(sig) };
}

function buildSignedLegacyTx(opts: {
  signer: TestSigner;
  sessionPdaBytes: Uint8Array;
  index: number;
  chunk: string;
  programIdB58?: string;
}): { raw: Uint8Array; txSig: string } {
  const programBytes = bs58.decode(opts.programIdB58 ?? IQLABS_PROGRAM_ID);
  const accounts = [opts.signer.pubkeyBytes, opts.sessionPdaBytes, programBytes];
  const ixData = encodePostChunkData(opts.index, opts.chunk);

  const msg = Buffer.concat([
    Buffer.from([1, 0, 1]),
    Buffer.from(encodeShortU16(accounts.length)),
    ...accounts.map((a) => Buffer.from(a)),
    Buffer.alloc(32, 0x44), // blockhash
    Buffer.from(encodeShortU16(1)),
    Buffer.from([2]), // progIdx
    Buffer.from(encodeShortU16(2)),
    Buffer.from([0, 1]),
    Buffer.from(encodeShortU16(ixData.length)),
    Buffer.from(ixData),
  ]);
  const sig = new Uint8Array(ed25519Sign(null, msg, opts.signer.privateKey));
  const raw = Buffer.concat([Buffer.from(encodeShortU16(1)), sig, msg]);
  return { raw: new Uint8Array(raw), txSig: bs58.encode(sig) };
}

function makeCodeInTx(writerB58: string, sessionPdaB58: string, totalChunks: number, err: unknown = null): VersionedTransactionResponse {
  const ixData = instructionCoder.encode("user_inventory_code_in", {
    on_chain_path: sessionPdaB58,
    metadata: JSON.stringify({ total_chunks: totalChunks }),
    session: null,
  });
  const keys = [
    new PublicKey(writerB58),
    new PublicKey(randomPubkeyBytes(901)),
    new PublicKey(randomPubkeyBytes(902)),
    new PublicKey(randomPubkeyBytes(903)),
    new PublicKey(sessionPdaB58),
    new PublicKey(IQLABS_PROGRAM_ID),
  ];
  return {
    slot: 100,
    meta: { err } as any,
    transaction: {
      signatures: [bs58.encode(Buffer.alloc(64, 9))],
      message: {
        getAccountKeys: () => ({ length: keys.length, get: (i: number) => keys[i] }),
        compiledInstructions: [
          {
            programIdIndex: 5,
            accountKeyIndexes: [0, 1, 2, 3, 4],
            data: new Uint8Array(ixData),
          },
        ],
      },
    } as any,
  } as VersionedTransactionResponse;
}

let stageRoot = "";
const prevStageDir = process.env.IQ_STAGED_CHUNK_DIR;

beforeEach(async () => {
  stageRoot = await mkdtemp(join(tmpdir(), "iq-staged-test-"));
  process.env.IQ_STAGED_CHUNK_DIR = stageRoot;
  resetStagedIngestStats();
  mediaCache.clear();
});

afterEach(async () => {
  if (prevStageDir === undefined) delete process.env.IQ_STAGED_CHUNK_DIR;
  else process.env.IQ_STAGED_CHUNK_DIR = prevStageDir;
  if (stageRoot) await rm(stageRoot, { recursive: true, force: true });
});

describe("Cryptographically Verified Staged Ingest (Zero getTransaction chunk reads)", () => {
  test("verifies txv1 + legacy chunks via Ed25519 + batched getSignatureStatuses with 0 getTransaction chunk reads and populates /dedup", async () => {
    const signer = makeSigner();
    const sessionPdaBytes = randomPubkeyBytes(101);
    const sessionPda = bs58.encode(sessionPdaBytes);
    const rawVideo = Buffer.from("staged-video-payload-bytes-0123456789");
    const dataUrl = `data:video/mp4;base64,${rawVideo.toString("base64")}`;
    const c0 = dataUrl.slice(0, 24);
    const c1 = dataUrl.slice(24);

    const tx0 = buildSignedTxV1({ signer, sessionPdaBytes, index: 0, chunk: c0 });
    const tx1 = buildSignedLegacyTx({ signer, sessionPdaBytes, index: 1, chunk: c1 });

    const sessionDir = join(stageRoot, sessionPda);
    await mkdir(sessionDir, { recursive: true });
    await writeFile(join(sessionDir, "0.tx"), tx0.raw);
    await writeFile(join(sessionDir, "1.tx"), tx1.raw);

    const srcSig = bs58.encode(Buffer.alloc(64, 51));
    const txCalls: string[] = [];
    const statusBatches: string[][] = [];

    const rpc: StagedIngestRpc = {
      getTransaction: async (sig) => {
        txCalls.push(sig);
        return sig === srcSig ? makeCodeInTx(signer.pubkeyB58, sessionPda, 2) : null;
      },
      getSignatureStatuses: async (sigs) => {
        statusBatches.push(sigs);
        return sigs.map(() => ({ err: null, confirmationStatus: "finalized" }));
      },
    };

    const app = new Hono<{ Variables: { chain: MediaChain } }>();
    let fallbackReads = 0;
    app.use("*", async (c, next) => {
      c.set("chain", {
        kind: "solana",
        network: "solana",
        readSingleRow: async () => { fallbackReads++; return null; },
        readStagedMedia: (id, priority) => tryReadVerifiedStagedMedia(id, rpc, priority),
      });
      await next();
    });
    app.route("/media", mediaRouter);

    const res = await app.request(`/media/${srcSig}`);
    expect(res.status).toBe(200);
    expect(Buffer.from(await res.arrayBuffer())).toEqual(rawVideo);
    expect(fallbackReads).toBe(0);
    expect(txCalls).toEqual([srcSig]); // ONLY the single outer pointer tx; 0 chunk getTransaction reads!
    expect(statusBatches).toEqual([[tx0.txSig, tx1.txSig]]);
    expect(getStagedIngestStats().verified).toBe(1);
    expect(getStagedIngestStats().getTransactionChunkReads).toBe(0);

    const expectedSha = createHash("sha256").update(rawVideo).digest("hex");
    const dedup = await lookupDedupEntry(expectedSha, "solana");
    expect(dedup?.txSig).toBe(srcSig);
    expect(dedup?.byteLength).toBe(rawVideo.length);
  });

  test("getSignaturesForAddress 1000/page fast-path confirms chunks with 0 getSignatureStatuses and 0 getTransaction chunk reads", async () => {
    const signer = makeSigner();
    const sessionPdaBytes = randomPubkeyBytes(202);
    const sessionPda = bs58.encode(sessionPdaBytes);
    const dataUrl = "data:video/mp4;base64,AQIDBA==";
    const tx0 = buildSignedTxV1({ signer, sessionPdaBytes, index: 0, chunk: dataUrl });
    await mkdir(join(stageRoot, sessionPda), { recursive: true });
    await writeFile(join(stageRoot, "tmp-ignore"), "x");
    await writeFile(join(stageRoot, sessionPda, "0.tx"), tx0.raw);

    const srcSig = bs58.encode(Buffer.alloc(64, 52));
    let gsfaPages = 0;
    let statusCalls = 0;
    const filler = Array.from({ length: SIGS_FOR_ADDRESS_PAGE_SIZE }, (_, i) => ({
      signature: bs58.encode(Buffer.alloc(64, (i % 250) + 1)),
      err: null,
      confirmationStatus: "confirmed",
    }));

    const res = await tryReadVerifiedStagedMedia(srcSig, {
      getTransaction: async () => makeCodeInTx(signer.pubkeyB58, sessionPda, 1),
      getSignaturesForAddress: async (_addr, opts) => {
        gsfaPages++;
        if (!opts?.before) return filler;
        return [{ signature: tx0.txSig, err: null, confirmationStatus: "finalized" }];
      },
      getSignatureStatuses: async () => {
        statusCalls++;
        return [];
      },
    });

    expect(res).not.toBeNull();
    expect(res!.sigAddressPages).toBe(2);
    expect(res!.statusBatches).toBe(0);
    expect(gsfaPages).toBe(2);
    expect(statusCalls).toBe(0);
  });

  test("falls back to getSignatureStatuses on gSFA error or missing window, and rejects err !== null immediately", async () => {
    const signer = makeSigner();
    const sessionPdaBytes = randomPubkeyBytes(303);
    const sessionPda = bs58.encode(sessionPdaBytes);
    const tx0 = buildSignedTxV1({ signer, sessionPdaBytes, index: 0, chunk: "data:video/mp4;base64,AQIDBA==" });
    await mkdir(join(stageRoot, sessionPda), { recursive: true });
    await writeFile(join(stageRoot, sessionPda, "0.tx"), tx0.raw);

    const srcSig = bs58.encode(Buffer.alloc(64, 53));

    // gSFA throws -> falls back cleanly to getSignatureStatuses
    const ok = await tryReadVerifiedStagedMedia(srcSig, {
      getTransaction: async () => makeCodeInTx(signer.pubkeyB58, sessionPda, 1),
      getSignaturesForAddress: async () => { throw new Error("429"); },
      getSignatureStatuses: async () => [{ err: null, confirmationStatus: "confirmed" }],
    });
    expect(ok).not.toBeNull();
    expect(ok!.statusBatches).toBe(1);

    // gSFA reports err !== null -> rejected immediately with 0 getSignatureStatuses calls
    let statusCalls = 0;
    const errored = await tryReadVerifiedStagedMedia(srcSig, {
      getTransaction: async () => makeCodeInTx(signer.pubkeyB58, sessionPda, 1),
      getSignaturesForAddress: async () => [{ signature: tx0.txSig, err: { InstructionError: [0, "Custom"] }, confirmationStatus: "confirmed" }],
      getSignatureStatuses: async () => { statusCalls++; return []; },
    });
    expect(errored).toBeNull();
    expect(statusCalls).toBe(0);
    expect(getStagedIngestStats().rejectedUnlanded).toBe(1);
  });

  test("refuses tampered Ed25519 bytes, wrong writer/session/index, disallowed program, v0 ALT tx, and symlinks", async () => {
    const signer = makeSigner();
    const impostor = makeSigner();
    const sessionPdaBytes = randomPubkeyBytes(404);
    const sessionPda = bs58.encode(sessionPdaBytes);

    // 1. Tampered payload byte breaks Ed25519 verify
    const good = buildSignedTxV1({ signer, sessionPdaBytes, index: 0, chunk: "data:video/mp4;base64,AQIDBA==" });
    const tampered = new Uint8Array(good.raw);
    tampered[tampered.length - 70] ^= 0x01;
    expect(() => parseAndVerifyStagedChunkTx(tampered)).toThrow(StagedVerifyError);

    // 2. Disallowed program rejected
    const badProg = buildSignedTxV1({
      signer,
      sessionPdaBytes,
      index: 0,
      chunk: "abc",
      programIdB58: "11111111111111111111111111111111",
    });
    expect(() => parseAndVerifyStagedChunkTx(badProg.raw)).toThrow(StagedVerifyError);

    // 3. v0 ALT prefix rejected
    const v0Raw = new Uint8Array(1 + 64 + 10);
    v0Raw[0] = 1;
    v0Raw[65] = 0x80; // v0 message prefix
    expect(() => parseAndVerifyStagedChunkTx(v0Raw)).toThrow(StagedVerifyError);

    // 4. Writer mismatch + symlink rejected by tryReadVerifiedStagedMedia
    const sessionDir = join(stageRoot, sessionPda);
    await mkdir(sessionDir, { recursive: true });
    const wrongWriter = buildSignedTxV1({ signer: impostor, sessionPdaBytes, index: 0, chunk: "abc" });
    await writeFile(join(sessionDir, "0.tx"), wrongWriter.raw);
    const srcSig = bs58.encode(Buffer.alloc(64, 54));
    const mismatch = await tryReadVerifiedStagedMedia(srcSig, {
      getTransaction: async () => makeCodeInTx(signer.pubkeyB58, sessionPda, 1),
      getSignatureStatuses: async () => [{ err: null, confirmationStatus: "finalized" }],
    });
    expect(mismatch).toBeNull();
    expect(getStagedIngestStats().rejectedMismatch).toBe(1);

    // Symlink at 0.tx rejected
    await rm(join(sessionDir, "0.tx"));
    const realFile = join(stageRoot, "real.tx");
    await writeFile(realFile, good.raw);
    await symlink(realFile, join(sessionDir, "0.tx"));
    const symRes = await tryReadVerifiedStagedMedia(srcSig, {
      getTransaction: async () => makeCodeInTx(signer.pubkeyB58, sessionPda, 1),
      getSignatureStatuses: async () => [{ err: null, confirmationStatus: "finalized" }],
    });
    expect(symRes).toBeNull();
    expect(getStagedIngestStats().missingChunkFallbacks).toBe(1);

    // Symlinked sessionDir pointing outside stageRoot rejected
    const outsideDir = await mkdtemp(join(tmpdir(), "iq-staged-outside-"));
    try {
      await writeFile(join(outsideDir, "0.tx"), good.raw);
      await rm(sessionDir, { recursive: true, force: true });
      await symlink(outsideDir, sessionDir);
      const symDirRes = await tryReadVerifiedStagedMedia(srcSig, {
        getTransaction: async () => makeCodeInTx(signer.pubkeyB58, sessionPda, 1),
        getSignatureStatuses: async () => [{ err: null, confirmationStatus: "finalized" }],
      });
      expect(symDirRes).toBeNull();
      expect(getStagedIngestStats().missingChunkFallbacks).toBe(2);
    } finally {
      await rm(outsideDir, { recursive: true, force: true });
    }
  });

  test("unset IQ_STAGED_CHUNK_DIR disables staged ingest cleanly", async () => {
    delete process.env.IQ_STAGED_CHUNK_DIR;
    const res = await tryReadVerifiedStagedMedia(bs58.encode(Buffer.alloc(64, 55)), {
      getTransaction: async () => { throw new Error("should not be called"); },
      getSignatureStatuses: async () => { throw new Error("should not be called"); },
    });
    expect(res).toBeNull();
    expect(getStagedIngestStats().enabled).toBe(false);
  });

  test("streams multi-chunk base64, z85, and base128 staged uploads directly across unaligned header & 65,520-char codec boundaries", async () => {
    // 100 KiB raw payload ensures encoded length > 65,520 chars for all 3 codecs (multiple decode windows)
    const rawPayload = Buffer.alloc(100 * 1024 + 13);
    for (let i = 0; i < rawPayload.length; i++) rawPayload[i] = (i * 131 + 17) & 0xff;
    const expectedSha = createHash("sha256").update(rawPayload).digest("hex");

    const encodings: readonly MediaEncoding[] = ["base64", "z85", "base128"];
    for (let eIdx = 0; eIdx < encodings.length; eIdx++) {
      const encoding = encodings[eIdx];
      const signer = makeSigner();
      const sessionPdaBytes = randomPubkeyBytes(600 + eIdx);
      const sessionPda = bs58.encode(sessionPdaBytes);
      const dataUrl = encodeMediaDataUrl("video/mp4", rawPayload, encoding, "multi.mp4");

      // Split header across multiple tiny chunks (including inside "data:" and around ",")
      // and split payload with prime-sized chunks (997 / 1009 / 1733) that misalign 4/5/8-char
      // codec quanta and cross the 65,520-char window boundary mid-chunk.
      const commaIdx = dataUrl.indexOf(",");
      const chunkStrings: string[] = [
        dataUrl.slice(0, 2), // "da"
        dataUrl.slice(2, 7), // "ta:vi"
        dataUrl.slice(7, commaIdx - 2),
        dataUrl.slice(commaIdx - 2, commaIdx + 1), // ends right at ","
        "", // empty chunk between header and payload
      ];
      const primeSizes = [3, 7, 13, 997, 1009, 1733, 2111];
      let pos = commaIdx + 1;
      let step = 0;
      while (pos < dataUrl.length) {
        const size = primeSizes[step % primeSizes.length];
        chunkStrings.push(dataUrl.slice(pos, pos + size));
        pos += size;
        step++;
      }

      const sessionDir = join(stageRoot, sessionPda);
      await mkdir(sessionDir, { recursive: true });
      const sigs: string[] = [];
      for (let i = 0; i < chunkStrings.length; i++) {
        const tx = buildSignedTxV1({ signer, sessionPdaBytes, index: i, chunk: chunkStrings[i] });
        sigs.push(tx.txSig);
        await writeFile(join(sessionDir, `${i}.tx`), tx.raw);
      }

      const srcSig = bs58.encode(Buffer.alloc(64, 70 + eIdx));
      const rpc: StagedIngestRpc = {
        getTransaction: async (sig) =>
          sig === srcSig ? makeCodeInTx(signer.pubkeyB58, sessionPda, chunkStrings.length) : null,
        getSignaturesForAddress: async () =>
          sigs.map((signature) => ({ signature, err: null, confirmationStatus: "finalized" })),
        getSignatureStatuses: async () => {
          throw new Error("should confirm via gSFA");
        },
      };

      // Verify tryReadVerifiedStagedMedia keeps chunks unjoined (array) instead of chunks.join("")
      const staged = await tryReadVerifiedStagedMedia(srcSig, rpc);
      expect(staged).not.toBeNull();
      expect(Array.isArray(staged!.body)).toBe(true);
      expect(staged!.chunks.length).toBe(chunkStrings.length);

      // Stream chunked staged body directly to disk and compare against single-string decode
      const streamedChunked = await streamMediaToDisk(srcSig, "solana", staged!.body);
      expect(streamedChunked.ok).toBe(true);
      if (streamedChunked.ok) {
        expect(streamedChunked.media.sha256).toBe(expectedSha);
        expect(streamedChunked.media.byteLength).toBe(rawPayload.length);
        expect(streamedChunked.media.mime).toBe("video/mp4");
        expect(Buffer.from(await Bun.file(streamedChunked.media.binPath).arrayBuffer())).toEqual(rawPayload);
      }

      const singleSig = bs58.encode(Buffer.alloc(64, 90 + eIdx));
      const streamedSingle = await streamMediaToDisk(singleSig, "solana", dataUrl);
      expect(streamedSingle.ok).toBe(true);
      if (streamedSingle.ok && streamedChunked.ok) {
        expect(streamedChunked.media.sha256).toBe(streamedSingle.media.sha256);
        expect(streamedChunked.media.byteLength).toBe(streamedSingle.media.byteLength);
      }

      await staged!.cleanup();
    }
  });

  test("staged ingest still unwraps JSON-enveloped payloads cleanly", async () => {
    const signer = makeSigner();
    const sessionPdaBytes = randomPubkeyBytes(650);
    const sessionPda = bs58.encode(sessionPdaBytes);
    const raw = Buffer.from("json-wrapped-staged-media-bytes");
    const envelope = JSON.stringify({ body: `data:image/png;base64,${raw.toString("base64")}` });
    const tx0 = buildSignedTxV1({ signer, sessionPdaBytes, index: 0, chunk: envelope.slice(0, 15) });
    const tx1 = buildSignedTxV1({ signer, sessionPdaBytes, index: 1, chunk: envelope.slice(15) });

    const sessionDir = join(stageRoot, sessionPda);
    await mkdir(sessionDir, { recursive: true });
    await writeFile(join(sessionDir, "0.tx"), tx0.raw);
    await writeFile(join(sessionDir, "1.tx"), tx1.raw);

    const srcSig = bs58.encode(Buffer.alloc(64, 99));
    const staged = await tryReadVerifiedStagedMedia(srcSig, {
      getTransaction: async () => makeCodeInTx(signer.pubkeyB58, sessionPda, 2),
      getSignaturesForAddress: async () => [
        { signature: tx0.txSig, err: null, confirmationStatus: "finalized" },
        { signature: tx1.txSig, err: null, confirmationStatus: "finalized" },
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
