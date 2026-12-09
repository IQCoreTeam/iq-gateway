// Prometheus /metrics exposition and Server-Timing HTTP middleware.
// Keeps label cardinality strictly bounded by normalizing dynamic path params.

import type { Context, Next } from "hono";
import { getStats } from "./cache/store";
import { metaCache, imageCache, userStateCache } from "./cache/memory";
import { getSolanaRpcPool } from "./chain/solana/rpc-pool";
import { getRpcMetrics as getEvmRpcMetrics } from "./chain/evm";
import { sseHub } from "./routes/sse-hub";

const START_MS = Date.now();

interface RouteBucket {
  count: number;
  durationMsSum: number;
}

const requestCounts = new Map<string, RouteBucket>();
let totalRequests = 0;

/** Collapse dynamic IDs/addresses into low-cardinality route templates. */
export function normalizeMetricRoute(path: string): string {
  if (path === "/" || path === "/health" || path === "/version" || path === "/metrics" || path === "/openapi.json" || path === "/docs") {
    return path;
  }
  const segs = path.split("/").filter(Boolean);
  if (segs.length === 0) return "/";
  const head = segs[0];
  switch (head) {
    case "data":
    case "meta":
    case "token-meta":
    case "img":
    case "media":
    case "view":
    case "render":
    case "site":
    case "skill":
    case "collection":
    case "sns":
    case "ens":
    case "dedup":
      return `/${head}/:id`;
    case "tpu":
      return segs.length >= 2 ? `/tpu/${segs[1]}` : "/tpu";
    case "table":
      return segs.length >= 3 ? `/table/:id/${segs[segs.length - 1]}` : "/table/:id";
    case "user":
      return segs.length >= 3 ? `/user/:id/${segs[2]}` : "/user/:id";
    case "gate":
      return "/gate/:check";
    case "cache":
      return segs.length >= 2 ? `/cache/${segs[1]}` : "/cache";
    case "admin":
      return segs.length >= 2 ? `/admin/${segs[1]}` : "/admin";
    case "search":
    case "dbroots":
      return `/${head}`;
    default:
      return "/other";
  }
}

export function recordHttpMetric(method: string, path: string, status: number, durationMs: number): void {
  totalRequests++;
  const route = normalizeMetricRoute(path);
  const statusClass = `${Math.floor(status / 100)}xx`;
  const key = `${method}|${route}|${statusClass}`;
  const bucket = requestCounts.get(key);
  if (bucket) {
    bucket.count++;
    bucket.durationMsSum += durationMs;
  } else if (requestCounts.size < 500) {
    requestCounts.set(key, { count: 1, durationMsSum: durationMs });
  }
}

/** Hono middleware adding Server-Timing header and recording Prometheus counters. */
export async function observabilityMiddleware(c: Context, next: Next): Promise<void | Response> {
  const t0 = performance.now();
  await next();
  const durMs = Math.max(0, performance.now() - t0);
  const durStr = durMs.toFixed(2);

  if (c.res) {
    const existing = c.res.headers.get("Server-Timing");
    const timing = `total;dur=${durStr}`;
    c.res.headers.set("Server-Timing", existing ? `${existing}, ${timing}` : timing);
    recordHttpMetric(c.req.method, c.req.path, c.res.status, durMs);
  }
}

function escapeLabel(val: string): string {
  return val.replace(/\\/g, "\\\\").replace(/"/g, '\\"').replace(/\n/g, "\\n");
}

export async function renderPrometheusMetrics(): Promise<string> {
  const lines: string[] = [];
  const uptimeSec = Math.floor((Date.now() - START_MS) / 1000);
  const disk = await getStats().catch(() => ({ entryCount: 0, totalSize: 0, maxSize: 0, usagePercent: 0 }));
  const solPool = getSolanaRpcPool().getMetrics();
  const evmRpc = getEvmRpcMetrics();
  const sse = sseHub.stats();

  lines.push("# HELP iq_gateway_uptime_seconds Process uptime in seconds");
  lines.push("# TYPE iq_gateway_uptime_seconds gauge");
  lines.push(`iq_gateway_uptime_seconds ${uptimeSec}`);

  lines.push("# HELP iq_gateway_http_requests_total Total HTTP requests handled");
  lines.push("# TYPE iq_gateway_http_requests_total counter");
  lines.push(`iq_gateway_http_requests_total{scope="all"} ${totalRequests}`);
  for (const [key, b] of requestCounts) {
    const [method, route, statusClass] = key.split("|");
    lines.push(
      `iq_gateway_http_requests_by_route_total{method="${escapeLabel(method)}",route="${escapeLabel(route)}",status="${escapeLabel(statusClass)}"} ${b.count}`,
    );
  }

  lines.push("# HELP iq_gateway_http_request_duration_ms_sum Cumulative HTTP request duration in milliseconds");
  lines.push("# TYPE iq_gateway_http_request_duration_ms_sum counter");
  for (const [key, b] of requestCounts) {
    const [method, route, statusClass] = key.split("|");
    lines.push(
      `iq_gateway_http_request_duration_ms_sum{method="${escapeLabel(method)}",route="${escapeLabel(route)}",status="${escapeLabel(statusClass)}"} ${b.durationMsSum.toFixed(2)}`,
    );
  }

  lines.push("# HELP iq_gateway_cache_entries Number of cached entries");
  lines.push("# TYPE iq_gateway_cache_entries gauge");
  lines.push(`iq_gateway_cache_entries{tier="memory",cache="meta"} ${metaCache.size()}`);
  lines.push(`iq_gateway_cache_entries{tier="memory",cache="images"} ${imageCache.size()}`);
  lines.push(`iq_gateway_cache_entries{tier="memory",cache="userState"} ${userStateCache.size()}`);
  lines.push(`iq_gateway_cache_entries{tier="disk",cache="sqlite"} ${disk.entryCount}`);

  lines.push("# HELP iq_gateway_cache_disk_bytes Total bytes stored in disk cache");
  lines.push("# TYPE iq_gateway_cache_disk_bytes gauge");
  lines.push(`iq_gateway_cache_disk_bytes ${disk.totalSize}`);

  lines.push("# HELP iq_gateway_rpc_calls_total Total upstream RPC calls");
  lines.push("# TYPE iq_gateway_rpc_calls_total counter");
  lines.push(`iq_gateway_rpc_calls_total{chain="solana"} ${solPool.totalCalls}`);
  lines.push(`iq_gateway_rpc_calls_total{chain="evm"} ${evmRpc.totalCalls}`);

  lines.push("# HELP iq_gateway_rpc_rate_limited_total Upstream RPC 429 rate-limit hits");
  lines.push("# TYPE iq_gateway_rpc_rate_limited_total counter");
  lines.push(`iq_gateway_rpc_rate_limited_total{chain="solana"} ${solPool.rateLimited}`);
  lines.push(`iq_gateway_rpc_rate_limited_total{chain="evm"} ${evmRpc.errors}`);

  lines.push("# HELP iq_gateway_rpc_queue_depth Current queued RPC operations");
  lines.push("# TYPE iq_gateway_rpc_queue_depth gauge");
  lines.push(`iq_gateway_rpc_queue_depth{priority="interactive"} ${solPool.queue.pending.interactive}`);
  lines.push(`iq_gateway_rpc_queue_depth{priority="background"} ${solPool.queue.pending.background}`);

  lines.push("# HELP iq_gateway_sse_connections Active SSE subscriber streams");
  lines.push("# TYPE iq_gateway_sse_connections gauge");
  lines.push(`iq_gateway_sse_connections ${sse.totalConnections}`);

  return lines.join("\n") + "\n";
}
