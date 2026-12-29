//! Modernized retro-terminal gateway homepage (`GET /`), interactive self-host
//! setup wizard (`GET /setup`), copy-pasteable agent skill (`GET /setup/SKILL.md`),
//! and OpenAPI 3.1 docs (`GET /openapi.json`, `GET /docs`).

use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

pub const SETUP_SKILL_MD: &str = include_str!("../assets/SETUP_SKILL.md");

const HOME_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>iq labs gateway v2</title>
<style>
  @font-face{font-family:'UnifontEX';src:url('https://cdn.jsdelivr.net/gh/stgiga/UnifontEX@main/UnifontExMono.woff2') format('woff2');font-display:swap}
  :root {
    --bg: #000;
    --bg-alt: #060a06;
    --fg: #d6ffd6;
    --fg-mute: #6aa87c;
    --fg-faint: #2b5236;
    --green: #0aff0a;
    --amber: #ffd166;
    --red: #ff5555;
    --rule: rgba(10, 255, 10, 0.22);
    --glow: 0 0 6px rgba(10, 255, 10, 0.45);
  }
  * { box-sizing: border-box; }
  html { scroll-behavior: smooth; }
  body {
    margin: 0;
    background: var(--bg);
    color: var(--fg);
    font-family: 'UnifontEX', ui-monospace, 'SFMono-Regular', Menlo, Consolas, monospace;
    font-size: 14px;
    line-height: 1.55;
    padding: 28px 20px 88px;
  }
  .wrap { max-width: 920px; margin: 0 auto; }
  pre.banner {
    color: var(--green);
    text-shadow: var(--glow);
    font-size: 11px;
    line-height: 1.2;
    margin: 0 0 10px;
    overflow-x: auto;
  }
  .meta { color: var(--fg-mute); font-size: 12px; margin-bottom: 24px; display: flex; flex-wrap: wrap; gap: 8px; align-items: center; }
  .meta a { color: var(--green); text-decoration: none; border-bottom: 1px dotted var(--rule); }
  .meta a:hover { border-bottom-color: var(--green); }
  .pill { border: 1px solid var(--rule); padding: 2px 8px; color: var(--green); font-size: 11px; text-transform: uppercase; letter-spacing: 0.06em; }
  .cta-box {
    border: 1px solid var(--green);
    background: var(--bg-alt);
    padding: 16px 18px;
    margin: 20px 0 28px;
  }
  .cta-box h3 { margin: 0 0 6px; color: var(--green); font-size: 14px; text-transform: uppercase; letter-spacing: 0.08em; }
  .cta-actions { display: flex; flex-wrap: wrap; gap: 10px; margin-top: 12px; }
  .btn {
    display: inline-block;
    border: 1px solid var(--green);
    background: transparent;
    color: var(--green);
    font: inherit;
    font-size: 13px;
    padding: 6px 12px;
    cursor: pointer;
    text-decoration: none;
  }
  .btn:hover { background: var(--green); color: #000; }
  .btn.primary { background: var(--green); color: #000; font-weight: 700; }
  .btn.primary:hover { background: #6dff6d; }
  h2 {
    margin: 34px 0 10px;
    font-size: 14px;
    text-transform: uppercase;
    letter-spacing: 0.1em;
    color: var(--green);
    border-bottom: 1px dashed var(--rule);
    padding-bottom: 6px;
  }
  h2 .num { color: var(--green); margin-right: 8px; }
  p { margin: 8px 0 12px; max-width: 780px; }
  a { color: var(--green); }
  code, pre { font-family: inherit; }
  code { color: var(--green); }
  table.kv { border-collapse: collapse; margin: 8px 0 16px; width: 100%; max-width: 780px; }
  table.kv td { padding: 5px 12px 5px 0; border-bottom: 1px dotted var(--rule); vertical-align: top; }
  table.kv td:first-child { color: var(--fg-mute); width: 220px; white-space: nowrap; }
  table.kv td.live { color: var(--green); font-variant-numeric: tabular-nums; }
  .ep { margin: 6px 0; display: flex; flex-wrap: wrap; gap: 8px; }
  .ep code:first-child { min-width: 310px; color: var(--fg); }
  .ep .desc { color: var(--fg-mute); }
  .pre-code {
    background: var(--bg-alt);
    border: 1px solid var(--rule);
    padding: 12px 14px;
    margin: 12px 0;
    overflow-x: auto;
    font-size: 13px;
    white-space: pre;
  }
  footer { margin-top: 56px; padding-top: 16px; border-top: 1px dashed var(--rule); color: var(--fg-faint); font-size: 12px; }
  footer a { color: var(--fg-mute); }
</style>
</head>
<body>
<div class="wrap">
<pre class="banner">    _____ ____    _____      _                                    ___  
   |_   _/ __ \  / ____|    | |                                  |__ \ 
     | || |  | || |  __ __ _| |_ _____      ____ _ _   _   __   __  ) |
     | || |  | || | |_ |/ _` | __/ _ \ \ /\ / / _` | | | | \ \ / / / / 
    _| || |__| || |__| | (_| | ||  __/\ V  V / (_| | |_| |  \ V / / /_ 
   |_____\____/  \_____|\__,_|\__\___| \_/\_/ \__,_|\__, |   \_/ |____|
                                                     __/ |             
                                                    |___/              </pre>

<div class="meta">
  <span class="pill" id="runtime-pill">rust v2 · 221 dafny proofs</span>
  <span id="ver">loading…</span>
  <span>&middot;</span>
  <a href="/setup">/setup (wizard)</a>
  <span>&middot;</span>
  <a href="/setup/SKILL.md">/setup/SKILL.md (agent skill)</a>
  <span>&middot;</span>
  <a href="/docs">/docs</a>
  <span>&middot;</span>
  <a href="/openapi.json">/openapi.json</a>
  <span>&middot;</span>
  <a href="/health">/health</a>
  <span>&middot;</span>
  <a href="/metrics">/metrics</a>
</div>

<div class="cta-box">
  <h3>$ deploy your own iq gateway anywhere in 2 minutes</h3>
  <p>
    Single-binary verified gateway for Solana + EVM: stream-to-disk media &amp; HLS, PR #40 chunked <code>/site</code> web seeds,
    Blockzilla 0-RPC R2 historical backfill, hedged multi-RPC, embedded QUIC TPU relay, and HTTP 451 moderation.
  </p>
  <div class="cta-actions">
    <a class="btn primary" href="/setup">Open Self-Host Setup Wizard &rarr;</a>
    <a class="btn" href="/setup/SKILL.md">View Copy-Paste SKILL.md</a>
    <button class="btn" id="copy-agent-btn" type="button">Copy AI Agent Setup Prompt</button>
  </div>
</div>

<h2><span class="num">$</span> live node status</h2>
<table class="kv">
  <tr><td>runtime / version</td><td class="live" id="runtime">loading…</td></tr>
  <tr><td>chains</td><td class="live" id="chains">loading…</td></tr>
  <tr><td>uptime</td><td class="live" id="uptime">loading…</td></tr>
  <tr><td>rpc pool &amp; hedge</td><td class="live" id="rpc">loading…</td></tr>
  <tr><td>disk cache / chunk cache</td><td class="live" id="cache">loading…</td></tr>
  <tr><td>embedded tpu quic</td><td class="live" id="tpu">loading…</td></tr>
  <tr><td>staged ingest (0-rpc reads)</td><td class="live" id="staged">loading…</td></tr>
  <tr><td>blockzilla r2 / getblock</td><td class="live" id="blockzilla">loading…</td></tr>
  <tr><td>dafny verified machines</td><td class="live" id="verified">loading…</td></tr>
</table>

<h2><span class="num">$</span> v2 endpoints</h2>
<div class="ep"><code>GET /site/{sig}/{path}</code><span class="desc">Manifest v1/v2 + PR #40 verified chunked streaming (HTTP 206/416) + _site.json policy</span></div>
<div class="ep"><code>GET /media/{id}</code><span class="desc">Stream-to-disk media (base64/z85/base128), RFC 9530 digests, HTTP 206, passive HLS</span></div>
<div class="ep"><code>GET /dedup/{sha256}</code><span class="desc">Per-network SHA-256 content dedup lookup (451-safe)</span></div>
<div class="ep"><code>POST /tpu/blast</code><span class="desc">IQLabs-allowlisted Ed25519-verified in-process QUIC TPU blast + chunk staging (via iq-sender)</span></div>
<div class="ep"><code>POST /tpu/rpc</code><span class="desc">Send-only JSON-RPC 2.0 sendTransaction + batch endpoint (1..=512, IQLabs-allowlisted)</span></div>
<div class="ep"><code>POST /tpu/handoff</code><span class="desc">Verified (signature, rawTx) handoff from standalone iq-sender (0-RPC reject, 1 batched status check)</span></div>
<div class="ep"><code>POST /v1/query</code><span class="desc">Structured SQLite query over indexed inscriptions (writers, tables, kinds, slot range)</span></div>
<div class="ep"><code>GET /search?q=...</code><span class="desc">FTS5 full-text catalog search across rows and inscriptions</span></div>
<div class="ep"><code>GET /table/{pda}/rows?kind=</code><span class="desc">Durable SQLite-indexed rows with optional kind filter + background head refresh</span></div>
<div class="ep"><code>GET /table/{pda}/slice?sigs=</code><span class="desc">Fetch up to 50 table rows by signature in requested order (cache-first + verified chain fallback)</span></div>
<div class="ep"><code>POST /table/{pda}/notify</code><span class="desc">Fail-closed on-chain verified row ingest + async media pre-warm + SSE fan-out</span></div>
<div class="ep"><code>GET /table/{pda}/subscribe</code><span class="desc">Bounded SSE live stream (hello / row / 30s ping)</span></div>
<div class="ep"><code>GET /data/{id} · /meta/{id} · /img/{id} · /view/{id}</code><span class="desc">Verified asset data, metadata, SolTube poster unwrap, CSP-sandboxed viewer</span></div>
<div class="ep"><code>GET /gate/{table}/{wallet}</code><span class="desc">SPL / ERC-20 token-gate verification (u128-safe)</span></div>
<div class="ep"><code>POST /admin/backfill/blockzilla</code><span class="desc">0-RPC historical epoch backfill from Solana Foundation Compact V2 R2 archive</span></div>
<div class="ep"><code>GET /cache/snapshot · /cache/manifest.json</code><span class="desc">WAL-safe VACUUM INTO tar.gz peer bootstrap + SHA-256 manifest</span></div>
<div class="ep"><code>GET /setup · GET /setup/SKILL.md</code><span class="desc">Interactive self-host generator + agent-agnostic setup skill</span></div>

<h2><span class="num">$</span> 1-line agent handoff</h2>
<div class="pre-code" id="agent-snippet">Read __ORIGIN__/setup/SKILL.md and walk me step-by-step through deploying and verifying my own IQ Gateway v2.</div>

<footer>
  IQ Gateway v2 &middot; <a href="/setup">Self-Host Wizard</a> &middot; <a href="/setup/SKILL.md">SKILL.md</a> &middot; <a href="/docs">API Docs</a> &middot; <a href="https://github.com/IQCoreTeam/iq-gateway">IQCoreTeam/iq-gateway</a>
</footer>
</div>
<script>
(async () => {
  const origin = location.origin;
  const snippet = document.getElementById('agent-snippet');
  if (snippet) snippet.textContent = snippet.textContent.replaceAll('__ORIGIN__', origin);

  const btn = document.getElementById('copy-agent-btn');
  if (btn) {
    btn.addEventListener('click', async () => {
      const prompt = `Read ${origin}/setup/SKILL.md and walk me step-by-step through deploying, configuring RPC/Blockzilla, securing, and verifying my own IQ Gateway v2.`;
      try {
        await navigator.clipboard.writeText(prompt);
        btn.textContent = 'Copied Agent Prompt!';
        setTimeout(() => { btn.textContent = 'Copy AI Agent Setup Prompt'; }, 2000);
      } catch {
        prompt && window.prompt('Copy this prompt for your AI agent:', prompt);
      }
    });
  }

  const fmt = (n) => {
    if (!Number.isFinite(n)) return '0 B';
    if (n < 1024) return n + ' B';
    if (n < 1048576) return (n / 1024).toFixed(1) + ' KB';
    if (n < 1073741824) return (n / 1048576).toFixed(1) + ' MB';
    return (n / 1073741824).toFixed(2) + ' GB';
  };
  const fmtUp = (sec) => {
    const d = Math.floor(sec / 86400);
    const h = Math.floor((sec % 86400) / 3600);
    const m = Math.floor((sec % 3600) / 60);
    return (d ? d + 'd ' : '') + h + 'h ' + m + 'm';
  };

  try {
    const h = await fetch('/health').then(r => r.json());
    document.getElementById('ver').textContent = 'v' + (h.version || '2.0.0');
    document.getElementById('runtime').textContent = (h.runtime || 'rust') + ' · v' + (h.version || '2.0.0');
    document.getElementById('chains').textContent = Array.isArray(h.chains) ? h.chains.join(', ') : 'solana';
    document.getElementById('uptime').textContent = typeof h.uptime === 'number' ? fmtUp(h.uptime) : '?';

    const rpc = h.rpc || {};
    const hedge = rpc.hedge?.enabled ? ` · hedged (${rpc.hedge.delayMs}ms)` : '';
    document.getElementById('rpc').textContent =
      `${rpc.solanaEndpoints ?? 1} endpoint(s) · helius=${rpc.heliusEnabled ? 'on' : 'off'}${hedge}`;

    const c = h.cache || {};
    const vc = h.chunkedSite || {};
    document.getElementById('cache').textContent =
      `${(c.entries ?? 0).toLocaleString()} entries (${fmt(c.totalSize ?? 0)}) · chunk cache ${vc.entries ?? 0} objs (${fmt(vc.bytes ?? 0)})`;

    const tpu = h.tpu || {};
    document.getElementById('tpu').textContent = tpu.enabled ? `enabled (${tpu.mode})` : 'disabled (opt-in)';

    const st = h.media?.stagedIngest || {};
    document.getElementById('staged').textContent =
      st.enabled ? `enabled · ${st.verified ?? 0} verified · 0 chunk getTx reads` : 'disabled (set IQ_STAGED_CHUNK_DIR)';

    const bz = h.blockzilla || {};
    const r2Label = bz.backfill?.r2NativeCompiled ? 'R2 native ready' : 'R2 build flag off';
    const gbLabel = bz.getBlock?.enabled ? `getBlock ${bz.getBlock.circuit}` : 'getBlock off';
    document.getElementById('blockzilla').textContent = `${r2Label} · ${gbLabel} · ${bz.queryIndex?.totalItems ?? 0} indexed`;

    const v = h.verified || {};
    document.getElementById('verified').textContent =
      `active (${(v.txv1Checks ?? 0) + (v.cacheChecks ?? 0) + (v.siteChecks ?? 0) + (v.ingestChecks ?? 0)} live checks)`;
  } catch (e) {}
})();
</script>
</body>
</html>
"#;

const SETUP_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>IQ Gateway v2 - Self-Host Setup Wizard</title>
<style>
  @font-face{font-family:'UnifontEX';src:url('https://cdn.jsdelivr.net/gh/stgiga/UnifontEX@main/UnifontExMono.woff2') format('woff2');font-display:swap}
  :root {
    --bg: #000;
    --bg-alt: #060b06;
    --fg: #d6ffd6;
    --fg-mute: #6aa87c;
    --green: #0aff0a;
    --rule: rgba(10, 255, 10, 0.24);
  }
  * { box-sizing: border-box; }
  body {
    margin: 0;
    background: var(--bg);
    color: var(--fg);
    font-family: 'UnifontEX', ui-monospace, 'SFMono-Regular', Menlo, Consolas, monospace;
    font-size: 14px;
    line-height: 1.5;
    padding: 24px 18px 80px;
  }
  .wrap { max-width: 960px; margin: 0 auto; }
  a { color: var(--green); }
  h1 { margin: 0 0 6px; color: var(--green); font-size: 18px; letter-spacing: 0.06em; text-transform: uppercase; }
  h2 { margin: 26px 0 10px; color: var(--green); font-size: 14px; text-transform: uppercase; letter-spacing: 0.08em; border-bottom: 1px dashed var(--rule); padding-bottom: 4px; }
  .sub { color: var(--fg-mute); margin: 0 0 20px; }
  .grid { display: grid; grid-template-columns: repeat(auto-fit, minmax(175px, 1fr)); gap: 10px; margin: 10px 0 16px; }
  .opt {
    border: 1px solid var(--rule);
    background: var(--bg-alt);
    padding: 10px 12px;
    cursor: pointer;
    text-align: left;
    color: var(--fg);
    font: inherit;
  }
  .opt strong { display: block; color: var(--green); margin-bottom: 4px; }
  .opt span { display: block; font-size: 12px; color: var(--fg-mute); }
  .opt.active { border-color: var(--green); box-shadow: inset 0 0 0 1px var(--green); }
  .fields { display: grid; grid-template-columns: repeat(auto-fit, minmax(220px, 1fr)); gap: 12px; margin: 12px 0; }
  label { display: block; font-size: 12px; color: var(--fg-mute); margin-bottom: 4px; }
  input, select {
    width: 100%;
    background: var(--bg-alt);
    border: 1px solid var(--rule);
    color: var(--fg);
    font: inherit;
    padding: 7px 9px;
  }
  input:focus, select:focus { outline: none; border-color: var(--green); }
  .bar { display: flex; flex-wrap: wrap; justify-content: space-between; align-items: center; gap: 8px; margin: 18px 0 6px; }
  .btn {
    border: 1px solid var(--green);
    background: transparent;
    color: var(--green);
    font: inherit;
    font-size: 12px;
    padding: 5px 10px;
    cursor: pointer;
    text-decoration: none;
  }
  .btn:hover { background: var(--green); color: #000; }
  .btn.primary { background: var(--green); color: #000; font-weight: 700; }
  pre.out {
    background: var(--bg-alt);
    border: 1px solid var(--rule);
    padding: 14px;
    margin: 0 0 14px;
    overflow-x: auto;
    font-size: 12.5px;
    white-space: pre;
    color: var(--fg);
  }
  .note { border-left: 2px solid var(--green); padding: 6px 12px; color: var(--fg-mute); margin: 10px 0; font-size: 13px; }
</style>
</head>
<body>
<div class="wrap">
  <div style="margin-bottom:14px;font-size:12px;">
    <a href="/">&larr; back to gateway</a> &middot; <a href="/setup/SKILL.md">raw SKILL.md</a> &middot; <a href="/docs">/docs</a>
  </div>
  <h1>$ iq gateway v2 - self-host setup wizard</h1>
  <p class="sub">Pick your host + RPC profile below. Copy the generated configs, or click "Copy AI Agent Prompt" to let Claude / Codex / Antigravity / Cursor walk you through the entire install.</p>

  <h2>1. where are you hosting?</h2>
  <div class="grid" id="platform-grid">
    <button class="opt active" data-platform="vps" type="button"><strong>VPS / Bare Metal</strong><span>Ubuntu / Hetzner + Docker + Caddy auto-HTTPS</span></button>
    <button class="opt" data-platform="akash" type="button"><strong>Akash Network</strong><span>Manifest v2 image + SDL v2.0 + escrow guide</span></button>
    <button class="opt" data-platform="docker" type="button"><strong>Docker Compose</strong><span>1-command container on any Linux/Mac box</span></button>
    <button class="opt" data-platform="fly" type="button"><strong>Fly.io / Railway</strong><span>Managed container + persistent cache volume</span></button>
    <button class="opt" data-platform="local" type="button"><strong>Local Dev / Test</strong><span>Run on localhost:3000 with zero spend</span></button>
  </div>

  <h2>2. rpc &amp; data profile</h2>
  <div class="grid" id="profile-grid">
    <button class="opt active" data-profile="free" type="button"><strong>Free / $0 RPC Mode</strong><span>Blockzilla free R2 archive + public Solana RPC</span></button>
    <button class="opt" data-profile="prod" type="button"><strong>Fast Production</strong><span>Dedicated Helius key + hedged backup RPC</span></button>
    <button class="opt" data-profile="soltube" type="button"><strong>Full SolTube Node</strong><span>+ Embedded QUIC TPU + 0-RPC staged ingest</span></button>
  </div>

  <h2>3. your gateway settings</h2>
  <div class="fields">
    <div><label for="domain">Public Domain</label><input id="domain" value="gateway.yourdomain.com"></div>
    <div><label for="image">Container Image</label><input id="image" value="ghcr.io/your-org/iq-gateway-rust:v2"></div>
    <div><label for="cacheSize">Max Cache Size</label><input id="cacheSize" value="10GB"></div>
    <div><label for="chainMode">Chain Mode</label><select id="chainMode"><option value="multi">Multi-chain (Solana + EVM)</option><option value="solana">Solana only (lower RAM)</option></select></div>
    <div><label for="sandbox">Optional Sandbox Domain</label><input id="sandbox" placeholder="sites.yourdomain.com"></div>
    <div>
      <label for="adminToken">Admin Token (client-side only)</label>
      <div style="display:flex;gap:6px;"><input id="adminToken" value="REPLACE_WITH_64_HEX_TOKEN"><button class="btn" id="gen-tok" type="button">Gen</button></div>
    </div>
  </div>

  <div class="bar">
    <strong>AI Agent 1-Click Handoff (Claude Code / Codex / Antigravity / Cursor)</strong>
    <button class="btn primary" data-copy="agent-out" type="button">Copy Agent Prompt</button>
  </div>
  <pre class="out" id="agent-out"></pre>

  <div class="bar">
    <strong>.env Configuration</strong>
    <button class="btn" data-copy="env-out" type="button">Copy .env</button>
  </div>
  <pre class="out" id="env-out"></pre>

  <div class="bar">
    <strong id="deploy-title">Deployment Manifest / Commands</strong>
    <button class="btn" data-copy="deploy-out" type="button">Copy Deploy Config</button>
  </div>
  <pre class="out" id="deploy-out"></pre>

  <div class="bar">
    <strong>Verification &amp; Blockzilla 0-RPC Backfill Commands</strong>
    <button class="btn" data-copy="verify-out" type="button">Copy Verify Commands</button>
  </div>
  <pre class="out" id="verify-out"></pre>

  <div class="note">
    Never commit RPC API keys, mnemonics, or <code>ADMIN_TOKEN</code> to git. Need the full agent instructions? Fetch <a href="/setup/SKILL.md">/setup/SKILL.md</a> directly.
  </div>
</div>

<script>
(() => {
  let platform = 'vps';
  let profile = 'free';

  const el = (id) => document.getElementById(id);
  const bindGroup = (gridId, attr, cb) => {
    document.querySelectorAll(`#${gridId} .opt`).forEach(btn => {
      btn.addEventListener('click', () => {
        document.querySelectorAll(`#${gridId} .opt`).forEach(b => b.classList.remove('active'));
        btn.classList.add('active');
        cb(btn.getAttribute(attr));
        render();
      });
    });
  };

  bindGroup('platform-grid', 'data-platform', (v) => { platform = v; });
  bindGroup('profile-grid', 'data-profile', (v) => { profile = v; });
  ['domain', 'image', 'cacheSize', 'chainMode', 'sandbox', 'adminToken'].forEach(id => {
    el(id).addEventListener('input', render);
    el(id).addEventListener('change', render);
  });

  el('gen-tok').addEventListener('click', () => {
    const bytes = new Uint8Array(32);
    crypto.getRandomValues(bytes);
    el('adminToken').value = Array.from(bytes, b => b.toString(16).padStart(2, '0')).join('');
    render();
  });

  document.querySelectorAll('[data-copy]').forEach(btn => {
    btn.addEventListener('click', async () => {
      const target = el(btn.getAttribute('data-copy'));
      if (!target) return;
      const orig = btn.textContent;
      try {
        await navigator.clipboard.writeText(target.textContent);
        btn.textContent = 'Copied!';
        setTimeout(() => { btn.textContent = orig; }, 1600);
      } catch {
        window.prompt('Copy text:', target.textContent);
      }
    });
  });

  function render() {
    const domain = el('domain').value.trim() || 'gateway.yourdomain.com';
    const image = el('image').value.trim() || 'ghcr.io/your-org/iq-gateway-rust:v2';
    const cacheSize = el('cacheSize').value.trim() || '10GB';
    const chainMode = el('chainMode').value;
    const sandbox = el('sandbox').value.trim();
    const adminToken = el('adminToken').value.trim() || 'REPLACE_WITH_64_HEX_TOKEN';
    const origin = location.origin;

    const envLines = [
      'HOST=0.0.0.0',
      'PORT=3000',
      'CACHE_DIR=/app/cache',
      `MAX_CACHE_SIZE=${cacheSize}`,
      'SITE_CHUNK_CACHE_BYTES=268435456',
      'IQ_MAX_MEDIA_MIB=100',
      ...(chainMode === 'solana' ? ['IQ_CHAIN=solana'] : ['# IQ_CHAIN omitted -> multi-chain (Solana + EVM)']),
      'SOLANA_CLUSTER=mainnet-beta',
      'SOLANA_RPC_ENDPOINT=https://api.mainnet-beta.solana.com',
      'BLOCKZILLA_ARCHIVE_URL=https://pub-97348740d6ef467aa2f1b4b62daa98dc.r2.dev/compact-v2/blockzilla-20261004',
    ];
    if (profile === 'prod' || profile === 'soltube') {
      envLines.push('HELIUS_API_KEY=REPLACE_WITH_DEDICATED_REVOCABLE_HELIUS_KEY');
      envLines.push('SOLANA_BACKUP_RPC_URL=https://solana-rpc.publicnode.com');
      envLines.push('RPC_HEDGE_DELAY_MS=800');
    }
    if (profile === 'soltube') {
      envLines.push('IQ_STAGED_CHUNK_DIR=/app/cache/staged');
      envLines.push('IQ_TPU_RPC_URL=https://api.mainnet-beta.solana.com');
      envLines.push('IQ_TPU_MODE=mainnet');
      envLines.push('IQ_TPU_CONFIRM_MAINNET_SEND=1');
    }
    if (sandbox) envLines.push(`SITE_SANDBOX_DOMAIN=${sandbox}`);
    envLines.push(`ADMIN_TOKEN=${adminToken}`);
    el('env-out').textContent = envLines.join('\n');

    el('agent-out').textContent =
      `Read ${origin}/setup/SKILL.md and walk me step-by-step through deploying IQ Gateway v2 on "${platform}" using the "${profile}" RPC profile for domain "${domain}" (chain mode: ${chainMode}). Do not commit secrets; verify /health, /admin 401 auth, and Blockzilla 0-RPC backfill when done.`;

    const titleMap = {
      vps: 'VPS Setup (Docker Compose + Caddy Auto-HTTPS + UFW)',
      akash: 'Akash Network (Manifest v2 Buildx + deploy.yaml SDL v2.0)',
      docker: 'Docker Compose (docker-compose.yml)',
      fly: 'Fly.io Configuration (fly.toml + volume)',
      local: 'Local Build & Run Commands (Rust v2 w/ Blockzilla R2)',
    };
    el('deploy-title').textContent = titleMap[platform];

    if (platform === 'vps') {
      el('deploy-out').textContent = `# 1. On your Ubuntu VPS:
sudo mkdir -p /opt/iq-gateway/cache && cd /opt/iq-gateway
# Save .env above to /opt/iq-gateway/.env (chmod 600 .env)

cat <<'EOF' > docker-compose.yml
services:
  iq-gateway:
    image: ${image}
    restart: unless-stopped
    env_file: .env
    ports: ["127.0.0.1:3000:3000"]
    volumes: ["/opt/iq-gateway/cache:/app/cache"]
EOF

sudo docker compose up -d

# 2. /etc/caddy/Caddyfile (automatic HTTPS):
${domain} {
  encode zstd gzip
  reverse_proxy 127.0.0.1:3000 {
    flush_interval -1
  }
}
sudo systemctl reload caddy
sudo ufw allow 22/tcp && sudo ufw allow 80/tcp && sudo ufw allow 443/tcp && sudo ufw --force enable`;
    } else if (platform === 'akash') {
      const sdlEnv = envLines
        .filter(l => !l.startsWith('#'))
        .map(l => `      - ${l}`)
        .join('\n');
      el('deploy-out').textContent = `# STEP 1: Build & push classic Docker Manifest v2 image (required for Akash!)
docker buildx build --platform linux/amd64 \\
  --provenance=false --sbom=false \\
  --output="type=registry,oci-mediatypes=false" \\
  -t ${image} .

# STEP 2: Paste deploy.yaml in Akash Console (keep secrets out of git!)
version: "2.0"
services:
  gateway:
    image: ${image}
    expose:
      - port: 3000
        as: 80
        to:
          - global: true
        accept:
          - ${domain}
    env:
${sdlEnv}
    params:
      storage:
        cache:
          mount: /app/cache
          readOnly: false
profiles:
  compute:
    gateway:
      resources:
        cpu: { units: 1 }
        memory: { size: 2Gi }
        storage:
          - size: 2Gi
          - name: cache
            size: 12Gi
            attributes: { persistent: true, class: beta3 }
  placement:
    dcloud:
      pricing:
        gateway: { denom: uact, amount: 20 }
deployment:
  gateway:
    dcloud: { profile: gateway, count: 1 }`;
    } else if (platform === 'docker') {
      el('deploy-out').textContent = `services:
  iq-gateway:
    image: ${image}
    restart: unless-stopped
    env_file: .env
    ports:
      - "3000:3000"
    volumes:
      - iq_gateway_cache:/app/cache

volumes:
  iq_gateway_cache:`;
    } else if (platform === 'fly') {
      el('deploy-out').textContent = `# fly.toml
app = "iq-gateway-v2"
primary_region = "sjc"

[build]
  image = "${image}"

[http_service]
  internal_port = 3000
  force_https = true
  auto_stop_machines = "off"
  min_machines_running = 1

[[mounts]]
  source = "iq_cache"
  destination = "/app/cache"

# Set secrets safely (never in fly.toml):
# fly volumes create iq_cache --size 15 --region sjc
# fly secrets set ADMIN_TOKEN=... HELIUS_API_KEY=...
# fly deploy`;
    } else {
      el('deploy-out').textContent = `# Build & run flagship Rust v2 locally with native Blockzilla R2 archive reader:
cargo +1.100.0 run --release --features blockzilla-r2 -- --max-media-mib 100

# Or Bun/TS v2:
bun install && bun run dev`;
    }

    const baseUrl = platform === 'local' ? 'http://127.0.0.1:3000' : `https://${domain}`;
    el('verify-out').textContent = `# 1. Verify health & features
curl -fsS "${baseUrl}/health" | jq .

# 2. Verify admin routes reject missing token (must return 401)
curl -s -o /dev/null -w "admin_no_auth=%{http_code}\\n" "${baseUrl}/admin/block-data"

# 3. Run 0-RPC Blockzilla R2 cold-start backfill on Solana mainnet epoch 1109
curl -fsS -X POST "${baseUrl}/admin/backfill/blockzilla" \\
  -H "Authorization: Bearer ${adminToken}" \\
  -H "Content-Type: application/json" \\
  -d '{"epoch":1109,"firstBlock":0,"maxBlocks":2000}' | jq .

# 4. Query newly indexed inscriptions
curl -fsS "${baseUrl}/v1/query/stats" | jq .`;
  }

  render();
})();
</script>
</body>
</html>
"#;

const DOCS_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>IQ Gateway v2 - API Docs</title>
<style>
  body { margin:0; background:#000; color:#d6ffd6; font-family:ui-monospace,Menlo,Consolas,monospace; font-size:13.5px; line-height:1.5; padding:24px 18px 80px; }
  .wrap { max-width:920px; margin:0 auto; }
  a { color:#0aff0a; }
  h1 { color:#0aff0a; font-size:17px; margin:0 0 8px; text-transform:uppercase; }
  .row { border:1px solid rgba(10,255,10,0.22); background:#050905; padding:10px 12px; margin:8px 0; }
  .m { display:inline-block; min-width:64px; color:#000; background:#0aff0a; font-weight:700; text-align:center; padding:1px 6px; margin-right:8px; font-size:12px; }
  .m.post { background:#ffd166; }
  .m.delete { background:#ff5555; color:#fff; }
  .p { color:#fff; font-weight:700; }
  .d { color:#6aa87c; margin-top:4px; font-size:12.5px; }
</style>
</head>
<body>
<div class="wrap">
  <div style="margin-bottom:14px;font-size:12px;"><a href="/">&larr; home</a> &middot; <a href="/setup">/setup</a> &middot; <a href="/setup/SKILL.md">/setup/SKILL.md</a> &middot; <a href="/openapi.json">raw openapi.json</a></div>
  <h1>$ iq gateway v2 - api reference</h1>
  <div id="list">loading /openapi.json…</div>
</div>
<script>
(async () => {
  const el = document.getElementById('list');
  try {
    const spec = await fetch('/openapi.json').then(r => r.json());
    el.innerHTML = '';
    for (const [path, ops] of Object.entries(spec.paths || {})) {
      for (const [method, info] of Object.entries(ops)) {
        const div = document.createElement('div');
        div.className = 'row';
        const m = method.toUpperCase();
        const cls = m === 'POST' ? 'm post' : m === 'DELETE' ? 'm delete' : 'm';
        div.innerHTML = `<span class="${cls}">${m}</span><span class="p"></span><div class="d"></div>`;
        div.querySelector('.p').textContent = path;
        div.querySelector('.d').textContent = info.summary || info.description || '';
        el.appendChild(div);
      }
    }
  } catch (e) {
    el.textContent = 'Failed loading /openapi.json: ' + e;
  }
})();
</script>
</body>
</html>
"#;

pub fn html_response(body: &'static str) -> Response {
    let mut res = (StatusCode::OK, body).into_response();
    res.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    res.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    res
}

pub fn home_response() -> Response {
    html_response(HOME_HTML)
}

pub fn setup_wizard_response() -> Response {
    html_response(SETUP_HTML)
}

pub fn setup_skill_response() -> Response {
    let mut res = (StatusCode::OK, SETUP_SKILL_MD).into_response();
    res.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/markdown; charset=utf-8"),
    );
    res.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    res
}

pub fn docs_response() -> Response {
    html_response(DOCS_HTML)
}

pub fn build_openapi_spec(version: &str) -> Value {
    let mut paths = serde_json::Map::new();
    let entries: &[(&str, &str, &str)] = &[
        (
            "/",
            "get",
            "Gateway terminal homepage with live node telemetry",
        ),
        (
            "/setup",
            "get",
            "Interactive self-host setup wizard (VPS, Akash, Docker, Fly.io, Local)",
        ),
        (
            "/setup/SKILL.md",
            "get",
            "Agent-agnostic Markdown setup skill for Claude/Codex/Antigravity/Cursor",
        ),
        (
            "/health",
            "get",
            "Live health, RPC pool/hedge, cache, TPU QUIC, Blockzilla, and Dafny machine status",
        ),
        ("/version", "get", "Gateway runtime and version metadata"),
        ("/metrics", "get", "Prometheus text format metrics"),
        ("/openapi.json", "get", "OpenAPI 3.1 schema"),
        ("/docs", "get", "Self-hosted API documentation explorer"),
        (
            "/data/{id}",
            "get",
            "Read verified on-chain asset bytes with RFC 9530 Content-Digest and ETag",
        ),
        (
            "/meta/{id}",
            "get",
            "Read inscription Metaplex and raw code_in metadata in 1 RPC call (0 RPC when cached/backfilled)",
        ),
        (
            "/media/{id}",
            "get",
            "Stream-to-disk media (base64/z85/base128), HTTP 206 Range, and passive HLS (.m3u8/.ts)",
        ),
        (
            "/dedup/{sha256}",
            "get",
            "Per-network SHA-256 content dedup lookup (451-safe)",
        ),
        (
            "/img/{id}",
            "get",
            "Serve image asset or SolTube video poster with SVG sandbox CSP",
        ),
        (
            "/view/{id}",
            "get",
            "Escaped HTML viewer with strict X-Forwarded-Proto allowlist",
        ),
        (
            "/site/{sig}",
            "get",
            "Serve site manifest index with Manifest v1/v2, _site.json policy, and sandbox redirects",
        ),
        (
            "/site/{sig}",
            "head",
            "Site manifest index headers and byte length",
        ),
        (
            "/site/{sig}/{path}",
            "get",
            "Serve site file or PR #40 verified chunked file with HTTP 206/416 byte ranges",
        ),
        (
            "/site/{sig}/{path}",
            "head",
            "Site file headers and byte length",
        ),
        (
            "/search",
            "get",
            "FTS5 full-text search across indexed rows and assets",
        ),
        (
            "/v1/query",
            "post",
            "Structured SQLite query over indexed inscriptions (writers, tables, kinds, slot range)",
        ),
        (
            "/v1/query/stats",
            "get",
            "Counts of indexed items, sig_slots, writers, and tables",
        ),
        (
            "/tpu/blast",
            "post",
            "In-process QUIC TPU blast for allowlisted IQLabs transactions with bounded chunk staging",
        ),
        (
            "/tpu/rpc",
            "post",
            "Send-only JSON-RPC 2.0 sendTransaction and batch endpoint (up to 512 requests) routed through the IQLabs-allowlisted QUIC TPU pipeline",
        ),
        (
            "/tpu/handoff",
            "post",
            "Verified (signature, rawTx) handoff for standalone iq-sender (works with TPU_BLAST_ENABLED=false): local Ed25519/IQ validation + single batched getSignatureStatuses confirmation before staging",
        ),
        (
            "/tpu/health",
            "get",
            "In-process QUIC TPU relay health, swQoS identity pubkey status, and stats",
        ),
        (
            "/table/{pda}/rows",
            "get",
            "Paginated Solana table rows with optional ?kind= filter and background head refresh",
        ),
        (
            "/table/{pda}/slice",
            "get",
            "Fetch up to 50 Solana table rows by comma-separated ?sigs= in requested order (451-safe)",
        ),
        (
            "/table/{pda}/notify",
            "post",
            "Fail-closed verified Solana table row ingest + async media pre-warm",
        ),
        (
            "/table/{pda}/subscribe",
            "get",
            "Bounded SSE live row stream for a Solana table PDA",
        ),
        (
            "/table/{root}/{name}/rows",
            "get",
            "Paginated EVM table rows (?network=)",
        ),
        (
            "/table/{root}/{name}/notify",
            "post",
            "Fail-closed verified EVM table row ingest",
        ),
        (
            "/table/{root}/{name}/subscribe",
            "get",
            "Bounded SSE live row stream for an EVM table",
        ),
        (
            "/gate/{tablePda}/check/{wallet}",
            "get",
            "Solana SPL token-gate balance verification",
        ),
        (
            "/gate/{root}/{table}/check/{wallet}",
            "get",
            "EVM ERC-20/native token-gate verification (u128-safe)",
        ),
        ("/cache/info", "get", "Disk & memory cache statistics"),
        (
            "/cache/manifest.json",
            "get",
            "SHA-256 manifest of cached blobs",
        ),
        (
            "/cache/snapshot",
            "get",
            "Admin-authenticated single-flight WAL-safe VACUUM INTO tar.gz snapshot",
        ),
        (
            "/admin/block-data",
            "get",
            "Admin list HTTP 451 moderation entries",
        ),
        (
            "/admin/block-data",
            "post",
            "Admin block content under HTTP 451 and purge caches",
        ),
        (
            "/admin/block-data/{id}",
            "delete",
            "Admin remove HTTP 451 moderation entry",
        ),
        (
            "/admin/backfill/blockzilla",
            "post",
            "Admin trigger 0-RPC Solana Foundation Compact V2 R2 historical epoch backfill",
        ),
        (
            "/admin/backfill/blockzilla/status",
            "get",
            "Admin inspect Blockzilla R2 backfill status and last report",
        ),
    ];
    for &(path, method, summary) in entries {
        let entry = paths
            .entry(path.to_string())
            .or_insert_with(|| Value::Object(serde_json::Map::new()));
        if let Value::Object(ops) = entry {
            ops.insert(method.to_string(), json!({ "summary": summary }));
        }
    }
    json!({
        "openapi": "3.1.0",
        "info": {
            "title": "IQ Gateway v2 (Native Rust + Vibestack)",
            "version": version,
            "description": "Formally verified multi-chain HTTP cache for IQ Labs on-chain content with PR #40 chunked /site streaming, stream-to-disk media & HLS, embedded QUIC TPU relay, Verified Staged Ingest, Blockzilla 0-RPC R2 backfill, and /v1/query."
        },
        "paths": Value::Object(paths)
    })
}
