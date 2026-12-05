import { Hono } from "hono";
import { parseRecord } from "../chain/solana/reader";
import { imageCache, TTL, getDiskCache, setDiskCache, deduped } from "../cache";
import { getBlockedContent, blockedContentResponse, writeUnlessDenied } from "../cache/moderation";
import { buildVerifiabilityHeaders, etagMatches } from "../http-verifiability";
import { evaluateGatewayImageSecurity } from "../verified/sites";
import { resolveAdapter, type AdapterEnv } from "../chain/adapter";

export const imgRouter = new Hono<AdapterEnv>();
const imgInflight = new Map<string, Promise<Buffer | null>>();

imgRouter.get("/:id", async (c) => {
  let id = c.req.param("id");
  if (id.endsWith(".png")) id = id.slice(0, -4);
  if (id.endsWith(".jpg")) id = id.slice(0, -4);
  const { chain, network } = resolveAdapter(c);
  if (!chain.validateId(id)) {
    return c.text(chain.kind === "evm" ? "invalid tx hash" : "invalid signature", 400);
  }

  const blocked = await getBlockedContent(id);
  if (blocked) return blockedContentResponse(blocked);

  const cacheKey = chain.kind === "solana" ? `img:${id}` : `${network}:img:${id}`;

  let buf = imageCache.get(cacheKey);
  if (!buf) {
    const disk = await getDiskCache("img", id, network);
    if (disk) {
      buf = disk;
      imageCache.set(cacheKey, buf, TTL.IMAGE);
    }
  }

  if (!buf) {
    try {
      buf = await deduped(imgInflight, cacheKey, async () => {
        const { data } = await chain.readAsset(id);
        if (!data) return null;
        const decoded = chain.decodeAssetData(data);
        await writeUnlessDenied(id, async () => {
          imageCache.set(cacheKey, decoded, TTL.IMAGE);
          await setDiskCache("img", id, decoded, network);
        });
        return decoded;
      });
      if (!buf) return c.text("not found", 404);
    } catch (e: unknown) {
      const msg = e instanceof Error ? e.message : "unknown error";
      console.error("img fetch error:", msg);
      return c.text("failed to fetch", 500);
    }
  }

  const blockedAfter = await getBlockedContent(id);
  if (blockedAfter) return blockedContentResponse(blockedAfter);

  const row = parseRecord(buf);
  if (row && (row.kind === "image" || row.kind === "file") && typeof row.body === "string") {
    const match = /^data:(image\/(?:png|jpeg|gif|webp))(?:;[^,]*)?;base64,([A-Za-z0-9+/]+={0,2})$/i.exec(row.body);
    if (match) {
      const decoded = Buffer.from(match[2], "base64");
      if (
        decoded.toString("base64").replace(/=+$/, "") === match[2].replace(/=+$/, "") &&
        chain.detectImageType(decoded) === match[1].toLowerCase()
      ) {
        buf = decoded;
        await writeUnlessDenied(id, async () => {
          imageCache.set(cacheKey, buf!, TTL.IMAGE);
          await setDiskCache("img", id, buf!, network);
        });
      }
    }
  }

  const contentType = chain.detectImageType(buf) || "image/png";
  const sec = evaluateGatewayImageSecurity(contentType);
  const verif = buildVerifiabilityHeaders({
    body: buf,
    resolvedId: id,
    chain: network,
  });

  if (etagMatches(c.req.header("If-None-Match"), verif.ETag)) {
    return c.body(null, 304, { ETag: verif.ETag, "X-IQ-Resolved-Id": id, "X-IQ-Chain": network });
  }

  return c.body(new Uint8Array(buf), 200, {
    "Content-Type": contentType,
    "Cache-Control": "public, max-age=31536000, immutable",
    ...sec.headers,
    ...verif,
  });
});
