import { beforeEach, describe, expect, it } from "vitest";

import {
  compactAgo,
  libraryStatus,
  livePillJobLabel,
  type LibraryStatusInput,
  type PillJob,
} from "~/components/app/library-status";
import { liveJobs, resetJobStoreForTests, standingFailure, useJobStore } from "~/stores/job-store";

const NOW = Date.parse("2026-11-14T12:00:00Z");

function job(overrides: Partial<PillJob> = {}): PillJob {
  return {
    id: "job-1",
    root: "/k/fall",
    course: null,
    kind: "update",
    status: "running",
    step: null,
    label: null,
    progress: null,
    ...overrides,
  };
}

function input(overrides: Partial<LibraryStatusInput> = {}): LibraryStatusInput {
  return {
    desktop: true,
    hasRoot: true,
    liveJobs: [],
    libraryNameOf: () => null,
    conflictedRoots: [],
    lastFinishedStatus: null,
    lastFinishedJobId: null,
    latestJob: null,
    finishedElsewhere: false,
    nowMs: NOW,
    ...overrides,
  };
}

describe("compactAgo", () => {
  it("writes the design's short form", () => {
    expect(compactAgo("2026-11-14T11:59:40Z", NOW)).toBe("just now");
    expect(compactAgo("2026-11-14T11:15:00Z", NOW)).toBe("45m ago");
    expect(compactAgo("2026-11-14T10:00:00Z", NOW)).toBe("2h ago");
    expect(compactAgo("2026-11-11T12:00:00Z", NOW)).toBe("3d ago");
  });

  it("keeps an unreadable stamp as is", () => {
    expect(compactAgo("yesterday-ish", NOW)).toBe("yesterday-ish");
  });

  it("reads the worker's epoch-second stamp as seconds", () => {
    expect(compactAgo(String(Math.floor(NOW / 1000) - 120), NOW)).toBe("2m ago");
  });

  it("says just now for a stamp in the future", () => {
    expect(compactAgo(String(Math.floor(NOW / 1000) + 3600), NOW)).toBe("just now");
  });
});

