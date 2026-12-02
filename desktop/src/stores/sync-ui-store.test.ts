import { beforeEach, describe, expect, it } from "vitest";

import {
  conflictedRoots,
  resetSyncUiStoreForTests,
  syncStateOf,
  useSyncUiStore,
} from "~/stores/sync-ui-store";

const ROOT_A = "/k/fall";
const ROOT_B = "/k/spring";

describe("sync-ui-store", () => {
  beforeEach(() => {
    resetSyncUiStoreForTests();
  });

  it("opens the conflict dialog for one library and closes it", () => {
    expect(useSyncUiStore.getState().syncConflictRoot).toBeNull();
    useSyncUiStore.getState().openSyncConflict(ROOT_B);
    expect(useSyncUiStore.getState().syncConflictRoot).toBe(ROOT_B);
    useSyncUiStore.getState().closeSyncConflict();
    expect(useSyncUiStore.getState().syncConflictRoot).toBeNull();
  });

  it("a dialog that is open stays on its library when another library's conflict is opened", () => {
    const store = useSyncUiStore.getState();
    store.openSyncConflict(ROOT_A);
    store.openSyncConflict(ROOT_B);
    expect(useSyncUiStore.getState().syncConflictRoot).toBe(ROOT_A);
    // Opening the same library again is not a switch.
    store.openSyncConflict(ROOT_A);
    expect(useSyncUiStore.getState().syncConflictRoot).toBe(ROOT_A);
    // Once it is closed the other library's dialog can open.
    store.closeSyncConflict();
    store.openSyncConflict(ROOT_B);
    expect(useSyncUiStore.getState().syncConflictRoot).toBe(ROOT_B);
  });

  it("keeps a sync state per library, and a library with none reads idle", () => {
    const store = useSyncUiStore.getState();
    store.setSyncState(ROOT_A, "queued", 2);
    store.setSyncState(ROOT_B, "conflict", 0);
    const state = useSyncUiStore.getState();
    expect(syncStateOf(state, ROOT_A)).toEqual({ state: "queued", running: 2 });
    expect(syncStateOf(state, ROOT_B)).toEqual({ state: "conflict", running: 0 });
    expect(syncStateOf(state, "/k/other")).toEqual({ state: "idle", running: 0 });
    expect(conflictedRoots(state)).toEqual([ROOT_B]);
  });

  it("an idle state drops the library's row", () => {
    const store = useSyncUiStore.getState();
    store.setSyncState(ROOT_A, "syncing", 0);
    store.setSyncState(ROOT_A, "idle", 0);
    expect(Object.keys(useSyncUiStore.getState().syncStates)).toEqual([]);
  });

  it("setSyncStates replaces every row with what sync_states answered", () => {
    const store = useSyncUiStore.getState();
    store.setSyncState(ROOT_A, "conflict", 0);
    store.setSyncStates([
      { root: ROOT_B, state: "conflict", running: 0 },
      { root: "/k/idle", state: "idle", running: 0 },
    ]);
    const state = useSyncUiStore.getState();
    expect(conflictedRoots(state)).toEqual([ROOT_B]);
    expect(syncStateOf(state, ROOT_A).state).toBe("idle");
  });

  it("a sync_states answer read before a newer event does not wipe the event's row", () => {
    const store = useSyncUiStore.getState();
    const readStartedAt = store.syncSeq;
    // The conflict is announced while the sync_states read is still in flight.
    store.setSyncState(ROOT_A, "conflict", 0);

    store.setSyncStates([], readStartedAt);

    expect(syncStateOf(useSyncUiStore.getState(), ROOT_A).state).toBe("conflict");
  });

  it("a sync_states answer read before an idle event does not bring the cleared conflict back", () => {
    const store = useSyncUiStore.getState();
    store.setSyncState(ROOT_A, "conflict", 0);
    const readStartedAt = useSyncUiStore.getState().syncSeq;
    // Abort ends the conflict while the read is in flight; the answer still says conflict.
    store.setSyncState(ROOT_A, "idle", 0);

    store.setSyncStates([{ root: ROOT_A, state: "conflict", running: 0 }], readStartedAt);

    expect(syncStateOf(useSyncUiStore.getState(), ROOT_A).state).toBe("idle");
  });

  it("a sync_states answer still replaces every library no event touched since the read began", () => {
    const store = useSyncUiStore.getState();
    store.setSyncState(ROOT_A, "queued", 1);
    store.setSyncState("/k/summer", "conflict", 0);
    const readStartedAt = useSyncUiStore.getState().syncSeq;
    store.setSyncState(ROOT_B, "conflict", 0);

    store.setSyncStates([{ root: "/k/summer", state: "syncing", running: 0 }], readStartedAt);

    const state = useSyncUiStore.getState();
    expect(syncStateOf(state, ROOT_A).state).toBe("idle");
    expect(syncStateOf(state, "/k/summer").state).toBe("syncing");
    expect(syncStateOf(state, ROOT_B).state).toBe("conflict");
  });
});
