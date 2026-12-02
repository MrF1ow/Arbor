import type { QueryClient } from "@tanstack/react-query";
import { useQueryClient } from "@tanstack/react-query";
import { useEffect, useRef } from "react";

import { flashcardJobArgs } from "~/domain/flashcards";
import { JOB_START_LABEL } from "~/domain/job-labels";
import { quizJobArgs } from "~/domain/quiz";
import { selectionsFromPending } from "~/domain/update";
import { formatWorkerEvent } from "~/domain/worker-events";
import { effectiveProvider } from "~/domain/library-role";
import { PROVIDER_FALLBACK, signedOutJobMessage } from "~/domain/provider";
import type {
  AuthStatus,
  JobFinished,
  JobQueuedEvent,
  JobStartedEvent,
  KnowledgeSettings,
  PendingSource,
  Settings,
  SyncWarningEvent,
  UpdatePlan,
  WorkerEvent,
} from "~/domain/types";
import { fetchAuthStatus } from "~/lib/auth-refresh";
import { invoke, subscribe, type SyncStateRow } from "~/lib/ipc";
import { mergeLatePending, onJobFinished, type JobFinishedState } from "~/lib/job-finished";
import { reloadLibraryAfterSync } from "~/lib/library-reload";
import { useEffectiveProvider } from "~/lib/queries/effective-provider";
import { startUpdateJobsInStore } from "~/lib/queries/jobs";
import { qk } from "~/lib/queries/keys";
import { useSettings } from "~/lib/queries/settings";
import { useSyncStatesSync } from "~/lib/queries/sync";
import {
  applyWorkerEventToJobProgress,
  AUTO_TRIGGER,
  jobForClass,
  useJobStore,
  type JobStartOptions,
} from "~/stores/job-store";
import { syncStateOf, useSyncUiStore } from "~/stores/sync-ui-store";
import { useUiStore } from "~/stores/ui-store";
import { toast } from "sonner";
import { useUpdatePlanStore, type UpdatePlanTrigger } from "~/stores/update-plan-store";

let suppressWatchUntil = 0;

export function suppressWatch(ms: number) {
  suppressWatchUntil = Date.now() + ms;
}

export function getSuppressWatchUntilForTests() {
  return suppressWatchUntil;
}

export function resetSuppressWatchForTests() {
  suppressWatchUntil = 0;
}

/** How long one job's chained follow-up (settings read, study job start) may hold the chain. */
export const JOB_FOLLOW_UP_TIMEOUT_MS = 60_000;
let jobFollowUpTimeoutMs = JOB_FOLLOW_UP_TIMEOUT_MS;

export function setJobFollowUpTimeoutForTests(ms: number | null) {
  jobFollowUpTimeoutMs = ms ?? JOB_FOLLOW_UP_TIMEOUT_MS;
}

const STUDY_SKILLS = ["flashcards", "quiz", "concepts", "diagrams", "citations"] as const;

function invalidateCourseStudyKeys(
  queryClient: QueryClient,
  root: string,
  course: string,
) {
  void queryClient.invalidateQueries({ queryKey: qk.digests(root, course) });
  void queryClient.invalidateQueries({ queryKey: qk.courseOverview(root, course) });
  void queryClient.invalidateQueries({ queryKey: qk.studyJson(root, course, "flashcards.json") });
  void queryClient.invalidateQueries({ queryKey: qk.studyJson(root, course, "quiz.json") });
  void queryClient.invalidateQueries({ queryKey: qk.studyJson(root, course, "concepts.json") });
  void queryClient.invalidateQueries({ queryKey: qk.studyJson(root, course, "citations.json") });
  void queryClient.invalidateQueries({ queryKey: qk.quizProgress(root, course) });
  void queryClient.invalidateQueries({ queryKey: qk.studyPlan(root, course) });
  void queryClient.invalidateQueries({ queryKey: qk.studyPlanStatus(root, course) });
  void queryClient.invalidateQueries({ queryKey: qk.digestStats(root, course) });
  void queryClient.invalidateQueries({ queryKey: qk.courseStats(root, course) });
  void queryClient.invalidateQueries({ queryKey: ["markdown", root] });
  for (const skill of STUDY_SKILLS) {
    void queryClient.invalidateQueries({ queryKey: qk.studyArtifactStale(root, course, skill) });
  }
}

