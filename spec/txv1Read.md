# IQ On-Chain Read and txv1 Verification

Formally verified state machine for reading IQ inscriptions, table rows, and access gates from Solana and EVM (`src/chain/solana/reader.ts`, `src/chain/solana/meta.ts`, `src/chain/solana/sns.ts`, and `src/chain/evm/reader.ts`).

IQ stores structured data on Solana in a deterministic hierarchy: a `db_root` PDA lists `table` PDAs, and each `table` or user inscription points to a `tail_tx` linked list of `txv1` chunks (or an inline `code_in` row). On EVM, rows live in `dbCodeIn`, `dbInstructionCodeIn`, and `walletConnectionCodeIn` calls whose `onChainPath` chains chunks back to genesis. This specification proves that the gateway decodes linked-list chains fail-closed, handles Solana v0/v1 Address Lookup Tables and large SPL `u64` gates without crashing, reads the exact EVM ABI argument slot for every call kind, and never pins transient RPC errors as permanent cache misses.

## Story: Chain domains, SPL BigInt gates, and EVM ABI layout

> As a gateway engineer, I want chain kinds, read phases, transaction execution outcomes, Solana ALT lookup status, SPL u64 gate bounds, and EVM ABI argument positions to be explicitly modeled so unsafe decodes cannot compile or execute.

### On-chain read domains cover Solana and EVM execution states

Every read tracks the active chain (`ChainSolana` or `ChainEvm`), its lifecycle phase, the last observed transaction execution outcome, Solana v0/v1 Address Lookup Table resolution, the EVM contract function kind, SPL gate status, and the resulting cache write disposition.

```quint
type ChainKind = ChainSolana | ChainEvm

type ReadPhase =
  | ReadIdle
  | ReadMetaLoaded
  | ReadWalkingChain
  | ReadReassembled
  | ReadFailedTransient
  | ReadRejectedPermanent

type TxExecOutcome =
  | TxConfirmedOk
  | TxFailedOnChain
  | TxMissing
  | TxRpcError

type LookupResolution =
  | AltNotNeeded
  | AltResolvedComplete
  | AltMissingLookups

type EvmCallKind =
  | EvmNone
  | EvmDbCodeIn
  | EvmDbInstructionCodeIn
  | EvmWalletConnectionCodeIn
  | EvmOtherFn

type GateCheckResult =
  | GateNone
  | GateAllowed
  | GateBigIntSafeAllowed
  | GateDenied

type CacheWriteDisposition =
  | CacheNone
  | CacheStoreVerified
  | CacheStorePermanentMiss
  | CacheSkipTransientError
```

### SPL u64 gate amounts above JS safe integer require BigInt comparison

Solana SPL and Token-2022 gates store a raw `u64` threshold (`amountRawHi` represents the upper limbs above `2^53 - 1`, and `amountRawLo` represents the lower safe-integer portion). Calling `.toNumber()` throws whenever `amountRawHi > 0` (roughly 9.01M tokens at 9 decimals). `validSplGate` defines the checked type `ValidSplGate` requiring BigInt comparison whenever the high limb is non-zero.

```quint
type SplGateSpec = {
  hasMint: bool,
  amountRawLo: int,
  amountRawHi: int,
  useBigIntCompare: bool,
}

pure def validSplGate(g: SplGateSpec): bool =
  g.amountRawLo >= 0 and
  g.amountRawHi >= 0 and
  (g.amountRawHi > 0 implies g.useBigIntCompare)

pure val gValues: Set[SplGateSpec] = Set(
  { hasMint: false, amountRawLo: 0, amountRawHi: 0, useBigIntCompare: false },
  { hasMint: true, amountRawLo: 100, amountRawHi: 0, useBigIntCompare: false },
  { hasMint: true, amountRawLo: 100, amountRawHi: 0, useBigIntCompare: true },
  { hasMint: true, amountRawLo: 1, amountRawHi: 1, useBigIntCompare: true },
  { hasMint: true, amountRawLo: 1, amountRawHi: 1, useBigIntCompare: false }
)

pure def lawBigIntRequiredAboveSafeInt(g: SplGateSpec): bool =
  (g.amountRawHi > 0 and not(g.useBigIntCompare)) implies not(validSplGate(g))

pure def lawNonNegativeGateWithBigIntIsValid(lo: int, hi: int, hasMint: bool): bool =
  (lo >= 0 and hi >= 0) implies
    validSplGate({ hasMint: hasMint, amountRawLo: lo, amountRawHi: hi, useBigIntCompare: true })
```

