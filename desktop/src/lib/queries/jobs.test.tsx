import { QueryClientProvider } from "@tanstack/react-query";
import { renderHook, waitFor, act } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it } from "vitest";

import { invoke } from "~/lib/ipc";
import { qk } from "~/lib/queries/keys";
import {
  useCancelAllJobsMutation,
  useCancelJobMutation,
  useStartFlashcardJobMutation,
  useStartQuizJobMutation,
  useStartStudyJobMutation,
  useStartUpdateMutation,
} from "~/lib/queries/jobs";
import { createAppQueryClient } from "~/lib/query-client";
import { resetJobStoreForTests, useJobStore } from "~/stores/job-store";
import { FIXTURE_ROOT_FALL } from "~/test/fixtures/data";
import { clearMockIpcLog, getMockIpcCalls } from "~/test/mock-handlers";
import { clearTauriMocks, installMockIpc } from "~/test/mock-ipc";
import { renderWithProviders } from "~/test/render";

const ROOT = "/mock/knowledge/fall-2026";
const DIGESTS = ["cell-biology/digests/2026-09-12-membranes.md"];

function mount(calls: unknown[]) {
  return renderWithProviders(<></>, {
    minimal: true,
    fixtures: {
      start_study_job: (args) => {
        calls.push(args);
        return "job-1";
      },
    },
  });
}

describe("study job scope", () => {
  afterEach(() => clearTauriMocks());

  it("flashcards pass digests through to start_study_job", async () => {
    const calls: unknown[] = [];
    const { Wrapper } = mount(calls);
    const { result } = renderHook(() => useStartFlashcardJobMutation(ROOT), { wrapper: Wrapper });
    await act(async () => {
      await result.current.mutateAsync({
        course: "cell-biology",
        force: false,
        model: "m",
        provider: "grok",
        digests: DIGESTS,
      });
    });
    await waitFor(() => expect(calls).toHaveLength(1));
    expect(calls[0]).toMatchObject({ skill: "flashcards", course: "cell-biology", digests: DIGESTS });
    expect(calls[0]).not.toHaveProperty("fromText");
  });

  it("quiz passes fromText and digests, and an unscoped run sends neither", async () => {
    const calls: unknown[] = [];
    const { Wrapper } = mount(calls);
    const { result } = renderHook(() => useStartQuizJobMutation(ROOT), { wrapper: Wrapper });
    await act(async () => {
      await result.current.mutateAsync({
        course: "cell-biology",
        force: false,
        model: "m",
        provider: "grok",
        digests: DIGESTS,
        fromText: "Osmosis moves water toward higher solute.",
      });
      await result.current.mutateAsync({
        course: "cell-biology",
        force: true,
        model: "m",
        provider: "grok",
      });
    });
    expect(calls[0]).toMatchObject({
      skill: "quiz",
      digests: DIGESTS,
      fromText: "Osmosis moves water toward higher solute.",
    });
    expect(calls[1]).not.toHaveProperty("digests");
    expect(calls[1]).not.toHaveProperty("fromText");
  });

  it("the generic study job mutation forwards whatever scope it is given", async () => {
    const calls: unknown[] = [];
    const { Wrapper } = mount(calls);
    const { result } = renderHook(() => useStartStudyJobMutation(ROOT), { wrapper: Wrapper });
    await act(async () => {
      await result.current.mutateAsync({
        root: ROOT,
        course: "cell-biology",
        skill: "flashcards",
        digests: DIGESTS,
      });
    });
    expect(calls[0]).toMatchObject({ digests: DIGESTS });
  });
});

function setup() {
  const client = createAppQueryClient();
  const wrapper = ({ children }: { children: React.ReactNode }) => (
    <QueryClientProvider client={client}>{children}</QueryClientProvider>
  );
  return { client, wrapper };
}

const callsTo = (cmd: string) => getMockIpcCalls().filter((c) => c.cmd === cmd);

