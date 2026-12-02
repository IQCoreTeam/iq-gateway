import { describe, expect, test } from "bun:test";
import { createHash } from "node:crypto";
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { BorshInstructionCoder } from "@coral-xyz/anchor";
import { contract } from "@iqlabs-official/solana-sdk";
import bs58 from "bs58";
import {
  decodeBackfillOuterTx,
  decodeBackfillSendCodeTx,
  isTxSignedBy,
  MAX_LINKED_LIST_DEPTH,
  reassembleLinkedListChunks,
  reassembleSessionChunks,
  type SendCodeChunk,
} from "../src/backfill";

const PROGRAM_ID = "9KLLchQVJpGkw4jPuUmnvqESdR7mtNCYr3qS4iQLabs";
const WRITER = "Writer1111111111111111111111111111111111111";
const COSIGNER = "CoSign1111111111111111111111111111111111111";
const ATTACKER = "Attack1111111111111111111111111111111111111";
const SESSION_PDA = "Sess111111111111111111111111111111111111111";

const coder = new BorshInstructionCoder(contract.IQ_IDL as any);

function decodeIx(ixData: string) {
  try {
    return coder.decode(Buffer.from(bs58.decode(ixData))) as { name: string; data: Record<string, any> } | null;
  } catch {
    return null;
  }
}

function encodeCodeIn(name: "user_inventory_code_in" | "db_code_in", onChainPath: string, metadata: string): string {
  const args = name === "db_code_in"
    ? { db_root_id: Buffer.from("iq"), table_seed: Buffer.from("feed"), on_chain_path: onChainPath, metadata, session: null }
    : { on_chain_path: onChainPath, metadata, session: null };
  const buf = coder.encode(name, args);
  return bs58.encode(buf);
}

function encodePostChunk(index: number, chunk: string): string {
  const buf = coder.encode("post_chunk", { index, chunk, method: 0, decode_break: 0 });
  return bs58.encode(buf);
}

function encodeSendCode(code: string, beforeTx: string, method = 0, decodeBreak = 0): string {
  const buf = coder.encode("send_code", { code, before_tx: beforeTx, method, decode_break: decodeBreak });
  return bs58.encode(buf);
}

function makeSig(seed: number): string {
  const bytes = Buffer.alloc(64, (seed % 251) + 1);
  bytes.writeUInt32BE(seed, 0);
  return bs58.encode(bytes);
}

function sha256Hex(value: string): string {
  return createHash("sha256").update(value).digest("hex");
}

function makeTx(opts: {
  version?: "legacy" | 0 | 1;
  signature?: string;
  slot?: number;
  blockTime?: number;
  signers: string[];
  nonSigners?: string[];
  loadedReadonly?: string[];
  programIdIndex?: number;
  ixData: string;
  err?: unknown;
  useCompiledInstructions?: boolean;
}) {
  const accountKeys = [...opts.signers, ...(opts.nonSigners ?? [])];
  const ix = {
    programIdIndex: opts.programIdIndex ?? accountKeys.indexOf(PROGRAM_ID),
    accounts: [0],
    data: opts.ixData,
  };
  const message: Record<string, unknown> = {
    header: { numRequiredSignatures: opts.signers.length },
    accountKeys,
  };
  if (opts.useCompiledInstructions) {
    message.compiledInstructions = [ix];
  } else {
    message.instructions = [ix];
  }
  return {
    version: opts.version ?? 1,
    slot: opts.slot ?? 476_328_211,
    ...(opts.blockTime !== undefined ? { blockTime: opts.blockTime } : {}),
    meta: {
      err: opts.err ?? null,
      ...(opts.loadedReadonly ? { loadedAddresses: { writable: [], readonly: opts.loadedReadonly } } : {}),
    },
    transaction: {
      signatures: [opts.signature ?? "5".repeat(88)],
      message,
    },
  };
}

