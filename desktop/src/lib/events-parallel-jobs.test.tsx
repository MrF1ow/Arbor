// Orderings the real IPC allows and the sequential unit tests cannot reach: several jobs ending
// together (their handlers overlap across awaited IPC calls) and a job ending before its start
// call has answered. These drive the real WorkerEventsBridge and the real job store.
import { emit } from "@tauri-apps/api/event";
import { QueryClient } from "@tanstack/react-query";
import { waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { libraryStatus } from "~/components/app/library-status";
import { resetAuthRefreshForTests } from "~/lib/auth-refresh";
import { resetSuppressWatchForTests, setJobFollowUpTimeoutForTests } from "~/lib/events";
import { startUpdateJobsInStore } from "~/lib/queries/jobs";
import { liveJobs, resetJobStoreForTests, standingFailure, useJobStore } from "~/stores/job-store";
import { resetSyncUiStoreForTests } from "~/stores/sync-ui-store";
import { useUiStore } from "~/stores/ui-store";
import { FIXTURE_ROOT_FALL } from "~/test/fixtures/data";
import { clearMockIpcLog, getMockIpcCalls } from "~/test/mock-handlers";
import { clearTauriMocks } from "~/test/mock-ipc";
import { renderWithProviders } from "~/test/render";

const finished = (job_id: string, operation: "update" | "generate", status = "succeeded") => ({
  job_id,
  status,
  summary: null,
  operation,
  root: FIXTURE_ROOT_FALL,
});

/** `skill:course` of every start_study_job the bridge made, in call order. */
function studyCalls(): string[] {
  return getMockIpcCalls()
    .filter((call) => call.cmd === "start_study_job")
    .map((call) => {
      const args = call.args as Record<string, unknown>;
      return `${String(args.skill)}:${String(args.course)}`;
    });
}

const quizzes = () =>
  studyCalls()
    .filter((call) => call.startsWith("quiz:"))
    .sort();

const answerStudyJob = (args: unknown): unknown => {
  const a = (args ?? {}) as Record<string, unknown>;
  return `${String(a.skill)}-${String(a.course)}`;
};

async function renderBridge(
  startStudyJob: (args: unknown) => unknown = answerStudyJob,
  autoGenerate = { flashcards: true, quiz: true },
) {
  renderWithProviders(<></>, {
    fixtures: {
      get_knowledge_settings: () => ({
        delete_sources_after_digest: false,
        auto_update: false,
        watch_enabled: false,
        auto_generate: autoGenerate,
        sync_after_commit: false,
      }),
      start_study_job: (args) => startStudyJob(args),
    },
  });
  await waitFor(async () => {
    await emit("arbor://progress", {
      line: JSON.stringify({ type: "warning", message: "bridge-ready" }),
    });
    expect(useJobStore.getState().lines.some((l) => l.includes("bridge-ready"))).toBe(true);
  });
  clearMockIpcLog();
}

function startTwoClassUpdates() {
  const store = useJobStore.getState();
  store.start("up-bio", { isUpdate: true, root: FIXTURE_ROOT_FALL, course: "Bio" });
  store.start("up-chem", { isUpdate: true, root: FIXTURE_ROOT_FALL, course: "Chem" });
}

describe("job-finished handlers that overlap", () => {
  beforeEach(() => {
    resetSuppressWatchForTests();
    resetAuthRefreshForTests();
    resetJobStoreForTests();
    resetSyncUiStoreForTests();
    useUiStore.setState({ lastCourse: { root: FIXTURE_ROOT_FALL, course: "Bio" } });
  });
  afterEach(() => clearTauriMocks());

  it("two class Updates ending back to back each get flashcards and then their own quiz", async () => {
    await renderBridge();
    startTwoClassUpdates();

    await emit("arbor://job-finished", finished("up-bio", "update"));
    await emit("arbor://job-finished", finished("up-chem", "update"));
    await waitFor(() =>
      expect(studyCalls().filter((c) => c.startsWith("flashcards:")).sort()).toEqual([
        "flashcards:Bio",
        "flashcards:Chem",
      ]),
    );

    // Each flashcards job ends well apart, so only the Updates' handlers could have overlapped.
    await emit("arbor://job-finished", finished("flashcards-Bio", "generate"));
    await new Promise((resolve) => setTimeout(resolve, 100));
    await emit("arbor://job-finished", finished("flashcards-Chem", "generate"));

    await waitFor(() => expect(quizzes()).toEqual(["quiz:Bio", "quiz:Chem"]));
  });

  it("two class Updates ending in the same tick each get their own quiz", async () => {
    await renderBridge();
    startTwoClassUpdates();

    await Promise.all([
      emit("arbor://job-finished", finished("up-bio", "update")),
      emit("arbor://job-finished", finished("up-chem", "update")),
    ]);
    await waitFor(() =>
      expect(studyCalls().filter((c) => c.startsWith("flashcards:")).length).toBe(2),
    );

    await emit("arbor://job-finished", finished("flashcards-Bio", "generate"));
    await new Promise((resolve) => setTimeout(resolve, 100));
    await emit("arbor://job-finished", finished("flashcards-Chem", "generate"));

    await waitFor(() => expect(quizzes()).toEqual(["quiz:Bio", "quiz:Chem"]));
  });

  it("two flashcards jobs ending together start one quiz per class and no class twice", async () => {
    await renderBridge();
    startTwoClassUpdates();

    await emit("arbor://job-finished", finished("up-bio", "update"));
    await waitFor(() => expect(studyCalls()).toContain("flashcards:Bio"));
    await emit("arbor://job-finished", finished("up-chem", "update"));
    await waitFor(() => expect(studyCalls()).toContain("flashcards:Chem"));

    await Promise.all([
      emit("arbor://job-finished", finished("flashcards-Bio", "generate")),
      emit("arbor://job-finished", finished("flashcards-Chem", "generate")),
    ]);

    await waitFor(() => expect(quizzes()).toEqual(["quiz:Bio", "quiz:Chem"]));
    // The quiz jobs end too: neither ends up chaining a second quiz.
    await Promise.all([
      emit("arbor://job-finished", finished("quiz-Bio", "generate")),
      emit("arbor://job-finished", finished("quiz-Chem", "generate")),
    ]);
    await new Promise((resolve) => setTimeout(resolve, 100));
    expect(quizzes()).toEqual(["quiz:Bio", "quiz:Chem"]);
  });

  it("a failed study job of Bio between its Update and its flashcards does not cancel Bio's quiz", async () => {
    // Study buttons stay enabled during a digest, so the user's own concepts job for Bio can
    // queue between Bio's Update and the flashcards job it chained (council C1, P4 r1).
    await renderBridge();
    startTwoClassUpdates();

    await emit("arbor://job-finished", finished("up-bio", "update"));
    await waitFor(() => expect(studyCalls()).toContain("flashcards:Bio"));

    await emit("arbor://job-finished", finished("concepts-Bio", "generate", "failed"));
    await new Promise((resolve) => setTimeout(resolve, 100));
    expect(quizzes()).toEqual([]);

    await emit("arbor://job-finished", finished("flashcards-Bio", "generate"));
    await waitFor(() => expect(quizzes()).toEqual(["quiz:Bio"]));
    await new Promise((resolve) => setTimeout(resolve, 100));
    expect(quizzes()).toEqual(["quiz:Bio"]);
  });

  it("a flashcards job that fails starts no quiz for its class", async () => {
    await renderBridge();
    startTwoClassUpdates();

    await emit("arbor://job-finished", finished("up-bio", "update"));
    await waitFor(() => expect(studyCalls()).toContain("flashcards:Bio"));
    await emit("arbor://job-finished", finished("flashcards-Bio", "generate", "failed"));
    await new Promise((resolve) => setTimeout(resolve, 150));
    expect(quizzes()).toEqual([]);
  });

  it("a job that ends before its start call answers is never left live", async () => {
    await renderBridge();

    // The order Tauri allows: arbor://job-finished lands, then start_update's answer.
    await emit("arbor://job-finished", finished("job-fast", "update", "failed"));
    await waitFor(() => expect(useJobStore.getState().lastFinishedJobId).toBe("job-fast"));
    startUpdateJobsInStore(["job-fast"], FIXTURE_ROOT_FALL);

    expect(liveJobs(useJobStore.getState())).toEqual([]);
  });
});

describe("a slow or hung follow-up does not hold back other jobs", () => {
  const chemDigests = JSON.stringify(["digests", FIXTURE_ROOT_FALL, "Chem"]);
  let invalidated: string[] = [];

  beforeEach(() => {
    resetSuppressWatchForTests();
    resetAuthRefreshForTests();
    resetJobStoreForTests();
    resetSyncUiStoreForTests();
    useUiStore.setState({ lastCourse: { root: FIXTURE_ROOT_FALL, course: "Bio" } });
    invalidated = [];
    const original = QueryClient.prototype.invalidateQueries;
    vi.spyOn(QueryClient.prototype, "invalidateQueries").mockImplementation(function (
      this: QueryClient,
      ...args: Parameters<QueryClient["invalidateQueries"]>
    ) {
      invalidated.push(JSON.stringify(args[0]?.queryKey));
      return original.apply(this, args);
    });
  });
  afterEach(() => {
    setJobFollowUpTimeoutForTests(null);
    vi.restoreAllMocks();
    clearTauriMocks();
  });

  it("a job's class refreshes when it ends, not after another class's slow study job start", async () => {
    await renderBridge((args) => {
      const a = (args ?? {}) as Record<string, unknown>;
      return a.course === "Bio"
        ? new Promise((resolve) => setTimeout(() => resolve("flashcards-Bio"), 1500))
        : answerStudyJob(args);
    });
    startTwoClassUpdates();
    invalidated = [];

    const started = Date.now();
    await emit("arbor://job-finished", finished("up-bio", "update"));
    await emit("arbor://job-finished", finished("up-chem", "update"));

    await waitFor(() => expect(invalidated).toContain(chemDigests), { timeout: 400 });
    expect(Date.now() - started).toBeLessThan(500);
    // The chain itself still waits its turn: Chem's flashcards follow Bio's.
    await waitFor(() => expect(studyCalls()).toEqual(["flashcards:Bio", "flashcards:Chem"]), {
      timeout: 3000,
    });
  });

  it("a study job start that never answers gives up its turn so later jobs still chain", async () => {
    setJobFollowUpTimeoutForTests(300);
    await renderBridge((args) => {
      const a = (args ?? {}) as Record<string, unknown>;
      return a.course === "Bio" ? new Promise(() => undefined) : answerStudyJob(args);
    });
    startTwoClassUpdates();
    invalidated = [];

    await emit("arbor://job-finished", finished("up-bio", "update"));
    await emit("arbor://job-finished", finished("up-chem", "update"));

    await waitFor(() => expect(invalidated).toContain(chemDigests), { timeout: 400 });
    await waitFor(() => expect(studyCalls()).toContain("flashcards:Chem"), { timeout: 2000 });
    expect(
      useJobStore.getState().lines.some((line) => line.includes("took too long")),
    ).toBe(true);

    // Chem's chain still ends in its own quiz.
    await emit("arbor://job-finished", finished("flashcards-Chem", "generate"));
    await waitFor(() => expect(quizzes()).toEqual(["quiz:Chem"]));
  });
});

describe("jobs the Update chains by itself", () => {
  beforeEach(() => {
    resetSuppressWatchForTests();
    resetAuthRefreshForTests();
    resetJobStoreForTests();
    resetSyncUiStoreForTests();
    setJobFollowUpTimeoutForTests(null);
    useUiStore.setState({ lastCourse: { root: FIXTURE_ROOT_FALL, course: "Bio" } });
  });
  afterEach(() => {
    setJobFollowUpTimeoutForTests(null);
    clearTauriMocks();
  });

  const userFlashcardsJob = (course: string, status: "queued" | "running" = "queued") =>
    useJobStore.getState().start(`user-fc-${course}`, {
      skill: "flashcards",
      label: "Generating flashcards",
      root: FIXTURE_ROOT_FALL,
      course,
      status,
    });

  // C13 (council P4 r2, probe P1)
  it("starts no second flashcards job for a class whose own flashcards job is live, and the quiz follows that job", async () => {
    await renderBridge();
    useJobStore.getState().start("up-bio", { isUpdate: true, root: FIXTURE_ROOT_FALL, course: "Bio" });
    // Study buttons stay enabled during a digest (I10): the user queued Bio's flashcards.
    userFlashcardsJob("Bio");

    await emit("arbor://job-finished", finished("up-bio", "update"));
    await new Promise((resolve) => setTimeout(resolve, 200));
    expect(studyCalls()).toEqual([]);
    expect(quizzes()).toEqual([]);

    await emit("arbor://job-finished", finished("user-fc-Bio", "generate"));
    await waitFor(() => expect(quizzes()).toEqual(["quiz:Bio"]));
    expect(studyCalls()).toEqual(["quiz:Bio"]);
  });

  it("a running flashcards job of the class blocks the auto start too, and a failed one starts no quiz", async () => {
    await renderBridge();
    useJobStore.getState().start("up-bio", { isUpdate: true, root: FIXTURE_ROOT_FALL, course: "Bio" });
    userFlashcardsJob("Bio", "running");

    await emit("arbor://job-finished", finished("up-bio", "update"));
    await new Promise((resolve) => setTimeout(resolve, 150));
    expect(studyCalls()).toEqual([]);

    await emit("arbor://job-finished", finished("user-fc-Bio", "generate", "failed"));
    await new Promise((resolve) => setTimeout(resolve, 150));
    expect(studyCalls()).toEqual([]);
  });

  it("another class's live flashcards job does not stop this class's auto flashcards", async () => {
    await renderBridge();
    useJobStore.getState().start("up-bio", { isUpdate: true, root: FIXTURE_ROOT_FALL, course: "Bio" });
    userFlashcardsJob("Chem");

    await emit("arbor://job-finished", finished("up-bio", "update"));
    await waitFor(() => expect(studyCalls()).toEqual(["flashcards:Bio"]));
  });

  it("starts no auto quiz while the class already has a live quiz job, after the auto flashcards", async () => {
    await renderBridge();
    useJobStore.getState().start("up-bio", { isUpdate: true, root: FIXTURE_ROOT_FALL, course: "Bio" });
    await emit("arbor://job-finished", finished("up-bio", "update"));
    await waitFor(() => expect(studyCalls()).toEqual(["flashcards:Bio"]));
    useJobStore.getState().start("user-quiz-Bio", {
      skill: "quiz",
      label: "Generating quiz",
      root: FIXTURE_ROOT_FALL,
      course: "Bio",
      status: "queued",
    });

    await emit("arbor://job-finished", finished("flashcards-Bio", "generate"));
    await new Promise((resolve) => setTimeout(resolve, 200));
    expect(quizzes()).toEqual([]);
  });

  it("starts no auto quiz straight after the Update while the class already has a live quiz job", async () => {
    await renderBridge(answerStudyJob, { flashcards: false, quiz: true });
    useJobStore.getState().start("up-bio", { isUpdate: true, root: FIXTURE_ROOT_FALL, course: "Bio" });
    useJobStore.getState().start("user-quiz-Bio", {
      skill: "quiz",
      label: "Generating quiz",
      root: FIXTURE_ROOT_FALL,
      course: "Bio",
      status: "running",
    });

    await emit("arbor://job-finished", finished("up-bio", "update"));
    await new Promise((resolve) => setTimeout(resolve, 200));
    expect(studyCalls()).toEqual([]);
  });

  // C10 (council P4 r2, Opus probe P2 and Sonnet probe c10)
  it("a partly failed Update still reads Last update failed after its sibling's auto flashcards end", async () => {
    await renderBridge(answerStudyJob, { flashcards: true, quiz: false });
    startTwoClassUpdates();
    await emit("arbor://job-finished", finished("up-bio", "update", "failed"));
    await emit("arbor://job-finished", finished("up-chem", "update"));
    await waitFor(() => expect(studyCalls()).toEqual(["flashcards:Chem"]));
    await waitFor(() => expect(useJobStore.getState().jobs["flashcards-Chem"]).toBeDefined());
    expect(useJobStore.getState().jobs["flashcards-Chem"]?.trigger).toBe("auto");
    expect(standingFailure(useJobStore.getState(), FIXTURE_ROOT_FALL)?.id).toBe("up-bio");

    await emit("arbor://job-finished", finished("flashcards-Chem", "generate"));
    await waitFor(() => expect(useJobStore.getState().lastFinishedJobId).toBe("flashcards-Chem"));
    const state = useJobStore.getState();
    const failure = standingFailure(state, FIXTURE_ROOT_FALL);
    const pill = libraryStatus({
      desktop: true,
      hasRoot: true,
      liveJobs: [],
      libraryNameOf: () => null,
      conflictedRoots: [],
      lastFinishedStatus: state.lastFinishedStatus,
      lastFinishedJobId: state.lastFinishedJobId,
      finishedElsewhere: false,
      latestJob: null,
      standingFailure: failure ? { id: failure.id, kind: failure.kind, skill: failure.skill } : null,
      nowMs: Date.now(),
    });
    expect(pill).toEqual({ variant: "failed", label: "Last update failed", jobId: "up-bio" });
  });

  // C12 (council P4 r2, Opus probe P3 and Sonnet probe late)
  it("a flashcards start that answers after the follow-up bound still gets its quiz", async () => {
    setJobFollowUpTimeoutForTests(100);
    await renderBridge((args) => {
      const a = (args ?? {}) as Record<string, unknown>;
      return a.skill === "flashcards"
        ? new Promise((resolve) => setTimeout(() => resolve("flashcards-Bio"), 400))
        : answerStudyJob(args);
    });
    useJobStore.getState().start("up-bio", { isUpdate: true, root: FIXTURE_ROOT_FALL, course: "Bio" });

    await emit("arbor://job-finished", finished("up-bio", "update"));
    await waitFor(() => expect(studyCalls()).toContain("flashcards:Bio"));
    await waitFor(() =>
      expect(useJobStore.getState().jobs["flashcards-Bio"]).toBeDefined(),
    );
    await new Promise((resolve) => setTimeout(resolve, 100));

    await emit("arbor://job-finished", finished("flashcards-Bio", "generate"));
    await waitFor(() => expect(quizzes()).toEqual(["quiz:Bio"]));
  });

  it("a late answer adds its quiz wait without undoing the wait another class registered meanwhile", async () => {
    setJobFollowUpTimeoutForTests(100);
    await renderBridge((args) => {
      const a = (args ?? {}) as Record<string, unknown>;
      return a.skill === "flashcards" && a.course === "Bio"
        ? new Promise((resolve) => setTimeout(() => resolve("flashcards-Bio"), 400))
        : answerStudyJob(args);
    });
    startTwoClassUpdates();

    await emit("arbor://job-finished", finished("up-bio", "update"));
    await emit("arbor://job-finished", finished("up-chem", "update"));
    // Chem's follow-up ran after Bio's gave up; Bio's answer lands later still.
    await waitFor(() => expect(useJobStore.getState().jobs["flashcards-Chem"]).toBeDefined());
    await waitFor(() => expect(useJobStore.getState().jobs["flashcards-Bio"]).toBeDefined(), {
      timeout: 2000,
    });
    await new Promise((resolve) => setTimeout(resolve, 100));

    await emit("arbor://job-finished", finished("flashcards-Bio", "generate"));
    await emit("arbor://job-finished", finished("flashcards-Chem", "generate"));
    await waitFor(() => expect(quizzes()).toEqual(["quiz:Bio", "quiz:Chem"]));
    await new Promise((resolve) => setTimeout(resolve, 150));
    expect(quizzes()).toEqual(["quiz:Bio", "quiz:Chem"]);
  });

  it("a late answer for a class that a newer chain already waits on is dropped and the log names the class", async () => {
    setJobFollowUpTimeoutForTests(100);
    let flashcardsCalls = 0;
    await renderBridge((args) => {
      const a = (args ?? {}) as Record<string, unknown>;
      if (a.skill !== "flashcards") {
        return answerStudyJob(args);
      }
      flashcardsCalls += 1;
      return flashcardsCalls === 1
        ? new Promise((resolve) => setTimeout(() => resolve("fc-old"), 500))
        : "fc-new";
    });
    useJobStore.getState().start("up-bio", { isUpdate: true, root: FIXTURE_ROOT_FALL, course: "Bio" });
    await emit("arbor://job-finished", finished("up-bio", "update"));
    await waitFor(() =>
      expect(
        useJobStore.getState().lines.some((line) => line.includes("took too long")),
      ).toBe(true),
    );
    // A second Update of Bio ends meanwhile; its chain's wait registers first.
    useJobStore.getState().start("up-bio-2", { isUpdate: true, root: FIXTURE_ROOT_FALL, course: "Bio" });
    await emit("arbor://job-finished", finished("up-bio-2", "update"));
    await waitFor(() => expect(useJobStore.getState().jobs["fc-new"]).toBeDefined());

    await waitFor(
      () =>
        expect(
          useJobStore
            .getState()
            .lines.some((line) => line.includes("Auto quiz for Bio dropped")),
        ).toBe(true),
      { timeout: 2000 },
    );

    await emit("arbor://job-finished", finished("fc-new", "generate"));
    await waitFor(() => expect(quizzes()).toEqual(["quiz:Bio"]));
    await emit("arbor://job-finished", finished("fc-old", "generate"));
    await new Promise((resolve) => setTimeout(resolve, 150));
    expect(quizzes()).toEqual(["quiz:Bio"]);
  });
  // C18 (council P4 r3, Opus probe zz-probe-c12): a handler in flight when a late answer lands.
  it("a late answer's quiz wait survives a handler that was in flight when it landed", async () => {
    setJobFollowUpTimeoutForTests(300);
    await renderBridge((args) => {
      const a = (args ?? {}) as Record<string, unknown>;
      if (a.skill === "flashcards" && a.course === "Bio") {
        // Answers at ~450 ms: after Bio's bound (300) and while Chem's start (300..~550) is open.
        return new Promise((resolve) => setTimeout(() => resolve("flashcards-Bio"), 450));
      }
      if (a.skill === "flashcards" && a.course === "Chem") {
        return new Promise((resolve) => setTimeout(() => resolve("flashcards-Chem"), 250));
      }
      return answerStudyJob(args);
    });
    startTwoClassUpdates();

    await emit("arbor://job-finished", finished("up-bio", "update"));
    await emit("arbor://job-finished", finished("up-chem", "update"));
    await waitFor(() => expect(useJobStore.getState().jobs["flashcards-Bio"]).toBeDefined(), {
      timeout: 2000,
    });
    await waitFor(() => expect(useJobStore.getState().jobs["flashcards-Chem"]).toBeDefined(), {
      timeout: 2000,
    });
    await new Promise((resolve) => setTimeout(resolve, 150));

    await emit("arbor://job-finished", finished("flashcards-Bio", "generate"));
    await emit("arbor://job-finished", finished("flashcards-Chem", "generate"));
    await waitFor(() => expect(quizzes()).toEqual(["quiz:Bio", "quiz:Chem"]));
    await new Promise((resolve) => setTimeout(resolve, 150));
    expect(quizzes()).toEqual(["quiz:Bio", "quiz:Chem"]);
  });

  // C17 (council P4 r3, Sonnet probe-race): the chained job ends before its start call answers.
  it("a partly failed Update still reads Last update failed when the chained job ends before its start call answers", async () => {
    await renderBridge(
      () => new Promise((resolve) => setTimeout(() => resolve("flashcards-Chem"), 300)),
      { flashcards: true, quiz: false },
    );
    startTwoClassUpdates();
    await emit("arbor://job-finished", finished("up-bio", "update", "failed"));
    await emit("arbor://job-finished", finished("up-chem", "update"));
    await waitFor(() => expect(studyCalls()).toEqual(["flashcards:Chem"]));
    // The backend's queued, started and finished events for the chained job beat the IPC answer.
    const chained = {
      job_id: "flashcards-Chem",
      root: FIXTURE_ROOT_FALL,
      course: "Chem",
      kind: "study",
      trigger: "study",
    };
    await emit("arbor://job-queued", chained);
    await emit("arbor://job-started", chained);
    await emit("arbor://job-finished", finished("flashcards-Chem", "generate"));
    expect(useJobStore.getState().jobs["flashcards-Chem"]?.status).toBe("done");

    await waitFor(() =>
      expect(useJobStore.getState().jobs["flashcards-Chem"]?.trigger).toBe("auto"),
    );
    expect(standingFailure(useJobStore.getState(), FIXTURE_ROOT_FALL)?.id).toBe("up-bio");
  });
});
