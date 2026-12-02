import { create } from "zustand";

import { JOB_START_LABEL } from "~/domain/job-labels";
import type { JobFinished, WorkerEvent } from "~/domain/types";
import { useUiStore } from "~/stores/ui-store";

const MAX_LINES = 5000;
/** Finished jobs kept for the pill's last-job link; older ones are dropped as new ones finish. */
const MAX_FINISHED_JOBS = 30;
/**
 * Ids of jobs that have ended, kept after their entry is gone (or was never there) so a late
 * start for one is ignored. Older ids are dropped first; a job id is never reused.
 */
const MAX_ENDED_JOB_IDS = 200;

export type JobEntryStatus = "queued" | "running" | "done" | "failed" | "cancelled";

/** `update` is a digest job (one class per job); `study` is flashcards, quiz, concepts, diagrams or citations. */
export type JobKind = "update" | "study";

/** Position of the update run: source `index` of `total` (0 until the first source starts). */
export type JobProgress = { index: number; total: number };

/** One job the app started, keyed by the job id Rust gave it. */
export type JobEntry = {
  id: string;
  /** The library the job belongs to; null when the start call did not say. */
  root: string | null;
  /** The class the job covers; null for a library-wide job or while the start is not known yet. */
  course: string | null;
  kind: JobKind;
  /**
   * `manual` or `watch` for an update, the skill's trigger for a study job, and `auto` for a
   * study job the events bridge chained itself after an Update (no user action started it).
   */
  trigger: string | null;
  /** The skill of a study job (`flashcards`, `quiz`, `concepts`, `diagrams`, `citations`); null for an update or while unknown. */
  skill: string | null;
  status: JobEntryStatus;
  /** "Cell Biology": set from the worker's course and stage events, cleared when the job ends. */
  step: string | null;
  label: string | null;
  /** "Updating 2 of 3": set from `planned` and `source_started`, cleared when the job ends. */
  progress: JobProgress | null;
  /** This job's own progress lines, in arrival order. */
  lines: string[];
  /**
   * Where the job entered the store in the order the store saw things happen (`jobClock`): a job
   * that started after another one ended has a higher `startedAt` than that one's `endedAt`.
   */
  startedAt: number;
  /** The same order, for the job's end; null while it is queued or running. */
  endedAt: number | null;
};

export type JobStartOptions = {
  /** An update (digest) job; without it the job is a study job. `kind` says the same. */
  isUpdate?: boolean;
  kind?: JobKind;
  label?: string;
  root?: string | null;
  course?: string | null;
  trigger?: string | null;
  /**
   * The study skill the job runs; a start call that knows it adds it to an entry an event created
   * first. Left out, it is read from the job's start label.
   */
  skill?: string | null;
  /** `queued` while the scheduler holds the job back, `running` (the default) once it starts. */
  status?: "queued" | "running";
};

interface JobState {
  /** Every job that is queued or running, plus the most recent finished ones, by job id. */
  jobs: Record<string, JobEntry>;
  lastFinishedJobId: string | null;
  lastFinishedStatus: JobFinished["status"] | null;
  lastFinishedRoot: string | null;
  /** Ids of recently ended jobs, oldest first: `start` never brings one of them back. */
  endedJobIds: string[];
  /** Counts jobs entering the store and ending: the order `startedAt` and `endedAt` are read in. */
  jobClock: number;
  /** The log drawer: every job's lines and the app's own job-less lines. */
  lines: string[];
  unread: number;
  /** A job-less line for the shared log (a plan, a sign-in message, a watch notice). */
  append: (line: string) => void;
  /** Lines for the shared log; with a job id they are also kept on that job. */
  appendBatch: (lines: string[], jobId?: string | null) => void;
  markRead: () => void;
  clear: () => void;
  /** Track a job, or fill in what is known about one the store already tracks. */
  start: (jobId: string, opts?: JobStartOptions) => void;
  finish: (result: JobFinished) => void;
  setStep: (jobId: string, step: string | null) => void;
  setProgress: (jobId: string, progress: JobProgress | null) => void;
}

