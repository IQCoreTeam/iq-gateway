import { createHash } from "node:crypto";
import { deduped } from "./cache/dedup";
import { MemoryCache, TTL } from "./cache/memory";
import type { VerifiedObjectDiskCache } from "./cache/verified-objects";
import { decodeCodeInObject, MAX_CODE_IN_OBJECT_BYTES } from "./chain/solana/code-in-object";
import { isValidSolanaSignature } from "./utils";

const FANOUT = 128;
const decoder = new TextDecoder("utf-8", { fatal: true });

export interface ChunkObjectRef {
  id: string;
  sha256: string;
}

export interface ChunkedSiteFile {
  version: 1;
  bytes: number;
  chunkBytes: number;
  index: ChunkObjectRef;
}

export class SiteChunkError extends Error {
  constructor(readonly status: 404 | 416 | 422 | 451 | 502 | 503, message: string) {
    super(message);
  }
}

function asRecord(input: unknown): Record<string, unknown> | undefined {
  return input !== null && typeof input === "object" && !Array.isArray(input)
    ? (input as Record<string, unknown>)
    : undefined;
}

function parseObjectRef(input: unknown): ChunkObjectRef | undefined {
  const value = asRecord(input);
  if (
    !value ||
    typeof value.id !== "string" ||
    !isValidSolanaSignature(value.id) ||
    typeof value.sha256 !== "string" ||
    !/^[0-9a-f]{64}$/.test(value.sha256)
  ) {
    return undefined;
  }
  return { id: value.id, sha256: value.sha256 };
}

export function parseChunkedSiteFile(input: unknown): ChunkedSiteFile | undefined {
  const value = asRecord(input);
  if (
    !value ||
    value.version !== 1 ||
    typeof value.bytes !== "number" ||
    !Number.isSafeInteger(value.bytes) ||
    value.bytes <= 0 ||
    typeof value.chunkBytes !== "number" ||
    !Number.isInteger(value.chunkBytes) ||
    value.chunkBytes <= 0 ||
    value.chunkBytes > MAX_CODE_IN_OBJECT_BYTES
  ) {
    return undefined;
  }
  const index = parseObjectRef(value.index);
  return index ? { version: 1, bytes: value.bytes, chunkBytes: value.chunkBytes, index } : undefined;
}

function verifyCodeInObject(data: string, digest: string): Buffer | undefined {
  try {
    const bytes = decodeCodeInObject(data);
    return createHash("sha256").update(bytes).digest("hex") === digest ? bytes : undefined;
  } catch {
    return undefined;
  }
}

export class SiteChunkStore {
  private readonly indices = new MemoryCache<ChunkObjectRef[]>(64);
  private readonly chunks = new MemoryCache<Buffer>(64);
  private readonly pending = new Map<string, Promise<unknown>>();

  constructor(
    private readonly readAsset: (id: string) => Promise<{ data: string | null }>,
    private readonly disk?: VerifiedObjectDiskCache,
    private readonly isBlocked?: (id: string) => Promise<boolean>,
  ) {}

  async readRange(file: ChunkedSiteFile, start: number, endInclusive: number): Promise<Buffer> {
    if (
      !Number.isSafeInteger(start) ||
      !Number.isSafeInteger(endInclusive) ||
      start < 0 ||
      endInclusive >= file.bytes ||
      start > endInclusive
    ) {
      throw new SiteChunkError(416, "Range not satisfiable");
    }

    const { bytes, chunkBytes } = file;
    const count = Math.ceil(bytes / chunkBytes);
    let rootSpan = 1;
    while (Math.ceil(count / rootSpan) > FANOUT) rootSpan *= FANOUT;

    const firstChunk = Math.floor(start / chunkBytes);
    const lastChunk = Math.floor(endInclusive / chunkBytes);
    const slices: Buffer[] = [];

    for (let chunkIdx = firstChunk; chunkIdx <= lastChunk; chunkIdx++) {
      const expectedLength = Math.min(chunkBytes, bytes - chunkIdx * chunkBytes);
      let reference = file.index;
      let remaining = chunkIdx;
      let entries = count;

      for (let span = rootSpan; ; span /= FANOUT) {
        const expected = Math.ceil(entries / span);
        const nodes = await this.readIndex(reference, expected);
        const child = Math.floor(remaining / span);
        reference = nodes[child];
        if (span === 1) break;
        remaining %= span;
        entries = Math.min(span, entries - child * span);
      }

      const chunkBuf = await this.readChunk(reference, expectedLength);
      const chunkFileStart = chunkIdx * chunkBytes;
      const sliceStart = Math.max(0, start - chunkFileStart);
      const sliceEnd = Math.min(expectedLength, endInclusive + 1 - chunkFileStart);
      slices.push(chunkBuf.subarray(sliceStart, sliceEnd));
    }

    return slices.length === 1 ? slices[0] : Buffer.concat(slices);
  }

  private readIndex(reference: ChunkObjectRef, expected: number): Promise<ChunkObjectRef[]> {
    const key = `index:${reference.id}:${reference.sha256}:${expected}`;
    const hit = this.indices.get(key);
    if (hit) return Promise.resolve(hit);
    return this.readOnce(key, async () => {
      const raw = await this.readVerified(reference);
      try {
        const input: unknown = JSON.parse(decoder.decode(raw));
        if (!Array.isArray(input) || input.length !== expected) throw new Error();
        const refs = input.map((entry) => {
          const ref = parseObjectRef(entry);
          if (!ref) throw new Error();
          return ref;
        });
        this.indices.set(key, refs, TTL.META_IMMUTABLE);
        return refs;
      } catch {
        throw new SiteChunkError(422, "Invalid chunked site index");
      }
    });
  }

  private readChunk(reference: ChunkObjectRef, expectedLength: number): Promise<Buffer> {
    const key = `chunk:${reference.id}:${reference.sha256}:${expectedLength}`;
    const hit = this.chunks.get(key);
    if (hit) return Promise.resolve(hit);
    return this.readOnce(key, async () => {
      const raw = await this.readVerified(reference);
      if (raw.length !== expectedLength) {
        throw new SiteChunkError(422, "Chunk byte length mismatch");
      }
      this.chunks.set(key, raw, TTL.IMAGE);
      return raw;
    });
  }

  private async readVerified(reference: ChunkObjectRef): Promise<Buffer> {
    if (this.isBlocked && (await this.isBlocked(reference.id))) {
      throw new SiteChunkError(451, "Unavailable for legal reasons");
    }
    const cached = await this.disk?.get(reference.id, reference.sha256);
    if (cached) return cached;

    let rawData: string | null;
    try {
      const res = await this.readAsset(reference.id);
      rawData = res.data;
    } catch (e) {
      const msg = e instanceof Error ? e.message : "";
      if (msg.includes("not found")) throw new SiteChunkError(404, "Chunked site object not found");
      throw new SiteChunkError(502, `Upstream read failed: ${msg}`);
    }
    if (!rawData) throw new SiteChunkError(404, "Chunked site object not found");
    const verified = verifyCodeInObject(rawData, reference.sha256);
    if (!verified) throw new SiteChunkError(422, "Chunked site object sha256 mismatch");
    await this.disk?.put(reference.id, reference.sha256, verified);
    return verified;
  }

  private readOnce<T>(key: string, load: () => Promise<T>): Promise<T> {
    return deduped(this.pending as Map<string, Promise<T>>, key, load);
  }
}
