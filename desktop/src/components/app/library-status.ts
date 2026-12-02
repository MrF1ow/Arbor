import { courseDisplayName } from "~/domain/course";
import { runningJobStatusLabel } from "~/domain/job-labels";
import { jobKindLabel, jobStampMs } from "~/domain/jobs";
import { JOB_WAITING_FOR_CONFLICT } from "~/domain/sync";
import type { JobEntry } from "~/stores/job-store";

/** What the pill needs of a queued or running job. */
export type PillJob = Pick<
  JobEntry,
  "id" | "root" | "course" | "kind" | "step" | "label" | "progress"
> & { status: "queued" | "running" };

/** A row of the active library's jobs list, as far as the pill reads it. */
export type StatusJobRow = {
  id: string;
  status: string;
  started_at: string;
  finished_at: string | null;
  skill?: string | null;
};

/** A failed job of the active library that nothing has replaced (see `standingFailure`). */
export type StandingFailure = {
  id: string;
  kind: JobEntry["kind"];
  /** A study job's skill, when the jobs list knows it; an update has none. */
  skill?: string | null;
};

export type LibraryStatusVariant = "idle" | "running" | "failed" | "none";

export type LibraryStatus = {
  variant: LibraryStatusVariant;
  label: string;
  /** The job the pill's menu should open in Jobs, when there is one worth looking at. */
  jobId?: string;
};

export type LibraryStatusInput = {
  /** False in a plain browser: there is no worker to talk to. */
  desktop: boolean;
  /** False when no Knowledge folder is chosen at all. */
  hasRoot: boolean;
  /** Every job queued or running, in any library, in the order they started. */
  liveJobs: PillJob[];
  /** A library's name when `root` is not the active library, else null (Q24). */
  libraryNameOf: (root: string | null) => string | null;
  /** Libraries held for a sync conflict: their queued jobs wait for it (Q29). */
  conflictedRoots: string[];
  /** How the job the store last finished ended (`succeeded`, `failed`, `cancelled`); null when none did. */
  lastFinishedStatus: string | null;
  lastFinishedJobId: string | null;
  /**
   * True when the job the store last finished belongs to another library than the active one:
   * its failure says nothing about this library, so it never turns the pill red or gives it a job link.
   */
  finishedElsewhere: boolean;
  /** The newest row of the active library's jobs list. */
  latestJob: {
    id: string;
    status: string;
    started_at: string;
    finished_at: string | null;
    skill?: string | null;
  } | null;
  /** The job the store last finished, when the jobs list has it: its skill says what kind it was. */
  lastFinishedJob?: { skill?: string | null } | null;
  /**
   * The active library's failed job this session that no job started after it ended has replaced.
   * It differs from the last finished job when a sibling class job of the same Update ended
   * after the failed one (Q20).
   */
  standingFailure?: StandingFailure | null;
  /** The active library's jobs list, newest first: `latestJob` alone when absent. */
  recentJobs?: StatusJobRow[];
  nowMs: number;
};

/** "2h ago": the design's short relative time (`relativeTime` in domain/jobs spells it out). */
export function compactAgo(stamp: string, nowMs: number): string {
  const then = jobStampMs(stamp);
  if (Number.isNaN(then)) {
    return stamp;
  }
  const seconds = Math.floor(Math.max(0, nowMs - then) / 1000);
  if (seconds < 60) {
    return "just now";
  }
  const minutes = Math.round(seconds / 60);
  if (minutes < 60) {
    return `${minutes}m ago`;
  }
  const hours = Math.round(minutes / 60);
  if (hours < 48) {
    return `${hours}h ago`;
  }
  return `${Math.round(hours / 24)}d ago`;
}

/**
 * "Last update failed" for an update, "Last citations job failed" for a study job, and
 * "Last job failed" when the job's kind is not known. A job with no skill is an update.
 */
function failedLabel(job: { skill?: string | null } | null | undefined): string {
  if (!job) {
    return "Last job failed";
  }
  const skill = job.skill?.trim();
  if (!skill) {
    return "Last update failed";
  }
  const kind = jobKindLabel("", skill).trim().toLowerCase();
  return kind ? `Last ${kind} job failed` : "Last job failed";
}

/**
 * The failed row of a jobs list that no job started after it ended has replaced. Rows started
 * together with it (the other classes of one Update) do not replace it. Stamps are the list's
 * own (epoch seconds or ISO), so a job that starts within the failure's last second counts as
 * its sibling. Unlike the session's `standingFailure`, the list cannot tell a study job the
 * Update chained by itself from one the user started (every study row says `study`), so after
 * a reload such a job replaces the failure.
 */
export function standingFailureOfRows(rows: StatusJobRow[]): StatusJobRow | null {
  let failure: StatusJobRow | null = null;
  let endedAt = Number.NaN;
  for (const row of rows) {
    if (row.status !== "failed") {
      continue;
    }
    const end = jobStampMs(row.finished_at ?? row.started_at);
    if (!Number.isNaN(end) && (failure === null || end > endedAt)) {
      failure = row;
      endedAt = end;
    }
  }
  if (failure === null) {
    return null;
  }
  const standing = failure;
  return rows.some((row) => row.id !== standing.id && jobStampMs(row.started_at) > endedAt)
    ? null
    : standing;
}

