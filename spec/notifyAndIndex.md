# Solana and EVM /notify Ingestion and Cursor Integrity

Formally verified state machine for unauthenticated read-after-write `/notify` ingestion and cursor-based pagination on both Solana and EVM (`src/routes/table.ts`, `src/routes/evm/table.ts`, and `src/cache/row-index.ts`).

After posting an on-chain row, clients call `POST /table/:tablePda/notify` (Solana) or `POST /table/:dbRootId/:tableName/notify` (EVM) so the gateway surfaces the new row immediately before RPC signature indexing catches up. Because `/notify` is unauthenticated, this specification enforces four invariants: strict body-size capping (`<= 16384` bytes, otherwise `413 Payload Too Large` to prevent unbounded JSON memory DoS), chain-only decoding (never trusting any row in the request body), fail-closed on-chain receipt plus table/contract membership verification on both Solana (`meta.err === null` and `tablePda` membership) and EVM (`tx.to === contractAddress`, `receipt.status === 1`, and `(dbRootId, tableName)` match) before writing to any durable index, and scan-derived continuation cursors so failed or non-row transactions never drop `nextCursor` and cause silent pagination data loss.

## Story: Ingest domains, body-size cap, and fail-closed chain proof checks

> As a gateway maintainer, I want explicit checked types for `/notify` payload size bounds and on-chain receipt plus table-membership proofs so oversize memory DoS and cross-table index poisoning are structurally impossible.

### Chain kinds, notify outcomes, and payload size constants

The ingestion machine models both `IngestSolana` and `IngestEvm`, explicit terminal decisions, and a strict 16 KB body limit (`MAX_NOTIFY_BODY_BYTES = 16384`) paired with a bounded head-page size (`PAGE_LIMIT = 5`).

```quint
type IngestChain = IngestSolana | IngestEvm

type NotifyDecision =
  | NotifyIdle
  | NotifyRejected413
  | NotifyRejected400
  | NotifyRejectedUnverified
  | NotifyInvalidatedUnindexed
  | NotifyAcceptedIndexed

pure val MAX_NOTIFY_BODY_BYTES: int = 16384
pure val PAGE_LIMIT: int = 5
```

### Notify request bodies above 16 KB are rejected before parsing

`validNotifyPayload` defines the checked type `ValidNotifyPayload`. Any payload exceeding `MAX_NOTIFY_BODY_BYTES` is rejected with `413 Payload Too Large` before allocating a parsed JSON object tree.

```quint
type NotifyPayloadMeta = {
  bodyBytes: int,
  hasValidTxId: bool,
}

pure def validNotifyPayload(p: NotifyPayloadMeta): bool =
  p.bodyBytes >= 0 and
  p.bodyBytes <= MAX_NOTIFY_BODY_BYTES and
  p.hasValidTxId

pure val pValues: Set[NotifyPayloadMeta] = Set(
  { bodyBytes: 128, hasValidTxId: true },
  { bodyBytes: 16384, hasValidTxId: true },
  { bodyBytes: 16385, hasValidTxId: true },
  { bodyBytes: 128, hasValidTxId: false },
  { bodyBytes: -1, hasValidTxId: true }
)

pure def lawOversizePayloadNeverValid(p: NotifyPayloadMeta): bool =
  p.bodyBytes > MAX_NOTIFY_BODY_BYTES implies not(validNotifyPayload(p))
```

### Indexing a notified row requires a verified on-chain receipt and exact table membership

`validChainRowProof` defines the checked type `ValidChainRowProof`. Both Solana and EVM must confirm the transaction exists on chain, succeeded (`meta.err === null` or `receipt.status === 1`), targeted the canonical IQ program/contract, matches the route's exact `tablePda` or `(dbRootId, tableName)`, and was decoded strictly from chain bytes rather than the HTTP request body.