export function invalidateAfterJobFinished(
  queryClient: QueryClient,
  root: string,
  course: string | null,
) {
  void queryClient.invalidateQueries({ queryKey: qk.jobs(root) });
  void queryClient.invalidateQueries({ queryKey: ["jobEvents", root] });
  // Today and the sidebar due counts cover every library; a finished job can change any class.
  void queryClient.invalidateQueries({ queryKey: qk.today() });
  void queryClient.invalidateQueries({ queryKey: qk.readingState(root) });
  void queryClient.invalidateQueries({ queryKey: ["digestStats", root] });
  if (course) {
    invalidateCourseStudyKeys(queryClient, root, course);
  }
}

export function handleFilesChanged(
  queryClient: QueryClient,
  root: string,
  activeRoot: string | null,
) {
  if (!activeRoot || root !== activeRoot) {
    return;
  }
  if (Date.now() < suppressWatchUntil) {
    return;
  }
  void queryClient.invalidateQueries({ queryKey: qk.library(root) });
  void queryClient.invalidateQueries({ queryKey: qk.courses(root) });
  void queryClient.invalidateQueries({ queryKey: ["digests", root] });
  void queryClient.invalidateQueries({ queryKey: ["courseOverview", root] });
}

function providerDisplayLabel(providerId: string): string {
  const row = PROVIDER_FALLBACK.find((p) => p.id === providerId);
  return row?.label ?? providerId;
}

export type PresentUpdatePlanDeps = {
  getKnowledgeSettings: (root: string) => Promise<KnowledgeSettings>;
  planUpdate: (root: string) => Promise<UpdatePlan>;
  /** One job id per class the Update split into; empty when every class was already queued. */
  startUpdate: (root: string, input: Record<string, unknown>) => Promise<string[]>;
  checkAuth: (provider: string) => Promise<AuthStatus>;
  setPendingPlan: (
    pending: PendingSource[] | null,
    open: boolean,
    trigger: UpdatePlanTrigger,
  ) => void;
  appendJobLine: (line: string) => void;
  providerId: string;
  modelId: string | null;
  reason: "watch" | "import";
  knowledgeSettings?: KnowledgeSettings;
};

export async function presentUpdatePlan(root: string, deps: PresentUpdatePlanDeps) {
  try {
    const ks = deps.knowledgeSettings ?? (await deps.getKnowledgeSettings(root));
    const plan = await deps.planUpdate(root);
    if (plan.pending.length === 0) {
      if (deps.reason === "import") {
        deps.appendJobLine("Nothing to process");
      }
      return;
    }
    deps.appendJobLine(
      deps.reason === "watch"
        ? `Folder watch detected ${plan.pending.length} file(s) to process.`
        : `Added files. ${plan.pending.length} file(s) to process.`,
    );
    if (ks.auto_update) {
      const auth = await deps.checkAuth(deps.providerId);
      if (!auth.authenticated) {
        deps.setPendingPlan(
          plan.pending,
          true,
          deps.reason === "watch" ? "watch" : "manual",
        );
        const label = providerDisplayLabel(deps.providerId);
        deps.appendJobLine(
          `Auto-update waiting for ${label} auth. Review and Confirm when ready. ${signedOutJobMessage(label, auth.reason ?? "")}`,
        );
        return;
      }
      if (!deps.modelId) {
        deps.setPendingPlan(
          plan.pending,
          true,
          deps.reason === "watch" ? "watch" : "manual",
        );
        return;
      }
      const jobIds = await deps.startUpdate(root, {
        model: deps.modelId,
        provider: deps.providerId,
        selections: selectionsFromPending(plan.pending),
        trigger: deps.reason === "watch" ? "watch" : "manual",
      });
      startUpdateJobsInStore(jobIds, root);
      return;
    }
    deps.setPendingPlan(
      plan.pending,
      true,
      deps.reason === "watch" ? "watch" : "manual",
    );
    deps.appendJobLine("Review the detected files and Confirm when ready.");
  } catch (error) {
    deps.appendJobLine(
      deps.reason === "watch" ? `Watch plan failed: ${error}` : `Plan failed: ${error}`,
    );
  }
}

