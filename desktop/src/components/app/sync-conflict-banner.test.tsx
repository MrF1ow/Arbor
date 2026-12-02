import { emit } from "@tauri-apps/api/event";
import { act, cleanup, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { resetJobStoreForTests } from "~/stores/job-store";
import { resetSyncUiStoreForTests, useSyncUiStore } from "~/stores/sync-ui-store";
import { useUiStore } from "~/stores/ui-store";
import { FIXTURE_ROOT_FALL, FIXTURE_ROOT_SHARED } from "~/test/fixtures/data";
import { fixtureSyncConflictSession } from "~/test/fixtures/settings-sharing";
import { clearMockIpcLog, getMockIpcCalls } from "~/test/mock-handlers";
import { clearTauriMocks } from "~/test/mock-ipc";
import { renderAppAtRoute } from "~/test/render";

const OVERVIEW = "/course/cell-biology/overview";

const FALL_TEXT =
  "Sync conflict in Fall 2026. Jobs for this library are paused until you resolve it or abort the sync.";
const SHARED_TEXT =
  "Sync conflict in Shared · Study group. Jobs for this library are paused until you resolve it or abort the sync.";

async function renderOverview(fixtures?: Parameters<typeof renderAppAtRoute>[1]) {
  const rendered = await renderAppAtRoute(OVERVIEW, {
    read_sync_conflict: () => fixtureSyncConflictSession,
    ...fixtures,
  });
  await waitFor(() => {
    expect(screen.getAllByText("Course overview").length).toBeGreaterThan(0);
  });
  return rendered;
}

describe("sync conflict banner", () => {
  beforeEach(() => {
    clearMockIpcLog();
    localStorage.clear();
    useUiStore.persist.clearStorage();
    useUiStore.setState({ appearance: "system", sidebarOpen: true, sidebarTouched: true, logOpen: false });
    vi.spyOn(window, "innerWidth", "get").mockReturnValue(1280);
    resetJobStoreForTests();
    resetSyncUiStoreForTests();
  });

  afterEach(() => {
    cleanup();
    clearTauriMocks();
    vi.restoreAllMocks();
  });

  it("shows nothing while no library is held", async () => {
    await renderOverview();
    expect(screen.queryByTestId("sync-conflict-banners")).not.toBeInTheDocument();
  });

  it("names the held library and says its jobs are paused", async () => {
    await renderOverview();
    act(() => {
      useSyncUiStore.getState().setSyncState(FIXTURE_ROOT_FALL, "conflict", 0);
    });
    expect(screen.getByRole("alert")).toHaveTextContent(FALL_TEXT);
  });

  it("Resolve conflicts opens the conflict dialog of that library", async () => {
    const user = userEvent.setup();
    await renderOverview();
    act(() => {
      useSyncUiStore.getState().setSyncState(FIXTURE_ROOT_FALL, "conflict", 0);
    });
    await user.click(screen.getByRole("button", { name: /Resolve conflicts/ }));

    expect(await screen.findByTestId("sync-conflict-dialog")).toBeInTheDocument();
    expect(useSyncUiStore.getState().syncConflictRoot).toBe(FIXTURE_ROOT_FALL);
  });

  it("holds a library that is not the active one: banner names it and the dialog opens for it", async () => {
    const user = userEvent.setup();
    await renderOverview();
    act(() => {
      useSyncUiStore.getState().setSyncState(FIXTURE_ROOT_SHARED, "conflict", 0);
    });
    const banner = screen.getByRole("alert");
    expect(banner).toHaveTextContent(SHARED_TEXT);
    expect(banner).not.toHaveTextContent("Fall 2026");

    await user.click(within(banner).getByRole("button", { name: /Resolve conflicts/ }));
    await screen.findByTestId("sync-conflict-dialog");
    await waitFor(() => {
      expect(getMockIpcCalls().find((c) => c.cmd === "read_sync_conflict")?.args).toMatchObject({
        root: FIXTURE_ROOT_SHARED,
      });
    });
  });

  it("learns of a held library at startup from sync_states, without any event", async () => {
    await renderOverview({
      sync_states: () => [{ root: FIXTURE_ROOT_SHARED, state: "conflict", running: 0 }],
    });
    await waitFor(() => {
      expect(screen.getByRole("alert")).toHaveTextContent(SHARED_TEXT);
    });
  });

  it("shows one banner per held library and drops one when its sync-state goes idle", async () => {
    await renderOverview();
    act(() => {
      useSyncUiStore.getState().setSyncState(FIXTURE_ROOT_FALL, "conflict", 0);
      useSyncUiStore.getState().setSyncState(FIXTURE_ROOT_SHARED, "conflict", 0);
    });
    expect(screen.getAllByRole("alert")).toHaveLength(2);

    await act(async () => {
      await emit("arbor://sync-state", { root: FIXTURE_ROOT_FALL, state: "idle", running: 0 });
    });
    await waitFor(() => expect(screen.getAllByRole("alert")).toHaveLength(1));
    expect(screen.getByRole("alert")).toHaveTextContent(SHARED_TEXT);
  });
});