type JobsSlice = Pick<JobState, "jobs">;

/** The jobs the scheduler runs now, oldest first. */
export function runningJobs(state: JobsSlice): JobEntry[] {
  return Object.values(state.jobs).filter((job) => job.status === "running");
}

/** The jobs waiting for their class, a slot, a sync or a conflict, oldest first. */
export function queuedJobs(state: JobsSlice): JobEntry[] {
  return Object.values(state.jobs).filter((job) => job.status === "queued");
}

/** Running and queued jobs in the order they were started. */
export function liveJobs(state: JobsSlice): JobEntry[] {
  return Object.values(state.jobs).filter(
    (job) => job.status === "running" || job.status === "queued",
  );
}

/**
 * The live job of one class in one library: the running one, else the one waiting. With a
 * `skill`, only a study job of that skill counts (an Update of the class, or its quiz while
 * flashcards are asked about, is another job).
 */
export function jobForClass(
  state: JobsSlice,
  root: string,
  course: string,
  skill?: string,
): JobEntry | undefined {
  const mine = liveJobs(state).filter(
    (job) =>
      job.root === root && job.course === course && (skill === undefined || job.skill === skill),
  );
  return mine.find((job) => job.status === "running") ?? mine[0];
}

/** The classes of `root` that have a live study job for `skill`, sorted. */
export function liveStudyCourses(state: JobsSlice, root: string, skill: string): string[] {
  const courses = new Set<string>();
  for (const job of liveJobs(state)) {
    if (job.root === root && job.skill === skill && job.course !== null) {
      courses.add(job.course);
    }
  }
  return [...courses].sort();
}

/** The trigger the events bridge gives a study job it chains after an Update, not the user. */
export const AUTO_TRIGGER = "auto";

/**
 * The failed job of `root` that nothing has replaced, for a pill that must keep saying Failed
 * after another job of the same Update succeeds (Q20). The latest-ending failure stands until a
 * job that started after it ended; siblings of the same Update entered the store before it
 * ended, so they never replace it. Neither does a study job the bridge chained after an Update
 * (trigger `auto`): no one started it, so it says nothing about the failure. A job the user
 * started, or a new Update, does.
 */
export function standingFailure(state: JobsSlice, root: string): JobEntry | undefined {
  const mine = Object.values(state.jobs).filter((job) => job.root === root);
  let failure: JobEntry | undefined;
  for (const job of mine) {
    if (job.status === "failed" && job.endedAt !== null) {
      if (!failure || job.endedAt > (failure.endedAt ?? 0)) {
        failure = job;
      }
    }
  }
  if (!failure) {
    return undefined;
  }
  const endedAt = failure.endedAt ?? 0;
  const replaced = mine.some(
    (job) => job.id !== failure.id && job.startedAt > endedAt && job.trigger !== AUTO_TRIGGER,
  );
  return replaced ? undefined : failure;
}

/** The study skill a start label names ("Generating flashcards" -> flashcards); null for any other. */
function skillOfLabel(label: string | null | undefined): string | null {
  const match = Object.entries(JOB_START_LABEL).find(([skill, text]) => skill !== "update" && text === label);
  return match ? match[0] : null;
}

function isLive(job: JobEntry): boolean {
  return job.status === "running" || job.status === "queued";
}

/** Queued < running < finished: a late event may move a job forward, never back. */
function rank(status: JobEntryStatus): number {
  if (status === "queued") {
    return 0;
  }
  return status === "running" ? 1 : 2;
}

function entryStatusOf(result: JobFinished): JobEntryStatus {
  if (result.status === "cancelled") {
    return "cancelled";
  }
  return result.status === "succeeded" ? "done" : "failed";
}

function initialState() {
  return {
    jobs: {} as Record<string, JobEntry>,
    lastFinishedJobId: null as string | null,
    lastFinishedStatus: null as JobFinished["status"] | null,
    lastFinishedRoot: null as string | null,
    endedJobIds: [] as string[],
    jobClock: 0,
    lines: [] as string[],
    unread: 0,
  };
}

