import { Channel } from "@tauri-apps/api/core";
import { create } from "zustand";

import {
  canCheck,
  checkFailed,
  checkFinished,
  checkStarted,
  downloadFailed,
  downloadFinished,
  downloadProgressed,
  downloadStarted,
  INITIAL_APP_UPDATE_STATE,
  installFailed,
  installStarted,
  type AppUpdateState,
  type AvailableAppUpdate,
} from "~/domain/app-update";
import { hasTauriInvoke } from "~/domain/tauri";
import { invoke } from "~/lib/ipc";

type AppUpdateStatus = { currentVersion: string; disabledReason: string | null };
type DownloadProgress = { downloaded: number; total: number | null };

type AppUpdateActions = {
  /** Ask Rust for the version and whether this build can update itself. */
  loadStatus: () => Promise<void>;
  /** Look for a newer release. Returns the update found, or null (also on failure). */
  check: () => Promise<AvailableAppUpdate | null>;
  download: () => Promise<boolean>;
  /** Swap in the download and relaunch; on success the app quits before this resolves. */
  install: () => Promise<boolean>;
};

function message(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

export const useAppUpdateStore = create<AppUpdateState & AppUpdateActions>()((set, get) => ({
  ...INITIAL_APP_UPDATE_STATE,

  loadStatus: async () => {
    if (!hasTauriInvoke(globalThis) || get().currentVersion !== null) {
      return;
    }
    try {
      const status = await invoke<AppUpdateStatus>("app_update_status");
      set({ currentVersion: status.currentVersion, disabledReason: status.disabledReason });
    } catch {
      // An app without the command (an older Rust side in dev) just has no updater.
    }
  },

  check: async () => {
    if (!canCheck(get())) {
      return null;
    }
    set(checkStarted(get()));
    try {
      const update = await invoke<AvailableAppUpdate | null>("app_update_check");
      set(checkFinished(get(), update, Date.now()));
      return update;
    } catch (error) {
      set(checkFailed(get(), message(error), Date.now()));
      return null;
    }
  },

  download: async () => {
    const phase = get().phase;
    if (phase !== "available") {
      return phase === "downloaded";
    }
    set(downloadStarted(get()));
    const onProgress = new Channel<DownloadProgress>();
    onProgress.onmessage = (p) => set(downloadProgressed(get(), p.downloaded, p.total));
    try {
      await invoke<void>("app_update_download", { onProgress });
      set(downloadFinished(get()));
      return true;
    } catch (error) {
      set(downloadFailed(get(), message(error)));
      return false;
    }
  },

  install: async () => {
    if (get().phase !== "downloaded") {
      return false;
    }
    set(installStarted(get()));
    try {
      await invoke<void>("app_update_install");
      return true;
    } catch (error) {
      set(installFailed(get(), message(error)));
      return false;
    }
  },
}));
