# Multi-Tier Cache, Single-Flight, 451 Moderation, and WAL-Safe Snapshots

Formally verified state machine for the IQ Gateway caching, deduplication, moderation, and snapshot layer (`src/cache/memory.ts`, `src/cache/store.ts`, `src/cache/dedup.ts`, `src/cache/row-index.ts`, and `src/routes/cache-snapshot.ts`).

The gateway coordinates three storage tiers: an in-memory LRU cache with TTLs, a size-bounded disk blob store with compact signature references for `/rows` pages, and a durable SQLite database (`cache.db` in WAL mode) holding the never-pruned `evm_row_index` and search catalog. Concurrent cold-cache reads coalesce onto a single RPC leader (`deduped`). Moderation enforces HTTP 451 denial via `writeUnlessDenied` so denied payloads are purged and never rewritten by late flights. Finally, `GET /cache/snapshot` is authenticated (`AdminOperator`), serialized to one active snapshot at a time to prevent `/tmp` disk-fill DoS, and exports SQLite strictly via `VACUUM INTO` with `busy_timeout >= 5000ms` rather than falling back to an unsafe raw copy of `cache.db` without `-wal`/`-shm`.

## Story: Cache domains, capacity constants, and snapshot request validation

> As a gateway operator, I want strict capacity bounds, actor separation between public readers and authenticated admins, and checked WAL-safe snapshot requests so cache pressure or abuse cannot corrupt SQLite or fill `/tmp`.

### Actors, storage tiers, moderation states, and snapshot phases

Callers are either `PublicReader` or authenticated `AdminOperator`. Cache entries distinguish immutable blobs, compact `/rows` signature references (preventing 92% disk bloat), and SNS records. Snapshots progress cleanly through `SnapIdle`, `SnapRunningVacuum`, `SnapStreamingTar`, and `SnapFailedAborted`.

```quint
type CacheActor = PublicReader | AdminOperator

type CacheTier = TierEmpty | TierMemoryOnly | TierDiskOnly | TierMemoryAndDisk

type ModerationStatus = ModAllowed | ModDenied451

type EntryKind = KindImmutableBlob | KindRowsCompactRef | KindSnsRecord

type SnapshotPhase = SnapIdle | SnapRunningVacuum | SnapStreamingTar | SnapFailedAborted

pure val MAX_MEMORY_ENTRIES: int = 10
pure val MAX_DISK_UNITS: int = 100
pure val PRUNE_WATERMARK_UNITS: int = 90
pure val ROWS_COMPACT_TTL_TICKS: int = 5
```

### Snapshot requests require authenticated admin credentials and a SQLite busy timeout

`validSnapshotRequest` defines the checked type `ValidSnapshotRequest`. Unauthenticated callers are always refused, and `busyTimeoutMs` must be at least 5000 ms so `VACUUM INTO` waits cleanly for active writers instead of failing immediately.

```quint
type SnapshotRequest = {
  actor: CacheActor,
  hasValidBearer: bool,
  busyTimeoutMs: int,
}

pure def validSnapshotRequest(req: SnapshotRequest): bool =
  req.actor == AdminOperator and
  req.hasValidBearer and
  req.busyTimeoutMs >= 5000

pure val reqValues: Set[SnapshotRequest] = Set(
  { actor: PublicReader, hasValidBearer: false, busyTimeoutMs: 5000 },
  { actor: AdminOperator, hasValidBearer: false, busyTimeoutMs: 5000 },
  { actor: AdminOperator, hasValidBearer: true, busyTimeoutMs: 0 },
  { actor: AdminOperator, hasValidBearer: true, busyTimeoutMs: 5000 }
)

pure def lawPublicReaderNeverValidSnapshot(hasBearer: bool, timeoutMs: int): bool =
  not(validSnapshotRequest({ actor: PublicReader, hasValidBearer: hasBearer, busyTimeoutMs: timeoutMs }))

pure def lawSnapshotNeedsPositiveBusyTimeout(actor: CacheActor, hasBearer: bool, timeoutMs: int): bool =
  timeoutMs < 5000 implies not(validSnapshotRequest({ actor: actor, hasValidBearer: hasBearer, busyTimeoutMs: timeoutMs }))
```

### A freshly initialized cache starts empty, allowed, and idle

The cache begins with zero memory entries, zero disk usage, zero durable index rows, no in-flight fetches, `ModAllowed`, `SnapIdle`, zero active snapshots, zero `/tmp` staging bytes, and `rawWalCopyUsed == false`.