```quint
type ChainRowProof = {
  proofChain: IngestChain,
  txFound: bool,
  receiptSucceeded: bool,
  contractMatched: bool,
  tableMatched: bool,
  decodedFromChain: bool,
}

pure def validChainRowProof(c: ChainRowProof): bool =
  c.txFound and
  c.receiptSucceeded and
  c.contractMatched and
  c.tableMatched and
  c.decodedFromChain

pure val cValues: Set[ChainRowProof] = Set(
  { proofChain: IngestSolana, txFound: true, receiptSucceeded: true, contractMatched: true, tableMatched: true, decodedFromChain: true },
  { proofChain: IngestEvm, txFound: true, receiptSucceeded: true, contractMatched: true, tableMatched: true, decodedFromChain: true },
  { proofChain: IngestEvm, txFound: true, receiptSucceeded: false, contractMatched: true, tableMatched: true, decodedFromChain: true },
  { proofChain: IngestEvm, txFound: true, receiptSucceeded: true, contractMatched: false, tableMatched: true, decodedFromChain: true },
  { proofChain: IngestEvm, txFound: true, receiptSucceeded: true, contractMatched: true, tableMatched: false, decodedFromChain: true },
  { proofChain: IngestSolana, txFound: true, receiptSucceeded: true, contractMatched: true, tableMatched: true, decodedFromChain: false }
)

pure def lawChainProofRequiresAllChecks(c: ChainRowProof): bool =
  (not(c.txFound) or not(c.receiptSucceeded) or not(c.contractMatched) or not(c.tableMatched) or not(c.decodedFromChain)) implies
    not(validChainRowProof(c))
```

### A new ingestion table starts empty with zero unverified writes and no cursor

Initial state starts with zero indexed rows, zero unverified writes, `bodyRowTrusted == false`, zero scanned/decoded rows, and no active pagination cursor.

```quint
type NotifyAndIndexState = {
  chain: IngestChain,
  lastDecision: NotifyDecision,
  lastHttpStatus: int,
  indexedCount: int,
  unverifiedWrites: int,
  bodyRowTrusted: bool,
  scannedSigsOnPage: int,
  decodedRowsOnPage: int,
  hasMoreHistory: bool,
  nextCursorPresent: bool,
  headCacheInvalidated: bool,
}

pure val initial: NotifyAndIndexState = {
  chain: IngestSolana,
  lastDecision: NotifyIdle,
  lastHttpStatus: 0,
  indexedCount: 0,
  unverifiedWrites: 0,
  bodyRowTrusted: false,
  scannedSigsOnPage: 0,
  decodedRowsOnPage: 0,
  hasMoreHistory: false,
  nextCursorPresent: false,
  headCacheInvalidated: false,
}
```

## Story: Hardened /notify ingestion and pagination cursor preservation

> As a client posting rows and paginating feeds on Solana or EVM, I want oversize or spoofed `/notify` calls rejected cleanly, verified on-chain rows prepended immediately, and `nextCursor` preserved even when failed or non-row signatures shrink the decoded row count.

### Oversize /notify payloads return HTTP 413 without touching RPC or the index

Any `/notify` request with `bodyBytes > MAX_NOTIFY_BODY_BYTES` is immediately rejected with `413` (`NotifyRejected413`), leaving `indexedCount` and pagination state untouched.

```quint
pure val bodyBytesValues: Set[int] = Set(-1, 0, 256, 16384, 16385, 25000000)

pure def canRejectOversizeNotify(s: NotifyAndIndexState, bodyBytes: int): bool =
  bodyBytes > MAX_NOTIFY_BODY_BYTES

pure def rejectOversizeNotify(s: NotifyAndIndexState, bodyBytes: int): NotifyAndIndexState = {
  ...s,
  lastDecision: NotifyRejected413,
  lastHttpStatus: 413,
}
```

### Within-cap requests with malformed tx identifiers return HTTP 400

A `/notify` request within the 16 KB cap whose transaction signature or hash fails validation is rejected with `400` (`NotifyRejected400`) without hitting chain or mutating state.

