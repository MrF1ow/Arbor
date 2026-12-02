import { QueryClient, useQueryClient } from "@tanstack/react-query";
import { emit } from "@tauri-apps/api/event";
import { waitFor } from "@testing-library/react";
import { StrictMode, useEffect } from "react";
import { describe, expect, it, vi, beforeEach, afterEach } from "vitest";
import { clearTauriMocks } from "~/test/mock-ipc";

import { onJobFinished } from "~/lib/job-finished";
import {
  getSuppressWatchUntilForTests,
  handleFilesChanged,
  handleWatchTriggered,
  handleWorkerProgressSideEffects,
  invalidateAfterJobFinished,
  resetSuppressWatchForTests,
  suppressWatch,
  WorkerEventsBridge,
} from "~/lib/events";
import * as ipcModule from "~/lib/ipc";
import { fetchAuthStatus, resetAuthRefreshForTests } from "~/lib/auth-refresh";
import { qk } from "~/lib/queries/keys";
import { formatWorkerEvent } from "~/domain/worker-events";
import { resetJobStoreForTests, runningJobs, useJobStore } from "~/stores/job-store";
import { resetSyncUiStoreForTests, syncStateOf, useSyncUiStore } from "~/stores/sync-ui-store";
import { useUiStore } from "~/stores/ui-store";
import { useUpdatePlanStore } from "~/stores/update-plan-store";
import { FIXTURE_ROOT_FALL, fixtureSettings } from "~/test/fixtures/data";
import { clearMockIpcLog, getMockIpcLog } from "~/test/mock-handlers";
import { renderWithProviders } from "~/test/render";
import { installMockIpc } from "~/test/mock-ipc";

async function waitForWorkerEventsBridge() {
  await waitFor(async () => {
    await emit("arbor://progress", {
      line: JSON.stringify({ type: "warning", message: "bridge-ready" }),
    });
    expect(useJobStore.getState().lines.some((l) => l.includes("bridge-ready"))).toBe(true);
  });
}

