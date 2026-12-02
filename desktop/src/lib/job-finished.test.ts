import { describe, expect, it, vi } from "vitest";

import type { JobFinished, KnowledgeSettings } from "~/domain/types";
import { mergeLatePending, onJobFinished, type JobFinishedDeps } from "~/lib/job-finished";

const ROOT = "/k/fall";

function settings(flashcards: boolean, quiz: boolean): KnowledgeSettings {
  return {
    delete_sources_after_digest: false,
    auto_update: true,
    watch_enabled: true,
    auto_generate: { flashcards, quiz },
    sync_after_commit: false,
  };
}

function finished(
  jobId: string,
  operation: JobFinished["operation"],
  status = "succeeded",
  root = ROOT,
): JobFinished {
  return { job_id: jobId, status, summary: null, operation, root };
}

function deps(over: Partial<JobFinishedDeps> & { flashcards?: boolean; quiz?: boolean }) {
  const { flashcards = false, quiz = false, ...rest } = over;
  // start_study_job answers the new job's id: one flashcards job per class here.
  const startFlashcardsJob = vi.fn<JobFinishedDeps["startFlashcardsJob"]>(
    async (_force, course) => `fc-${course}`,
  );
  const startQuizJob = vi.fn(async () => {});
  const invalidateAfterJob = vi.fn();
  const base: JobFinishedDeps = {
    wasUpdateJob: true,
    jobCourse: "Bio",
    currentCourse: "Chem",
    activeRoot: ROOT,
    getKnowledgeSettings: async () => settings(flashcards, quiz),
    invalidateAfterJob,
    startFlashcardsJob,
    startQuizJob,
  };
  return { ...base, ...rest, startFlashcardsJob, startQuizJob, invalidateAfterJob };
}

