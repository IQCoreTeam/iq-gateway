import { Hono } from "hono";
import { readStreamWithLimit } from "../utils";

export const MAX_TPU_BLAST_BODY_BYTES = 4 * 1024 * 1024; // 4 MiB
const MAX_TPU_RESPONSE_BYTES = 1 * 1024 * 1024; // 1 MiB safety cap on upstream JSON
const TPU_RELAY_TIMEOUT_MS = 15_000;
const TPU_HEALTH_TIMEOUT_MS = 5_000;

const ALLOWED_BLAST_CONTENT_TYPES = new Set([
  "application/octet-stream",
  "application/json",
]);

const CORS_HEADERS: Record<string, string> = {
  "Access-Control-Allow-Origin": "*",
  "Access-Control-Allow-Methods": "GET, POST, OPTIONS",
  "Access-Control-Allow-Headers": "Content-Type, Authorization, X-Requested-With",
  "Access-Control-Max-Age": "86400",
};

const JSON_RESPONSE_HEADERS: Record<string, string> = {
  ...CORS_HEADERS,
  "Content-Type": "application/json; charset=utf-8",
  "Cache-Control": "no-store",
  "X-Content-Type-Options": "nosniff",
};

/** Strictly validate an operator-supplied TPU relay base URL (zero SSRF).
 *  Allows only http:/https: origins with no credentials, query, fragment,
 *  control characters, or path traversal segments. */
export function parseTpuRelayUrl(raw: string | undefined | null): string | null {
  if (typeof raw !== "string") return null;
  const trimmed = raw.trim();
  if (!trimmed || /[\u0000-\u001f\u007f\\]/.test(trimmed)) return null;

  const schemeIdx = trimmed.indexOf("://");
  if (schemeIdx !== -1) {
    const pathStart = trimmed.indexOf("/", schemeIdx + 3);
    if (pathStart !== -1 && /(?:^|\/)\.\.(?:\/|$)|%2e|%2f|%5c/i.test(trimmed.slice(pathStart))) {
      return null;
    }
  }

  let parsed: URL;
  try {
    parsed = new URL(trimmed);
  } catch {
    return null;
  }

  if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return null;
  if (!parsed.hostname || parsed.username !== "" || parsed.password !== "") return null;
  if (parsed.search !== "" || parsed.hash !== "") return null;

  const cleanPath = parsed.pathname.replace(/\/+$/, "");
  if (/(?:^|\/)\.\.(?:\/|$)|%2e|%2f|%5c/i.test(cleanPath)) return null;

  return `${parsed.origin}${cleanPath}`;
}

function getTpuRelayUrl(): string | null {
  return parseTpuRelayUrl(process.env.IQ_TPU_RELAY_URL);
}

export function isTpuRelayConfigured(): boolean {
  return getTpuRelayUrl() !== null;
}

function jsonResponse(payload: unknown, status: number): Response {
  return new Response(JSON.stringify(payload), { status, headers: JSON_RESPONSE_HEADERS });
}

function normalizeBlastContentType(raw: string | undefined | null): string | null {
  if (!raw) return null;
  const base = raw.split(";")[0]?.trim().toLowerCase() ?? "";
  return ALLOWED_BLAST_CONTENT_TYPES.has(base) ? base : null;
}

function isAbortError(err: unknown): boolean {
  if (!err || typeof err !== "object") return false;
  const name = (err as { name?: unknown }).name;
  return name === "AbortError" || name === "TimeoutError";
}

async function forwardUpstreamJson(
  upstream: Response,
  errorEnvelope: (error: string) => Record<string, unknown>,
): Promise<Response> {
  if (upstream.status >= 300 && upstream.status < 400) {
    return jsonResponse(errorEnvelope("TPU relay returned unexpected redirect"), 502);
  }
  if (upstream.status < 200 || upstream.status === 204 || upstream.status === 205 || upstream.status >= 600) {
    return jsonResponse(errorEnvelope("TPU relay returned unexpected status"), 502);
  }

  const bodyBytes = await readStreamWithLimit(upstream.body, MAX_TPU_RESPONSE_BYTES);
  if (bodyBytes === null) {
    return jsonResponse(errorEnvelope("TPU relay response too large"), 502);
  }

  const rawText = new TextDecoder("utf-8", { fatal: false }).decode(bodyBytes);
  try {
    JSON.parse(rawText);
  } catch {
    return jsonResponse(errorEnvelope("TPU relay returned invalid JSON"), 502);
  }

  return new Response(rawText, { status: upstream.status, headers: JSON_RESPONSE_HEADERS });
}

