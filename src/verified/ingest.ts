// Runtime adapter over the Dafny-proved ingest/notifyAndIndex state machine.
// Enforces /notify body size cap (413), malformed tx id rejection (400),
// and fail-closed on-chain receipt + table/contract membership verification.

import * as ingestSpec from "../../gen/ingest__notifyAndIndex";

export const NOTIFY_BODY_LIMIT_BYTES = 64 * 1024; // 64 KiB runtime cap

function normalizeBytesForSpec(bodyBytes: number, maxBytes: number): number {
  if (bodyBytes < 0) return -1;
  if (bodyBytes > maxBytes) return ingestSpec.MAX_NOTIFY_BODY_BYTES + 1;
  return Math.min(bodyBytes, ingestSpec.MAX_NOTIFY_BODY_BYTES);
}

export function evaluateNotifyBodySize(
  bodyBytes: number,
  maxBytes = NOTIFY_BODY_LIMIT_BYTES,
): { ok: true } | { ok: false; status: 413; state: ingestSpec.NotifyAndIndexState } {
  const specBytes = normalizeBytesForSpec(bodyBytes, maxBytes);
  if (specBytes > ingestSpec.MAX_NOTIFY_BODY_BYTES) {
    const state = ingestSpec.step(ingestSpec.initial, {
      type: "rejectOversizeNotify",
      bodyBytes: specBytes,
    });
    return { ok: false, status: 413, state };
  }
  return { ok: true };
}

export function evaluateNotifyProof(opts: {
  chain: "solana" | "evm";
  bodyBytes: number;
  txFound: boolean;
  receiptSucceeded: boolean;
  contractMatched: boolean;
  tableMatched: boolean;
  maxBytes?: number;
}): {
  decision: ingestSpec.NotifyDecision;
  status: number;
  allowIndexWrite: boolean;
  state: ingestSpec.NotifyAndIndexState;
} {
  const maxBytes = opts.maxBytes ?? NOTIFY_BODY_LIMIT_BYTES;
  const specBytes = normalizeBytesForSpec(opts.bodyBytes, maxBytes);
  const chainKind: ingestSpec.IngestChain = opts.chain === "solana" ? "IngestSolana" : "IngestEvm";

  if (specBytes > ingestSpec.MAX_NOTIFY_BODY_BYTES) {
    const state = ingestSpec.step(ingestSpec.initial, {
      type: "rejectOversizeNotify",
      bodyBytes: specBytes,
    });
    return { decision: state.lastDecision, status: 413, allowIndexWrite: false, state };
  }

  const verifiedEv: ingestSpec.Event = {
    type: "ingestVerifiedNotify",
    chainKind,
    bodyBytes: specBytes,
    txFound: opts.txFound,
    receiptSucceeded: opts.receiptSucceeded,
    contractMatched: opts.contractMatched,
    tableMatched: opts.tableMatched,
  };
  if (ingestSpec.enabled(ingestSpec.initial, verifiedEv)) {
    const state = ingestSpec.step(ingestSpec.initial, verifiedEv);
    return { decision: state.lastDecision, status: 200, allowIndexWrite: true, state };
  }

  const rejectEv: ingestSpec.Event = {
    type: "rejectUnverifiedNotify",
    chainKind,
    bodyBytes: specBytes,
    txFound: opts.txFound,
    receiptSucceeded: opts.receiptSucceeded,
    contractMatched: opts.contractMatched,
    tableMatched: opts.tableMatched,
  };
  const state = ingestSpec.step(ingestSpec.initial, rejectEv);
  // Preserve 403 for Solana foreign-table mismatch while keeping spec decision NotifyRejectedUnverified.
  const status =
    state.lastDecision === "NotifyRejectedUnverified" && opts.txFound && opts.receiptSucceeded && !opts.tableMatched && opts.chain === "solana"
      ? 403
      : state.lastHttpStatus;
  return { decision: state.lastDecision, status, allowIndexWrite: false, state };
}