describe("txv1 outer decode and anti-poisoning session reassembly", () => {
  test("decodes a v1 inline code_in transaction", () => {
    const metadata = JSON.stringify({ filename: "hello.txt", data: "hello-v1" });
    const tx = makeTx({
      version: 1,
      signers: [WRITER],
      nonSigners: [PROGRAM_ID],
      ixData: encodeCodeIn("user_inventory_code_in", "", metadata),
    });

    const outer = decodeBackfillOuterTx(tx, decodeIx);
    expect(outer).not.toBeNull();
    expect(outer!.writer).toBe(WRITER);
    expect(outer!.onChainPath).toBe("");
    expect(outer!.inlineData).toBe("hello-v1");
    expect(outer!.metadata).toBe(metadata);
  });

  test("decodes a v1 session code_in transaction and reassembles out-of-order v1 chunks", () => {
    const metadata = JSON.stringify({ filename: "big.bin", total_chunks: 3 });
    const outerTx = makeTx({
      version: 1,
      signers: [WRITER],
      nonSigners: [SESSION_PDA, PROGRAM_ID],
      ixData: encodeCodeIn("db_code_in", SESSION_PDA, metadata),
    });

    const outer = decodeBackfillOuterTx(outerTx, decodeIx);
    expect(outer).not.toBeNull();
    expect(outer!.onChainPath).toBe(SESSION_PDA);
    expect(outer!.writer).toBe(WRITER);
    expect(outer!.expectedTotalChunks).toBe(3);

    const sessionTxs = [
      makeTx({ version: 1, signers: [WRITER], nonSigners: [SESSION_PDA, PROGRAM_ID], ixData: encodePostChunk(2, "CCC") }),
      makeTx({ version: 1, signers: [WRITER], nonSigners: [SESSION_PDA, PROGRAM_ID], ixData: encodePostChunk(0, "AAA") }),
      makeTx({ version: 1, signers: [COSIGNER, WRITER], nonSigners: [SESSION_PDA, PROGRAM_ID], ixData: encodePostChunk(1, "BBB") }),
    ];

    expect(reassembleSessionChunks(sessionTxs, outer!.writer, outer!.expectedTotalChunks, decodeIx)).toBe("AAABBBCCC");
  });

  test("rejects poisoned post_chunk transactions from non-writer attackers", () => {
    const sessionTxs = [
      makeTx({ version: 1, signers: [WRITER], nonSigners: [SESSION_PDA, PROGRAM_ID], ixData: encodePostChunk(0, "REAL0") }),
      // Attacker signs chunk 0 after writer to try overwriting it
      makeTx({ version: 1, signers: [ATTACKER], nonSigners: [SESSION_PDA, PROGRAM_ID], ixData: encodePostChunk(0, "POISON0") }),
      // Attacker includes WRITER as a non-signer account key (index >= numRequiredSignatures)
      makeTx({ version: 1, signers: [ATTACKER], nonSigners: [WRITER, SESSION_PDA, PROGRAM_ID], ixData: encodePostChunk(1, "POISON1") }),
      makeTx({ version: 1, signers: [WRITER], nonSigners: [SESSION_PDA, PROGRAM_ID], ixData: encodePostChunk(1, "REAL1") }),
    ];

    expect(isTxSignedBy(sessionTxs[2], WRITER)).toBe(false);
    expect(isTxSignedBy(sessionTxs[3], WRITER)).toBe(true);
    expect(reassembleSessionChunks(sessionTxs, WRITER, 2, decodeIx)).toBe("REAL0REAL1");
  });

  test("skips failed outer transactions and failed session chunk transactions", () => {
    const failedOuter = makeTx({
      version: 1,
      signers: [WRITER],
      nonSigners: [PROGRAM_ID],
      ixData: encodeCodeIn("user_inventory_code_in", "", JSON.stringify({ data: "failed" })),
      err: { InstructionError: [0, { Custom: 6000 }] },
    });
    expect(decodeBackfillOuterTx(failedOuter, decodeIx)).toBeNull();

    const sessionTxs = [
      makeTx({ version: 1, signers: [WRITER], nonSigners: [SESSION_PDA, PROGRAM_ID], ixData: encodePostChunk(0, "GOOD0") }),
      makeTx({
        version: 1,
        signers: [WRITER],
        nonSigners: [SESSION_PDA, PROGRAM_ID],
        ixData: encodePostChunk(0, "FAILED_OVERWRITE"),
        err: { InstructionError: [0, "Custom"] },
      }),
      makeTx({ version: 1, signers: [WRITER], nonSigners: [SESSION_PDA, PROGRAM_ID], ixData: encodePostChunk(1, "GOOD1") }),
    ];
    expect(reassembleSessionChunks(sessionTxs, WRITER, 2, decodeIx)).toBe("GOOD0GOOD1");
  });

  test("returns null for incomplete or gapped sessions", () => {
    const gapped = [
      makeTx({ version: 1, signers: [WRITER], nonSigners: [SESSION_PDA, PROGRAM_ID], ixData: encodePostChunk(0, "A") }),
      makeTx({ version: 1, signers: [WRITER], nonSigners: [SESSION_PDA, PROGRAM_ID], ixData: encodePostChunk(2, "C") }),
    ];
    expect(reassembleSessionChunks(gapped, WRITER, undefined, decodeIx)).toBeNull();

    const short = [
      makeTx({ version: 1, signers: [WRITER], nonSigners: [SESSION_PDA, PROGRAM_ID], ixData: encodePostChunk(0, "A") }),
    ];
    expect(reassembleSessionChunks(short, WRITER, 2, decodeIx)).toBeNull();
  });

  test("resolves v0 transactions with program ID in loadedAddresses", () => {
    const tx = makeTx({
      version: 0,
      signers: [WRITER],
      nonSigners: [SESSION_PDA],
      loadedReadonly: [PROGRAM_ID],
      programIdIndex: 2,
      ixData: encodePostChunk(0, "V0_OK"),
      useCompiledInstructions: true,
    });
    expect(reassembleSessionChunks([tx], WRITER, 1, decodeIx)).toBe("V0_OK");
  });
});

