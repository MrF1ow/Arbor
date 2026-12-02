import { act, cleanup, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import {
  applyWorkerEventToJobProgress,
  resetJobStoreForRootSwitch,
  resetJobStoreForTests,
  useJobStore,
} from "~/stores/job-store";
import { resetSyncUiStoreForTests, useSyncUiStore } from "~/stores/sync-ui-store";
import { useUiStore } from "~/stores/ui-store";
import { useUpdatePlanStore } from "~/stores/update-plan-store";
import { FIXTURE_ROOT_FALL, FIXTURE_ROOT_SHARED } from "~/test/fixtures/data";
import { clearMockIpcLog, getMockIpcCalls } from "~/test/mock-handlers";
import { clearTauriMocks } from "~/test/mock-ipc";
import { renderAppAtRoute } from "~/test/render";

const callsTo = (cmd: string) => getMockIpcCalls().filter((c) => c.cmd === cmd);

async function renderOverview(fixtures?: Parameters<typeof renderAppAtRoute>[1]) {
  const rendered = await renderAppAtRoute("/course/cell-biology/overview", fixtures);
  await waitFor(() => {
    expect(screen.getAllByText("Course overview").length).toBeGreaterThan(0);
  });
  return rendered;
}

/** Three jobs: two digests running, one waiting for its class. */
function startThreeJobs() {
  act(() => {
    const store = useJobStore.getState();
    store.start("job-bio", { isUpdate: true, root: FIXTURE_ROOT_FALL, course: "cell-biology" });
    store.start("job-chem", { isUpdate: true, root: FIXTURE_ROOT_FALL, course: "chem" });
    store.start("job-bio-2", {
      isUpdate: true,
      root: FIXTURE_ROOT_FALL,
      course: "cell-biology",
      status: "queued",
    });
    applyWorkerEventToJobProgress({ type: "source_started", index: 2, total: 5 }, "job-bio");
  });
}

async function openMenu(user: ReturnType<typeof userEvent.setup>) {
  await user.click(await screen.findByTestId("library-status-pill"));
  return screen.findByRole("menu");
}

describe("library pill with several jobs", () => {
  beforeEach(() => {
    clearMockIpcLog();
    localStorage.clear();
    useUiStore.persist.clearStorage();
    useUiStore.setState({
      appearance: "system",
      sidebarOpen: true,
      sidebarTouched: true,
      logOpen: false,
      logHeight: 200,
      lastCourse: null,
    });
    vi.spyOn(window, "innerWidth", "get").mockReturnValue(1280);
    useUpdatePlanStore.getState().close();
    resetJobStoreForTests();
    resetSyncUiStoreForTests();
  });

  afterEach(() => {
    cleanup();
    clearTauriMocks();
    vi.restoreAllMocks();
  });

  it("says '2 running · 1 queued' and lists every job with its own Cancel", async () => {
    const user = userEvent.setup();
    await renderOverview();
    startThreeJobs();

    expect(screen.getByTestId("library-status-pill")).toHaveTextContent("2 running · 1 queued");

    const menu = await openMenu(user);
    expect(
      within(menu).getByRole("menuitem", { name: "Cancel Cell Biology · Update · 2 of 5" }),
    ).toBeInTheDocument();
    expect(within(menu).getByRole("menuitem", { name: "Cancel Chem · Update · Running…" })).toBeInTheDocument();
    expect(
      within(menu).getByRole("menuitem", { name: "Cancel Cell Biology · Update · Queued" }),
    ).toBeInTheDocument();
    expect(within(menu).getByRole("menuitem", { name: "Cancel all" })).toBeInTheDocument();
  });

  it("cancels only the job whose row was clicked, with cancel_job", async () => {
    const user = userEvent.setup();
    await renderOverview();
    startThreeJobs();

    const menu = await openMenu(user);
    await user.click(within(menu).getByRole("menuitem", { name: "Cancel Chem · Update · Running…" }));

    await waitFor(() => expect(callsTo("cancel_job")).toHaveLength(1));
    expect(callsTo("cancel_job")[0]?.args).toEqual({ jobId: "job-chem" });
    expect(callsTo("cancel_all_jobs")).toHaveLength(0);
  });

  it("cancels a queued job from the list the same way", async () => {
    const user = userEvent.setup();
    await renderOverview();
    startThreeJobs();

    const menu = await openMenu(user);
    await user.click(within(menu).getByRole("menuitem", { name: "Cancel Cell Biology · Update · Queued" }));

    await waitFor(() => expect(callsTo("cancel_job")).toHaveLength(1));
    expect(callsTo("cancel_job")[0]?.args).toEqual({ jobId: "job-bio-2" });
  });

  it("Cancel all is the only control that calls cancel_all_jobs", async () => {
    const user = userEvent.setup();
    await renderOverview();
    startThreeJobs();

    const menu = await openMenu(user);
    await user.click(within(menu).getByRole("menuitem", { name: "Cancel all" }));

    await waitFor(() => expect(callsTo("cancel_all_jobs")).toHaveLength(1));
    expect(callsTo("cancel_job")).toHaveLength(0);
  });

  it("counts a job of another library in the pill and names that library in its row", async () => {
    const user = userEvent.setup();
    await renderOverview();
    act(() => {
      const store = useJobStore.getState();
      store.start("job-bio", { isUpdate: true, root: FIXTURE_ROOT_FALL, course: "cell-biology" });
      store.start("job-shared", { isUpdate: true, root: FIXTURE_ROOT_SHARED, course: "collab-notes" });
    });
    expect(screen.getByTestId("library-status-pill")).toHaveTextContent("2 running");
    const menu = await openMenu(user);
    expect(within(menu).getByRole("menuitem", { name: /Cancel Collab Notes · Update/ })).toBeInTheDocument();
  });

  it("a queued job of a library held for a sync conflict reads 'Waiting for sync conflict', even for a library that is not the active one", async () => {
    const user = userEvent.setup();
    await renderOverview();
    act(() => {
      const store = useJobStore.getState();
      store.start("job-shared", {
        isUpdate: true,
        root: FIXTURE_ROOT_SHARED,
        course: "collab-notes",
        status: "queued",
      });
      useSyncUiStore.getState().setSyncState(FIXTURE_ROOT_SHARED, "conflict", 0);
    });
    expect(screen.getByTestId("library-status-pill")).toHaveTextContent("Waiting for sync conflict");

    act(() => {
      useJobStore.getState().start("job-bio", {
        isUpdate: true,
        root: FIXTURE_ROOT_FALL,
        course: "cell-biology",
      });
    });
    const menu = await openMenu(user);
    expect(
      within(menu).getByRole("menuitem", {
        name: "Cancel Collab Notes · Update · Waiting for sync conflict",
      }),
    ).toBeInTheDocument();
  });

  it("a partly failed Update still reads Last update failed after its sibling class job succeeds, until a newer job takes over", async () => {
    await renderOverview();
    act(() => {
      const store = useJobStore.getState();
      store.start("up-bio", { isUpdate: true, root: FIXTURE_ROOT_FALL, course: "cell-biology" });
      store.start("up-chem", { isUpdate: true, root: FIXTURE_ROOT_FALL, course: "chem" });
    });
    const end = (job_id: string, status: string) =>
      act(() => {
        useJobStore
          .getState()
          .finish({ job_id, status, summary: null, operation: "update", root: FIXTURE_ROOT_FALL });
      });
    end("up-bio", "failed");
    end("up-chem", "succeeded");

    expect(screen.getByTestId("library-status-pill")).toHaveTextContent("Last update failed");

    // A job that starts after the failure ended takes over: its own success ends the failure.
    act(() => {
      useJobStore.getState().start("up-bio-2", {
        isUpdate: true,
        root: FIXTURE_ROOT_FALL,
        course: "cell-biology",
      });
    });
    end("up-bio-2", "succeeded");
    expect(screen.getByTestId("library-status-pill")).toHaveTextContent("Library up to date");
  });

  // C20 (council P4 r3, Opus probe zz-probe-c10-switch): a library switch is not a reload.
  it("a partly failed Update still reads Last update failed after switching library away and back", async () => {
    await renderOverview();
    const end = (job_id: string, status: string, operation: "update" | "generate" = "update") =>
      act(() => {
        useJobStore
          .getState()
          .finish({ job_id, status, summary: null, operation, root: FIXTURE_ROOT_FALL });
      });
    act(() => {
      const store = useJobStore.getState();
      store.start("up-bio", { isUpdate: true, root: FIXTURE_ROOT_FALL, course: "cell-biology" });
      store.start("up-chem", { isUpdate: true, root: FIXTURE_ROOT_FALL, course: "chem" });
    });
    end("up-bio", "failed");
    end("up-chem", "succeeded");
    act(() => {
      useJobStore.getState().start("fc-chem", {
        skill: "flashcards",
        trigger: "auto",
        root: FIXTURE_ROOT_FALL,
        course: "chem",
        status: "queued",
      });
    });
    end("fc-chem", "succeeded", "generate");
    expect(screen.getByTestId("library-status-pill")).toHaveTextContent("Last update failed");

    act(() => {
      resetJobStoreForRootSwitch();
      resetJobStoreForRootSwitch();
    });

    expect(screen.getByTestId("library-status-pill")).toHaveTextContent("Last update failed");
  });

  it("another library's failed Update, kept across a library switch, does not read as this library's failure", async () => {
    await renderOverview();
    act(() => {
      const store = useJobStore.getState();
      store.start("shared-up", { isUpdate: true, root: FIXTURE_ROOT_SHARED, course: "shared-course" });
      store.finish({
        job_id: "shared-up",
        status: "failed",
        summary: null,
        operation: "update",
        root: FIXTURE_ROOT_SHARED,
      });
      resetJobStoreForRootSwitch();
    });
    expect(useJobStore.getState().jobs["shared-up"]?.status).toBe("failed");
    expect(screen.getByTestId("library-status-pill")).not.toHaveTextContent("failed");
  });

  it("with one job the pill keeps its wording and Cancel update stops just that job", async () => {
    const user = userEvent.setup();
    await renderOverview();
    act(() => {
      const store = useJobStore.getState();
      store.start("job-solo", { isUpdate: true, root: FIXTURE_ROOT_FALL, course: "cell-biology" });
      applyWorkerEventToJobProgress({ type: "source_started", index: 2, total: 3 }, "job-solo");
    });
    expect(screen.getByTestId("library-status-pill")).toHaveTextContent("Updating 2 of 3");

    const menu = await openMenu(user);
    expect(within(menu).queryByRole("menuitem", { name: "Cancel all" })).not.toBeInTheDocument();
    await user.click(within(menu).getByRole("menuitem", { name: /Cancel update/i }));

    await waitFor(() => expect(callsTo("cancel_job")).toHaveLength(1));
    expect(callsTo("cancel_job")[0]?.args).toEqual({ jobId: "job-solo" });
    expect(callsTo("cancel_all_jobs")).toHaveLength(0);
  });

  it("logs one 'Job <id> started.' line per class job a multi-class Update returned", async () => {
    const user = userEvent.setup();
    await renderOverview({
      plan_update: () => ({ pending: [], synthesis_pending: ["Cardiology", "Neuro"] }),
      start_update: () => ["job-card", "job-neuro"],
    });
    const menu = await openMenu(user);
    await user.click(within(menu).getByRole("menuitem", { name: /Update knowledge/i }));

    await waitFor(() => {
      expect(useJobStore.getState().lines).toContain("Job job-card started.");
    });
    const lines = useJobStore.getState().lines;
    expect(lines).toContain("Job job-neuro started.");
    expect(lines.some((l) => l.includes("job-card,job-neuro"))).toBe(false);
  });
});