### EVM ABI decoders map each code-in function to its exact onChainPath and data slots

`dbCodeIn` stores `onChainPath` at `args[2]` and inline data at `args[3]`, whereas `dbInstructionCodeIn` and `walletConnectionCodeIn` carry an extra leading parameter so `onChainPath` is at `args[3]` and inline data is at `args[4]`. Reading `args[2]` for those functions breaks chained EVM reads.

```quint
pure def evmOnChainPathArgIndex(fn: EvmCallKind): int =
  if (fn == EvmDbCodeIn) 2
  else if (fn == EvmDbInstructionCodeIn or fn == EvmWalletConnectionCodeIn) 3
  else -1

pure def evmDataArgIndex(fn: EvmCallKind): int =
  if (fn == EvmDbCodeIn) 3
  else if (fn == EvmDbInstructionCodeIn or fn == EvmWalletConnectionCodeIn) 4
  else -1

pure def lawEvmCodeInArgIndicesAligned(fn: EvmCallKind): bool =
  (fn == EvmDbCodeIn or fn == EvmDbInstructionCodeIn or fn == EvmWalletConnectionCodeIn) implies
    (evmOnChainPathArgIndex(fn) >= 2 and evmDataArgIndex(fn) == evmOnChainPathArgIndex(fn) + 1)
```

### A new on-chain read starts idle with no cached result or decoded error

Before any RPC call runs, the reader starts in `ReadIdle` with zero expected or walked chunks, no failed transaction decoded, no transient RPC error pinned, and `CacheNone`.

```quint
type Txv1ReadState = {
  chain: ChainKind,
  phase: ReadPhase,
  dbRootVerified: bool,
  tableLoaded: bool,
  expectedChunks: int,
  chunksWalked: int,
  altResolution: LookupResolution,
  lastTxOutcome: TxExecOutcome,
  evmFn: EvmCallKind,
  gateResult: GateCheckResult,
  cacheDisposition: CacheWriteDisposition,
  transientErrorPinned: bool,
  failedTxDecoded: bool,
}

pure val initial: Txv1ReadState = {
  chain: ChainSolana,
  phase: ReadIdle,
  dbRootVerified: false,
  tableLoaded: false,
  expectedChunks: 0,
  chunksWalked: 0,
  altResolution: AltNotNeeded,
  lastTxOutcome: TxMissing,
  evmFn: EvmNone,
  gateResult: GateNone,
  cacheDisposition: CacheNone,
  transientErrorPinned: false,
  failedTxDecoded: false,
}
```

## Story: Linked-list txv1 traversal, ALT safety, and SPL gate checks

> As a client fetching an on-chain asset or table row, I want the gateway to traverse `db_root -> table -> tail_tx` chunk chains cleanly, pass `loadedAddresses` for versioned Solana transactions, compare SPL gates safely in BigInt, and only cache fully verified payloads.

### Resolving db_root and table metadata prepares a bounded chunk chain

From `ReadIdle`, resolving the `db_root` and `table` metadata establishes a positive chunk count (`totalChunks >= 1`) for the `tail_tx` linked list and transitions the reader to `ReadMetaLoaded`.

```quint
pure val totalChunksValues: Set[int] = Set(0, 1, 2, 3)

pure def canResolveTableRoot(r: Txv1ReadState, chainKind: ChainKind, totalChunks: int): bool =
  r.phase == ReadIdle and totalChunks >= 1

pure def resolveTableRoot(r: Txv1ReadState, chainKind: ChainKind, totalChunks: int): Txv1ReadState = {
  ...r,
  chain: chainKind,
  phase: ReadMetaLoaded,
  dbRootVerified: true,
  tableLoaded: true,
  expectedChunks: totalChunks,
  chunksWalked: 0,
  altResolution: AltNotNeeded,
  lastTxOutcome: TxMissing,
  evmFn: EvmNone,
  gateResult: GateNone,
  cacheDisposition: CacheNone,
}
```

### Checking an SPL access gate enforces BigInt safety for u64 thresholds