describe("helius gTFA sends maxSupportedTransactionVersion: 1", () => {
  test("heliusGetTransactionsForAddressPage and heliusGetTransactionsForAddress pass txv1 and rotate on 429", () => {
    const result = Bun.spawnSync([process.execPath, "--eval", `
      import { strict as assert } from "node:assert";
      process.env.SOLANA_CLUSTER = "mainnet-beta";
      process.env.HELIUS_API_KEYS = "key-one,key-two";
      const calls = [];
      let rateLimitOnce = true;
      globalThis.fetch = async (url, init) => {
        const body = JSON.parse(String(init?.body ?? "{}"));
        calls.push({ url: String(url), body });
        if (rateLimitOnce && String(url).includes("key-one")) {
          rateLimitOnce = false;
          return new Response("rate limited", { status: 429 });
        }
        const page = body.params?.[1]?.paginationToken === "tok-2" ? 2 : 1;
        if (page === 1) {
          return new Response(JSON.stringify({
            jsonrpc: "2.0",
            id: 1,
            result: {
              data: Array.from({ length: 100 }, (_, i) => ({ version: 1, slot: 476328000 + i })),
              paginationToken: "tok-2",
            },
          }), { status: 200, headers: { "content-type": "application/json" } });
        }
        return new Response(JSON.stringify({
          jsonrpc: "2.0",
          id: 1,
          result: {
            data: [{ version: 1, slot: 476328200 }],
          },
        }), { status: 200, headers: { "content-type": "application/json" } });
      };
      const { heliusGetTransactionsForAddressPage, heliusGetTransactionsForAddress } = await import("./src/chain/solana/helius");
      const page1 = await heliusGetTransactionsForAddressPage("9KLLchQVJpGkw4jPuUmnvqESdR7mtNCYr3qS4iQLabs", {
        limit: 100,
        sortOrder: "asc",
        priority: "background",
      });
      assert.equal(page1.data.length, 100);
      assert.equal(page1.paginationToken, "tok-2");
      assert.equal(calls.length, 2);
      assert.equal(calls[0].body.params[1].maxSupportedTransactionVersion, 1);
      assert.equal(calls[0].body.params[1].sortOrder, "asc");
      assert.ok(calls[1].url.includes("key-two"));

      calls.length = 0;
      const all = await heliusGetTransactionsForAddress("Sess111111111111111111111111111111111111111", 500, "background");
      assert.equal(all.length, 101);
      assert.equal(calls.length, 2);
      assert.equal(calls[0].body.params[1].maxSupportedTransactionVersion, 1);
      assert.equal(calls[1].body.params[1].maxSupportedTransactionVersion, 1);
      assert.equal(calls[1].body.params[1].paginationToken, "tok-2");

      const pkg = await import("./node_modules/@iqlabs-official/solana-sdk/package.json");
      assert.equal(pkg.default.version, "0.3.7");
    `], { cwd: process.cwd(), stdout: "pipe", stderr: "pipe" });

    const stderr = new TextDecoder().decode(result.stderr);
    if (result.exitCode !== 0) {
      throw new Error(`subprocess failed (${result.exitCode}): ${stderr}`);
    }
    expect(result.exitCode).toBe(0);
  });
});

