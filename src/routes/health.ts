// Unified /health and /version routes for Solana, EVM, and multi-chain modes.

import { Hono } from "hono";
import pkg from "../../package.json" with { type: "json" };
import { metaCache, imageCache, userStateCache } from "../cache/memory";
import { snsCache, snsInflight } from "../chain/solana/sns";
import { ensCache, ensInflight } from "../chain/evm/ens";
import { getStats } from "../cache/store";
import { getDedupStats } from "../cache/dedup-index";
import { getMaxMediaMib } from "../cache/media-disk";
import { getRpcMetrics as getSolRpcMetrics, getStagedIngestStats } from "../chain/solana";
import { getSolanaRpcPool } from "../chain/solana/rpc-pool";
import { getRpcMetrics as getEvmRpcMetrics, NETWORK as EVM_DEFAULT_NETWORK } from "../chain/evm";
import { getPrewarmStats } from "./media";
import { isTpuRelayConfigured } from "./tpu";
import { verifiedObjectDiskCache } from "../cache/verified-objects";
import { getBlockzillaStats } from "../chain/solana/blockzilla-getblock";
import { getQueryIndexStats } from "../cache/ref-index";
import { rowsCache, indexCache, sliceCache, inflight } from "./table";
import {
  rowsCache as evmRowsCache,
  indexCache as evmIndexCache,
  sliceCache as evmSliceCache,
  inflight as evmInflight,
} from "./evm/table";
import { sseHub } from "./sse-hub";
import type { AdapterEnv } from "../chain/adapter";

export const healthRouter = new Hono<AdapterEnv>();

const VERSION = process.env.VERSION || pkg.version;
const START_TIME = Date.now();

function formatBytes(bytes: number): string {
  if (bytes === 0) return "0 B";
  const k = 1024;
  const sizes = ["B", "KB", "MB", "GB", "TB"];
  const i = Math.floor(Math.log(bytes) / Math.log(k));
  return parseFloat((bytes / Math.pow(k, i)).toFixed(2)) + " " + sizes[i];
}

healthRouter.get("/health", async (c) => {
  const [diskStats, dedupStats, queryIndex] = await Promise.all([
    getStats(),
    getDedupStats().catch(() => ({ entries: 0, totalBytes: 0 })),
    getQueryIndexStats().catch(() => ({ totalItems: 0, sigSlotsCount: 0, distinctWriters: 0, distinctTables: 0 })),
  ]);
  const chain = c.get("chain");
  const isEvm = chain?.kind === "evm";

  const base = {
    status: "ok",
    ...(isEvm ? { network: c.get("network") || EVM_DEFAULT_NETWORK } : {}),
    uptime: Math.floor((Date.now() - START_TIME) / 1000),
    rpc: isEvm ? getEvmRpcMetrics() : getSolRpcMetrics(),
    rpcPool: isEvm ? undefined : getSolanaRpcPool().getMetrics(),
    stagedIngest: isEvm ? undefined : getStagedIngestStats(),
    tpuRelay: isEvm ? undefined : { configured: isTpuRelayConfigured() },
    chunkedSite: isEvm ? undefined : verifiedObjectDiskCache.stats(),
    blockzilla: isEvm ? undefined : { getBlock: getBlockzillaStats(), queryIndex },
    media: { maxMediaMib: getMaxMediaMib(), prewarm: getPrewarmStats() },
    dedup: dedupStats,
    sse: sseHub.stats(),
    cache: {
      memory: {
        meta: metaCache.size(),
        images: imageCache.size(),
        userState: userStateCache.size(),
        tableRows: isEvm ? evmRowsCache.size() : rowsCache.size(),
        tableIndex: isEvm ? evmIndexCache.size() : indexCache.size(),
        tableSlice: isEvm ? evmSliceCache.size() : sliceCache.size(),
        inflightReads: isEvm ? evmInflight.size : inflight.size,
        ...(isEvm
          ? { ens: ensCache.size(), ensInflight: ensInflight.size }
          : { sns: snsCache.size(), snsInflight: snsInflight.size }),
      },
      disk: {
        entries: diskStats.entryCount,
        size: formatBytes(diskStats.totalSize),
        maxSize: formatBytes(diskStats.maxSize),
        usagePercent: Math.round(diskStats.usagePercent * 10) / 10,
      },
    },
  };

  return c.json(base);
});

healthRouter.get("/version", (c) => {
  return c.json({ version: VERSION });
});
