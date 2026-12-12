import type { QueryClient } from "@tanstack/react-query";
import { useQueryClient } from "@tanstack/react-query";
import { useEffect, useRef } from "react";

import { flashcardJobArgs } from "~/domain/flashcards";
import { JOB_START_LABEL } from "~/domain/job-labels";
import { quizJobArgs } from "~/domain/quiz";
import { isRemoteLibrary, selectionsFromPending, splitReviewRows } from "~/domain/update";
import { formatWorkerEvent } from "~/domain/worker-events";
import { effectiveProvider, viewerBlocksWrite } from "~/domain/library-role";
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
import { applyAutoNames, errorMessage, invoke, libraryShow, subscribe, type SyncStateRow } from "~/lib/ipc";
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

/** The libraries with a call to `apply_auto_names` out: no second call goes out beside it. */
const autoNamesInFlight = new Set<string>();

/**
 * The libraries whose jobs have run since the last call: the next time one goes from busy to idle,
 * it asks for a call (RFC I9, D19). Only a job produces a source to name, once its digest is
 * written. The call itself is a library command, and a sync it begins is the library's own: the
 * edges those make (`{idle, 1}`, `{syncing, 0}`, `{idle, 0}`, in whatever order they reach the
 * webview, and again each time a failed sync is owed) arm nothing, so a call never asks for the
 * next one (F146, F147). A user command that moves a source (New lecture, Replace) arms nothing
 * either: the source is named once it has been digested.
 */
const autoNamesArmed = new Set<string>();

/**
 * The libraries whose idle edge came while their call was out. That call goes on to ask once more
 * when it returns, so a job that ended while it was out still gets its own call.
 */
const autoNamesAskAfter = new Set<string>();

/**
 * How long after a refusal that says the library was busy the call is made once more. The refused
 * call registered as a command before it waited for the library, so it made its own edges: a flag
 * left armed for the next idle edge would take the late `{idle, 0}` of that very call and ask
 * again, round after round, for as long as the library stays busy. A timer takes no edge, and a
 * holder that sends no sync state (a commit's sync) has no edge to wait for anyway.
 */
export const AUTO_NAMES_BUSY_RETRY_MS = 5000;
let autoNamesBusyRetryMs = AUTO_NAMES_BUSY_RETRY_MS;
const autoNamesRetryTimers = new Map<string, ReturnType<typeof setTimeout>>();

export function setAutoNamesBusyRetryForTests(ms: number | null) {
  autoNamesBusyRetryMs = ms ?? AUTO_NAMES_BUSY_RETRY_MS;
}

export function resetAutoNamesForTests() {
  autoNamesInFlight.clear();
  autoNamesArmed.clear();
  autoNamesAskAfter.clear();
  for (const timer of autoNamesRetryTimers.values()) {
    clearTimeout(timer);
  }
  autoNamesRetryTimers.clear();
  autoNamesBusyRetryMs = AUTO_NAMES_BUSY_RETRY_MS;
  autoNamesFlights.clear();
  autoNamesKeptOut.clear();
  autoNamesAnsweredEmpty.clear();
}

export function autoNamesInFlightForTests(root: string): boolean {
  return autoNamesInFlight.has(root);
}

/**
 * What the library's `arbor://sync-state` edges said while a call to `apply_auto_names` was out.
 * Rust answers a call it refused (a job runs, a sync runs, a conflict holds the library) with the
 * same empty result as a call that found nothing to name, so the edges are what tell them apart:
 * a call the library took registers as a command, and that is an `{idle, running >= 1}` of its own.
 */
type AutoNamesFlight = {
  /** The library took the call (its `{idle, running >= 1}` came) and no conflict has held it since. */
  admitted: boolean;
  /** A hold (a sync, a conflict) ended before the library took the call. */
  holdEnded: boolean;
};
const autoNamesFlights = new Map<string, AutoNamesFlight>();

/**
 * The libraries whose last call came back empty without its own busy period being seen, so the
 * library may have kept it out: the next time a hold (a sync, a conflict) ends there, one more call
 * is asked for (F148, C168). It holds for the start call and every idle-edge call alike, and a
 * call the library took clears it: `{idle, running >= 1}` is a command's own busy period, whether it
 * reaches the webview before the answer or after it.
 */
const autoNamesKeptOut = new Set<string>();

/**
 * The libraries whose last call came back empty, until the next idle edge there. A conflict that
 * reaches the webview only after that answer (the library took the call, then found itself held
 * after the repo-lock wait) kept the call out, whatever its own busy period said: the end of that
 * conflict asks once more (C171).
 */
const autoNamesAnsweredEmpty = new Set<string>();

