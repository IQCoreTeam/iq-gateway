import { Hono } from "hono";
import { MemoryCache, TTL, getDiskCache, setDiskCache, deduped } from "../cache";
import {
  getBlockedContent,
  blockedContentResponse,
  writeUnlessDenied,
  registerModerationPurgeHook,
} from "../cache/moderation";
import { buildVerifiabilityHeaders, etagMatches } from "../http-verifiability";
import { isFreshParam } from "../utils";
import { resolveAdapter, type AdapterEnv } from "../chain/adapter";

export const dataRouter = new Hono<AdapterEnv>();

const dataCache = new MemoryCache<string>(500, 16 * 1024 * 1024);
const inflight = new Map<string, Promise<string>>();

registerModerationPurgeHook((id) => {
  for (const entry of dataCache.snapshot(false)) {
    if (entry.key.includes(id)) dataCache.delete(entry.key);
  }
});

dataRouter.get("/:id", async (c) => {
  const id = c.req.param("id");
  const { chain, network } = resolveAdapter(c);
  if (!chain.validateId(id)) {
    return c.json({ error: chain.kind === "evm" ? "invalid tx hash" : "invalid signature" }, 400);
  }

  const blocked = await getBlockedContent(id);
  if (blocked) return blockedContentResponse(blocked);

  const fresh = isFreshParam(c.req.query("fresh"));
  const diskKey = `data:${id}`;
  const memKey = chain.kind === "solana" ? diskKey : `${network}:${diskKey}`;

  let result: string | null = null;
  if (!fresh) {
    result = dataCache.get(memKey);
    if (!result) {
      const disk = await getDiskCache("meta", diskKey, network);
      if (disk) {
        result = new TextDecoder().decode(disk);
        dataCache.set(memKey, result, TTL.META_IMMUTABLE);
      }
    }
  }

  if (!result) {
    try {
      result = await deduped(inflight, memKey, async () => {
        const asset = await chain.readAsset(id);
        if (chain.kind === "evm") {
          return JSON.stringify({
            data: asset.data,
            metadata: asset.metadata,
            txHash: id,
            signer: asset.signer,
            blockTime: asset.blockTime,
            blockNumber: "blockNumber" in asset ? asset.blockNumber : null,
          });
        }
        return JSON.stringify({
          data: asset.data,
          metadata: asset.metadata,
          signature: id,
          signer: asset.signer,
          blockTime: asset.blockTime,
          slot: "slot" in asset ? asset.slot : null,
        });
      });

      await writeUnlessDenied(id, async () => {
        dataCache.set(memKey, result!, TTL.META_IMMUTABLE);
        await setDiskCache("meta", diskKey, Buffer.from(result!), network);
      });
    } catch (e: unknown) {
      const msg = e instanceof Error ? e.message : "unknown error";
      if (msg.includes("not found") || msg.includes("instruction not found") || msg.includes("Unexpected function")) {
        return c.json(
          chain.kind === "evm"
            ? { error: "transaction or codeIn calldata not found" }
            : { error: "transaction or code-in instruction not found" },
          404,
        );
      }
      console.error("[/data] fetch error:", msg);
      return c.json({ error: "failed to fetch transaction data" }, 500);
    }
  }

  // Re-check moderation in case block arrived during in-flight read.
  const blockedAfter = await getBlockedContent(id);
  if (blockedAfter) return blockedContentResponse(blockedAfter);

  const parsed = JSON.parse(result) as { slot?: number | null };
  const verif = buildVerifiabilityHeaders({
    body: result,
    resolvedId: id,
    chain: network,
    slot: typeof parsed.slot === "number" ? parsed.slot : null,
  });

  if (etagMatches(c.req.header("If-None-Match"), verif.ETag)) {
    return c.body(null, 304, { ETag: verif.ETag, "X-IQ-Resolved-Id": id, "X-IQ-Chain": network });
  }

  return c.body(result, 200, {
    "Content-Type": "application/json; charset=UTF-8",
    "Cache-Control": "public, max-age=31536000, immutable",
    ...verif,
  });
});
