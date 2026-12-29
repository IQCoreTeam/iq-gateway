---
name: iq-gateway-setup
description: Step-by-step agent-agnostic guide to deploy, configure, fund, secure, and verify a self-hosted IQ Gateway v2 anywhere (VPS/Bare Metal, Akash Network, Docker Compose, Fly.io/Railway, or Local Dev) with optional Blockzilla 0-RPC R2 backfill, PR #40 chunked /site streaming, hedged multi-RPC, and embedded QUIC TPU relay.
---

# IQ Gateway v2 - Universal Self-Host Setup Skill

Use this skill whenever a human asks you to deploy, upgrade, migrate, or verify an **IQ Gateway** on their own infrastructure. Ask the 3 preflight questions below first, NEVER commit or print secrets/API keys/mnemonics, and ALWAYS run the verification checklist at the end.

## 0. Preflight Interview (Ask the User First)

1. **Where do you want to host it?**
   - **VPS / Bare Metal Linux** (Ubuntu 24.04 on Hetzner, DigitalOcean, Linode, home server) - easiest full-control option (~$4-8/mo, automatic HTTPS via Caddy, persistent NVMe cache).
   - **Akash Network** (decentralized cloud, ~\$5-8/mo in ACT/AKT) - censorship-resistant container with persistent `/app/cache` volume.
   - **Docker Compose** (any Linux/macOS host with Docker).
   - **Fly.io / Railway / Coolify** (managed container PaaS).
   - **Local Dev / Mainnet Read-Only Test** (zero spend, runs on `localhost:3000`).
2. **Which RPC & speed profile do you want?**
   - **Free / \$0 RPC Mode (Great for starting):** Uses Solana Foundation's free public Blockzilla R2 archive for 0-RPC historical backfill + public Solana RPC (`https://api.mainnet-beta.solana.com`) for live reads.
   - **Fast Production Mode (Recommended):** Dedicated revocable **Helius API key** (`HELIUS_API_KEY`) + backup hedged RPC (`SOLANA_BACKUP_RPC_URL` + `RPC_HEDGE_DELAY_MS=800`) + optional Blockzilla `getBlock` fallback (`BLOCKZILLA_GETBLOCK_URL`).
   - **Full SolTube Upload Node:** Production Mode + **Embedded QUIC TPU Relay** (`IQ_TPU_MODE=mainnet` + `IQ_TPU_CONFIRM_MAINNET_SEND=1`) + **Verified Staged Ingest** (`IQ_STAGED_CHUNK_DIR=/app/cache/staged`) → `0` `getTransaction` chunk reads on big video uploads.
3. **Domain & Isolation:**
   - Custom domain (e.g. `gateway.yourdomain.com`) behind Cloudflare (`Full (Strict)` SSL) or direct Caddy HTTPS.
   - Optional dedicated origin-isolation wildcard domain (`SITE_SANDBOX_DOMAIN=sites.yourdomain.com`) so every `/site/<sig>` runs on its own `<base32>.sites.yourdomain.com` origin.

---

## 1. Track Choice: Rust v2 (Flagship) vs Bun/TS v2

| Track | Best For | Memory | Embedded QUIC TPU | Blockzilla 0-RPC R2 Backfill |
|---|---|---|---|---|
| **Rust v2 (`vibestack-rust`)** | Production VPS, Akash, low-RAM boxes, all-in-one binary | ~30-80 MiB RSS | **Built-in** (zero sidecar) | **Built-in** (`--features blockzilla-r2`) |
| **Bun/TS v2 (`vibestack-next`)** | Upstream IQCoreTeam parity, JS/TS hacking | ~150-350 MiB RSS | Via `IQ_TPU_RELAY_URL` sidecar | Via `BLOCKZILLA_GETBLOCK_URL` fallback |

Both tracks share the same **221/221 Dafny-verified specs**, multi-chain routing (`solana`, `sepolia`, `monad`, `monadTestnet`, `robinhood`, `bsc`), SQLite WAL + FTS5 `/search`, stream-to-disk `/media/:id`, composite `(sha256, network)` `/dedup/:sha256`, PR `#40` chunked `/site` (`HTTP 206`), `_site.json` policy, HTTP `451` moderation, and `POST /v1/query`.

---

## 2. Shared `.env` Template (Never Commit Secrets!)

