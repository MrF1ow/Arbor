import { QueryClient, useQueryClient } from "@tanstack/react-query";
import { emit } from "@tauri-apps/api/event";
import { waitFor } from "@testing-library/react";
import { StrictMode, useEffect } from "react";
import { describe, expect, it, vi, beforeEach, afterEach } from "vitest";
import { clearTauriMocks } from "~/test/mock-ipc";

import { onJobFinished } from "~/lib/job-finished";
import {
  autoNamesInFlightForTests,
  getSuppressWatchUntilForTests,
  handleFilesChanged,
  handleWatchTriggered,
  presentUpdatePlanAfterImport,
  handleWorkerProgressSideEffects,
  invalidateAfterJobFinished,
  resetAutoNamesForTests,
  resetSuppressWatchForTests,
  setAutoNamesBusyRetryForTests,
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
import type { PendingSource, Settings, UpdatePlan } from "~/domain/types";
import { FIXTURE_ROOT_FALL, FIXTURE_ROOT_SHARED, fixtureSettings } from "~/test/fixtures/data";
import { clearMockIpcLog, getMockIpcCalls, getMockIpcLog } from "~/test/mock-handlers";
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


function planItem(path: string, over: Partial<PendingSource> = {}): PendingSource {
  return {
    path,
    course: "cell-biology",
    source_type: "pdf",
    page_count: 10,
    suggested_ranges: [[1, 10]],
    alignment_status: "changed",
    previously_digested: true,
    lecture_count: 1,
    content_status: "contains_old",
    shifted: false,
    rebuild: false,
    replace_pending: false,
    ...over,
  };
}

const ORDINARY = planItem("cell-biology/ordinary.pdf");
const DIFFERENT = planItem("cell-biology/different.pdf", { content_status: "different" });
const UNFINISHED = planItem("cell-biology/unfinished.pdf", { replace_pending: true });

const AUTO_UPDATE_SETTINGS = {
  delete_sources_after_digest: false,
  auto_update: true,
  watch_enabled: true,
  auto_generate: { flashcards: false, quiz: false },
  sync_after_commit: false,
};

/** Runs a folder-watch plan with auto update on; every call the review and the job start make is returned. */
async function runAutoUpdate(plan: UpdatePlan, over: { remote?: boolean } = {}) {
  const startUpdate = vi.fn<(root: string, input: Record<string, unknown>) => Promise<string[]>>(
    async () => ["job-1"],
  );
  await handleWatchTriggered(FIXTURE_ROOT_FALL, FIXTURE_ROOT_FALL, {
    getKnowledgeSettings: async () => AUTO_UPDATE_SETTINGS,
    planUpdate: async () => plan,
    startUpdate,
    checkAuth: async () => ({ authenticated: true, reason: "", docs_url: "" }),
    setPendingPlan: (p, open, trigger) => useUpdatePlanStore.getState().setPendingPlan(p, open, trigger),
    appendJobLine: (line) => useJobStore.getState().append(line),
    providerId: "grok",
    modelId: "grok-4.7",
    ...over,
  });
  return { startUpdate };
}

describe("auto update hand-off to the review", () => {
  beforeEach(() => {
    resetSuppressWatchForTests();
    resetAuthRefreshForTests();
    resetJobStoreForTests();
    useUpdatePlanStore.setState({ pending: null, open: false, trigger: "manual" });
  });

  afterEach(() => {
    clearTauriMocks();
  });

  it("an auto update run starts a job only for the other items and opens the review with the held back and Replace not finished rows", async () => {
    const { startUpdate } = await runAutoUpdate({ pending: [ORDINARY, DIFFERENT, UNFINISHED] });
    expect(startUpdate).toHaveBeenCalledOnce();
    expect(startUpdate.mock.calls[0]![1]).toEqual({
      model: "grok-4.7",
      provider: "grok",
      selections: [{ path: "cell-biology/ordinary.pdf", ranges: [[1, 10]] }],
      trigger: "watch",
    });
    expect(useUpdatePlanStore.getState()).toMatchObject({
      pending: [DIFFERENT, UNFINISHED],
      open: true,
      trigger: "watch",
    });
  });

  it("an auto update run starts no job when only held back rows are pending and opens the review with them", async () => {
    const { startUpdate } = await runAutoUpdate({ pending: [DIFFERENT, UNFINISHED] });
    expect(startUpdate).not.toHaveBeenCalled();
    expect(useUpdatePlanStore.getState()).toMatchObject({
      pending: [DIFFERENT, UNFINISHED],
      open: true,
    });
  });

  it("an auto update run replaces the plan of an open review with the rows it hands over", async () => {
    const stale = planItem("cell-biology/stale.pdf");
    useUpdatePlanStore.getState().setPendingPlan([stale, DIFFERENT], true, "manual");
    await runAutoUpdate({ pending: [ORDINARY, UNFINISHED] });
    expect(useUpdatePlanStore.getState().pending).toEqual([UNFINISHED]);
    expect(useUpdatePlanStore.getState().open).toBe(true);
  });

  it("an auto update run starts the job of a class that owes a synthesis or a commit, with no file selection, when only held back rows are pending", async () => {
    const { startUpdate } = await runAutoUpdate({
      pending: [DIFFERENT],
      synthesis_pending: ["cell-biology"],
    });
    expect(startUpdate).toHaveBeenCalledOnce();
    expect(startUpdate.mock.calls[0]![1]).toEqual({
      model: "grok-4.7",
      provider: "grok",
      selections: [],
      trigger: "watch",
    });
    expect(useUpdatePlanStore.getState().pending).toEqual([DIFFERENT]);
  });

  it("an auto update run over SSH sends the different and Replace not finished rows too and hands nothing to the review", async () => {
    const { startUpdate } = await runAutoUpdate(
      { pending: [ORDINARY, DIFFERENT, UNFINISHED] },
      { remote: true },
    );
    expect(startUpdate.mock.calls[0]![1]).toMatchObject({
      selections: [
        { path: "cell-biology/ordinary.pdf", ranges: [[1, 10]] },
        { path: "cell-biology/different.pdf", ranges: [[1, 10]] },
        { path: "cell-biology/unfinished.pdf", ranges: [[1, 10]] },
      ],
    });
    expect(useUpdatePlanStore.getState().pending).toBeNull();
  });

  it("with auto update off the review opens with every row, held back ones included", async () => {
    await handleWatchTriggered(FIXTURE_ROOT_FALL, FIXTURE_ROOT_FALL, {
      getKnowledgeSettings: async () => ({ ...AUTO_UPDATE_SETTINGS, auto_update: false }),
      planUpdate: async () => ({ pending: [ORDINARY, DIFFERENT, UNFINISHED] }),
      startUpdate: async () => ["job-1"],
      checkAuth: async () => ({ authenticated: true, reason: "", docs_url: "" }),
      setPendingPlan: (p, open, trigger) => useUpdatePlanStore.getState().setPendingPlan(p, open, trigger),
      appendJobLine: (line) => useJobStore.getState().append(line),
      providerId: "grok",
      modelId: "grok-4.7",
    });
    expect(useUpdatePlanStore.getState().pending).toEqual([ORDINARY, DIFFERENT, UNFINISHED]);
  });

  it("an import into an SSH library sends a different file with its auto update run", async () => {
    const ssh: Settings = {
      ...fixtureSettings,
      workers: [
        {
          id: "w-ssh",
          label: "Lab server",
          host: "lab.example.com",
          port: 22,
          worker_cmd: "arbor-worker",
          remote_root: "/srv/arbor",
        },
      ],
      knowledge_roots: fixtureSettings.knowledge_roots.map((entry) =>
        entry.path === FIXTURE_ROOT_FALL ? { ...entry, worker_id: "w-ssh" } : entry,
      ),
    } as Settings;
    renderWithProviders(<></>, {
      minimal: true,
      fixtures: {
        get_settings: () => ssh,
        get_knowledge_settings: () => AUTO_UPDATE_SETTINGS,
        plan_update: () => ({ pending: [DIFFERENT] }),
        check_auth: () => ({ authenticated: true, reason: "", docs_url: "" }),
      },
    });
    clearMockIpcLog();
    await presentUpdatePlanAfterImport(FIXTURE_ROOT_FALL);
    await waitFor(() => expect(getMockIpcLog()).toContain("start_update"));
    const call = getMockIpcCalls().find((c) => c.cmd === "start_update")!;
    expect((call.args as { selections: unknown }).selections).toEqual([
      { path: "cell-biology/different.pdf", ranges: [[1, 10]] },
    ]);
    expect(useUpdatePlanStore.getState().pending).toBeNull();
  });

  it("an import into a local library holds a different file back from its auto update run", async () => {
    renderWithProviders(<></>, {
      minimal: true,
      fixtures: {
        get_knowledge_settings: () => AUTO_UPDATE_SETTINGS,
        plan_update: () => ({ pending: [DIFFERENT] }),
        check_auth: () => ({ authenticated: true, reason: "", docs_url: "" }),
      },
    });
    clearMockIpcLog();
    await presentUpdatePlanAfterImport(FIXTURE_ROOT_FALL);
    expect(getMockIpcLog()).not.toContain("start_update");
    expect(useUpdatePlanStore.getState().pending).toEqual([DIFFERENT]);
    expect(useUpdatePlanStore.getState().open).toBe(true);
  });
});


const SSH_SETTINGS = {
  ...fixtureSettings,
  workers: [
    {
      id: "w-ssh",
      label: "Lab server",
      host: "lab.example.com",
      port: 22,
      worker_cmd: "arbor-worker",
      remote_root: "/srv/arbor",
    },
  ],
  knowledge_roots: fixtureSettings.knowledge_roots.map((entry) =>
    entry.path === FIXTURE_ROOT_FALL ? { ...entry, worker_id: "w-ssh" } : entry,
  ),
} as Settings;

describe("auto names trigger", () => {
  beforeEach(() => {
    clearMockIpcLog();
    resetAutoNamesForTests();
    resetSuppressWatchForTests();
    resetAuthRefreshForTests();
    resetJobStoreForTests();
    resetSyncUiStoreForTests();
    useUpdatePlanStore.setState({ pending: null, open: false, trigger: "manual" });
  });

  afterEach(() => {
    resetAutoNamesForTests();
    clearTauriMocks();
    vi.restoreAllMocks();
  });

  const autoNameCalls = () => getMockIpcCalls().filter((c) => c.cmd === "apply_auto_names");

  /** Renders the bridge and waits until its start-up call to apply_auto_names has been made. */
  async function bridgeAfterStart(
    fixtures: NonNullable<Parameters<typeof renderWithProviders>[1]>["fixtures"] = {},
  ) {
    clearMockIpcLog();
    const rendered = renderWithProviders(<></>, { fixtures });
    await waitFor(() => expect(autoNameCalls()).toHaveLength(1));
    await waitFor(() => expect(autoNamesInFlightForTests(FIXTURE_ROOT_FALL)).toBe(false));
    await waitForWorkerEventsBridge();
    // The start call's own busy period, as Rust sends it (a library not held at launch): it ends no
    // hold, so it asks for nothing (F148).
    await emit("arbor://sync-state", { root: FIXTURE_ROOT_FALL, state: "idle", running: 1 });
    await emit("arbor://sync-state", { root: FIXTURE_ROOT_FALL, state: "idle", running: 0 });
    clearMockIpcLog();
    return rendered;
  }

  // What the library sends. `apply_auto_names` registers as a library command, so the library
  // emits `{idle, 1}` when it begins and `{idle, 0}` when it ends, both before the call returns,
  // and a sync too when one is owed. But `emit` goes through the webview's event loop and the
  // response goes over `fetch(ipc://...)`: nothing orders them, so either event can reach the
  // bridge after the response did (F146). None of that is a job: only a job arms the next call.
  const beginBusy = (root: string) => emit("arbor://sync-state", { root, state: "idle", running: 1 });
  const endBusy = (root: string) => emit("arbor://sync-state", { root, state: "idle", running: 0 });
  const startSync = (root: string) => emit("arbor://sync-state", { root, state: "syncing", running: 0 });
  let jobCount = 0;
  const jobStarted = (root: string, id: string) =>
    emit("arbor://job-started", { job_id: id, root, course: null, kind: "update" });
  const jobFinished = (root: string, id: string) =>
    emit("arbor://job-finished", {
      job_id: id,
      status: "succeeded",
      summary: null,
      operation: "update",
      root,
    });
  /** A job that owes no sync: the library's idle edge goes out before `arbor://job-finished`. */
  async function jobEdge(root: string) {
    const id = `job-${(jobCount += 1)}`;
    // Rust: `{idle, 1}` at submit, `job-started` after the launch thread's repo-lock wait (F149).
    await beginBusy(root);
    await jobStarted(root, id);
    await endBusy(root);
    await jobFinished(root, id);
  }

  /** A job whose commit owes a sync: the library syncs, the job ends, and the sync's end is the edge. */
  async function jobEdgeWithSync(root: string) {
    const id = `job-${(jobCount += 1)}`;
    await beginBusy(root);
    await jobStarted(root, id);
    await startSync(root);
    await jobFinished(root, id);
    await endBusy(root);
  }
  /** A busy period no job made: what a user command (New lecture, Replace) leaves. */
  async function commandEdge(root: string) {
    await beginBusy(root);
    await endBusy(root);
  }
  /** One announced state of the library, as the library sends it. */
  const edge = (state: "idle" | "syncing" | "conflict", running: number) =>
    emit("arbor://sync-state", { root: FIXTURE_ROOT_FALL, state, running });
  /**
   * A job whose `arbor://job-started` this window never saw (it began before the window listened):
   * its finish, while the library is still busy, is what arms the call.
   */
  async function jobEdgeStartUnseen(root: string) {
    const id = `job-${(jobCount += 1)}`;
    await beginBusy(root);
    await startSync(root);
    await jobFinished(root, id);
    await endBusy(root);
  }
  const callReturned = (root: string) =>
    waitFor(() => expect(autoNamesInFlightForTests(root)).toBe(false));
  /** Lets an unwanted call, if the bridge makes one, reach the mock before the test counts. */
  async function settle() {
    await new Promise((resolve) => setTimeout(resolve, 40));
    await waitForWorkerEventsBridge();
  }

  it("apply_auto_names is called when the library goes from busy to idle after a job", async () => {
    await bridgeAfterStart();
    await jobEdge(FIXTURE_ROOT_FALL);
    await waitFor(() => expect(autoNameCalls()).toHaveLength(1));
    expect(autoNameCalls()[0]!.args).toEqual({ root: FIXTURE_ROOT_FALL });
  });

  it("apply_auto_names is called at start with the watcher suppressed while the call is out", async () => {
    clearMockIpcLog();
    let suppressedDuringCall: boolean | null = null;
    renderWithProviders(<></>, {
      fixtures: {
        apply_auto_names: () => {
          suppressedDuringCall = getSuppressWatchUntilForTests() > Date.now();
          return { moves: [], failures: [] };
        },
      },
    });
    await waitFor(() => expect(autoNameCalls()).toHaveLength(1));
    expect(autoNameCalls()[0]!.args).toEqual({ root: FIXTURE_ROOT_FALL });
    expect(suppressedDuringCall).toBe(true);
  });

  it("apply_auto_names that moved a file keeps the watcher suppressed for the moves the watcher will see", async () => {
    renderWithProviders(<></>, {
      fixtures: {
        apply_auto_names: () => ({
          moves: [{ from: "cell-biology/notes-2.pdf", to: "cell-biology/Cell Respiration.pdf" }],
          failures: [],
        }),
      },
    });
    await waitFor(() => expect(autoNameCalls()).toHaveLength(1));
    await waitFor(() => expect(autoNamesInFlightForTests(FIXTURE_ROOT_FALL)).toBe(false));
    expect(getSuppressWatchUntilForTests()).toBeGreaterThan(Date.now());
  });

  it("apply_auto_names that moved nothing leaves the watcher live for the next file the user drops", async () => {
    renderWithProviders(<></>);
    await waitFor(() => expect(autoNameCalls()).toHaveLength(1));
    await waitFor(() => expect(autoNamesInFlightForTests(FIXTURE_ROOT_FALL)).toBe(false));
    expect(getSuppressWatchUntilForTests()).toBeLessThanOrEqual(Date.now());
  });

  it("apply_auto_names asks again when a sync that held the library at start ends, F148", async () => {
    clearMockIpcLog();
    renderWithProviders(<></>, {
      fixtures: {
        sync_states: () => [{ root: FIXTURE_ROOT_FALL, state: "syncing", running: 0 }],
        // Rust answers a call made while the library is held empty, naming nothing.
        apply_auto_names: () => ({ moves: [], failures: [] }),
      },
    });
    await waitFor(() => expect(autoNameCalls()).toHaveLength(1));
    await waitFor(() => expect(autoNamesInFlightForTests(FIXTURE_ROOT_FALL)).toBe(false));
    await waitForWorkerEventsBridge();
    await waitFor(() => expect(syncStateOf(useSyncUiStore.getState(), FIXTURE_ROOT_FALL).state).toBe("syncing"));
    await endBusy(FIXTURE_ROOT_FALL);
    await settle();
    expect(autoNameCalls()).toHaveLength(2);
  });

  it("apply_auto_names asks only once more after a held start, though that call makes its own busy period, F148", async () => {
    clearMockIpcLog();
    renderWithProviders(<></>, {
      fixtures: {
        sync_states: () => [{ root: FIXTURE_ROOT_FALL, state: "syncing", running: 0 }],
        apply_auto_names: () => ({ moves: [], failures: [] }),
      },
    });
    await waitFor(() => expect(autoNameCalls()).toHaveLength(1));
    await waitFor(() => expect(autoNamesInFlightForTests(FIXTURE_ROOT_FALL)).toBe(false));
    await waitForWorkerEventsBridge();
    await waitFor(() => expect(syncStateOf(useSyncUiStore.getState(), FIXTURE_ROOT_FALL).state).toBe("syncing"));
    await endBusy(FIXTURE_ROOT_FALL);
    await waitFor(() => expect(autoNameCalls()).toHaveLength(2));
    await callReturned(FIXTURE_ROOT_FALL);
    // The second call's own busy period, late: it arms nothing.
    await beginBusy(FIXTURE_ROOT_FALL);
    await endBusy(FIXTURE_ROOT_FALL);
    await settle();
    expect(autoNameCalls()).toHaveLength(2);
  });

  it("apply_auto_names is asked once at start and not again when the settings change", async () => {
    let reads = 0;
    const { queryClient } = await bridgeAfterStart({
      get_settings: () => ({ ...fixtureSettings, max_running_jobs: 2 + reads++ }),
    });
    const before = queryClient.getQueryData<Settings>(qk.settings())!.max_running_jobs;
    await queryClient.invalidateQueries({ queryKey: qk.settings() });
    await waitFor(() =>
      expect(queryClient.getQueryData<Settings>(qk.settings())!.max_running_jobs).not.toBe(before),
    );
    await waitForWorkerEventsBridge();
    expect(autoNameCalls()).toHaveLength(0);
  });

  it("apply_auto_names is never called with an SSH worker, at start or at an idle edge", async () => {
    clearMockIpcLog();
    renderWithProviders(<></>, { fixtures: { get_settings: () => SSH_SETTINGS } });
    await waitForWorkerEventsBridge();
    await jobEdge(FIXTURE_ROOT_FALL);
    await waitForWorkerEventsBridge();
    expect(getMockIpcLog()).toContain("get_settings");
    expect(autoNameCalls()).toHaveLength(0);
  });

  it("apply_auto_names is not asked at job-finished, only at the idle edge after the job's sync", async () => {
    await bridgeAfterStart();
    await emit("arbor://sync-state", { root: FIXTURE_ROOT_FALL, state: "idle", running: 1 });
    await emit("arbor://job-finished", {
      job_id: "job-1",
      status: "succeeded",
      summary: null,
      operation: "update",
      root: FIXTURE_ROOT_FALL,
    });
    await emit("arbor://sync-state", { root: FIXTURE_ROOT_FALL, state: "syncing", running: 0 });
    await waitForWorkerEventsBridge();
    expect(autoNameCalls()).toHaveLength(0);
    await emit("arbor://sync-state", { root: FIXTURE_ROOT_FALL, state: "idle", running: 0 });
    await waitFor(() => expect(autoNameCalls()).toHaveLength(1));
  });

  it("apply_auto_names is asked at the idle edge after a job that owes a sync", async () => {
    await bridgeAfterStart();
    await jobEdgeWithSync(FIXTURE_ROOT_FALL);
    await waitFor(() => expect(autoNameCalls()).toHaveLength(1));
    await settle();
    expect(autoNameCalls()).toHaveLength(1);
  });

  it("apply_auto_names asks once at the idle edge after a job whose own sync failed", async () => {
    await bridgeAfterStart();
    const id = "job-sync-fails";
    await jobStarted(FIXTURE_ROOT_FALL, id);
    await beginBusy(FIXTURE_ROOT_FALL);
    await startSync(FIXTURE_ROOT_FALL);
    await jobFinished(FIXTURE_ROOT_FALL, id);
    // The sync fails (the remote is unreachable): a warning, then the library is idle again.
    await emit("arbor://sync-warning", { root: FIXTURE_ROOT_FALL, message: "Couldn't reach the remote" });
    await endBusy(FIXTURE_ROOT_FALL);
    await waitFor(() => expect(autoNameCalls()).toHaveLength(1));
    await settle();
    expect(autoNameCalls()).toHaveLength(1);
  });

  it("apply_auto_names is not asked at the idle edge of a user command alone", async () => {
    await bridgeAfterStart();
    // New lecture and Replace register as library commands: no source is waiting to be named.
    await commandEdge(FIXTURE_ROOT_FALL);
    await settle();
    expect(autoNameCalls()).toHaveLength(0);
  });

  it("apply_auto_names is not asked at the idle edge of a sync alone", async () => {
    await bridgeAfterStart();
    await startSync(FIXTURE_ROOT_FALL);
    await endBusy(FIXTURE_ROOT_FALL);
    await settle();
    expect(autoNameCalls()).toHaveLength(0);
  });

  it("apply_auto_names is not asked at the edge of a user command after a job's edge was answered", async () => {
    await bridgeAfterStart();
    // A job the window saw only end, while the library was busy, arms the call as it ends.
    await jobEdgeStartUnseen(FIXTURE_ROOT_FALL);
    await waitFor(() => expect(autoNameCalls()).toHaveLength(1));
    await callReturned(FIXTURE_ROOT_FALL);
    await jobEdge(FIXTURE_ROOT_FALL);
    await waitFor(() => expect(autoNameCalls()).toHaveLength(2));
    await callReturned(FIXTURE_ROOT_FALL);
    // The job's own arbor://job-finished came after its idle edge: it must not arm the next one.
    await commandEdge(FIXTURE_ROOT_FALL);
    await settle();
    expect(autoNameCalls()).toHaveLength(2);
  });

  it("apply_auto_names is not armed by a job that ended without running", async () => {
    await bridgeAfterStart();
    // A job the window saw only end, while the library was busy, is one that ran: it arms the call.
    await jobEdgeStartUnseen(FIXTURE_ROOT_FALL);
    await waitFor(() => expect(autoNameCalls()).toHaveLength(1));
    await callReturned(FIXTURE_ROOT_FALL);
    // A job a cancel dropped from the queue ends with arbor://job-finished and no busy period.
    await jobFinished(FIXTURE_ROOT_FALL, "job-queued-cancelled");
    await commandEdge(FIXTURE_ROOT_FALL);
    await settle();
    expect(autoNameCalls()).toHaveLength(1);
  });

  it("apply_auto_names ignores the idle edge its own call makes and asks again at the next real one", async () => {
    let release!: () => void;
    const gate = new Promise<void>((resolve) => (release = resolve));
    let calls = 0;
    await bridgeAfterStart({
      apply_auto_names: async () => {
        calls += 1;
        // The first call is the one at start. The second runs at the first job's edge: the library
        // runs it as a command, so it goes busy and idle around it, before the call returns.
        if (calls === 2) {
          await beginBusy(FIXTURE_ROOT_FALL);
          await endBusy(FIXTURE_ROOT_FALL);
          await gate;
        }
        return { moves: [], failures: [] };
      },
    });
    expect(calls).toBe(1);
    await jobEdge(FIXTURE_ROOT_FALL);
    await waitFor(() => expect(calls).toBe(2));
    // The call's own edges, and a busy period no job made while it is out, are no reason to ask again.
    await commandEdge(FIXTURE_ROOT_FALL);
    await settle();
    expect(calls).toBe(2);
    release();
    await callReturned(FIXTURE_ROOT_FALL);
    await settle();
    expect(calls).toBe(2);
    await jobEdge(FIXTURE_ROOT_FALL);
    await waitFor(() => expect(calls).toBe(3));
  });

  it("apply_auto_names asks once more when a job ended while its call was out", async () => {
    let release!: () => void;
    const gate = new Promise<void>((resolve) => (release = resolve));
    let calls = 0;
    await bridgeAfterStart({
      apply_auto_names: async () => {
        calls += 1;
        if (calls === 2) {
          await gate;
        }
        return { moves: [], failures: [] };
      },
    });
    await jobEdge(FIXTURE_ROOT_FALL);
    await waitFor(() => expect(calls).toBe(2));
    // Another job begins and ends while the call is out: no call goes out beside it, and its
    // sources are not forgotten.
    await jobEdge(FIXTURE_ROOT_FALL);
    await settle();
    expect(calls).toBe(2);
    release();
    await waitFor(() => expect(calls).toBe(3));
    await callReturned(FIXTURE_ROOT_FALL);
    await settle();
    expect(calls).toBe(3);
  });

  it("apply_auto_names asks once more when a job ended before its call returned and owes a sync", async () => {
    let release!: () => void;
    const gate = new Promise<void>((resolve) => (release = resolve));
    let calls = 0;
    await bridgeAfterStart({
      apply_auto_names: async () => {
        calls += 1;
        if (calls === 2) {
          await gate;
        }
        return { moves: [], failures: [] };
      },
    });
    await jobEdge(FIXTURE_ROOT_FALL);
    await waitFor(() => expect(calls).toBe(2));
    await jobEdgeWithSync(FIXTURE_ROOT_FALL);
    await settle();
    expect(calls).toBe(2);
    release();
    await waitFor(() => expect(calls).toBe(3));
  });

  // Each test below has every call make its own edges again, up to a cap, so that a loop shows as
  // many calls where a fix shows one.
  it("apply_auto_names stops at one call when each call starts an owed sync that fails", async () => {
    // Rust: the call's library command drops into `JobHub::finish`, which begins the owed sync
    // while a `sync-owed` marker exists. A sync that fails (the remote is unreachable) leaves the
    // marker, so each call makes `{idle, 1}`, `{syncing, 0}` and `{idle, 0}` again, and a warning (F147).
    let calls = 0;
    await bridgeAfterStart({
      apply_auto_names: async () => {
        calls += 1;
        if (calls >= 2 && calls < 12) {
          await beginBusy(FIXTURE_ROOT_FALL);
          await startSync(FIXTURE_ROOT_FALL);
          setTimeout(() => void endBusy(FIXTURE_ROOT_FALL), 5);
        }
        return { moves: [], failures: [] };
      },
    });
    expect(calls).toBe(1);
    await jobEdge(FIXTURE_ROOT_FALL);
    await new Promise((resolve) => setTimeout(resolve, 400));
    expect(calls).toBe(2);
  });

  it("apply_auto_names stops at one call when the own idle edge of every call arrives after its response", async () => {
    let calls = 0;
    await bridgeAfterStart({
      apply_auto_names: () => {
        calls += 1;
        if (calls >= 2 && calls < 12) {
          void beginBusy(FIXTURE_ROOT_FALL);
          setTimeout(() => void endBusy(FIXTURE_ROOT_FALL), 5);
        }
        return { moves: [], failures: [] };
      },
    });
    expect(calls).toBe(1);
    await jobEdge(FIXTURE_ROOT_FALL);
    await new Promise((resolve) => setTimeout(resolve, 300));
    expect(calls).toBe(2);
  });

  it("apply_auto_names stops at one call when both own edges of every call arrive after its response", async () => {
    let calls = 0;
    await bridgeAfterStart({
      apply_auto_names: () => {
        calls += 1;
        if (calls >= 2 && calls < 12) {
          setTimeout(() => {
            void beginBusy(FIXTURE_ROOT_FALL);
            void endBusy(FIXTURE_ROOT_FALL);
          }, 5);
        }
        return { moves: [], failures: [] };
      },
    });
    await jobEdge(FIXTURE_ROOT_FALL);
    await new Promise((resolve) => setTimeout(resolve, 300));
    expect(calls).toBe(2);
  });

  it("apply_auto_names ignores its own idle edge when it arrives after the call returned", async () => {
    let calls = 0;
    await bridgeAfterStart({
      apply_auto_names: async () => {
        calls += 1;
        if (calls === 2) {
          // Its `{idle, 1}` made it, its `{idle, 0}` is still on the way.
          await beginBusy(FIXTURE_ROOT_FALL);
        }
        return { moves: [], failures: [] };
      },
    });
    expect(calls).toBe(1);
    await jobEdge(FIXTURE_ROOT_FALL);
    await waitFor(() => expect(calls).toBe(2));
    await callReturned(FIXTURE_ROOT_FALL);
    await endBusy(FIXTURE_ROOT_FALL);
    await settle();
    expect(calls).toBe(2);
  });

  it("apply_auto_names ignores its own busy period when both edges arrive after the call returned", async () => {
    let calls = 0;
    await bridgeAfterStart({
      apply_auto_names: () => {
        calls += 1;
        return { moves: [], failures: [] };
      },
    });
    await jobEdge(FIXTURE_ROOT_FALL);
    await waitFor(() => expect(calls).toBe(2));
    await callReturned(FIXTURE_ROOT_FALL);
    await commandEdge(FIXTURE_ROOT_FALL);
    await settle();
    expect(calls).toBe(2);
  });

  it("a failed apply_auto_names ignores its own idle edge when it arrives after the failure", async () => {
    const { toast } = await import("sonner");
    const errorSpy = vi.spyOn(toast, "error");
    let calls = 0;
    await bridgeAfterStart({
      apply_auto_names: async () => {
        calls += 1;
        if (calls === 2) {
          await beginBusy(FIXTURE_ROOT_FALL);
          throw "Bio/notes-2.pdf: couldn't move the file";
        }
        return { moves: [], failures: [] };
      },
    });
    await jobEdge(FIXTURE_ROOT_FALL);
    await waitFor(() =>
      expect(errorSpy).toHaveBeenCalledWith("Bio/notes-2.pdf: couldn't move the file"),
    );
    await callReturned(FIXTURE_ROOT_FALL);
    await endBusy(FIXTURE_ROOT_FALL);
    await settle();
    expect(calls).toBe(2);
  });

  it("apply_auto_names asks at the idle edge of the next job after its own late edges were ignored", async () => {
    let calls = 0;
    await bridgeAfterStart({
      apply_auto_names: () => {
        calls += 1;
        return { moves: [], failures: [] };
      },
    });
    await jobEdge(FIXTURE_ROOT_FALL);
    await waitFor(() => expect(calls).toBe(2));
    await callReturned(FIXTURE_ROOT_FALL);
    await commandEdge(FIXTURE_ROOT_FALL);
    await settle();
    expect(calls).toBe(2);
    // The late pair was the call's one busy period: what comes next is a real job's.
    await jobEdgeWithSync(FIXTURE_ROOT_FALL);
    await waitFor(() => expect(calls).toBe(3));
  });

  it("apply_auto_names asks at the idle edge of a job when its own edges never arrive", async () => {
    // A call the library refused (a job or a sync held it) registers nothing and emits nothing.
    let calls = 0;
    await bridgeAfterStart({
      apply_auto_names: () => {
        calls += 1;
        return { moves: [], failures: [] };
      },
    });
    await jobEdge(FIXTURE_ROOT_FALL);
    await waitFor(() => expect(calls).toBe(2));
    await callReturned(FIXTURE_ROOT_FALL);
    await jobEdge(FIXTURE_ROOT_FALL);
    await waitFor(() => expect(calls).toBe(3));
  });

  it("apply_auto_names asks at the idle edge of a job that begins while its own edges are still awaited", async () => {
    let calls = 0;
    await bridgeAfterStart({
      apply_auto_names: () => {
        calls += 1;
        return { moves: [], failures: [] };
      },
    });
    await jobEdge(FIXTURE_ROOT_FALL);
    await waitFor(() => expect(calls).toBe(2));
    await callReturned(FIXTURE_ROOT_FALL);
    // The call's own edges never came. A job starts at once: its sync shows it is not the call's.
    await jobEdgeWithSync(FIXTURE_ROOT_FALL);
    await waitFor(() => expect(calls).toBe(3));
  });

  it("apply_auto_names keeps its late own edges to their library and asks at the idle edge of another library", async () => {
    const callsFor = (root: string) =>
      autoNameCalls().filter((call) => (call.args as { root: string }).root === root).length;
    let fallCalls = 0;
    await bridgeAfterStart({
      apply_auto_names: async (args) => {
        const root = (args as { root: string }).root;
        // The start-up call is the first for this library; the one at its edge is the second.
        if (root === FIXTURE_ROOT_FALL && (fallCalls += 1) === 2) {
          await beginBusy(FIXTURE_ROOT_FALL);
        }
        return { moves: [], failures: [] };
      },
    });
    await jobEdge(FIXTURE_ROOT_FALL);
    await waitFor(() => expect(callsFor(FIXTURE_ROOT_FALL)).toBe(1));
    await callReturned(FIXTURE_ROOT_FALL);
    // Another library's job asks for its own library only, and the first library's late edge asks for nothing.
    await jobEdge(FIXTURE_ROOT_SHARED);
    await waitFor(() => expect(callsFor(FIXTURE_ROOT_SHARED)).toBe(1));
    await callReturned(FIXTURE_ROOT_SHARED);
    await endBusy(FIXTURE_ROOT_FALL);
    await settle();
    expect(callsFor(FIXTURE_ROOT_FALL)).toBe(1);
    expect(callsFor(FIXTURE_ROOT_SHARED)).toBe(1);
  });

  it("apply_auto_names failures show as one toast and moves show none", async () => {
    const { toast } = await import("sonner");
    const errorSpy = vi.spyOn(toast, "error");
    const others = [
      vi.spyOn(toast, "success"),
      vi.spyOn(toast, "info"),
      vi.spyOn(toast, "warning"),
      vi.spyOn(toast, "message"),
    ];
    let answer: { moves: { from: string; to: string }[]; failures: string[] } = { moves: [], failures: [] };
    await bridgeAfterStart({ apply_auto_names: () => answer });
    answer = {
      moves: [{ from: "Bio/notes-2.pdf", to: "Bio/Cell Respiration.pdf" }],
      failures: ["Bio/other-2.pdf: the title gives no usable name", "Bio/third-2.pdf: file is missing"],
    };
    await jobEdge(FIXTURE_ROOT_FALL);
    await waitFor(() => expect(errorSpy).toHaveBeenCalledOnce());
    expect(errorSpy).toHaveBeenCalledWith(
      "Couldn't name some files after their lectures.",
      {
        description:
          "Bio/other-2.pdf: the title gives no usable name\nBio/third-2.pdf: file is missing",
      },
    );
    for (const spy of others) {
      expect(spy).not.toHaveBeenCalled();
    }
  });

  it("apply_auto_names moves show no toast and refresh the library queries", async () => {
    const { toast } = await import("sonner");
    const spies = (["error", "success", "info", "warning", "message"] as const).map((kind) =>
      vi.spyOn(toast, kind),
    );
    let answer: { moves: { from: string; to: string }[]; failures: string[] } = { moves: [], failures: [] };
    const { queryClient } = await bridgeAfterStart({ apply_auto_names: () => answer });
    answer = {
      moves: [{ from: "cell-biology/notes-2.pdf", to: "cell-biology/Cell Respiration.pdf" }],
      failures: [],
    };
    const invalidate = vi.spyOn(queryClient, "invalidateQueries");
    await jobEdge(FIXTURE_ROOT_FALL);
    await waitFor(() =>
      expect(invalidate).toHaveBeenCalledWith({ queryKey: ["digests", FIXTURE_ROOT_FALL] }),
    );
    expect(invalidate).toHaveBeenCalledWith({ queryKey: qk.library(FIXTURE_ROOT_FALL) });
    for (const spy of spies) {
      expect(spy).not.toHaveBeenCalled();
    }
  });

  it("apply_auto_names with nothing to name leaves the library queries alone", async () => {
    const { queryClient } = await bridgeAfterStart();
    const invalidate = vi.spyOn(queryClient, "invalidateQueries");
    await jobEdge(FIXTURE_ROOT_FALL);
    await waitFor(() => expect(autoNameCalls()).toHaveLength(1));
    await waitForWorkerEventsBridge();
    expect(invalidate).not.toHaveBeenCalledWith({ queryKey: ["digests", FIXTURE_ROOT_FALL] });
  });

  it("a refused apply_auto_names shows its plain string as a toast", async () => {
    const { toast } = await import("sonner");
    const errorSpy = vi.spyOn(toast, "error");
    let refuse = false;
    await bridgeAfterStart({
      apply_auto_names: () => {
        if (refuse) {
          throw "Bio/notes-2.pdf: couldn't move the file";
        }
        return { moves: [], failures: [] };
      },
    });
    refuse = true;
    await jobEdge(FIXTURE_ROOT_FALL);
    await waitFor(() => expect(errorSpy).toHaveBeenCalledWith("Bio/notes-2.pdf: couldn't move the file"));
  });

  it("a refusal that is not about a busy library is not tried again while a busy one is", async () => {
    setAutoNamesBusyRetryForTests(30);
    let calls = 0;
    let refusal = "Bio/notes-2.pdf: couldn't move the file";
    await bridgeAfterStart({
      apply_auto_names: () => {
        calls += 1;
        if (refusal) {
          throw refusal;
        }
        return { moves: [], failures: [] };
      },
    });
    await jobEdge(FIXTURE_ROOT_FALL);
    await waitFor(() => expect(calls).toBe(2));
    await new Promise((resolve) => setTimeout(resolve, 200));
    expect(calls).toBe(2);
    // The same job edge again, with a refusal that says the library was busy: that one is tried once more.
    refusal = "The library is busy. Try again in a moment.";
    await jobEdge(FIXTURE_ROOT_FALL);
    await waitFor(() => expect(calls).toBe(3));
    refusal = "";
    await waitFor(() => expect(calls).toBe(4));
    await new Promise((resolve) => setTimeout(resolve, 200));
    expect(calls).toBe(4);
  });

  it("a busy apply_auto_names is tried once more after a pause and not again", async () => {
    const { toast } = await import("sonner");
    const errorSpy = vi.spyOn(toast, "error");
    setAutoNamesBusyRetryForTests(40);
    let calls = 0;
    await bridgeAfterStart({
      apply_auto_names: async () => {
        calls += 1;
        if (calls >= 2 && calls < 12) {
          // A refused call registered as a library command first: its own edges come, its end
          // after the response. They ask for no call, and neither does the refusal.
          await beginBusy(FIXTURE_ROOT_FALL);
          setTimeout(() => void endBusy(FIXTURE_ROOT_FALL), 5);
          throw "The library is busy. Try again in a moment.";
        }
        return { moves: [], failures: [] };
      },
    });
    await jobEdge(FIXTURE_ROOT_FALL);
    await waitFor(() => expect(calls).toBe(3));
    await new Promise((resolve) => setTimeout(resolve, 300));
    expect(calls).toBe(3);
    expect(errorSpy).toHaveBeenCalledTimes(2);
  });

  describe("a library the user can only view, C161", () => {
    const libraryAs = (role: "owner" | "editor" | "viewer") => () => ({
      present: true as const,
      role,
      name: "Shared",
      members: [],
      created_by: "a@test.local",
      provider: null,
    });
    // What the worker answers a viewer: `assert_can_write` runs before any source is looked at.
    const viewerRefusal = () => {
      throw "Viewers cannot run write jobs or push. Your role on this library is viewer.";
    };

    it("apply_auto_names is not called for a viewer, at start or at an idle edge, and shows no error toast", async () => {
      const { toast } = await import("sonner");
      const errorSpy = vi.spyOn(toast, "error");
      clearMockIpcLog();
      renderWithProviders(<></>, {
        fixtures: { library_show: libraryAs("viewer"), apply_auto_names: viewerRefusal },
      });
      await waitForWorkerEventsBridge();
      await jobEdge(FIXTURE_ROOT_FALL);
      await settle();
      expect(getMockIpcLog()).toContain("library_show");
      expect(autoNameCalls()).toHaveLength(0);
      expect(errorSpy).not.toHaveBeenCalled();
    });

    it("apply_auto_names is called for an editor, at start and at an idle edge", async () => {
      await bridgeAfterStart({ library_show: libraryAs("editor") });
      await jobEdge(FIXTURE_ROOT_FALL);
      await waitFor(() => expect(autoNameCalls()).toHaveLength(1));
    });

    it("apply_auto_names is called when the library role cannot be read, as the review does", async () => {
      await bridgeAfterStart({
        library_show: () => {
          throw "Couldn't read the library.";
        },
      });
      await jobEdge(FIXTURE_ROOT_FALL);
      await waitFor(() => expect(autoNameCalls()).toHaveLength(1));
    });
  });

  describe("the start call that ran, C165", () => {
    it("apply_auto_names is not asked again at start when its own finish began an owed sync that failed before its answer", async () => {
      let calls = 0;
      clearMockIpcLog();
      renderWithProviders(<></>, {
        fixtures: {
          sync_states: () => [],
          apply_auto_names: async () => {
            calls += 1;
            if (calls > 3) {
              // Only a runaway loop of calls gets here; a call that ran ends it, with its count to fail on.
              return { moves: [{ from: "a", to: "b" }], failures: [] };
            }
            // The library was free, so the call ran; its own finish begins the owed sync, which fails.
            await edge("idle", 1);
            await edge("syncing", 0);
            await edge("idle", 0);
            return { moves: [{ from: "a", to: "b" }], failures: [] };
          },
        },
      });
      await waitFor(() => expect(calls).toBeGreaterThanOrEqual(1));
      await callReturned(FIXTURE_ROOT_FALL);
      await settle();
      expect(calls).toBe(1);
    });

    it("apply_auto_names is not asked again at start when its own sync edges come after a failures answer", async () => {
      let calls = 0;
      clearMockIpcLog();
      renderWithProviders(<></>, {
        fixtures: {
          sync_states: () => [],
          apply_auto_names: () => {
            calls += 1;
            return { moves: [], failures: ["a.pdf: couldn't be moved"] };
          },
        },
      });
      await waitFor(() => expect(calls).toBe(1));
      await callReturned(FIXTURE_ROOT_FALL);
      await edge("idle", 1);
      await edge("syncing", 0);
      await edge("idle", 0);
      await settle();
      expect(calls).toBe(1);
    });

    it("apply_auto_names asks once more when the hold that kept an empty start call out ended while it was out", async () => {
      let calls = 0;
      clearMockIpcLog();
      renderWithProviders(<></>, {
        fixtures: {
          sync_states: () => [{ root: FIXTURE_ROOT_FALL, state: "syncing", running: 0 }],
          apply_auto_names: async () => {
            calls += 1;
            if (calls === 1) {
              await waitFor(() =>
                expect(syncStateOf(useSyncUiStore.getState(), FIXTURE_ROOT_FALL).state).toBe("syncing"),
              );
              // The launch-time sync ends before the held call's answer reaches the webview.
              await edge("idle", 0);
            }
            return { moves: [], failures: [] };
          },
        },
      });
      await waitFor(() => expect(calls).toBe(2));
      await callReturned(FIXTURE_ROOT_FALL);
      await settle();
      expect(calls).toBe(2);
    });

    it("apply_auto_names is not asked again at start when the hold that kept it out ended while it was out and it then named a source", async () => {
      let calls = 0;
      clearMockIpcLog();
      renderWithProviders(<></>, {
        fixtures: {
          sync_states: () => [{ root: FIXTURE_ROOT_FALL, state: "syncing", running: 0 }],
          apply_auto_names: async () => {
            calls += 1;
            if (calls === 1) {
              await waitFor(() =>
                expect(syncStateOf(useSyncUiStore.getState(), FIXTURE_ROOT_FALL).state).toBe("syncing"),
              );
              // The launch-time sync ends while the call is out; the library then takes the call and
              // it names a source, and its own busy period reaches the webview after the answer.
              await edge("idle", 0);
            }
            return { moves: [{ from: "a.pdf", to: "b.pdf" }], failures: [] };
          },
        },
      });
      await waitFor(() => expect(calls).toBe(1));
      await callReturned(FIXTURE_ROOT_FALL);
      await edge("idle", 1);
      await edge("idle", 0);
      await settle();
      expect(calls).toBe(1);
    });
  });

  describe("a call that failed on its sources, C167", () => {
    const FAILURE = "Bio/notes (2).pdf: couldn't be named: Bio/Cell Respiration.pdf already exists";

    it("apply_auto_names is not asked again at start when every source failed and its own owed sync ended before the failure", async () => {
      const { toast } = await import("sonner");
      const errorSpy = vi.spyOn(toast, "error");
      let calls = 0;
      clearMockIpcLog();
      renderWithProviders(<></>, {
        fixtures: {
          sync_states: () => [],
          apply_auto_names: async () => {
            calls += 1;
            if (calls > 3) {
              // Only a runaway loop of calls gets here; a call that ran ends it, with its count to fail on.
              return { moves: [{ from: "a", to: "b" }], failures: [] };
            }
            // The library was free, so the call ran: its one source could not be named (nothing
            // moved, so Rust rejects with the failure lines), and its own finish began the owed sync.
            await edge("idle", 1);
            await edge("syncing", 0);
            await edge("idle", 0);
            throw FAILURE;
          },
        },
      });
      await waitFor(() => expect(calls).toBeGreaterThanOrEqual(1));
      await callReturned(FIXTURE_ROOT_FALL);
      await settle();
      expect(calls).toBe(1);
      expect(errorSpy.mock.calls.map((call) => call[0])).toEqual([FAILURE]);
    });

    it("apply_auto_names is not asked again at start when every source failed and its own edges come after the failure", async () => {
      const { toast } = await import("sonner");
      const errorSpy = vi.spyOn(toast, "error");
      let calls = 0;
      clearMockIpcLog();
      renderWithProviders(<></>, {
        fixtures: {
          sync_states: () => [],
          apply_auto_names: () => {
            calls += 1;
            throw FAILURE;
          },
        },
      });
      await waitFor(() => expect(calls).toBe(1));
      await callReturned(FIXTURE_ROOT_FALL);
      await edge("idle", 1);
      await edge("syncing", 0);
      await edge("idle", 0);
      await settle();
      expect(calls).toBe(1);
      expect(errorSpy.mock.calls.map((call) => call[0])).toEqual([FAILURE]);
    });

    it("apply_auto_names is not asked again at start when the hold that kept it out ended while it was out and every source then failed", async () => {
      const { toast } = await import("sonner");
      const errorSpy = vi.spyOn(toast, "error");
      let calls = 0;
      clearMockIpcLog();
      renderWithProviders(<></>, {
        fixtures: {
          sync_states: () => [{ root: FIXTURE_ROOT_FALL, state: "syncing", running: 0 }],
          apply_auto_names: async () => {
            calls += 1;
            if (calls === 1) {
              await waitFor(() =>
                expect(syncStateOf(useSyncUiStore.getState(), FIXTURE_ROOT_FALL).state).toBe("syncing"),
              );
              await edge("idle", 0);
            }
            throw FAILURE;
          },
        },
      });
      await waitFor(() => expect(calls).toBe(1));
      await callReturned(FIXTURE_ROOT_FALL);
      await edge("idle", 1);
      await edge("idle", 0);
      await settle();
      expect(calls).toBe(1);
      expect(errorSpy.mock.calls.map((call) => call[0])).toEqual([FAILURE]);
    });

    it("apply_auto_names is not asked again at start when a launch sync ended while the role was read and every source then failed", async () => {
      const { toast } = await import("sonner");
      const errorSpy = vi.spyOn(toast, "error");
      let calls = 0;
      clearMockIpcLog();
      renderWithProviders(<></>, {
        fixtures: {
          sync_states: () => [{ root: FIXTURE_ROOT_FALL, state: "syncing", running: 0 }],
          library_show: async () => {
            await waitFor(() =>
              expect(syncStateOf(useSyncUiStore.getState(), FIXTURE_ROOT_FALL).state).toBe("syncing"),
            );
            // The launch-time sync (an owed one, online) ends while the role is read.
            await edge("idle", 0);
            return {
              present: true,
              role: "editor",
              name: "Library",
              members: [],
              created_by: "a@test.local",
              provider: null,
            };
          },
          apply_auto_names: async () => {
            calls += 1;
            // The library is free now: the call is taken, and its one source fails.
            await edge("idle", 1);
            await edge("idle", 0);
            throw FAILURE;
          },
        },
      });
      await waitFor(() => expect(calls).toBe(1));
      await callReturned(FIXTURE_ROOT_FALL);
      await settle();
      expect(calls).toBe(1);
      expect(errorSpy.mock.calls.map((call) => call[0])).toEqual([FAILURE]);
    });

    it("apply_auto_names is not asked again at start when it had nothing to name and its own owed sync ended before the answer", async () => {
      let calls = 0;
      clearMockIpcLog();
      renderWithProviders(<></>, {
        fixtures: {
          sync_states: () => [],
          apply_auto_names: async () => {
            calls += 1;
            if (calls > 3) {
              // Only a runaway loop of calls gets here; a call that ran ends it, with its count to fail on.
              return { moves: [{ from: "a", to: "b" }], failures: [] };
            }
            await edge("idle", 1);
            await edge("syncing", 0);
            await edge("idle", 0);
            return { moves: [], failures: [] };
          },
        },
      });
      await waitFor(() => expect(calls).toBe(1));
      await callReturned(FIXTURE_ROOT_FALL);
      await settle();
      expect(calls).toBe(1);
    });

    it("apply_auto_names is not asked again at start when it had nothing to name and its own edges come after the answer", async () => {
      let calls = 0;
      clearMockIpcLog();
      renderWithProviders(<></>, {
        fixtures: {
          sync_states: () => [],
          apply_auto_names: () => {
            calls += 1;
            return { moves: [], failures: [] };
          },
        },
      });
      await waitFor(() => expect(calls).toBe(1));
      await callReturned(FIXTURE_ROOT_FALL);
      await edge("idle", 1);
      await edge("syncing", 0);
      await edge("idle", 0);
      await settle();
      expect(calls).toBe(1);
    });
  });

  describe("a conflict that reached the webview after an empty answer, C171", () => {
    it("apply_auto_names asks once more when its own busy period and the conflict both come after the empty answer", async () => {
      let calls = 0;
      await bridgeAfterStart({
        apply_auto_names: () => {
          calls += 1;
          if (calls === 2) {
            // Rust: submit gives {idle,1}; run_after finds the library held and returns Ok(None); Drop
            // gives {conflict,0}; then the empty answer. Both events reach the webview after it (F146).
            setTimeout(() => {
              void beginBusy(FIXTURE_ROOT_FALL);
              void edge("conflict", 0);
            }, 5);
          }
          return { moves: [], failures: [] };
        },
      });
      await jobEdge(FIXTURE_ROOT_FALL);
      await waitFor(() => expect(calls).toBe(2));
      await callReturned(FIXTURE_ROOT_FALL);
      await new Promise((r) => setTimeout(r, 30));
      await edge("idle", 0);
      await settle();
      expect(calls).toBe(3);
    });

    it("apply_auto_names asks once more when only the conflict comes after the empty answer", async () => {
      let calls = 0;
      await bridgeAfterStart({
        apply_auto_names: async () => {
          calls += 1;
          if (calls === 2) {
            await beginBusy(FIXTURE_ROOT_FALL);
            setTimeout(() => void edge("conflict", 0), 5);
          }
          return { moves: [], failures: [] };
        },
      });
      await jobEdge(FIXTURE_ROOT_FALL);
      await waitFor(() => expect(calls).toBe(2));
      await callReturned(FIXTURE_ROOT_FALL);
      await new Promise((r) => setTimeout(r, 30));
      await edge("idle", 0);
      await settle();
      expect(calls).toBe(3);
    });

    it("apply_auto_names asks nothing at a later conflict after an empty answer whose idle edge came", async () => {
      let calls = 0;
      await bridgeAfterStart({
        apply_auto_names: async () => {
          calls += 1;
          if (calls === 2) {
            await beginBusy(FIXTURE_ROOT_FALL);
          }
          return { moves: [], failures: [] };
        },
      });
      await jobEdge(FIXTURE_ROOT_FALL);
      await waitFor(() => expect(calls).toBe(2));
      await callReturned(FIXTURE_ROOT_FALL);
      await edge("idle", 0);
      // A later sync conflicts on its own: the empty call before it was not kept out by it.
      await edge("syncing", 0);
      await edge("conflict", 0);
      await edge("idle", 0);
      await settle();
      expect(calls).toBe(2);
    });
  });

  describe("a call that came back empty while the library was held, C168", () => {
    it("apply_auto_names asks once more when a conflict its own call found ends", async () => {
      let calls = 0;
      await bridgeAfterStart({
        apply_auto_names: async () => {
          calls += 1;
          if (calls === 2) {
            // Rust: the call's submit reads the conflict session a commit's sync left, refuses the
            // call (an empty answer) and announces the library as held.
            await edge("conflict", 0);
          }
          return { moves: [], failures: [] };
        },
      });
      await jobEdge(FIXTURE_ROOT_FALL);
      await waitFor(() => expect(calls).toBe(2));
      await callReturned(FIXTURE_ROOT_FALL);
      // The user resolves the conflict: the library goes from held to idle.
      await edge("idle", 0);
      await waitFor(() => expect(calls).toBe(3));
      await callReturned(FIXTURE_ROOT_FALL);
      await settle();
      expect(calls).toBe(3);
    });

    it("apply_auto_names asks once more when a sync that began while its call was out ends", async () => {
      let calls = 0;
      await bridgeAfterStart({
        apply_auto_names: async () => {
          calls += 1;
          if (calls === 2) {
            await startSync(FIXTURE_ROOT_FALL);
          }
          return { moves: [], failures: [] };
        },
      });
      await jobEdge(FIXTURE_ROOT_FALL);
      await waitFor(() => expect(calls).toBe(2));
      await callReturned(FIXTURE_ROOT_FALL);
      await endBusy(FIXTURE_ROOT_FALL);
      await waitFor(() => expect(calls).toBe(3));
      await callReturned(FIXTURE_ROOT_FALL);
      await settle();
      expect(calls).toBe(3);
    });

    it("apply_auto_names asks once more when a sync that began before its call answered ends while the call is still out", async () => {
      let release!: () => void;
      const gate = new Promise<void>((resolve) => (release = resolve));
      let calls = 0;
      await bridgeAfterStart({
        apply_auto_names: async () => {
          calls += 1;
          if (calls === 2) {
            await startSync(FIXTURE_ROOT_FALL);
            await gate;
          }
          return { moves: [], failures: [] };
        },
      });
      await jobEdge(FIXTURE_ROOT_FALL);
      await waitFor(() => expect(calls).toBe(2));
      await endBusy(FIXTURE_ROOT_FALL);
      release();
      await waitFor(() => expect(calls).toBe(3));
      await callReturned(FIXTURE_ROOT_FALL);
      await settle();
      expect(calls).toBe(3);
    });

    it("apply_auto_names asks once more when a conflict came to hold the library after its call was taken", async () => {
      let calls = 0;
      await bridgeAfterStart({
        apply_auto_names: async () => {
          calls += 1;
          if (calls === 2) {
            // Taken (`{idle, 1}`), then found the library held while it waited for the repo lock.
            await beginBusy(FIXTURE_ROOT_FALL);
            await edge("conflict", 0);
          }
          return { moves: [], failures: [] };
        },
      });
      await jobEdge(FIXTURE_ROOT_FALL);
      await waitFor(() => expect(calls).toBe(2));
      await callReturned(FIXTURE_ROOT_FALL);
      await edge("idle", 0);
      await waitFor(() => expect(calls).toBe(3));
      await callReturned(FIXTURE_ROOT_FALL);
      await settle();
      expect(calls).toBe(3);
    });

    it("apply_auto_names does not ask again for a call that named a source while a sync was running", async () => {
      let calls = 0;
      await bridgeAfterStart({
        apply_auto_names: async () => {
          calls += 1;
          if (calls === 2) {
            await startSync(FIXTURE_ROOT_FALL);
            return { moves: [{ from: "a.pdf", to: "b.pdf" }], failures: [] };
          }
          return { moves: [], failures: [] };
        },
      });
      await jobEdge(FIXTURE_ROOT_FALL);
      await waitFor(() => expect(calls).toBe(2));
      await callReturned(FIXTURE_ROOT_FALL);
      await endBusy(FIXTURE_ROOT_FALL);
      await settle();
      expect(calls).toBe(2);
    });

    it("apply_auto_names stops at one call when the own edges of every call, owed sync included, arrive after its answer", async () => {
      let calls = 0;
      await bridgeAfterStart({
        apply_auto_names: () => {
          calls += 1;
          if (calls >= 2 && calls < 12) {
            setTimeout(() => {
              void beginBusy(FIXTURE_ROOT_FALL);
              void startSync(FIXTURE_ROOT_FALL);
              void endBusy(FIXTURE_ROOT_FALL);
            }, 5);
          }
          return { moves: [], failures: [] };
        },
      });
      await jobEdge(FIXTURE_ROOT_FALL);
      await new Promise((resolve) => setTimeout(resolve, 300));
      expect(calls).toBe(2);
    });

    it("apply_auto_names is not asked at the end of a sync after a call whose own busy period was seen", async () => {
      let calls = 0;
      await bridgeAfterStart({
        apply_auto_names: async () => {
          calls += 1;
          if (calls === 2) {
            await beginBusy(FIXTURE_ROOT_FALL);
            await endBusy(FIXTURE_ROOT_FALL);
          }
          return { moves: [], failures: [] };
        },
      });
      await jobEdge(FIXTURE_ROOT_FALL);
      await waitFor(() => expect(calls).toBe(2));
      await callReturned(FIXTURE_ROOT_FALL);
      // A sync the user starts afterwards: the call ran, so nothing was kept out.
      await startSync(FIXTURE_ROOT_FALL);
      await endBusy(FIXTURE_ROOT_FALL);
      await settle();
      expect(calls).toBe(2);
    });
  });
});
