import { Hono } from "hono";
import { listUserAssets, listUserSessions, readUserState, fetchUserConnections, getSignerSigs } from "../chain/solana";
import { MemoryCache, userStateCache, TTL, getDiskCache, setDiskCache, deleteDiskCache, deduped } from "../cache";

export const userRouter = new Hono();

// ─── Caches ──────────────────────────────────────────────────────────────────

const assetsCache = new MemoryCache<string>(200);
const sessionsCache = new MemoryCache<string>(200);

const ASSETS_TTL = 2 * 60 * 1000;   // 2 min — inventory changes on new uploads
const SESSIONS_TTL = 5 * 60 * 1000; // 5 min — sessions rarely change

const inflight = new Map<string, Promise<string>>();

const trackedAssetDiskKeys = new Map<string, Set<string>>();

// Called by /table/:pda/notify so a freshly-written row appears in the
// owner's assets list immediately across BOTH L1 memory and L2 disk cache.
export function invalidateUserAssets(pubkey: string) {
  const diskKeys = new Set<string>(trackedAssetDiskKeys.get(pubkey) ?? []);
  for (const key of assetsCache.keys()) {
    if (key.startsWith(`assets:${pubkey}:`)) {
      assetsCache.delete(key);
      diskKeys.add(key);
    }
  }
  // Also cover standard default head-page keys even after a cold restart.
  for (const limit of [20, 50, 100]) {
    diskKeys.add(`assets:${pubkey}:${limit}:`);
  }
  trackedAssetDiskKeys.delete(pubkey);
  for (const dk of diskKeys) {
    deleteDiskCache("user", dk).catch(() => {});
  }
}

// ─── GET /user/:pubkey/assets ────────────────────────────────────────────────

userRouter.get("/:pubkey/assets", async (c) => {
  const pubkey = c.req.param("pubkey");
  const limit = Math.min(Number(c.req.query("limit")) || 20, 100);
  const before = c.req.query("before");
  const cacheKey = `assets:${pubkey}:${limit}:${before || ""}`;
  let tracked = trackedAssetDiskKeys.get(pubkey);
  if (!tracked) { tracked = new Set(); trackedAssetDiskKeys.set(pubkey, tracked); }
  tracked.add(cacheKey);

  // Memory cache
  const mem = assetsCache.get(cacheKey);
  if (mem) return c.json(JSON.parse(mem));

  // Disk cache
  const disk = await getDiskCache("user", cacheKey);
  if (disk) {
    const json = disk.toString("utf8");
    assetsCache.set(cacheKey, json, ASSETS_TTL);
    return c.json(JSON.parse(json));
  }

  // Fetch from chain (deduplicated)
  try {
    const json = await deduped(inflight, cacheKey, async () => {
      const assets = await listUserAssets(pubkey, limit, before || undefined);
      return JSON.stringify(assets);
    });
    assetsCache.set(cacheKey, json, ASSETS_TTL);
    setDiskCache("user", cacheKey, json).catch(() => {});
    return c.json(JSON.parse(json));
  } catch {
    return c.json({ error: "failed to fetch assets" }, 500);
  }
});

// ─── GET /user/:pubkey/sessions ──────────────────────────────────────────────

userRouter.get("/:pubkey/sessions", async (c) => {
  const pubkey = c.req.param("pubkey");
  const cacheKey = `sessions:${pubkey}`;

  // Memory cache
  const mem = sessionsCache.get(cacheKey);
  if (mem) return c.json(JSON.parse(mem));

  // Disk cache
  const disk = await getDiskCache("user", cacheKey);
  if (disk) {
    const json = disk.toString("utf8");
    sessionsCache.set(cacheKey, json, SESSIONS_TTL);
    return c.json(JSON.parse(json));
  }

  // Fetch from chain (deduplicated)
  try {
    const json = await deduped(inflight, cacheKey, async () => {
      const sessions = await listUserSessions(pubkey);
      return JSON.stringify({ sessions });
    });
    sessionsCache.set(cacheKey, json, SESSIONS_TTL);
    setDiskCache("user", cacheKey, json).catch(() => {});
    return c.json(JSON.parse(json));
  } catch {
    return c.json({ error: "failed to fetch sessions" }, 500);
  }
});

