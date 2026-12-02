import { beforeEach, describe, expect, it } from "vitest";

import { JOB_START_LABEL } from "~/domain/job-labels";
import {
  applyWorkerEventToJobProgress,
  jobForClass,
  liveJobs,
  queuedJobs,
  resetJobStoreForRootSwitch,
  resetJobStoreForTests,
  runningJobs,
  standingFailure,
  useJobStore,
} from "~/stores/job-store";
import { useUiStore } from "~/stores/ui-store";

const ROOT_A = "/k/fall";
const ROOT_B = "/k/spring";

function finished(jobId: string, status: string, root = ROOT_A) {
  return {
    job_id: jobId,
    status,
    summary: null,
    root,
    operation: "update" as const,
  };
}

describe("job-store", () => {
  beforeEach(() => {
    resetJobStoreForTests();
    useUiStore.setState({ logOpen: false });
  });

  it("caps the ring buffer at 5000 lines", () => {
    for (let i = 0; i < 5005; i += 1) {
      useJobStore.getState().append(`line-${i}`);
    }
    expect(useJobStore.getState().lines).toHaveLength(5000);
    expect(useJobStore.getState().lines[0]).toBe("line-5");
  });

  it("increments unread only while the log is closed", () => {
    useJobStore.getState().append("one");
    expect(useJobStore.getState().unread).toBe(1);
    useUiStore.setState({ logOpen: true });
    useJobStore.getState().append("two");
    expect(useJobStore.getState().unread).toBe(1);
    useJobStore.getState().markRead();
    expect(useJobStore.getState().unread).toBe(0);
  });

  it("does not toggle logOpen", () => {
    useJobStore.getState().append("event");
    expect(useUiStore.getState().logOpen).toBe(false);
  });

  it("start tracks a job under its id with its library, class, kind, trigger and label", () => {
    useJobStore.getState().start("job-1", {
      isUpdate: true,
      label: JOB_START_LABEL.update,
      root: ROOT_A,
      course: "Bio",
      trigger: "watch",
    });
    expect(useJobStore.getState().jobs["job-1"]).toEqual({
      id: "job-1",
      root: ROOT_A,
      course: "Bio",
      kind: "update",
      trigger: "watch",
      status: "running",
      step: null,
      label: JOB_START_LABEL.update,
      progress: null,
      lines: [],
      skill: null,
      startedAt: 1,
      endedAt: null,
    });
  });

  it("a study job keeps the skill it was started for, and a later start call fills it in", () => {
    const store = useJobStore.getState();
    store.start("fc", { root: ROOT_A, course: "Bio", skill: "flashcards" });
    expect(useJobStore.getState().jobs["fc"]?.skill).toBe("flashcards");
    // The job-queued event can create the entry first, without a skill; the start call adds it.
    store.start("quiz", { kind: "study", root: ROOT_A, course: "Bio", status: "queued" });
    expect(useJobStore.getState().jobs["quiz"]?.skill).toBeNull();
    store.start("quiz", { root: ROOT_A, course: "Bio", skill: "quiz" });
    expect(useJobStore.getState().jobs["quiz"]?.skill).toBe("quiz");
  });

  it("a job started without isUpdate is a study job", () => {
    useJobStore.getState().start("job-1", { label: JOB_START_LABEL.flashcards, root: ROOT_A });
    expect(useJobStore.getState().jobs["job-1"]?.kind).toBe("study");
  });

  it("tracks two jobs independently and lets them finish out of order", () => {
    const store = useJobStore.getState();
    store.start("bio", { isUpdate: true, root: ROOT_A, course: "Bio" });
    store.start("chem", { isUpdate: true, root: ROOT_A, course: "Chem" });
    expect(runningJobs(useJobStore.getState()).map((j) => j.id)).toEqual(["bio", "chem"]);

    // The job that started second finishes first.
    useJobStore.getState().finish(finished("chem", "succeeded"));
    let state = useJobStore.getState();
    expect(state.jobs["chem"]?.status).toBe("done");
    expect(state.jobs["bio"]?.status).toBe("running");
    expect(runningJobs(state).map((j) => j.id)).toEqual(["bio"]);

    useJobStore.getState().finish(finished("bio", "failed"));
    state = useJobStore.getState();
    expect(state.jobs["bio"]?.status).toBe("failed");
    expect(state.jobs["chem"]?.status).toBe("done");
    expect(runningJobs(state)).toEqual([]);
    expect(state.lastFinishedJobId).toBe("bio");
    expect(state.lastFinishedStatus).toBe("failed");
  });

  it("maps a finished job's status: succeeded is done, cancelled stays cancelled, anything else failed", () => {
    const store = useJobStore.getState();
    store.start("a", { root: ROOT_A });
    store.start("b", { root: ROOT_A });
    store.start("c", { root: ROOT_A });
    store.finish(finished("a", "succeeded"));
    store.finish(finished("b", "cancelled"));
    store.finish(finished("c", "failed"));
    const { jobs } = useJobStore.getState();
    expect([jobs["a"]?.status, jobs["b"]?.status, jobs["c"]?.status]).toEqual([
      "done",
      "cancelled",
      "failed",
    ]);
  });

  it("finish clears the step and progress of the job it ends and no other job's", () => {
    const store = useJobStore.getState();
    store.start("bio", { isUpdate: true, root: ROOT_A });
    store.start("chem", { isUpdate: true, root: ROOT_A });
    applyWorkerEventToJobProgress({ type: "source_started", index: 1, total: 4 }, "bio");
    applyWorkerEventToJobProgress({ type: "source_started", index: 3, total: 5 }, "chem");
    store.setStep("bio", "Bio");
    store.setStep("chem", "Chem");

    store.finish(finished("bio", "succeeded"));

    const { jobs } = useJobStore.getState();
    expect(jobs["bio"]?.progress).toBeNull();
    expect(jobs["bio"]?.step).toBeNull();
    expect(jobs["chem"]?.progress).toEqual({ index: 3, total: 5 });
    expect(jobs["chem"]?.step).toBe("Chem");
  });

  it("finishing a job the store never tracked records it as the last finished job and keeps no entry", () => {
    useJobStore.getState().finish(finished("unknown", "failed", ROOT_B));
    const state = useJobStore.getState();
    expect(state.jobs["unknown"]).toBeUndefined();
    expect(state.endedJobIds).toContain("unknown");
    expect(state.lastFinishedJobId).toBe("unknown");
    expect(state.lastFinishedStatus).toBe("failed");
    expect(state.lastFinishedRoot).toBe(ROOT_B);
  });

  it("a start for a job that already ended, before the store ever saw it, tracks nothing", () => {
    // The job-finished event beat the start_update answer: the later start must not revive it.
    useJobStore.getState().finish(finished("job-fast", "failed"));
    useJobStore
      .getState()
      .start("job-fast", { isUpdate: true, root: ROOT_A, status: "queued" });

    const state = useJobStore.getState();
    expect(state.jobs["job-fast"]).toBeUndefined();
    expect(liveJobs(state)).toEqual([]);
    expect(state.lastFinishedJobId).toBe("job-fast");
  });

  it("a late job-queued or job-started event for an ended job does not bring it back", () => {
    useJobStore.getState().finish(finished("job-gone", "succeeded"));
    useJobStore.getState().start("job-gone", { kind: "update", root: ROOT_A, status: "running" });
    useJobStore.getState().start("job-gone", { kind: "update", root: ROOT_A, status: "queued" });
    expect(liveJobs(useJobStore.getState())).toEqual([]);
  });

  it("a job whose finished entry was trimmed away is still not revived by a late start", () => {
    const store = useJobStore.getState();
    store.start("job-old", { isUpdate: true, root: ROOT_A });
    store.finish(finished("job-old", "succeeded"));
    for (let i = 0; i < 35; i += 1) {
      store.start(`job-kept-${i}`, { isUpdate: true, root: ROOT_A });
      store.finish(finished(`job-kept-${i}`, "succeeded"));
    }
    expect(useJobStore.getState().jobs["job-old"]).toBeUndefined();

    store.start("job-old", { isUpdate: true, root: ROOT_A, status: "queued" });

    expect(liveJobs(useJobStore.getState())).toEqual([]);
  });

  it("remembers only the most recent ended job ids, so the memory stays bounded", () => {
    const store = useJobStore.getState();
    for (let i = 0; i < 250; i += 1) {
      store.finish(finished(`job-${i}`, "succeeded"));
    }
    expect(useJobStore.getState().endedJobIds).toHaveLength(200);
    expect(useJobStore.getState().endedJobIds.at(-1)).toBe("job-249");

    // The newest are remembered; the oldest has aged out and is treated as a new job again.
    store.start("job-249", { isUpdate: true, root: ROOT_A });
    expect(liveJobs(useJobStore.getState())).toEqual([]);
    store.start("job-0", { isUpdate: true, root: ROOT_A });
    expect(liveJobs(useJobStore.getState()).map((j) => j.id)).toEqual(["job-0"]);
  });

  it("switching library keeps the ended ids, so a start answering after the switch is ignored", () => {
    useJobStore.getState().finish(finished("job-fast", "failed"));
    resetJobStoreForRootSwitch();
    useJobStore.getState().start("job-fast", { isUpdate: true, root: ROOT_A, status: "queued" });
    expect(liveJobs(useJobStore.getState())).toEqual([]);
  });

  it("a queued job becomes running when it starts, and a late queued event never takes it back", () => {
    const store = useJobStore.getState();
    store.start("later", { isUpdate: true, root: ROOT_A, course: "Bio", status: "queued" });
    expect(queuedJobs(useJobStore.getState()).map((j) => j.id)).toEqual(["later"]);
    expect(runningJobs(useJobStore.getState())).toEqual([]);

    store.start("later", { isUpdate: true, root: ROOT_A, course: "Bio", status: "running" });
    expect(useJobStore.getState().jobs["later"]?.status).toBe("running");

    store.start("later", { isUpdate: true, root: ROOT_A, course: "Bio", status: "queued" });
    expect(useJobStore.getState().jobs["later"]?.status).toBe("running");
  });

  it("a finished job is not brought back by a late started event", () => {
    const store = useJobStore.getState();
    store.start("quick", { isUpdate: true, root: ROOT_A });
    store.finish(finished("quick", "succeeded"));
    store.start("quick", { isUpdate: true, root: ROOT_A, status: "running" });
    expect(useJobStore.getState().jobs["quick"]?.status).toBe("done");
  });

  it("starting a known job again keeps its progress and fills in what the first start did not know", () => {
    const store = useJobStore.getState();
    store.start("bio", { isUpdate: true, root: ROOT_A });
    applyWorkerEventToJobProgress({ type: "source_started", index: 2, total: 3 }, "bio");
    store.start("bio", { isUpdate: true, root: ROOT_A, course: "Bio", trigger: "manual" });
    const entry = useJobStore.getState().jobs["bio"];
    expect(entry?.progress).toEqual({ index: 2, total: 3 });
    expect(entry?.course).toBe("Bio");
    expect(entry?.trigger).toBe("manual");
  });

  it("tracks Updating N of M per job from planned and source_started", () => {
    const store = useJobStore.getState();
    store.start("bio", { isUpdate: true, root: ROOT_A });
    store.start("chem", { isUpdate: true, root: ROOT_A });

    applyWorkerEventToJobProgress({ type: "planned", total: 3 }, "bio");
    expect(useJobStore.getState().jobs["bio"]?.progress).toEqual({ index: 0, total: 3 });
    expect(useJobStore.getState().jobs["chem"]?.progress).toBeNull();

    applyWorkerEventToJobProgress({ type: "source_started", index: 2, total: 3 }, "bio");
    applyWorkerEventToJobProgress({ type: "source_started", index: 1, total: 6 }, "chem");
    applyWorkerEventToJobProgress({ type: "stage", stage: "generate" }, "bio");
    expect(useJobStore.getState().jobs["bio"]?.progress).toEqual({ index: 2, total: 3 });
    expect(useJobStore.getState().jobs["chem"]?.progress).toEqual({ index: 1, total: 6 });
  });

  it("progress for a job that is not running, or not known, is ignored", () => {
    useJobStore.getState().start("later", { isUpdate: true, root: ROOT_A, status: "queued" });
    applyWorkerEventToJobProgress({ type: "planned", total: 3 }, "later");
    applyWorkerEventToJobProgress({ type: "planned", total: 3 }, "nobody");
    expect(useJobStore.getState().jobs["later"]?.progress).toBeNull();
    expect(Object.keys(useJobStore.getState().jobs)).toEqual(["later"]);
  });

  it("progress with no job id goes to the only running job, and to none when several run", () => {
    const store = useJobStore.getState();
    store.start("solo", { isUpdate: true, root: ROOT_A });
    applyWorkerEventToJobProgress({ type: "planned", total: 2 });
    expect(useJobStore.getState().jobs["solo"]?.progress).toEqual({ index: 0, total: 2 });

    store.start("second", { isUpdate: true, root: ROOT_A });
    applyWorkerEventToJobProgress({ type: "source_started", index: 2, total: 2 });
    expect(useJobStore.getState().jobs["solo"]?.progress).toEqual({ index: 0, total: 2 });
    expect(useJobStore.getState().jobs["second"]?.progress).toBeNull();
  });

  it("routes progress lines to the job they came from and to the shared log", () => {
    const store = useJobStore.getState();
    store.start("bio", { isUpdate: true, root: ROOT_A });
    store.start("chem", { isUpdate: true, root: ROOT_A });

    store.appendBatch(["  • week1.pdf"], "bio");
    store.appendBatch(["  • lab2.pdf", "    ✓ lab2.md"], "chem");
    store.append("Folder watch detected 1 file(s) to process.");

    const state = useJobStore.getState();
    expect(state.jobs["bio"]?.lines).toEqual(["  • week1.pdf"]);
    expect(state.jobs["chem"]?.lines).toEqual(["  • lab2.pdf", "    ✓ lab2.md"]);
    expect(state.lines).toEqual([
      "  • week1.pdf",
      "  • lab2.pdf",
      "    ✓ lab2.md",
      "Folder watch detected 1 file(s) to process.",
    ]);
  });

  it("a line for a job the store does not track still reaches the shared log", () => {
    useJobStore.getState().appendBatch(["stray"], "nobody");
    expect(useJobStore.getState().lines).toEqual(["stray"]);
    expect(Object.keys(useJobStore.getState().jobs)).toEqual([]);
  });

  it("jobForClass finds the live job of one class in one library", () => {
    const store = useJobStore.getState();
    store.start("bio", { isUpdate: true, root: ROOT_A, course: "Bio" });
    store.start("bio-queued", { isUpdate: true, root: ROOT_B, course: "Bio", status: "queued" });
    store.start("chem-done", { isUpdate: true, root: ROOT_A, course: "Chem" });
    store.finish(finished("chem-done", "succeeded"));

    const state = useJobStore.getState();
    expect(jobForClass(state, ROOT_A, "Bio")?.id).toBe("bio");
    expect(jobForClass(state, ROOT_B, "Bio")?.id).toBe("bio-queued");
    expect(jobForClass(state, ROOT_A, "Chem")).toBeUndefined();
    expect(jobForClass(state, ROOT_A, "Physics")).toBeUndefined();
    expect(liveJobs(state).map((j) => j.id)).toEqual(["bio", "bio-queued"]);
  });

  describe("standingFailure", () => {
    it("a sibling that ends after the failed job does not replace the failure", () => {
      // One Update, two class jobs: Bio fails, then Chem succeeds.
      const store = useJobStore.getState();
      store.start("up-bio", { isUpdate: true, root: ROOT_A, course: "Bio" });
      store.start("up-chem", { isUpdate: true, root: ROOT_A, course: "Chem" });
      store.finish(finished("up-bio", "failed"));
      store.finish(finished("up-chem", "succeeded"));
      expect(standingFailure(useJobStore.getState(), ROOT_A)?.id).toBe("up-bio");
    });

    it("a job that starts after the failed one ended replaces it, whatever its own end", () => {
      const store = useJobStore.getState();
      store.start("up-bio", { isUpdate: true, root: ROOT_A, course: "Bio" });
      store.finish(finished("up-bio", "failed"));
      store.start("up-bio-2", { isUpdate: true, root: ROOT_A, course: "Bio" });
      expect(standingFailure(useJobStore.getState(), ROOT_A)).toBeUndefined();
      store.finish(finished("up-bio-2", "cancelled"));
      expect(standingFailure(useJobStore.getState(), ROOT_A)).toBeUndefined();
    });

    it("a newer failure replaces an older one, and a job of another library says nothing here", () => {
      const store = useJobStore.getState();
      store.start("a1", { isUpdate: true, root: ROOT_A, course: "Bio" });
      store.start("a2", { isUpdate: true, root: ROOT_A, course: "Chem" });
      store.start("b1", { isUpdate: true, root: ROOT_B, course: "Bio" });
      store.finish(finished("a1", "failed"));
      store.finish(finished("b1", "succeeded", ROOT_B));
      store.finish(finished("a2", "failed"));
      expect(standingFailure(useJobStore.getState(), ROOT_A)?.id).toBe("a2");
      expect(standingFailure(useJobStore.getState(), ROOT_B)).toBeUndefined();
    });

    it("a cancelled job is no failure", () => {
      const store = useJobStore.getState();
      store.start("c1", { isUpdate: true, root: ROOT_A, course: "Bio" });
      store.finish(finished("c1", "cancelled"));
      expect(standingFailure(useJobStore.getState(), ROOT_A)).toBeUndefined();
    });

    describe("after a partly failed Update chained study jobs of its own (C10)", () => {
      function partlyFailedUpdate() {
        const store = useJobStore.getState();
        store.start("up-bio", { isUpdate: true, root: ROOT_A, course: "Bio" });
        store.start("up-chem", { isUpdate: true, root: ROOT_A, course: "Chem" });
        store.finish(finished("up-bio", "failed"));
        store.finish(finished("up-chem", "succeeded"));
      }

      it("a study job the bridge chained does not replace the failure, queued, running or ended", () => {
        partlyFailedUpdate();
        const store = useJobStore.getState();
        store.start("fc-chem", {
          skill: "flashcards",
          root: ROOT_A,
          course: "Chem",
          trigger: "auto",
          status: "queued",
        });
        expect(standingFailure(useJobStore.getState(), ROOT_A)?.id).toBe("up-bio");
        store.start("fc-chem", { root: ROOT_A, course: "Chem", status: "running" });
        expect(standingFailure(useJobStore.getState(), ROOT_A)?.id).toBe("up-bio");
        store.finish(finished("fc-chem", "succeeded"));
        expect(standingFailure(useJobStore.getState(), ROOT_A)?.id).toBe("up-bio");
      });

      it("a chained job a job-queued event created first is still marked auto when its start call answers", () => {
        partlyFailedUpdate();
        const store = useJobStore.getState();
        // The event names the trigger the scheduler knows (`study`), then the bridge's own call
        // says it chained the job itself.
        store.start("fc-chem", { root: ROOT_A, course: "Chem", trigger: "study", status: "queued" });
        store.start("fc-chem", { skill: "flashcards", root: ROOT_A, course: "Chem", trigger: "auto" });
        expect(useJobStore.getState().jobs["fc-chem"]?.trigger).toBe("auto");
        expect(standingFailure(useJobStore.getState(), ROOT_A)?.id).toBe("up-bio");
      });

      it("a study job the user started after it replaces the failure", () => {
        partlyFailedUpdate();
        const store = useJobStore.getState();
        store.start("fc-chem", { skill: "flashcards", root: ROOT_A, course: "Chem", trigger: "auto" });
        store.start("quiz-bio", { skill: "quiz", root: ROOT_A, course: "Bio", status: "queued" });
        expect(standingFailure(useJobStore.getState(), ROOT_A)).toBeUndefined();
      });

      it("a new Update replaces the failure even with chained jobs around", () => {
        partlyFailedUpdate();
        const store = useJobStore.getState();
        store.start("fc-chem", { skill: "flashcards", root: ROOT_A, course: "Chem", trigger: "auto" });
        store.start("up-bio-2", { isUpdate: true, root: ROOT_A, course: "Bio", trigger: "manual" });
        expect(standingFailure(useJobStore.getState(), ROOT_A)).toBeUndefined();
      });

      it("a chained job that itself fails stands as the failure", () => {
        partlyFailedUpdate();
        const store = useJobStore.getState();
        store.start("fc-chem", { skill: "flashcards", root: ROOT_A, course: "Chem", trigger: "auto" });
        store.finish(finished("fc-chem", "failed"));
        expect(standingFailure(useJobStore.getState(), ROOT_A)?.id).toBe("fc-chem");
      });

      // C17 (council P4 r3, Sonnet probe-race): the chained job ended before its start answered.
      it("a start call that answers after the chained job ended still lands the auto mark, and nothing else", () => {
        partlyFailedUpdate();
        const store = useJobStore.getState();
        store.start("fc-chem", { root: ROOT_A, course: "Chem", trigger: "study", status: "queued" });
        store.finish({ ...finished("fc-chem", "succeeded"), operation: "generate" });
        const ended = useJobStore.getState().jobs["fc-chem"]!;
        expect(ended.trigger).toBe("study");
        expect(standingFailure(useJobStore.getState(), ROOT_A)).toBeUndefined();

        store.start("fc-chem", {
          label: JOB_START_LABEL.flashcards,
          skill: "flashcards",
          trigger: "auto",
          root: ROOT_A,
          course: "Chem",
          status: "queued",
        });

        const marked = useJobStore.getState().jobs["fc-chem"]!;
        expect(marked).toEqual({ ...ended, trigger: "auto" });
        expect(standingFailure(useJobStore.getState(), ROOT_A)?.id).toBe("up-bio");
      });

      it("a start call for an ended job that is not auto changes nothing", () => {
        partlyFailedUpdate();
        const before = useJobStore.getState();
        useJobStore.getState().start("up-bio", { isUpdate: true, root: ROOT_A, trigger: "manual" });
        expect(useJobStore.getState()).toBe(before);
      });
    });
  });

  it("reads a study job's skill from its start label when the caller names none", () => {
    const store = useJobStore.getState();
    store.start("fc", { label: JOB_START_LABEL.flashcards, root: ROOT_A, course: "Bio" });
    store.start("up", { isUpdate: true, label: JOB_START_LABEL.update, root: ROOT_A, course: "Bio" });
    expect(useJobStore.getState().jobs["fc"]?.skill).toBe("flashcards");
    expect(useJobStore.getState().jobs["up"]?.skill).toBeNull();
  });

  it("jobForClass can ask for one skill's live job of a class", () => {
    const store = useJobStore.getState();
    store.start("up", { isUpdate: true, root: ROOT_A, course: "Bio" });
    store.start("fc", { root: ROOT_A, course: "Bio", skill: "flashcards", status: "queued" });
    store.start("fc-chem", { root: ROOT_A, course: "Chem", skill: "flashcards" });
    store.start("fc-b", { root: ROOT_B, course: "Bio", skill: "flashcards" });
    store.start("done", { root: ROOT_A, course: "Bio", skill: "quiz" });
    store.finish(finished("done", "succeeded"));

    const state = useJobStore.getState();
    expect(jobForClass(state, ROOT_A, "Bio", "flashcards")?.id).toBe("fc");
    expect(jobForClass(state, ROOT_A, "Bio", "quiz")).toBeUndefined();
    expect(jobForClass(state, ROOT_A, "Bio", "concepts")).toBeUndefined();
    expect(jobForClass(state, ROOT_A, "Chem", "flashcards")?.id).toBe("fc-chem");
    expect(jobForClass(state, ROOT_A, "Physics", "flashcards")).toBeUndefined();
    // Without a skill it is still any live job of the class: the running one first.
    expect(jobForClass(state, ROOT_A, "Bio")?.id).toBe("up");
  });

  it("keeps running and queued jobs, and their progress, when the library is switched", () => {
    const store = useJobStore.getState();
    store.start("run", { isUpdate: true, label: JOB_START_LABEL.update, root: ROOT_A, course: "Bio" });
    store.start("wait", { isUpdate: true, root: ROOT_A, course: "Bio", status: "queued" });
    store.start("old", { isUpdate: true, root: ROOT_A, course: "Chem" });
    applyWorkerEventToJobProgress({ type: "source_started", index: 2, total: 3 }, "run");
    store.setStep("run", "Cell Biology");
    store.appendBatch(["  • week2.pdf"], "run");
    store.finish(finished("old", "failed"));

    resetJobStoreForRootSwitch();

    const state = useJobStore.getState();
    expect(state.jobs["run"]).toMatchObject({
      status: "running",
      progress: { index: 2, total: 3 },
      step: "Cell Biology",
      label: JOB_START_LABEL.update,
      root: ROOT_A,
      lines: ["  • week2.pdf"],
    });
    expect(state.jobs["wait"]?.status).toBe("queued");
    // The last-finished state is what resets; the finished entry stays for `standingFailure` (C20).
    expect(state.jobs["old"]?.status).toBe("failed");
    expect(state.lastFinishedJobId).toBeNull();
    expect(state.lastFinishedStatus).toBeNull();
    expect(state.lines).toEqual(["  • week2.pdf"]);
  });

  it("clears the log and the last-finished state on a library switch when no job is running or queued", () => {
    const store = useJobStore.getState();
    store.start("old", { isUpdate: true, root: ROOT_A });
    store.append("x");
    store.finish(finished("old", "failed"));
    resetJobStoreForRootSwitch();
    const state = useJobStore.getState();
    expect(state.lines).toEqual([]);
    expect(state.unread).toBe(0);
    expect(state.lastFinishedJobId).toBeNull();
    expect(state.lastFinishedStatus).toBeNull();
    expect(state.lastFinishedRoot).toBeNull();
  });

  // C20 (council P4 r3, Opus probe zz-probe-c10-switch)
  describe("finished jobs across a library switch", () => {
    function partlyFailedUpdateWithChainedFlashcards() {
      const store = useJobStore.getState();
      store.start("up-bio", { isUpdate: true, root: ROOT_A, course: "Bio" });
      store.start("up-chem", { isUpdate: true, root: ROOT_A, course: "Chem" });
      store.finish(finished("up-bio", "failed"));
      store.finish(finished("up-chem", "succeeded"));
      store.start("fc-chem", {
        skill: "flashcards",
        trigger: "auto",
        root: ROOT_A,
        course: "Chem",
        status: "queued",
      });
      store.finish({ ...finished("fc-chem", "succeeded"), operation: "generate" });
    }

    it("keeps the finished entries, so a failed Update still stands after A -> B -> A", () => {
      partlyFailedUpdateWithChainedFlashcards();
      expect(standingFailure(useJobStore.getState(), ROOT_A)?.id).toBe("up-bio");

      resetJobStoreForRootSwitch();
      resetJobStoreForRootSwitch();

      expect(Object.keys(useJobStore.getState().jobs).sort()).toEqual(["fc-chem", "up-bio", "up-chem"]);
      expect(standingFailure(useJobStore.getState(), ROOT_A)?.id).toBe("up-bio");
    });

    it("keeps the order the entries were read in, so a job started after the switch still replaces the failure", () => {
      partlyFailedUpdateWithChainedFlashcards();
      resetJobStoreForRootSwitch();
      const store = useJobStore.getState();
      store.start("up-bio-2", { isUpdate: true, root: ROOT_A, course: "Bio", trigger: "manual" });
      expect(standingFailure(useJobStore.getState(), ROOT_A)).toBeUndefined();
    });

    it("another library's kept failure says nothing about this one", () => {
      const store = useJobStore.getState();
      store.start("b-up", { isUpdate: true, root: ROOT_B, course: "Bio" });
      store.finish(finished("b-up", "failed", ROOT_B));
      resetJobStoreForRootSwitch();
      expect(standingFailure(useJobStore.getState(), ROOT_A)).toBeUndefined();
      expect(standingFailure(useJobStore.getState(), ROOT_B)?.id).toBe("b-up");
    });

    it("keeps no more than the most recent finished jobs through any number of switches", () => {
      const store = useJobStore.getState();
      for (let i = 0; i < 60; i += 1) {
        store.start(`j${i}`, { isUpdate: true, root: ROOT_A });
        store.finish(finished(`j${i}`, "succeeded"));
        resetJobStoreForRootSwitch();
      }
      expect(Object.keys(useJobStore.getState().jobs).length).toBeLessThanOrEqual(30);
    });

    it("keeps the ended ids, so a start answering after the switch still does not revive its job", () => {
      useJobStore.getState().finish(finished("job-fast", "failed"));
      resetJobStoreForRootSwitch();
      useJobStore.getState().start("job-fast", { isUpdate: true, root: ROOT_A, status: "queued" });
      expect(liveJobs(useJobStore.getState())).toEqual([]);
    });
  });

  it("keeps only the most recent finished jobs so a long session does not grow the store", () => {
    const store = useJobStore.getState();
    for (let i = 0; i < 60; i += 1) {
      store.start(`j${i}`, { isUpdate: true, root: ROOT_A });
      store.finish(finished(`j${i}`, "succeeded"));
    }
    const ids = Object.keys(useJobStore.getState().jobs);
    expect(ids.length).toBeLessThanOrEqual(30);
    expect(ids).toContain("j59");
    expect(ids).not.toContain("j0");
  });
});
