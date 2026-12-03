/**
 * Arbor's own app updates (not the knowledge "Update" job): what the updater knows and the
 * transitions between its phases. The store in `~/stores/app-update-store` runs the IPC calls.
 */

export type AvailableAppUpdate = {
  version: string;
  notes: string | null;
  /** RFC 3339, when the feed gives one. */
  date: string | null;
};

export type AppUpdatePhase =
  | "idle"
  | "checking"
  | "up-to-date"
  | "available"
  | "downloading"
  | "downloaded"
  | "installing";

export type AppUpdateState = {
  /** Null until `app_update_status` answers. */
  currentVersion: string | null;
  /** Why this build can't update itself; null when it can. */
  disabledReason: string | null;
  phase: AppUpdatePhase;
  update: AvailableAppUpdate | null;
  progress: { downloaded: number; total: number | null } | null;
  /** The last failure, cleared by the next successful step. */
  error: string | null;
  /** Epoch ms of the last finished check. */
  checkedAt: number | null;
};

export const INITIAL_APP_UPDATE_STATE: AppUpdateState = {
  currentVersion: null,
  disabledReason: null,
  phase: "idle",
  update: null,
  progress: null,
  error: null,
  checkedAt: null,
};

/** First background check after launch, then one an hour (T3 Code's cadence). */
export const APP_UPDATE_STARTUP_DELAY_MS = 15_000;
export const APP_UPDATE_POLL_INTERVAL_MS = 60 * 60 * 1000;

/** A check now would be pointless or would throw away a download in progress or finished. */
export function canCheck(state: AppUpdateState): boolean {
  return (
    state.currentVersion !== null &&
    state.disabledReason === null &&
    state.phase !== "checking" &&
    state.phase !== "downloading" &&
    state.phase !== "downloaded" &&
    state.phase !== "installing"
  );
}

export function checkStarted(state: AppUpdateState): AppUpdateState {
  return { ...state, phase: "checking" };
}

export function checkFinished(
  state: AppUpdateState,
  update: AvailableAppUpdate | null,
  now: number,
): AppUpdateState {
  return {
    ...state,
    phase: update ? "available" : "up-to-date",
    update,
    progress: null,
    error: null,
    checkedAt: now,
  };
}

/** A failed check keeps an update it already found on offer. */
export function checkFailed(state: AppUpdateState, message: string, now: number): AppUpdateState {
  return {
    ...state,
    phase: state.update ? "available" : "idle",
    error: message,
    checkedAt: now,
  };
}

export function downloadStarted(state: AppUpdateState): AppUpdateState {
  return { ...state, phase: "downloading", progress: { downloaded: 0, total: null }, error: null };
}

export function downloadProgressed(
  state: AppUpdateState,
  downloaded: number,
  total: number | null,
): AppUpdateState {
  if (state.phase !== "downloading") {
    return state;
  }
  return { ...state, progress: { downloaded, total } };
}

export function downloadFinished(state: AppUpdateState): AppUpdateState {
  return { ...state, phase: "downloaded", progress: null, error: null };
}

export function downloadFailed(state: AppUpdateState, message: string): AppUpdateState {
  return { ...state, phase: state.update ? "available" : "idle", progress: null, error: message };
}

export function installStarted(state: AppUpdateState): AppUpdateState {
  return { ...state, phase: "installing", error: null };
}

/** Install refused (jobs running) or failed: the download is still there to retry. */
export function installFailed(state: AppUpdateState, message: string): AppUpdateState {
  return { ...state, phase: "downloaded", error: message };
}

/** Whole percent of the download, or null while the size is unknown. */
export function downloadPercent(progress: AppUpdateState["progress"]): number | null {
  if (!progress || !progress.total) {
    return null;
  }
  return Math.min(100, Math.floor((progress.downloaded / progress.total) * 100));
}

/** The top bar's label, or null when there is nothing to offer. */
export function appUpdatePillLabel(state: AppUpdateState): string | null {
  const version = state.update?.version;
  switch (state.phase) {
    case "available":
      return version ? `Update to ${version}` : null;
    case "downloading": {
      const percent = downloadPercent(state.progress);
      return percent === null ? "Downloading update…" : `Downloading update… ${percent}%`;
    }
    case "downloaded":
      return "Restart to update";
    case "installing":
      return "Restarting…";
    default:
      return null;
  }
}