/** Drop the oldest finished jobs once more than MAX_FINISHED_JOBS are kept. */
function trimFinished(jobs: Record<string, JobEntry>): Record<string, JobEntry> {
  const finishedIds = Object.values(jobs)
    .filter((job) => !isLive(job))
    .map((job) => job.id);
  if (finishedIds.length <= MAX_FINISHED_JOBS) {
    return jobs;
  }
  const drop = new Set(finishedIds.slice(0, finishedIds.length - MAX_FINISHED_JOBS));
  return Object.fromEntries(Object.entries(jobs).filter(([id]) => !drop.has(id)));
}

/**
 * Switching library resets the last-finished state (the pill's last-job link, the failure toast)
 * and, once nothing runs, the log. A running or queued job belongs to the process, not to the
 * library on screen: it keeps its status, step, label, library and progress so the pill can show
 * "<library> · Updating 2 of 3" from anywhere (Q24, Q27). Finished entries stay too, bounded by
 * `trimFinished`, so a library's failed Update still stands after A -> B -> A (Q20, C20): their
 * readers pick a library by `root` (`standingFailure`), and the ones that do not (`jobs[id]`) ask
 * for a job the active library's own job list named. The job clock and the ended ids stay as
 * well: the entries are ordered by the clock, and a start call that answers after the switch
 * must still not revive its job.
 */
export function resetJobStoreForRootSwitch() {
  const state = useJobStore.getState();
  const nothingLive = !Object.values(state.jobs).some(isLive);
  useJobStore.setState({
    lastFinishedJobId: null,
    lastFinishedStatus: null,
    lastFinishedRoot: null,
    ...(nothingLive ? { lines: [], unread: 0 } : {}),
  });
}

/** Back to an empty store; tests call it between cases. */
export function resetJobStoreForTests() {
  useJobStore.setState(initialState());
}

/**
 * Feed a worker event into one job's progress: `planned` sets the total, `source_started` the
 * position (I13). A line that names no job goes to the only running job and to none when
 * several run, because it cannot be told whose it is.
 */
export function applyWorkerEventToJobProgress(ev: WorkerEvent, jobId?: string | null) {
  const state = useJobStore.getState();
  let target: JobEntry | undefined;
  if (jobId) {
    target = state.jobs[jobId];
  } else {
    const running = runningJobs(state);
    target = running.length === 1 ? running[0] : undefined;
  }
  if (!target || target.status !== "running") {
    return;
  }
  if (ev.type === "planned" && typeof ev.total === "number") {
    useJobStore.getState().setProgress(target.id, { index: 0, total: ev.total });
  } else if (
    ev.type === "source_started" &&
    typeof ev.index === "number" &&
    typeof ev.total === "number"
  ) {
    useJobStore.getState().setProgress(target.id, { index: ev.index, total: ev.total });
  }
}