```quint
type CacheLifecycleState = {
  memEntries: int,
  diskUnits: int,
  durableIndexRows: int,
  inflightLeader: bool,
  inflightWaiters: int,
  rpcCallsIssued: int,
  moderation: ModerationStatus,
  entryTier: CacheTier,
  entryKind: EntryKind,
  entryAgeTicks: int,
  entryCompactRef: bool,
  snapshotPhase: SnapshotPhase,
  activeSnapshots: int,
  tmpStageUnits: int,
  vacuumCompleted: bool,
  rawWalCopyUsed: bool,
}

pure val initial: CacheLifecycleState = {
  memEntries: 0,
  diskUnits: 0,
  durableIndexRows: 0,
  inflightLeader: false,
  inflightWaiters: 0,
  rpcCallsIssued: 0,
  moderation: ModAllowed,
  entryTier: TierEmpty,
  entryKind: KindImmutableBlob,
  entryAgeTicks: 0,
  entryCompactRef: false,
  snapshotPhase: SnapIdle,
  activeSnapshots: 0,
  tmpStageUnits: 0,
  vacuumCompleted: false,
  rawWalCopyUsed: false,
}
```

## Story: Single-flight coalescing, bounded LRU eviction, and compact TTL lifecycle

> As a high-traffic gateway, I want concurrent cold-cache bursts to share one upstream RPC call, disk writes to stay bounded via O(1) LRU pruning without touching the durable row index, and mutable `/rows` compact refs to expire cleanly on TTL.

### A cold cache miss elects one single-flight leader and issues one RPC call

When no entry is cached, no leader is currently active, and the key is not HTTP 451 denied, any caller may start a single-flight fetch, incrementing `rpcCallsIssued` by 1.

```quint
pure def canStartSingleFlight(s: CacheLifecycleState, by: CacheActor): bool =
  not(s.inflightLeader) and s.entryTier == TierEmpty and s.moderation == ModAllowed

pure def startSingleFlight(s: CacheLifecycleState, by: CacheActor): CacheLifecycleState = {
  ...s,
  inflightLeader: true,
  inflightWaiters: 0,
  rpcCallsIssued: s.rpcCallsIssued + 1,
}
```

### Concurrent callers coalesce onto the active leader with zero extra RPC calls

While `inflightLeader` is active, additional callers attach as `inflightWaiters` and reuse the leader's promise without incrementing `rpcCallsIssued`.

```quint
pure def canCoalesceWaiter(s: CacheLifecycleState, by: CacheActor): bool =
  s.inflightLeader and s.moderation == ModAllowed

pure def coalesceWaiter(s: CacheLifecycleState, by: CacheActor): CacheLifecycleState = {
  ...s,
  inflightWaiters: s.inflightWaiters + 1,
}
```

### Completing a single-flight write enforces writeUnlessDenied, compact refs, and bounded eviction

Finishing an in-flight read commits to memory and disk ONLY when `moderation == ModAllowed` (`writeUnlessDenied`). Memory stays capped at `MAX_MEMORY_ENTRIES`, disk usage prunes down to `PRUNE_WATERMARK_UNITS` whenever adding `blobUnits` would exceed `MAX_DISK_UNITS` (leaving `durableIndexRows` untouched), and `/rows` pages store compact signature refs (`entryCompactRef == true`) with age reset to 0.

```quint
pure val blobUnitsValues: Set[int] = Set(0, 10, 40, 95)

pure def canCompleteSingleFlightWrite(
  s: CacheLifecycleState,
  by: CacheActor,
  kind: EntryKind,
  blobUnits: int
): bool =
  s.inflightLeader and
  s.moderation == ModAllowed and
  blobUnits > 0 and
  blobUnits <= PRUNE_WATERMARK_UNITS

pure def completeSingleFlightWrite(
  s: CacheLifecycleState,
  by: CacheActor,
  kind: EntryKind,
  blobUnits: int
): CacheLifecycleState = {
  val nextMem = if (s.memEntries < MAX_MEMORY_ENTRIES) s.memEntries + 1 else MAX_MEMORY_ENTRIES
  val nextDisk =
    if (s.diskUnits + blobUnits <= MAX_DISK_UNITS) s.diskUnits + blobUnits
    else PRUNE_WATERMARK_UNITS
  {
    ...s,
    memEntries: nextMem,
    diskUnits: nextDisk,
    inflightLeader: false,
    inflightWaiters: 0,
    entryTier: TierMemoryAndDisk,
    entryKind: kind,
    entryAgeTicks: 0,
    entryCompactRef: kind == KindRowsCompactRef,
  }
}
```

### An in-flight fetch whose key became denied or errored exits without writing cache