describe("onJobFinished", () => {
  it("generates flashcards for the class the finished update covered, not the class on screen", async () => {
    const d = deps({ flashcards: true });
    await onJobFinished(finished("u1", "update"), d, { pendingAutoQuiz: [] });
    expect(d.startFlashcardsJob).toHaveBeenCalledWith(false, "Bio");
    expect(d.startQuizJob).not.toHaveBeenCalled();
  });

  it("falls back to the class on screen when the finished update's class is not known", async () => {
    const d = deps({ flashcards: true, jobCourse: null });
    await onJobFinished(finished("u1", "update"), d, { pendingAutoQuiz: [] });
    expect(d.startFlashcardsJob).toHaveBeenCalledWith(false, "Chem");
  });

  it("starts the quiz at once when only the quiz is automatic", async () => {
    const d = deps({ quiz: true });
    const next = await onJobFinished(finished("u1", "update"), d, { pendingAutoQuiz: [] });
    expect(d.startQuizJob).toHaveBeenCalledWith(false, "Bio");
    expect(next.pendingAutoQuiz).toEqual([]);
  });

  it("keeps the quiz pending for its class until that class's flashcards job finishes", async () => {
    const d = deps({ flashcards: true, quiz: true });
    const afterUpdate = await onJobFinished(finished("u1", "update"), d, { pendingAutoQuiz: [] });
    expect(d.startFlashcardsJob).toHaveBeenCalledWith(false, "Bio");
    expect(d.startQuizJob).not.toHaveBeenCalled();
    expect(afterUpdate.pendingAutoQuiz).toEqual([{ course: "Bio", flashcardsJobId: "fc-Bio" }]);

    const generated = deps({
      flashcards: true,
      quiz: true,
      wasUpdateJob: false,
      jobCourse: "Bio",
    });
    const afterFlashcards = await onJobFinished(
      finished("fc-Bio", "generate"),
      generated,
      afterUpdate,
    );
    expect(generated.startQuizJob).toHaveBeenCalledWith(false, "Bio");
    expect(afterFlashcards.pendingAutoQuiz).toEqual([]);
  });

  it("two classes finishing their updates each get their own chain", async () => {
    const bio = deps({ flashcards: true, quiz: true, jobCourse: "Bio" });
    const chem = deps({ flashcards: true, quiz: true, jobCourse: "Chem" });
    let state = await onJobFinished(finished("u-bio", "update"), bio, { pendingAutoQuiz: [] });
    state = await onJobFinished(finished("u-chem", "update"), chem, state);
    expect(state.pendingAutoQuiz).toEqual([
      { course: "Bio", flashcardsJobId: "fc-Bio" },
      { course: "Chem", flashcardsJobId: "fc-Chem" },
    ]);

    // Chem's flashcards finish first: only Chem's quiz starts.
    const chemFlash = deps({ wasUpdateJob: false, jobCourse: "Chem", quiz: true });
    state = await onJobFinished(finished("fc-Chem", "generate"), chemFlash, state);
    expect(chemFlash.startQuizJob).toHaveBeenCalledOnce();
    expect(chemFlash.startQuizJob).toHaveBeenCalledWith(false, "Chem");
    expect(state.pendingAutoQuiz).toEqual([{ course: "Bio", flashcardsJobId: "fc-Bio" }]);
  });

  it("a failed or cancelled chained flashcards job drops its class's pending quiz and nothing else", async () => {
    const pending = [
      { course: "Bio", flashcardsJobId: "fc-Bio" },
      { course: "Chem", flashcardsJobId: "fc-Chem" },
    ];
    for (const status of ["failed", "cancelled"]) {
      const d = deps({ wasUpdateJob: false, jobCourse: "Bio" });
      const next = await onJobFinished(finished("fc-Bio", "generate", status), d, {
        pendingAutoQuiz: pending,
      });
      expect(next.pendingAutoQuiz).toEqual([{ course: "Chem", flashcardsJobId: "fc-Chem" }]);
      expect(d.startQuizJob).not.toHaveBeenCalled();
    }
  });

  it("chains nothing for a library that is not the active one, and still refreshes what the job touched", async () => {
    const d = deps({ flashcards: true, quiz: true });
    await onJobFinished(finished("u1", "update", "succeeded", "/k/other"), d, {
      pendingAutoQuiz: [],
    });
    expect(d.startFlashcardsJob).not.toHaveBeenCalled();
    expect(d.startQuizJob).not.toHaveBeenCalled();
    expect(d.invalidateAfterJob).toHaveBeenCalledWith("/k/other", "Bio");
  });

  it("a chained flashcards job that never started leaves no quiz waiting for it", async () => {
    const d = deps({ flashcards: true, quiz: true });
    d.startFlashcardsJob.mockResolvedValueOnce(null);
    const next = await onJobFinished(finished("u1", "update"), d, { pendingAutoQuiz: [] });
    expect(next.pendingAutoQuiz).toEqual([]);
    expect(d.startQuizJob).not.toHaveBeenCalled();
  });

  it("a finished study job chains no flashcards even when auto-generate is on", async () => {
    const d = deps({ flashcards: true, wasUpdateJob: false });
    await onJobFinished(finished("s1", "generate"), d, { pendingAutoQuiz: [] });
    expect(d.startFlashcardsJob).not.toHaveBeenCalled();
  });
});

