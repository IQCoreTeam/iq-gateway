import { Hono } from "hono";
import { Connection, PublicKey, LAMPORTS_PER_SOL } from "@solana/web3.js";
import {
  getAssociatedTokenAddress,
  getAccount,
  TokenAccountNotFoundError,
  TOKEN_PROGRAM_ID,
  TOKEN_2022_PROGRAM_ID,
} from "@solana/spl-token";
import { getTableMetaCached } from "../chain/solana";
import { MemoryCache } from "../cache";
import { isValidPublicKey } from "../utils";
import { verifySplGateBigInt } from "../verified/chain";

export const gateRouter = new Hono();

const MIN_SOL_FOR_POST = 0.005;
const GATE_CHECK_TTL = 30_000;

const gateRpc = new Connection(
  process.env.SOLANA_RPC_ENDPOINT || "https://api.mainnet-beta.solana.com",
);
const gateCache = new MemoryCache<string>(2000);

async function readSplOrToken2022Balance(
  conn: Connection,
  mintKey: PublicKey,
  walletKey: PublicKey,
): Promise<bigint> {
  let total = 0n;
  for (const programId of [TOKEN_PROGRAM_ID, TOKEN_2022_PROGRAM_ID]) {
    try {
      const ata = await getAssociatedTokenAddress(mintKey, walletKey, false, programId);
      const account = await getAccount(conn, ata, undefined, programId);
      total += BigInt(account.amount);
    } catch (err) {
      if (err instanceof TokenAccountNotFoundError) continue;
      // Invalid owner/program mismatch for the alternate token program is a non-match, not fatal.
      const msg = err instanceof Error ? err.message : String(err);
      if (/InvalidAccountOwner|TokenInvalidAccountOwnerError/i.test(msg)) continue;
      throw err;
    }
  }
  return total;
}

gateRouter.get("/:tablePda/check/:wallet", async (c) => {
  const tablePda = c.req.param("tablePda");
  const wallet = c.req.param("wallet");
  if (!isValidPublicKey(tablePda) || !isValidPublicKey(wallet)) {
    return c.json({ error: "invalid PDA or wallet" }, 400);
  }

  const cacheKey = `${tablePda}:${wallet}`;
  const cached = gateCache.get(cacheKey);
  if (cached) return c.json({ ...JSON.parse(cached), cached: true });

  try {
    const meta = await getTableMetaCached(tablePda);
    if (!meta) return c.json({ error: "table not found" }, 404);

    const walletKey = new PublicKey(wallet);
    const lamports = await gateRpc.getBalance(walletKey);
    const sol = lamports / LAMPORTS_PER_SOL;
    const meetsSol = sol >= MIN_SOL_FOR_POST;

    let tokenBalanceBigInt = 0n;
    let meetsToken = true;
    if (meta.gate) {
      tokenBalanceBigInt = await readSplOrToken2022Balance(
        gateRpc,
        new PublicKey(meta.gate.mint),
        walletKey,
      );
      const requiredAmount = BigInt(meta.gate.amount);
      const verified = verifySplGateBigInt(requiredAmount, tokenBalanceBigInt, true);
      meetsToken = verified.allowed;
    }

    const tokenBalance =
      tokenBalanceBigInt <= BigInt(Number.MAX_SAFE_INTEGER)
        ? Number(tokenBalanceBigInt)
        : tokenBalanceBigInt.toString();

    const body = {
      tablePda,
      wallet,
      sol,
      gate: meta.gate,
      tokenBalance,
      tokenBalanceRaw: tokenBalanceBigInt.toString(),
      meetsGate: meetsSol && meetsToken,
      minSol: MIN_SOL_FOR_POST,
    };
    gateCache.set(cacheKey, JSON.stringify(body), GATE_CHECK_TTL);
    return c.json({ ...body, cached: false });
  } catch (e) {
    console.error(`[gate] check failed for ${tablePda}/${wallet}:`, e instanceof Error ? e.message : e);
    return c.json({ error: "gate check failed" }, 500);
  }
});
