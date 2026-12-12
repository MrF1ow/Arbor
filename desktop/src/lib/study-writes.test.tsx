import { cleanup, renderHook, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { clearTauriMocks } from "~/test/mock-ipc";

import {
  createStudyWriteQueue,
  HELD_STUDY_WRITES_KEY,
  PENDING_STUDY_WRITES_KEY,
  type StudyWrite,
} from "~/domain/study-writes";
import {
  flushStudyWrites,
  holdStudyWritesForLecture,
  resetStudyWriteQueueForTests,
  useEnqueueStudyWrite,
  useStudyWriteStatus,
} from "~/lib/study-writes";
import { qk } from "~/lib/queries/keys";
import { useTodayAll } from "~/lib/queries/today";
import { FIXTURE_ROOT_FALL, FIXTURE_ROOT_SHARED } from "~/test/fixtures/data";
import { clearMockIpcLog, getMockIpcCalls } from "~/test/mock-handlers";
import { useStudyWritesStore } from "~/stores/study-writes-store";
import { renderWithProviders } from "~/test/render";
import { toast } from "sonner";

vi.mock("sonner", async (importOriginal) => {
  const actual = await importOriginal<typeof import("sonner")>();
  return {
    ...actual,
    toast: { ...actual.toast, error: vi.fn() },
  };
});

function StudyWriteProbe() {
  useStudyWriteStatus();
  return null;
}

/** Observes `study_today` for every library, as the always-mounted sidebar does. */
function TodayProbe() {
  useStudyWriteStatus();
  useTodayAll();
  return null;
}

const designTodayEmpty = {
  courses: [],
  weak_topics: [],
  quiz_accuracy: { this_week: { correct: 0, total: 0 }, last_week: { correct: 0, total: 0 } },
  next_exam: null,
};

describe("study writes", () => {
  afterEach(() => {
    vi.useRealTimers();
    clearTauriMocks();
    resetStudyWriteQueueForTests();
    window.localStorage.removeItem(PENDING_STUDY_WRITES_KEY);
  });

  it("enqueue returns immediately while IPC is pending", async () => {
    let resolveSend: (() => void) | undefined;
    const { Wrapper } = renderWithProviders(<StudyWriteProbe />, {
      minimal: true,
      fixtures: {
        study_progress: () =>
          new Promise<void>((resolve) => {
            resolveSend = resolve;
          }),
      },
    });
    const { result } = renderHook(() => useEnqueueStudyWrite(), { wrapper: Wrapper });
    result.current({
      key: "grade",
      root: "/mock/a",
      course: "cell-biology",
      args: { action: "grade", card_id: "c1" },
    });
    await waitFor(() => expect(useStudyWritesStore.getState().pending).toBe(1));
    resolveSend?.();
  });

  it("retries transient failures", async () => {
    let attempts = 0;
    vi.useFakeTimers();
    const { Wrapper } = renderWithProviders(<StudyWriteProbe />, {
      minimal: true,
      fixtures: {
        study_progress: () => {
          attempts += 1;
          if (attempts < 2) {
            throw new Error("worker server exited");
          }
          return {};
        },
      },
    });
    const { result } = renderHook(() => useEnqueueStudyWrite(), { wrapper: Wrapper });
    result.current({
      key: "grade",
      root: "/mock/a",
      course: "cell-biology",
      args: { action: "grade" },
    });
    await vi.advanceTimersByTimeAsync(1100);
    expect(attempts).toBeGreaterThanOrEqual(2);
    vi.useRealTimers();
  });

  it("persists and replays pending writes once with double mount", async () => {
    window.localStorage.setItem(
      PENDING_STUDY_WRITES_KEY,
      JSON.stringify([
        {
          key: "grade",
          writeId: "stored-1",
          root: "/mock/a",
          course: "cell-biology",
          args: { action: "grade" },
        },
      ]),
    );
    const calls: unknown[] = [];
    const ui = <StudyWriteProbe />;
    const first = renderWithProviders(ui, {
      minimal: true,
      fixtures: {
        study_progress: (args) => {
          calls.push(args);
          return {};
        },
      },
    });
    await waitFor(() => expect(calls.length).toBe(1), { timeout: 3000 });
    first.unmount();
    renderWithProviders(ui, {
      minimal: true,
      fixtures: {
        study_progress: (args) => {
          calls.push(args);
          return {};
        },
      },
    });
    await waitFor(() => expect(calls.length).toBe(1));
  });

  it("shows a toast when a write is dropped", async () => {
    vi.useFakeTimers();
    const { Wrapper } = renderWithProviders(<StudyWriteProbe />, {
      minimal: true,
      fixtures: {
        study_progress: () => {
          throw new Error("permanent failure");
        },
      },
    });
    const { result } = renderHook(() => useEnqueueStudyWrite(), { wrapper: Wrapper });
    result.current({
      key: "grade",
      root: "/mock/a",
      course: "cell-biology",
      args: { action: "grade" },
    });
    await vi.advanceTimersByTimeAsync(120_000);
    expect(toast.error).toHaveBeenCalledWith(`A grade couldn't be saved: permanent failure`);
    vi.useRealTimers();
  });

  it("a sent grade refreshes Today, the lecture badges, the class stats and the due count", async () => {
    const { Wrapper, queryClient } = renderWithProviders(<StudyWriteProbe />, {
      minimal: true,
      fixtures: { study_progress: () => ({}) },
    });
    const seed = (key: readonly unknown[]) => queryClient.setQueryData(key, { stale: false });
    const keys = {
      todayMine: qk.todayRoot("/mock/a"),
      todayOther: qk.todayRoot("/mock/b"),
      digestStats: qk.digestStats("/mock/a", "cell-biology"),
      courseStats: qk.courseStats("/mock/a", "cell-biology"),
      overview: qk.courseOverview("/mock/a", "cell-biology"),
      otherClass: qk.digestStats("/mock/a", "genetics"),
    };
    Object.values(keys).forEach(seed);

    const { result } = renderHook(() => useEnqueueStudyWrite(), { wrapper: Wrapper });
    result.current({
      key: "grade",
      root: "/mock/a",
      course: "cell-biology",
      args: { action: "grade", card_id: "c1" },
    });

    await waitFor(() => {
      expect(queryClient.getQueryState(keys.digestStats)?.isInvalidated).toBe(true);
    });
    // Today is coalesced: it is marked once the burst has been quiet for a moment.
    await waitFor(() => expect(queryClient.getQueryState(keys.todayMine)?.isInvalidated).toBe(true), {
      timeout: 4000,
    });
    // Only the library that was written to has its Today marked; the others are untouched.
    expect(queryClient.getQueryState(keys.todayOther)?.isInvalidated).toBe(false);
    expect(queryClient.getQueryState(keys.digestStats)?.isInvalidated).toBe(true);
    expect(queryClient.getQueryState(keys.courseStats)?.isInvalidated).toBe(true);
    expect(queryClient.getQueryState(keys.overview)?.isInvalidated).toBe(true);
    // A different class's badges are untouched.
    expect(queryClient.getQueryState(keys.otherClass)?.isInvalidated).toBe(false);
  });
  it("a burst of grades refetches study_today once, for the written library only", async () => {
    vi.useFakeTimers();
    const { Wrapper } = renderWithProviders(<TodayProbe />, {
      minimal: true,
      fixtures: { study_progress: () => ({}), study_today: () => designTodayEmpty },
    });
    const { result } = renderHook(() => useEnqueueStudyWrite(), { wrapper: Wrapper });
    await vi.advanceTimersByTimeAsync(100);
    const todayCalls = () =>
      getMockIpcCalls().filter((c) => c.cmd === "study_today").map((c) => (c.args as { root: string }).root);
    expect(todayCalls().sort()).toEqual([FIXTURE_ROOT_FALL, FIXTURE_ROOT_SHARED].sort());
    clearMockIpcLog();

    for (let i = 0; i < 5; i += 1) {
      result.current({
        key: "grade",
        root: FIXTURE_ROOT_FALL,
        course: "cell-biology",
        args: { action: "grade", card_id: `c${i}` },
      });
      await vi.advanceTimersByTimeAsync(300);
    }
    // Still inside the quiet window: nothing yet.
    expect(todayCalls()).toEqual([]);
    await vi.advanceTimersByTimeAsync(3000);
    expect(todayCalls()).toEqual([FIXTURE_ROOT_FALL]);
  });
});

describe("study writes of a lecture that is being replaced (C73)", () => {
  const ROOT = "/mock/a";
  const COURSE = "cell-biology";
  const LECTURE = "digests/2026-09-01.md";
  const OTHER_LECTURE = "digests/2026-09-08.md";

  afterEach(() => {
    vi.useRealTimers();
    cleanup();
    clearTauriMocks();
    resetStudyWriteQueueForTests();
    window.localStorage.removeItem(PENDING_STUDY_WRITES_KEY);
    window.localStorage.removeItem(HELD_STUDY_WRITES_KEY);
    vi.clearAllMocks();
  });

  type Sent = { id: string; digest: string; course: string };

  /**
   * Writes wait in the retry queue because the worker keeps failing; `heal()` lets them through.
   * A write whose id is in `refused` fails for good ("not found", not a transient error).
   */
  function setupFailingWorker() {
    const attempts: Sent[] = [];
    const landed: Sent[] = [];
    const refused = new Set<string>();
    let healthy = false;
    const fixtures = {
      study_progress: (args: unknown) => {
        const a = args as { id: string; digest: string; course: string };
        attempts.push({ id: a.id, digest: a.digest, course: a.course });
        if (refused.has(a.id) && !healthy) {
          throw new Error(`Card ${a.id} not found in deck`);
        }
        if (!healthy) {
          throw new Error("worker server exited");
        }
        landed.push({ id: a.id, digest: a.digest, course: a.course });
        return {};
      },
    };
    const { Wrapper } = renderWithProviders(<StudyWriteProbe />, { minimal: true, fixtures });
    const { result } = renderHook(() => useEnqueueStudyWrite(), { wrapper: Wrapper });
    const grade = (id: string, digest: string, course = COURSE) =>
      result.current({
        key: `${course}:${id}`,
        root: ROOT,
        course,
        args: { root: ROOT, course, action: "grade", id, result: "good", digest, heading: "" },
      });
    return { attempts, landed, refused, grade, fixtures, heal: () => (healthy = true) };
  }

  /** The app quits and starts again: the queue is built anew from what is in storage. */
  function restartApp(study_progress: (args: unknown) => unknown) {
    resetStudyWriteQueueForTests();
    cleanup();
    clearTauriMocks();
    renderWithProviders(<StudyWriteProbe />, { minimal: true, fixtures: { study_progress } });
  }

  function persistedKeys(storageKey: string): string[] {
    return (JSON.parse(window.localStorage.getItem(storageKey) ?? "[]") as { key: string }[]).map((w) => w.key);
  }

  it("holds the lecture's waiting writes, in either digest spelling, and keeps every other write", async () => {
    const { attempts, landed, grade, heal } = setupFailingWorker();
    grade("a1", LECTURE);
    await waitFor(() => expect(attempts).toHaveLength(1));
    grade("b1", OTHER_LECTURE);
    grade("a2", "cell-biology/digests/2026-09-01.md");
    grade("other-class", LECTURE, "genetics");
    grade("a3", LECTURE);
    expect(useStudyWritesStore.getState().pending).toBe(5);

    const held = await holdStudyWritesForLecture(ROOT, COURSE, LECTURE);
    expect(held.count).toBe(3);

    const attemptsAtHold = attempts.length;
    heal();
    await flushStudyWrites(5000);
    held.discard();
    // Only the writes of other lectures and of another class landed; none of the lecture's did.
    expect(landed.map((w) => w.id).sort()).toEqual(["b1", "other-class"]);
    expect(attempts.slice(attemptsAtHold).filter((w) => w.id.startsWith("a"))).toEqual([]);
    expect(useStudyWritesStore.getState().pending).toBe(0);
    expect(window.localStorage.getItem(PENDING_STUDY_WRITES_KEY)).toBe("[]");
  });

  it("takes a waiting write out of the persisted queue at once, even behind a failing write of another lecture", async () => {
    const { attempts, grade, refused, heal } = setupFailingWorker();
    refused.add("b1");
    // b1 is the head of the class lane and keeps failing; a1 waits behind it.
    grade("b1", OTHER_LECTURE);
    grade("a1", LECTURE);
    await waitFor(() => expect(attempts.length).toBeGreaterThanOrEqual(1));
    expect(persistedKeys(PENDING_STUDY_WRITES_KEY)).toEqual([`${COURSE}:b1`, `${COURSE}:a1`]);

    const held = await holdStudyWritesForLecture(ROOT, COURSE, LECTURE);

    expect(held.count).toBe(1);
    expect(persistedKeys(PENDING_STUDY_WRITES_KEY)).toEqual([`${COURSE}:b1`]);
    expect(persistedKeys(HELD_STUDY_WRITES_KEY)).toEqual([`${COURSE}:a1`]);
    held.discard();
    // Let b1 through, so its retries stop and do not reach the next test.
    heal();
    await flushStudyWrites(3000);
  });

  it("a quit after the lecture was reset sends none of its held writes at the next start", async () => {
    const { attempts, grade, refused } = setupFailingWorker();
    refused.add("b1");
    grade("b1", OTHER_LECTURE);
    grade("a1", LECTURE);
    await waitFor(() => expect(attempts.length).toBeGreaterThanOrEqual(1));
    const held = await holdStudyWritesForLecture(ROOT, COURSE, LECTURE);
    held.discard();
    expect(persistedKeys(HELD_STUDY_WRITES_KEY)).toEqual([]);

    const landedAfterRestart: string[] = [];
    restartApp((args) => {
      landedAfterRestart.push((args as { id: string }).id);
      return {};
    });
    await flushStudyWrites(3000);
    expect(landedAfterRestart).toContain("b1");
    expect(landedAfterRestart).not.toContain("a1");
  });

  it("a quit before the reset finished sends the held writes at the next start, once", async () => {
    const { attempts, grade, refused } = setupFailingWorker();
    refused.add("b1");
    grade("b1", OTHER_LECTURE);
    grade("a1", LECTURE);
    await waitFor(() => expect(attempts.length).toBeGreaterThanOrEqual(1));
    const held = await holdStudyWritesForLecture(ROOT, COURSE, LECTURE);
    expect(held.count).toBe(1);
    // The app quits here: neither release nor discard ran.

    const landedAfterRestart: string[] = [];
    restartApp((args) => {
      landedAfterRestart.push((args as { id: string }).id);
      return {};
    });
    await flushStudyWrites(3000);
    expect(landedAfterRestart.filter((id) => id === "a1")).toEqual(["a1"]);
    expect(landedAfterRestart).toContain("b1");
    expect(persistedKeys(HELD_STUDY_WRITES_KEY)).toEqual([]);
    expect(persistedKeys(PENDING_STUDY_WRITES_KEY)).toEqual([]);
  });

  it("puts the held writes back when the reset fails, in their order, and sends them", async () => {
    const { landed, grade, heal } = setupFailingWorker();
    grade("a1", LECTURE);
    grade("b1", OTHER_LECTURE);
    grade("a2", LECTURE);
    await waitFor(() => expect(useStudyWritesStore.getState().pending).toBe(3));
    const held = await holdStudyWritesForLecture(ROOT, COURSE, LECTURE);
    expect(held.count).toBe(2);
    expect(useStudyWritesStore.getState().pending).toBe(1);

    held.release();
    expect(useStudyWritesStore.getState().pending).toBe(3);
    expect(persistedKeys(HELD_STUDY_WRITES_KEY)).toEqual([]);
    heal();
    await flushStudyWrites(5000);
    expect(landed.map((w) => w.id).filter((id) => id.startsWith("a"))).toEqual(["a1", "a2"]);
    expect(landed.map((w) => w.id)).toContain("b1");
    expect(useStudyWritesStore.getState().pending).toBe(0);
  });

  it("lets go of a hold once: a second release or discard does nothing", async () => {
    const { landed, grade, heal } = setupFailingWorker();
    grade("a1", LECTURE);
    await waitFor(() => expect(useStudyWritesStore.getState().pending).toBe(1));
    const held = await holdStudyWritesForLecture(ROOT, COURSE, LECTURE);
    held.release();
    held.release();
    held.discard();
    heal();
    await flushStudyWrites(5000);
    expect(landed.map((w) => w.id)).toEqual(["a1"]);
  });

  it("holds only what was waiting: a grade of the rebuilt lecture made afterwards is sent", async () => {
    const { landed, grade, heal } = setupFailingWorker();
    grade("old", LECTURE);
    await waitFor(() => expect(useStudyWritesStore.getState().pending).toBe(1));
    const held = await holdStudyWritesForLecture(ROOT, COURSE, LECTURE);
    held.discard();
    heal();
    grade("new", LECTURE);
    await flushStudyWrites(5000);
    expect(landed.map((w) => w.id)).toEqual(["new"]);
  });

  it("holds a grade of the lecture made while the hold is open, and lets it go with the rest (C148)", async () => {
    const { landed, grade, heal } = setupFailingWorker();
    grade("old", LECTURE);
    await waitFor(() => expect(useStudyWritesStore.getState().pending).toBe(1));
    const held = await holdStudyWritesForLecture(ROOT, COURSE, LECTURE);

    // The deck of the lecture being replaced is still on screen: the user grades a card of it, and
    // of another lecture, while replace_lecture runs.
    grade("during", LECTURE);
    grade("elsewhere", OTHER_LECTURE);

    expect(persistedKeys(HELD_STUDY_WRITES_KEY)).toEqual([`${COURSE}:old`, `${COURSE}:during`]);
    expect(persistedKeys(PENDING_STUDY_WRITES_KEY)).toEqual([`${COURSE}:elsewhere`]);
    heal();
    await flushStudyWrites(5000);
    held.discard();
    expect(landed.map((w) => w.id)).toEqual(["elsewhere"]);
    expect(window.localStorage.getItem(HELD_STUDY_WRITES_KEY)).toBe("[]");
  });

  it("puts a grade made while the hold was open back with the held writes, in the order made, when the reset fails (C148)", async () => {
    const { landed, grade, heal } = setupFailingWorker();
    grade("old", LECTURE);
    await waitFor(() => expect(useStudyWritesStore.getState().pending).toBe(1));
    const held = await holdStudyWritesForLecture(ROOT, COURSE, LECTURE);
    grade("during", LECTURE);

    held.release();
    heal();
    await flushStudyWrites(5000);

    expect(landed.map((w) => w.id)).toEqual(["old", "during"]);
    expect(window.localStorage.getItem(HELD_STUDY_WRITES_KEY)).toBe("[]");
  });

  it("holds a waiting write whose digest is the bare file name, which the worker reads as digests/<name> (C150)", async () => {
    const { attempts, landed, grade, heal } = setupFailingWorker();
    grade("bare", "2026-09-01.md");
    await waitFor(() => expect(attempts).toHaveLength(1));
    grade("full", LECTURE);
    grade("prefixed", "cell-biology/digests/2026-09-01.md");
    grade("other-bare", "2026-09-08.md");

    const held = await holdStudyWritesForLecture(ROOT, COURSE, LECTURE);

    expect(held.count).toBe(3);
    heal();
    await flushStudyWrites(5000);
    held.discard();
    expect(landed.map((w) => w.id)).toEqual(["other-bare"]);
  });

  it("waits for a write already on its way to land, however long it takes, and does not count it as held", async () => {
    vi.useFakeTimers();
    const events: string[] = [];
    let release: () => void = () => {};
    const landing = new Promise<void>((resolve) => {
      release = resolve;
    });
    const { Wrapper } = renderWithProviders(<StudyWriteProbe />, {
      minimal: true,
      fixtures: {
        study_progress: async (args) => {
          const id = (args as { id: string }).id;
          events.push(`start ${id}`);
          await landing;
          events.push(`landed ${id}`);
          return {};
        },
      },
    });
    const { result } = renderHook(() => useEnqueueStudyWrite(), { wrapper: Wrapper });
    result.current({
      key: "a1",
      root: ROOT,
      course: COURSE,
      args: { root: ROOT, course: COURSE, action: "grade", id: "a1", result: "good", digest: LECTURE, heading: "" },
    });
    await vi.advanceTimersByTimeAsync(100);
    expect(events).toEqual(["start a1"]);

    const holding = holdStudyWritesForLecture(ROOT, COURSE, LECTURE).then((held) => {
      events.push(`hold returned (${held.count})`);
      return held;
    });
    // Longer than the 2 s the queue used to be given to settle: the write is still on its way.
    await vi.advanceTimersByTimeAsync(2500);
    expect(events).toEqual(["start a1"]);
    release();
    const held = await holding;
    expect(events).toEqual(["start a1", "landed a1", "hold returned (0)"]);
    held.discard();
  });

  it("holds a write that was on its way and failed, does not try it again, and says nothing of a dropped grade", async () => {
    vi.useFakeTimers();
    const attempts: string[] = [];
    const landed: string[] = [];
    let healthy = false;
    let failTheFirst: (error: Error) => void = () => {};
    const { Wrapper } = renderWithProviders(<StudyWriteProbe />, {
      minimal: true,
      fixtures: {
        study_progress: (args) => {
          const id = (args as { id: string }).id;
          attempts.push(id);
          if (healthy) {
            landed.push(id);
            return {};
          }
          return new Promise((_resolve, reject) => {
            failTheFirst = reject;
          });
        },
      },
    });
    const { result } = renderHook(() => useEnqueueStudyWrite(), { wrapper: Wrapper });
    result.current({
      key: "a1",
      root: ROOT,
      course: COURSE,
      args: { root: ROOT, course: COURSE, action: "grade", id: "a1", result: "good", digest: LECTURE, heading: "" },
    });
    await vi.advanceTimersByTimeAsync(100);
    expect(attempts).toEqual(["a1"]);

    const holding = holdStudyWritesForLecture(ROOT, COURSE, LECTURE);
    // A non-transient failure: five tries in the queue's own time, then a dropped grade and a toast.
    failTheFirst(new Error("Card a1 not found in deck"));
    const held = await holding;
    expect(held.count).toBe(1);
    await vi.advanceTimersByTimeAsync(120_000);
    expect(attempts).toEqual(["a1"]);
    expect(toast.error).not.toHaveBeenCalled();

    healthy = true;
    held.release();
    await vi.advanceTimersByTimeAsync(100);
    expect(landed).toEqual(["a1"]);
  });

  it("a write that was on its way and landed is not held, so a failed reset does not send it twice", async () => {
    vi.useFakeTimers();
    const attempts: string[] = [];
    const landed: string[] = [];
    let landTheFirst: () => void = () => {};
    const { Wrapper } = renderWithProviders(<StudyWriteProbe />, {
      minimal: true,
      fixtures: {
        study_progress: (args) => {
          const id = (args as { id: string }).id;
          attempts.push(id);
          if (id === "a1") {
            return new Promise<void>((resolve) => {
              landTheFirst = () => {
                landed.push(id);
                resolve();
              };
            });
          }
          landed.push(id);
          return {};
        },
      },
    });
    const { result } = renderHook(() => useEnqueueStudyWrite(), { wrapper: Wrapper });
    const grade = (id: string) =>
      result.current({
        key: id,
        root: ROOT,
        course: COURSE,
        args: { root: ROOT, course: COURSE, action: "grade", id, result: "good", digest: LECTURE, heading: "" },
      });
    grade("a1");
    grade("a2");
    await vi.advanceTimersByTimeAsync(100);
    expect(attempts).toEqual(["a1"]);

    const holding = holdStudyWritesForLecture(ROOT, COURSE, LECTURE);
    landTheFirst();
    const held = await holding;
    expect(held.count).toBe(1);
    // The reset is refused: only the write that was waiting is sent now.
    held.release();
    await vi.advanceTimersByTimeAsync(100);
    expect(landed).toEqual(["a1", "a2"]);
    expect(attempts).toEqual(["a1", "a2"]);
  });

  it("does not wait on a write of another lecture that is on its way", async () => {
    vi.useFakeTimers();
    const events: string[] = [];
    const { Wrapper } = renderWithProviders(<StudyWriteProbe />, {
      minimal: true,
      fixtures: {
        study_progress: async () => {
          events.push("start other");
          await new Promise(() => {});
          return {};
        },
      },
    });
    const { result } = renderHook(() => useEnqueueStudyWrite(), { wrapper: Wrapper });
    result.current({
      key: "b1",
      root: ROOT,
      course: COURSE,
      args: { root: ROOT, course: COURSE, action: "grade", id: "b1", result: "good", digest: OTHER_LECTURE, heading: "" },
    });
    await vi.advanceTimersByTimeAsync(100);
    expect(events).toEqual(["start other"]);
    const held = await holdStudyWritesForLecture(ROOT, COURSE, LECTURE);
    expect(held.count).toBe(0);
  });

  it("matches a class folder named digests: its writes are held too", async () => {
    const { attempts, landed, grade, heal } = setupFailingWorker();
    grade("d1", "digests/digests/2026-09-01.md", "digests");
    await waitFor(() => expect(attempts).toHaveLength(1));
    grade("d2", "digests/digests/2026-09-01.md", "digests");
    grade("d3", "digests/digests/2026-09-08.md", "digests");

    const held = await holdStudyWritesForLecture(ROOT, "digests", LECTURE);
    expect(held.count).toBe(3 - 1);
    heal();
    await flushStudyWrites(5000);
    held.discard();
    expect(landed.map((w) => w.id)).toEqual(["d3"]);
  });

  it("holds nothing when no write waits", async () => {
    renderWithProviders(<StudyWriteProbe />, { minimal: true });
    const held = await holdStudyWritesForLecture(ROOT, COURSE, "digests/x.md");
    expect(held.count).toBe(0);
    held.release();
    held.discard();
  });
});

describe("a hold of a lecture that storage could not record", () => {
  afterEach(() => {
    vi.useRealTimers();
  });

  const writeOf = (id: string): StudyWrite => ({
    key: id,
    writeId: id,
    root: "/r",
    course: "c",
    args: { digest: "digests/a.md", id },
  });
  const ofLecture = (w: StudyWrite) => (w.args as { digest?: string }).digest === "digests/a.md";

  /** A queue whose worker is down at first, over a storage that refuses the writes of the keys in `failing`. */
  function setup() {
    const store = new Map<string, string>();
    const failing = new Set<string>();
    const sent: string[] = [];
    const worker = { down: true };
    const queue = createStudyWriteQueue({
      send: async (w) => {
        if (worker.down) {
          throw new Error("timed out");
        }
        sent.push(w.writeId);
      },
      storage: {
        getItem: (key) => store.get(key) ?? null,
        setItem: (key, value) => {
          if (failing.has(key)) {
            throw new DOMException("The quota has been exceeded.", "QuotaExceededError");
          }
          store.set(key, value);
        },
      },
      onStatus: () => {},
      delays: [10, 10, 10],
    });
    return { store, failing, sent, worker, queue };
  }

  it("a second hold of the same lecture keeps the writes the first hold lets go, C158", async () => {
    vi.useFakeTimers();
    const { sent, worker, queue } = setup();
    queue.enqueue(writeOf("w1"));
    await vi.advanceTimersByTimeAsync(5);
    const first = queue.hold(ofLecture);
    const second = queue.hold(ofLecture);
    // A grade while both resets are open: it joins the first hold.
    queue.enqueue(writeOf("w2"));
    // The first Replace is refused (the library is busy with the second): its writes go back.
    worker.down = false;
    first.release();
    await vi.advanceTimersByTimeAsync(100);
    expect(sent).toEqual([]);
    expect(second.writes().map((w) => w.writeId)).toEqual(["w1", "w2"]);
  });

  it("leaves no hold open when the held copy cannot be stored, so a later write of the lecture is sent, C156", async () => {
    vi.useFakeTimers();
    const { store, failing, sent, worker, queue } = setup();
    queue.enqueue(writeOf("w1"));
    await vi.advanceTimersByTimeAsync(5);
    failing.add(HELD_STUDY_WRITES_KEY);
    expect(() => queue.hold(ofLecture)).toThrow(/quota/i);
    failing.clear();
    // The queue is as it was: w1 still waits for the worker, and nothing was taken out of storage.
    expect(queue.pending()).toBe(1);
    expect(JSON.parse(store.get(PENDING_STUDY_WRITES_KEY) ?? "[]").map((w: StudyWrite) => w.writeId)).toEqual(["w1"]);
    // Replace was refused and the user keeps grading: with no hold registered, the grade is queued and sent.
    worker.down = false;
    queue.enqueue(writeOf("w2"));
    await vi.advanceTimersByTimeAsync(100);
    expect(sent).toEqual(["w1", "w2"]);
    expect(queue.pending()).toBe(0);
  });

  it("leaves no hold open and the queue as it was when the queue copy cannot be stored, C156", async () => {
    vi.useFakeTimers();
    const { store, failing, sent, worker, queue } = setup();
    queue.enqueue(writeOf("w1"));
    await vi.advanceTimersByTimeAsync(5);
    failing.add(PENDING_STUDY_WRITES_KEY);
    expect(() => queue.hold(ofLecture)).toThrow(/quota/i);
    failing.clear();
    // The held copy was written before the queue's, and is emptied again: a restart does not resend a hold nobody has.
    expect(JSON.parse(store.get(HELD_STUDY_WRITES_KEY) ?? "[]")).toEqual([]);
    expect(queue.pending()).toBe(1);
    worker.down = false;
    queue.enqueue(writeOf("w2"));
    await vi.advanceTimersByTimeAsync(100);
    expect(sent).toEqual(["w1", "w2"]);
  });
});