// Council probe C1 (P4 r1, C7): study buttons stay enabled during a digest, so a user's own study
// job for the class can queue between its Update and the flashcards job the Update chained. Only
// that chained flashcards job decides the class's auto quiz.
describe("auto quiz and a user's own study job for the same class", () => {
  async function afterBioUpdate() {
    const d = deps({ flashcards: true, quiz: true });
    const state = await onJobFinished(finished("update-bio", "update"), d, { pendingAutoQuiz: [] });
    expect(d.startFlashcardsJob).toHaveBeenCalledWith(false, "Bio");
    return state;
  }

  it("a concepts job of Bio that fails does not cancel the quiz Bio's Update chained", async () => {
    let state = await afterBioUpdate();
    const concepts = deps({ wasUpdateJob: false, jobCourse: "Bio" });
    state = await onJobFinished(finished("concepts-bio", "generate", "failed"), concepts, state);
    expect(concepts.startQuizJob).not.toHaveBeenCalled();

    const flashcards = deps({ wasUpdateJob: false, jobCourse: "Bio" });
    await onJobFinished(finished("fc-Bio", "generate"), flashcards, state);
    expect(flashcards.startQuizJob).toHaveBeenCalledOnce();
    expect(flashcards.startQuizJob).toHaveBeenCalledWith(false, "Bio");
  });

  it("a concepts job of Bio that succeeds does not start the quiz before Bio's flashcards", async () => {
    let state = await afterBioUpdate();
    const concepts = deps({ wasUpdateJob: false, jobCourse: "Bio" });
    state = await onJobFinished(finished("concepts-bio", "generate"), concepts, state);
    expect(concepts.startQuizJob).not.toHaveBeenCalled();
    expect(state.pendingAutoQuiz).toEqual([{ course: "Bio", flashcardsJobId: "fc-Bio" }]);
  });

  it("the quiz starts only when the chained flashcards job succeeds, and exactly once", async () => {
    let state = await afterBioUpdate();
    const flashcards = deps({ wasUpdateJob: false, jobCourse: "Bio" });
    state = await onJobFinished(finished("fc-Bio", "generate"), flashcards, state);
    // The same end reported again, and the quiz job's own end, start nothing more.
    state = await onJobFinished(finished("fc-Bio", "generate"), flashcards, state);
    await onJobFinished(finished("quiz-Bio", "generate"), flashcards, state);
    expect(flashcards.startQuizJob).toHaveBeenCalledOnce();
  });

  it("a flashcards job the user ran themselves does not start the quiz", async () => {
    const state = await afterBioUpdate();
    const own = deps({ wasUpdateJob: false, jobCourse: "Bio" });
    await onJobFinished(finished("my-flashcards-bio", "generate"), own, state);
    expect(own.startQuizJob).not.toHaveBeenCalled();
  });
});

describe("mergeLatePending", () => {
  const bio1 = { course: "Bio", flashcardsJobId: "fc-bio-1" };
  const bio2 = { course: "Bio", flashcardsJobId: "fc-bio-2" };
  const chem = { course: "Chem", flashcardsJobId: "fc-chem" };

  it("adds the quiz wait a late handler registered and keeps what was written meanwhile", () => {
    // The handler started with nothing waiting; Chem's handler registered its wait after the
    // bound passed; Bio's handler answers late.
    const merged = mergeLatePending(
      { pendingAutoQuiz: [chem] },
      { pendingAutoQuiz: [] },
      { pendingAutoQuiz: [bio1] },
    );
    expect(merged.state.pendingAutoQuiz).toEqual([chem, bio1]);
    expect(merged.dropped).toEqual([]);
  });

  it("drops a late wait when a newer chain of its class registered since, and reports it", () => {
    const merged = mergeLatePending(
      { pendingAutoQuiz: [bio2] },
      { pendingAutoQuiz: [] },
      { pendingAutoQuiz: [bio1] },
    );
    expect(merged.state.pendingAutoQuiz).toEqual([bio2]);
    expect(merged.dropped).toEqual([bio1]);
  });

  it("a late wait replaces the older wait of its class that its own handler replaced", () => {
    const merged = mergeLatePending(
      { pendingAutoQuiz: [bio1] },
      { pendingAutoQuiz: [bio1] },
      { pendingAutoQuiz: [bio2] },
    );
    expect(merged.state.pendingAutoQuiz).toEqual([bio2]);
    expect(merged.dropped).toEqual([]);
  });

  it("adds nothing when the late handler registered no new wait", () => {
    const merged = mergeLatePending(
      { pendingAutoQuiz: [chem] },
      { pendingAutoQuiz: [bio1] },
      { pendingAutoQuiz: [] },
    );
    expect(merged.state.pendingAutoQuiz).toEqual([chem]);
    expect(merged.dropped).toEqual([]);
  });

  // C18: the same merge serves a handler that finished on time while state changed under it.
  it("takes out the wait the handler consumed and keeps the one written since", () => {
    const merged = mergeLatePending(
      { pendingAutoQuiz: [chem, bio1] },
      { pendingAutoQuiz: [chem] },
      { pendingAutoQuiz: [] },
    );
    expect(merged.state.pendingAutoQuiz).toEqual([bio1]);
    expect(merged.dropped).toEqual([]);
  });
});