describe("libraryStatus", () => {
  it("says Desktop app required outside the desktop app, whatever else is true", () => {
    expect(libraryStatus(input({ desktop: false, hasRoot: false }))).toEqual({
      variant: "none",
      label: "Desktop app required",
    });
  });

  it("says No Knowledge folder when no library is chosen", () => {
    expect(libraryStatus(input({ hasRoot: false }))).toEqual({
      variant: "none",
      label: "No Knowledge folder",
    });
  });

  it("shows the last successful job's age when idle", () => {
    const status = libraryStatus(
      input({
        latestJob: { id: "j1", status: "succeeded", started_at: "2026-11-14T09:00:00Z", finished_at: "2026-11-14T10:00:00Z" },
      }),
    );
    expect(status).toEqual({ variant: "idle", label: "Library up to date · 2h ago" });
  });

  it("shows the age of a job the worker stamped in epoch seconds", () => {
    const finished = String(Math.floor(NOW / 1000) - 120);
    const status = libraryStatus(
      input({
        latestJob: { id: "j1", status: "succeeded", started_at: String(Math.floor(NOW / 1000) - 180), finished_at: finished },
      }),
    );
    expect(status).toEqual({ variant: "idle", label: "Library up to date · 2m ago" });
  });

  it("says up to date without an age before any job ran", () => {
    expect(libraryStatus(input())).toEqual({ variant: "idle", label: "Library up to date" });
  });

  it("shows Updating N of M with the step while an update runs", () => {
    const status = libraryStatus(
      input({ liveJobs: [job({ progress: { index: 2, total: 3 }, step: "Membrane transport" })] }),
    );
    expect(status).toEqual({
      variant: "running",
      label: "Updating 2 of 3 · Membrane transport",
      jobId: "job-1",
    });
  });

  it("counts from 1 before the first source starts", () => {
    const status = libraryStatus(input({ liveJobs: [job({ progress: { index: 0, total: 3 } })] }));
    expect(status.label).toBe("Updating 1 of 3");
  });

  it("prefixes the library when the running job belongs to another one", () => {
    const status = libraryStatus(
      input({
        liveJobs: [job({ root: "/k/group", progress: { index: 2, total: 3 } })],
        libraryNameOf: (root) => (root === "/k/group" ? "Study group" : null),
      }),
    );
    expect(status.label).toBe("Study group · Updating 2 of 3");
  });

  it("prefixes the library on any running job of another one, with or without progress", () => {
    const other = { libraryNameOf: () => "Study group" };
    expect(
      libraryStatus(input({ ...other, liveJobs: [job({ kind: "study", label: "Generating flashcards" })] })).label,
    ).toBe("Study group · Generating flashcards");
    expect(
      libraryStatus(
        input({
          ...other,
          liveJobs: [job({ kind: "study", step: "Writing questions", label: "Generating quiz" })],
        }),
      ).label,
    ).toBe("Study group · Writing questions");
    expect(libraryStatus(input({ ...other, liveJobs: [job({ kind: "study" })] })).label).toBe(
      "Study group · Running…",
    );
  });

  it("keeps the active library's idle pill, with no job link, when another library's job failed", () => {
    expect(
      libraryStatus(
        input({
          lastFinishedStatus: "failed",
          finishedElsewhere: true,
          lastFinishedJobId: "job-other",
          lastFinishedJob: null,
        }),
      ),
    ).toEqual({ variant: "idle", label: "Library up to date" });
    const withHistory = libraryStatus(
      input({
        lastFinishedStatus: "failed",
        finishedElsewhere: true,
        lastFinishedJobId: "job-other",
        latestJob: { id: "j1", status: "succeeded", started_at: "2026-11-14T09:00:00Z", finished_at: "2026-11-14T10:00:00Z" },
      }),
    );
    expect(withHistory).toEqual({ variant: "idle", label: "Library up to date · 2h ago" });
    expect(withHistory.jobId).toBeUndefined();
  });

  it("falls back to the step or label for jobs without progress", () => {
    expect(
      libraryStatus(input({ liveJobs: [job({ kind: "study", label: "Generating quiz" })] })).label,
    ).toBe("Generating quiz");
    expect(
      libraryStatus(
        input({ liveJobs: [job({ kind: "study", step: "Writing questions", label: "Generating quiz" })] }),
      ).label,
    ).toBe("Writing questions");
  });

  it("shows a running job from the jobs list after a reload", () => {
    const status = libraryStatus(
      input({ latestJob: { id: "j2", status: "running", started_at: "2026-11-14T11:59:00Z", finished_at: null } }),
    );
    expect(status).toEqual({ variant: "running", label: "Job running", jobId: "j2" });
  });

  it("flags a failed update and links to it", () => {
    expect(
      libraryStatus(input({ lastFinishedStatus: "failed", lastFinishedJobId: "j9", lastFinishedJob: { skill: null } })),
    ).toEqual({ variant: "failed", label: "Last update failed", jobId: "j9" });
    const fromList = libraryStatus(
      input({ latestJob: { id: "j3", status: "failed", started_at: "2026-11-14T11:00:00Z", finished_at: null, skill: null } }),
    );
    expect(fromList).toEqual({ variant: "failed", label: "Last update failed", jobId: "j3" });
  });

  it("names the kind of a failed study job", () => {
    const fromList = libraryStatus(
      input({
        latestJob: { id: "j4", status: "failed", started_at: "2026-11-14T11:00:00Z", finished_at: null, skill: "citations" },
      }),
    );
    expect(fromList).toEqual({ variant: "failed", label: "Last citations job failed", jobId: "j4" });
    expect(
      libraryStatus(input({ lastFinishedStatus: "failed", lastFinishedJobId: "j5", lastFinishedJob: { skill: "quiz" } })).label,
    ).toBe("Last quiz job failed");
  });

  it("says Last job failed when the failed job's kind is not known", () => {
    expect(libraryStatus(input({ lastFinishedStatus: "failed", lastFinishedJobId: "j9" }))).toEqual({
      variant: "failed",
      label: "Last job failed",
      jobId: "j9",
    });
  });
  it("says Last job failed for a failed job of an unknown skill", () => {
    expect(
      libraryStatus(input({ lastFinishedStatus: "failed", lastFinishedJobId: "j6", lastFinishedJob: { skill: "fixture" } })).label,
    ).toBe("Last job failed");
  });

  it("a succeeded or cancelled last job leaves the pill idle", () => {
    expect(libraryStatus(input({ lastFinishedStatus: "succeeded", lastFinishedJobId: "j1" })).variant).toBe("idle");
    expect(libraryStatus(input({ lastFinishedStatus: "cancelled", lastFinishedJobId: "j1" })).variant).toBe("idle");
  });

  it("shows '2 running · 1 queued' while three jobs are live", () => {
    const status = libraryStatus(
      input({
        liveJobs: [
          job({ id: "a", course: "Bio" }),
          job({ id: "b", course: "Chem" }),
          job({ id: "c", course: "Bio", status: "queued" }),
        ],
      }),
    );
    expect(status).toEqual({ variant: "running", label: "2 running · 1 queued" });
  });

  it("drops the part that is zero when several jobs are live", () => {
    expect(
      libraryStatus(input({ liveJobs: [job({ id: "a" }), job({ id: "b" })] })).label,
    ).toBe("2 running");
    expect(
      libraryStatus(
        input({ liveJobs: [job({ id: "a", status: "queued" }), job({ id: "b", status: "queued" })] }),
      ).label,
    ).toBe("2 queued");
  });

  it("counts jobs of every library, not only the active one", () => {
    const status = libraryStatus(
      input({
        liveJobs: [job({ id: "a", root: "/k/fall" }), job({ id: "b", root: "/k/other" })],
        libraryNameOf: (root) => (root === "/k/other" ? "Other" : null),
      }),
    );
    expect(status.label).toBe("2 running");
  });

  it("keeps the one-job wording for a single job, whichever way it waits", () => {
    expect(libraryStatus(input({ liveJobs: [job({ status: "queued" })] }))).toEqual({
      variant: "running",
      label: "Queued",
      jobId: "job-1",
    });
    expect(
      libraryStatus(
        input({
          liveJobs: [job({ root: "/k/group", status: "queued" })],
          libraryNameOf: () => "Study group",
        }),
      ).label,
    ).toBe("Study group · Queued");
  });

  it("a queued job of a library held for a sync conflict says it waits for the conflict", () => {
    expect(
      libraryStatus(
        input({ liveJobs: [job({ status: "queued" })], conflictedRoots: ["/k/fall"] }),
      ).label,
    ).toBe("Waiting for sync conflict");
  });

  it("a running job still wins over the idle and failed history", () => {
    expect(
      libraryStatus(
        input({
          liveJobs: [job()],
          lastFinishedStatus: "failed",
          lastFinishedJobId: "old",
          latestJob: { id: "old", status: "failed", started_at: "1", finished_at: null },
        }),
      ).variant,
    ).toBe("running");
  });

  it("a queued job from the jobs list after a reload reads Job queued", () => {
    expect(
      libraryStatus(
        input({ latestJob: { id: "j2", status: "queued", started_at: "2026-11-14T11:59:00Z", finished_at: null } }),
      ),
    ).toEqual({ variant: "running", label: "Job queued", jobId: "j2" });
  });
});

