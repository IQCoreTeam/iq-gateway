// GET /setup — Interactive self-host setup wizard (VPS, Akash, Docker, Fly.io, Local)
// GET /setup/SKILL.md — Agent-agnostic Markdown setup skill for Claude/Codex/Antigravity/Cursor

import { Hono } from "hono";
import { readFileSync } from "node:fs";

const SETUP_SKILL_MD = readFileSync(new URL("../../docs/SETUP_SKILL.md", import.meta.url), "utf8");

const SETUP_HTML = `<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>IQ Gateway v2 — Self-Host Setup Wizard</title>
<style>
  @font-face{font-family:'UnifontEX';src:url('/fonts/unifont.woff2') format('woff2'),url('https://cdn.jsdelivr.net/gh/stgiga/UnifontEX@main/UnifontExMono.woff2') format('woff2');font-display:swap}
  :root { --bg:#000; --bg-alt:#060b06; --fg:#d6ffd6; --fg-mute:#6aa87c; --green:#0aff0a; --rule:rgba(10,255,10,0.24); }
  * { box-sizing:border-box; }
  body { margin:0; background:var(--bg); color:var(--fg); font-family:'UnifontEX',ui-monospace,Menlo,Consolas,monospace; font-size:14px; line-height:1.5; padding:24px 18px 80px; }
  .wrap { max-width:960px; margin:0 auto; }
  a { color:var(--green); }
  h1 { margin:0 0 6px; color:var(--green); font-size:18px; letter-spacing:0.06em; text-transform:uppercase; }
  h2 { margin:26px 0 10px; color:var(--green); font-size:14px; text-transform:uppercase; letter-spacing:0.08em; border-bottom:1px dashed var(--rule); padding-bottom:4px; }
  .sub { color:var(--fg-mute); margin:0 0 20px; }
  .grid { display:grid; grid-template-columns:repeat(auto-fit,minmax(175px,1fr)); gap:10px; margin:10px 0 16px; }
  .opt { border:1px solid var(--rule); background:var(--bg-alt); padding:10px 12px; cursor:pointer; text-align:left; color:var(--fg); font:inherit; }
  .opt strong { display:block; color:var(--green); margin-bottom:4px; }
  .opt span { display:block; font-size:12px; color:var(--fg-mute); }
  .opt.active { border-color:var(--green); box-shadow:inset 0 0 0 1px var(--green); }
  .fields { display:grid; grid-template-columns:repeat(auto-fit,minmax(220px,1fr)); gap:12px; margin:12px 0; }
  label { display:block; font-size:12px; color:var(--fg-mute); margin-bottom:4px; }
  input, select { width:100%; background:var(--bg-alt); border:1px solid var(--rule); color:var(--fg); font:inherit; padding:7px 9px; }
  input:focus, select:focus { outline:none; border-color:var(--green); }
  .bar { display:flex; flex-wrap:wrap; justify-content:space-between; align-items:center; gap:8px; margin:18px 0 6px; }
  .btn { border:1px solid var(--green); background:transparent; color:var(--green); font:inherit; font-size:12px; padding:5px 10px; cursor:pointer; text-decoration:none; }
  .btn:hover { background:var(--green); color:#000; }
  .btn.primary { background:var(--green); color:#000; font-weight:700; }
  pre.out { background:var(--bg-alt); border:1px solid var(--rule); padding:14px; margin:0 0 14px; overflow-x:auto; font-size:12.5px; white-space:pre; color:var(--fg); }
</style>
</head>
<body>
<div class="wrap">
  <div style="margin-bottom:14px;font-size:12px;"><a href="/">&larr; back to gateway</a> &middot; <a href="/setup/SKILL.md">raw SKILL.md</a> &middot; <a href="/docs">/docs</a></div>
  <h1>$ iq gateway v2 — self-host setup wizard</h1>
  <p class="sub">Choose your target host and RPC profile. Copy the generated files, or click "Copy Agent Prompt" so any AI coding agent walks you through the full deploy.</p>

  <h2>1. hosting target</h2>
  <div class="grid" id="platform-grid">
    <button class="opt active" data-platform="vps" type="button"><strong>VPS / Bare Metal</strong><span>Ubuntu / Hetzner + Docker + Caddy auto-HTTPS</span></button>
    <button class="opt" data-platform="akash" type="button"><strong>Akash Network</strong><span>Classic Manifest v2 + SDL v2.0 + escrow guide</span></button>
    <button class="opt" data-platform="docker" type="button"><strong>Docker Compose</strong><span>1-command container on any Linux/Mac host</span></button>
    <button class="opt" data-platform="fly" type="button"><strong>Fly.io / Railway</strong><span>Managed container + persistent cache volume</span></button>
    <button class="opt" data-platform="local" type="button"><strong>Local Dev / Test</strong><span>Run locally on localhost:3000 ($0 spend)</span></button>
  </div>

  <h2>2. rpc &amp; data profile</h2>
  <div class="grid" id="profile-grid">
    <button class="opt active" data-profile="free" type="button"><strong>Free / $0 RPC Mode</strong><span>Blockzilla R2 archive + public Solana RPC</span></button>
    <button class="opt" data-profile="prod" type="button"><strong>Fast Production</strong><span>Dedicated Helius key + hedged backup RPC</span></button>
    <button class="opt" data-profile="soltube" type="button"><strong>Full SolTube Node</strong><span>+ QUIC TPU relay + 0-RPC staged ingest</span></button>
  </div>

  <h2>3. gateway settings</h2>
  <div class="fields">
    <div><label for="domain">Public Domain</label><input id="domain" value="gateway.yourdomain.com"></div>
    <div><label for="image">Container Image</label><input id="image" value="ghcr.io/your-org/iq-gateway-rust:v2"></div>
    <div><label for="cacheSize">Max Cache Size</label><input id="cacheSize" value="10GB"></div>
    <div><label for="chainMode">Chain Mode</label><select id="chainMode"><option value="multi">Multi-chain (Solana + EVM)</option><option value="solana">Solana only</option></select></div>
    <div><label for="sandbox">Optional Sandbox Domain</label><input id="sandbox" placeholder="sites.yourdomain.com"></div>
    <div><label for="adminToken">Admin Token (generated in browser)</label><div style="display:flex;gap:6px;"><input id="adminToken" value="REPLACE_WITH_64_HEX_TOKEN"><button class="btn" id="gen-tok" type="button">Gen</button></div></div>
  </div>

  <div class="bar"><strong>AI Agent 1-Click Handoff</strong><button class="btn primary" data-copy="agent-out" type="button">Copy Agent Prompt</button></div>
  <pre class="out" id="agent-out"></pre>

  <div class="bar"><strong>.env Configuration</strong><button class="btn" data-copy="env-out" type="button">Copy .env</button></div>
  <pre class="out" id="env-out"></pre>

  <div class="bar"><strong id="deploy-title">Deploy Manifest</strong><button class="btn" data-copy="deploy-out" type="button">Copy Deploy Config</button></div>
  <pre class="out" id="deploy-out"></pre>

  <div class="bar"><strong>Post-Deploy Verification</strong><button class="btn" data-copy="verify-out" type="button">Copy Verify Commands</button></div>
  <pre class="out" id="verify-out"></pre>
</div>
<script>
(() => {
  let platform = 'vps', profile = 'free';
  const el = (id) => document.getElementById(id);
  const bind = (grid, attr, cb) => document.querySelectorAll('#' + grid + ' .opt').forEach(b => b.addEventListener('click', () => {
    document.querySelectorAll('#' + grid + ' .opt').forEach(x => x.classList.remove('active'));
    b.classList.add('active'); cb(b.getAttribute(attr)); render();
  }));
  bind('platform-grid', 'data-platform', v => platform = v);
  bind('profile-grid', 'data-profile', v => profile = v);
  ['domain','image','cacheSize','chainMode','sandbox','adminToken'].forEach(id => { el(id).addEventListener('input', render); el(id).addEventListener('change', render); });
  el('gen-tok').addEventListener('click', () => { const b = new Uint8Array(32); crypto.getRandomValues(b); el('adminToken').value = Array.from(b, x => x.toString(16).padStart(2,'0')).join(''); render(); });
  document.querySelectorAll('[data-copy]').forEach(btn => btn.addEventListener('click', async () => {
    const t = el(btn.getAttribute('data-copy')); if (!t) return; const o = btn.textContent;
    try { await navigator.clipboard.writeText(t.textContent); btn.textContent = 'Copied!'; setTimeout(() => btn.textContent = o, 1500); } catch { window.prompt('Copy:', t.textContent); }
  }));
  function render() {
    const domain = el('domain').value.trim() || 'gateway.yourdomain.com';
    const image = el('image').value.trim() || 'ghcr.io/your-org/iq-gateway-rust:v2';
    const cacheSize = el('cacheSize').value.trim() || '10GB';
    const chainMode = el('chainMode').value;
    const sandbox = el('sandbox').value.trim();
    const adminToken = el('adminToken').value.trim() || 'REPLACE_WITH_64_HEX_TOKEN';
    const origin = location.origin;
    const env = [
      'HOST=0.0.0.0','PORT=3000','CACHE_DIR=/app/cache',\`MAX_CACHE_SIZE=\${cacheSize}\`,'SITE_CHUNK_CACHE_BYTES=268435456','IQ_MAX_MEDIA_MIB=100',
      ...(chainMode === 'solana' ? ['IQ_CHAIN=solana'] : ['# IQ_CHAIN omitted -> multi-chain']),
      'SOLANA_CLUSTER=mainnet-beta','SOLANA_RPC_ENDPOINT=https://api.mainnet-beta.solana.com',
      'BLOCKZILLA_ARCHIVE_URL=https://pub-97348740d6ef467aa2f1b4b62daa98dc.r2.dev/compact-v2/blockzilla-20261004',
    ];
    if (profile !== 'free') { env.push('HELIUS_API_KEY=REPLACE_WITH_REVOCABLE_KEY','SOLANA_BACKUP_RPC_URL=https://solana-rpc.publicnode.com','RPC_HEDGE_DELAY_MS=350'); }
    if (profile === 'soltube') { env.push('IQ_STAGED_CHUNK_DIR=/app/cache/staged','IQ_TPU_MODE=mainnet','IQ_TPU_CONFIRM_MAINNET_SEND=1'); }
    if (sandbox) env.push(\`SITE_SANDBOX_DOMAIN=\${sandbox}\`);
    env.push(\`ADMIN_TOKEN=\${adminToken}\`);
    el('env-out').textContent = env.join('\\n');
    el('agent-out').textContent = \`Read \${origin}/setup/SKILL.md and walk me step-by-step through deploying IQ Gateway v2 on "\${platform}" using the "\${profile}" profile for domain "\${domain}" (\${chainMode}). Keep secrets out of git and verify /health + 401 admin auth.\`;
    const base = platform === 'local' ? 'http://127.0.0.1:3000' : \`https://\${domain}\`;
    if (platform === 'akash') {
      el('deploy-title').textContent = 'Akash Network (Classic Manifest v2 + deploy.yaml)';
      el('deploy-out').textContent = \`docker buildx build --platform linux/amd64 --provenance=false --sbom=false --output="type=registry,oci-mediatypes=false" -t \${image} .\\n\\nversion: "2.0"\\nservices:\\n  gateway:\\n    image: \${image}\\n    expose:\\n      - port: 3000\\n        as: 80\\n        to: [{ global: true }]\\n        accept: [\${domain}]\\n    env:\\n\${env.filter(x=>!x.startsWith('#')).map(x=>'      - '+x).join('\\n')}\\n    params:\\n      storage:\\n        cache: { mount: /app/cache, readOnly: false }\\nprofiles:\\n  compute:\\n    gateway:\\n      resources:\\n        cpu: { units: 1 }\\n        memory: { size: 2Gi }\\n        storage:\\n          - size: 2Gi\\n          - name: cache\\n            size: 12Gi\\n            attributes: { persistent: true, class: beta3 }\\n  placement:\\n    dcloud:\\n      pricing: { gateway: { denom: uact, amount: 20 } }\\ndeployment:\\n  gateway:\\n    dcloud: { profile: gateway, count: 1 }\`;
    } else if (platform === 'vps') {
      el('deploy-title').textContent = 'VPS (Docker Compose + Caddy Auto-HTTPS)';
      el('deploy-out').textContent = \`# /opt/iq-gateway/docker-compose.yml\\nservices:\\n  iq-gateway:\\n    image: \${image}\\n    restart: unless-stopped\\n    env_file: .env\\n    ports: ["127.0.0.1:3000:3000"]\\n    volumes: ["/opt/iq-gateway/cache:/app/cache"]\\n\\n# /etc/caddy/Caddyfile\\n\${domain} {\\n  encode zstd gzip\\n  reverse_proxy 127.0.0.1:3000 { flush_interval -1 }\\n}\`;
    } else if (platform === 'docker') {
      el('deploy-title').textContent = 'Docker Compose';
      el('deploy-out').textContent = \`services:\\n  iq-gateway:\\n    image: \${image}\\n    restart: unless-stopped\\n    env_file: .env\\n    ports: ["3000:3000"]\\n    volumes: ["iq_gateway_cache:/app/cache"]\\nvolumes:\\n  iq_gateway_cache:\`;
    } else if (platform === 'fly') {
      el('deploy-title').textContent = 'Fly.io (fly.toml)';
      el('deploy-out').textContent = \`app = "iq-gateway-v2"\\nprimary_region = "sjc"\\n[build]\\n  image = "\${image}"\\n[http_service]\\n  internal_port = 3000\\n  force_https = true\\n  auto_stop_machines = "off"\\n  min_machines_running = 1\\n[[mounts]]\\n  source = "iq_cache"\\n  destination = "/app/cache"\`;
    } else {
      el('deploy-title').textContent = 'Local Dev Commands';
      el('deploy-out').textContent = \`# Rust v2 (flagship w/ Blockzilla R2):\\ncargo +1.100.0 run --release --features blockzilla-r2\\n# Bun/TS v2:\\nbun install && bun run dev\`;
    }
    el('verify-out').textContent = \`curl -fsS "\${base}/health" | jq .\\ncurl -s -o /dev/null -w "admin_no_auth=%{http_code}\\\\n" "\${base}/admin/block-data"\\ncurl -fsS "\${base}/v1/query/stats" | jq .\`;
  }
  render();
})();
</script>
</body>
</html>`;

export const setupRouter = new Hono();

setupRouter.get("/", (c) => {
  c.header("X-Content-Type-Options", "nosniff");
  return c.html(SETUP_HTML);
});

setupRouter.get("/SKILL.md", (c) => {
  return new Response(SETUP_SKILL_MD, {
    status: 200,
    headers: {
      "Content-Type": "text/markdown; charset=utf-8",
      "X-Content-Type-Options": "nosniff",
    },
  });
});
