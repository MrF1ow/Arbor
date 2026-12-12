import { cleanup, renderHook } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { clearTauriMocks } from "~/test/mock-ipc";
import { HELD_STUDY_WRITES_KEY, PENDING_STUDY_WRITES_KEY } from "~/domain/study-writes";
import {
  resetStudyWriteQueueForTests,
  useEnqueueStudyWrite,
  useStudyWriteStatus,
} from "~/lib/study-writes";
import { replaceLectureSafely } from "~/lib/queries/library";
import { createAppQueryClient } from "~/lib/query-client";
import { renderWithProviders } from "~/test/render";

vi.mock("sonner", async (importOriginal) => {
  const actual = await importOriginal<typeof import("sonner")>();
  return { ...actual, toast: { ...actual.toast, error: vi.fn(), success: vi.fn(), info: vi.fn() } };
});

function Probe() { useStudyWriteStatus(); return null; }
const ROOT = "/mock/a"; const COURSE = "cell-biology"; const LECTURE = "digests/2026-09-01.md";

describe("a Replace when storage refuses a write", () => {
  afterEach(() => {
    vi.useRealTimers(); cleanup(); clearTauriMocks(); resetStudyWriteQueueForTests();
    window.localStorage.removeItem(PENDING_STUDY_WRITES_KEY); window.localStorage.removeItem(HELD_STUDY_WRITES_KEY);
    vi.restoreAllMocks();
  });

  it("lets the hold go when storage refuses the landed update, so a later grade of the lecture is sent, C159", async () => {
    vi.useFakeTimers();
    const landedIds: string[] = [];
    let release: () => void = () => {};
    const landing = new Promise<void>((r) => { release = r; });
    let first = true;
    const { Wrapper } = renderWithProviders(<Probe />, { minimal: true, fixtures: {
      study_progress: async (args: unknown) => {
        const id = (args as { id: string }).id;
        if (first) { first = false; await landing; }
        landedIds.push(id); return {};
      } } });
    const { result } = renderHook(() => useEnqueueStudyWrite(), { wrapper: Wrapper });
    const grade = (id: string) => result.current({ key: id, root: ROOT, course: COURSE,
      args: { root: ROOT, course: COURSE, action: "grade", id, result: "good", digest: LECTURE, heading: "" } });
    grade("a1");
    await vi.advanceTimersByTimeAsync(100);
    // storage works for the hold itself (1st held write), then fails on the 'landed' update
    let heldWrites = 0;
    const real = window.localStorage.setItem.bind(window.localStorage);
    vi.spyOn(window.localStorage, "setItem").mockImplementation((k: string, v: string) => {
      if (k === HELD_STUDY_WRITES_KEY) { heldWrites += 1; if (heldWrites === 2) throw new DOMException("quota", "QuotaExceededError"); }
      return real(k, v);
    });
    const holding = replaceLectureSafely(createAppQueryClient(), ROOT, COURSE, LECTURE);
    const outcome = holding.then(() => "returned", (e) => `threw ${String(e)}`);
    release();
    await vi.advanceTimersByTimeAsync(100);
    expect(await outcome).toMatch(/^threw QuotaExceededError/);
    // user keeps grading the lecture (Replace never started / was refused)
    grade("a2");
    await vi.advanceTimersByTimeAsync(5000);
    expect(landedIds).toContain("a2");
  });

  it("reports a done reset and marks its views stale when storage refuses the discard write, C160", async () => {
    vi.useFakeTimers();
    const { Wrapper } = renderWithProviders(<Probe />, { minimal: true, fixtures: {
      study_progress: () => { throw new Error("worker server exited"); },
      replace_lecture: () => ({ digest_file: LECTURE, removed: { cards: 1, questions: 0, nodes: 0, progress: 0 } }),
    } });
    const { result } = renderHook(() => useEnqueueStudyWrite(), { wrapper: Wrapper });
    result.current({ key: "a1", root: ROOT, course: COURSE,
      args: { root: ROOT, course: COURSE, action: "grade", id: "a1", result: "good", digest: LECTURE, heading: "" } });
    await vi.advanceTimersByTimeAsync(100);
    const client = createAppQueryClient();
    const inv = vi.spyOn(client, "invalidateQueries");
    const real = window.localStorage.setItem.bind(window.localStorage);
    let heldWrites = 0;
    vi.spyOn(window.localStorage, "setItem").mockImplementation((k: string, v: string) => {
      if (k === HELD_STUDY_WRITES_KEY) { heldWrites += 1; if (heldWrites >= 2) throw new DOMException("quota", "QuotaExceededError"); }
      return real(k, v);
    });
    const r = replaceLectureSafely(client, ROOT, COURSE, LECTURE).then(() => "ok", (e) => `threw ${String(e)}`);
    await vi.advanceTimersByTimeAsync(100);
    expect(`${await r} | invalidations: ${inv.mock.calls.length} | refused: ${heldWrites >= 2}`).toBe("ok | invalidations: 8 | refused: true");
  });
});
