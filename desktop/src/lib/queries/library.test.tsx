import { QueryClientProvider } from "@tanstack/react-query";
import { renderHook, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { clearTauriMocks } from "~/test/mock-ipc";

import { HELD_STUDY_WRITES_KEY, PENDING_STUDY_WRITES_KEY } from "~/domain/study-writes";
import { getSuppressWatchUntilForTests, resetSuppressWatchForTests } from "~/lib/events";
import { createAppQueryClient } from "~/lib/query-client";
import { qk } from "~/lib/queries/keys";
import {
  lecturesOfSource,
  REPLACE_NOT_RESET_MESSAGE,
  replaceLectureSafely,
  useImportSourcesMutation,
} from "~/lib/queries/library";
import { flushStudyWrites, resetStudyWriteQueueForTests, useEnqueueStudyWrite } from "~/lib/study-writes";
import { resetJobStoreForTests } from "~/stores/job-store";
import { useStudyWritesStore } from "~/stores/study-writes-store";
import { useUpdatePlanStore } from "~/stores/update-plan-store";
import { FIXTURE_ROOT_FALL } from "~/test/fixtures/data";
import { clearMockIpcLog, getMockIpcCalls, getMockIpcLog } from "~/test/mock-handlers";
import { installMockIpc } from "~/test/mock-ipc";
import { renderWithProviders } from "~/test/render";
import { toast } from "sonner";

vi.mock("sonner", async (importOriginal) => {
  const actual = await importOriginal<typeof import("sonner")>();
  return {
    ...actual,
    toast: { ...actual.toast, error: vi.fn(), success: vi.fn(), info: vi.fn(), warning: vi.fn() },
  };
});

/** `list_digests` as Rust answers it: a lecture's course-prefixed path, and the source it was made from. */
function digestRow(digest: string, source: string | null, title = "Cell Respiration") {
  return { title, date: "2026-09-01", path: `cell-biology/${digest}`, unit: null, source_path: source };
}

describe("library mutations", () => {
  afterEach(() => {
    clearTauriMocks();
    vi.clearAllMocks();
    useUpdatePlanStore.setState({ pending: null, open: false });
    resetJobStoreForTests();
  });

  it("useImportSourcesMutation plans update after import", async () => {
    clearMockIpcLog();
    const pending = [
      {
        path: "/tmp/lecture.pdf",
        course: "cell-biology",
        source_type: "pdf",
        page_count: 10,
        suggested_ranges: [[1, 10]] as [number, number][],
        alignment_status: "clean_append" as const,
        previously_digested: false,
      },
    ];
    installMockIpc({
      import_sources: () => ["/mock/knowledge/fall-2026/cell-biology/lecture.pdf"],
      plan_update: () => ({ pending }),
      get_knowledge_settings: () => ({
        delete_sources_after_digest: false,
        auto_update: false,
        watch_enabled: true,
        auto_generate: { flashcards: false, quiz: false },
        sync_after_commit: false,
      }),
    });
    const client = createAppQueryClient();
    const wrapper = ({ children }: { children: React.ReactNode }) => (
      <QueryClientProvider client={client}>{children}</QueryClientProvider>
    );
    const { result } = renderHook(() => useImportSourcesMutation(), { wrapper });
    await result.current.mutateAsync({
      root: FIXTURE_ROOT_FALL,
      course: "cell-biology",
      paths: ["/tmp/lecture.pdf"],
    });
    await waitFor(() => expect(getMockIpcLog()).toContain("plan_update"));
    expect(useUpdatePlanStore.getState().open).toBe(true);
    expect(useUpdatePlanStore.getState().pending).toEqual(pending);
  });

  it("useImportSourcesMutation sends the choices, then resets each replaced lecture before it plans the update", async () => {
    clearMockIpcLog();
    installMockIpc({
      import_sources: () => ["lecture.pdf"],
      list_digests: () => [digestRow("digests/2026-09-01.md", "cell-biology/lecture.pdf")],
      plan_update: () => ({ pending: [] }),
      get_knowledge_settings: () => ({
        delete_sources_after_digest: false,
        auto_update: false,
        watch_enabled: true,
        auto_generate: { flashcards: false, quiz: false },
        sync_after_commit: false,
      }),
    });
    const client = createAppQueryClient();
    const wrapper = ({ children }: { children: React.ReactNode }) => (
      <QueryClientProvider client={client}>{children}</QueryClientProvider>
    );
    const { result } = renderHook(() => useImportSourcesMutation(), { wrapper });
    await result.current.mutateAsync({
      root: FIXTURE_ROOT_FALL,
      course: "cell-biology",
      paths: ["/tmp/lecture.pdf", "/tmp/other.pdf"],
      choices: { "/tmp/lecture.pdf": "replace", "/tmp/other.pdf": "keep_both" },
      replaces: [{ digest: "digests/2026-09-01.md", title: "Cell Respiration", name: "lecture.pdf" }],
    });
    await waitFor(() => expect(getMockIpcLog()).toContain("plan_update"));
    const calls = getMockIpcCalls();
    expect(calls.find((c) => c.cmd === "import_sources")?.args).toEqual({
      root: FIXTURE_ROOT_FALL,
      course: "cell-biology",
      paths: ["/tmp/lecture.pdf", "/tmp/other.pdf"],
      choices: { "/tmp/lecture.pdf": "replace", "/tmp/other.pdf": "keep_both" },
    });
    expect(calls.find((c) => c.cmd === "replace_lecture")?.args).toEqual({
      root: FIXTURE_ROOT_FALL,
      course: "cell-biology",
      digest: "digests/2026-09-01.md",
    });
    const log = getMockIpcLog();
    expect(log.indexOf("import_sources")).toBeLessThan(log.indexOf("replace_lecture"));
    expect(log.indexOf("replace_lecture")).toBeLessThan(log.indexOf("plan_update"));
  });

  /** The import mutation with a stored-name list as `import_sources` returns it, and the lectures to reset. */
  async function importReplacing(
    stored: string[],
    replaces: { digest: string; title: string; name: string }[],
    choices: Record<string, "replace" | "skip"> = { "/tmp/lecture.pdf": "replace", "/tmp/other.pdf": "replace" },
    paths: string[] = ["/tmp/lecture.pdf", "/tmp/other.pdf"],
    // What `list_digests` answers at import time; by default nothing was renamed since the check:
    // each lecture is still made from the file named for it.
    listed: () => unknown = () => replaces.map((r) => digestRow(r.digest, `cell-biology/${r.name}`, r.title)),
  ) {
    clearMockIpcLog();
    installMockIpc({
      import_sources: () => stored,
      list_digests: listed,
      plan_update: () => ({ pending: [] }),
      get_knowledge_settings: () => ({
        delete_sources_after_digest: false,
        auto_update: false,
        watch_enabled: true,
        auto_generate: { flashcards: false, quiz: false },
        sync_after_commit: false,
      }),
    });
    const client = createAppQueryClient();
    const wrapper = ({ children }: { children: React.ReactNode }) => (
      <QueryClientProvider client={client}>{children}</QueryClientProvider>
    );
    const { result } = renderHook(() => useImportSourcesMutation(), { wrapper });
    await result.current.mutateAsync({
      root: FIXTURE_ROOT_FALL,
      course: "cell-biology",
      paths,
      choices,
      replaces,
    });
    await waitFor(() => expect(getMockIpcLog()).toContain("plan_update"));
    return getMockIpcCalls()
      .filter((c) => c.cmd === "replace_lecture")
      .map((c) => (c.args as { digest: string }).digest);
  }

  it("useImportSourcesMutation resets a lecture once, however many entries name it", async () => {
    const reset = await importReplacing(
      ["lecture.pdf"],
      [
        { digest: "digests/2026-09-01.md", title: "Cell Respiration", name: "lecture.pdf" },
        { digest: "digests/2026-09-01.md", title: "Cell Respiration", name: "lecture.pdf" },
      ],
    );
    expect(reset).toEqual(["digests/2026-09-01.md"]);
  });

  it("useImportSourcesMutation resets only the lectures whose file the import stored, matching names without case", async () => {
    // Rust answers with the stored file's own spelling, which the picked name matches without case.
    const reset = await importReplacing(
      ["Lecture.PDF", "other-2.pdf"],
      [
        { digest: "digests/2026-09-01.md", title: "Cell Respiration", name: "lecture.pdf" },
        { digest: "digests/2026-09-08.md", title: "Membranes", name: "other.pdf" },
      ],
      undefined,
      undefined,
      () => [
        digestRow("digests/2026-09-01.md", "cell-biology/Lecture.PDF"),
        digestRow("digests/2026-09-08.md", "cell-biology/other.pdf", "Membranes"),
      ],
    );
    expect(reset).toEqual(["digests/2026-09-01.md"]);
  });

  it("useImportSourcesMutation does not reset a lecture whose file name a picked file with no choice also carries: the class's own file imported in place", async () => {
    clearMockIpcLog();
    installMockIpc({
      // Rust's plan_import gives the in-place file the name first, so the file that was to replace
      // it is stored as notes-2.pdf; the list has notes.pdf all the same.
      import_sources: () => ["notes.pdf", "notes-2.pdf"],
      plan_update: () => ({ pending: [] }),
      get_knowledge_settings: () => ({
        delete_sources_after_digest: false,
        auto_update: false,
        watch_enabled: true,
        auto_generate: { flashcards: false, quiz: false },
        sync_after_commit: false,
      }),
    });
    const client = createAppQueryClient();
    const wrapper = ({ children }: { children: React.ReactNode }) => (
      <QueryClientProvider client={client}>{children}</QueryClientProvider>
    );
    const { result } = renderHook(() => useImportSourcesMutation(), { wrapper });
    await result.current.mutateAsync({
      root: FIXTURE_ROOT_FALL,
      course: "cell-biology",
      paths: [`${FIXTURE_ROOT_FALL}/cell-biology/Notes.pdf`, "/home/me/Downloads/notes.pdf"],
      choices: { "/home/me/Downloads/notes.pdf": "replace" },
      replaces: [{ digest: "digests/2026-09-01.md", title: "Cell Respiration", name: "notes.pdf" }],
    });
    await waitFor(() => expect(getMockIpcLog()).toContain("plan_update"));
    expect(getMockIpcLog()).not.toContain("replace_lecture");
  });

  it("useImportSourcesMutation still resets when the other file of the name was given a choice, even Skip", async () => {
    const reset = await importReplacing(
      ["lecture.pdf"],
      [{ digest: "digests/2026-09-01.md", title: "Cell Respiration", name: "lecture.pdf" }],
      { "/tmp/lecture.pdf": "replace", "/other/lecture.pdf": "skip" },
      ["/tmp/lecture.pdf", "/other/lecture.pdf"],
    );
    expect(reset).toEqual(["digests/2026-09-01.md"]);
  });

  const NOT_CONFIRMED =
    "lecture.pdf was imported, but Cell Respiration wasn't reset because Arbor couldn't confirm it's that lecture's file. Review the update to rebuild it.";

  it("useImportSourcesMutation does not reset a lecture whose source is no longer the replaced file, though import_sources lists that name, C147", async () => {
    // A sync pulled a rename between the check and the import: no clash is left, so Rust copied the
    // picked file in as a new file under its own name and listed it all the same.
    const reset = await importReplacing(
      ["lecture.pdf"],
      [{ digest: "digests/2026-09-01.md", title: "Cell Respiration", name: "lecture.pdf" }],
      { "/tmp/lecture.pdf": "replace" },
      ["/tmp/lecture.pdf"],
      () => [digestRow("digests/2026-09-01.md", "cell-biology/Cell Respiration.pdf")],
    );
    expect(reset).toEqual([]);
    expect(toast.error).toHaveBeenCalledTimes(1);
    expect(toast.error).toHaveBeenCalledWith(NOT_CONFIRMED);
  });

  it("useImportSourcesMutation does not reset a lecture that list_digests no longer lists, C147", async () => {
    const reset = await importReplacing(
      ["lecture.pdf"],
      [{ digest: "digests/2026-09-01.md", title: "Cell Respiration", name: "lecture.pdf" }],
      { "/tmp/lecture.pdf": "replace" },
      ["/tmp/lecture.pdf"],
      () => [digestRow("digests/2026-09-08.md", "cell-biology/lecture.pdf")],
    );
    expect(reset).toEqual([]);
    expect(toast.error).toHaveBeenCalledWith(NOT_CONFIRMED);
  });

  it("useImportSourcesMutation does not reset a lecture whose source is the picked name in another case than the file Rust stored over, C154", async () => {
    // Asked: the picked /tmp/lecture.pdf clashed with Lecture.pdf, lecture L1 (digests/2026-09-01.md).
    // By import time a sync brought cell-biology/lecture.pdf (lecture L2). Rust's find_clash prefers
    // the exact spelling, so the Replace overwrote cell-biology/lecture.pdf, L2's source, and listed
    // "lecture.pdf". L1's source, Lecture.pdf, was not written over: L1 must not be reset.
    const reset = await importReplacing(
      ["lecture.pdf"],
      [{ digest: "digests/2026-09-01.md", title: "Cell Respiration", name: "lecture.pdf" }],
      { "/tmp/lecture.pdf": "replace" },
      ["/tmp/lecture.pdf"],
      () => [
        digestRow("digests/2026-09-01.md", "cell-biology/Lecture.pdf", "Cell Respiration"),
        digestRow("digests/2026-09-08.md", "cell-biology/lecture.pdf", "Glycolysis"),
      ],
    );
    expect(reset).toEqual([]);
    expect(toast.error).toHaveBeenCalledWith(NOT_CONFIRMED);
  });

  it("useImportSourcesMutation does not reset a lecture made from two sources, and does not say its source changed, C155", async () => {
    // arbor-course.json records for digests/2026-09-01.md: slides.pdf first, then lecture.pdf.
    // list_digests (record_for_digest) reports the first record's source only, so the replaced
    // file can't be confirmed as this lecture's: nothing is reset, and the toast says so plainly.
    const reset = await importReplacing(
      ["lecture.pdf"],
      [{ digest: "digests/2026-09-01.md", title: "Cell Respiration", name: "lecture.pdf" }],
      { "/tmp/lecture.pdf": "replace" },
      ["/tmp/lecture.pdf"],
      () => [digestRow("digests/2026-09-01.md", "cell-biology/slides.pdf", "Cell Respiration")],
    );
    expect(reset).toEqual([]);
    expect(toast.error).toHaveBeenCalledTimes(1);
    expect(toast.error).toHaveBeenCalledWith(NOT_CONFIRMED);
    expect(JSON.stringify(vi.mocked(toast.error).mock.calls)).not.toMatch(/any more|source isn/);
  });

  it("useImportSourcesMutation resets nothing when it can't confirm the lecture's source, and says why (C147)", async () => {
    const reset = await importReplacing(
      ["lecture.pdf"],
      [{ digest: "digests/2026-09-01.md", title: "Cell Respiration", name: "lecture.pdf" }],
      { "/tmp/lecture.pdf": "replace" },
      ["/tmp/lecture.pdf"],
      () => {
        throw "The library is busy. Try again in a moment.";
      },
    );
    expect(reset).toEqual([]);
    expect(toast.error).toHaveBeenCalledWith(REPLACE_NOT_RESET_MESSAGE, {
      description: "The library is busy. Try again in a moment.",
    });
  });

  it("useImportSourcesMutation confirms the source of the lecture against the spelling import_sources answers, C147 and C154", async () => {
    // The picked name is lecture.pdf; Rust answers with the stored file's own spelling.
    const reset = await importReplacing(
      ["Lecture.PDF"],
      [{ digest: "digests/2026-09-01.md", title: "Cell Respiration", name: "lecture.pdf" }],
      { "/tmp/lecture.pdf": "replace" },
      ["/tmp/lecture.pdf"],
      () => [digestRow("digests/2026-09-01.md", "cell-biology/Lecture.PDF")],
    );
    expect(reset).toEqual(["digests/2026-09-01.md"]);
    expect(getMockIpcCalls().find((c) => c.cmd === "list_digests")?.args).toEqual({
      root: FIXTURE_ROOT_FALL,
      course: "cell-biology",
    });
    expect(toast.error).not.toHaveBeenCalled();
  });

  it("resets a lecture whose source name holds a backslash, as Rust answers it, C157", async () => {
    // Linux/macOS: a source file literally named "week1\\intro.pdf". Rust's dest_file_name answers
    // the bare name; the lecture's source is cell-biology/week1\\intro.pdf.
    const reset = await importReplacing(
      ["week1\\intro.pdf"],
      [{ digest: "digests/2026-09-01.md", title: "Cell Respiration", name: "week1\\intro.pdf" }],
      { "/tmp/week1\\intro.pdf": "replace" },
      ["/tmp/week1\\intro.pdf"],
      () => [digestRow("digests/2026-09-01.md", "cell-biology/week1\\intro.pdf")],
    );
    expect(reset).toEqual(["digests/2026-09-01.md"]);
  });

  it("useImportSourcesMutation without choices sends none and resets nothing", async () => {
    clearMockIpcLog();
    installMockIpc({
      import_sources: () => ["lecture.pdf"],
      plan_update: () => ({ pending: [] }),
      get_knowledge_settings: () => ({
        delete_sources_after_digest: false,
        auto_update: false,
        watch_enabled: true,
        auto_generate: { flashcards: false, quiz: false },
        sync_after_commit: false,
      }),
    });
    const client = createAppQueryClient();
    const wrapper = ({ children }: { children: React.ReactNode }) => (
      <QueryClientProvider client={client}>{children}</QueryClientProvider>
    );
    const { result } = renderHook(() => useImportSourcesMutation(), { wrapper });
    await result.current.mutateAsync({ root: FIXTURE_ROOT_FALL, course: "cell-biology", paths: ["/tmp/lecture.pdf"] });
    expect(getMockIpcCalls().find((c) => c.cmd === "import_sources")?.args).not.toHaveProperty("choices");
    expect(getMockIpcLog()).not.toContain("replace_lecture");
  });
});

describe("replaceLectureSafely", () => {
  afterEach(() => {
    clearTauriMocks();
    resetStudyWriteQueueForTests();
    resetSuppressWatchForTests();
    window.localStorage.removeItem(PENDING_STUDY_WRITES_KEY);
    window.localStorage.removeItem(HELD_STUDY_WRITES_KEY);
  });

  it("holds the lecture's waiting study writes, holds the watcher off, resets the lecture and marks its views stale", async () => {
    const calls: string[] = [];
    let healthy = false;
    let waitingWriteSent = false;
    let watchHeldWhenReset = 0;
    const { Wrapper, queryClient } = renderWithProviders(<div />, {
      minimal: true,
      fixtures: {
        study_progress: (args) => {
          if (!healthy) {
            throw new Error("worker server exited");
          }
          if ((args as { id: string }).id === "waiting") {
            waitingWriteSent = true;
          }
          return {};
        },
        replace_lecture: (args) => {
          calls.push("replace_lecture");
          watchHeldWhenReset = getSuppressWatchUntilForTests();
          return { digest_file: (args as { digest: string }).digest, removed: { cards: 2, questions: 1, nodes: 0, progress: 1 } };
        },
      },
    });
    const { result } = renderHook(() => useEnqueueStudyWrite(), { wrapper: Wrapper });
    result.current({
      key: "waiting",
      root: FIXTURE_ROOT_FALL,
      course: "cell-biology",
      args: { root: FIXTURE_ROOT_FALL, course: "cell-biology", action: "grade", id: "waiting", result: "good", digest: "digests/2026-09-01.md", heading: "" },
    });
    await waitFor(() => expect(useStudyWritesStore.getState().pending).toBe(1));
    queryClient.setQueryData(qk.readingState(FIXTURE_ROOT_FALL), { stale: false });
    queryClient.setQueryData(qk.courseStats(FIXTURE_ROOT_FALL, "cell-biology"), { stale: false });

    const outcome = await replaceLectureSafely(queryClient, FIXTURE_ROOT_FALL, "cell-biology", "digests/2026-09-01.md");

    expect(outcome).toEqual({
      digest_file: "digests/2026-09-01.md",
      removed: { cards: 2, questions: 1, nodes: 0, progress: 1 },
    });
    expect(calls).toEqual(["replace_lecture"]);
    expect(watchHeldWhenReset).toBeGreaterThan(Date.now());
    expect(queryClient.getQueryState(qk.readingState(FIXTURE_ROOT_FALL))?.isInvalidated).toBe(true);
    expect(queryClient.getQueryState(qk.courseStats(FIXTURE_ROOT_FALL, "cell-biology"))?.isInvalidated).toBe(true);
    // The write that waited for the lecture never reaches the worker, now or when it comes back.
    healthy = true;
    await flushStudyWrites(3000);
    expect(waitingWriteSent).toBe(false);
    expect(window.localStorage.getItem(HELD_STUDY_WRITES_KEY)).toBe("[]");
  });

  it("puts the held study writes back when replace_lecture is refused, so the grade still lands", async () => {
    const landed: string[] = [];
    let healthy = false;
    const { Wrapper, queryClient } = renderWithProviders(<div />, {
      minimal: true,
      fixtures: {
        study_progress: (args) => {
          if (!healthy) {
            throw new Error("worker server exited");
          }
          landed.push((args as { id: string }).id);
          return {};
        },
        replace_lecture: () => {
          throw "A job is running in this library. Replace the lecture when it finishes.";
        },
      },
    });
    const { result } = renderHook(() => useEnqueueStudyWrite(), { wrapper: Wrapper });
    result.current({
      key: "a1",
      root: FIXTURE_ROOT_FALL,
      course: "cell-biology",
      args: { root: FIXTURE_ROOT_FALL, course: "cell-biology", action: "grade", id: "a1", result: "good", digest: "digests/2026-09-01.md", heading: "" },
    });
    await waitFor(() => expect(useStudyWritesStore.getState().pending).toBe(1));

    await expect(
      replaceLectureSafely(queryClient, FIXTURE_ROOT_FALL, "cell-biology", "digests/2026-09-01.md"),
    ).rejects.toThrow("A job is running in this library. Replace the lecture when it finishes.");

    // The lecture was not reset, so its grade must still reach it once the worker is back.
    expect(useStudyWritesStore.getState().pending).toBe(1);
    healthy = true;
    await flushStudyWrites(3000);
    expect(landed).toEqual(["a1"]);
    expect(window.localStorage.getItem(HELD_STUDY_WRITES_KEY)).toBe("[]");
  });

  it("a grade of the lecture made while replace_lecture runs is dropped with the rest, and never lands on the reset lecture (C148)", async () => {
    const order: string[] = [];
    let resetDone = false;
    let finishReset: (() => void) | undefined;
    const { Wrapper, queryClient } = renderWithProviders(<div />, {
      minimal: true,
      fixtures: {
        study_progress: (args) => {
          const id = (args as { id: string }).id;
          // The worker is busy with the Replace: a grade fails transiently, and is tried again.
          if (!resetDone) {
            order.push(`study_progress(${id}) failed`);
            throw new Error("worker server exited");
          }
          order.push(`study_progress(${id}) landed`);
          return {};
        },
        replace_lecture: (args) =>
          new Promise((resolve) => {
            order.push("replace_lecture started");
            finishReset = () => {
              resetDone = true;
              order.push("replace_lecture done");
              resolve({
                digest_file: (args as { digest: string }).digest,
                removed: { cards: 2, questions: 1, nodes: 0, progress: 1 },
              });
            };
          }),
      },
    });
    const { result } = renderHook(() => useEnqueueStudyWrite(), { wrapper: Wrapper });
    const replacing = replaceLectureSafely(queryClient, FIXTURE_ROOT_FALL, "cell-biology", "digests/2026-09-01.md");
    await waitFor(() => expect(order).toContain("replace_lecture started"));
    // The deck of the lecture is still on screen: the user grades a card of it while the reset runs.
    result.current({
      key: "during",
      root: FIXTURE_ROOT_FALL,
      course: "cell-biology",
      args: { root: FIXTURE_ROOT_FALL, course: "cell-biology", action: "grade", id: "during", result: "good", digest: "digests/2026-09-01.md", heading: "" },
    });
    finishReset?.();
    await replacing;
    await flushStudyWrites(3000);
    expect(order).toEqual(["replace_lecture started", "replace_lecture done"]);
    expect(window.localStorage.getItem(PENDING_STUDY_WRITES_KEY)).toBe("[]");
    expect(window.localStorage.getItem(HELD_STUDY_WRITES_KEY)).toBe("[]");
  });

  it("rejects with the command's refusal and leaves the views alone", async () => {
    const { queryClient } = renderWithProviders(<div />, {
      minimal: true,
      fixtures: {
        replace_lecture: () => {
          throw "A job is running in this library. Replace the lecture when it finishes.";
        },
      },
    });
    queryClient.setQueryData(qk.readingState(FIXTURE_ROOT_FALL), { stale: false });
    await expect(
      replaceLectureSafely(queryClient, FIXTURE_ROOT_FALL, "cell-biology", "digests/2026-09-01.md"),
    ).rejects.toThrow("A job is running in this library. Replace the lecture when it finishes.");
    expect(queryClient.getQueryState(qk.readingState(FIXTURE_ROOT_FALL))?.isInvalidated).toBe(false);
  });
});


describe("lecturesOfSource", () => {
  afterEach(() => {
    clearTauriMocks();
  });

  it("lecturesOfSource names a source's lecture by its class-relative digest key and title", async () => {
    installMockIpc({
      list_digests: () => [
        digestRow("digests/2026-09-01.md", "cell-biology/week3/notes.pdf", "Cell Respiration"),
        digestRow("digests/2026-09-08.md", "cell-biology/other.pdf", "Membranes"),
        digestRow("digests/2026-09-15.md", null, "Orphan"),
      ],
    });
    expect(await lecturesOfSource(FIXTURE_ROOT_FALL, "cell-biology", "cell-biology/week3/notes.pdf")).toEqual([
      { digest: "digests/2026-09-01.md", title: "Cell Respiration" },
    ]);
  });

  it("lecturesOfSource lists every lecture an old split source made", async () => {
    installMockIpc({
      list_digests: () => [
        digestRow("digests/2026-09-01.md", "cell-biology/notes.pdf", "Part one"),
        digestRow("digests/2026-09-08.md", "cell-biology/notes.pdf", "Part two"),
      ],
    });
    const lectures = await lecturesOfSource(FIXTURE_ROOT_FALL, "cell-biology", "cell-biology/notes.pdf");
    expect(lectures.map((lecture) => lecture.title)).toEqual(["Part one", "Part two"]);
  });

  it("lecturesOfSource finds nothing for a source no lecture names", async () => {
    installMockIpc({ list_digests: () => [digestRow("digests/2026-09-01.md", "cell-biology/other.pdf")] });
    expect(await lecturesOfSource(FIXTURE_ROOT_FALL, "cell-biology", "cell-biology/notes.pdf")).toEqual([]);
  });
});
