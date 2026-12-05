import { Hono } from "hono";
import { readAsset } from "../chain/solana";
import { MemoryCache, TTL, getDiskCache, setDiskCache, deduped } from "../cache";
import {
  getBlockedContent,
  blockedContentResponse,
  writeUnlessDenied,
  registerModerationPurgeHook,
} from "../cache/moderation";
import { buildVerifiabilityHeaders, etagMatches } from "../http-verifiability";
import { isValidSolanaSignature, isFreshParam } from "../utils";

export const tokenMetaRouter = new Hono();

const tokenMetaCache = new MemoryCache<string>(1000);
const inflight = new Map<string, Promise<string>>();

registerModerationPurgeHook((id) => {
  tokenMetaCache.delete(`token-meta:${id}`);
});

tokenMetaRouter.get("/:sig", async (c) => {
  let sig = c.req.param("sig");
  if (sig.endsWith(".json")) sig = sig.slice(0, -5);
  if (!isValidSolanaSignature(sig)) return c.json({ error: "invalid signature" }, 400);

  const blocked = await getBlockedContent(sig);
  if (blocked) return blockedContentResponse(blocked);

  const fresh = isFreshParam(c.req.query("fresh"));
  const cacheKey = `token-meta:${sig}`;
  let body: string | null = null;

  if (!fresh) {
    body = tokenMetaCache.get(cacheKey) ?? null;

    if (body === null) {
      const disk = await getDiskCache("meta", cacheKey);
      if (disk) {
        body = new TextDecoder().decode(disk);
        tokenMetaCache.set(cacheKey, body, TTL.META_IMMUTABLE);
      }
    }
  }

  if (body === null) {
    try {
      body = await deduped(inflight, cacheKey, async () => {
        const { data } = await readAsset(sig);
        if (data === null || data === undefined) throw new Error("not found");
        return typeof data === "string" ? data : new TextDecoder().decode(data);
      });

      await writeUnlessDenied(sig, async () => {
        tokenMetaCache.set(cacheKey, body!, TTL.META_IMMUTABLE);
        await setDiskCache("meta", cacheKey, Buffer.from(body!));
      });
    } catch (e: unknown) {
      const msg = e instanceof Error ? e.message : "unknown error";
      if (msg.includes("not found") || msg.includes("instruction not found")) {
        return c.json({ error: "not found" }, 404);
      }
      console.error("[/token-meta] fetch error:", msg);
      return c.json({ error: "failed to fetch transaction data" }, 500);
    }
  }

  const blockedAfter = await getBlockedContent(sig);
  if (blockedAfter) return blockedContentResponse(blockedAfter);

  const verif = buildVerifiabilityHeaders({
    body,
    resolvedId: sig,
    chain: "solana",
  });
  if (etagMatches(c.req.header("If-None-Match"), verif.ETag)) {
    return c.body(null, 304, { ETag: verif.ETag, "X-IQ-Resolved-Id": sig, "X-IQ-Chain": "solana" });
  }

  return c.body(body, 200, {
    "Content-Type": "application/json",
    "Access-Control-Allow-Origin": "*",
    "Cache-Control": "public, max-age=31536000, immutable",
    ...verif,
  });
});