describe("send_code linked-list backfill decoding and verification", () => {
  test("decodes and reassembles mixed legacy, v0, and txv1 send_code linked-list chains", () => {
    const sig0 = makeSig(100);
    const sig1 = makeSig(101);
    const sig2 = makeSig(102);
    const outerSig = makeSig(103);

    const tx0 = makeTx({
      version: "legacy",
      signature: sig0,
      signers: [WRITER],
      nonSigners: [PROGRAM_ID],
      ixData: encodeSendCode("<!doctype html><html>", "Genesis", 0, 0),
    });
    const tx1 = makeTx({
      version: 0,
      signature: sig1,
      signers: [WRITER],
      nonSigners: [],
      loadedReadonly: [PROGRAM_ID],
      programIdIndex: 1,
      useCompiledInstructions: true,
      ixData: encodeSendCode("<body>hello-v0</body>", sig0, 2, 1),
    });
    const tx2 = makeTx({
      version: 1,
      signature: sig2,
      signers: [WRITER],
      nonSigners: [PROGRAM_ID],
      ixData: encodeSendCode("</html>", sig1, 0, 0),
    });
    const outerTx = makeTx({
      version: 1,
      signature: outerSig,
      signers: [WRITER],
      nonSigners: [PROGRAM_ID],
      ixData: encodeCodeIn(
        "db_code_in",
        sig2,
        JSON.stringify({ filename: "index.html", total_chunks: 3 }),
      ),
    });

    const chunkMap = new Map<string, SendCodeChunk>();
    for (const tx of [tx0, tx1, tx2]) {
      const parsed = decodeBackfillSendCodeTx(tx, decodeIx);
      expect(parsed).not.toBeNull();
      chunkMap.set(parsed!.signature, parsed!);
    }

    expect(chunkMap.get(sig1)).toEqual({
      signature: sig1,
      writer: WRITER,
      chunk: "<body>hello-v0</body>",
      beforeTx: sig0,
      method: 2,
      decodeBreak: 1,
    });

    const outer = decodeBackfillOuterTx(outerTx, decodeIx);
    expect(outer).not.toBeNull();
    expect(outer!.onChainPath).toBe(sig2);
    expect(outer!.expectedTotalChunks).toBe(3);

    const reassembled = reassembleLinkedListChunks(
      outer!.onChainPath,
      chunkMap,
      outer!.writer,
      outer!.expectedTotalChunks,
    );
    expect(reassembled).toBe("<!doctype html><html><body>hello-v0</body></html>");
  });

  test("rejects poisoned wrong-writer chunks, unsigned chunks, and failed meta.err chunks", () => {
    const sig0 = makeSig(200);
    const sig1 = makeSig(201);
    const sigFailed = makeSig(202);
    const sigUnsigned = makeSig(203);

    const good0 = decodeBackfillSendCodeTx(makeTx({
      version: 1,
      signature: sig0,
      signers: [WRITER],
      nonSigners: [PROGRAM_ID],
      ixData: encodeSendCode("PART0", "Genesis"),
    }), decodeIx)!;

    // Attacker signs chunk 1 even with WRITER listed as a non-signer
    const poisoned1 = decodeBackfillSendCodeTx(makeTx({
      version: 1,
      signature: sig1,
      signers: [ATTACKER],
      nonSigners: [WRITER, PROGRAM_ID],
      ixData: encodeSendCode("POISON1", sig0),
    }), decodeIx)!;
    expect(poisoned1.writer).toBe(ATTACKER);

    // Failed send_code tx must be discarded at decode time
    const failedChunk = decodeBackfillSendCodeTx(makeTx({
      version: 1,
      signature: sigFailed,
      signers: [WRITER],
      nonSigners: [PROGRAM_ID],
      ixData: encodeSendCode("FAILED", sig0),
      err: { InstructionError: [0, { Custom: 6000 }] },
    }), decodeIx);
    expect(failedChunk).toBeNull();

    // Unsigned tx (numRequiredSignatures: 0) must be rejected
    const unsignedChunk = decodeBackfillSendCodeTx(makeTx({
      version: 1,
      signature: sigUnsigned,
      signers: [],
      nonSigners: [WRITER, PROGRAM_ID],
      ixData: encodeSendCode("UNSIGNED", "Genesis"),
    }), decodeIx);
    expect(unsignedChunk).toBeNull();

    const map = new Map<string, SendCodeChunk>([
      [good0.signature, good0],
      [poisoned1.signature, poisoned1],
    ]);

    expect(reassembleLinkedListChunks(sig1, map, WRITER, 2)).toBeNull();
    expect(reassembleLinkedListChunks(sigFailed, map, WRITER, 2)).toBeNull();
  });

  test("enforces cycle detection, max depth guard, and incomplete-chain rejection", () => {
    const sigA = makeSig(300);
    const sigB = makeSig(301);
    const sigSelf = makeSig(302);
    const sigMissingPrev = makeSig(303);
    const sigEmptyPrev = makeSig(304);
    const sigGenesis = makeSig(305);

    const map = new Map<string, SendCodeChunk>([
      [sigA, { signature: sigA, writer: WRITER, chunk: "A", beforeTx: sigB, method: 0, decodeBreak: 0 }],
      [sigB, { signature: sigB, writer: WRITER, chunk: "B", beforeTx: sigA, method: 0, decodeBreak: 0 }],
      [sigSelf, { signature: sigSelf, writer: WRITER, chunk: "S", beforeTx: sigSelf, method: 0, decodeBreak: 0 }],
      [sigMissingPrev, { signature: sigMissingPrev, writer: WRITER, chunk: "M", beforeTx: makeSig(399), method: 0, decodeBreak: 0 }],
      [sigEmptyPrev, { signature: sigEmptyPrev, writer: WRITER, chunk: "E", beforeTx: "", method: 0, decodeBreak: 0 }],
      [sigGenesis, { signature: sigGenesis, writer: WRITER, chunk: "G", beforeTx: "Genesis", method: 0, decodeBreak: 0 }],
    ]);

    expect(reassembleLinkedListChunks(sigA, map, WRITER)).toBeNull();
    expect(reassembleLinkedListChunks(sigSelf, map, WRITER)).toBeNull();
    expect(reassembleLinkedListChunks(sigMissingPrev, map, WRITER)).toBeNull();
    expect(reassembleLinkedListChunks(sigEmptyPrev, map, WRITER)).toBeNull();
    expect(reassembleLinkedListChunks(SESSION_PDA, map, WRITER)).toBeNull();
    expect(reassembleLinkedListChunks(sigGenesis, map, WRITER, 2)).toBeNull();
    expect(reassembleLinkedListChunks(sigGenesis, map, WRITER, 1)).toBe("G");

    // Depth guard: MAX_LINKED_LIST_DEPTH succeeds, MAX_LINKED_LIST_DEPTH + 1 is rejected
    const deepMap = new Map<string, SendCodeChunk>();
    let prev = "Genesis";
    let atLimitSig = "";
    let overLimitSig = "";
    for (let i = 1; i <= MAX_LINKED_LIST_DEPTH + 1; i++) {
      const sig = makeSig(10_000 + i);
      deepMap.set(sig, { signature: sig, writer: WRITER, chunk: "x", beforeTx: prev, method: 0, decodeBreak: 0 });
      if (i === MAX_LINKED_LIST_DEPTH) atLimitSig = sig;
      if (i === MAX_LINKED_LIST_DEPTH + 1) overLimitSig = sig;
      prev = sig;
    }
    const atLimit = reassembleLinkedListChunks(atLimitSig, deepMap, WRITER);
    expect(atLimit).not.toBeNull();
    expect(atLimit!.length).toBe(MAX_LINKED_LIST_DEPTH);
    expect(reassembleLinkedListChunks(overLimitSig, deepMap, WRITER)).toBeNull();
  });

  test("runBackfill resolves forward and reverse linked-list chains with zero extra RPC and never caches data:null", () => {
    const tmpDir = mkdtempSync(join(tmpdir(), "iq-gw-linked-list-test-"));
    try {
      const result = Bun.spawnSync([process.execPath, "--eval", `
        import { strict as assert } from "node:assert";
        import { BorshInstructionCoder } from "@coral-xyz/anchor";
        import { contract } from "@iqlabs-official/solana-sdk";
        import bs58 from "bs58";

        process.env.CACHE_DIR = ${JSON.stringify(tmpDir)};
        process.env.SOLANA_CLUSTER = "mainnet-beta";
        process.env.HELIUS_API_KEY = "test-key";

        const PROGRAM_ID = "9KLLchQVJpGkw4jPuUmnvqESdR7mtNCYr3qS4iQLabs";
        const WRITER = "Writer1111111111111111111111111111111111111";
        const ATTACKER = "Attack1111111111111111111111111111111111111";
        const coder = new BorshInstructionCoder(contract.IQ_IDL);
        const makeSig = (n) => {
          const b = Buffer.alloc(64, (n % 251) + 1);
          b.writeUInt32BE(n, 0);
          return bs58.encode(b);
        };
        const encSend = (code, before_tx) => bs58.encode(coder.encode("send_code", { code, before_tx, method: 0, decode_break: 0 }));
        const encOuter = (on_chain_path, metadata) => bs58.encode(coder.encode("user_inventory_code_in", { on_chain_path, metadata, session: null }));
        const mk = (sig, slot, signers, ixData, version = 1, err = null) => ({
          version,
          slot,
          blockTime: 1795846000 + slot - 474847270,
          meta: { err },
          transaction: {
            signatures: [sig],
            message: {
              header: { numRequiredSignatures: signers.length },
              accountKeys: [...signers, PROGRAM_ID],
              instructions: [{ programIdIndex: signers.length, accounts: [0], data: ixData }],
            },
          },
        });

        // Chain 1 (forward order, txv1): 3 chunks
        const f0 = makeSig(501), f1 = makeSig(502), f2 = makeSig(503), fOuter = makeSig(504);
        // Chain 2 (reverse order, legacy + txv1): outer arrives BEFORE its chunks
        const r0 = makeSig(511), r1 = makeSig(512), rOuter = makeSig(513);
        // Chain 3 (incomplete): missing earlier chunk
        const incTail = makeSig(521), incOuter = makeSig(522);
        // Chain 4 (poisoned wrong-writer tail)
        const p0 = makeSig(531), p1 = makeSig(532), pOuter = makeSig(533);

        const pageTxs = [
          mk(f0, 474847271, [WRITER], encSend("AAA", "Genesis"), 1),
          mk(f1, 474847272, [WRITER], encSend("BBB", f0), 1),
          mk(f2, 474847273, [WRITER], encSend("CCC", f1), 1),
          mk(fOuter, 474847274, [WRITER], encOuter(f2, JSON.stringify({ filename: "fwd.txt", total_chunks: 3 })), 1),
          // Reverse-order chain
          mk(rOuter, 474847275, [WRITER], encOuter(r1, JSON.stringify({ filename: "rev.txt", total_chunks: 2 })), 1),
          mk(r1, 474847276, [WRITER], encSend("SECOND", r0), "legacy"),
          mk(r0, 474847277, [WRITER], encSend("FIRST-", "Genesis"), 1),
          // Incomplete chain
          mk(incTail, 474847278, [WRITER], encSend("TAIL_ONLY", makeSig(999)), 1),
          mk(incOuter, 474847279, [WRITER], encOuter(incTail, JSON.stringify({ filename: "inc.txt", total_chunks: 2 })), 1),
          // Poisoned chain
          mk(p0, 474847280, [WRITER], encSend("OK", "Genesis"), 1),
          mk(p1, 474847281, [ATTACKER], encSend("BAD", p0), 1),
          mk(pOuter, 474847282, [WRITER], encOuter(p1, JSON.stringify({ filename: "poison.txt", total_chunks: 2 })), 1),
        ];

        let rpcCalls = 0;
        globalThis.fetch = async (_url, init) => {
          rpcCalls++;
          const body = JSON.parse(String(init?.body ?? "{}"));
          assert.equal(body.method, "getTransactionsForAddress");
          return new Response(JSON.stringify({ jsonrpc: "2.0", id: 1, result: { data: pageTxs } }), {
            status: 200,
            headers: { "content-type": "application/json" },
          });
        };

        const { initCacheStore } = await import("./src/cache/store");
        const { getDiskCache } = await import("./src/cache");
        const { runBackfill } = await import("./src/backfill");

        await initCacheStore();
        const stats = await runBackfill(474847270);
        assert.equal(rpcCalls, 1);
        assert.equal(stats.cached, 2);
        assert.equal(stats.linkedLists, 2);

        const fwdEntry = JSON.parse((await getDiskCache("meta", "data:" + fOuter)).toString("utf8"));
        assert.equal(fwdEntry.data, "AAABBBCCC");
        assert.equal(fwdEntry.signer, WRITER);
        assert.equal(fwdEntry.slot, 474847274);

        const revEntry = JSON.parse((await getDiskCache("meta", "data:" + rOuter)).toString("utf8"));
        assert.equal(revEntry.data, "FIRST-SECOND");
        assert.equal(revEntry.signer, WRITER);

        assert.equal(await getDiskCache("meta", "data:" + incOuter), null);
        assert.equal(await getDiskCache("meta", "data:" + pOuter), null);
      `], { cwd: process.cwd(), stdout: "pipe", stderr: "pipe" });

      const stderr = new TextDecoder().decode(result.stderr);
      if (result.exitCode !== 0) {
        throw new Error(`subprocess failed (${result.exitCode}): ${stderr}`);
      }
      expect(result.exitCode).toBe(0);
    } finally {
      rmSync(tmpDir, { recursive: true, force: true });
    }
  });

  test("reconstructs real mainnet Epoch 1099 txv1 linked-list files byte-for-byte with exact SHA-256", () => {
    const proofPath = resolve(process.cwd(), "../bz-infra/proof/epoch-1099-iq-txs.jsonl");
    if (!existsSync(proofPath)) return;

    const rows = readFileSync(proofPath, "utf8")
      .trim()
      .split("\n")
      .map((line) => JSON.parse(line) as {
        signature: string;
        slot: number;
        block_time: number | null;
        tx_version: "legacy" | "v0" | "v1";
        succeeded: boolean;
        required_signers: string[];
        instructions: Array<{ accounts: string[]; data: string }>;
      });

    const gTfaTxs = rows.map((row) => {
      const accountKeys = [...row.required_signers];
      for (const ix of row.instructions) {
        for (const acc of ix.accounts) {
          if (!accountKeys.includes(acc)) accountKeys.push(acc);
        }
      }
      if (!accountKeys.includes(PROGRAM_ID)) accountKeys.push(PROGRAM_ID);
      const programIdIndex = accountKeys.indexOf(PROGRAM_ID);
      return {
        version: row.tx_version === "v1" ? 1 : row.tx_version === "v0" ? 0 : "legacy",
        slot: row.slot,
        blockTime: row.block_time,
        meta: { err: row.succeeded ? null : { InstructionError: [0, "Custom"] } },
        transaction: {
          signatures: [row.signature],
          message: {
            header: { numRequiredSignatures: row.required_signers.length },
            accountKeys,
            instructions: row.instructions.map((ix) => ({
              programIdIndex,
              accounts: ix.accounts.map((acc) => accountKeys.indexOf(acc)),
              data: bs58.encode(Buffer.from(ix.data, "base64")),
            })),
          },
        },
      };
    });

    // Direct unit-level decode + reassembly check across all 20 real mainnet txs
    const chunkMap = new Map<string, SendCodeChunk>();
    const outers = new Map<string, NonNullable<ReturnType<typeof decodeBackfillOuterTx>>>();
    for (const tx of gTfaTxs) {
      const sc = decodeBackfillSendCodeTx(tx, decodeIx);
      if (sc) chunkMap.set(sc.signature, sc);
      const outer = decodeBackfillOuterTx(tx, decodeIx);
      if (outer) outers.set(tx.transaction.signatures[0], outer);
    }

    expect(chunkMap.size).toBe(15);
    expect(outers.size).toBe(5);

    const indexSig = "5LubL7Kjd6awn3XgtRUSnpJkYvA3UBD5LTQ1fS1qMbRfpdbfrjgfo5e6kSeDBmbXkxxCwSx9FaPBVLGcuPkXhWVa";
    const makerSig = "3qW4rLH9T11ZzWWgRrWT1JJjdJ6fxbYx2P1ZFnEtckrwBecfZpv9kyCGhg4y11GLbGnrHhfzicGbJq1Lmgc8qT92";
    const treeSig = "3NR3nJfkFvTrwHJfv1ywgRrRTrSr2jR4uVLiekRT23A9j44G4aKjNDUAfQPgQN9SzzV2JmCREUMhwxHVaeu9rh5R";
    const incompleteSig = "23BhoBJKp34WfhhUF8jqruSijZ3XjRLMKa4eDJAmNTJnvHnvCut8vhhUFjBWc5FhjKoDX979XTvhroAH7sdnN33u";
    const inlineSig = "4PNiFofWj1ohnsc26frZziiq7YkYBEYiY42voGGSrCx2A3YHV1rBnt8dcDaTwzDwAuZTHbuhjMS7JX6yeDUgnYuF";

    const indexOuter = outers.get(indexSig)!;
    const indexData = reassembleLinkedListChunks(indexOuter.onChainPath, chunkMap, indexOuter.writer, indexOuter.expectedTotalChunks)!;
    expect(indexData.length).toBe(9580);
    expect(sha256Hex(indexData)).toBe("7b96e1d6faaf79e639e83d565317ab8b97b896cf5b6c6bce149bd6e9cbc43545");
    expect(Buffer.from(indexData, "base64").toString("utf8").startsWith("<!doctype html>")).toBe(true);

    const makerOuter = outers.get(makerSig)!;
    const makerData = reassembleLinkedListChunks(makerOuter.onChainPath, chunkMap, makerOuter.writer, makerOuter.expectedTotalChunks)!;
    expect(makerData.length).toBe(11592);
    expect(sha256Hex(makerData)).toBe("e8d6c11c0f3f7faba1d1199dd47ca741c1eae5424ebd6a0850db6d56b490e09a");
    expect(Buffer.from(makerData, "base64").toString("utf8").startsWith("<!doctype html>")).toBe(true);

    const treeOuter = outers.get(treeSig)!;
    const treeData = reassembleLinkedListChunks(treeOuter.onChainPath, chunkMap, treeOuter.writer, treeOuter.expectedTotalChunks)!;
    expect(treeData.length).toBe(14808);
    expect(sha256Hex(treeData)).toBe("a8808699ad52036bb5569a1a925d055de54106cbe23aa4e776c0f85ef1ad481a");

    const incompleteOuter = outers.get(incompleteSig)!;
    expect(reassembleLinkedListChunks(incompleteOuter.onChainPath, chunkMap, incompleteOuter.writer, incompleteOuter.expectedTotalChunks)).toBeNull();

    const inlineOuter = outers.get(inlineSig)!;
    expect(inlineOuter.inlineData!.length).toBe(304);
    expect(sha256Hex(inlineOuter.inlineData!)).toBe("be3eae1e254d0cb33506e6f056d7e4f719d900bf3b2a851a105d304c3331e953");

    // Full runBackfill() check in both forward and reverse page order with zero extra RPC calls
    for (const reversed of [false, true]) {
      const tmpDir = mkdtempSync(join(tmpdir(), `iq-gw-e1099-${reversed ? "rev" : "fwd"}-`));
      try {
        const feedPath = join(tmpDir, "feed.json");
        writeFileSync(feedPath, JSON.stringify(reversed ? [...gTfaTxs].reverse() : gTfaTxs));
        const result = Bun.spawnSync([process.execPath, "--eval", `
          import { strict as assert } from "node:assert";
          import { createHash } from "node:crypto";
          import { readFileSync } from "node:fs";
          process.env.CACHE_DIR = ${JSON.stringify(tmpDir)};
          process.env.SOLANA_CLUSTER = "mainnet-beta";
          process.env.HELIUS_API_KEY = "test-key";

          const feed = JSON.parse(readFileSync(${JSON.stringify(feedPath)}, "utf8"));
          let calls = 0;
          globalThis.fetch = async () => {
            calls++;
            return new Response(JSON.stringify({ jsonrpc: "2.0", id: 1, result: { data: feed } }), {
              status: 200,
              headers: { "content-type": "application/json" },
            });
          };

          const { initCacheStore } = await import("./src/cache/store");
          const { getDiskCache } = await import("./src/cache");
          const { runBackfill } = await import("./src/backfill");

          await initCacheStore();
          const stats = await runBackfill(474847270);
          assert.equal(calls, 1);
          assert.equal(stats.scanned, 20);
          assert.equal(stats.cached, 4);
          assert.equal(stats.linkedLists, 3);

          const sha = (s) => createHash("sha256").update(s).digest("hex");
          const idx = JSON.parse((await getDiskCache("meta", "data:${indexSig}")).toString("utf8"));
          assert.equal(idx.data.length, 9580);
          assert.equal(sha(idx.data), "7b96e1d6faaf79e639e83d565317ab8b97b896cf5b6c6bce149bd6e9cbc43545");

          const mkr = JSON.parse((await getDiskCache("meta", "data:${makerSig}")).toString("utf8"));
          assert.equal(mkr.data.length, 11592);
          assert.equal(sha(mkr.data), "e8d6c11c0f3f7faba1d1199dd47ca741c1eae5424ebd6a0850db6d56b490e09a");

          const tree = JSON.parse((await getDiskCache("meta", "data:${treeSig}")).toString("utf8"));
          assert.equal(tree.data.length, 14808);
          assert.equal(sha(tree.data), "a8808699ad52036bb5569a1a925d055de54106cbe23aa4e776c0f85ef1ad481a");

          const inl = JSON.parse((await getDiskCache("meta", "data:${inlineSig}")).toString("utf8"));
          assert.equal(inl.data.length, 304);
          assert.equal(sha(inl.data), "be3eae1e254d0cb33506e6f056d7e4f719d900bf3b2a851a105d304c3331e953");

          assert.equal(await getDiskCache("meta", "data:${incompleteSig}"), null);
        `], { cwd: process.cwd(), stdout: "pipe", stderr: "pipe" });

        const stderr = new TextDecoder().decode(result.stderr);
        if (result.exitCode !== 0) {
          throw new Error(`epoch 1099 subprocess (${reversed ? "rev" : "fwd"}) failed (${result.exitCode}): ${stderr}`);
        }
        expect(result.exitCode).toBe(0);
      } finally {
        rmSync(tmpDir, { recursive: true, force: true });
      }
    }
  });
});