```quint
pure def canRejectMalformedNotify(s: NotifyAndIndexState, bodyBytes: int): bool =
  bodyBytes >= 0 and bodyBytes <= MAX_NOTIFY_BODY_BYTES

pure def rejectMalformedNotify(s: NotifyAndIndexState, bodyBytes: int): NotifyAndIndexState = {
  ...s,
  lastDecision: NotifyRejected400,
  lastHttpStatus: 400,
}
```

### Verified on-chain /notify rows are indexed and prepend without dropping an active cursor

When payload size is within the cap and `validChainRowProof` succeeds (decoded strictly from chain, confirmed receipt, canonical contract/program, exact `tablePda` or `(dbRootId, tableName)`), the gateway indexes the row (`indexedCount + 1`), updates the head page within `PAGE_LIMIT`, and preserves `nextCursorPresent` whenever older history exists or the head page was already carrying a continuation cursor.

```quint
pure def canIngestVerifiedNotify(
  s: NotifyAndIndexState,
  chainKind: IngestChain,
  bodyBytes: int,
  txFound: bool,
  receiptSucceeded: bool,
  contractMatched: bool,
  tableMatched: bool
): bool =
  validNotifyPayload({ bodyBytes: bodyBytes, hasValidTxId: true }) and
  validChainRowProof({
    proofChain: chainKind,
    txFound: txFound,
    receiptSucceeded: receiptSucceeded,
    contractMatched: contractMatched,
    tableMatched: tableMatched,
    decodedFromChain: true,
  })

pure def ingestVerifiedNotify(
  s: NotifyAndIndexState,
  chainKind: IngestChain,
  bodyBytes: int,
  txFound: bool,
  receiptSucceeded: bool,
  contractMatched: bool,
  tableMatched: bool
): NotifyAndIndexState = {
  val nextScanned = if (s.scannedSigsOnPage < PAGE_LIMIT) s.scannedSigsOnPage + 1 else PAGE_LIMIT
  val nextDecoded = if (s.decodedRowsOnPage < nextScanned) s.decodedRowsOnPage + 1 else nextScanned
  val keepCursor = s.nextCursorPresent or s.hasMoreHistory
  {
    ...s,
    chain: chainKind,
    lastDecision: NotifyAcceptedIndexed,
    lastHttpStatus: 200,
    indexedCount: s.indexedCount + 1,
    scannedSigsOnPage: nextScanned,
    decodedRowsOnPage: nextDecoded,
    nextCursorPresent: keepCursor,
    headCacheInvalidated: false,
  }
}
```

### Unverified or unindexed /notify transactions never write to the durable index

When a well-formed `/notify` fails `validChainRowProof`:

- If `not(txFound)` (RPC has not indexed the fresh tx yet), the gateway invalidates the in-memory head cache (`headCacheInvalidated = true`) and returns `200` (`NotifyInvalidatedUnindexed`) without writing to the durable index.
- If the transaction exists on chain but reverted, targeted a different contract, or belongs to a different table/dbRoot, the gateway rejects it with `400` (`NotifyRejectedUnverified`) and performs zero index or cache writes.

```quint
pure def canRejectUnverifiedNotify(
  s: NotifyAndIndexState,
  chainKind: IngestChain,
  bodyBytes: int,
  txFound: bool,
  receiptSucceeded: bool,
  contractMatched: bool,
  tableMatched: bool
): bool =
  validNotifyPayload({ bodyBytes: bodyBytes, hasValidTxId: true }) and
  not(validChainRowProof({
    proofChain: chainKind,
    txFound: txFound,
    receiptSucceeded: receiptSucceeded,
    contractMatched: contractMatched,
    tableMatched: tableMatched,
    decodedFromChain: true,
  }))

pure def rejectUnverifiedNotify(
  s: NotifyAndIndexState,
  chainKind: IngestChain,
  bodyBytes: int,
  txFound: bool,
  receiptSucceeded: bool,
  contractMatched: bool,
  tableMatched: bool
): NotifyAndIndexState =
  if (not(txFound)) {
    ...s,
    chain: chainKind,
    lastDecision: NotifyInvalidatedUnindexed,
    lastHttpStatus: 200,
    headCacheInvalidated: true,
  } else {
    ...s,
    chain: chainKind,
    lastDecision: NotifyRejectedUnverified,
    lastHttpStatus: 400,
  }
```

