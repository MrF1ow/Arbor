import type { SyncDeferredResult, SyncNowResult } from "~/domain/types";

/** True for the answer `sync_now` gives while the library's jobs run or wait. */
export function isSyncDeferred(result: SyncNowResult): result is SyncDeferredResult {
  return "deferred" in result && result.deferred === true;
}

/** What Sync now tells the user when it could not run yet (Q29). */
export function syncDeferredText(running: number): string {
  return `Sync will run when this library's jobs finish (${running} running).`;
}

/** The banner a library held for a sync conflict shows (Q29). */
export function syncConflictBannerText(libraryName: string): string {
  return `Sync conflict in ${libraryName}. Jobs for this library are paused until you resolve it or abort the sync.`;
}

export const SYNC_ABORTED_TOAST = "Sync aborted. Jobs resumed.";
export const JOB_WAITING_FOR_CONFLICT = "Waiting for sync conflict";