While metadata is loaded on Solana, checking a token gate requires `validSplGate`. Balances are compared lexicographically across `(hi, lo)` limbs so amounts above `2^53 - 1` never overflow JavaScript numbers.

```quint
pure val amountHiValues: Set[int] = Set(0, 1)
pure val amountLoValues: Set[int] = Set(-1, 0, 50)
pure val balanceHiValues: Set[int] = Set(0, 1, 2)
pure val balanceLoValues: Set[int] = Set(0, 50, 100)

pure def canVerifySplGate(
  r: Txv1ReadState,
  amountHi: int,
  amountLo: int,
  balanceHi: int,
  balanceLo: int,
  useBigInt: bool
): bool =
  r.phase == ReadMetaLoaded and
  r.chain == ChainSolana and
  balanceHi >= 0 and
  balanceLo >= 0 and
  validSplGate({ hasMint: true, amountRawLo: amountLo, amountRawHi: amountHi, useBigIntCompare: useBigInt })

pure def verifySplGate(
  r: Txv1ReadState,
  amountHi: int,
  amountLo: int,
  balanceHi: int,
  balanceLo: int,
  useBigInt: bool
): Txv1ReadState = {
  val meetsGate = balanceHi > amountHi or (balanceHi == amountHi and balanceLo >= amountLo)
  val nextGate =
    if (not(meetsGate)) GateDenied
    else if (amountHi > 0) GateBigIntSafeAllowed
    else GateAllowed
  {
    ...r,
    gateResult: nextGate,
  }
}
```

### Starting a chunk walk requires complete Solana ALT lookups or a valid EVM code-in function

Before walking `tail_tx` chunks from `ReadMetaLoaded`, a versioned Solana transaction (`isVersionedV0 == true`) must supply `loadedAddresses` (`altLookupsProvided == true`) so `getAccountKeys({ accountKeysFromLookups })` never throws. An EVM read must match one of the three known code-in ABI functions (`evmOnChainPathArgIndex(fnKind) >= 2`).

```quint
pure def canBeginChunkWalk(
  r: Txv1ReadState,
  isVersionedV0: bool,
  altLookupsProvided: bool,
  fnKind: EvmCallKind
): bool =
  r.phase == ReadMetaLoaded and
  r.gateResult != GateDenied and
  ((r.chain == ChainSolana and (isVersionedV0 implies altLookupsProvided)) or
   (r.chain == ChainEvm and evmOnChainPathArgIndex(fnKind) >= 2))

pure def beginChunkWalk(
  r: Txv1ReadState,
  isVersionedV0: bool,
  altLookupsProvided: bool,
  fnKind: EvmCallKind
): Txv1ReadState = {
  val nextAlt =
    if (r.chain == ChainSolana and isVersionedV0) AltResolvedComplete
    else AltNotNeeded
  val nextFn = if (r.chain == ChainEvm) fnKind else EvmNone
  {
    ...r,
    phase: ReadWalkingChain,
    altResolution: nextAlt,
    evmFn: nextFn,
  }
}
```

### Missing Solana ALT lookups fail transiently without crashing or pinning null

If RPC returns a versioned Solana transaction without `meta.loadedAddresses`, the reader refuses to call bare `getAccountKeys()`, marks `AltMissingLookups`, transitions to `ReadFailedTransient`, and skips writing any permanent negative cache entry.

```quint
pure def canAbortMissingAlt(r: Txv1ReadState): bool =
  r.phase == ReadMetaLoaded and r.chain == ChainSolana

pure def abortMissingAlt(r: Txv1ReadState): Txv1ReadState = {
  ...r,
  phase: ReadFailedTransient,
  altResolution: AltMissingLookups,
  lastTxOutcome: TxRpcError,
  cacheDisposition: CacheSkipTransientError,
}
```

### Walking a chunk fails closed on meta.err and never caches transient RPC errors

Each chunk step examines the transaction execution outcome:

- `TxConfirmedOk` (`meta.err === null` on Solana or `receipt.status === 1` on EVM) advances `chunksWalked` by 1 and enters `ReadReassembled` with `CacheStoreVerified` once every expected chunk has been verified.
- `TxFailedOnChain` (`meta.err !== null` or reverted EVM tx) fails closed into `ReadRejectedPermanent` with `CacheStorePermanentMiss`, never decoding or advancing chunks.
- `TxMissing` records a genuine permanent miss (`ReadRejectedPermanent`, `CacheStorePermanentMiss`).
- `TxRpcError` (429 rate limit, timeout, 503) transitions into `ReadFailedTransient` with `CacheSkipTransientError`, never caching `null` or `__none__`.