### Scanning a page derives nextCursor from scanned signatures, never from decoded row count

When scanning a table page of `scannedSigs` (`0..PAGE_LIMIT`), failed or non-row signatures drop out so `decodedRows` may be strictly smaller than `scannedSigs`. The continuation cursor `nextCursorPresent` is set whenever `scannedSigs == PAGE_LIMIT and olderHistoryExists`, preventing premature end-of-history data loss.

```quint
pure val scannedSigsValues: Set[int] = Set(0, 2, 5)
pure val decodedRowsValues: Set[int] = Set(0, 1, 2, 5)

pure def canScanTablePage(
  s: NotifyAndIndexState,
  chainKind: IngestChain,
  scannedSigs: int,
  decodedRows: int,
  olderHistoryExists: bool
): bool =
  0 <= decodedRows and
  decodedRows <= scannedSigs and
  scannedSigs <= PAGE_LIMIT

pure def scanTablePage(
  s: NotifyAndIndexState,
  chainKind: IngestChain,
  scannedSigs: int,
  decodedRows: int,
  olderHistoryExists: bool
): NotifyAndIndexState = {
  val more = scannedSigs == PAGE_LIMIT and olderHistoryExists
  {
    ...s,
    chain: chainKind,
    scannedSigsOnPage: scannedSigs,
    decodedRowsOnPage: decodedRows,
    hasMoreHistory: more,
    nextCursorPresent: more,
    headCacheInvalidated: false,
  }
}
```

## Story: Ingestion and pagination safety invariants

> As a data integrity reviewer, I want Dafny proofs ensuring zero unverified index writes, zero request-body trust, exact `413` status on oversize payloads, and strict cursor preservation across sparse scans and `/notify` prepends.

### No unverified or body-supplied row ever enters the index

In every reachable state, `unverifiedWrites` stays `0`, `bodyRowTrusted` stays `false`, and `indexedCount` is non-negative.

```quint
pure def alwaysZeroUnverifiedOrBodyWrites(s: NotifyAndIndexState): bool =
  s.unverifiedWrites == 0 and
  not(s.bodyRowTrusted) and
  s.indexedCount >= 0
```

### Decoded row counts stay bounded by scanned signatures and pagination never loses its cursor

In every reachable state, `0 <= decodedRowsOnPage <= scannedSigsOnPage <= PAGE_LIMIT`, and whenever `hasMoreHistory` holds, `nextCursorPresent` is `true`.

```quint
pure def alwaysPaginationCursorPreserved(s: NotifyAndIndexState): bool =
  0 <= s.decodedRowsOnPage and
  s.decodedRowsOnPage <= s.scannedSigsOnPage and
  s.scannedSigsOnPage <= PAGE_LIMIT and
  (s.hasMoreHistory implies s.nextCursorPresent)
```

### Oversize rejections always emit HTTP 413

Whenever `lastDecision == NotifyRejected413`, `lastHttpStatus` is strictly `413`.

```quint
pure def alwaysOversizeStatusIs413(s: NotifyAndIndexState): bool =
  s.lastDecision == NotifyRejected413 implies s.lastHttpStatus == 413
```

### Index growth only happens through verified chain ingestion

Any transition that increments `indexedCount` increases it by 1 with `NotifyAcceptedIndexed`, HTTP `200`, and `bodyRowTrusted == false`.

