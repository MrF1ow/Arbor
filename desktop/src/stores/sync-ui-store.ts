import { create } from "zustand";

import type { SyncStateRow } from "~/lib/ipc";

export type SyncStateName = SyncStateRow["state"];

/** What the app knows of one library's sync: its state and how many of its jobs run. */
export type LibrarySyncState = { state: SyncStateName; running: number };

interface SyncUiState {
  /** The library whose conflict dialog is open; null when it is closed. */
  syncConflictRoot: string | null;
  /** The last `arbor://sync-state` (or `sync_states` answer) per library; an idle library has no row. */
  syncStates: Record<string, LibrarySyncState>;
  /** Counts every `setSyncState`; a `sync_states` read notes the count it started at. */
  syncSeq: number;
  /** The count at which each library's state was last set, kept for a library that went idle too. */
  syncTouchedAt: Record<string, number>;
  /**
   * Open `root`'s conflict dialog. A dialog that is already open stays on its library: a
   * conflict reported for another one (an event, its toast, its banner) must not swap it out
   * under a user who is mid-resolution; that library's banner opens it once this one closes.
   */
  openSyncConflict: (root: string) => void;
  closeSyncConflict: () => void;
  setSyncState: (root: string, state: SyncStateName, running: number) => void;
  /**
   * Replace every row, from `sync_states` (app start, window focus, library switch). Pass the
   * `syncSeq` the read started at: a library whose state was set after that keeps it, because
   * the answer was read before the change and is older than it.
   */
  setSyncStates: (rows: SyncStateRow[], readStartedAt?: number) => void;
}

const IDLE: LibrarySyncState = { state: "idle", running: 0 };

/** The sync state of one library; idle when nothing was announced for it. */
export function syncStateOf(state: Pick<SyncUiState, "syncStates">, root: string): LibrarySyncState {
  return state.syncStates[root] ?? IDLE;
}

/** Every library held for a sync conflict, in the order they were announced. */
export function conflictedRoots(state: Pick<SyncUiState, "syncStates">): string[] {
  return Object.entries(state.syncStates)
    .filter(([, info]) => info.state === "conflict")
    .map(([root]) => root);
}

export function resetSyncUiStoreForTests() {
  useSyncUiStore.setState({
    syncConflictRoot: null,
    syncStates: {},
    syncSeq: 0,
    syncTouchedAt: {},
  });
}

export const useSyncUiStore = create<SyncUiState>((set) => ({
  syncConflictRoot: null,
  syncStates: {},
  syncSeq: 0,
  syncTouchedAt: {},
  openSyncConflict: (root) =>
    set((current) =>
      current.syncConflictRoot !== null && current.syncConflictRoot !== root
        ? current
        : { syncConflictRoot: root },
    ),
  closeSyncConflict: () => set({ syncConflictRoot: null }),
  setSyncState(root, state, running) {
    set((current) => {
      const next = { ...current.syncStates };
      if (state === "idle") {
        delete next[root];
      } else {
        next[root] = { state, running };
      }
      const syncSeq = current.syncSeq + 1;
      return {
        syncStates: next,
        syncSeq,
        syncTouchedAt: { ...current.syncTouchedAt, [root]: syncSeq },
      };
    });
  },
  setSyncStates(rows, readStartedAt) {
    set((current) => {
      // A state set after the read began is newer than the answer, idle (no row) included.
      const newerThanRead = (root: string) =>
        readStartedAt !== undefined && (current.syncTouchedAt[root] ?? 0) > readStartedAt;
      const next: Record<string, LibrarySyncState> = {};
      for (const row of rows) {
        if (row.state !== "idle" && !newerThanRead(row.root)) {
          next[row.root] = { state: row.state, running: row.running };
        }
      }
      for (const [root, info] of Object.entries(current.syncStates)) {
        if (newerThanRead(root)) {
          next[root] = info;
        }
      }
      return { syncStates: next };
    });
  },
}));
