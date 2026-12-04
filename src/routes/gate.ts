// Unified /gate/* routes for Solana and EVM token-gated tables.
// Solana: GET /gate/:tablePda/check/:wallet (SPL + Token-2022, BigInt-safe, pooled RPC)
// EVM:    GET /gate/:dbRootId/:tableName/check/:wallet (ERC-20/ERC-721 balanceOf, BigInt-safe)

import { Hono } from "hono";
import { type Connection, PublicKey, LAMPORTS_PER_SOL } from "@solana/web3.js";
import {
  getAssociatedTokenAddress,
  getAccount,
  TokenAccountNotFoundError,
  TOKEN_PROGRAM_ID,
  TOKEN_2022_PROGRAM_ID,
} from "@solana/spl-token";
import { Contract, isAddress, formatEther } from "ethers";
import { getTableMetaCached } from "../chain/solana";
import { withSolanaRpc } from "../chain/solana/rpc-pool";
import { MemoryCache, deduped } from "../cache";
import { isValidPublicKey, isFreshParam } from "../utils";
import { verifySplGateBigInt } from "../verified/chain";
import type { AdapterEnv } from "../chain/adapter";
import type { EvmWrapper } from "../chain/wrappers";

export const gateRouter = new Hono<AdapterEnv>();

const MIN_SOL_FOR_POST = 0.005;
const MIN_NATIVE_FOR_POST = 0n;
const GATE_CHECK_TTL = 30_000;

const gateCache = new MemoryCache<string>(2000);
const gateInflight = new Map<string, Promise<unknown>>();
const ERC20_ABI = ["function balanceOf(address) view returns (uint256)"];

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
      const msg = err instanceof Error ? err.message : String(err);
      if (/InvalidAccountOwner|TokenInvalidAccountOwnerError/i.test(msg)) continue;
      throw err;
    }
  }
  return total;
}

// Solana: GET /gate/:tablePda/check/:wallet
gateRouter.get("/:tablePda/check/:wallet", async (c) => {
  const tablePda = c.req.param("tablePda");
  const wallet = c.req.param("wallet");
  if (!isValidPublicKey(tablePda) || !isValidPublicKey(wallet)) {
    return c.json({ error: "invalid PDA or wallet" }, 400);
  }

  const fresh = isFreshParam(c.req.query("fresh"));
  const cacheKey = `sol:${tablePda}:${wallet}`;
  if (!fresh) {
    const cached = gateCache.get(cacheKey);
    if (cached) return c.json({ ...JSON.parse(cached), cached: true });
  }

  try {
    const body = await deduped(gateInflight, `gate:${cacheKey}`, async () => {
      const meta = await getTableMetaCached(tablePda);
      if (!meta) return null;

      const walletKey = new PublicKey(wallet);
      const lamports = await withSolanaRpc((conn) => conn.getBalance(walletKey));
      const sol = lamports / LAMPORTS_PER_SOL;
      const meetsSol = sol >= MIN_SOL_FOR_POST;

      let tokenBalanceBigInt = 0n;
      let meetsToken = true;
      if (meta.gate) {
        const mintKey = new PublicKey(meta.gate.mint);
        tokenBalanceBigInt = await withSolanaRpc((conn) =>
          readSplOrToken2022Balance(conn, mintKey, walletKey),
        );
        const requiredAmount = BigInt(meta.gate.amount);
        const verified = verifySplGateBigInt(requiredAmount, tokenBalanceBigInt, true);
        meetsToken = verified.allowed;
      }

      const tokenBalance =
        tokenBalanceBigInt <= BigInt(Number.MAX_SAFE_INTEGER)
          ? Number(tokenBalanceBigInt)
          : tokenBalanceBigInt.toString();

      const result = {
        tablePda,
        wallet,
        sol,
        gate: meta.gate,
        tokenBalance,
        tokenBalanceRaw: tokenBalanceBigInt.toString(),
        meetsGate: meetsSol && meetsToken,
        minSol: MIN_SOL_FOR_POST,
      };
      gateCache.set(cacheKey, JSON.stringify(result), GATE_CHECK_TTL);
      return result;
    });

    if (!body) return c.json({ error: "table not found" }, 404);
    return c.json({ ...body, cached: false });
  } catch (e) {
    console.error(`[gate] check failed for ${tablePda}/${wallet}:`, e instanceof Error ? e.message : e);
    return c.json({ error: "gate check failed" }, 500);
  }
});

// EVM: GET /gate/:dbRootId/:tableName/check/:wallet
gateRouter.get("/:dbRootId/:tableName/check/:wallet", async (c) => {
  const dbRootId = c.req.param("dbRootId");
  const tableName = c.req.param("tableName");
  const wallet = c.req.param("wallet");
  if (!isAddress(wallet)) return c.json({ error: "invalid wallet" }, 400);

  const chain = c.get("chain") as EvmWrapper | undefined;
  const network = c.get("network") || "sepolia";
  if (!chain || chain.kind !== "evm") {
    return c.json({ error: "EVM chain adapter required for dbRootId/tableName gate" }, 400);
  }

  const fresh = isFreshParam(c.req.query("fresh"));
  const cacheKey = `${network}::${dbRootId}::${tableName}::${wallet.toLowerCase()}`;
  if (!fresh) {
    const cached = gateCache.get(cacheKey);
    if (cached) return c.json({ ...JSON.parse(cached), cached: true });
  }

  try {
    const body = await deduped(gateInflight, `gate:${cacheKey}`, async () => {
      const meta = await chain.getTableMetaCached(dbRootId, tableName);
      if (!meta) return null;

      const provider = chain.getProvider();
      const wei = await provider.getBalance(wallet);
      const nativeBalance = Number(formatEther(wei));
      const minNative = Number(formatEther(MIN_NATIVE_FOR_POST));
      const meetsNative = wei >= MIN_NATIVE_FOR_POST;

      let tokenBalance = "0";
      let meetsToken = true;
      if (meta.gate) {
        const requiredAmount = BigInt(meta.gate.amount);
        try {
          const erc = new Contract(meta.gate.mint, ERC20_ABI, provider);
          const bal: bigint = await erc.balanceOf(wallet);
          tokenBalance = bal.toString();
          meetsToken = verifySplGateBigInt(requiredAmount, bal, true).allowed;
        } catch {
          // Token contract not deployed or wallet has no entry -> zero balance.
          meetsToken = requiredAmount === 0n;
        }
      }

      const result = {
        dbRootId,
        tableName,
        wallet,
        nativeBalance,
        nativeSymbol: chain.config.currency,
        gate: meta.gate,
        tokenBalance,
        meetsGate: meetsNative && meetsToken,
        minNative,
      };
      gateCache.set(cacheKey, JSON.stringify(result), GATE_CHECK_TTL);
      return result;
    });

    if (!body) return c.json({ error: "table not found" }, 404);
    return c.json({ ...body, cached: false });
  } catch (e) {
    console.error(`[gate] check failed for ${dbRootId}/${tableName}/${wallet}:`, e instanceof Error ? e.message : e);
    return c.json({ error: "gate check failed" }, 500);
  }
});