If a key is denied mid-flight or the upstream RPC fails, the leader clears the in-flight slot and waiters without populating memory or disk.

```quint
pure def canAbortSingleFlight(s: CacheLifecycleState, by: CacheActor): bool =
  s.inflightLeader

pure def abortSingleFlight(s: CacheLifecycleState, by: CacheActor): CacheLifecycleState = {
  ...s,
  inflightLeader: false,
  inflightWaiters: 0,
}
```

### Mutable compact /rows refs and SNS records expire cleanly once their TTL elapses

Advancing time ticks on a cached mutable entry (`KindRowsCompactRef` or `KindSnsRecord`) increments `entryAgeTicks` and evicts the entry back to `TierEmpty` once it reaches `ROWS_COMPACT_TTL_TICKS`.

```quint
pure def canAdvanceTtlTick(s: CacheLifecycleState, by: CacheActor): bool =
  s.entryTier != TierEmpty and
  (s.entryKind == KindRowsCompactRef or s.entryKind == KindSnsRecord)

pure def advanceTtlTick(s: CacheLifecycleState, by: CacheActor): CacheLifecycleState = {
  val nextAge = s.entryAgeTicks + 1
  val expired = nextAge >= ROWS_COMPACT_TTL_TICKS
  {
    ...s,
    entryAgeTicks: nextAge,
    entryTier: if (expired) TierEmpty else s.entryTier,
    memEntries: if (expired and s.memEntries > 0) s.memEntries - 1 else s.memEntries,
  }
}
```

### Durable SQLite row-index writes persist across LRU cache pruning

Appending a verified, allowed chain-truth row (`moderation == ModAllowed`) to `evm_row_index` grows `durableIndexRows`, which lives in SQLite alongside `cache_entries` and is never dropped by LRU disk eviction.

```quint
pure def canRecordDurableRow(s: CacheLifecycleState, by: CacheActor): bool =
  s.moderation == ModAllowed

pure def recordDurableRow(s: CacheLifecycleState, by: CacheActor): CacheLifecycleState = {
  ...s,
  durableIndexRows: s.durableIndexRows + 1,
}
```

## Story: HTTP 451 moderation and authenticated WAL-safe snapshots

> As a gateway operator, I want only authenticated admins to deny content (HTTP 451) or capture a `/cache/snapshot`, with strict single-snapshot concurrency locking and WAL-safe `VACUUM INTO` cleanup so `/tmp` cannot be exhausted and `cache.db` is never copied corrupt.

### Denying content for HTTP 451 is admin-only and immediately purges cached tiers

Only `AdminOperator` may mark an item `ModDenied451`. Denial immediately clears `entryTier` to `TierEmpty` and frees its memory slot, and `writeUnlessDenied` guarantees no in-flight fetch can repopulate it.

```quint
pure def canDenyContent451(s: CacheLifecycleState, by: CacheActor): bool =
  by == AdminOperator and s.moderation == ModAllowed

pure def denyContent451(s: CacheLifecycleState, by: CacheActor): CacheLifecycleState = {
  ...s,
  moderation: ModDenied451,
  entryTier: TierEmpty,
  memEntries: if (s.entryTier != TierEmpty and s.memEntries > 0) s.memEntries - 1 else s.memEntries,
}
```

### Starting a cache snapshot requires admin authentication, busy timeout, and the concurrency lock

Only an authenticated `AdminOperator` supplying `validSnapshotRequest` may begin a snapshot, and only when `snapshotPhase == SnapIdle` and `activeSnapshots == 0`. This prevents both unauthenticated `/tmp` disk-fill DoS and concurrent staging races.

```quint
pure val busyTimeoutMsValues: Set[int] = Set(0, 1000, 5000)

pure def canBeginSnapshot(
  s: CacheLifecycleState,
  by: CacheActor,
  hasValidBearer: bool,
  busyTimeoutMs: int
): bool =
  by == AdminOperator and
  validSnapshotRequest({ actor: by, hasValidBearer: hasValidBearer, busyTimeoutMs: busyTimeoutMs }) and
  s.snapshotPhase == SnapIdle and
  s.activeSnapshots == 0

pure def beginSnapshot(
  s: CacheLifecycleState,
  by: CacheActor,
  hasValidBearer: bool,
  busyTimeoutMs: int
): CacheLifecycleState = {
  ...s,
  snapshotPhase: SnapRunningVacuum,
  activeSnapshots: 1,
  tmpStageUnits: s.diskUnits,
}
```

### A successful VACUUM INTO transitions the snapshot into tar streaming

Once `VACUUM INTO` produces a self-consistent standalone `cache.db` inside the staging directory, `AdminOperator` streams the gzipped tar directly to the caller without ever reading raw `-wal`/`-shm` files.