Generate a fresh `ADMIN_TOKEN`:
```bash
openssl rand -hex 32
```

```env
HOST=0.0.0.0
PORT=3000
CACHE_DIR=/app/cache
MAX_CACHE_SIZE=10GB
SITE_CHUNK_CACHE_BYTES=268435456
IQ_MAX_MEDIA_MIB=100

# Chains: omit IQ_CHAIN for multi-chain (Solana + EVM), or lock single chain:
# IQ_CHAIN=solana
SOLANA_CLUSTER=mainnet-beta
SOLANA_RPC_ENDPOINT=https://api.mainnet-beta.solana.com

# Recommended for production: dedicated revocable Helius key + hedged backup RPC
# HELIUS_API_KEY=<REVOCABLE_KEY>
# SOLANA_BACKUP_RPC_URL=https://solana-rpc.publicnode.com
# RPC_HEDGE_DELAY_MS=800

# Blockzilla 0-RPC historical archive (Solana Foundation free public R2)
BLOCKZILLA_ARCHIVE_URL=https://pub-97348740d6ef467aa2f1b4b62daa98dc.r2.dev/compact-v2/blockzilla-20261004
# Optional: Blockzilla getBlock Worker URL for cold-miss single-tx fallback
# BLOCKZILLA_GETBLOCK_URL=https://your-blockzilla-worker.workers.dev

# Optional: Verified Staged Ingest + Embedded QUIC TPU (Rust v2 single binary)
# IQ_STAGED_CHUNK_DIR=/app/cache/staged
# IQ_TPU_RPC_URL=https://api.mainnet-beta.solana.com
# IQ_TPU_MODE=mainnet
# IQ_TPU_CONFIRM_MAINNET_SEND=1

# Security & moderation (required for /admin/* and /cache/snapshot)
ADMIN_TOKEN=<64_HEX_CHARS>
# SITE_SANDBOX_DOMAIN=sites.yourdomain.com
```

---

## 3. Option A - VPS / Bare Metal Linux (Ubuntu 24.04 + Caddy Auto-HTTPS)

### A1. Install Docker + Caddy (or build native Rust binary)
```bash
sudo apt-get update && sudo apt-get install -y ca-certificates curl ufw
curl -fsSL https://get.docker.com | sudo sh
sudo mkdir -p /opt/iq-gateway/cache
```

### A2. Create `/opt/iq-gateway/docker-compose.yml`
```yaml
services:
  iq-gateway:
    image: ghcr.io/<YOUR_ORG_OR_USER>/iq-gateway-rust:v2
    restart: unless-stopped
    env_file: .env
    ports:
      - "127.0.0.1:3000:3000"
    volumes:
      - /opt/iq-gateway/cache:/app/cache
    healthcheck:
      test: ["CMD-SHELL", "curl -fsS http://127.0.0.1:3000/health >/dev/null || exit 1"]
      interval: 30s
      timeout: 5s
      retries: 3
```

### A3. Caddy Auto-HTTPS Reverse Proxy (`/etc/caddy/Caddyfile`)
```caddy
gateway.yourdomain.com {
  encode zstd gzip
  reverse_proxy 127.0.0.1:3000 {
    flush_interval -1
  }
}
```
Enable firewall (`22`, `80`, `443` only - keep `3000` bound to `127.0.0.1`!):
```bash
sudo ufw allow 22/tcp && sudo ufw allow 80/tcp && sudo ufw allow 443/tcp && sudo ufw --force enable
cd /opt/iq-gateway && sudo docker compose up -d
```

---

## 4. Option B - Akash Network (Critical Manifest v2 + Rollback Rules!)

### B1. Build & Push Classic Docker Manifest v2 Image
> **CRITICAL AKASH GOTCHA:** Standard `docker buildx` OCI indexes cause `404` pulls on many Akash providers. ALWAYS disable provenance/SBOM and OCI media types:

```bash
docker buildx build \
  --platform linux/amd64 \
  --provenance=false \
  --sbom=false \
  --output="type=registry,oci-mediatypes=false" \
  -t ghcr.io/<YOUR_ORG_OR_USER>/iq-gateway-rust:v2-staging \
  .
```
Verify classic Docker Manifest v2 returns HTTP 200 before deploying!

