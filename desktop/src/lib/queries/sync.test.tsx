import { emit } from "@tauri-apps/api/event";
import { QueryClientProvider } from "@tanstack/react-query";
import { renderHook, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { clearTauriMocks } from "~/test/mock-ipc";

import { subscribe, type SyncStateRow } from "~/lib/ipc";
import { createAppQueryClient } from "~/lib/query-client";
import { qk } from "~/lib/queries/keys";
import {
  useSyncAbortMutation,
  useSyncContinueMutation,
  useSyncNowMutation,
  useSyncStatesSync,
} from "~/lib/queries/sync";
import { resetSyncUiStoreForTests, syncStateOf, useSyncUiStore } from "~/stores/sync-ui-store";
import { FIXTURE_ROOT_FALL } from "~/test/fixtures/data";
import { installMockIpc } from "~/test/mock-ipc";
import { clearMockIpcLog, getMockIpcLog } from "~/test/mock-handlers";

describe("sync mutations", () => {
  afterEach(() => {
    clearTauriMocks();
    resetSyncUiStoreForTests();
  });

  it("useSyncNowMutation sets conflict flag without reload", async () => {
    installMockIpc({
      sync_now: () => ({
        ok: false,
        action: "conflict",
        head_changed: false,
        files: ["a.md"],
      }),
    });
    const client = createAppQueryClient();
    const wrapper = ({ children }: { children: React.ReactNode }) => (
      <QueryClientProvider client={client}>{children}</QueryClientProvider>
    );
    const { result } = renderHook(
      () => useSyncNowMutation(FIXTURE_ROOT_FALL, "cell-biology"),
      { wrapper },
    );
    await result.current.mutateAsync();
    expect(useSyncUiStore.getState().syncConflictRoot).toBe(FIXTURE_ROOT_FALL);
  });

  it("useSyncNowMutation reloads library when head_changed", async () => {
    installMockIpc({
      sync_now: () => ({
        ok: true,
        action: "pull",
        head_changed: true,
      }),
    });
    const client = createAppQueryClient();
    const spy = vi.spyOn(client, "invalidateQueries");
    const wrapper = ({ children }: { children: React.ReactNode }) => (
      <QueryClientProvider client={client}>{children}</QueryClientProvider>
    );
    const { result } = renderHook(
      () => useSyncNowMutation(FIXTURE_ROOT_FALL, "cell-biology"),
      { wrapper },
    );
    await result.current.mutateAsync();
    expect(spy).toHaveBeenCalledWith({ queryKey: qk.library(FIXTURE_ROOT_FALL) });
  });

  it("useSyncContinueMutation reloads when head_changed", async () => {
    installMockIpc({
      sync_continue: () => ({
        ok: true,
        action: "integrated",
        head_changed: true,
      }),
    });
    const client = createAppQueryClient();
    const spy = vi.spyOn(client, "invalidateQueries");
    const wrapper = ({ children }: { children: React.ReactNode }) => (
      <QueryClientProvider client={client}>{children}</QueryClientProvider>
    );
    const { result } = renderHook(
      () => useSyncContinueMutation(FIXTURE_ROOT_FALL, "cell-biology"),
      { wrapper },
    );
    await result.current.mutateAsync();
    expect(spy).toHaveBeenCalledWith({ queryKey: qk.courses(FIXTURE_ROOT_FALL) });
  });

  it("useSyncNowMutation answers a deferred Sync now by marking the library's sync queued", async () => {
    installMockIpc({ sync_now: () => ({ deferred: true, running: 2 }) });
    const client = createAppQueryClient();
    const spy = vi.spyOn(client, "invalidateQueries");
    const wrapper = ({ children }: { children: React.ReactNode }) => (
      <QueryClientProvider client={client}>{children}</QueryClientProvider>
    );
    const { result } = renderHook(
      () => useSyncNowMutation(FIXTURE_ROOT_FALL, "cell-biology"),
      { wrapper },
    );
    const answer = await result.current.mutateAsync();
    expect(answer).toEqual({ deferred: true, running: 2 });
    expect(syncStateOf(useSyncUiStore.getState(), FIXTURE_ROOT_FALL)).toEqual({
      state: "queued",
      running: 2,
    });
    // Nothing was synced, so the library is not reloaded and no conflict dialog opens.
    expect(spy).not.toHaveBeenCalledWith({ queryKey: qk.library(FIXTURE_ROOT_FALL) });
    expect(useSyncUiStore.getState().syncConflictRoot).toBeNull();
  });

  it("useSyncNowMutation's deferral answer does not undo a sync-state event that arrived after Sync now was sent", async () => {
    // Ported from council probe A (P4 r1, C5): the owed sync ran and the library went idle while
    // the answer was still on its way, so writing "queued" now would leave "Sync queued" up
    // until the next window-focus refetch.
    let sent!: () => void;
    const sendCalled = new Promise<void>((resolve) => {
      sent = resolve;
    });
    let answer!: (value: unknown) => void;
    installMockIpc({
      sync_now: () => {
        sent();
        return new Promise((resolve) => {
          answer = resolve;
        });
      },
    });
    // The same wiring the event bridge has for arbor://sync-state.
    const off = await Promise.resolve(
      subscribe<SyncStateRow>("arbor://sync-state", (event) => {
        useSyncUiStore
          .getState()
          .setSyncState(event.payload.root, event.payload.state, event.payload.running);
      }),
    );
    const client = createAppQueryClient();
    const wrapper = ({ children }: { children: React.ReactNode }) => (
      <QueryClientProvider client={client}>{children}</QueryClientProvider>
    );
    const { result } = renderHook(() => useSyncNowMutation(FIXTURE_ROOT_FALL), { wrapper });
    const pending = result.current.mutateAsync();
    await sendCalled;

    await emit("arbor://sync-state", { root: FIXTURE_ROOT_FALL, state: "queued", running: 1 });
    await emit("arbor://sync-state", { root: FIXTURE_ROOT_FALL, state: "syncing", running: 0 });
    await emit("arbor://sync-state", { root: FIXTURE_ROOT_FALL, state: "idle", running: 0 });
    await waitFor(() => expect(useSyncUiStore.getState().syncSeq).toBe(3));
    answer({ deferred: true, running: 1 });
    await pending;

    expect(syncStateOf(useSyncUiStore.getState(), FIXTURE_ROOT_FALL).state).toBe("idle");
    off();
  });

  it("useSyncNowMutation still marks the library queued when only older events preceded the click", async () => {
    // A state set before Sync now was sent is older than the answer: the answer still wins.
    useSyncUiStore.getState().setSyncState(FIXTURE_ROOT_FALL, "syncing", 0);
    useSyncUiStore.getState().setSyncState(FIXTURE_ROOT_FALL, "idle", 0);
    installMockIpc({ sync_now: () => ({ deferred: true, running: 1 }) });
    const client = createAppQueryClient();
    const wrapper = ({ children }: { children: React.ReactNode }) => (
      <QueryClientProvider client={client}>{children}</QueryClientProvider>
    );
    const { result } = renderHook(() => useSyncNowMutation(FIXTURE_ROOT_FALL), { wrapper });
    await result.current.mutateAsync();
    expect(syncStateOf(useSyncUiStore.getState(), FIXTURE_ROOT_FALL)).toEqual({
      state: "queued",
      running: 1,
    });
  });

  it("useSyncContinueMutation reopens the dialog of the library whose conflict goes on", async () => {
    installMockIpc({
      sync_continue: () => ({ ok: false, action: "conflict", head_changed: false }),
    });
    const client = createAppQueryClient();
    const wrapper = ({ children }: { children: React.ReactNode }) => (
      <QueryClientProvider client={client}>{children}</QueryClientProvider>
    );
    const { result } = renderHook(() => useSyncContinueMutation("/library/elsewhere"), { wrapper });
    await result.current.mutateAsync();
    expect(useSyncUiStore.getState().syncConflictRoot).toBe("/library/elsewhere");
  });

  it("useSyncAbortMutation calls sync_abort with the library's root and refreshes its sync state", async () => {
    clearMockIpcLog();
    installMockIpc({ sync_abort: () => ({ ok: true, action: "aborted", had_conflict: true }) });
    const client = createAppQueryClient();
    const spy = vi.spyOn(client, "invalidateQueries");
    const wrapper = ({ children }: { children: React.ReactNode }) => (
      <QueryClientProvider client={client}>{children}</QueryClientProvider>
    );
    const { result } = renderHook(() => useSyncAbortMutation("/library/elsewhere"), { wrapper });
    await result.current.mutateAsync();
    expect(getMockIpcLog()).toContain("sync_abort");
    expect(spy).toHaveBeenCalledWith({ queryKey: qk.syncConflict("/library/elsewhere") });
    expect(spy).toHaveBeenCalledWith({ queryKey: qk.sync("/library/elsewhere") });
  });

  it("useSyncStatesSync reads sync_states into the store, including a library that is not the active one", async () => {
    installMockIpc({
      sync_states: () => [
        { root: "/library/elsewhere", state: "conflict", running: 0 },
        { root: FIXTURE_ROOT_FALL, state: "queued", running: 1 },
      ],
    });
    const client = createAppQueryClient();
    const wrapper = ({ children }: { children: React.ReactNode }) => (
      <QueryClientProvider client={client}>{children}</QueryClientProvider>
    );
    renderHook(() => useSyncStatesSync(FIXTURE_ROOT_FALL), { wrapper });
    await waitFor(() =>
      expect(syncStateOf(useSyncUiStore.getState(), "/library/elsewhere").state).toBe("conflict"),
    );
    expect(syncStateOf(useSyncUiStore.getState(), FIXTURE_ROOT_FALL)).toEqual({
      state: "queued",
      running: 1,
    });
  });

  it("useSyncStatesSync reads sync_states again when the library on screen changes", async () => {
    clearMockIpcLog();
    installMockIpc({ sync_states: () => [] });
    const client = createAppQueryClient();
    const wrapper = ({ children }: { children: React.ReactNode }) => (
      <QueryClientProvider client={client}>{children}</QueryClientProvider>
    );
    const { rerender } = renderHook(({ root }) => useSyncStatesSync(root), {
      wrapper,
      initialProps: { root: FIXTURE_ROOT_FALL as string | null },
    });
    await waitFor(() => expect(getMockIpcLog().filter((c) => c === "sync_states")).toHaveLength(1));
    rerender({ root: "/library/elsewhere" });
    await waitFor(() => expect(getMockIpcLog().filter((c) => c === "sync_states")).toHaveLength(2));
  });

  it("useSyncStatesSync does not wipe a conflict announced while its read was in flight", async () => {
    clearMockIpcLog();
    installMockIpc({
      // The read starts while the library is idle; the answer comes back after the event.
      sync_states: () => new Promise((resolve) => setTimeout(() => resolve([]), 150)),
    });
    const client = createAppQueryClient();
    const wrapper = ({ children }: { children: React.ReactNode }) => (
      <QueryClientProvider client={client}>{children}</QueryClientProvider>
    );
    renderHook(() => useSyncStatesSync(FIXTURE_ROOT_FALL), { wrapper });
    await waitFor(() => expect(getMockIpcLog()).toContain("sync_states"));

    useSyncUiStore.getState().setSyncState("/library/elsewhere", "conflict", 0);
    await new Promise((resolve) => setTimeout(resolve, 400));

    expect(syncStateOf(useSyncUiStore.getState(), "/library/elsewhere").state).toBe("conflict");
  });

  it("useSyncStatesSync does not bring back a conflict that an idle event cleared during its read", async () => {
    clearMockIpcLog();
    useSyncUiStore.getState().setSyncState("/library/elsewhere", "conflict", 0);
    installMockIpc({
      sync_states: () =>
        new Promise((resolve) =>
          setTimeout(
            () => resolve([{ root: "/library/elsewhere", state: "conflict", running: 0 }]),
            150,
          ),
        ),
    });
    const client = createAppQueryClient();
    const wrapper = ({ children }: { children: React.ReactNode }) => (
      <QueryClientProvider client={client}>{children}</QueryClientProvider>
    );
    renderHook(() => useSyncStatesSync(FIXTURE_ROOT_FALL), { wrapper });
    await waitFor(() => expect(getMockIpcLog()).toContain("sync_states"));

    useSyncUiStore.getState().setSyncState("/library/elsewhere", "idle", 0);
    await new Promise((resolve) => setTimeout(resolve, 400));

    expect(syncStateOf(useSyncUiStore.getState(), "/library/elsewhere").state).toBe("idle");
  });
});
