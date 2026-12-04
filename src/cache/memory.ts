// LRU Memory Cache with TTL and optional byte-size cap support

interface CacheEntry<T> {
  value: T;
  expiresAt: number;
  bytes: number;
}

export interface MemoryCacheSnapshotEntry<T> {
  key: string;
  expiresAt: number;
  ttlMs: number;
  value?: T;
}

function estimateBytes(value: unknown): number {
  if (Buffer.isBuffer(value)) return value.length;
  if (value instanceof Uint8Array) return value.byteLength;
  if (typeof value === "string") return Buffer.byteLength(value, "utf8");
  if (value && typeof value === "object") {
    const obj = value as Record<string, unknown>;
    if (typeof obj.json === "string") return Buffer.byteLength(obj.json, "utf8") * 2;
    if (Buffer.isBuffer(obj.bytes)) return obj.bytes.length + 64;
    try {
      return Buffer.byteLength(JSON.stringify(value) ?? "", "utf8");
    } catch {
      return 256;
    }
  }
  return 64;
}

export class MemoryCache<T> {
  private cache = new Map<string, CacheEntry<T>>();
  private maxSize: number;
  private maxBytes?: number;
  private totalBytes = 0;

  constructor(maxSize = 1000, maxBytes?: number) {
    this.maxSize = maxSize;
    this.maxBytes = maxBytes;
  }

  private removeKey(key: string): void {
    const existing = this.cache.get(key);
    if (!existing) return;
    this.totalBytes = Math.max(0, this.totalBytes - existing.bytes);
    this.cache.delete(key);
  }

  get(key: string): T | null {
    const entry = this.cache.get(key);
    if (!entry) return null;

    if (Date.now() > entry.expiresAt) {
      this.removeKey(key);
      return null;
    }

    // Move to end (most recently used)
    this.cache.delete(key);
    this.cache.set(key, entry);
    return entry.value;
  }

  set(key: string, value: T, ttlMs: number): void {
    const bytes = estimateBytes(value);
    if (this.cache.has(key)) {
      this.removeKey(key);
    }

    // If single item exceeds maxBytes cap, skip caching rather than thrashing.
    if (this.maxBytes !== undefined && bytes > this.maxBytes) {
      return;
    }

    // Evict oldest while over entry cap or byte cap.
    while (
      this.cache.size >= this.maxSize ||
      (this.maxBytes !== undefined && this.totalBytes + bytes > this.maxBytes)
    ) {
      const oldest = this.cache.keys().next().value;
      if (!oldest) break;
      this.removeKey(oldest);
    }

    this.cache.set(key, {
      value,
      expiresAt: Date.now() + ttlMs,
      bytes,
    });
    this.totalBytes += bytes;
  }

  has(key: string): boolean {
    return this.get(key) !== null;
  }

  delete(key: string): void {
    this.removeKey(key);
  }

  clear(): void {
    this.cache.clear();
    this.totalBytes = 0;
  }

  size(): number {
    return this.cache.size;
  }

  byteSize(): number {
    return this.totalBytes;
  }

  keys(): string[] {
    return Array.from(this.cache.keys());
  }

  snapshot(includeValues = false): Array<MemoryCacheSnapshotEntry<T>> {
    const now = Date.now();
    const out: Array<MemoryCacheSnapshotEntry<T>> = [];

    for (const [key, entry] of this.cache) {
      if (now > entry.expiresAt) {
        this.removeKey(key);
        continue;
      }
      out.push({
        key,
        expiresAt: entry.expiresAt,
        ttlMs: entry.expiresAt - now,
        ...(includeValues ? { value: entry.value } : {}),
      });
    }

    return out;
  }
}

// Singleton caches (bounded by both entry count and memory byte caps for 512Mi pods)
export const metaCache = new MemoryCache<string>(500, 16 * 1024 * 1024);      // 16 MiB JSON strings
export const imageCache = new MemoryCache<Buffer>(200, 64 * 1024 * 1024);     // 64 MiB image/view buffers
export const userStateCache = new MemoryCache<string>(2000, 16 * 1024 * 1024); // 16 MiB user state JSON

// TTL constants (in milliseconds)
export const TTL = {
  META_MUTABLE: 60 * 1000,              // 1 minute for mutable metadata
  META_IMMUTABLE: 24 * 60 * 60 * 1000,  // 24 hours for immutable
  IMAGE: 24 * 60 * 60 * 1000,           // 24 hours for images
  ROWS: 5 * 60 * 1000,                  // 5 minutes for table rows
  USER_STATE: 2 * 60 * 1000,            // 2 minutes for user state/profiles
} as const;
