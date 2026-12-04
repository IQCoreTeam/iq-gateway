import { Hono } from "hono";
import { MemoryCache, TTL, getDiskCache, setDiskCache, deduped } from "../cache";
import { isFreshParam } from "../utils";
import { resolveAdapter, type AdapterEnv } from "../chain/adapter";

export const dataRouter = new Hono<AdapterEnv>();

const dataCache = new MemoryCache<string>(1000, 32 * 1024 * 1024);
const inflight = new Map<string, Promise<string>>();

dataRouter.get("/:id", async (c) => {
  const id = c.req.param("id");
  const { chain, network } = resolveAdapter(c);
  if (!chain.validateId(id)) {
    return c.json({ error: chain.kind === "evm" ? "invalid tx hash" : "invalid signature" }, 400);
  }

  const fresh = isFreshParam(c.req.query("fresh"));
  const diskKey = `data:${id}`;
  const memKey = chain.kind === "solana" ? diskKey : `${network}:${diskKey}`;

  if (!fresh) {
    const cached = dataCache.get(memKey);
    if (cached) return c.json(JSON.parse(cached));

    const disk = await getDiskCache("meta", diskKey, network);
    if (disk) {
      const text = new TextDecoder().decode(disk);
      dataCache.set(memKey, text, TTL.META_IMMUTABLE);
      return c.json(JSON.parse(text));
    }
  }

  try {
    const result = await deduped(inflight, memKey, async () => {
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

    dataCache.set(memKey, result, TTL.META_IMMUTABLE);
    await setDiskCache("meta", diskKey, Buffer.from(result), network);

    return c.json(JSON.parse(result));
  } catch (e: unknown) {
    const msg = e instanceof Error ? e.message : "unknown error";
    if (msg.includes("not found") || msg.includes("instruction not found") || msg.includes("Unexpected function")) {
      return c.json(
        chain.kind === "evm"
          ? { data: null, metadata: "", txHash: id }
          : { data: null, metadata: "", signature: id },
        404,
      );
    }
    console.error("[/data] fetch error:", msg);
    return c.json({ error: "failed to fetch transaction data" }, 500);
  }
});