```quint
pure def canStreamSnapshotTar(s: CacheLifecycleState, by: CacheActor): bool =
  by == AdminOperator and s.snapshotPhase == SnapRunningVacuum and s.activeSnapshots == 1

pure def streamSnapshotTar(s: CacheLifecycleState, by: CacheActor): CacheLifecycleState = {
  ...s,
  snapshotPhase: SnapStreamingTar,
  vacuumCompleted: true,
}
```

### Finishing or aborting a snapshot always removes /tmp staging and never falls back to raw WAL copy

If `VACUUM INTO` fails under write contention, the snapshot aborts cleanly (`SnapFailedAborted`), removes the `/tmp` staging directory (`tmpStageUnits = 0`), releases `activeSnapshots = 0`, and NEVER falls back to copying raw `cache.db`. Completing a streamed tar likewise cleans `/tmp` and returns to `SnapIdle`.

```quint
pure def canCompleteSnapshot(s: CacheLifecycleState, by: CacheActor): bool =
  by == AdminOperator and s.snapshotPhase == SnapStreamingTar and s.activeSnapshots == 1

pure def completeSnapshot(s: CacheLifecycleState, by: CacheActor): CacheLifecycleState = {
  ...s,
  snapshotPhase: SnapIdle,
  activeSnapshots: 0,
  tmpStageUnits: 0,
}

pure def canAbortVacuumFailure(s: CacheLifecycleState, by: CacheActor): bool =
  by == AdminOperator and s.snapshotPhase == SnapRunningVacuum and s.activeSnapshots == 1

pure def abortVacuumFailure(s: CacheLifecycleState, by: CacheActor): CacheLifecycleState = {
  ...s,
  snapshotPhase: SnapFailedAborted,
  activeSnapshots: 0,
  tmpStageUnits: 0,
}

pure def canClearAbortedSnapshot(s: CacheLifecycleState, by: CacheActor): bool =
  by == AdminOperator and s.snapshotPhase == SnapFailedAborted and s.activeSnapshots == 0

pure def clearAbortedSnapshot(s: CacheLifecycleState, by: CacheActor): CacheLifecycleState = {
  ...s,
  snapshotPhase: SnapIdle,
}
```

## Story: Cache, moderation, and snapshot safety invariants

> As a systems maintainer, I want Dafny proofs over bounded capacity, single-flight coalescing, HTTP 451 denial, WAL-safe snapshot exclusivity, and durable row-index preservation.

### Memory and disk usage always stay within their configured ceilings

In every reachable state, memory entries never exceed `MAX_MEMORY_ENTRIES` and disk usage never exceeds `MAX_DISK_UNITS`.

```quint
pure def alwaysStorageWithinCaps(s: CacheLifecycleState): bool =
  0 <= s.memEntries and
  s.memEntries <= MAX_MEMORY_ENTRIES and
  0 <= s.diskUnits and
  s.diskUnits <= MAX_DISK_UNITS and
  s.durableIndexRows >= 0
```

### HTTP 451 denied content is never held in memory or disk cache

Whenever `moderation == ModDenied451`, `entryTier` is strictly `TierEmpty`.

```quint
pure def alwaysDenied451NeverCached(s: CacheLifecycleState): bool =
  s.moderation == ModDenied451 implies s.entryTier == TierEmpty
```

### Coalesced waiters exist only while an active single-flight leader holds the key

Waiters are non-negative and can only exist while `inflightLeader` is `true`.

```quint
pure def alwaysWaitersRequireLeader(s: CacheLifecycleState): bool =
  s.inflightWaiters >= 0 and
  s.rpcCallsIssued >= 0 and
  (s.inflightWaiters > 0 implies s.inflightLeader)
```

### At most one snapshot runs at a time, /tmp is zero when idle, and raw WAL copy never happens

`activeSnapshots` is strictly 0 or 1, matching active `SnapRunningVacuum`/`SnapStreamingTar` phases, `tmpStageUnits` is always 0 when no snapshot is active, and `rawWalCopyUsed` is permanently `false`.

```quint
pure def alwaysSnapshotSerializedAndWalSafe(s: CacheLifecycleState): bool =
  (s.activeSnapshots == 0 or s.activeSnapshots == 1) and
  ((s.snapshotPhase == SnapRunningVacuum or s.snapshotPhase == SnapStreamingTar) == (s.activeSnapshots == 1)) and
  (s.activeSnapshots == 0 implies s.tmpStageUnits == 0) and
  s.tmpStageUnits >= 0 and
  not(s.rawWalCopyUsed)
```