// ─── GET /user/:pubkey/profile ────────────────────────────────────────────────
// Convenience route: returns parsed profile JSON (name, bio, encryptionPubKey, etc)

userRouter.get("/:pubkey/profile", async (c) => {
  const pubkey = c.req.param("pubkey");
  const cacheKey = `profile:${pubkey}`;

  const mem = userStateCache.get(cacheKey);
  if (mem) return c.json(JSON.parse(mem));

  const disk = await getDiskCache("user", cacheKey);
  if (disk) {
    const json = disk.toString("utf8");
    userStateCache.set(cacheKey, json, TTL.USER_STATE);
    return c.json(JSON.parse(json));
  }

  try {
    const json = await deduped(inflight, cacheKey, async () => {
      const state = await readUserState(pubkey);
      if (!state?.profileData) return JSON.stringify({ pubkey });
      try {
        const profile = JSON.parse(state.profileData);
        return JSON.stringify({ pubkey, ...profile });
      } catch {
        return JSON.stringify({ pubkey });
      }
    });
    userStateCache.set(cacheKey, json, TTL.USER_STATE);
    setDiskCache("user", cacheKey, json).catch(() => {});
    return c.json(JSON.parse(json));
  } catch {
    // Return 200 with just pubkey — frontend treats this as "no profile yet" (not an error)
    return c.json({ pubkey }, 200);
  }
});

// ─── GET /user/:pubkey/state ─────────────────────────────────────────────────

userRouter.get("/:pubkey/state", async (c) => {
  const pubkey = c.req.param("pubkey");
  const cacheKey = `user:${pubkey}`;

  // Memory cache
  const mem = userStateCache.get(cacheKey);
  if (mem) return c.json(JSON.parse(mem));

  // Disk cache
  const disk = await getDiskCache("user", pubkey);
  if (disk) {
    const json = disk.toString("utf8");
    userStateCache.set(cacheKey, json, TTL.USER_STATE);
    return c.json(JSON.parse(json));
  }

  // Fetch from chain (deduplicated)
  try {
    const json = await deduped(inflight, cacheKey, async () => {
      const state = await readUserState(pubkey);
      return JSON.stringify(state, (_k, v) => typeof v === "bigint" ? v.toString() : v);
    });
    userStateCache.set(cacheKey, json, TTL.USER_STATE);
    setDiskCache("user", pubkey, json).catch(() => {});
    return c.json(JSON.parse(json));
  } catch {
    return c.json({ error: "failed to fetch state" }, 500);
  }
});

// ─── GET /user/:pubkey/posts ────────────────────────────────────────────────
// Opportunistic reverse index: signer → [txSignature, ...] populated as the
// gateway decodes rows (see chain/signer-index.ts). Does not back-scan the
// chain, so this returns what we've observed since index creation. Clients
// should treat the result as "known so far" and not "all posts ever".

userRouter.get("/:pubkey/posts", async (c) => {
  const pubkey = c.req.param("pubkey");
  const limit = Math.min(Number(c.req.query("limit")) || 100, 500);
  const sigs = await getSignerSigs(pubkey, limit);
  return c.json({ pubkey, signatures: sigs, count: sigs.length, note: "opportunistic index" });
});

// ─── GET /user/:pubkey/connections ──────────────────────────────────────────

const connectionsCache = new MemoryCache<string>(200);
const CONNECTIONS_TTL = 60 * 1000; // 1 min — connections change on friend requests

userRouter.get("/:pubkey/connections", async (c) => {
  const pubkey = c.req.param("pubkey");
  const cacheKey = `connections:${pubkey}`;

  const mem = connectionsCache.get(cacheKey);
  if (mem) return c.json(JSON.parse(mem));

  const disk = await getDiskCache("user", cacheKey);
  if (disk) {
    const json = disk.toString("utf8");
    connectionsCache.set(cacheKey, json, CONNECTIONS_TTL);
    return c.json(JSON.parse(json));
  }

  try {
    const json = await deduped(inflight, cacheKey, async () => {
      const connections = await fetchUserConnections(pubkey);
      return JSON.stringify(connections);
    });
    connectionsCache.set(cacheKey, json, CONNECTIONS_TTL);
    setDiskCache("user", cacheKey, json).catch(() => {});
    return c.json(JSON.parse(json));
  } catch {
    return c.json({ error: "failed to fetch connections" }, 500);
  }
});
