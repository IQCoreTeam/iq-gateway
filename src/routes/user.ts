import { Hono } from "hono";
import { MemoryCache, userStateCache, TTL, getDiskCache, setDiskCache, deleteDiskCache, deduped } from "../cache";
import { resolveAdapter, type AdapterEnv } from "../chain/adapter";

export const userRouter = new Hono<AdapterEnv>();

const assetsCache = new MemoryCache<string>(200, 16 * 1024 * 1024);
const sessionsCache = new MemoryCache<string>(200, 8 * 1024 * 1024);
const connectionsCache = new MemoryCache<string>(200, 8 * 1024 * 1024);

const ASSETS_TTL = 2 * 60 * 1000;
const SESSIONS_TTL = 5 * 60 * 1000;
const CONNECTIONS_TTL = 60 * 1000;

const inflight = new Map<string, Promise<string>>();
const trackedAssetDiskKeys = new Map<string, Set<string>>();

/** Invalidate cached user asset lists across BOTH L1 memory and L2 disk. */
export function invalidateUserAssets(addressOrPubkey: string, network?: string): void {
  const isEvm = addressOrPubkey.startsWith("0x");
  const norm = isEvm ? addressOrPubkey.toLowerCase() : addressOrPubkey;
  const nets = network
    ? [network]
    : isEvm
      ? ["sepolia", "monad", "monadTestnet", "robinhood"]
      : ["solana"];

  for (const key of assetsCache.keys()) {
    if (key.includes(`assets:${norm}:`)) {
      assetsCache.delete(key);
    }
  }

  for (const net of nets) {
    const tk = `${net}:${norm}`;
    const tracked = trackedAssetDiskKeys.get(tk);
    const toDelete = new Set<string>(tracked ?? []);
    for (const limit of [20, 50, 100]) {
      toDelete.add(`assets:${norm}:${limit}:`);
    }
    trackedAssetDiskKeys.delete(tk);
    for (const dk of toDelete) {
      deleteDiskCache("user", dk, net).catch(() => {});
    }
  }
}

userRouter.get("/:id/assets", async (c) => {
  const id = c.req.param("id");
  const { chain, network } = resolveAdapter(c);
  if (chain.kind === "evm" && !chain.validateAddress(id)) {
    return c.json({ error: "invalid address" }, 400);
  }
  const norm = chain.kind === "evm" ? id.toLowerCase() : id;
  const limit = Math.min(Number(c.req.query("limit")) || 20, 100);
  const before = c.req.query("before");
  const diskKey = `assets:${norm}:${limit}:${before || ""}`;
  const memKey = chain.kind === "solana" ? diskKey : `${network}:${diskKey}`;

  const tk = `${network}:${norm}`;
  let tracked = trackedAssetDiskKeys.get(tk);
  if (!tracked) { tracked = new Set(); trackedAssetDiskKeys.set(tk, tracked); }
  tracked.add(diskKey);

  const mem = assetsCache.get(memKey);
  if (mem) return c.json(JSON.parse(mem));

  const disk = await getDiskCache("user", diskKey, network);
  if (disk) {
    const json = disk.toString("utf8");
    assetsCache.set(memKey, json, ASSETS_TTL);
    return c.json(JSON.parse(json));
  }

  try {
    const json = await deduped(inflight, memKey, async () => {
      const assets = await chain.listUserAssets(id, limit, before || undefined);
      return JSON.stringify(assets);
    });
    assetsCache.set(memKey, json, ASSETS_TTL);
    setDiskCache("user", diskKey, json, network).catch(() => {});
    return c.json(JSON.parse(json));
  } catch (e) {
    console.error("[/user/assets] failed:", e instanceof Error ? e.message : e);
    return c.json({ error: "failed to fetch assets" }, 500);
  }
});

userRouter.get("/:id/sessions", async (c) => {
  const id = c.req.param("id");
  const { chain, network } = resolveAdapter(c);
  if (chain.kind === "evm") {
    if (!chain.validateAddress(id)) return c.json({ error: "invalid address" }, 400);
    return c.json({ sessions: [], note: "sessions not applicable on EVM chains" });
  }

  const cacheKey = `sessions:${id}`;
  const mem = sessionsCache.get(cacheKey);
  if (mem) return c.json(JSON.parse(mem));

  const disk = await getDiskCache("user", cacheKey, network);
  if (disk) {
    const json = disk.toString("utf8");
    sessionsCache.set(cacheKey, json, SESSIONS_TTL);
    return c.json(JSON.parse(json));
  }

  try {
    const json = await deduped(inflight, cacheKey, async () => {
      const sessions = await chain.listUserSessions(id);
      return JSON.stringify({ sessions });
    });
    sessionsCache.set(cacheKey, json, SESSIONS_TTL);
    setDiskCache("user", cacheKey, json, network).catch(() => {});
    return c.json(JSON.parse(json));
  } catch {
    return c.json({ error: "failed to fetch sessions" }, 500);
  }
});