/** True for an ended job that failed: anything other than succeeded or cancelled. */
function endedFailed(status: string | null): boolean {
  return status !== null && status !== "succeeded" && status !== "cancelled";
}

/** "Cell Biology" for a class, the library's own name for a library-wide job, else "Job". */
function jobSubject(job: PillJob, libraryName: string | null): string {
  if (job.course) {
    return courseDisplayName(job.course);
  }
  return libraryName ?? "Library";
}

/**
 * One row of the pill's job list: "Cell Biology · Update · 2 of 5", "Chem · Update · Queued",
 * "Chem · Update · Waiting for sync conflict".
 */
export function livePillJobLabel(
  job: PillJob,
  libraryConflicted: boolean,
  libraryName: string | null = null,
): string {
  const kind = job.kind === "update" ? "Update" : (job.label ?? "Study job");
  let where: string;
  if (job.status === "queued") {
    where = libraryConflicted ? JOB_WAITING_FOR_CONFLICT : "Queued";
  } else if (job.progress && job.progress.total > 0) {
    where = `${Math.max(1, job.progress.index)} of ${job.progress.total}`;
  } else {
    where = runningJobStatusLabel(job.step, null);
  }
  return [jobSubject(job, libraryName), kind, where].join(" · ");
}

/** The count wording for several live jobs: "2 running · 1 queued", "2 running", "3 queued". */
function countLabel(running: number, queued: number): string {
  const parts: string[] = [];
  if (running > 0) {
    parts.push(`${running} running`);
  }
  if (queued > 0) {
    parts.push(`${queued} queued`);
  }
  return parts.join(" · ");
}

/**
 * What the top bar's library pill says: with one job, "Updating 2 of 3 · <step>" (or Queued);
 * with several, "2 running · 1 queued"; with none, up to date (with its age), failed, or No
 * Knowledge folder. The job store wins while jobs are live in this window; the jobs list
 * covers a job that was already running or failed when the app loaded.
 */
export function libraryStatus(input: LibraryStatusInput): LibraryStatus {
  if (!input.desktop) {
    return { variant: "none", label: "Desktop app required" };
  }
  if (!input.hasRoot) {
    return { variant: "none", label: "No Knowledge folder" };
  }
  const { latestJob, liveJobs } = input;

  if (liveJobs.length > 1) {
    const running = liveJobs.filter((job) => job.status === "running").length;
    return {
      variant: "running",
      label: countLabel(running, liveJobs.length - running),
    };
  }

  if (liveJobs.length === 1) {
    const job = liveJobs[0]!;
    const library = input.libraryNameOf(job.root);
    const from = library ? `${library} · ` : "";
    if (job.status === "queued") {
      const waiting = job.root !== null && input.conflictedRoots.includes(job.root);
      return {
        variant: "running",
        label: `${from}${waiting ? JOB_WAITING_FOR_CONFLICT : "Queued"}`,
        jobId: job.id,
      };
    }
    if (job.progress) {
      const position = `Updating ${Math.max(1, job.progress.index)} of ${job.progress.total}`;
      if (library) {
        return { variant: "running", label: `${from}${position}`, jobId: job.id };
      }
      return {
        variant: "running",
        label: job.step ? `${position} · ${job.step}` : position,
        jobId: job.id,
      };
    }
    return {
      variant: "running",
      label: `${from}${runningJobStatusLabel(job.step, job.label)}`,
      jobId: job.id,
    };
  }

  const failedHere = endedFailed(input.lastFinishedStatus) && !input.finishedElsewhere;
  if (failedHere) {
    return {
      variant: "failed",
      label: failedLabel(input.lastFinishedJob),
      ...(input.lastFinishedJobId ? { jobId: input.lastFinishedJobId } : {}),
    };
  }

  // The last job to end may be a sibling class job that succeeded after another class's job of
  // the same Update failed: that Update partly failed and still shows Failed (Q20).
  const standing = input.standingFailure;
  if (standing) {
    return {
      variant: "failed",
      label: failedLabel(
        standing.kind === "update" ? { skill: null } : standing.skill ? { skill: standing.skill } : null,
      ),
      jobId: standing.id,
    };
  }

  // Nothing finished here this session (or only a cancel, or a failure in another library):
  // the jobs list of the active library says what happened before. A job that succeeded this
  // session leaves the pill idle, as before.
  const settled =
    input.lastFinishedStatus === null ||
    input.lastFinishedStatus === "cancelled" ||
    (endedFailed(input.lastFinishedStatus) && input.finishedElsewhere);
  const listFailure = standingFailureOfRows(input.recentJobs ?? (latestJob ? [latestJob] : []));
  if (settled && listFailure) {
    return { variant: "failed", label: failedLabel(listFailure), jobId: listFailure.id };
  }
  if (settled && latestJob?.status === "running") {
    return { variant: "running", label: "Job running", jobId: latestJob.id };
  }
  if (settled && latestJob?.status === "queued") {
    return { variant: "running", label: "Job queued", jobId: latestJob.id };
  }

  const stamp = latestJob?.status === "succeeded" ? (latestJob.finished_at ?? latestJob.started_at) : null;
  return {
    variant: "idle",
    label: stamp ? `Library up to date · ${compactAgo(stamp, input.nowMs)}` : "Library up to date",
  };
}