/**
 * One `arbor://sync-state` edge of `root`, as the call that is out (if any) sees it. A call the
 * library took is never asked again for the sync its own finish begins (`{syncing, 0}` after its
 * `{idle, 1}`), which is how a call whose every run begins an owed sync that fails stays one call.
 * A conflict is the exception: a call taken and then found the library held by one was kept out.
 */
function noteAutoNamesEdge(
  root: string,
  previous: SyncStateRow["state"],
  state: SyncStateRow["state"],
  running: number,
) {
  const flight = autoNamesFlights.get(root);
  if (!flight && state === "conflict" && autoNamesAnsweredEmpty.delete(root)) {
    autoNamesKeptOut.add(root);
    return;
  }
  if (state === "idle" && running === 0) {
    autoNamesAnsweredEmpty.delete(root);
  }
  if (state === "idle" && running >= 1) {
    autoNamesKeptOut.delete(root);
    if (flight) {
      flight.admitted = true;
      flight.holdEnded = false;
    }
    return;
  }
  if (!flight) {
    return;
  }
  if (state === "conflict") {
    flight.admitted = false;
  } else if (previous !== "idle" && state === "idle" && running === 0 && !flight.admitted) {
    flight.holdEnded = true;
  }
}

/** A job of `root` has run, or is about to end: its next busy-to-idle edge asks for a call. */
function armAutoNames(root: string) {
  if (root) {
    autoNamesArmed.add(root);
  }
}

/**
 * `root` went from busy to idle. A library whose jobs have not run since the last call asks for no
 * call. One whose call is still out asks once that call returns, not beside it.
 */
function askAutoNamesAtIdle(queryClient: QueryClient, root: string) {
  if (!autoNamesArmed.has(root)) {
    return;
  }
  if (autoNamesInFlight.has(root)) {
    autoNamesAskAfter.add(root);
    return;
  }
  autoNamesArmed.delete(root);
  void runAutoNames(queryClient, root);
}

/**
 * Whether the user can only view `root`. The worker refuses `apply_auto_names` to a viewer before
 * it looks at a single source (a toast at every launch), and the RFC limits the auto-name to people
 * who can write the library, as rename is (I9, C161). A role that can't be read asks, as the
 * update review does.
 */
async function canOnlyView(queryClient: QueryClient, root: string): Promise<boolean> {
  try {
    const library = await queryClient.ensureQueryData({
      queryKey: qk.library(root),
      queryFn: () => libraryShow(root),
    });
    return library.present === true && viewerBlocksWrite(library.role);
  } catch {
    return false;
  }
}

/** The refusal `apply_auto_names` gives when a sync or another writer holds the library (plain string). */
const LIBRARY_BUSY_REFUSAL = "The library is busy";

/** Call once more after a busy refusal; that call's own busy refusal is not retried. */
function retryAutoNamesAfterPause(queryClient: QueryClient, root: string) {
  if (autoNamesRetryTimers.has(root)) {
    return;
  }
  autoNamesRetryTimers.set(
    root,
    setTimeout(() => {
      autoNamesRetryTimers.delete(root);
      void runAutoNames(queryClient, root, false);
    }, autoNamesBusyRetryMs),
  );
}

/**
 * Suppress the watcher for a call that may move files, and take the suppression back for a call
 * that moved none: the auto-name asks at every idle edge, and a file the user drops into the class
 * folder just after a job ended is not one of its moves. Someone else's later suppression stays.
 */
export function suppressWatchForCall(ms: number): () => void {
  const previous = suppressWatchUntil;
  suppressWatch(ms);
  const mine = suppressWatchUntil;
  return () => {
    if (suppressWatchUntil === mine) {
      suppressWatchUntil = previous;
    }
  };
}

/**
 * Name the flagged sources of a library after their lectures' titles (RFC I9, D19). Called at start
 * and when the library goes from busy to idle after a job (`askAutoNamesAtIdle`), never with an SSH
 * worker (the caller checks), and with the folder watcher suppressed: the files it moves are not
 * new files. The call registers as a library command itself, so the library emits `{idle, 1}` and
 * `{idle, 0}` around it, and a sync it begins as well when one is owed. None of that asks for
 * another call: only a job arms the next one (`autoNamesArmed`).
 *
 * A call made while a job or a sync holds the library, or a conflict, comes back empty. The idle
 * edge that ends a job asks again; for a hold no job ends, the rule is the same for the start call
 * and every idle-edge call: an empty answer whose own busy period was not seen may have been a
 * refusal, so one more call is asked for at the first end of a hold (`autoNamesKeptOut`, or at
 * once when the hold ended while the call was out). A call that ran (it moved a file, had failures
 * to report, or was refused for a reason other than a busy library) asks nothing more (C165,
 * C167). A library the user can only view is not asked (`canOnlyView`, C161). A refusal that says
 * the library was busy is tried once more after a pause (`AUTO_NAMES_BUSY_RETRY_MS`); any other
 * refusal waits for the next job. Moves need no toast (the queries refresh); a line for a source
 * that could not be named is a toast, and so is a refusal, which is a plain string.
 */