userRouter.get("/:id/profile", async (c) => {
  const id = c.req.param("id");
  const { chain, network } = resolveAdapter(c);
  if (chain.kind === "evm" && !chain.validateAddress(id)) {
    return c.json({ error: "invalid address" }, 400);
  }
  const norm = chain.kind === "evm" ? id.toLowerCase() : id;
  const diskKey = `profile:${norm}`;
  const memKey = chain.kind === "solana" ? diskKey : `${network}:${diskKey}`;

  const mem = userStateCache.get(memKey);
  if (mem) return c.json(JSON.parse(mem));

  const disk = await getDiskCache("user", diskKey, network);
  if (disk) {
    const json = disk.toString("utf8");
    userStateCache.set(memKey, json, TTL.USER_STATE);
    return c.json(JSON.parse(json));
  }

  try {
    const json = await deduped(inflight, memKey, async () => {
      const state: any = await chain.readUserState(id);
      if (chain.kind === "evm") {
        if (!state?.metadata) return JSON.stringify({ address: id });
        try { return JSON.stringify({ address: id, ...JSON.parse(state.metadata) }); }
        catch { return JSON.stringify({ address: id, metadata: state.metadata }); }
      }
      if (!state?.profileData) return JSON.stringify({ pubkey: id });
      try { return JSON.stringify({ pubkey: id, ...JSON.parse(state.profileData) }); }
      catch { return JSON.stringify({ pubkey: id }); }
    });
    userStateCache.set(memKey, json, TTL.USER_STATE);
    setDiskCache("user", diskKey, json, network).catch(() => {});
    return c.json(JSON.parse(json));
  } catch {
    return c.json(chain.kind === "evm" ? { address: id } : { pubkey: id }, 200);
  }
});

userRouter.get("/:id/state", async (c) => {
  const id = c.req.param("id");
  const { chain, network } = resolveAdapter(c);
  if (chain.kind === "evm" && !chain.validateAddress(id)) {
    return c.json({ error: "invalid address" }, 400);
  }
  const norm = chain.kind === "evm" ? id.toLowerCase() : id;
  const diskKey = chain.kind === "solana" ? id : `user:${norm}`;
  const memKey = chain.kind === "solana" ? `user:${id}` : `${network}:${diskKey}`;

  const mem = userStateCache.get(memKey);
  if (mem) return c.json(JSON.parse(mem));

  const disk = await getDiskCache("user", diskKey, network);
  if (disk) {
    const json = disk.toString("utf8");
    userStateCache.set(memKey, json, TTL.USER_STATE);
    return c.json(JSON.parse(json));
  }

  try {
    const json = await deduped(inflight, memKey, async () => {
      const state = await chain.readUserState(id);
      return JSON.stringify(state, (_k, v) => (typeof v === "bigint" ? v.toString() : v));
    });
    userStateCache.set(memKey, json, TTL.USER_STATE);
    setDiskCache("user", diskKey, json, network).catch(() => {});
    return c.json(JSON.parse(json));
  } catch {
    return c.json({ error: "failed to fetch state" }, 500);
  }
});

userRouter.get("/:id/posts", async (c) => {
  const id = c.req.param("id");
  const { chain } = resolveAdapter(c);
  if (chain.kind === "evm" && !chain.validateAddress(id)) {
    return c.json({ error: "invalid address" }, 400);
  }
  const limit = Math.min(Number(c.req.query("limit")) || 100, 500);
  const sigs = await chain.getSignerSigs(id, limit);
  if (chain.kind === "evm") {
    return c.json({ address: id, txHashes: sigs, count: sigs.length, note: "opportunistic index" });
  }
  return c.json({ pubkey: id, signatures: sigs, count: sigs.length, note: "opportunistic index" });
});

userRouter.get("/:id/connections", async (c) => {
  const id = c.req.param("id");
  const { chain, network } = resolveAdapter(c);
  if (chain.kind === "evm" && !chain.validateAddress(id)) {
    return c.json({ error: "invalid address" }, 400);
  }
  const norm = chain.kind === "evm" ? id.toLowerCase() : id;
  const diskKey = `connections:${norm}`;
  const memKey = chain.kind === "solana" ? diskKey : `${network}:${diskKey}`;

  const mem = connectionsCache.get(memKey);
  if (mem) return c.json(JSON.parse(mem));

  const disk = await getDiskCache("user", diskKey, network);
  if (disk) {
    const json = disk.toString("utf8");
    connectionsCache.set(memKey, json, CONNECTIONS_TTL);
    return c.json(JSON.parse(json));
  }

  try {
    const json = await deduped(inflight, memKey, async () => {
      const connections = await chain.fetchUserConnections(id);
      return JSON.stringify(connections);
    });
    connectionsCache.set(memKey, json, CONNECTIONS_TTL);
    setDiskCache("user", diskKey, json, network).catch(() => {});
    return c.json(JSON.parse(json));
  } catch {
    return c.json({ error: "failed to fetch connections" }, 500);
  }
});
