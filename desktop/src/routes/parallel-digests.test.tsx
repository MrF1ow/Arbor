// An Update of two classes through the real app: the mock scheduler ends the classes together or
// apart, and can end a job before the start call has answered. Pins what the pill, the job store
// and the auto flashcards-then-quiz chain do in those orderings.
import { emit } from "@tauri-apps/api/event";
import { cleanup, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { resetAuthRefreshForTests } from "~/lib/auth-refresh";
import { liveJobs, resetJobStoreForTests, useJobStore } from "~/stores/job-store";
import { resetSyncUiStoreForTests } from "~/stores/sync-ui-store";
import { useUiStore } from "~/stores/ui-store";
import { useUpdatePlanStore } from "~/stores/update-plan-store";
import { FIXTURE_ROOT_FALL, fixtureKnowledgeSettings } from "~/test/fixtures/data";
import { clearMockIpcLog, getMockIpcCalls, seedMockJobPlans } from "~/test/mock-handlers";
import { clearTauriMocks } from "~/test/mock-ipc";
import { renderAppAtRoute } from "~/test/render";

const pendingSource = (course: string, file: string) => ({
  path: `${course}/${file}`,
  course,
  source_type: "pdf",
  page_count: 10,
  suggested_ranges: [] as [number, number][],
  alignment_status: "clean_append" as const,
  previously_digested: false,
});

/**
 * The distinct `skill:course` of every start_study_job the app made, sorted. The test render
 * mounts the events bridge beside the root route's own, so each call is made twice; what counts
 * here is which classes got which job.
 */
function studyJobsStarted(skill: string): string[] {
  const calls = getMockIpcCalls()
    .filter((call) => call.cmd === "start_study_job")
    .map((call) => call.args as Record<string, unknown>)
    .filter((args) => args.skill === skill)
    .map((args) => `${skill}:${String(args.course)}`);
  return [...new Set(calls)].sort();
}

/** The knowledge settings answer arrives after a real IPC round trip, not in the same tick. */
const slowKnowledgeSettings = () =>
  new Promise((resolve) =>
    setTimeout(
      () =>
        resolve({
          ...fixtureKnowledgeSettings,
          auto_generate: { flashcards: true, quiz: true },
        }),
      15,
    ),
  );

/** The bridge listens to Tauri events a moment after it mounts: wait until a finish gets through. */
async function waitForJobEventListeners() {
  await waitFor(async () => {
    await emit("arbor://job-finished", {
      job_id: "listener-check",
      status: "failed",
      summary: null,
      operation: "generate",
      root: FIXTURE_ROOT_FALL,
    });
    expect(useJobStore.getState().lastFinishedJobId).toBe("listener-check");
  });
  resetJobStoreForTests();
  clearMockIpcLog();
}

/** Open the app with an Update of Bio and Chem waiting for Confirm, plan how its jobs end, confirm. */
async function confirmTwoClassUpdate(
  plans: Parameters<typeof seedMockJobPlans>[0],
  fixtures?: Parameters<typeof renderAppAtRoute>[1],
) {
  useUpdatePlanStore.setState({
    pending: [pendingSource("Bio", "lecture-1.pdf"), pendingSource("Chem", "lecture-2.pdf")],
    open: true,
    trigger: "manual",
  });
  await renderAppAtRoute("/course/cell-biology/overview", fixtures);
  await waitForJobEventListeners();
  // Installing the mock IPC clears any plan, so the plan is seeded once the app is up.
  seedMockJobPlans(plans);
  const user = userEvent.setup();
  await user.click(await screen.findByRole("button", { name: "Confirm" }));
}

describe("two classes digesting in parallel", () => {
  beforeEach(() => {
    resetAuthRefreshForTests();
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
    resetJobStoreForTests();
    resetSyncUiStoreForTests();
    useUpdatePlanStore.setState({ pending: null, open: false, trigger: "manual" });
    vi.spyOn(window, "innerWidth", "get").mockReturnValue(1280);
  });

  afterEach(() => {
    cleanup();
    clearTauriMocks();
    vi.restoreAllMocks();
  });

  it("two classes that end together each get flashcards and then their own quiz", async () => {
    // Both Updates end in the same tick; the flashcards jobs end apart.
    await confirmTwoClassUpdate(
      {
        update: { endAfterMs: { "*": 40 } },
        study: { endAfterMs: { Bio: 40, Chem: 160 } },
      },
      { get_knowledge_settings: slowKnowledgeSettings },
    );

    await waitFor(() => expect(studyJobsStarted("quiz")).toEqual(["quiz:Bio", "quiz:Chem"]), {
      timeout: 4000,
    });
    expect(studyJobsStarted("flashcards")).toEqual(["flashcards:Bio", "flashcards:Chem"]);
  });

  it("classes that end apart still each chain their own flashcards and quiz", async () => {
    await confirmTwoClassUpdate(
      {
        update: { endAfterMs: { Bio: 30, Chem: 400 } },
        study: { endAfterMs: { "*": 30 } },
      },
      { get_knowledge_settings: slowKnowledgeSettings },
    );

    await waitFor(() => expect(studyJobsStarted("quiz")).toEqual(["quiz:Bio", "quiz:Chem"]), {
      timeout: 4000,
    });
  });

  it("jobs that end before start_update answers leave nothing queued behind", async () => {
    await confirmTwoClassUpdate({ update: { endBeforeReturn: true } });

    await waitFor(() => expect(useUpdatePlanStore.getState().open).toBe(false));
    // The log names both jobs, so the start answer was handled after their finish events.
    const lines = useJobStore.getState().lines;
    expect(lines).toContain("Job mock-update-job started.");
    expect(lines).toContain("Job mock-update-job-Chem started.");
    expect(liveJobs(useJobStore.getState())).toEqual([]);
    expect(screen.getByTestId("library-status-pill")).not.toHaveTextContent(/queued/i);
  });
});