```quint
pure def stepIndexGrowthRequiresVerifiedIngest(before: NotifyAndIndexState, after: NotifyAndIndexState): bool =
  after.indexedCount > before.indexedCount implies
    (after.indexedCount == before.indexedCount + 1 and after.lastDecision == NotifyAcceptedIndexed and after.lastHttpStatus == 200 and not(after.bodyRowTrusted))
```

### Rejected or unindexed notify attempts never mutate the durable index

Any step ending in `NotifyRejected413`, `NotifyRejected400`, `NotifyRejectedUnverified`, or `NotifyInvalidatedUnindexed` leaves `indexedCount` unchanged.

```quint
pure def stepRejectedNotifyLeavesIndexUntouched(before: NotifyAndIndexState, after: NotifyAndIndexState): bool =
  (after.lastDecision == NotifyRejected413 or
   after.lastDecision == NotifyRejected400 or
   after.lastDecision == NotifyRejectedUnverified or
   after.lastDecision == NotifyInvalidatedUnindexed) implies
    after.indexedCount == before.indexedCount
```

### Prepending a notified row never clears an existing continuation cursor

Any verified ingestion step that grows `indexedCount` when `before.nextCursorPresent` is `true` preserves `after.nextCursorPresent == true`.

```quint
pure def stepNotifyPrependPreservesCursor(before: NotifyAndIndexState, after: NotifyAndIndexState): bool =
  (after.indexedCount > before.indexedCount and before.nextCursorPresent) implies after.nextCursorPresent
```

### All Solana, EVM, 413, poisoning-rejection, and cursor-preservation goals are reachable

Every key ingestion and pagination milestone is reachable from `initial`.

```quint
pure def sometimesOversizeRejected413(s: NotifyAndIndexState): bool =
  s.lastDecision == NotifyRejected413 and s.lastHttpStatus == 413

pure def sometimesEvmPoisoningBlocked(s: NotifyAndIndexState): bool =
  s.chain == IngestEvm and
  s.lastDecision == NotifyRejectedUnverified and
  s.lastHttpStatus == 400 and
  s.indexedCount == 0

pure def sometimesSolanaVerifiedIndexed(s: NotifyAndIndexState): bool =
  s.chain == IngestSolana and
  s.lastDecision == NotifyAcceptedIndexed and
  s.indexedCount >= 1

pure def sometimesEvmVerifiedIndexed(s: NotifyAndIndexState): bool =
  s.chain == IngestEvm and
  s.lastDecision == NotifyAcceptedIndexed and
  s.indexedCount >= 1

pure def sometimesSparseDecodedPageKeepsCursor(s: NotifyAndIndexState): bool =
  s.scannedSigsOnPage == PAGE_LIMIT and
  s.decodedRowsOnPage < s.scannedSigsOnPage and
  s.nextCursorPresent

pure def sometimesNotifyPreservesScannedCursor(s: NotifyAndIndexState): bool =
  s.lastDecision == NotifyAcceptedIndexed and
  s.hasMoreHistory and
  s.nextCursorPresent

pure val eval_witness_sometimesOversizeRejected413 =
  ("rejectOversizeNotify", 25000000)

pure val eval_witness_sometimesEvmPoisoningBlocked =
  ("rejectUnverifiedNotify", IngestEvm, 256, true, true, true, false)

pure val eval_witness_sometimesSolanaVerifiedIndexed =
  ("ingestVerifiedNotify", IngestSolana, 256, true, true, true, true)

pure val eval_witness_sometimesEvmVerifiedIndexed =
  ("ingestVerifiedNotify", IngestEvm, 256, true, true, true, true)

pure val eval_witness_sometimesSparseDecodedPageKeepsCursor =
  ("scanTablePage", IngestSolana, 5, 2, true)

pure val eval_witness_sometimesNotifyPreservesScannedCursor = (
  ("scanTablePage", IngestEvm, 5, 2, true),
  ("ingestVerifiedNotify", IngestEvm, 256, true, true, true, true)
)
```
