import { describe, expect, it } from "bun:test";
import { createHash } from "node:crypto";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import bs58 from "bs58";
import { VerifiedObjectDiskCache } from "../src/cache/verified-objects";
import { parseChunkedSiteFile, SiteChunkStore } from "../src/site-chunked-file";
import { applySitePolicyHeaders, parseSitePolicy } from "../src/site-policy";
import { recordRefIndexItem, queryIndexedItems, getQueryIndexStats } from "../src/cache/ref-index";
import { queryRouter } from "../src/routes/query";
import { setupRouter } from "../src/routes/setup";
import { blockContent, unblockContent } from "../src/cache/moderation";

function fakeSig(seed: number): string {
  const buf = Buffer.alloc(64, seed);
  buf[0] = (seed + 1) & 0xff;
  buf[63] = (seed + 9) & 0xff;
  return bs58.encode(buf);
}

describe("v2 complete parity (PR #40 chunked /site, _site.json, /v1/query, /setup)", () => {
  it("streams and verifies PR #40 chunked /site byte ranges with disk persistence", async () => {
    const dir = mkdtempSync(join(tmpdir(), "iq-v2-chunks-"));
    try {
      const c0 = Buffer.from("0123456789ABCDEF");
      const c1 = Buffer.from("fedcba9876543210");
      const c2 = Buffer.from("TAIL!!");
      const full = Buffer.concat([c0, c1, c2]);

      const sig0 = fakeSig(21);
      const sig1 = fakeSig(22);
      const sig2 = fakeSig(23);
      const sigIdx = fakeSig(24);

      const sha = (b: Buffer) => createHash("sha256").update(b).digest("hex");
      const idxBytes = Buffer.from(
        JSON.stringify([
          { id: sig0, sha256: sha(c0) },
          { id: sig1, sha256: sha(c1) },
          { id: sig2, sha256: sha(c2) },
        ]),
        "utf8",
      );

      const fixtures: Record<string, string> = {
        [sig0]: c0.toString("base64"),
        [sig1]: c1.toString("base64"),
        [sig2]: c2.toString("base64"),
        [sigIdx]: idxBytes.toString("base64"),
      };

      const parsed = parseChunkedSiteFile({
        version: 1,
        bytes: full.length,
        chunkBytes: 16,
        index: { id: sigIdx, sha256: sha(idxBytes) },
      });
      expect(parsed).toBeDefined();

      const disk = new VerifiedObjectDiskCache(dir, 1024 * 1024);
      const store = new SiteChunkStore(async (id) => ({ data: fixtures[id] ?? null }), disk);

      const slice = await store.readRange(parsed!, 12, 34);
      expect(slice.equals(full.subarray(12, 35))).toBe(true);

      const all = await store.readRange(parsed!, 0, full.length - 1);
      expect(all.equals(full)).toBe(true);
      expect(disk.stats().entries).toBe(4);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it("sanitizes _site.json policy and enforces strict https CORS + nosniff + TTL clamp", () => {
    const policy = parseSitePolicy(
      JSON.stringify({
        spaFallback: "app.html",
        corsOrigins: ["https://forevermagnet.sol.site", "http://bad.example", "*"],
        contentSecurityPolicy: "default-src 'self'; img-src https: data:",
        maxAgeSecs: 9999999,
      }),
    );
    expect(policy).not.toBeNull();
    expect(policy?.spaFallback).toBe("app.html");
    expect(policy?.corsOrigins).toEqual(["https://forevermagnet.sol.site"]);
    expect(policy?.maxAgeSecs).toBe(86_400);

    const headers = new Headers({ "Access-Control-Allow-Origin": "*" });
    applySitePolicyHeaders(headers, policy!, "https://forevermagnet.sol.site", false);
    expect(headers.get("Access-Control-Allow-Origin")).toBe("https://forevermagnet.sol.site");
    expect(headers.get("Vary")).toBe("Origin");
    expect(headers.get("Cache-Control")).toBe("public, max-age=86400");
    expect(headers.get("X-Content-Type-Options")).toBe("nosniff");
  });

  it("indexes and queries POST /v1/query while respecting HTTP 451 moderation purges", async () => {
    const sigA = fakeSig(61);
    const sigB = fakeSig(62);
    const writer = "WriterParityTest111111111111111111111111111";

    await recordRefIndexItem({
      sig: sigA,
      network: "solana",
      writer,
      instruction: "code_in",
      kind: "video",
      slot: 479_000_100,
      blockTime: 1_765_000_100,
    });
    await recordRefIndexItem({
      sig: sigB,
      network: "solana",
      writer,
      instruction: "code_in",
      kind: "post",
      slot: 479_000_200,
      blockTime: 1_765_000_200,
    });

    const resp = await queryRouter.request("/query", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ writers: [writer], sort: "slot_desc", limit: 10 }),
    });
    expect(resp.status).toBe(200);
    const body = (await resp.json()) as { count: number; items: Array<{ sig: string }> };
    expect(body.count).toBe(2);
    expect(body.items[0].sig).toBe(sigB);

    await blockContent({ id: sigB, reason: "test-451", source: "admin" });
    try {
      const after = await queryIndexedItems({ writers: [writer] });
      expect(after.items.map((x) => x.sig)).toEqual([sigA]);
      const stats = await getQueryIndexStats();
      expect(stats.totalItems).toBeGreaterThanOrEqual(1);
    } finally {
      await unblockContent(sigB);
    }
  });

  it("serves interactive /setup wizard and /setup/SKILL.md", async () => {
    const htmlRes = await setupRouter.request("/");
    expect(htmlRes.status).toBe(200);
    expect(await htmlRes.text()).toContain("self-host setup wizard");

    const skillRes = await setupRouter.request("/SKILL.md");
    expect(skillRes.status).toBe(200);
    expect(skillRes.headers.get("Content-Type")).toContain("text/markdown");
    expect(await skillRes.text()).toContain("name: iq-gateway-setup");
  });
});