export type WatchTriggerDeps = Omit<
  PresentUpdatePlanDeps,
  "reason" | "appendJobLine" | "knowledgeSettings"
> & {
  appendJobLine: PresentUpdatePlanDeps["appendJobLine"];
};

export async function handleWatchTriggered(root: string, activeRoot: string | null, deps: WatchTriggerDeps) {
  if (!activeRoot || root !== activeRoot) {
    return;
  }
  if (Date.now() < suppressWatchUntil) {
    return;
  }
  const ks = await deps.getKnowledgeSettings(root);
  if (!ks.watch_enabled) {
    return;
  }
  await presentUpdatePlan(root, { ...deps, reason: "watch", knowledgeSettings: ks });
}

export async function presentUpdatePlanAfterImport(root: string) {
  const settings = await invoke<Settings>("get_settings");
  const library = await invoke<{ present?: boolean; provider?: { id: string; model: string } }>(
    "library_show",
    { root },
  );
  const libraryProvider =
    library.present === true && library.provider ? library.provider : null;
  const effective = effectiveProvider({
    root,
    settingsProviderId: settings.provider_id?.trim() || "codex",
    settingsModelId: settings.model_id ?? null,
    overrides: settings.provider_overrides ?? [],
    libraryProvider,
  });
  await presentUpdatePlan(root, {
    reason: "import",
    providerId: effective.providerId,
    modelId: effective.modelId,
    getKnowledgeSettings: (r) => invoke("get_knowledge_settings", { root: r }),
    planUpdate: (r) => invoke("plan_update", { root: r }),
    startUpdate: (r, input) => invoke<string[]>("start_update", { root: r, ...input }),
    checkAuth: (provider) => fetchAuthStatus(provider, true),
    setPendingPlan: (pending, open, trigger) =>
      useUpdatePlanStore.getState().setPendingPlan(pending, open, trigger),
    appendJobLine: (line) => useJobStore.getState().append(line),
  });
}

export function handleWorkerProgressSideEffects(
  queryClient: QueryClient,
  ev: WorkerEvent,
  ctx: {
    root: string | null;
    course: string | null;
    providerLabel: string;
    /** The job the event came from; absent for a library-level line. */
    jobId?: string | null;
  },
) {
  applyWorkerEventToJobProgress(ev, ctx.jobId);
  switch (ev.type) {
    case "committed":
    case "sync_done":
      if (ctx.root) {
        reloadLibraryAfterSync(queryClient, ctx.root, ctx.course);
      }
      break;
    case "worker_exit":
      if (ctx.root) {
        void queryClient.invalidateQueries({ queryKey: qk.jobs(ctx.root) });
      }
      break;
    case "sync_conflict":
      if (ctx.root) {
        // The conflict belongs to the library the event names, which may not be the one on
        // screen (Q44): its dialog opens, not the active library's.
        const conflictRoot = ctx.root;
        useSyncUiStore.getState().openSyncConflict(conflictRoot);
        void queryClient.invalidateQueries({ queryKey: qk.syncConflict(conflictRoot) });
        toast.error("Sync conflict.", {
          action: {
            label: "Resolve conflicts",
            onClick: () => useSyncUiStore.getState().openSyncConflict(conflictRoot),
          },
        });
      }
      break;
    default:
      break;
  }
  return formatWorkerEvent(ev, ctx.providerLabel);
}