describe("job mutations", () => {
  beforeEach(() => {
    resetJobStoreForTests();
  });

  afterEach(() => {
    clearTauriMocks();
  });

  it("useStartUpdateMutation tracks every job start_update returned on its own, each waiting for its start event", async () => {
    installMockIpc({ start_update: () => ["job-bio", "job-chem"] });
    const { client, wrapper } = setup();
    const { result } = renderHook(() => useStartUpdateMutation(FIXTURE_ROOT_FALL), { wrapper });

    const ids = await result.current.mutateAsync({
      model: "m",
      selections: [{ path: "Bio/a.pdf" }, { path: "Chem/b.pdf" }],
    });

    expect(ids).toEqual(["job-bio", "job-chem"]);
    const { jobs } = useJobStore.getState();
    expect(Object.keys(jobs)).toEqual(["job-bio", "job-chem"]);
    expect(jobs["job-bio"]).toMatchObject({ kind: "update", root: FIXTURE_ROOT_FALL, status: "queued" });
    expect(jobs["job-chem"]).toMatchObject({ kind: "update", root: FIXTURE_ROOT_FALL, status: "queued" });
    expect(client.getQueryState(qk.jobs(FIXTURE_ROOT_FALL))).toBeUndefined();
  });

  it("useStartUpdateMutation leaves the store alone when every class was skipped", async () => {
    installMockIpc({ start_update: () => [] });
    const { wrapper } = setup();
    const { result } = renderHook(() => useStartUpdateMutation(FIXTURE_ROOT_FALL), { wrapper });

    await result.current.mutateAsync({ model: "m", selections: [{ path: "Bio/a.pdf" }] });

    expect(useJobStore.getState().jobs).toEqual({});
  });

  it("a study job is tracked with its class, as a study job, until its start event", async () => {
    const calls: unknown[] = [];
    const { Wrapper } = mount(calls);
    const { result } = renderHook(() => useStartFlashcardJobMutation(ROOT), { wrapper: Wrapper });
    await act(async () => {
      await result.current.mutateAsync({
        course: "cell-biology",
        force: false,
        model: "m",
        provider: "grok",
      });
    });
    expect(useJobStore.getState().jobs["job-1"]).toMatchObject({
      kind: "study",
      root: ROOT,
      course: "cell-biology",
      status: "queued",
    });
  });

  it("useCancelJobMutation sends the job id as jobId (Tauri maps args by camelCase)", async () => {
    installMockIpc();
    const { wrapper } = setup();
    const { result } = renderHook(() => useCancelJobMutation(), { wrapper });

    await result.current.mutateAsync("job-7");

    expect(callsTo("cancel_job").map((c) => c.args)).toEqual([{ jobId: "job-7" }]);
  });

  it("useCancelAllJobsMutation cancels every job with cancel_all_jobs", async () => {
    clearMockIpcLog();
    installMockIpc();
    const { wrapper } = setup();
    const all = renderHook(() => useCancelAllJobsMutation(), { wrapper });

    await all.result.current.mutateAsync();

    expect(callsTo("cancel_all_jobs")).toHaveLength(1);
    expect(callsTo("cancel_job")).toHaveLength(0);
  });

  it("the mock start_update answers like the real command: one job id per class picked", async () => {
    installMockIpc();

    const two = await invoke<string[]>("start_update", {
      root: FIXTURE_ROOT_FALL,
      selections: [{ path: "Bio/a.pdf" }, { path: "Chem/b.pdf" }, { path: "Bio/c.pdf" }],
    });
    const one = await invoke<string[]>("start_update", {
      root: FIXTURE_ROOT_FALL,
      selections: [{ path: "Bio/a.pdf" }],
    });

    expect(two).toHaveLength(2);
    expect(new Set(two).size).toBe(2);
    expect(one).toHaveLength(1);
  });

  it("the mock answers cancel_job, cancel_all_jobs, sync_continue and sync_abort", async () => {
    installMockIpc();

    await expect(invoke("cancel_job", { jobId: "job-1" })).resolves.toBeNull();
    await expect(invoke("cancel_all_jobs")).resolves.toBeNull();
    await expect(invoke("sync_continue", { root: FIXTURE_ROOT_FALL })).resolves.toMatchObject({ ok: true });
    await expect(invoke("sync_abort", { root: FIXTURE_ROOT_FALL })).resolves.toMatchObject({ ok: true });
  });
});
