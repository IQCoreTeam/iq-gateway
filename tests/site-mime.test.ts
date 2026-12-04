import { describe, expect, test } from "bun:test";
import { buildFileResponse } from "../src/routes/site";

describe("site MIME types", () => {
  test("serves .md files inline as text/plain;charset=UTF-8", async () => {
    const body = Buffer.from("# Agent guide\n");
    for (const filePath of ["skill.md", "docs/README.MD"]) {
      const res = buildFileResponse(body, filePath);
      expect(res.status).toBe(200);
      expect(res.headers.get("content-type")).toBe("text/plain;charset=UTF-8");
      expect(await res.text()).toBe("# Agent guide\n");
    }
  });

  test("serves .otf, .avif, and .webmanifest with standard MIME types", async () => {
    const cases: Array<[string, string, Buffer]> = [
      ["fonts/unifont.otf", "font/otf", Buffer.from("OTTO")],
      ["FONTS/DISPLAY.OTF", "font/otf", Buffer.from("OTTO")],
      ["assets/hero.avif", "image/avif", Buffer.from([0x00, 0x00, 0x00, 0x1c])],
      ["assets/BANNER.AVIF", "image/avif", Buffer.from([0x00, 0x00, 0x00, 0x1c])],
      [
        "site.webmanifest",
        "application/manifest+json;charset=UTF-8",
        Buffer.from('{"name":"IQ Site"}'),
      ],
      [
        "app/MANIFEST.WEBMANIFEST",
        "application/manifest+json;charset=UTF-8",
        Buffer.from('{"name":"IQ Site"}'),
      ],
    ];

    for (const [filePath, expectedMime, body] of cases) {
      const res = buildFileResponse(body, filePath);
      expect(res.status).toBe(200);
      expect(res.headers.get("content-type")).toBe(expectedMime);
      expect(Buffer.from(await res.arrayBuffer())).toEqual(body);
    }
  });

  test("maps all supported extensions and falls back to octet-stream for unknown extensions", () => {
    const cases: Array<[string, string]> = [
      ["index.html", "text/html;charset=UTF-8"],
      ["legacy.htm", "text/html;charset=UTF-8"],
      ["styles/main.css", "text/css;charset=UTF-8"],
      ["app.js", "application/javascript;charset=UTF-8"],
      ["worker.mjs", "application/javascript;charset=UTF-8"],
      ["data.json", "application/json;charset=UTF-8"],
      ["site.webmanifest", "application/manifest+json;charset=UTF-8"],
      ["robots.txt", "text/plain;charset=UTF-8"],
      ["skill.md", "text/plain;charset=UTF-8"],
      ["sitemap.xml", "application/xml;charset=UTF-8"],
      ["logo.svg", "image/svg+xml"],
      ["icon.png", "image/png"],
      ["photo.jpg", "image/jpeg"],
      ["photo.jpeg", "image/jpeg"],
      ["anim.gif", "image/gif"],
      ["card.webp", "image/webp"],
      ["hero.avif", "image/avif"],
      ["favicon.ico", "image/x-icon"],
      ["font.woff", "font/woff"],
      ["font.woff2", "font/woff2"],
      ["font.ttf", "font/ttf"],
      ["font.otf", "font/otf"],
      ["font.eot", "application/vnd.ms-fontobject"],
      ["clip.mp4", "video/mp4"],
      ["clip.webm", "video/webm"],
      ["track.mp3", "audio/mpeg"],
      ["sfx.wav", "audio/wav"],
      ["doc.pdf", "application/pdf"],
      ["core.wasm", "application/wasm"],
      ["archive.bin", "application/octet-stream"],
    ];

    const sample = Buffer.from("ok");
    for (const [filePath, expectedMime] of cases) {
      const res = buildFileResponse(sample, filePath);
      expect(res.headers.get("content-type")).toBe(expectedMime);
    }
  });

  test("preserves Content-Type on HTTP 206 range responses", async () => {
    const body = Buffer.from("0123456789");
    const res = buildFileResponse(body, "assets/hero.avif", "bytes=0-3");
    expect(res.status).toBe(206);
    expect(res.headers.get("content-type")).toBe("image/avif");
    expect(res.headers.get("content-range")).toBe("bytes 0-3/10");
    expect(await res.text()).toBe("0123");
  });
});