export async function runAutoNames(
  queryClient: QueryClient,
  root: string,
  retryIfBusy = true,
): Promise<void> {
  if (autoNamesInFlight.has(root)) {
    return;
  }
  autoNamesInFlight.add(root);
  // What the edges say from here to the answer. A hold that ends while the role is read counts too:
  // the call is sent after it, and the library takes it (C167).
  autoNamesFlights.set(root, { admitted: false, holdEnded: false });
  let lift = () => {};
  let ran = false;
  let sent = false;
  try {
    if (await canOnlyView(queryClient, root)) {
      return;
    }
    lift = suppressWatchForCall(5000);
    sent = true;
    const result = await applyAutoNames(root);
    const failures = result?.failures ?? [];
    ran = (result?.moves ?? []).length > 0 || failures.length > 0;
    if ((result?.moves ?? []).length === 0) {
      lift();
    } else {
      void queryClient.invalidateQueries({ queryKey: qk.library(root) });
      void queryClient.invalidateQueries({ queryKey: qk.courses(root) });
      void queryClient.invalidateQueries({ queryKey: ["digests", root] });
      void queryClient.invalidateQueries({ queryKey: ["courseOverview", root] });
    }
    if (failures.length > 0) {
      toast.error("Couldn't name some files after their lectures.", {
        description: failures.join("\n"),
      });
    }
  } catch (error) {
    lift();
    const message = errorMessage(error);
    const busy = message.startsWith(LIBRARY_BUSY_REFUSAL);
    // Any answer but the busy refusal says the call was taken and ran: it failed on a source.
    ran = !busy;
    if (retryIfBusy && busy) {
      retryAutoNamesAfterPause(queryClient, root);
    }
    toast.error(message);
  } finally {
    autoNamesInFlight.delete(root);
    // A call that was never sent (a library the user can only view) was kept out by nothing.
    const sighting = sent ? autoNamesFlights.get(root) : undefined;
    autoNamesFlights.delete(root);
    if (sighting && !ran) {
      autoNamesAnsweredEmpty.add(root);
    } else {
      autoNamesAnsweredEmpty.delete(root);
    }
    if (ran && sighting) {
      // It named what was flagged or failed on it: the library took it, whatever its edges said.
      sighting.admitted = true;
    }
    let askAgain = autoNamesAskAfter.delete(root);
    if (sighting && !sighting.admitted) {
      if (sighting.holdEnded) {
        // The hold ended while the call was out and nothing says the library took it after that.
        armAutoNames(root);
        askAgain = true;
      } else {
        autoNamesKeptOut.add(root);
      }
    }
    if (askAgain) {
      askAutoNamesAtIdle(queryClient, root);
    }
  }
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
  /**
   * The library's worker runs over SSH (its `worker_id` in settings, Q155). An auto-update run
   * then holds nothing back, as the review's Confirm doesn't (D23, Q188, Q210). Absent counts as local.
   */
  remote?: boolean;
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
    const trigger = deps.reason === "watch" ? "watch" : "manual";
    if (ks.auto_update) {
      // A different file nobody chose to rebuild and a "Replace not finished" source are never
      // digested without the user's choice, whatever the setting says (Q162, Q207): the run starts
      // a job for the other items and hands these to the review, which replaces the plan of one
      // already open (Q171, Q211). Owed work counts as an item to start (Q223).
      const { sendable, heldBack } = splitReviewRows(plan.pending, deps.remote === true);
      const owed = (plan.synthesis_pending ?? []).length > 0;
      if (sendable.length === 0 && !owed) {
        deps.setPendingPlan(heldBack, true, trigger);
        deps.appendJobLine("Review the files that need your choice.");
        return;
      }
      const auth = await deps.checkAuth(deps.providerId);
      if (!auth.authenticated) {
        deps.setPendingPlan(plan.pending, true, trigger);
        const label = providerDisplayLabel(deps.providerId);
        deps.appendJobLine(
          `Auto-update waiting for ${label} auth. Review and Confirm when ready. ${signedOutJobMessage(label, auth.reason ?? "")}`,
        );
        return;
      }
      if (!deps.modelId) {
        deps.setPendingPlan(plan.pending, true, trigger);
        return;
      }
      const jobIds = await deps.startUpdate(root, {
        model: deps.modelId,
        provider: deps.providerId,
        selections: selectionsFromPending(sendable),
        trigger,
      });
      startUpdateJobsInStore(jobIds, root);
      if (heldBack.length > 0) {
        deps.setPendingPlan(heldBack, true, trigger);
        deps.appendJobLine("Review the files that need your choice.");
      }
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
    remote: isRemoteLibrary(settings, root),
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
  settings: Settings | undefined;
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
    settings: undefined,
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
      settings: settings.data,
      providerId: effective.providerId ?? ctxRef.current.providerId,
      modelId: effective.modelId,
      queryClient,
      finish,
      startJob,
    };
  });

  // The last `arbor://sync-state` of each library as it was announced. The store keeps no row for
  // an idle library, so a count of running jobs next to "idle" lives only here: the busy-to-idle
  // edge the auto-name waits for is `{idle, running: 1}` and then `{idle, running: 0}`.
  const lastSyncSeenRef = useRef(new Map<string, { state: SyncStateRow["state"]; running: number }>());
  // The jobs whose `arbor://job-started` this window saw and whose end it has not: each armed the
  // auto-name as it started (`armAutoNames`), so its end arms nothing more.
  const startedJobsRef = useRef(new Set<string>());
  // At start each library the bridge sees is named once (RFC I9, Q96). Not with an SSH worker.
  const namedAtStartRef = useRef(new Set<string>());
  useEffect(() => {
    if (!activeRoot || !settings.data || namedAtStartRef.current.has(activeRoot)) {
      return;
    }
    if (isRemoteLibrary(settings.data, activeRoot)) {
      return;
    }
    namedAtStartRef.current.add(activeRoot);
    void runAutoNames(queryClient, activeRoot);
  }, [activeRoot, settings.data, queryClient]);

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
      // Its busy period ends at an idle edge that comes before `arbor://job-finished` when no sync
      // is owed, so the job arms the call as it starts.
      startedJobsRef.current.add(event.payload.job_id);
      armAutoNames(event.payload.root);
    });

    const disposeSyncState = subscribe<SyncStateRow>("arbor://sync-state", (event) => {
      const { root, state, running } = event.payload;
      const previous = lastSyncSeenRef.current.get(root) ?? syncStateOf(useSyncUiStore.getState(), root);
      lastSyncSeenRef.current.set(root, { state, running });
      const before = syncStateOf(useSyncUiStore.getState(), root).state;
      useSyncUiStore.getState().setSyncState(root, state, running);
      void queryClient.invalidateQueries({ queryKey: qk.sync(root) });
      if (before !== "idle" && state === "idle") {
        // A sync that ended (an owed sync after jobs, Continue, Abort) may have pulled commits.
        const lastCourse = useUiStore.getState().lastCourse;
        const course = lastCourse && lastCourse.root === root ? lastCourse.course : null;
        reloadLibraryAfterSync(queryClient, root, course);
      }
      noteAutoNamesEdge(root, previous.state, state, running);
      // The library was busy and is idle now, with no job left: when a job has run since the last
      // call, sources flagged for a name get one (I9). Not at `arbor://job-finished`: the job's own
      // sync begins then, which holds the library. An edge no job armed (the call's own, a user
      // command's, a sync's) asks for nothing (F146, F147).
      const wasBusy = previous.state !== "idle" || previous.running > 0;
      // A call that came back empty without being seen taken (the library was held: a sync it did
      // not begin, a conflict) asks once more at the first end of a hold, since no job ends that
      // hold (F148, C168). A command's busy period is no hold, and later edges arm nothing for it.
      if (wasBusy && state === "idle" && running === 0 && previous.state !== "idle" && autoNamesKeptOut.delete(root)) {
        armAutoNames(root);
      }
      if (
        wasBusy &&
        state === "idle" &&
        running === 0 &&
        !isRemoteLibrary(ctxRef.current.settings, root)
      ) {
        askAutoNamesAtIdle(queryClient, root);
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
      // A job whose start this window did not see arms the call as it ends, while the library is
      // still busy or syncing: its idle edge is yet to come. A library already idle had its edge
      // before this event (`arbor://sync-state` goes out first), and arming it now would let the
      // next edge of a user command ask for a call. A job whose start was seen armed it then.
      if (!startedJobsRef.current.delete(event.payload.job_id)) {
        const finishedRoot = event.payload.root;
        const seenAtFinish =
          lastSyncSeenRef.current.get(finishedRoot) ??
          syncStateOf(useSyncUiStore.getState(), finishedRoot);
        if (seenAtFinish.state !== "idle" || seenAtFinish.running > 0) {
          armAutoNames(finishedRoot);
        }
      }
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
        remote: isRemoteLibrary(ctx.settings, event.payload.root),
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