### Coalescing concurrent callers issues zero extra RPC calls

Any step that adds an in-flight waiter leaves `rpcCallsIssued` completely unchanged.

```quint
pure def stepCoalescingZeroExtraRpc(before: CacheLifecycleState, after: CacheLifecycleState): bool =
  after.inflightWaiters > before.inflightWaiters implies
    (before.inflightLeader and after.rpcCallsIssued == before.rpcCallsIssued)
```

### Writing a cached entry requires ModAllowed before and after the step

No transition can populate `entryTier` from `TierEmpty` unless moderation allowed the content.

```quint
pure def stepWriteUnlessDenied(before: CacheLifecycleState, after: CacheLifecycleState): bool =
  (before.entryTier == TierEmpty and after.entryTier != TierEmpty) implies
    (before.moderation == ModAllowed and after.moderation == ModAllowed)
```

### Durable SQLite row-index rows are never pruned by cache eviction

Across every transition, `durableIndexRows` is monotonically non-decreasing.

```quint
pure def stepDurableRowIndexNeverPruned(before: CacheLifecycleState, after: CacheLifecycleState): bool =
  after.durableIndexRows >= before.durableIndexRows
```

### Starting a snapshot only happens from SnapIdle into SnapRunningVacuum and never uses raw WAL copy

Any step that acquires the snapshot lock transitions from `SnapIdle` to `SnapRunningVacuum` and keeps `rawWalCopyUsed == false`.

```quint
pure def stepSnapshotLockOnlyViaBegin(before: CacheLifecycleState, after: CacheLifecycleState): bool =
  after.activeSnapshots > before.activeSnapshots implies
    (before.snapshotPhase == SnapIdle and after.snapshotPhase == SnapRunningVacuum and not(after.rawWalCopyUsed))
```

### Single-flight bursts, 451 denial, TTL expiry, and both snapshot outcomes are reachable

All primary cache, moderation, and WAL-safe snapshot milestones are reachable from `initial`.

```quint
pure def sometimesCoalescedBurst(s: CacheLifecycleState): bool =
  s.inflightLeader and s.inflightWaiters >= 2 and s.rpcCallsIssued >= 1

pure def sometimesDenied451PurgedAfterFlight(s: CacheLifecycleState): bool =
  s.moderation == ModDenied451 and s.entryTier == TierEmpty and not(s.inflightLeader)

pure def sometimesCompactRowsExpired(s: CacheLifecycleState): bool =
  s.entryKind == KindRowsCompactRef and
  s.entryCompactRef and
  s.entryAgeTicks >= ROWS_COMPACT_TTL_TICKS and
  s.entryTier == TierEmpty

pure def sometimesWalSafeSnapshotStreamed(s: CacheLifecycleState): bool =
  s.snapshotPhase == SnapStreamingTar and
  s.activeSnapshots == 1 and
  s.vacuumCompleted and
  not(s.rawWalCopyUsed)

pure def sometimesVacuumContentionAbortedCleanly(s: CacheLifecycleState): bool =
  s.snapshotPhase == SnapFailedAborted and
  s.activeSnapshots == 0 and
  s.tmpStageUnits == 0 and
  not(s.rawWalCopyUsed)

pure val eval_witness_sometimesCoalescedBurst = (
  ("startSingleFlight", PublicReader),
  ("coalesceWaiter", PublicReader),
  ("coalesceWaiter", PublicReader)
)

pure val eval_witness_sometimesDenied451PurgedAfterFlight = (
  ("startSingleFlight", PublicReader),
  ("denyContent451", AdminOperator),
  ("abortSingleFlight", PublicReader)
)

pure val eval_witness_sometimesCompactRowsExpired = (
  ("startSingleFlight", PublicReader),
  ("completeSingleFlightWrite", PublicReader, KindRowsCompactRef, 10),
  ("advanceTtlTick", PublicReader),
  ("advanceTtlTick", PublicReader),
  ("advanceTtlTick", PublicReader),
  ("advanceTtlTick", PublicReader),
  ("advanceTtlTick", PublicReader)
)

pure val eval_witness_sometimesWalSafeSnapshotStreamed = (
  ("startSingleFlight", PublicReader),
  ("completeSingleFlightWrite", PublicReader, KindImmutableBlob, 40),
  ("beginSnapshot", AdminOperator, true, 5000),
  ("streamSnapshotTar", AdminOperator)
)

pure val eval_witness_sometimesVacuumContentionAbortedCleanly = (
  ("beginSnapshot", AdminOperator, true, 5000),
  ("abortVacuumFailure", AdminOperator)
)
```