describe("libraryStatus after a partly failed Update", () => {
  const ROOT = "/k/fall";

  beforeEach(() => resetJobStoreForTests());

  /** What the pill reads from the job store once nothing is live. */
  function pillInput(over: Partial<LibraryStatusInput> = {}): LibraryStatusInput {
    const s = useJobStore.getState();
    const failed = standingFailure(s, ROOT);
    return input({
      liveJobs: liveJobs(s) as PillJob[],
      lastFinishedStatus: s.lastFinishedStatus,
      lastFinishedJobId: s.lastFinishedJobId,
      standingFailure: failed ? { id: failed.id, kind: failed.kind } : null,
      latestJob: { id: "up-chem", status: "succeeded", started_at: "1794709451", finished_at: "1794709460" },
      lastFinishedJob: { skill: null },
      ...over,
    });
  }

  const end = (id: string, status: string) =>
    useJobStore.getState().finish({ job_id: id, status, summary: null, operation: "update", root: ROOT });

  it("still shows the failure when a sibling class job succeeds after it (council probe C2)", () => {
    // An Update split into up-bio and up-chem: Bio fails, then Chem succeeds.
    const store = useJobStore.getState();
    store.start("up-bio", { isUpdate: true, root: ROOT, course: "Bio" });
    store.start("up-chem", { isUpdate: true, root: ROOT, course: "Chem" });
    end("up-bio", "failed");
    end("up-chem", "succeeded");
    expect(libraryStatus(pillInput())).toEqual({
      variant: "failed",
      label: "Last update failed",
      jobId: "up-bio",
    });
  });

  it("still shows the failure when the sibling was cancelled after it", () => {
    const store = useJobStore.getState();
    store.start("up-bio", { isUpdate: true, root: ROOT, course: "Bio" });
    store.start("up-chem", { isUpdate: true, root: ROOT, course: "Chem" });
    end("up-bio", "failed");
    end("up-chem", "cancelled");
    expect(libraryStatus(pillInput({ latestJob: null })).variant).toBe("failed");
  });

  it("goes back to up to date once a job started after the failure succeeds", () => {
    const store = useJobStore.getState();
    store.start("up-bio", { isUpdate: true, root: ROOT, course: "Bio" });
    store.start("up-chem", { isUpdate: true, root: ROOT, course: "Chem" });
    end("up-bio", "failed");
    end("up-chem", "succeeded");
    store.start("up-bio-2", { isUpdate: true, root: ROOT, course: "Bio" });
    end("up-bio-2", "succeeded");
    expect(libraryStatus(pillInput()).variant).toBe("idle");
  });

  it("names a failed study job by its skill", () => {
    expect(
      libraryStatus(
        input({ standingFailure: { id: "q1", kind: "study", skill: "quiz" }, lastFinishedStatus: "succeeded" }),
      ),
    ).toEqual({ variant: "failed", label: "Last quiz job failed", jobId: "q1" });
    expect(
      libraryStatus(input({ standingFailure: { id: "q1", kind: "study" }, lastFinishedStatus: "succeeded" })).label,
    ).toBe("Last job failed");
  });

  describe("from the jobs list after a reload", () => {
    const row = (id: string, status: string, started_at: string, finished_at: string | null) => ({
      id,
      status,
      started_at,
      finished_at,
      skill: null,
    });

    it("shows the failed class job when its sibling, newest in the list, succeeded", () => {
      // up-bio failed at 1002; up-chem started with it (1000) and succeeded at 1005.
      const recentJobs = [
        row("up-chem", "succeeded", "1000", "1005"),
        row("up-bio", "failed", "1000", "1002"),
      ];
      expect(libraryStatus(input({ latestJob: recentJobs[0]!, recentJobs }))).toEqual({
        variant: "failed",
        label: "Last update failed",
        jobId: "up-bio",
      });
    });

    it("is up to date once a job that started after the failure ended is in the list", () => {
      const recentJobs = [
        row("up-bio-2", "succeeded", "1010", "1020"),
        row("up-chem", "succeeded", "1000", "1005"),
        row("up-bio", "failed", "1000", "1002"),
      ];
      expect(libraryStatus(input({ latestJob: recentJobs[0]!, recentJobs })).variant).toBe("idle");
    });
  });
});

describe("livePillJobLabel", () => {
  it("names the class, the kind and where the job is", () => {
    expect(livePillJobLabel(job({ course: "cell-biology", progress: { index: 2, total: 5 } }), false)).toBe(
      "Cell Biology · Update · 2 of 5",
    );
    expect(livePillJobLabel(job({ course: "chem", status: "queued" }), false)).toBe("Chem · Update · Queued");
  });

  it("says a queued job of a conflicted library waits for the conflict", () => {
    expect(livePillJobLabel(job({ course: "chem", status: "queued" }), true)).toBe(
      "Chem · Update · Waiting for sync conflict",
    );
  });

  it("uses the study job's label for the kind and the library name when there is no class", () => {
    expect(
      livePillJobLabel(job({ kind: "study", course: "bio", label: "Generating quiz" }), false),
    ).toBe("Bio · Generating quiz · Running…");
    expect(livePillJobLabel(job({ course: null }), false, "Study group")).toBe(
      "Study group · Update · Running…",
    );
  });
});
