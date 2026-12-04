// Runtime adapter over the Dafny-proved cache/cacheLifecycle state machine.
// Drives single-flight snapshot locking, WAL-safe VACUUM INTO enforcement,
// and writeUnlessDenied cache admission.

import * as cacheSpec from "../../gen/cache__cacheLifecycle";

export const SNAPSHOT_MIN_BUSY_TIMEOUT_MS = 5000;

export class SnapshotLifecycleController {
  private state: cacheSpec.CacheLifecycleState = cacheSpec.initial;

  getPhase(): cacheSpec.SnapshotPhase {
    return this.state.snapshotPhase;
  }

  isActive(): boolean {
    return this.state.activeSnapshots > 0;
  }

  tryBegin(hasValidBearer: boolean, busyTimeoutMs: number): { ok: true } | { ok: false; reason: "unauthorized" | "busy" | "invalid_timeout" } {
    if (!hasValidBearer) return { ok: false, reason: "unauthorized" };
    if (busyTimeoutMs < SNAPSHOT_MIN_BUSY_TIMEOUT_MS) {
      return { ok: false, reason: "invalid_timeout" };
    }
    if (this.state.snapshotPhase === "SnapFailedAborted") {
      this.state = cacheSpec.step(this.state, { type: "clearAbortedSnapshot" }, "AdminOperator");
    }
    const ev: cacheSpec.Event = {
      type: "beginSnapshot",
      hasValidBearer,
      busyTimeoutMs,
    };
    if (!cacheSpec.enabled(this.state, ev, "AdminOperator")) {
      return { ok: false, reason: "busy" };
    }
    this.state = cacheSpec.step(this.state, ev, "AdminOperator");
    return { ok: true };
  }

  markVacuumComplete(): void {
    const ev: cacheSpec.Event = { type: "streamSnapshotTar" };
    if (cacheSpec.enabled(this.state, ev, "AdminOperator")) {
      this.state = cacheSpec.step(this.state, ev, "AdminOperator");
    }
  }

  markVacuumFailed(): void {
    const ev: cacheSpec.Event = { type: "abortVacuumFailure" };
    if (cacheSpec.enabled(this.state, ev, "AdminOperator")) {
      this.state = cacheSpec.step(this.state, ev, "AdminOperator");
    }
    if (this.state.snapshotPhase === "SnapFailedAborted") {
      this.state = cacheSpec.step(this.state, { type: "clearAbortedSnapshot" }, "AdminOperator");
    }
  }

  complete(): void {
    const ev: cacheSpec.Event = { type: "completeSnapshot" };
    if (cacheSpec.enabled(this.state, ev, "AdminOperator")) {
      this.state = cacheSpec.step(this.state, ev, "AdminOperator");
    } else if (this.state.snapshotPhase === "SnapRunningVacuum") {
      this.markVacuumFailed();
    }
  }

  snapshotState(): cacheSpec.CacheLifecycleState {
    return this.state;
  }
}

export function evaluateWriteAdmission(opts: {
  denied451: boolean;
  kind: "immutable" | "rows-compact" | "sns";
  blobBytes: number;
}): { allowed: boolean; state: cacheSpec.CacheLifecycleState } {
  let s = cacheSpec.initial;
  s = cacheSpec.step(s, { type: "startSingleFlight" }, "PublicReader");

  if (opts.denied451) {
    s = cacheSpec.step(s, { type: "denyContent451" }, "AdminOperator");
    s = cacheSpec.step(s, { type: "abortSingleFlight" }, "PublicReader");
    return { allowed: false, state: s };
  }

  const entryKind: cacheSpec.EntryKind =
    opts.kind === "rows-compact"
      ? "KindRowsCompactRef"
      : opts.kind === "sns"
        ? "KindSnsRecord"
        : "KindImmutableBlob";
  const units = Math.max(1, Math.min(cacheSpec.PRUNE_WATERMARK_UNITS, Math.ceil(opts.blobBytes / 1024) || 1));
  const ev: cacheSpec.Event = {
    type: "completeSingleFlightWrite",
    kind: entryKind,
    blobUnits: units,
  };
  if (!cacheSpec.enabled(s, ev, "PublicReader")) {
    s = cacheSpec.step(s, { type: "abortSingleFlight" }, "PublicReader");
    return { allowed: false, state: s };
  }
  s = cacheSpec.step(s, ev, "PublicReader");
  return { allowed: s.entryTier === "TierMemoryAndDisk", state: s };
}