```quint
pure def canWalkNextChunk(r: Txv1ReadState, txOutcome: TxExecOutcome): bool =
  r.phase == ReadWalkingChain and r.chunksWalked < r.expectedChunks

pure def walkNextChunk(r: Txv1ReadState, txOutcome: TxExecOutcome): Txv1ReadState = {
  val nextCount = r.chunksWalked + 1
  val done = nextCount == r.expectedChunks
  if (txOutcome == TxConfirmedOk) {
    ...r,
    chunksWalked: nextCount,
    lastTxOutcome: txOutcome,
    phase: if (done) ReadReassembled else ReadWalkingChain,
    cacheDisposition: if (done) CacheStoreVerified else CacheNone,
  } else if (txOutcome == TxFailedOnChain or txOutcome == TxMissing) {
    ...r,
    lastTxOutcome: txOutcome,
    phase: ReadRejectedPermanent,
    cacheDisposition: CacheStorePermanentMiss,
  } else {
    ...r,
    lastTxOutcome: txOutcome,
    phase: ReadFailedTransient,
    cacheDisposition: CacheSkipTransientError,
  }
}
```

### Completed or aborted reads reset cleanly to idle

After finishing reassembly, permanent rejection, or transient failure, the reader resets cleanly back to `ReadIdle` for the next request.

```quint
pure def canResetRead(r: Txv1ReadState): bool =
  r.phase == ReadReassembled or
  r.phase == ReadRejectedPermanent or
  r.phase == ReadFailedTransient

pure def resetRead(r: Txv1ReadState): Txv1ReadState = initial
```

## Story: On-chain read safety invariants and reachability witnesses

> As a protocol maintainer, I want Dafny proofs guaranteeing fail-closed transaction decoding, complete ALT lookup enforcement, zero pinned transient RPC failures, and reachable witnesses for Solana, EVM, failed-tx, transient-RPC, and BigInt-gate flows.

### Failed transactions are never decoded as valid rows or reassembled assets

In every reachable state, `failedTxDecoded` remains `false`, and observing `TxFailedOnChain` never coincides with `ReadReassembled`. Discovered by the proof: `lastTxOutcome == TxFailedOnChain` only occurs in `ReadRejectedPermanent`, proving that earlier metadata or gate steps cannot carry a stale failed-transaction outcome into subsequent transitions.

```quint
pure def alwaysNeverDecodeFailedTx(r: Txv1ReadState): bool =
  not(r.failedTxDecoded) and
  (r.lastTxOutcome == TxFailedOnChain implies r.phase == ReadRejectedPermanent)
```

### Transient RPC errors are never pinned into the cache

In every reachable state, `transientErrorPinned` remains `false`, and `ReadFailedTransient` always pairs with `CacheSkipTransientError`.

```quint
pure def alwaysNeverPinTransientRpcError(r: Txv1ReadState): bool =
  not(r.transientErrorPinned) and
  (r.phase == ReadFailedTransient implies r.cacheDisposition == CacheSkipTransientError)
```

### Chunk progress stays bounded and cache writes require full reassembly

`chunksWalked` always stays within `[0, expectedChunks]`. `CacheStoreVerified` is only produced when `ReadReassembled` completes all `expectedChunks` (`expectedChunks > 0`).

```quint
pure def alwaysChunkProgressAndCacheSafety(r: Txv1ReadState): bool =
  0 <= r.chunksWalked and
  r.chunksWalked <= r.expectedChunks and
  (r.phase == ReadReassembled implies (r.expectedChunks > 0 and r.chunksWalked == r.expectedChunks and r.cacheDisposition == CacheStoreVerified)) and
  (r.cacheDisposition == CacheStoreVerified implies (r.phase == ReadReassembled and r.expectedChunks > 0 and r.chunksWalked == r.expectedChunks))
```

### Active walks enforce complete Solana ALT lookups and recognized EVM ABI functions

While walking or reassembling a Solana chain, `altResolution` is never `AltMissingLookups`. While walking or reassembling an EVM chain, `evmFn` always has a valid `onChainPath` ABI slot (`>= 2`).

