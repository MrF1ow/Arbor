import { act, renderHook, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { useStudyJobLauncher } from "~/hooks/use-study-job-launcher";
import { resetJobStoreForTests, useJobStore } from "~/stores/job-store";
import { FIXTURE_ROOT_FALL } from "~/test/fixtures/data";
import { clearTauriMocks } from "~/test/mock-ipc";
import { renderWithProviders } from "~/test/render";

type Mutate = (input: Record<string, unknown>) => Promise<string>;

describe("useStudyJobLauncher scope", () => {
  afterEach(() => {
    clearTauriMocks();
    resetJobStoreForTests();
  });

  function mount(
    mutateAsync: Mutate,
    over: { skill?: "flashcards" | "quiz"; course?: string | null } = {},
  ) {
    const { Wrapper } = renderWithProviders(<></>, { minimal: true });
    return renderHook(
      () =>
        useStudyJobLauncher(FIXTURE_ROOT_FALL, {
          skill: over.skill ?? "flashcards",
          course: over.course,
          mutateAsync,
          isPending: false,
          startedMessage: (id) => `started ${id}`,
          failedMessage: "failed",
        }),
      { wrapper: Wrapper },
    );
  }

  it("passes digests and fromText to the mutation when given", async () => {
    const mutateAsync = vi.fn<Mutate>().mockResolvedValue("job-1");
    const { result } = mount(mutateAsync);
    await waitFor(() => expect(result.current.viewerBlocked).toBe(false));
    await act(async () => {
      await result.current.launchStudyJob("cell-biology", false, {
        digests: ["cell-biology/digests/a.md"],
        fromText: "Osmosis",
      });
    });
    expect(mutateAsync).toHaveBeenCalledWith(
      expect.objectContaining({
        course: "cell-biology",
        force: false,
        digests: ["cell-biology/digests/a.md"],
        fromText: "Osmosis",
      }),
    );
  });

  it("sends no scope keys when launched with (course, force) as before", async () => {
    const mutateAsync = vi.fn<Mutate>().mockResolvedValue("job-1");
    const { result } = mount(mutateAsync);
    await waitFor(() => expect(result.current.viewerBlocked).toBe(false));
    await act(async () => {
      await result.current.launchStudyJob("cell-biology", true);
    });
    const input = mutateAsync.mock.calls[0]![0] as Record<string, unknown>;
    expect(input).not.toHaveProperty("digests");
    expect(input).not.toHaveProperty("fromText");
  });

  // C21 (council P4 r3, Opus probe zz-probe-launcher): the job is not in the store until the
  // start call answers, so two clicks inside the awaited auth check both used to start one.
  describe("two launches for the same class and skill before the first one's job is in the store", () => {
    it("start one job", async () => {
      const mutateAsync = vi.fn<Mutate>().mockResolvedValue("job-1");
      const { result } = mount(mutateAsync, { course: "cell-biology" });
      await waitFor(() => expect(result.current.viewerBlocked).toBe(false));
      await act(async () => {
        const launch = result.current.launchStudyJob;
        await Promise.all([launch("cell-biology", false), launch("cell-biology", false)]);
      });
      expect(mutateAsync).toHaveBeenCalledOnce();
    });

    it("do not hold back another class, and a launch after the first ended goes through", async () => {
      const mutateAsync = vi
        .fn<Mutate>()
        .mockRejectedValueOnce(new Error("start failed"))
        .mockResolvedValue("job-2");
      const { result } = mount(mutateAsync);
      await waitFor(() => expect(result.current.viewerBlocked).toBe(false));
      await act(async () => {
        const launch = result.current.launchStudyJob;
        await Promise.all([launch("cell-biology", false), launch("chem", false)]);
      });
      expect(mutateAsync.mock.calls.map(([input]) => input.course).sort()).toEqual([
        "cell-biology",
        "chem",
      ]);

      // The first one failed and the second one succeeded: both are over, so the guard is clear.
      await act(async () => {
        await result.current.launchStudyJob("cell-biology", false);
        await result.current.launchStudyJob("chem", false);
      });
      expect(mutateAsync).toHaveBeenCalledTimes(4);
    });
  });

  describe("a class's own live job for the same skill", () => {
    const own = (status: "queued" | "running", skill = "flashcards") =>
      act(() => {
        useJobStore.getState().start("job-own", {
          root: FIXTURE_ROOT_FALL,
          course: "cell-biology",
          skill,
          status,
        });
      });

    it("disables the button while that class's job for the skill runs or waits, and frees it when it ends", async () => {
      const mutateAsync = vi.fn<Mutate>().mockResolvedValue("job-1");
      const { result } = mount(mutateAsync, { course: "cell-biology" });
      await waitFor(() => expect(result.current.viewerBlocked).toBe(false));
      expect(result.current.jobDisabled).toBe(false);

      own("queued");
      expect(result.current.jobDisabled).toBe(true);
      act(() => {
        useJobStore.getState().start("job-own", { status: "running" });
      });
      expect(result.current.jobDisabled).toBe(true);

      await act(async () => {
        await result.current.launchStudyJob("cell-biology", false);
      });
      // A click that lands anyway queues nothing.
      expect(mutateAsync).not.toHaveBeenCalled();

      act(() => {
        useJobStore.getState().finish({
          job_id: "job-own",
          status: "succeeded",
          summary: null,
          operation: "generate",
          root: FIXTURE_ROOT_FALL,
        });
      });
      expect(result.current.jobDisabled).toBe(false);
      await act(async () => {
        await result.current.launchStudyJob("cell-biology", false);
      });
      expect(mutateAsync).toHaveBeenCalledOnce();
    });

    it("stays enabled for another class's job, another skill's job, and the class's own Update", async () => {
      const mutateAsync = vi.fn<Mutate>().mockResolvedValue("job-1");
      const { result } = mount(mutateAsync, { course: "cell-biology" });
      await waitFor(() => expect(result.current.viewerBlocked).toBe(false));
      act(() => {
        const store = useJobStore.getState();
        store.start("chem-fc", { root: FIXTURE_ROOT_FALL, course: "chem", skill: "flashcards" });
        store.start("bio-quiz", { root: FIXTURE_ROOT_FALL, course: "cell-biology", skill: "quiz" });
        store.start("bio-update", { isUpdate: true, root: FIXTURE_ROOT_FALL, course: "cell-biology" });
      });
      expect(result.current.jobDisabled).toBe(false);
      await act(async () => {
        await result.current.launchStudyJob("cell-biology", false);
      });
      expect(mutateAsync).toHaveBeenCalledOnce();
    });

    it("answers per class with busyFor, for a view that launches for any class", async () => {
      const mutateAsync = vi.fn<Mutate>().mockResolvedValue("job-1");
      const { result } = mount(mutateAsync);
      await waitFor(() => expect(result.current.viewerBlocked).toBe(false));
      own("running");
      expect(result.current.busyFor("cell-biology")).toBe(true);
      expect(result.current.busyFor("chem")).toBe(false);
      // No class given to the hook: the button's own flag only follows the mutation and the role.
      expect(result.current.jobDisabled).toBe(false);
    });
  });
});
