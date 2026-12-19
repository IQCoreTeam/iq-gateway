import "./helpers/cache-fixture";
import { describe, expect, test } from "bun:test";
import { Hono } from "hono";
import { decodeAssetData, detectImageType, generateETag } from "../src/chain/evm/reader";
import type { EvmEnv } from "../src/chain/wrappers";
import { viewRouter, renderHtmlPage } from "../src/routes/evm/view";
import { renderRouter } from "../src/routes/evm/render";
import { metaRouter } from "../src/routes/evm/meta";

const tx = (n: number) => "0x" + n.toString(16).padStart(64, "0");

// Minimal valid 1x1 PNG bytes encoded as a data URL.
const PNG_BYTES = Buffer.from(
  "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+ip1sAAAAASUVORK5CYII=",
  "base64",
);
const PNG_DATA_URL = `data:image/png;base64,${PNG_BYTES.toString("base64")}`;

interface AssetRecord {
  data: string | null;
  metadata: Record<string, string> | string | null;
}

function buildApp(assets: Map<string, AssetRecord>) {
  const app = new Hono<EvmEnv>();
  app.use("*", async (c, next) => {
    const network = c.req.query("network") || "sepolia";
    const fakeChain = {
      readAsset: async (txHash: string) => {
        const hit = assets.get(`${network}:${txHash}`);
        if (!hit) throw new Error("transaction not found");
        return hit;
      },
      decodeAssetData,
      detectImageType,
      generateETag,
    };
    c.set("chain", fakeChain as never);
    c.set("network", network);
    await next();
  });
  app.route("/view", viewRouter);
  app.route("/render", renderRouter);
  app.route("/meta", metaRouter);
  return app;
}

describe("EVM routes preserve ?network= on redirects and metadata URLs", () => {
  test("/view/:txHash redirects image inscriptions to /img/:txHash?network=bsc", async () => {
    const hash = tx(101);
    const app = buildApp(new Map([[`bsc:${hash}`, { data: PNG_DATA_URL, metadata: {} }]]));

    const res = await app.request(`/view/${hash}?network=bsc`);
    expect(res.status).toBe(302);
    expect(res.headers.get("location")).toBe(`/img/${hash}?network=bsc`);
  });

  test("/view/:txHash sets og:image with ?network=bsc and bscscan explorer link", async () => {
    const hash = tx(102);
    const app = buildApp(new Map([[`bsc:${hash}`, { data: "hello from bsc", metadata: {} }]]));

    const res = await app.request(`/view/${hash}?network=bsc`, {
      headers: { Host: "gateway.iqlabs.dev", "X-Forwarded-Proto": "https" },
    });
    expect(res.status).toBe(200);
    const html = await res.text();
    expect(html).toContain(`<meta property="og:image" content="https://gateway.iqlabs.dev/render/${hash}?network=bsc"/>`);
    expect(html).toContain(`https://bscscan.com/tx/${hash}`);
  });

  test("renderHtmlPage omits query string when network argument is omitted", () => {
    const hash = tx(103);
    const html = renderHtmlPage("plain text", hash, "https://gateway.iqlabs.dev", `https://bscscan.com/tx/${hash}`);
    expect(html).toContain(`<meta property="og:image" content="https://gateway.iqlabs.dev/render/${hash}"/>`);
  });

  test("/render/:txHash redirects image inscriptions to /img/:txHash?network=bsc", async () => {
    const hash = tx(104);
    const app = buildApp(new Map([[`bsc:${hash}`, { data: PNG_DATA_URL, metadata: {} }]]));

    const res = await app.request(`/render/${hash}?network=bsc`);
    expect(res.status).toBe(302);
    expect(res.headers.get("location")).toBe(`/img/${hash}?network=bsc`);
  });

  test("/meta/:txHash.json preserves ?network=bsc and ?network=robinhood on image, external_url, and files URIs", async () => {
    const bscHash = tx(105);
    const rhHash = tx(106);
    const app = buildApp(
      new Map([
        [`bsc:${bscHash}`, { data: PNG_DATA_URL, metadata: { filename: "logo.png", symbol: "BSC" } }],
        [`robinhood:${rhHash}`, { data: PNG_DATA_URL, metadata: { filename: "hood.png", symbol: "RH" } }],
      ]),
    );

    const bscRes = await app.request(`/meta/${bscHash}.json?network=bsc`, {
      headers: { Host: "gateway.iqlabs.dev", "X-Forwarded-Proto": "https" },
    });
    expect(bscRes.status).toBe(200);
    const bscMeta = (await bscRes.json()) as {
      image: string;
      external_url: string;
      properties: { files: { uri: string }[] };
    };
    expect(bscMeta.image).toBe(`https://gateway.iqlabs.dev/img/${bscHash}.png?network=bsc`);
    expect(bscMeta.external_url).toBe(`https://gateway.iqlabs.dev/asset/${bscHash}?network=bsc`);
    expect(bscMeta.properties.files[0].uri).toBe(`https://gateway.iqlabs.dev/img/${bscHash}.png?network=bsc`);

    const rhRes = await app.request(`/meta/${rhHash}.json?network=robinhood`, {
      headers: { Host: "gateway.iqlabs.dev", "X-Forwarded-Proto": "https" },
    });
    expect(rhRes.status).toBe(200);
    const rhMeta = (await rhRes.json()) as {
      image: string;
      external_url: string;
      properties: { files: { uri: string }[] };
    };
    expect(rhMeta.image).toBe(`https://gateway.iqlabs.dev/img/${rhHash}.png?network=robinhood`);
    expect(rhMeta.external_url).toBe(`https://gateway.iqlabs.dev/asset/${rhHash}?network=robinhood`);
    expect(rhMeta.properties.files[0].uri).toBe(`https://gateway.iqlabs.dev/img/${rhHash}.png?network=robinhood`);
  });
});
