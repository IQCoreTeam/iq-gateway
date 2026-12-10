import { Hono } from "hono";
import { lookupDedupEntries, normalizeSha256Hex, type DedupEntry } from "../cache/dedup-index";
import { getBlockedContent } from "../cache/moderation";

const BASE_HEADERS = {
  "Access-Control-Allow-Origin": "*",
  "X-Content-Type-Options": "nosniff",
} as const;

export const dedupRouter = new Hono();

dedupRouter.get("/:sha256", async (c) => {
  const sha256 = normalizeSha256Hex(c.req.param("sha256"));
  if (!sha256) {
    return c.json(
      { error: "invalid sha256 hex (expected 64 hexadecimal characters)" },
      400,
      { ...BASE_HEADERS, "Cache-Control": "no-store" },
    );
  }

  const network = c.req.query("network")?.trim() || undefined;
  const candidates = await lookupDedupEntries(sha256, network);
  let entry: DedupEntry | null = null;
  for (const candidate of candidates) {
    if (!(await getBlockedContent(candidate.txSig))) {
      entry = candidate;
      break;
    }
  }
  if (!entry) {
    return c.json(
      { found: false },
      404,
      { ...BASE_HEADERS, "Cache-Control": "no-store" },
    );
  }

  return c.json(
    {
      found: true,
      txSig: entry.txSig,
      mime: entry.mime,
      byteLength: entry.byteLength,
      sha256: entry.sha256,
      network: entry.network,
      indexedAt: entry.indexedAt,
    },
    200,
    { ...BASE_HEADERS, "Cache-Control": "public, max-age=31536000, immutable" },
  );
});
