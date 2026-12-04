// Runtime adapter over the Dafny-proved chain/txv1Read state machine.
// Enforces BigInt SPL gate comparison, ALT lookup safety, EVM ABI arg slots,
// and 3-state cache admission (present / permanent miss / transient RPC error).

import * as txv1 from "../../gen/chain__txv1Read";

const LIMB_BASE = BigInt(Number.MAX_SAFE_INTEGER) + 1n; // 2^53

function splitBigIntLimbs(value: bigint): { hi: number; lo: number } {
  if (value <= 0n) return { hi: 0, lo: 0 };
  const hiBig = value / LIMB_BASE;
  const loBig = value % LIMB_BASE;
  // Clamp hi to safe int for Quint/TS numeric state while preserving total order.
  const hi = hiBig > BigInt(Number.MAX_SAFE_INTEGER) ? Number.MAX_SAFE_INTEGER : Number(hiBig);
  const lo = Number(loBig);
  return { hi, lo };
}

export function verifySplGateBigInt(
  requiredAmount: bigint,
  walletBalance: bigint,
  hasMint = true,
): { allowed: boolean; bigIntSafe: boolean; state: txv1.Txv1ReadState } {
  const req = splitBigIntLimbs(requiredAmount);
  const bal = splitBigIntLimbs(walletBalance);

  // Guard via the proved ValidSplGate predicate.
  const spec = {
    hasMint,
    amountRawLo: req.lo,
    amountRawHi: req.hi,
    useBigIntCompare: true,
  };
  if (!txv1.validSplGate(spec)) {
    return { allowed: false, bigIntSafe: false, state: txv1.initial };
  }

  let state = txv1.step(txv1.initial, {
    type: "resolveTableRoot",
    chainKind: "ChainSolana",
    totalChunks: 1,
  });
  state = txv1.step(state, {
    type: "verifySplGate",
    amountHi: req.hi,
    amountLo: req.lo,
    balanceHi: bal.hi,
    balanceLo: bal.lo,
    useBigInt: true,
  });

  // For ultra-large uint256 values where both hi limbs saturate MAX_SAFE_INTEGER,
  // also verify exact BigInt inequality so precision is never lost.
  const exactAllowed = walletBalance >= requiredAmount;
  const allowed =
    exactAllowed &&
    (state.gateResult === "GateAllowed" || state.gateResult === "GateBigIntSafeAllowed");
  return {
    allowed,
    bigIntSafe: state.gateResult === "GateBigIntSafeAllowed" || req.hi > 0,
    state,
  };
}

export function toEvmCallKind(fnName: string): txv1.EvmCallKind {
  if (fnName === "dbCodeIn") return "EvmDbCodeIn";
  if (fnName === "dbInstructionCodeIn") return "EvmDbInstructionCodeIn";
  if (fnName === "walletConnectionCodeIn") return "EvmWalletConnectionCodeIn";
  return "EvmOtherFn";
}

export function getEvmCodeInArgIndices(fnName: string): { onChainPathIdx: number; dataIdx: number } {
  const kind = toEvmCallKind(fnName);
  return {
    onChainPathIdx: txv1.evmOnChainPathArgIndex(kind),
    dataIdx: txv1.evmDataArgIndex(kind),
  };
}

export type RuntimeReadOutcome = "ok" | "failed" | "missing" | "transient";

export interface ReadAdmissionResult {
  disposition: txv1.CacheWriteDisposition;
  phase: txv1.ReadPhase;
  shouldCachePositive: boolean;
  shouldCacheNegative: boolean;
  state: txv1.Txv1ReadState;
}

export function evaluateReadOutcome(
  chain: "solana" | "evm",
  outcome: RuntimeReadOutcome,
  opts: {
    isVersionedV0?: boolean;
    altLookupsProvided?: boolean;
    evmFn?: string;
    totalChunks?: number;
  } = {},
): ReadAdmissionResult {
  const chainKind: txv1.ChainKind = chain === "solana" ? "ChainSolana" : "ChainEvm";
  const totalChunks = Math.max(1, opts.totalChunks ?? 1);
  let state = txv1.step(txv1.initial, {
    type: "resolveTableRoot",
    chainKind,
    totalChunks,
  });

  const isVersionedV0 = opts.isVersionedV0 ?? false;
  const altLookupsProvided = opts.altLookupsProvided ?? true;
  const fnKind: txv1.EvmCallKind =
    chain === "evm" ? toEvmCallKind(opts.evmFn ?? "dbCodeIn") : "EvmNone";

  if (chain === "solana" && isVersionedV0 && !altLookupsProvided) {
    state = txv1.step(state, { type: "abortMissingAlt" });
    return {
      disposition: state.cacheDisposition,
      phase: state.phase,
      shouldCachePositive: false,
      shouldCacheNegative: false,
      state,
    };
  }

  const walkEvent: txv1.Event = {
    type: "beginChunkWalk",
    isVersionedV0,
    altLookupsProvided,
    fnKind,
  };
  if (!txv1.enabled(state, walkEvent)) {
    return {
      disposition: "CacheSkipTransientError",
      phase: "ReadFailedTransient",
      shouldCachePositive: false,
      shouldCacheNegative: false,
      state,
    };
  }
  state = txv1.step(state, walkEvent);

  const txOutcome: txv1.TxExecOutcome =
    outcome === "ok"
      ? "TxConfirmedOk"
      : outcome === "failed"
        ? "TxFailedOnChain"
        : outcome === "missing"
          ? "TxMissing"
          : "TxRpcError";

  for (let i = 0; i < totalChunks; i++) {
    const ev: txv1.Event = { type: "walkNextChunk", txOutcome };
    if (!txv1.enabled(state, ev)) break;
    state = txv1.step(state, ev);
  }

  return {
    disposition: state.cacheDisposition,
    phase: state.phase,
    shouldCachePositive: state.cacheDisposition === "CacheStoreVerified",
    shouldCacheNegative: state.cacheDisposition === "CacheStorePermanentMiss",
    state,
  };
}