export const useJobStore = create<JobState>((set, get) => ({
  ...initialState(),
  append(line) {
    get().appendBatch([line]);
  },
  appendBatch(batchLines, jobId) {
    if (batchLines.length === 0) {
      return;
    }
    const logOpen = useUiStore.getState().logOpen;
    set((state) => {
      const next = [...state.lines, ...batchLines];
      const trimmed = next.length > MAX_LINES ? next.slice(next.length - MAX_LINES) : next;
      const dropped = next.length - trimmed.length;
      const added = batchLines.length - dropped;
      const entry = jobId ? state.jobs[jobId] : undefined;
      const ownLines = entry ? [...entry.lines, ...batchLines] : null;
      return {
        lines: trimmed,
        unread: logOpen ? state.unread : state.unread + Math.max(0, added),
        ...(entry && ownLines
          ? {
              jobs: {
                ...state.jobs,
                [entry.id]: {
                  ...entry,
                  lines:
                    ownLines.length > MAX_LINES
                      ? ownLines.slice(ownLines.length - MAX_LINES)
                      : ownLines,
                },
              },
            }
          : {}),
      };
    });
  },
  markRead() {
    set({ unread: 0 });
  },
  clear() {
    set({ lines: [], unread: 0 });
  },
  start(jobId, opts) {
    set((state) => {
      const known = state.jobs[jobId];
      const status = opts?.status ?? "running";
      if (known) {
        if (!isLive(known)) {
          // A late event for a job that already ended must not bring it back. The bridge's `auto`
          // mark is the one answer that still lands: the job may have ended before its start call
          // answered, and without the mark it would read as a job someone started (C17).
          return opts?.trigger === AUTO_TRIGGER && known.trigger !== AUTO_TRIGGER
            ? { jobs: { ...state.jobs, [jobId]: { ...known, trigger: AUTO_TRIGGER } } }
            : state;
        }
        return {
          jobs: {
            ...state.jobs,
            [jobId]: {
              ...known,
              root: known.root ?? opts?.root ?? null,
              course: known.course ?? opts?.course ?? null,
              // An event may have created the entry first with the scheduler's own trigger; the
              // bridge's `auto` mark is the one answer that must still land.
              trigger:
                opts?.trigger === AUTO_TRIGGER ? AUTO_TRIGGER : (known.trigger ?? opts?.trigger ?? null),
              skill: known.skill ?? opts?.skill ?? skillOfLabel(opts?.label) ?? skillOfLabel(known.label),
              label: known.label ?? opts?.label ?? null,
              kind: opts?.kind ?? (opts?.isUpdate ? "update" : known.kind),
              status: rank(status) > rank(known.status) ? status : known.status,
            },
          },
        };
      }
      if (state.endedJobIds.includes(jobId)) {
        // The job ended before its start call answered (or before this event arrived): its end
        // is already known, so tracking it now would leave an entry nothing will ever end.
        return state;
      }
      const jobClock = state.jobClock + 1;
      const entry: JobEntry = {
        id: jobId,
        root: opts?.root ?? null,
        course: opts?.course ?? null,
        kind: opts?.kind ?? (opts?.isUpdate ? "update" : "study"),
        trigger: opts?.trigger ?? null,
        // A start label names its skill, so a caller that gives only the label still counts.
        skill: opts?.skill ?? skillOfLabel(opts?.label),
        status,
        step: null,
        label: opts?.label ?? null,
        progress: null,
        lines: [],
        startedAt: jobClock,
        endedAt: null,
      };
      return { jobs: { ...state.jobs, [jobId]: entry }, jobClock };
    });
  },
  finish(result) {
    set((state) => {
      const known = state.jobs[result.job_id];
      const jobClock = known ? state.jobClock + 1 : state.jobClock;
      const jobs = known
        ? {
            ...state.jobs,
            [result.job_id]: {
              ...known,
              // The result names the library when the start call did not.
              root: known.root ?? (result.root || null),
              status: entryStatusOf(result),
              step: null,
              progress: null,
              endedAt: jobClock,
            },
          }
        : state.jobs;
      const endedJobIds = [
        ...state.endedJobIds.filter((id) => id !== result.job_id),
        result.job_id,
      ];
      return {
        jobs: trimFinished(jobs),
        jobClock,
        endedJobIds:
          endedJobIds.length > MAX_ENDED_JOB_IDS
            ? endedJobIds.slice(endedJobIds.length - MAX_ENDED_JOB_IDS)
            : endedJobIds,
        lastFinishedJobId: result.job_id,
        lastFinishedStatus: result.status,
        lastFinishedRoot: result.root || known?.root || null,
      };
    });
  },
  setStep(jobId, step) {
    set((state) => {
      const entry = state.jobs[jobId];
      if (!entry || !isLive(entry) || entry.step === step) {
        return state;
      }
      return { jobs: { ...state.jobs, [jobId]: { ...entry, step } } };
    });
  },
  setProgress(jobId, progress) {
    set((state) => {
      const entry = state.jobs[jobId];
      if (!entry) {
        return state;
      }
      return { jobs: { ...state.jobs, [jobId]: { ...entry, progress } } };
    });
  },
}));
