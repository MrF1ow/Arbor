import { shouldAutoGenerateFlashcards } from "~/domain/flashcards";
import { shouldAutoGenerateQuiz } from "~/domain/quiz";
import type { JobFinished, KnowledgeSettings } from "~/domain/types";

export type JobFinishedDeps = {
  /** True when the finished job was an Update: only an Update's end chains study jobs. */
  wasUpdateJob: boolean;
  /** The class the finished job covered, when the job store knew it. */
  jobCourse: string | null;
  /** The class on screen: stands in for the finished job's class when that is not known. */
  currentCourse: string | null;
  activeRoot: string | null;
  getKnowledgeSettings: (root: string) => Promise<KnowledgeSettings>;
  invalidateAfterJob: (root: string, course: string | null) => void;
  /** Start the class's flashcards job; answers its job id, or null when none was started. */
  startFlashcardsJob: (force: boolean, course: string) => Promise<string | null>;
  startQuizJob: (force: boolean, course: string) => Promise<void>;
};

/** A class whose Update chained a flashcards job and whose quiz waits for that job to succeed. */
export type PendingAutoQuiz = { course: string; flashcardsJobId: string };

export type JobFinishedState = {
  /** The quizzes waiting for the flashcards job their class's Update chained. */
  pendingAutoQuiz: PendingAutoQuiz[];
};

/**
 * What a job's end sets in motion: the refresh of what it touched, and the study jobs an Update
 * chains (flashcards, then the quiz). Chains are per class, so two classes digesting at once
 * each get their own. A quiz waits for one job only, the flashcards job its Update chained: a
 * study job the user queued for the same class meanwhile neither starts nor cancels it.
 */
export async function onJobFinished(
  finished: JobFinished,
  deps: JobFinishedDeps,
  state: JobFinishedState,
): Promise<JobFinishedState> {
  const course = deps.jobCourse ?? deps.currentCourse;
  let pending = state.pendingAutoQuiz;

  deps.invalidateAfterJob(finished.root || deps.activeRoot || "", course);

  const chained = pending.find((entry) => entry.flashcardsJobId === finished.job_id);
  if (chained) {
    // The flashcards job this quiz waited for has ended: the wait is over either way, and the
    // quiz starts only when the flashcards were made.
    pending = pending.filter((entry) => entry !== chained);
    if (
      finished.status === "succeeded" &&
      deps.activeRoot &&
      (!finished.root || finished.root === deps.activeRoot)
    ) {
      await deps.startQuizJob(false, chained.course);
    }
    return { pendingAutoQuiz: pending };
  }

  if (finished.status !== "succeeded") {
    return { pendingAutoQuiz: pending };
  }

  const root = deps.activeRoot;
  if (!root || (finished.root && finished.root !== root)) {
    return { pendingAutoQuiz: pending };
  }

  const settings = await deps.getKnowledgeSettings(root);
  const updateJobId = deps.wasUpdateJob ? finished.job_id : null;
  const wantsQuiz =
    updateJobId !== null &&
    course !== null &&
    shouldAutoGenerateQuiz(finished, updateJobId, settings.auto_generate.quiz);

  if (
    course &&
    shouldAutoGenerateFlashcards(finished, updateJobId, settings.auto_generate.flashcards)
  ) {
    const flashcardsJobId = await deps.startFlashcardsJob(false, course);
    if (wantsQuiz && flashcardsJobId) {
      // One wait per class: a newer chain replaces an older one.
      pending = [
        ...pending.filter((entry) => entry.course !== course),
        { course, flashcardsJobId },
      ];
    }
    return { pendingAutoQuiz: pending };
  }

  if (wantsQuiz && course) {
    await deps.startQuizJob(false, course);
  }

  return { pendingAutoQuiz: pending };
}

/**
 * The state after a follow-up whose start state is no longer the current one: it answered after
 * its bound, or it finished on time while a late answer was merged in. Other handlers have
 * written `current` since this one started from `started`, so the handler's own `next` must not
 * replace it. Only what the handler itself changed is applied: the quiz waits it newly
 * registered (`next` against `started`) are added, and the ones it consumed (in `started`, not in
 * `next`) are taken out. One wait per class: an entry written since for the same class is a newer
 * chain and wins, and the late wait comes back in `dropped` for the log; the older wait of that
 * class the handler itself replaced (it is in `started`) is replaced here too.
 */
export function mergeLatePending(
  current: JobFinishedState,
  started: JobFinishedState,
  next: JobFinishedState,
): { state: JobFinishedState; dropped: PendingAutoQuiz[] } {
  const known = new Set(started.pendingAutoQuiz.map((entry) => entry.flashcardsJobId));
  const kept = new Set(next.pendingAutoQuiz.map((entry) => entry.flashcardsJobId));
  const added = next.pendingAutoQuiz.filter((entry) => !known.has(entry.flashcardsJobId));
  let pending = current.pendingAutoQuiz.filter(
    (entry) => !known.has(entry.flashcardsJobId) || kept.has(entry.flashcardsJobId),
  );
  const dropped: PendingAutoQuiz[] = [];
  for (const entry of added) {
    if (pending.some((other) => other.flashcardsJobId === entry.flashcardsJobId)) {
      continue;
    }
    const sameClass = pending.find((other) => other.course === entry.course);
    if (sameClass && !known.has(sameClass.flashcardsJobId)) {
      dropped.push(entry);
      continue;
    }
    pending = [...pending.filter((other) => other !== sameClass), entry];
  }
  return { state: { pendingAutoQuiz: pending }, dropped };
}
