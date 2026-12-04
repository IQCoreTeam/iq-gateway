import { Hono } from "hono";
import { metaCache, TTL, getDiskCache, setDiskCache, deduped } from "../cache";
import { isFreshParam } from "../utils";
import { evaluateViewProto, sanitizeHostHeader } from "../verified/sites";
import { resolveAdapter, type AdapterEnv } from "../chain/adapter";

export const metaRouter = new Hono<AdapterEnv>();
const metaInflight = new Map<string, Promise<RawMeta | null>>();

interface RawMeta {
  filename?: string;
  symbol?: string;
  description?: string;
  attributes?: { trait_type: string; value: string }[];
  filetype?: string;
}

metaRouter.get("/:id", async (c) => {
  let id = c.req.param("id");
  if (id.endsWith(".json")) id = id.slice(0, -5);
  const { chain, network } = resolveAdapter(c);
  if (!chain.validateId(id)) {
    return c.json({ error: chain.kind === "evm" ? "invalid tx hash" : "invalid signature" }, 400);
  }

  const fresh = isFreshParam(c.req.query("fresh"));
  const cacheKey = chain.kind === "solana" ? `meta:${id}` : `${network}:meta:${id}`;
  let raw: RawMeta | null = null;

  if (!fresh) {
    const cached = metaCache.get(cacheKey);
    if (cached) raw = JSON.parse(cached);

    if (!raw) {
      const disk = await getDiskCache("meta", id, network);
      if (disk) {
        const text = disk.toString("utf8");
        raw = JSON.parse(text);
        metaCache.set(cacheKey, text, TTL.META_IMMUTABLE);
      }
    }
  }

  if (!raw) {
    try {
      raw = await deduped(metaInflight, cacheKey, async () => {
        const { metadata } = await chain.readAsset(id);
        if (!metadata) return null;
        const parsed: RawMeta =
          typeof metadata === "string" ? JSON.parse(metadata) : (metadata as RawMeta);
        const rawStr = JSON.stringify(parsed);
        metaCache.set(cacheKey, rawStr, TTL.META_IMMUTABLE);
        await setDiskCache("meta", id, rawStr, network);
        return parsed;
      });
    } catch (e: unknown) {
      const msg = e instanceof Error ? e.message : "fetch failed";
      if (msg.includes("not found") || msg.includes("Unexpected function")) {
        return c.json({ error: "not found" }, 404);
      }
      console.error("meta fetch error:", msg);
      return c.json({ error: "failed to fetch" }, 500);
    }
  }

  if (!raw) return c.json({ error: "not found" }, 404);

  const proto = evaluateViewProto(c.req.header("X-Forwarded-Proto") ?? "http");
  const host = sanitizeHostHeader(c.req.header("Host"), "localhost:3000");
  const basePath = process.env.BASE_PATH || "";
  const baseUrl = `${proto}://${host}${basePath}`;

  const name = raw.symbol || raw.filename?.replace(/\.[^.]+$/, "") || "IQ Asset";

  const metaplex = {
    name,
    symbol: raw.symbol || "IQ",
    description: raw.description || "on chain data storage",
    image: `${baseUrl}/img/${id}.png`,
    external_url: `${baseUrl}/view/${id}`,
    attributes: raw.attributes || [
      { trait_type: "Storage", value: "On-chain" },
      { trait_type: "Protocol", value: "IQLabs" },
    ],
    properties: {
      files: [{ uri: `${baseUrl}/img/${id}.png`, type: raw.filetype || "image/png" }],
      category: "image",
    },
  };

  const jsonStr = JSON.stringify(metaplex);
  const etag = chain.generateETag(jsonStr);
  if (c.req.header("If-None-Match") === etag) return c.body(null, 304);

  return c.json(metaplex, 200, {
    "Cache-Control": "public, max-age=31536000, immutable",
    ETag: etag,
  });
});
