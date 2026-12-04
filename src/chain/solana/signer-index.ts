import { MemoryCache, getDiskCache, setDiskCache } from "../../cache";

/**
 * Opportunistic signer -> [txSignature, ...] index.
 * Loads and merges existing disk history on cold L1 cache so restarts never
 * wipe previously persisted transactions for a wallet.
 */

const INDEX_TTL = 30 * 24 * 60 * 60 * 1000; // 30d - immutable tx history
const MAX_SIGS_PER_SIGNER = 2000;

const signerCache = new MemoryCache<string>(5000);
const mergeLocks = new Map<string, Promise<void>>();

function mergeSigList(existing: string[], sig: string): string[] {
  if (existing[0] === sig) return existing;
  const without = existing.filter((s) => s !== sig);
  if (without.length >= MAX_SIGS_PER_SIGNER) without.length = MAX_SIGS_PER_SIGNER - 1;
  without.unshift(sig);
  return without;
}

export function recordSignerSig(signer: string, sig: string): void {
  const existingMem = signerCache.get(signer);
  if (existingMem !== null) {
    const arr: string[] = JSON.parse(existingMem);
    if (arr[0] === sig) return;
    const merged = mergeSigList(arr, sig);
    const json = JSON.stringify(merged);
    signerCache.set(signer, json, INDEX_TTL);
    setDiskCache("signer-index", signer, json).catch(() => {});
    return;
  }

  // Cold L1 cache: serialize load-merge-write with disk so restarts never wipe history.
  const prev = mergeLocks.get(signer) ?? Promise.resolve();
  const next = prev
    .then(async () => {
      let base: string[] = [];
      const curMem = signerCache.get(signer);
      if (curMem !== null) {
        try { base = JSON.parse(curMem); } catch {}
      } else {
        const disk = await getDiskCache("signer-index", signer).catch(() => null);
        if (disk) {
          try { base = JSON.parse(disk.toString("utf8")); } catch {}
        }
      }
      const merged = mergeSigList(base, sig);
      const json = JSON.stringify(merged);
      signerCache.set(signer, json, INDEX_TTL);
      await setDiskCache("signer-index", signer, json).catch(() => {});
    })
    .finally(() => {
      if (mergeLocks.get(signer) === next) mergeLocks.delete(signer);
    });
  mergeLocks.set(signer, next);
}

export async function getSignerSigs(signer: string, limit: number): Promise<string[]> {
  const pending = mergeLocks.get(signer);
  if (pending) await pending.catch(() => {});

  const mem = signerCache.get(signer);
  if (mem) return JSON.parse(mem).slice(0, limit);
  const disk = await getDiskCache("signer-index", signer);
  if (disk) {
    const json = disk.toString("utf8");
    signerCache.set(signer, json, INDEX_TTL);
    return JSON.parse(json).slice(0, limit);
  }
  return [];
}