describe("events", () => {
  beforeEach(() => {
    resetSuppressWatchForTests();
    resetAuthRefreshForTests();
    resetJobStoreForTests();
    useUpdatePlanStore.setState({ pending: null, open: false });
    resetSyncUiStoreForTests();
  });

  afterEach(() => {
    clearTauriMocks();
  });

  it("formats progress payloads for the job store", () => {
    const formatted = formatWorkerEvent({ type: "run_started", model_id: "grok-4.7" });
    expect(formatted.line).toContain("Run started");
  });

  it("invalidates expected keys after job finished", () => {
    const client = new QueryClient();
    const spy = vi.spyOn(client, "invalidateQueries");
    invalidateAfterJobFinished(client, "/mock/a", "cell-biology");
    expect(spy).toHaveBeenCalledWith({ queryKey: qk.jobs("/mock/a") });
    expect(spy).toHaveBeenCalledWith({
      queryKey: qk.courseOverview("/mock/a", "cell-biology"),
    });
    expect(spy).toHaveBeenCalledWith({
      queryKey: qk.studyPlan("/mock/a", "cell-biology"),
    });
  });

  it("a finished job refreshes Today, the lecture badges and the class stats", () => {
    const client = new QueryClient();
    const spy = vi.spyOn(client, "invalidateQueries");
    invalidateAfterJobFinished(client, "/mock/a", "cell-biology");
    expect(spy).toHaveBeenCalledWith({ queryKey: qk.today() });
    expect(spy).toHaveBeenCalledWith({ queryKey: qk.digestStats("/mock/a", "cell-biology") });
    expect(spy).toHaveBeenCalledWith({ queryKey: qk.courseStats("/mock/a", "cell-biology") });
    expect(spy).toHaveBeenCalledWith({ queryKey: qk.studyPlanStatus("/mock/a", "cell-biology") });
    expect(spy).toHaveBeenCalledWith({ queryKey: qk.readingState("/mock/a") });
  });

  it("a finished update with no open class still refreshes Today", () => {
    const client = new QueryClient();
    const spy = vi.spyOn(client, "invalidateQueries");
    invalidateAfterJobFinished(client, "/mock/a", null);
    expect(spy).toHaveBeenCalledWith({ queryKey: qk.today() });
  });

  it("planned and source_started drive that job's Updating N of M and no other job's", () => {
    const client = new QueryClient();
    useJobStore.getState().start("update-1", { isUpdate: true, root: "/mock/a" });
    useJobStore.getState().start("update-2", { isUpdate: true, root: "/mock/a" });
    const ctx = { root: "/mock/a", course: null, providerLabel: "Grok", jobId: "update-1" };
    handleWorkerProgressSideEffects(client, { type: "planned", total: 3 }, ctx);
    handleWorkerProgressSideEffects(client, { type: "source_started", index: 2, total: 3 }, ctx);
    expect(useJobStore.getState().jobs["update-1"]?.progress).toEqual({ index: 2, total: 3 });
    expect(useJobStore.getState().jobs["update-2"]?.progress).toBeNull();
  });

  it("respects suppressWatch window for files-changed", () => {
    const client = new QueryClient();
    const spy = vi.spyOn(client, "invalidateQueries");
    suppressWatch(5000);
    handleFilesChanged(client, "/mock/a", "/mock/a");
    expect(spy).not.toHaveBeenCalled();
    expect(getSuppressWatchUntilForTests()).toBeGreaterThan(Date.now());
  });

  it("invalidates library keys after suppress window", () => {
    const client = new QueryClient();
    const spy = vi.spyOn(client, "invalidateQueries");
    suppressWatch(0);
    handleFilesChanged(client, FIXTURE_ROOT_FALL, FIXTURE_ROOT_FALL);
    expect(spy).toHaveBeenCalledWith({ queryKey: qk.library(FIXTURE_ROOT_FALL) });
    expect(spy).toHaveBeenCalledWith({ queryKey: ["courseOverview", FIXTURE_ROOT_FALL] });
  });

  it("chains auto-quiz via onJobFinished", async () => {
    const startFlashcards = vi.fn();
    const startQuiz = vi.fn();
    await onJobFinished(
      {
        job_id: "update-1",
        status: "succeeded",
        summary: null,
        operation: "update",
        root: "/mock/a",
      },
      {
        wasUpdateJob: true,
        jobCourse: "cell-biology",
        currentCourse: "cell-biology",
        activeRoot: "/mock/a",
        getKnowledgeSettings: async () => ({
          delete_sources_after_digest: false,
          auto_update: true,
          watch_enabled: true,
          auto_generate: { flashcards: false, quiz: true },
          sync_after_commit: false,
        }),
        invalidateAfterJob: () => {},
        startFlashcardsJob: startFlashcards,
        startQuizJob: startQuiz,
      },
      { pendingAutoQuiz: [] },
    );
    expect(startQuiz).toHaveBeenCalledWith(false, "cell-biology");
  });

  it("WorkerEventsBridge invokes start_study_job once under StrictMode after job-finished", async () => {
    clearMockIpcLog();
    useUiStore.setState({
      lastCourse: { root: FIXTURE_ROOT_FALL, course: "cell-biology" },
    });
    useJobStore.getState().start("update-1", {
      isUpdate: true,
      root: FIXTURE_ROOT_FALL,
      course: "cell-biology",
    });
    renderWithProviders(
      <StrictMode>
        <></>
      </StrictMode>,
      {
        fixtures: {
          get_knowledge_settings: () => ({
            delete_sources_after_digest: false,
            auto_update: true,
            watch_enabled: true,
            auto_generate: { flashcards: false, quiz: true },
            sync_after_commit: false,
          }),
        },
      },
    );
    await waitForWorkerEventsBridge();
    clearMockIpcLog();
    await emit("arbor://job-finished", {
      job_id: "update-1",
      status: "succeeded",
      summary: null,
      operation: "update",
      root: FIXTURE_ROOT_FALL,
    });
    await waitFor(() =>
      expect(getMockIpcLog().filter((c) => c === "start_study_job").length).toBe(1),
    );
  });

  it("WorkerEventsBridge appends one progress line after provider change", async () => {
    function BumpProvider() {
      const queryClient = useQueryClient();
      useEffect(() => {
        queryClient.setQueryData(qk.settings(), {
          ...fixtureSettings,
          provider_id: "claude",
          model_id: "claude-sonnet",
        });
      }, [queryClient]);
      return null;
    }

    renderWithProviders(
      <>
        <WorkerEventsBridge />
        <BumpProvider />
      </>,
      { minimal: true },
    );
    await waitForWorkerEventsBridge();
    const before = useJobStore.getState().lines.length;
    await emit("arbor://progress", {
      line: JSON.stringify({ type: "warning", message: "provider-bump-once" }),
    });
    await waitFor(() =>
      expect(useJobStore.getState().lines.some((l) => l.includes("provider-bump-once"))).toBe(
        true,
      ),
    );
    expect(useJobStore.getState().lines.length - before).toBe(1);
  });

  it("WorkerEventsBridge ignores progress after unmount before listen resolves", async () => {
    const realSubscribe = ipcModule.subscribe;
    let pendingHandler: ((event: { payload: { line: string } }) => void) | undefined;
    const subscribeSpy = vi.spyOn(ipcModule, "subscribe").mockImplementation((event, handler) => {
      if (event === "arbor://progress") {
        pendingHandler = handler as (event: { payload: { line: string } }) => void;
        return () => {
          pendingHandler = undefined;
        };
      }
      return realSubscribe(event, handler);
    });

    const { unmount } = renderWithProviders(<WorkerEventsBridge />, { minimal: true });
    unmount();
    pendingHandler?.({
      payload: { line: JSON.stringify({ type: "warning", message: "late-progress" }) },
    });
    expect(useJobStore.getState().lines.some((l) => l.includes("late-progress"))).toBe(false);
    subscribeSpy.mockRestore();
  });

  it("WorkerEventsBridge runs watch plan_update and start_update with force auth", async () => {
    clearMockIpcLog();
    let checkAuthForce: boolean | undefined;
    renderWithProviders(<></>, {
      fixtures: {
        plan_update: () => ({
          pending: [
            {
              path: "/tmp/lecture.pdf",
              course: "cell-biology",
              source_type: "pdf",
              page_count: 10,
              suggested_ranges: [[1, 10]],
              alignment_status: "clean_append",
              previously_digested: false,
            },
          ],
        }),
        check_auth: (args) => {
          checkAuthForce = Boolean((args as { force?: boolean }).force);
          return {
            authenticated: true,
            reason: "",
            docs_url: "https://example.com/docs",
          };
        },
      },
    });
    await waitForWorkerEventsBridge();
    clearMockIpcLog();
    await emit("arbor://files-changed", { root: FIXTURE_ROOT_FALL });
    await waitFor(() => expect(getMockIpcLog()).toContain("plan_update"));
    await waitFor(() => expect(getMockIpcLog()).toContain("start_update"));
    expect(checkAuthForce).toBe(true);
  });

  it("handleWatchTriggered stores pending plan when auto_update is false", async () => {
    const pending = [
      {
        path: "/tmp/a.pdf",
        course: "cell-biology",
        source_type: "pdf",
        page_count: 1,
        suggested_ranges: [] as [number, number][],
        alignment_status: "clean_append" as const,
        previously_digested: false,
      },
    ];
    await handleWatchTriggered(FIXTURE_ROOT_FALL, FIXTURE_ROOT_FALL, {
      getKnowledgeSettings: async () => ({
        ...{
          delete_sources_after_digest: false,
          watch_enabled: true,
          auto_generate: { flashcards: false, quiz: false },
          sync_after_commit: false,
        },
        auto_update: false,
      }),
      planUpdate: async () => ({ pending }),
      startUpdate: async () => ["job"],
      checkAuth: async () => ({ authenticated: true, reason: "", docs_url: "" }),
      setPendingPlan: (p, open, trigger) =>
        useUpdatePlanStore.getState().setPendingPlan(p, open, trigger),
      appendJobLine: (line) => useJobStore.getState().append(line),
      providerId: "grok",
      modelId: "grok-4.7",
    });
    expect(useUpdatePlanStore.getState().open).toBe(true);
    expect(useUpdatePlanStore.getState().pending).toEqual(pending);
    expect(useUpdatePlanStore.getState().trigger).toBe("watch");
  });

  it("progress side effects reload library on committed", () => {
    const client = new QueryClient();
    const spy = vi.spyOn(client, "invalidateQueries");
    handleWorkerProgressSideEffects(
      client,
      { type: "committed", commit: "abc", courses: ["cell-biology"] },
      { root: FIXTURE_ROOT_FALL, course: "cell-biology", providerLabel: "Grok" },
    );
    expect(spy).toHaveBeenCalledWith({ queryKey: qk.library(FIXTURE_ROOT_FALL) });
  });

  it("handleWatchTriggered logs signed-out message when auto-update auth fails", async () => {
    const checkAuth = vi.fn(async () => ({
      authenticated: false,
      reason: "token expired",
      docs_url: "",
    }));
    await handleWatchTriggered(FIXTURE_ROOT_FALL, FIXTURE_ROOT_FALL, {
      getKnowledgeSettings: async () => ({
        delete_sources_after_digest: false,
        auto_update: true,
        watch_enabled: true,
        auto_generate: { flashcards: false, quiz: false },
        sync_after_commit: false,
      }),
      planUpdate: async () => ({
        pending: [
          {
            path: "/tmp/a.pdf",
            course: "cell-biology",
            source_type: "pdf",
            page_count: 1,
            suggested_ranges: [] as [number, number][],
            alignment_status: "clean_append" as const,
            previously_digested: false,
          },
        ],
      }),
      startUpdate: async () => ["job"],
      checkAuth,
      setPendingPlan: (p, open, trigger) =>
        useUpdatePlanStore.getState().setPendingPlan(p, open, trigger),
      appendJobLine: (line) => useJobStore.getState().append(line),
      providerId: "grok",
      modelId: "grok-4.7",
    });
    expect(useUpdatePlanStore.getState().open).toBe(true);
    expect(useJobStore.getState().lines.some((l) => l.includes("Grok is not authenticated"))).toBe(
      true,
    );
  });

  it("fetchAuthStatus passes force to check_auth for watch auto-update", async () => {
    clearMockIpcLog();
    let checkAuthForce: boolean | undefined;
    installMockIpc({
      check_auth: (args) => {
        checkAuthForce = Boolean((args as { force?: boolean }).force);
        return { authenticated: false, reason: "signed out", docs_url: "" };
      },
    });
    await fetchAuthStatus("grok", true);
    expect(checkAuthForce).toBe(true);
  });

  it("handleWatchTriggered auto-starts update when force auth succeeds", async () => {
    const startUpdate = vi.fn(async () => ["job-1"]);
    await handleWatchTriggered(FIXTURE_ROOT_FALL, FIXTURE_ROOT_FALL, {
      getKnowledgeSettings: async () => ({
        delete_sources_after_digest: false,
        auto_update: true,
        watch_enabled: true,
        auto_generate: { flashcards: false, quiz: false },
        sync_after_commit: false,
      }),
      planUpdate: async () => ({
        pending: [
          {
            path: "/tmp/a.pdf",
            course: "cell-biology",
            source_type: "pdf",
            page_count: 1,
            suggested_ranges: [] as [number, number][],
            alignment_status: "clean_append" as const,
            previously_digested: false,
          },
        ],
      }),
      startUpdate,
      checkAuth: async () => ({ authenticated: true, reason: "", docs_url: "" }),
      setPendingPlan: (p, open, trigger) =>
        useUpdatePlanStore.getState().setPendingPlan(p, open, trigger),
      appendJobLine: (line) => useJobStore.getState().append(line),
      providerId: "grok",
      modelId: "grok-4.7",
    });
    expect(startUpdate).toHaveBeenCalledOnce();
  });

  it("a watch update that start_update split into several class jobs tracks each one in the store", async () => {
    const pending = [
      {
        path: "/tmp/a.pdf",
        course: "cell-biology",
        source_type: "pdf",
        page_count: 1,
        suggested_ranges: [] as [number, number][],
        alignment_status: "clean_append" as const,
        previously_digested: false,
      },
    ];
    await handleWatchTriggered(FIXTURE_ROOT_FALL, FIXTURE_ROOT_FALL, {
      getKnowledgeSettings: async () => ({
        delete_sources_after_digest: false,
        auto_update: true,
        watch_enabled: true,
        auto_generate: { flashcards: false, quiz: false },
        sync_after_commit: false,
      }),
      planUpdate: async () => ({ pending }),
      startUpdate: async () => ["job-bio", "job-chem"],
      checkAuth: async () => ({ authenticated: true, reason: "", docs_url: "" }),
      setPendingPlan: (p, open, trigger) =>
        useUpdatePlanStore.getState().setPendingPlan(p, open, trigger),
      appendJobLine: (line) => useJobStore.getState().append(line),
      providerId: "grok",
      modelId: "grok-4.7",
    });
    const { jobs } = useJobStore.getState();
    expect(Object.keys(jobs)).toEqual(["job-bio", "job-chem"]);
    expect(jobs["job-bio"]).toMatchObject({ kind: "update", root: FIXTURE_ROOT_FALL });
    expect(jobs["job-chem"]).toMatchObject({ kind: "update", root: FIXTURE_ROOT_FALL });
  });

  it("a watch update that start_update skipped (already queued) tracks nothing in the store", async () => {
    await handleWatchTriggered(FIXTURE_ROOT_FALL, FIXTURE_ROOT_FALL, {
      getKnowledgeSettings: async () => ({
        delete_sources_after_digest: false,
        auto_update: true,
        watch_enabled: true,
        auto_generate: { flashcards: false, quiz: false },
        sync_after_commit: false,
      }),
      planUpdate: async () => ({
        pending: [
          {
            path: "/tmp/a.pdf",
            course: "cell-biology",
            source_type: "pdf",
            page_count: 1,
            suggested_ranges: [] as [number, number][],
            alignment_status: "clean_append" as const,
            previously_digested: false,
          },
        ],
      }),
      startUpdate: async () => [],
      checkAuth: async () => ({ authenticated: true, reason: "", docs_url: "" }),
      setPendingPlan: (p, open, trigger) =>
        useUpdatePlanStore.getState().setPendingPlan(p, open, trigger),
      appendJobLine: (line) => useJobStore.getState().append(line),
      providerId: "grok",
      modelId: "grok-4.7",
    });
    expect(useJobStore.getState().jobs).toEqual({});
  });

  async function readyBridge() {
    const rendered = renderWithProviders(<></>, {
      fixtures: {
        get_knowledge_settings: () => ({
          delete_sources_after_digest: false,
          auto_update: false,
          watch_enabled: false,
          auto_generate: { flashcards: false, quiz: false },
          sync_after_commit: false,
        }),
      },
    });
    await waitForWorkerEventsBridge();
    return rendered;
  }

  function finishedPayload(jobId: string, root = FIXTURE_ROOT_FALL, status = "succeeded") {
    return { job_id: jobId, status, summary: null, operation: "update", root };
  }

  it("WorkerEventsBridge tracks two jobs and lets the second finish first without touching the first", async () => {
    await readyBridge();
    useJobStore.getState().start("job-bio", { isUpdate: true, root: FIXTURE_ROOT_FALL, course: "Bio" });
    useJobStore.getState().start("job-chem", { isUpdate: true, root: FIXTURE_ROOT_FALL, course: "Chem" });

    await emit("arbor://job-finished", finishedPayload("job-chem"));
    await waitFor(() => expect(useJobStore.getState().jobs["job-chem"]?.status).toBe("done"));
    expect(useJobStore.getState().jobs["job-bio"]?.status).toBe("running");
    expect(runningJobs(useJobStore.getState()).map((j) => j.id)).toEqual(["job-bio"]);

    await emit("arbor://job-finished", finishedPayload("job-bio", FIXTURE_ROOT_FALL, "failed"));
    await waitFor(() => expect(useJobStore.getState().jobs["job-bio"]?.status).toBe("failed"));
    expect(useJobStore.getState().jobs["job-chem"]?.status).toBe("done");
    expect(runningJobs(useJobStore.getState())).toEqual([]);
  });

  it("WorkerEventsBridge routes progress lines, steps and Updating N of M by job_id", async () => {
    await readyBridge();
    useJobStore.getState().start("job-bio", { isUpdate: true, root: FIXTURE_ROOT_FALL, course: "Bio" });
    useJobStore.getState().start("job-chem", { isUpdate: true, root: FIXTURE_ROOT_FALL, course: "Chem" });

    await emit("arbor://progress", {
      line: JSON.stringify({ type: "course_started", course_dir: "Bio", sources: 2 }),
      job_id: "job-bio",
      root: FIXTURE_ROOT_FALL,
    });
    await emit("arbor://progress", {
      line: JSON.stringify({ type: "source_started", source: "week1.pdf", index: 2, total: 5, ranges: [] }),
      job_id: "job-chem",
      root: FIXTURE_ROOT_FALL,
    });
    await emit("arbor://progress", {
      line: JSON.stringify({ type: "source_started", source: "week1.pdf", index: 1, total: 2, ranges: [] }),
      job_id: "job-bio",
      root: FIXTURE_ROOT_FALL,
    });

    await waitFor(() => expect(useJobStore.getState().jobs["job-chem"]?.lines.length).toBe(1));
    const { jobs } = useJobStore.getState();
    expect(jobs["job-bio"]?.progress).toEqual({ index: 1, total: 2 });
    expect(jobs["job-chem"]?.progress).toEqual({ index: 2, total: 5 });
    expect(jobs["job-bio"]?.lines.some((l) => l.includes("■ Bio"))).toBe(true);
    expect(jobs["job-chem"]?.lines.some((l) => l.includes("■ Bio"))).toBe(false);
    expect(jobs["job-chem"]?.lines.some((l) => l.includes("week1.pdf"))).toBe(true);
    // The shared log carries both jobs' lines.
    const shared = useJobStore.getState().lines.join("\n");
    expect(shared).toContain("■ Bio");
    expect(shared).toContain("week1.pdf");
  });

  it("WorkerEventsBridge shows a queued job from arbor://job-queued and runs it on arbor://job-started", async () => {
    await readyBridge();
    await emit("arbor://job-queued", {
      job_id: "job-wait",
      root: FIXTURE_ROOT_FALL,
      course: "Bio",
      kind: "update",
      trigger: "manual",
    });
    await waitFor(() => expect(useJobStore.getState().jobs["job-wait"]?.status).toBe("queued"));
    expect(useJobStore.getState().jobs["job-wait"]).toMatchObject({
      root: FIXTURE_ROOT_FALL,
      course: "Bio",
      kind: "update",
      trigger: "manual",
    });

    await emit("arbor://job-started", {
      job_id: "job-wait",
      root: FIXTURE_ROOT_FALL,
      course: "Bio",
      kind: "update",
    });
    await waitFor(() => expect(useJobStore.getState().jobs["job-wait"]?.status).toBe("running"));
  });

  it("WorkerEventsBridge ends a queued job a cancel dropped before it ever started", async () => {
    await readyBridge();
    await emit("arbor://job-queued", {
      job_id: "job-dropped",
      root: FIXTURE_ROOT_FALL,
      course: "Bio",
      kind: "update",
      trigger: "manual",
    });
    await waitFor(() => expect(useJobStore.getState().jobs["job-dropped"]?.status).toBe("queued"));
    await emit("arbor://job-finished", finishedPayload("job-dropped", FIXTURE_ROOT_FALL, "cancelled"));
    await waitFor(() => expect(useJobStore.getState().jobs["job-dropped"]?.status).toBe("cancelled"));
  });

  it("WorkerEventsBridge refreshes the library a progress event names, not the one on screen", async () => {
    const { queryClient } = renderWithProviders(<></>, { minimal: false });
    await waitForWorkerEventsBridge();
    const spy = vi.spyOn(queryClient, "invalidateQueries");

    await emit("arbor://progress", {
      line: JSON.stringify({ type: "worker_exit", code: 0 }),
      job_id: "job-elsewhere",
      root: "/library/elsewhere",
    });

    await waitFor(() =>
      expect(spy).toHaveBeenCalledWith({ queryKey: qk.jobs("/library/elsewhere") }),
    );
  });

  it("progress sync_conflict opens the sync dialog for the event's library", () => {
    const client = new QueryClient();
    handleWorkerProgressSideEffects(
      client,
      { type: "sync_conflict", message: "conflict" },
      { root: FIXTURE_ROOT_FALL, course: null, providerLabel: "Grok" },
    );
    expect(useSyncUiStore.getState().syncConflictRoot).toBe(FIXTURE_ROOT_FALL);
  });

  it("a sync_conflict from a library that is not the active one opens that library's dialog (Q44)", async () => {
    const { queryClient } = await readyBridge();
    const spy = vi.spyOn(queryClient, "invalidateQueries");
    await emit("arbor://progress", {
      line: JSON.stringify({ type: "sync_conflict", message: "Sync conflict in: a.md" }),
      job_id: "job-elsewhere",
      root: "/library/elsewhere",
    });
    await waitFor(() =>
      expect(useSyncUiStore.getState().syncConflictRoot).toBe("/library/elsewhere"),
    );
    expect(useSyncUiStore.getState().syncConflictRoot).not.toBe(FIXTURE_ROOT_FALL);
    expect(spy).toHaveBeenCalledWith({ queryKey: qk.syncConflict("/library/elsewhere") });
    expect(spy).not.toHaveBeenCalledWith({ queryKey: qk.syncConflict(FIXTURE_ROOT_FALL) });
  });

  it("a committed event from a library that is not the active one reloads that library, not the one on screen", async () => {
    const { queryClient } = await readyBridge();
    const spy = vi.spyOn(queryClient, "invalidateQueries");
    await emit("arbor://progress", {
      line: JSON.stringify({ type: "committed", commit: "abc", courses: ["Bio"] }),
      job_id: "job-elsewhere",
      root: "/library/elsewhere",
    });
    await waitFor(() =>
      expect(spy).toHaveBeenCalledWith({ queryKey: qk.library("/library/elsewhere") }),
    );
    expect(spy).not.toHaveBeenCalledWith({ queryKey: qk.library(FIXTURE_ROOT_FALL) });
  });

  it("arbor://sync-state keeps each library's state, and a library going idle reloads what its sync pulled", async () => {
    const { queryClient } = await readyBridge();
    const spy = vi.spyOn(queryClient, "invalidateQueries");

    await emit("arbor://sync-state", { root: "/library/elsewhere", state: "conflict", running: 0 });
    await emit("arbor://sync-state", { root: FIXTURE_ROOT_FALL, state: "queued", running: 2 });
    await waitFor(() =>
      expect(syncStateOf(useSyncUiStore.getState(), "/library/elsewhere").state).toBe("conflict"),
    );
    expect(syncStateOf(useSyncUiStore.getState(), FIXTURE_ROOT_FALL)).toEqual({
      state: "queued",
      running: 2,
    });

    await emit("arbor://sync-state", { root: FIXTURE_ROOT_FALL, state: "syncing", running: 0 });
    await emit("arbor://sync-state", { root: FIXTURE_ROOT_FALL, state: "idle", running: 0 });
    await waitFor(() => expect(syncStateOf(useSyncUiStore.getState(), FIXTURE_ROOT_FALL).state).toBe("idle"));
    expect(spy).toHaveBeenCalledWith({ queryKey: qk.library(FIXTURE_ROOT_FALL) });
    // The other library is still held.
    expect(syncStateOf(useSyncUiStore.getState(), "/library/elsewhere").state).toBe("conflict");
  });

  it("the bridge reads sync_states at start, so a library held for a conflict before the window listened is known", async () => {
    renderWithProviders(<></>, {
      fixtures: {
        sync_states: () => [{ root: "/library/elsewhere", state: "conflict", running: 0 }],
      },
    });
    await waitFor(() =>
      expect(syncStateOf(useSyncUiStore.getState(), "/library/elsewhere").state).toBe("conflict"),
    );
  });

  it("arbor://sync-warning writes a log line and a warning toast naming the library", async () => {
    const { toast } = await import("sonner");
    const warnSpy = vi.spyOn(toast, "warning");
    await readyBridge();
    await emit("arbor://sync-warning", {
      root: FIXTURE_ROOT_FALL,
      message: "Could not reach the remote.",
    });
    await waitFor(() =>
      expect(useJobStore.getState().lines.some((l) => l.includes("Could not reach the remote."))).toBe(
        true,
      ),
    );
    expect(warnSpy).toHaveBeenCalled();
  });

  it("progress sync_conflict shows resolve toast action", async () => {
    const { toast } = await import("sonner");
    const toastSpy = vi.spyOn(toast, "error");
    const client = new QueryClient();
    handleWorkerProgressSideEffects(
      client,
      { type: "sync_conflict", message: "conflict" },
      { root: FIXTURE_ROOT_FALL, course: null, providerLabel: "Grok" },
    );
    expect(toastSpy).toHaveBeenCalledWith(
      "Sync conflict.",
      expect.objectContaining({
        action: expect.objectContaining({ label: "Resolve conflicts" }),
      }),
    );
  });
});
