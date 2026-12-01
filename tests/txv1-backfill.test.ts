import { describe, expect, test } from "bun:test";
import { BorshInstructionCoder } from "@coral-xyz/anchor";
import { contract } from "@iqlabs-official/solana-sdk";
import bs58 from "bs58";
import { decodeBackfillOuterTx, isTxSignedBy, reassembleSessionChunks } from "../src/backfill";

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

function makeTx(opts: {
  version?: "legacy" | 0 | 1;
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
    slot: 476_328_211,
    meta: {
      err: opts.err ?? null,
      ...(opts.loadedReadonly ? { loadedAddresses: { writable: [], readonly: opts.loadedReadonly } } : {}),
    },
    transaction: {
      signatures: ["5".repeat(88)],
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