export function createTpuRouter(options?: {
  timeoutMs?: number;
  healthTimeoutMs?: number;
  maxBodyBytes?: number;
  fetchFn?: typeof fetch;
  getRelayUrl?: () => string | null;
}): Hono {
  const timeoutMs = options?.timeoutMs ?? TPU_RELAY_TIMEOUT_MS;
  const healthTimeoutMs = options?.healthTimeoutMs ?? TPU_HEALTH_TIMEOUT_MS;
  const maxBodyBytes = options?.maxBodyBytes ?? MAX_TPU_BLAST_BODY_BYTES;
  const fetchFn = options?.fetchFn ?? fetch;
  const resolveRelayUrl = options?.getRelayUrl ?? getTpuRelayUrl;

  const router = new Hono();

  router.options("/blast", () => new Response(null, { status: 204, headers: CORS_HEADERS }));
  router.options("/health", () => new Response(null, { status: 204, headers: CORS_HEADERS }));

  router.get("/health", async () => {
    const relayBase = resolveRelayUrl();
    if (!relayBase) {
      return jsonResponse({ ok: false, configured: false }, 200);
    }

    const controller = new AbortController();
    const timer = setTimeout(() => controller.abort(), healthTimeoutMs);
    try {
      const upstream = await fetchFn(`${relayBase}/health`, {
        method: "GET",
        redirect: "manual",
        signal: controller.signal,
      });
      return await forwardUpstreamJson(upstream, (error) => ({ ok: false, configured: true, error }));
    } catch (err) {
      return jsonResponse(
        {
          ok: false,
          configured: true,
          error: isAbortError(err) ? "TPU relay health check timed out" : "TPU relay unreachable",
        },
        isAbortError(err) ? 504 : 502,
      );
    } finally {
      clearTimeout(timer);
    }
  });

  router.post("/blast", async (c) => {
    const relayBase = resolveRelayUrl();
    if (!relayBase) {
      return jsonResponse({ error: "TPU relay not configured" }, 501);
    }

    const contentType = normalizeBlastContentType(c.req.header("content-type"));
    if (!contentType) {
      return jsonResponse(
        { error: "Unsupported Content-Type: expected application/octet-stream or application/json" },
        415,
      );
    }

    const contentLengthHeader = c.req.header("content-length");
    if (contentLengthHeader !== undefined) {
      const trimmedLen = contentLengthHeader.trim();
      if (!/^\d+$/.test(trimmedLen)) {
        return jsonResponse({ error: "Invalid Content-Length header" }, 400);
      }
      if (Number(trimmedLen) > maxBodyBytes) {
        return jsonResponse({ error: "Request body exceeds 4 MiB limit" }, 413);
      }
    }

    const bodyBytes = await readStreamWithLimit(c.req.raw.body, maxBodyBytes);
    if (bodyBytes === null) {
      return jsonResponse({ error: "Request body exceeds 4 MiB limit" }, 413);
    }

    const controller = new AbortController();
    const timer = setTimeout(() => controller.abort(), timeoutMs);
    try {
      const upstream = await fetchFn(`${relayBase}/tpu/blast`, {
        method: "POST",
        headers: { "content-type": contentType },
        body: Buffer.from(bodyBytes),
        redirect: "manual",
        signal: controller.signal,
      });
      return await forwardUpstreamJson(upstream, (error) => ({ error }));
    } catch (err) {
      return jsonResponse(
        { error: isAbortError(err) ? "TPU relay request timed out" : "TPU relay unreachable" },
        isAbortError(err) ? 504 : 502,
      );
    } finally {
      clearTimeout(timer);
    }
  });

  return router;
}

export const tpuRouter = createTpuRouter();