### B2. Akash SDL v2.0 (`deploy.yaml`)
```yaml
version: "2.0"
services:
  gateway:
    image: ghcr.io/<YOUR_ORG_OR_USER>/iq-gateway-rust:v2-staging
    expose:
      - port: 3000
        as: 80
        to:
          - global: true
        accept:
          - staging.yourdomain.com
    env:
      - HOST=0.0.0.0
      - PORT=3000
      - CACHE_DIR=/app/cache
      - MAX_CACHE_SIZE=10GB
      - SITE_CHUNK_CACHE_BYTES=268435456
      - IQ_MAX_MEDIA_MIB=100
      - SOLANA_CLUSTER=mainnet-beta
      - SOLANA_RPC_ENDPOINT=https://api.mainnet-beta.solana.com
      - SOLANA_BACKUP_RPC_URL=https://solana-rpc.publicnode.com
      - RPC_HEDGE_DELAY_MS=800
      - BLOCKZILLA_ARCHIVE_URL=https://pub-97348740d6ef467aa2f1b4b62daa98dc.r2.dev/compact-v2/blockzilla-20261004
      # Add dedicated revocable HELIUS_API_KEY and ADMIN_TOKEN in Akash Console only (never commit!)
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
    dcloud: { profile: gateway, count: 1 }
```

### B3. Akash In-Place Upgrade & Escrow Runway Rules
- **Export live SDL first** from Akash Console (`Deployments -> <DSEQ> -> SDL`) before touching an existing lease.
- Keep `profiles.compute` and `storage` **byte-identical** to preserve `/app/cache`. Change ONLY `image:` and `env:`.
- **Escrow runway formula:** `days_left = (escrow_uact / lease_rate_uact) * 5.9 / 86400`. At `18 uact/block`, budget **~$8/mo (~$48 for 6 months)**.
- **Cloudflare DNS:** Point `CNAME` for `staging.yourdomain.com` to the Akash provider ingress host (Proxied ON), set SSL/TLS to **Full (Strict)** or Akash provider TLS mode, and bypass cache on `/health`, `/table/*/subscribe`, `/tpu/*`.

---

## 5. Option C - Local Dev / Mainnet Read-Only Test

**Rust v2 (with native Blockzilla R2):**
```bash
cargo +1.100.0 run --release --features blockzilla-r2 -- --max-media-mib 100
```
**Bun/TS v2:**
```bash
bun install && bun run dev
```

---

## 6. Cold-Start Cache Hydration (0-RPC Options!)

### Option 1 - Blockzilla 0-RPC R2 Historical Backfill (Rust v2 `--features blockzilla-r2`)
Streams Solana Foundation's free public Compact V2 R2 archive filtered by the IQ Program ID (`9KLLchQVJpGkw4jPuUmnvqESdR7mtNCYr3qS4iQLabs`) with **0 RPC calls**:
```bash
curl -X POST http://127.0.0.1:3000/admin/backfill/blockzilla \
  -H "Authorization: Bearer $ADMIN_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"epoch":1109,"firstBlock":0,"maxBlocks":5000}'
```

### Option 2 - Peer Snapshot Bootstrap
```bash
curl -H "Authorization: Bearer $PEER_SNAPSHOT_TOKEN" \
  https://<peer-gateway>/cache/snapshot | tar -xz -C /app/cache
```

---

## 7. Mandatory Post-Deploy Verification Checklist

Run these against `BASE_URL=https://your-gateway.example`:
```bash
# 1. Health, runtime, RPC pool, Blockzilla, and TPU posture
curl -fsS "$BASE_URL/health" | jq .

# 2. Frontend, self-host wizard, agent skill, and OpenAPI docs
curl -fsS -I "$BASE_URL/" | head -n 5
curl -fsS -I "$BASE_URL/setup" | head -n 5
curl -fsS "$BASE_URL/setup/SKILL.md" | head -n 5
curl -fsS "$BASE_URL/openapi.json" | jq '.openapi, (.paths | keys | length)'

# 3. Security: admin routes MUST reject unauthenticated requests with 401
test "$(curl -s -o /dev/null -w '%{http_code}' "$BASE_URL/admin/block-data")" = "401"

# 4. Structured query stats
curl -fsS "$BASE_URL/v1/query/stats" | jq .
```