```quint
pure def alwaysActiveWalkPreconditionsHold(r: Txv1ReadState): bool =
  ((r.chain == ChainSolana and (r.phase == ReadWalkingChain or r.phase == ReadReassembled)) implies r.altResolution != AltMissingLookups) and
  ((r.chain == ChainEvm and (r.phase == ReadWalkingChain or r.phase == ReadReassembled)) implies evmOnChainPathArgIndex(r.evmFn) >= 2)
```

### Reaching reassembly requires confirming the final chunk in a walk

Any transition entering `ReadReassembled` must depart from `ReadWalkingChain` on `TxConfirmedOk` with every expected chunk verified.

```quint
pure def stepReassemblyRequiresConfirmedFinalChunk(before: Txv1ReadState, after: Txv1ReadState): bool =
  (after.phase == ReadReassembled and before.phase != ReadReassembled) implies
    (before.phase == ReadWalkingChain and after.lastTxOutcome == TxConfirmedOk and after.chunksWalked == after.expectedChunks)
```

### Failed on-chain transactions never advance chunk progress

Whenever a step observes `TxFailedOnChain`, chunk progress does not advance and the read closes as `ReadRejectedPermanent`.

```quint
pure def stepFailedTxNeverAdvancesChunks(before: Txv1ReadState, after: Txv1ReadState): bool =
  (after.lastTxOutcome == TxFailedOnChain and after.phase != ReadIdle) implies
    (after.chunksWalked <= before.chunksWalked and after.phase == ReadRejectedPermanent)
```

### Every core Solana, EVM, gate, and failure path is reachable

Multi-chunk Solana `txv1` reassembly with ALT lookups, EVM `dbInstructionCodeIn` reassembly, BigInt SPL gate validation, fail-closed `meta.err` rejection, and uncached transient RPC failure are all reachable from `initial`.

```quint
pure def sometimesSolanaTxv1Reassembled(r: Txv1ReadState): bool =
  r.chain == ChainSolana and
  r.phase == ReadReassembled and
  r.expectedChunks >= 2 and
  r.altResolution == AltResolvedComplete and
  r.cacheDisposition == CacheStoreVerified

pure def sometimesEvmChainedReadReassembled(r: Txv1ReadState): bool =
  r.chain == ChainEvm and
  r.evmFn == EvmDbInstructionCodeIn and
  r.phase == ReadReassembled and
  r.cacheDisposition == CacheStoreVerified

pure def sometimesBigIntGateAllowed(r: Txv1ReadState): bool =
  r.gateResult == GateBigIntSafeAllowed

pure def sometimesFailedTxRejectedClosed(r: Txv1ReadState): bool =
  r.phase == ReadRejectedPermanent and
  r.lastTxOutcome == TxFailedOnChain and
  r.cacheDisposition == CacheStorePermanentMiss

pure def sometimesTransientRpcUncached(r: Txv1ReadState): bool =
  r.phase == ReadFailedTransient and
  r.lastTxOutcome == TxRpcError and
  r.cacheDisposition == CacheSkipTransientError

pure val eval_witness_sometimesSolanaTxv1Reassembled = (
  ("resolveTableRoot", ChainSolana, 2),
  ("beginChunkWalk", true, true, EvmNone),
  ("walkNextChunk", TxConfirmedOk),
  ("walkNextChunk", TxConfirmedOk)
)

pure val eval_witness_sometimesEvmChainedReadReassembled = (
  ("resolveTableRoot", ChainEvm, 2),
  ("beginChunkWalk", false, false, EvmDbInstructionCodeIn),
  ("walkNextChunk", TxConfirmedOk),
  ("walkNextChunk", TxConfirmedOk)
)

pure val eval_witness_sometimesBigIntGateAllowed = (
  ("resolveTableRoot", ChainSolana, 1),
  ("verifySplGate", 1, 50, 2, 0, true)
)

pure val eval_witness_sometimesFailedTxRejectedClosed = (
  ("resolveTableRoot", ChainSolana, 2),
  ("beginChunkWalk", false, false, EvmNone),
  ("walkNextChunk", TxFailedOnChain)
)

pure val eval_witness_sometimesTransientRpcUncached = (
  ("resolveTableRoot", ChainSolana, 1),
  ("beginChunkWalk", false, false, EvmNone),
  ("walkNextChunk", TxRpcError)
)
```
