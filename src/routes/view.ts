import { Hono } from "hono";
import { parseRecord } from "../chain/solana/reader";
import { isPreformattedText } from "../inscription-layout";
import { RENDER_REVISION, SOLANA_INTERNET_LOGO } from "../branding";
import { imageCache, TTL, getDiskCache, setDiskCache, deduped } from "../cache";
import { getBlockedContent, blockedContentResponse, writeUnlessDenied } from "../cache/moderation";
import { evaluateSiteSandbox, applySandboxHeaders, sandboxRedirectResponse } from "../site-sandbox";
import { buildVerifiabilityHeaders, etagMatches } from "../http-verifiability";
import { escapeMarkup } from "./render";
import { evaluateViewProto, sanitizeHostHeader, VIEW_STRICT_CSP } from "../verified/sites";
import { resolveAdapter, type AdapterEnv } from "../chain/adapter";

export const viewRouter = new Hono<AdapterEnv>();
const viewInflight = new Map<string, Promise<Buffer | null>>();

function humanSize(n: number): string {
  return n < 1024 ? `${n} B` : n < 1048576 ? `${(n / 1024).toFixed(1)} KB` : `${(n / 1048576).toFixed(1)} MB`;
}
function shortId(s: string): string {
  return s.length > 18 ? `${s.slice(0, 8)}...${s.slice(-6)}` : s;
}
function safeDataUrl(s: string, media: RegExp, maxLen = 6_000_000): boolean {
  return s.length <= maxLen && !/["'<>]/.test(s) && media.test(s);
}

interface Screen { kind: string; size: string; who: string; top: boolean; html: string; }

const imgScreen = (baseUrl: string, id: string): string =>
  `<img class="v-img" alt="inscribed image" src="${escapeMarkup(baseUrl)}/img/${escapeMarkup(id)}">`;

function audioScreen(body: string, who: string): string {
  const player = safeDataUrl(body, /^data:audio\/[a-z0-9.+-]+;base64,[a-z0-9+/]+=*$/i)
    ? `<audio controls preload="none" style="width:100%;margin-top:14px" src="${escapeMarkup(body)}"></audio>`
    : `<div class="dim" style="margin-top:14px">audio body unavailable on this rpc</div>`;
  return `<div class="deck"><div class="cover">no cover</div><div><div>on-chain audio</div><div class="dim">${escapeMarkup(who)}</div>${player}</div></div>`;
}

const BLOCKED_FILE_MIMES = new Set([
  "text/html",
  "application/xhtml+xml",
  "image/svg+xml",
  "text/javascript",
  "application/javascript",
]);

function safeDecodeFileName(raw: string): string {
  try { return decodeURIComponent(raw); }
  catch { return raw; }
}

function fileScreen(body: string): string {
  const rawName = /;name=([^;,]+)/i.exec(body)?.[1] || "inscribed file";
  const decodedName = safeDecodeFileName(rawName);
  const mime = (/^data:([^;,]+)/i.exec(body)?.[1] || "application/octet-stream").toLowerCase();
  const allowedDataHref =
    !BLOCKED_FILE_MIMES.has(mime) &&
    safeDataUrl(body, /^data:[a-z0-9.+/-]+(?:;[^,]+)*;base64,[a-z0-9+/]+=*$/i);
  const dl = allowedDataHref
    ? `<a class="key" download="${escapeMarkup(decodedName)}" href="${escapeMarkup(body)}">DOWNLOAD FILE</a>`
    : `<div class="dim">file download disabled or too large to preview</div>`;
  return `<div class="v-file"><div>${escapeMarkup(decodedName)}</div><div class="dim">${escapeMarkup(mime)}</div>${dl}</div>`;
}

function tokenScreen(body: string): string {
  let t: Record<string, unknown> = {};
  try { t = (JSON.parse(body) || {}) as Record<string, unknown>; } catch {}
  const sym = escapeMarkup(String(t.symbol || "?"));
  const name = escapeMarkup(String(t.name || ""));
  const mint = escapeMarkup(String(t.mint || ""));
  return `<div class="v-coin"><div class="v-sym">$${sym}</div><div class="dim">${name}</div><div class="dim">${mint}</div></div>`;
}

function nftScreen(meta: Record<string, unknown>): string {
  const image = typeof meta.image === "string" && /^https?:\/\//i.test(meta.image)
    ? `<img class="v-nftimg" alt="nft" src="${escapeMarkup(meta.image)}">` : "";
  const name = escapeMarkup(String(meta.name || ""));
  const sub = [meta.symbol ? `$${escapeMarkup(String(meta.symbol))}` : "", meta.description ? escapeMarkup(String(meta.description)) : ""].filter(Boolean).join(" / ");
  const attrs = Array.isArray(meta.attributes)
    ? (meta.attributes as Array<Record<string, unknown>>)
        .filter((a) => a && a.trait_type != null)
        .map((a) => `<div class="v-attr"><span class="dim">${escapeMarkup(String(a.trait_type)).toUpperCase()}</span><span>${escapeMarkup(String(a.value))}</span></div>`)
        .join("")
    : "";
  return `<div class="v-nft">${image}<div><div>${name}</div><div class="dim">${sub}</div>${attrs ? `<div class="v-attrs">${attrs}</div>` : ""}</div></div>`;
}

export const textScreen = (text: string): string =>
  isPreformattedText(text) ? `<pre>${escapeMarkup(text)}</pre>` : `<div class="v-text">${escapeMarkup(text)}</div>`;

function screenFor(id: string, baseUrl: string, buf: Buffer, detectImageType: (b: Buffer) => string | null): Screen {
  const size = humanSize(buf.length);
  if (detectImageType(buf)) return { kind: "IMAGE", size, who: "-", top: false, html: imgScreen(baseUrl, id) };

  const rec = parseRecord(buf);
  if (rec) {
    const who = rec.who ? shortId(String(rec.who)) : "-";
    const body = typeof rec.body === "string" ? rec.body : "";
    const kind = String(rec.kind || "text").toLowerCase();
    if (kind === "image" || /^data:image\//i.test(body)) return { kind: "IMAGE", size, who, top: false, html: imgScreen(baseUrl, id) };
    if (kind === "audio" || /^data:audio\//i.test(body)) return { kind: "AUDIO", size, who, top: false, html: audioScreen(body, who) };
    if (kind === "file" && /^data:/i.test(body)) return { kind: "FILE", size, who, top: false, html: fileScreen(body) };
    if (kind === "token") return { kind: "TOKEN", size, who, top: false, html: tokenScreen(body) };
    if (kind === "ascii") return { kind: "ASCII", size, who, top: true, html: `<pre>${escapeMarkup(body)}</pre>` };
    return { kind: kind.toUpperCase(), size, who, top: true, html: textScreen(body) };
  }

  const text = buf.toString("utf-8");
  try {
    const o = JSON.parse(text);
    if (o && typeof o === "object" && (Array.isArray((o as Record<string, unknown>).attributes) || (typeof (o as Record<string, unknown>).name === "string" && typeof (o as Record<string, unknown>).image === "string"))) {
      return { kind: "METADATA", size, who: "-", top: true, html: nftScreen(o as Record<string, unknown>) };
    }
    return { kind: "DATA", size, who: "-", top: true, html: `<pre>${escapeMarkup(JSON.stringify(o, null, 2))}</pre>` };
  } catch {}
  return { kind: isPreformattedText(text) ? "ASCII" : "TEXT", size, who: "-", top: !!text, html: textScreen(text) };
}

export function renderPage(
  sig: string,
  baseUrl: string,
  s: Screen,
  ogDesc: string,
  chainLabel = "SOLANA",
  explorerTxUrl?: string,
): string {
  const shortSig = shortId(sig);
  const safeBaseUrl = escapeMarkup(baseUrl);
  const safeSig = escapeMarkup(sig);
  const safeExplorer = escapeMarkup(explorerTxUrl || `https://solscan.io/tx/${encodeURIComponent(sig)}`);
  const kindLower = s.kind.toLowerCase();
  const netLower = chainLabel.toLowerCase();
  return `<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8"/>
<meta name="viewport" content="width=device-width, initial-scale=1"/>
<title>IQLabs Inscription Console - ${escapeMarkup(shortSig)}</title>
<meta property="og:title" content="IQLabs Inscription"/>
<meta property="og:description" content="${escapeMarkup(ogDesc)}"/>
<meta property="og:image" content="${safeBaseUrl}/render/${safeSig}?v=${RENDER_REVISION}"/>
<link rel="icon" href="${safeBaseUrl}/favicon.ico" sizes="any"/>
<link rel="icon" type="image/png" href="${safeBaseUrl}/favicon.png"/>
<style>
@font-face{font-family:'UnifontEX';src:url('${safeBaseUrl}/fonts/unifont.woff2') format('woff2'),url('https://cdn.jsdelivr.net/gh/stgiga/UnifontEX@main/UnifontExMono.woff2') format('woff2');font-display:swap}
*{margin:0;padding:0;box-sizing:border-box}
html,body{height:100%}
body{background:#070807;font-family:'UnifontEX','Unifont','GNU Unifont',monospace;font-size:16px;line-height:1.25;color:#bfe8bf;-webkit-font-smoothing:none;display:grid;grid-template-rows:minmax(0,1fr)}
.frame{width:100%;height:100%;min-height:0;display:grid;grid-template-rows:minmax(0,1fr);justify-items:center;align-items:center;padding:clamp(12px,2vw,28px);background:#070807;position:relative}
.well{width:auto;max-width:100%;height:auto;max-height:100%;min-height:0;min-width:0;display:grid;grid-template-rows:minmax(0,1fr);place-items:center}
.well .console{box-shadow:inset 1px 1px 0 #7a807a,inset -1px -1px 0 #000,0 8px 0 #000}
a{color:#7dff7f}a:hover{color:#d6ffd6}
button{font:inherit;color:inherit;cursor:pointer}
.console{width:auto;height:auto;max-width:100%;max-height:100%;min-height:0;min-width:0;background:linear-gradient(180deg,#3a3e3a 0%,#2b2e2b 60%,#232623 100%);border:3px solid;border-color:#5e635e #101110 #101110 #5e635e;padding:10px;display:grid;grid-template-columns:232px minmax(0,1fr) 232px;grid-template-rows:minmax(0,1fr);gap:10px}
.rail{display:grid;gap:8px;align-content:start;min-height:0}
.rail.left{grid-template-rows:auto auto minmax(0,1fr)}
.rail.right{grid-template-rows:auto auto auto minmax(0,1fr)}
.log{overflow:auto;align-content:start;min-height:0}
.log div{color:#3fc24c;word-break:break-word}.log div b{font-weight:normal;color:#5dff6a}
.lcd,.plate{color:#5dff6a;border:2px solid;border-color:#090a09 #4a4f4a #4a4f4a #090a09;text-shadow:0 0 4px rgba(93,255,106,.5);background-image:repeating-linear-gradient(0deg,rgba(0,0,0,.25) 0 1px,transparent 1px 2px)}
.lcd{padding:6px 8px;display:grid;gap:2px}
.row{display:flex;justify-content:space-between;gap:8px;min-width:0}
.row span:first-child{color:#3fc24c;flex:0 0 auto}
.row span:last-child{min-width:0;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;text-align:right}
.key,.badge{color:#e4f2e4;text-decoration:none;background:linear-gradient(#4a4f4a,#2e322e);border:2px solid;border-color:#6a706a #0f100f #0f100f #6a706a;box-shadow:0 2px 0 #000;display:block;text-align:center;padding:6px 8px}
.key:hover{color:#fff;background:linear-gradient(#565b56,#383c38)}
.key:active{border-color:#0f100f #6a706a #6a706a #0f100f;transform:translateY(2px);box-shadow:none}
.keys{display:flex;gap:6px}.keys .key{flex:1;padding:6px 2px}
.about{position:fixed;inset:0;z-index:50;background:rgba(5,7,5,.78);display:none;align-items:center;justify-content:center;padding:20px}
.about.open{display:flex}
.aboutbox{width:460px;max-width:100%;background:linear-gradient(180deg,#3a3e3a,#232623);border:3px solid;border-color:#5e635e #101110 #101110 #5e635e;box-shadow:0 8px 0 #000}
.abouthead{display:flex;align-items:center;justify-content:space-between;color:#5dff6a;padding:8px 10px;border-bottom:2px solid #090a09}
.aboutx{background:none;border:none;color:#5dff6a}
.aboutbody{padding:16px;color:#bfe8bf;display:grid;gap:8px}
.aboutbody b{color:#5dff6a}
.center{display:grid;grid-template-rows:minmax(0,1fr) auto;gap:8px;min-height:0;min-width:0}
.screen{min-width:min(700px,calc(100vw - 600px));min-height:min(560px,calc(100vh - 220px));background:#050705;border:3px solid;border-color:#090a09 #4a4f4a #4a4f4a #090a09;box-shadow:inset 0 0 28px rgba(0,0,0,.9);padding:clamp(12px,3vw,24px);overflow-x:hidden;overflow-y:auto;color:#41ff00;text-shadow:0 0 4px rgba(65,255,0,.5);background-image:repeating-linear-gradient(0deg,rgba(65,255,0,.05) 0 1px,transparent 1px 3px);display:flex;align-items:center;justify-content:center;container-type:inline-size}
.screen.top{align-items:flex-start;justify-content:flex-start}
.screen pre{font:inherit;color:inherit;white-space:pre-wrap;word-break:break-all;overflow-wrap:anywhere;max-width:100%}
.msgbar{display:grid;grid-template-columns:minmax(0,1fr);gap:8px}
.msg{display:block;line-height:24px;white-space:nowrap;overflow:hidden;text-overflow:ellipsis;height:36px}
.plate{height:64px;display:flex;align-items:center;justify-content:center;font-size:32px;padding:6px}
.plate-logo{height:46px;max-width:100%;object-fit:contain;filter:drop-shadow(0 0 6px rgba(65,255,0,.5))}
.led{width:10px;height:10px;background:#41ff00;box-shadow:0 0 6px #41ff00;display:inline-block;margin-right:8px;vertical-align:-1px}
.v-img{max-width:100%;max-height:100%;image-rendering:pixelated;border:2px solid #1f5a24;display:block}
.v-text{white-space:pre-wrap;word-break:break-word;overflow-wrap:anywhere;max-width:60ch}
.dim{color:#3fc24c}
.v-file,.v-coin{display:grid;gap:12px;justify-items:center;text-align:center}
.v-sym{font-size:48px;line-height:1}
.v-nft{display:flex;gap:18px;align-items:flex-start;flex-wrap:wrap;width:100%}
.v-nftimg{width:160px;height:160px;flex:0 0 auto;border:2px solid #1f5a24;image-rendering:pixelated}
.v-attrs{display:grid;grid-template-columns:repeat(auto-fill,minmax(150px,1fr));gap:6px;margin-top:12px}
.v-attr{display:flex;justify-content:space-between;gap:8px;border:2px solid #1f5a24;padding:4px 8px}
.deck{display:grid;grid-template-columns:auto minmax(0,1fr);gap:18px;width:100%;max-width:640px;align-items:start}
.cover{width:160px;height:160px;border:2px solid #1f5a24;background:repeating-linear-gradient(45deg,#0c1f0f 0 6px,#071209 6px 12px);display:flex;align-items:flex-end;padding:6px;color:#3fc24c}
@media (max-width:1265px){body{display:block}.frame{height:auto;padding:8px}.well{height:auto;width:100%}.console{height:auto;width:100%;grid-template-columns:minmax(0,1fr)}.screen{min-width:0;min-height:300px;max-height:70vh}.rail.right,.rail.left{grid-template-rows:none}.badge,#status{display:none}.log{max-height:160px}}
</style>
</head>
<body>
<div class="frame">
<div class="well">
<div class="console">
  <div class="rail left">
    <div class="lcd">
      <div class="row"><span>KIND</span><span>${escapeMarkup(s.kind)}</span></div>
      <div class="row"><span>SIZE</span><span>${escapeMarkup(s.size)}</span></div>
      <div class="row"><span>SIG</span><span>${escapeMarkup(shortSig)}</span></div>
      <div class="row"><span>WHO</span><span>${escapeMarkup(s.who)}</span></div>
      <div class="row"><span>NET</span><span>${escapeMarkup(chainLabel)}</span></div>
    </div>
    <div class="keys">
      <button class="key" id="k-how">ABOUT</button>
      <a class="key" href="${safeExplorer}" target="_blank" rel="noopener">EXP</a>
      <button class="key" id="k-post">POST</button>
    </div>
  </div>
  <div class="center">
    <div class="screen${s.top ? " top" : ""}">${s.html}</div>
    <div class="msgbar"><div class="lcd msg" id="msg">&gt; inscribed on ${escapeMarkup(netLower)} via iqlabs</div></div>
  </div>
  <div class="rail right">
    <div class="plate"><img class="plate-logo" src="${SOLANA_INTERNET_LOGO}" alt="Solana Internet"/></div>
    <div class="lcd" id="status"><div class="row"><span><span class="led"></span>ON-CHAIN</span><span>OK</span></div><div class="row"><span>VIEWER</span><span>v2</span></div></div>
    <div class="badge">${escapeMarkup(chainLabel)}</div>
    <div class="lcd log">
      <div><b>&gt;</b> fetch tx ${escapeMarkup(shortSig)} via rpc</div>
      <div><b>&gt;</b> signer ${escapeMarkup(s.who)}</div>
      <div><b>&gt;</b> decode body: ${escapeMarkup(s.size)}, kind=${escapeMarkup(kindLower)}</div>
      <div><b>&gt;</b> render ok</div>
    </div>
  </div>
</div>
</div>
</div>
<div class="about" id="about">
  <div class="aboutbox">
    <div class="abouthead"><span>HOW TO CHECK MY DATA</span><button class="aboutx" id="aboutx">[ X ]</button></div>
    <div class="aboutbody">
      <p>This page is only a convenience viewer. Your data lives on chain, not here.</p>
      <p><b>&gt;</b> Fetch this transaction by its id from any RPC.</p>
      <p><b>&gt;</b> Decode the body with the IQ SDK. No HTTP, no gateway needed.</p>
    </div>
  </div>
</div>
<script>
(function(){
  var msg=document.getElementById('msg');
  var about=document.getElementById('about'),how=document.getElementById('k-how');
  function closeAbout(){about.classList.remove('open');}
  if(how)how.onclick=function(){about.classList.add('open');};
  document.getElementById('aboutx').onclick=closeAbout;
  about.onclick=function(e){if(e.target===about)closeAbout();};
  document.addEventListener('keydown',function(e){if(e.key==='Escape')closeAbout();});
  var post=document.getElementById('k-post');
  if(post)post.onclick=function(){if(navigator.clipboard)navigator.clipboard.writeText(location.href).then(function(){msg.textContent='> link copied. post it anywhere.';},function(){msg.textContent='> '+location.href;});else msg.textContent='> '+location.href;};
})();
</script>
</body>
</html>`;
}

/** Legacy EVM Win95 text viewer preserved for backwards compatibility. */
export function renderHtmlPage(text: string, txHash: string, baseUrl: string, explorerTxUrl: string): string {
  const short = txHash.slice(0, 10) + "..." + txHash.slice(-8);
  let displayContent: string;
  let isJson = false;
  try {
    const parsed = JSON.parse(text);
    displayContent = escapeMarkup(JSON.stringify(parsed, null, 2));
    isJson = true;
  } catch {
    displayContent = escapeMarkup(text);
  }
  const safeBase = escapeMarkup(baseUrl);
  const safeHash = escapeMarkup(txHash);
  const safeExp = escapeMarkup(explorerTxUrl);
  return `<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8"/>
<meta name="viewport" content="width=device-width,initial-scale=1"/>
<title>IQLabs - ${escapeMarkup(short)}</title>
<meta property="og:title" content="IQLabs Inscription"/>
<meta property="og:description" content="${escapeMarkup(text.slice(0, 200))}"/>
<meta property="og:image" content="${safeBase}/render/${safeHash}"/>
<style>
* { margin:0; padding:0; box-sizing:border-box; }
body { background: #002100; min-height: 100vh; display: flex; align-items: center; justify-content: center; padding: 24px; font-family: 'DejaVu Sans Mono', 'Courier New', monospace; }
.window { width: 100%; max-width: 800px; background: #c0c0c0; padding: 4px; }
.title-bar { background: linear-gradient(90deg, #000, #006400); padding: 6px 10px; color: #41FF00; font-weight: bold; display: flex; justify-content: space-between; }
.content { background: #0a0a0a; color: #41FF00; padding: 28px; min-height: 80px; max-height: 80vh; overflow: auto; font-size: 20px; font-weight: bold; line-height: 1.5; white-space: pre-wrap; word-break: break-word; }
.content.preformatted { white-space: pre; word-break: normal; overflow-wrap: normal; font-size: clamp(12px, 2.4vw, 20px); line-height: 1.35; tab-size: 4; }
.footer { background: #f0f0f0; color: #006400; padding: 6px 10px; font-size: 12px; display: flex; flex-wrap: wrap; gap: 6px 12px; justify-content: space-between; align-items: center; }
.footer-btn { font-family: inherit; font-size: 11px; color: #006400; background: #e0e0e0; border: 1px solid #808080; padding: 1px 7px; text-decoration: none; display: inline-block; line-height: 1.6; }
</style>
</head>
<body>
<div class="window">
  <div class="title-bar"><span>IQLabs - ${escapeMarkup(short)}</span><span>_  []  X</span></div>
  <div class="content${isJson || isPreformattedText(text) ? " preformatted" : ""}" tabindex="0" role="region" aria-label="Inscription content">${isJson ? "<pre>" : ""}${displayContent}${isJson ? "</pre>" : ""}</div>
  <div class="footer">
    <span>inscribed on EVM via iqlabs</span>
    <span class="footer-actions">
      <a class="footer-btn" href="${safeExp}" target="_blank" rel="noopener">view on explorer</a>
      <span class="onchain">ON-CHAIN</span>
    </span>
  </div>
</div>
</body>
</html>`;
}

viewRouter.get("/:id", async (c) => {
  let id = c.req.param("id");
  for (const ext of [".png", ".jpg", ".jpeg", ".gif", ".webp", ".html", ".json", ".txt"]) {
    if (id.endsWith(ext)) { id = id.slice(0, -ext.length); break; }
  }
  const { chain, network } = resolveAdapter(c);
  if (!chain.validateId(id)) {
    return c.text(chain.kind === "evm" ? "invalid tx hash" : "invalid signature", 400);
  }

  const blocked = await getBlockedContent(id);
  if (blocked) return blockedContentResponse(blocked);

  const reqUrl = new URL(c.req.url, "http://localhost");
  const sandbox = evaluateSiteSandbox({
    host: c.req.header("host"),
    route: "view",
    id,
    rawPath: c.req.path,
    search: reqUrl.search,
    method: c.req.method,
    accept: c.req.header("accept"),
    secFetchDest: c.req.header("sec-fetch-dest"),
  });
  if (sandbox.action === "reject") return c.text(sandbox.message, sandbox.status);
  if (sandbox.action === "redirect") return sandboxRedirectResponse(sandbox.location);

  const cacheKey = chain.kind === "solana" ? `view:${id}` : `${network}:view:${id}`;
  let buf = imageCache.get(cacheKey);
  if (!buf) {
    const disk = await getDiskCache("view", id, network);
    if (disk) { buf = disk; imageCache.set(cacheKey, buf, TTL.IMAGE); }
  }
  if (!buf) {
    try {
      buf = await deduped(viewInflight, cacheKey, async () => {
        const { data } = await chain.readAsset(id);
        if (!data) return null;
        const decoded = chain.decodeAssetData(data);
        await writeUnlessDenied(id, async () => {
          imageCache.set(cacheKey, decoded, TTL.IMAGE);
          await setDiskCache("view", id, decoded, network);
        });
        return decoded;
      });
      if (!buf) return c.text("not found", 404);
    } catch (e: unknown) {
      const msg = e instanceof Error ? e.message : "unknown error";
      if (msg.includes("abort")) return c.text("timeout", 504);
      console.error("view fetch error:", msg);
      return c.text("failed to fetch", 500);
    }
  }

  const blockedAfter = await getBlockedContent(id);
  if (blockedAfter) return blockedContentResponse(blockedAfter);

  const proto = evaluateViewProto(c.req.header("X-Forwarded-Proto"));
  const host = sanitizeHostHeader(c.req.header("Host"), "gateway.iqlabs.dev");
  const baseUrl = `${proto}://${host}${process.env.BASE_PATH || ""}`;

  let html: string;
  if (chain.kind === "evm") {
    if (chain.detectImageType(buf)) return c.redirect(`/img/${id}`, 302);
    html = renderHtmlPage(buf.toString("utf-8"), id, baseUrl, chain.explorerTxUrl(id));
  } else {
    const screen = screenFor(id, baseUrl, buf, chain.detectImageType);
    const ogDesc = screen.kind === "TEXT" || screen.kind === "ASCII"
      ? buf.toString("utf-8").slice(0, 160)
      : `${screen.kind.toLowerCase()} inscription, on-chain via iqlabs`;
    html = renderPage(id, baseUrl, screen, ogDesc, "SOLANA", chain.explorerTxUrl(id));
  }

  const verif = buildVerifiabilityHeaders({
    body: html,
    resolvedId: id,
    chain: network,
  });
  if (etagMatches(c.req.header("If-None-Match"), verif.ETag)) {
    return c.body(null, 304, { ETag: verif.ETag, "X-IQ-Resolved-Id": id, "X-IQ-Chain": network });
  }
  const res = c.html(html, 200, {
    "Cache-Control": "public, max-age=300, must-revalidate",
    "X-Content-Type-Options": "nosniff",
    "Content-Security-Policy": VIEW_STRICT_CSP,
    ...verif,
  });
  return sandbox.action === "serve" ? applySandboxHeaders(res, sandbox.sandboxHost) : res;
});