type WorkerEventsBridgeContext = {
  activeRoot: string | null;
  providerId: string;
  modelId: string | null;
  queryClient: QueryClient;
  finish: (payload: JobFinished) => void;
  startJob: (jobId: string, opts?: JobStartOptions) => void;
};

/** One line waiting for the next animation frame, with the job and step it belongs to. */
type PendingLine = { line: string; jobId: string | null };

function jobStartOptions(
  event: JobQueuedEvent | JobStartedEvent,
  status: "queued" | "running",
): JobStartOptions {
  return {
    isUpdate: event.kind === "update",
    kind: event.kind,
    root: event.root,
    course: event.course,
    status,
    ...("trigger" in event ? { trigger: event.trigger } : {}),
    ...(event.kind === "update" ? { label: JOB_START_LABEL.update } : {}),
  };
}

export function WorkerEventsBridge() {
  const queryClient = useQueryClient();
  const settings = useSettings();
  const activeRoot = settings.data?.active_root ?? settings.data?.knowledge_root ?? null;
  const effective = useEffectiveProvider(activeRoot);
  const finish = useJobStore((s) => s.finish);
  const startJob = useJobStore((s) => s.start);
  const jobStateRef = useRef<JobFinishedState>({ pendingAutoQuiz: [] });
  // Each job-finished handler awaits IPC calls between reading `jobStateRef` and writing it back,
  // so two jobs ending together would start from the same state and the last write would drop
  // the other's. The handlers run one after another on this chain instead.
  const jobFinishedChainRef = useRef<Promise<void>>(Promise.resolve());
  const ctxRef = useRef<WorkerEventsBridgeContext>({
    activeRoot: null,
    providerId: "codex",
    modelId: null,
    queryClient,
    finish,
    startJob,
  });

  // The startup `arbor://sync-state` is sent before this window listens; read it instead.
  useSyncStatesSync(activeRoot);

  useEffect(() => {
    ctxRef.current = {
      activeRoot,
      providerId: effective.providerId ?? ctxRef.current.providerId,
      modelId: effective.modelId,
      queryClient,
      finish,
      startJob,
    };
  });

  useEffect(() => {
    let pendingLines: PendingLine[] = [];
    const pendingSteps = new Map<string, string | null>();
    let flushRaf: number | null = null;

    const flushProgressBatch = () => {
      flushRaf = null;
      const store = useJobStore.getState();
      // Consecutive lines of one job go in together, in the order they arrived.
      const groups: { jobId: string | null; lines: string[] }[] = [];
      for (const { line, jobId } of pendingLines) {
        const last = groups[groups.length - 1];
        if (last && last.jobId === jobId) {
          last.lines.push(line);
        } else {
          groups.push({ jobId, lines: [line] });
        }
      }
      pendingLines = [];
      for (const group of groups) {
        store.appendBatch(group.lines, group.jobId);
      }
      for (const [jobId, step] of pendingSteps) {
        store.setStep(jobId, step);
      }
      pendingSteps.clear();
    };

    const queueProgress = (line: string, jobId: string | null, step: string | null | undefined) => {
      pendingLines.push({ line, jobId });
      if (jobId && step !== undefined) {
        pendingSteps.set(jobId, step);
      }
      if (flushRaf == null) {
        flushRaf = requestAnimationFrame(flushProgressBatch);
      }
    };

    const disposeProgress = subscribe<{
      line: string;
      job_id?: string | null;
      root?: string | null;
    }>("arbor://progress", (event) => {
      const ctx = ctxRef.current;
      // The line names the library and job it came from: a job in another library must refresh
      // that library, not the one on screen, and its steps and lines belong to that job only.
      const root = event.payload.root ?? ctx.activeRoot;
      const jobId = event.payload.job_id ?? null;
      try {
        const parsed = JSON.parse(event.payload.line) as WorkerEvent;
        const lastCourse = useUiStore.getState().lastCourse;
        const course = lastCourse && lastCourse.root === root ? lastCourse.course : null;
        const formatted = handleWorkerProgressSideEffects(ctx.queryClient, parsed, {
          root,
          course,
          providerLabel: providerDisplayLabel(ctx.providerId),
          jobId,
        });
        queueProgress(formatted.line, jobId, formatted.step);
      } catch {
        queueProgress(event.payload.line, jobId, null);
      }
    });

    return () => {
      if (flushRaf != null) {
        cancelAnimationFrame(flushRaf);
      }
      disposeProgress();
    };
  }, []);

  useEffect(() => {
    const refreshJobs = (root: string) => {
      void queryClient.invalidateQueries({ queryKey: qk.jobs(root) });
    };

    const disposeQueued = subscribe<JobQueuedEvent>("arbor://job-queued", (event) => {
      ctxRef.current.startJob(event.payload.job_id, jobStartOptions(event.payload, "queued"));
      refreshJobs(event.payload.root);
    });

    const disposeStarted = subscribe<JobStartedEvent>("arbor://job-started", (event) => {
      ctxRef.current.startJob(event.payload.job_id, jobStartOptions(event.payload, "running"));
      refreshJobs(event.payload.root);
    });

    const disposeSyncState = subscribe<SyncStateRow>("arbor://sync-state", (event) => {
      const { root, state, running } = event.payload;
      const before = syncStateOf(useSyncUiStore.getState(), root).state;
      useSyncUiStore.getState().setSyncState(root, state, running);
      void queryClient.invalidateQueries({ queryKey: qk.sync(root) });
      if (before !== "idle" && state === "idle") {
        // A sync that ended (an owed sync after jobs, Continue, Abort) may have pulled commits.
        const lastCourse = useUiStore.getState().lastCourse;
        const course = lastCourse && lastCourse.root === root ? lastCourse.course : null;
        reloadLibraryAfterSync(queryClient, root, course);
      }
    });

    const disposeSyncWarning = subscribe<SyncWarningEvent>("arbor://sync-warning", (event) => {
      const { message } = event.payload;
      useJobStore.getState().append(`Sync warning: ${message}`);
      toast.warning(`Sync warning: ${message}`);
    });

    const disposeFinished = subscribe<JobFinished>("arbor://job-finished", (event) => {
      const ctx = ctxRef.current;
      const entry = useJobStore.getState().jobs[event.payload.job_id];
      const wasUpdateJob = entry?.kind === "update";
      const jobCourse = entry?.course ?? null;
      // Only the job that ended changes: every other job keeps its own status.
      ctx.finish(event.payload);
      const lastCourse = useUiStore.getState().lastCourse;
      const currentCourse =
        lastCourse && lastCourse.root === ctx.activeRoot ? lastCourse.course : null;
      // Refresh what the job touched now: it reads no chained state, so it never waits behind
      // another job's follow-up.
      invalidateAfterJobFinished(
        ctx.queryClient,
        event.payload.root || ctx.activeRoot || "",
        jobCourse ?? currentCourse,
      );
      const runFinished = async () => {
        const startState = jobStateRef.current;
        let timedOut = false;
        let timer: ReturnType<typeof setTimeout> | undefined;
        const work = onJobFinished(
          event.payload,
          {
            wasUpdateJob,
            jobCourse,
            currentCourse,
            activeRoot: ctx.activeRoot,
            getKnowledgeSettings: (root) =>
              invoke("get_knowledge_settings", { root }),
            // Already refreshed above, when the event arrived.
            invalidateAfterJob: () => {},
            startFlashcardsJob: async (force, course) => {
              if (!ctx.activeRoot || !ctx.modelId) {
                return null;
              }
              // The user may have queued this class's flashcards while the digest ran (I10), and
              // the backend does not dedupe study jobs: start none, and let the quiz wait on that
              // job instead.
              const live = jobForClass(
                useJobStore.getState(),
                ctx.activeRoot,
                course,
                "flashcards",
              );
              if (live) {
                return live.id;
              }
              const jobId = await invoke<string>(
                "start_study_job",
                flashcardJobArgs(ctx.activeRoot, course, force, ctx.modelId, ctx.providerId),
              );
              ctx.startJob(jobId, {
                label: JOB_START_LABEL.flashcards,
                skill: "flashcards",
                // No one started this job: a failed Update stays Failed past it (Q20).
                trigger: AUTO_TRIGGER,
                root: ctx.activeRoot,
                course,
                status: "queued",
              });
              // The quiz waits for this job and no other.
              return jobId;
            },
            startQuizJob: async (force, course) => {
              if (!ctx.activeRoot || !ctx.modelId) {
                return;
              }
              if (jobForClass(useJobStore.getState(), ctx.activeRoot, course, "quiz")) {
                return;
              }
              const jobId = await invoke<string>(
                "start_study_job",
                quizJobArgs(ctx.activeRoot, course, force, ctx.modelId, ctx.providerId),
              );
              ctx.startJob(jobId, {
                label: JOB_START_LABEL.quiz,
                skill: "quiz",
                trigger: AUTO_TRIGGER,
                root: ctx.activeRoot,
                course,
                status: "queued",
              });
            },
          },
          startState,
        ).then((next) => {
          if (jobStateRef.current === startState) {
            jobStateRef.current = next;
            return;
          }
          // Others have written state since this follow-up started: a late answer is merged in
          // while it ran, or it gave up and the chain went on without it. Apply only what this
          // follow-up changed, so it never overwrites what they wrote (C12, C18).
          const merged = mergeLatePending(jobStateRef.current, startState, next);
          jobStateRef.current = merged.state;
          for (const entry of merged.dropped) {
            useJobStore
              .getState()
              .append(
                `Auto quiz for ${entry.course} dropped: a newer flashcards job of the class is already waiting for it.`,
              );
          }
        });
        // A call that never answers (a hung auth check) must not stop every later job's
        // follow-up: after a bound the chain moves on and that job's result is dropped.
        const giveUp = new Promise<void>((resolve) => {
          timer = setTimeout(() => {
            timedOut = true;
            useJobStore
              .getState()
              .append("Follow-up after a job ended took too long; later jobs go ahead without it.");
            resolve();
          }, jobFollowUpTimeoutMs);
        });
        work.catch((error) => {
          if (timedOut) {
            useJobStore.getState().append(`Follow-up after a job ended failed: ${String(error)}`);
          }
        });
        try {
          await Promise.race([work, giveUp]);
        } finally {
          clearTimeout(timer);
        }
      };
      // A failed handler must not stop the ones queued behind it: say so in the log and go on.
      jobFinishedChainRef.current = jobFinishedChainRef.current.then(runFinished).catch((error) => {
        useJobStore.getState().append(`Follow-up after a job ended failed: ${String(error)}`);
      });
    });

    const disposeFiles = subscribe<{ root: string }>("arbor://files-changed", (event) => {
      const ctx = ctxRef.current;
      handleFilesChanged(ctx.queryClient, event.payload.root, ctx.activeRoot);
      void handleWatchTriggered(event.payload.root, ctx.activeRoot, {
        getKnowledgeSettings: (root) => invoke("get_knowledge_settings", { root }),
        planUpdate: (root) => invoke("plan_update", { root }),
        startUpdate: (root, input) => invoke<string[]>("start_update", { root, ...input }),
        checkAuth: (provider) => fetchAuthStatus(provider, true),
        setPendingPlan: (pending, open, trigger) =>
          useUpdatePlanStore.getState().setPendingPlan(pending, open, trigger),
        appendJobLine: (line) => useJobStore.getState().append(line),
        providerId: ctx.providerId,
        modelId: ctx.modelId,
      });
    });

    return () => {
      disposeQueued();
      disposeStarted();
      disposeSyncState();
      disposeSyncWarning();
      disposeFinished();
      disposeFiles();
    };
  }, [queryClient]);

  return null;
}
