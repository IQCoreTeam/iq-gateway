// Shared SSE pub/sub hub with bounded per-table and global connection caps.
// Prevents unbounded file-descriptor / memory exhaustion on /table/*/subscribe.

import type { SSEStreamingApi } from "hono/streaming";

export const DEFAULT_MAX_SSE_PER_TABLE = 200;
export const DEFAULT_MAX_SSE_TOTAL = 2000;

export class SseHub {
  private topics = new Map<string, Set<SSEStreamingApi>>();
  private total = 0;

  constructor(
    private overrideMaxPerTable?: number,
    private overrideMaxTotal?: number,
  ) {}

  getLimits(): { maxPerTable: number; maxTotal: number } {
    if (this.overrideMaxPerTable !== undefined || this.overrideMaxTotal !== undefined) {
      return {
        maxPerTable: this.overrideMaxPerTable ?? DEFAULT_MAX_SSE_PER_TABLE,
        maxTotal: this.overrideMaxTotal ?? DEFAULT_MAX_SSE_TOTAL,
      };
    }
    const perTable = Number(process.env.MAX_SSE_PER_TABLE);
    const total = Number(process.env.MAX_SSE_TOTAL);
    return {
      maxPerTable: Number.isFinite(perTable) && perTable > 0 ? Math.floor(perTable) : DEFAULT_MAX_SSE_PER_TABLE,
      maxTotal: Number.isFinite(total) && total > 0 ? Math.floor(total) : DEFAULT_MAX_SSE_TOTAL,
    };
  }

  canAccept(topic: string): boolean {
    const { maxPerTable, maxTotal } = this.getLimits();
    if (this.total >= maxTotal) return false;
    const set = this.topics.get(topic);
    if (set && set.size >= maxPerTable) return false;
    return true;
  }

  add(topic: string, stream: SSEStreamingApi): boolean {
    if (!this.canAccept(topic)) return false;
    let set = this.topics.get(topic);
    if (!set) {
      set = new Set();
      this.topics.set(topic, set);
    }
    if (!set.has(stream)) {
      set.add(stream);
      this.total++;
    }
    return true;
  }

  remove(topic: string, stream: SSEStreamingApi): void {
    const set = this.topics.get(topic);
    if (!set) return;
    if (set.delete(stream)) {
      this.total = Math.max(0, this.total - 1);
    }
    if (set.size === 0) this.topics.delete(topic);
  }

  publish(topic: string, event: string, payload: unknown): number {
    const set = this.topics.get(topic);
    if (!set || set.size === 0) return 0;
    const data = typeof payload === "string" ? payload : JSON.stringify(payload);
    let sent = 0;
    for (const stream of set) {
      sent++;
      stream.writeSSE({ event, data }).catch(() => {
        this.remove(topic, stream);
      });
    }
    return sent;
  }

  stats(): {
    totalConnections: number;
    topics: number;
    maxPerTable: number;
    maxTotal: number;
  } {
    const { maxPerTable, maxTotal } = this.getLimits();
    return {
      totalConnections: this.total,
      topics: this.topics.size,
      maxPerTable,
      maxTotal,
    };
  }

  clear(): void {
    this.topics.clear();
    this.total = 0;
  }
}

export const sseHub = new SseHub();
