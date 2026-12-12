import { cleanup, renderHook, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { UpdateReviewDialog } from "~/components/app/update-review-dialog";
import { HELD_STUDY_WRITES_KEY, PENDING_STUDY_WRITES_KEY } from "~/domain/study-writes";
import type { PendingSource, Settings } from "~/domain/types";
import { getSuppressWatchUntilForTests, resetSuppressWatchForTests } from "~/lib/events";
import { qk } from "~/lib/queries/keys";
import { flushStudyWrites, resetStudyWriteQueueForTests, useEnqueueStudyWrite } from "~/lib/study-writes";
import { fixtureSettings, FIXTURE_ROOT_FALL } from "~/test/fixtures/data";
import { clearMockIpcLog, getMockIpcCalls, getMockIpcLog } from "~/test/mock-handlers";
import { clearTauriMocks, installMockIpc } from "~/test/mock-ipc";
import { renderWithProviders } from "~/test/render";
import { resetJobStoreForTests, useJobStore } from "~/stores/job-store";
import { useStudyWritesStore } from "~/stores/study-writes-store";
import { useUpdatePlanStore } from "~/stores/update-plan-store";
import { toast } from "sonner";

vi.mock("sonner", async (importOriginal) => {
  const actual = await importOriginal<typeof import("sonner")>();
  return {
    ...actual,
    toast: {
      ...actual.toast,
      error: vi.fn(),
      success: vi.fn(),
      info: vi.fn(),
      warning: vi.fn(),
      message: vi.fn(),
    },
  };
});

function manyPending(count: number): PendingSource[] {
  return Array.from({ length: count }, (_, i) => ({
    path: `/mock/knowledge/fall-2026/cell-biology/sources/file-${i}.pdf`,
    course: "cell-biology",
    source_type: "pdf",
    page_count: 10,
    suggested_ranges: [],
    alignment_status: "clean_append" as const,
    previously_digested: false,
  }));
}

describe("update review dialog with many files", () => {
  beforeEach(() => {
    installMockIpc();
    useUpdatePlanStore.setState({ pending: manyPending(50), open: true, trigger: "manual" });
  });

  afterEach(() => {
    cleanup();
    clearTauriMocks();
    useUpdatePlanStore.setState({ pending: null, open: false, trigger: "manual" });
  });

  it("scrolls the file list and keeps Cancel and Confirm in the footer", async () => {
    renderWithProviders(<UpdateReviewDialog />, { minimal: true });
    const dialog = await screen.findByRole("dialog");
    await waitFor(() => {
      expect(screen.getAllByRole("textbox")).toHaveLength(50);
    });

    const table = dialog.querySelector("table");
    expect(table).not.toBeNull();
    const scroller = table!.closest("div.overflow-y-auto");
    expect(scroller).not.toBeNull();
    expect(dialog.contains(scroller)).toBe(true);
    expect(scroller!.classList.contains("min-h-0")).toBe(true);

    const cancel = screen.getByRole("button", { name: "Cancel" });
    const confirm = screen.getByRole("button", { name: "Confirm" });
    expect(scroller!.contains(cancel)).toBe(false);
    expect(scroller!.contains(confirm)).toBe(false);
    expect(dialog.className).toContain("max-h-dialog-tall");
  });
});


const COURSE = "cell-biology";
const DIGEST = "digests/2026-09-01.md";
const ORDINARY_PATH = `${COURSE}/ordinary.pdf`;
const DIFFERENT_PATH = `${COURSE}/different.pdf`;
const UNFINISHED_PATH = `${COURSE}/unfinished.pdf`;

/** A plan item as the worker sends it: its path from the library root, with the five new fields. */
function item(path: string, over: Partial<PendingSource> = {}): PendingSource {
  return {
    path,
    course: COURSE,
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

const ordinary = () => item(ORDINARY_PATH);
const different = (over: Partial<PendingSource> = {}) =>
  item(DIFFERENT_PATH, { content_status: "different", ...over });
const unfinished = (over: Partial<PendingSource> = {}) =>
  item(UNFINISHED_PATH, { replace_pending: true, ...over });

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

type Fixtures = NonNullable<Parameters<typeof renderWithProviders>[1]>["fixtures"];

/** The lecture the different.pdf row's source made, as `list_digests` answers. */
const LECTURE_ROW = {
  title: "Cell Respiration",
  date: "2026-09-01",
  path: `${COURSE}/${DIGEST}`,
  unit: null,
  source_path: DIFFERENT_PATH,
};

function openReview(pending: PendingSource[], fixtures: Fixtures = {}, seedSettings?: Settings) {
  useUpdatePlanStore.setState({ pending, open: true, trigger: "manual" });
  clearMockIpcLog();
  return renderWithProviders(<UpdateReviewDialog />, {
    minimal: true,
    seedSettings,
    fixtures: {
      check_auth: () => ({ authenticated: true, reason: "", docs_url: "" }),
      list_digests: () => [LECTURE_ROW],
      ...fixtures,
      ...(seedSettings ? { get_settings: () => seedSettings } : {}),
    },
  });
}

function rowOf(fileName: string) {
  const row = screen.getByText(fileName).closest("tr");
  if (!row) {
    throw new Error(`no row for ${fileName}`);
  }
  return within(row);
}

function planCalls() {
  return getMockIpcLog().filter((cmd) => cmd === "plan_update");
}

function startCall() {
  return getMockIpcCalls().find((c) => c.cmd === "start_update")?.args as
    | { selections: { path: string; ranges: [number, number][] | null }[] }
    | undefined;
}

describe("update review rows", () => {
  beforeEach(() => {
    resetJobStoreForTests();
    resetSuppressWatchForTests();
    useUpdatePlanStore.setState({ pending: null, open: false, trigger: "manual" });
  });

  afterEach(() => {
    cleanup();
    clearTauriMocks();
    resetStudyWriteQueueForTests();
    window.localStorage.removeItem(PENDING_STUDY_WRITES_KEY);
    window.localStorage.removeItem(HELD_STUDY_WRITES_KEY);
    useUpdatePlanStore.setState({ pending: null, open: false, trigger: "manual" });
    vi.clearAllMocks();
  });

  describe("what a row shows", () => {
    it("a pending item with content_status different and no rebuild flag shows Looks like a different file with New lecture and Replace and no page range field", async () => {
      openReview([different()]);
      const row = rowOf("different.pdf");
      expect(await row.findByText("Looks like a different file")).toBeInTheDocument();
      expect(row.getByRole("button", { name: "New lecture" })).toBeEnabled();
      expect(row.getByRole("button", { name: "Replace" })).toBeEnabled();
      expect(row.queryByRole("button", { name: "Update" })).toBeNull();
      expect(screen.queryAllByRole("textbox")).toHaveLength(0);
    });

    it("Replace on a different file row is disabled with the more than one lecture hint when lecture_count is over 1", async () => {
      openReview([different({ lecture_count: 2 })]);
      const row = rowOf("different.pdf");
      expect(await row.findByRole("button", { name: "Replace" })).toBeDisabled();
      expect(
        row.getByText("This file has more than one lecture. Delete the extra lecture's file first"),
      ).toBeInTheDocument();
      expect(row.getByRole("button", { name: "New lecture" })).toBeEnabled();
    });

    it("Replace on a different file row is disabled with the digest gone hint when lecture_count is 0", async () => {
      openReview([different({ lecture_count: 0 })]);
      const row = rowOf("different.pdf");
      expect(await row.findByRole("button", { name: "Replace" })).toBeDisabled();
      expect(
        row.getByText("Its lecture's digest file is gone. New lecture digests this file again."),
      ).toBeInTheDocument();
      expect(row.getByRole("button", { name: "New lecture" })).toBeEnabled();
    });

    it("Replace on a different file row is enabled when lecture_count is 1", async () => {
      openReview([different({ lecture_count: 1 })]);
      expect(await rowOf("different.pdf").findByRole("button", { name: "Replace" })).toBeEnabled();
    });

    it("an item with replace_pending shows Replace not finished with Replace and Keep progress and no page range field", async () => {
      openReview([unfinished()]);
      const row = rowOf("unfinished.pdf");
      expect(await row.findByText("Replace not finished")).toBeInTheDocument();
      expect(row.getByRole("button", { name: "Replace" })).toBeEnabled();
      expect(row.getByRole("button", { name: "Keep progress" })).toBeEnabled();
      expect(row.queryByRole("button", { name: "New lecture" })).toBeNull();
      expect(screen.queryAllByRole("textbox")).toHaveLength(0);
    });

    it("an item with replace_pending shows Replace not finished whatever its content check says", async () => {
      openReview([unfinished({ content_status: "different" })]);
      const row = rowOf("unfinished.pdf");
      expect(await row.findByText("Replace not finished")).toBeInTheDocument();
      expect(row.queryByText("Looks like a different file")).toBeNull();
    });

    it("Replace on a Replace not finished row is disabled with the Keep progress hint when lecture_count is 0", async () => {
      openReview([unfinished({ lecture_count: 0 })]);
      const row = rowOf("unfinished.pdf");
      expect(await row.findByRole("button", { name: "Replace" })).toBeDisabled();
      expect(
        row.getByText("Its lecture's digest file is gone. Keep progress rebuilds it."),
      ).toBeInTheDocument();
      expect(row.getByRole("button", { name: "Keep progress" })).toBeEnabled();
    });

    it("a different file flagged for a rebuild is an ordinary update row with a page range field", async () => {
      openReview([different({ rebuild: true })]);
      const row = rowOf("different.pdf");
      expect(await row.findByRole("textbox")).toHaveValue("1-10");
      expect(row.queryByText("Looks like a different file")).toBeNull();
    });

    it("an item from an older remote worker with none of the new fields is an ordinary update row", async () => {
      const old: PendingSource = {
        path: ORDINARY_PATH,
        course: COURSE,
        source_type: "pdf",
        page_count: 4,
        suggested_ranges: [],
        alignment_status: "clean_append",
        previously_digested: false,
      };
      openReview([old]);
      expect(await rowOf("ordinary.pdf").findByRole("textbox")).toBeInTheDocument();
    });

    it("the changed file note says what a blank selection does", async () => {
      openReview([item(ORDINARY_PATH, { suggested_ranges: [] })]);
      expect(
        await screen.findByText(
          "No pages need digesting. Leave blank to mark this file as up to date and drop the notes for any page it no longer has, or set ranges to digest pages anyway.",
        ),
      ).toBeInTheDocument();
    });
  });

  describe("Confirm", () => {
    it("Confirm sends the ordinary rows and never a different file or a Replace not finished row", async () => {
      const user = userEvent.setup();
      openReview([ordinary(), different(), unfinished()]);
      await user.click(await screen.findByRole("button", { name: "Confirm" }));
      await waitFor(() => expect(getMockIpcLog()).toContain("start_update"));
      expect(startCall()?.selections).toEqual([{ path: ORDINARY_PATH, ranges: [[1, 10]] }]);
    });

    it("Confirm is disabled when only different and Replace not finished rows are pending", async () => {
      openReview([different(), unfinished()]);
      await rowOf("different.pdf").findByText("Looks like a different file");
      expect(screen.getByRole("button", { name: "Confirm" })).toBeDisabled();
    });

    it("Confirm stays enabled and sends no file selection when a class owes a synthesis or a commit", async () => {
      const user = userEvent.setup();
      openReview([different(), unfinished()], {
        plan_update: () => ({ pending: [different(), unfinished()], synthesis_pending: [COURSE] }),
      });
      await waitFor(() => expect(screen.getByRole("button", { name: "Confirm" })).toBeEnabled());
      await user.click(screen.getByRole("button", { name: "Confirm" }));
      await waitFor(() => expect(getMockIpcLog()).toContain("start_update"));
      expect(startCall()?.selections).toEqual([]);
    });

    it("Confirm stays disabled when the plan lists no class that owes work and only held rows are pending", async () => {
      openReview([different()], {
        plan_update: () => ({ pending: [different()], synthesis_pending: [] }),
      });
      await waitFor(() => expect(getMockIpcLog()).toContain("plan_update"));
      expect(screen.getByRole("button", { name: "Confirm" })).toBeDisabled();
    });

    it("with an SSH worker a different file and a Replace not finished row are ordinary update rows that Confirm sends", async () => {
      const user = userEvent.setup();
      openReview([different(), unfinished()], {}, SSH_SETTINGS);
      expect(await screen.findAllByRole("textbox")).toHaveLength(2);
      expect(screen.queryByText("Looks like a different file")).toBeNull();
      expect(screen.queryByText("Replace not finished")).toBeNull();
      await user.click(screen.getByRole("button", { name: "Confirm" }));
      await waitFor(() => expect(getMockIpcLog()).toContain("start_update"));
      expect(startCall()?.selections).toEqual([
        { path: DIFFERENT_PATH, ranges: [[1, 10]] },
        { path: UNFINISHED_PATH, ranges: [[1, 10]] },
      ]);
    });
  });

  describe("New lecture and Keep progress", () => {
    it("New lecture calls split_source with the file path and shows no toast", async () => {
      const user = userEvent.setup();
      openReview([different()], {
        plan_update: () => ({ pending: [item(`${COURSE}/different-2.pdf`, { content_status: null })] }),
      });
      await user.click(await rowOf("different.pdf").findByRole("button", { name: "New lecture" }));
      await waitFor(() => expect(getMockIpcLog()).toContain("split_source"));
      const call = getMockIpcCalls().find((c) => c.cmd === "split_source");
      expect(call?.args).toEqual({ root: FIXTURE_ROOT_FALL, course: COURSE, path: DIFFERENT_PATH });
      await waitFor(() => expect(screen.getByText("different-2.pdf")).toBeInTheDocument());
      for (const kind of ["error", "success", "info", "warning", "message"] as const) {
        expect(toast[kind]).not.toHaveBeenCalled();
      }
    });

    it("New lecture plans again so the review shows the moved file as an ordinary row", async () => {
      const user = userEvent.setup();
      openReview([different()], {
        plan_update: () => ({ pending: [item(`${COURSE}/different-2.pdf`, { content_status: null })] }),
      });
      await user.click(await rowOf("different.pdf").findByRole("button", { name: "New lecture" }));
      const row = await waitFor(() => rowOf("different-2.pdf"));
      expect(await row.findByRole("textbox")).toBeInTheDocument();
      expect(screen.queryByText("different.pdf")).toBeNull();
    });

    it("the review closes when planning again after New lecture leaves nothing pending", async () => {
      const user = userEvent.setup();
      openReview([different()], { plan_update: () => ({ pending: [] }) });
      await user.click(await rowOf("different.pdf").findByRole("button", { name: "New lecture" }));
      await waitFor(() => expect(useUpdatePlanStore.getState().open).toBe(false));
      expect(useJobStore.getState().lines).not.toContain("Update cancelled before processing.");
    });

    it("a refused New lecture shows the refusal as a toast and keeps the row", async () => {
      const user = userEvent.setup();
      openReview([different()], {
        split_source: () => {
          throw "A job is running in this library. Try again when it finishes.";
        },
      });
      await user.click(await rowOf("different.pdf").findByRole("button", { name: "New lecture" }));
      await waitFor(() =>
        expect(toast.error).toHaveBeenCalledWith("A job is running in this library. Try again when it finishes."),
      );
      expect(rowOf("different.pdf").getByRole("button", { name: "New lecture" })).toBeEnabled();
      // Only the check made when the review opened: the refusal planned nothing again.
      expect(planCalls()).toHaveLength(1);
    });

    it("Keep progress calls keep_progress and plans again so the row is an ordinary one", async () => {
      const user = userEvent.setup();
      openReview([unfinished()], {
        plan_update: () => ({ pending: [item(UNFINISHED_PATH, { rebuild: true })] }),
      });
      await user.click(await rowOf("unfinished.pdf").findByRole("button", { name: "Keep progress" }));
      await waitFor(() => expect(getMockIpcLog()).toContain("keep_progress"));
      const call = getMockIpcCalls().find((c) => c.cmd === "keep_progress");
      expect(call?.args).toEqual({ root: FIXTURE_ROOT_FALL, course: COURSE, path: UNFINISHED_PATH });
      expect(await rowOf("unfinished.pdf").findByRole("textbox")).toHaveValue("1-10");
      expect(toast.error).not.toHaveBeenCalled();
    });

    it("a refused Keep progress shows the refusal as a toast", async () => {
      const user = userEvent.setup();
      openReview([unfinished()], {
        keep_progress: () => {
          throw "Couldn't update the library's flags. Try again.";
        },
      });
      await user.click(await rowOf("unfinished.pdf").findByRole("button", { name: "Keep progress" }));
      await waitFor(() => expect(toast.error).toHaveBeenCalledWith("Couldn't update the library's flags. Try again."));
    });

    it("a range typed on an ordinary row survives New lecture on another row and a new row gets its suggestion", async () => {
      const user = userEvent.setup();
      openReview([ordinary(), different()], {
        plan_update: () => ({
          pending: [ordinary(), item(`${COURSE}/different-2.pdf`, { content_status: null })],
        }),
      });
      const field = await rowOf("ordinary.pdf").findByRole("textbox");
      await user.clear(field);
      await user.type(field, "3-4");
      await user.click(rowOf("different.pdf").getByRole("button", { name: "New lecture" }));
      await waitFor(() => expect(screen.getByText("different-2.pdf")).toBeInTheDocument());
      expect(rowOf("ordinary.pdf").getByRole("textbox")).toHaveValue("3-4");
      expect(rowOf("different-2.pdf").getByRole("textbox")).toHaveValue("1-10");
    });

    it("a range typed on an ordinary row is what Confirm sends after Keep progress on another row", async () => {
      const user = userEvent.setup();
      openReview([ordinary(), unfinished()], {
        plan_update: () => ({ pending: [ordinary(), item(UNFINISHED_PATH, { rebuild: true })] }),
      });
      const field = await rowOf("ordinary.pdf").findByRole("textbox");
      await user.clear(field);
      await user.type(field, "2-3");
      await user.click(rowOf("unfinished.pdf").getByRole("button", { name: "Keep progress" }));
      await waitFor(() => expect(rowOf("unfinished.pdf").getByRole("textbox")).toBeInTheDocument());
      expect(rowOf("ordinary.pdf").getByRole("textbox")).toHaveValue("2-3");
      await user.click(screen.getByRole("button", { name: "Confirm" }));
      await waitFor(() => expect(getMockIpcLog()).toContain("start_update"));
      expect(startCall()?.selections).toEqual([
        { path: ORDINARY_PATH, ranges: [[2, 3]] },
        { path: UNFINISHED_PATH, ranges: [[1, 10]] },
      ]);
    });

    it("a range typed on an ordinary row is dropped when that row leaves the plan and does not come back with a later review", async () => {
      const user = userEvent.setup();
      openReview([ordinary(), different()], {
        plan_update: () => ({ pending: [item(`${COURSE}/different-2.pdf`, { content_status: null })] }),
      });
      const field = await rowOf("ordinary.pdf").findByRole("textbox");
      await user.clear(field);
      await user.type(field, "3-4");
      await user.click(rowOf("different.pdf").getByRole("button", { name: "New lecture" }));
      await waitFor(() => expect(screen.getByText("different-2.pdf")).toBeInTheDocument());
      expect(screen.queryByText("ordinary.pdf")).toBeNull();
      // A review opened afresh with that file in it starts from the suggestion.
      useUpdatePlanStore.getState().setPendingPlan([ordinary()], true, "manual");
      const row = await waitFor(() => rowOf("ordinary.pdf"));
      expect(await row.findByRole("textbox")).toHaveValue("1-10");
    });
  });

  describe("a plan that reached the review while a row was acted on, C172 C174", () => {
    it("a range typed in a plan that arrived while New lecture was out survives its re-plan, and the trigger stays", async () => {
      const user = userEvent.setup();
      let release!: () => void;
      const gate = new Promise<void>((resolve) => (release = resolve));
      openReview([ordinary(), different()], {
        split_source: async () => {
          await gate;
          return { from: DIFFERENT_PATH, to: `${COURSE}/different-2.pdf` };
        },
        plan_update: () => ({
          pending: [ordinary(), item(`${COURSE}/different-2.pdf`, { content_status: null })],
        }),
      });
      await user.click(await rowOf("different.pdf").findByRole("button", { name: "New lecture" }));
      await waitFor(() => expect(getMockIpcLog()).toContain("split_source"));
      useUpdatePlanStore
        .getState()
        .setPendingPlan([ordinary(), different(), item(`${COURSE}/other.pdf`)], true, "watch");
      await waitFor(() => expect(screen.getByText("other.pdf")).toBeInTheDocument());
      const field = rowOf("ordinary.pdf").getByRole("textbox");
      await user.clear(field);
      await user.type(field, "5-6");
      release();
      await waitFor(() => expect(screen.getByText("different-2.pdf")).toBeInTheDocument());
      expect(rowOf("ordinary.pdf").getByRole("textbox")).toHaveValue("5-6");
      expect(useUpdatePlanStore.getState().trigger).toBe("watch");
    });

    it("Enter in a range field starts no update while New lecture is out", async () => {
      const user = userEvent.setup();
      let release!: () => void;
      const gate = new Promise<void>((resolve) => (release = resolve));
      openReview([ordinary(), different()], {
        split_source: async () => {
          await gate;
          return { from: DIFFERENT_PATH, to: `${COURSE}/different-2.pdf` };
        },
      });
      await user.click(await rowOf("different.pdf").findByRole("button", { name: "New lecture" }));
      await waitFor(() => expect(getMockIpcLog()).toContain("split_source"));
      expect(screen.getByRole("button", { name: "Confirm" })).toBeDisabled();
      await user.click(rowOf("ordinary.pdf").getByRole("textbox"));
      await user.keyboard("{Enter}");
      await new Promise((r) => setTimeout(r, 100));
      expect(getMockIpcLog()).not.toContain("start_update");
      release();
    });
  });

  describe("a review the user closed while a row was acted on, C169", () => {
    /** Lets a re-plan that should not happen, if the review makes one, reach the mock and the store. */
    const settle = () => new Promise((resolve) => setTimeout(resolve, 60));

    it("Cancel while New lecture is out keeps the review closed when the file has moved and still refreshes the library", async () => {
      const user = userEvent.setup();
      let release!: () => void;
      const gate = new Promise<void>((resolve) => (release = resolve));
      const { queryClient } = openReview([different()], {
        split_source: async () => {
          await gate;
          return { from: DIFFERENT_PATH, to: `${COURSE}/different-2.pdf` };
        },
        plan_update: () => ({ pending: [item(`${COURSE}/different-2.pdf`, { content_status: null })] }),
      });
      await user.click(await rowOf("different.pdf").findByRole("button", { name: "New lecture" }));
      await waitFor(() => expect(getMockIpcLog()).toContain("split_source"));
      await user.click(screen.getByRole("button", { name: "Cancel" }));
      await waitFor(() => expect(useUpdatePlanStore.getState().open).toBe(false));
      const invalidate = vi.spyOn(queryClient, "invalidateQueries");
      release();
      await waitFor(() =>
        expect(invalidate).toHaveBeenCalledWith({ queryKey: qk.library(FIXTURE_ROOT_FALL) }),
      );
      await settle();
      expect(useUpdatePlanStore.getState().open).toBe(false);
      expect(useUpdatePlanStore.getState().pending).toBeNull();
      expect(screen.queryByRole("dialog")).toBeNull();
      // A review that is gone has nothing to plan for: only the check made when it opened.
      expect(planCalls()).toHaveLength(1);
    });

    it("Cancel while the plan is asked again after New lecture keeps the review closed", async () => {
      const user = userEvent.setup();
      let release!: () => void;
      const gate = new Promise<void>((resolve) => (release = resolve));
      let plans = 0;
      openReview([different()], {
        plan_update: async () => {
          plans += 1;
          // The first plan is the check made when the review opened; the second follows the move.
          if (plans === 2) {
            await gate;
          }
          return { pending: [item(`${COURSE}/different-2.pdf`, { content_status: null })] };
        },
      });
      await user.click(await rowOf("different.pdf").findByRole("button", { name: "New lecture" }));
      await waitFor(() => expect(plans).toBe(2));
      await user.click(screen.getByRole("button", { name: "Cancel" }));
      await waitFor(() => expect(useUpdatePlanStore.getState().open).toBe(false));
      release();
      await settle();
      expect(useUpdatePlanStore.getState().open).toBe(false);
      expect(useUpdatePlanStore.getState().pending).toBeNull();
    });

    it("Escape while Keep progress is out keeps the review closed when the row is kept", async () => {
      const user = userEvent.setup();
      let release!: () => void;
      const gate = new Promise<void>((resolve) => (release = resolve));
      openReview([unfinished()], {
        keep_progress: async () => {
          await gate;
          return null;
        },
        plan_update: () => ({ pending: [item(UNFINISHED_PATH, { rebuild: true })] }),
      });
      await user.click(await rowOf("unfinished.pdf").findByRole("button", { name: "Keep progress" }));
      await waitFor(() => expect(getMockIpcLog()).toContain("keep_progress"));
      await user.keyboard("{Escape}");
      await waitFor(() => expect(useUpdatePlanStore.getState().open).toBe(false));
      release();
      await settle();
      expect(useUpdatePlanStore.getState().open).toBe(false);
      expect(useUpdatePlanStore.getState().pending).toBeNull();
      expect(screen.queryByRole("dialog")).toBeNull();
    });

    it("Escape while Replace is out keeps the review closed when the lecture is reset", async () => {
      const user = userEvent.setup();
      let release!: () => void;
      const gate = new Promise<void>((resolve) => (release = resolve));
      openReview([different()], {
        replace_lecture: async () => {
          await gate;
          return { digest_file: DIGEST, removed: { cards: 0, questions: 0, nodes: 0, progress: 0 } };
        },
        plan_update: () => ({ pending: [item(DIFFERENT_PATH, { rebuild: true, content_status: "different" })] }),
      });
      await user.click(await rowOf("different.pdf").findByRole("button", { name: "Replace" }));
      await user.click(await screen.findByRole("button", { name: "Replace and rebuild" }));
      await waitFor(() => expect(getMockIpcLog()).toContain("replace_lecture"));
      await user.keyboard("{Escape}");
      await waitFor(() => expect(useUpdatePlanStore.getState().open).toBe(false));
      release();
      await settle();
      expect(useUpdatePlanStore.getState().open).toBe(false);
      expect(useUpdatePlanStore.getState().pending).toBeNull();
      expect(screen.queryByRole("dialog")).toBeNull();
    });

    it("a review still open when the file has moved shows the plan it planned again", async () => {
      const user = userEvent.setup();
      openReview([different()], {
        plan_update: () => ({ pending: [item(`${COURSE}/different-2.pdf`, { content_status: null })] }),
      });
      await user.click(await rowOf("different.pdf").findByRole("button", { name: "New lecture" }));
      await waitFor(() => expect(screen.getByText("different-2.pdf")).toBeInTheDocument());
      expect(useUpdatePlanStore.getState().open).toBe(true);
    });
  });

  describe("the folder watcher around New lecture, C170", () => {
    it("a refused New lecture takes the watcher suppression back", async () => {
      const user = userEvent.setup();
      openReview([different()], {
        split_source: () => {
          throw "A job is running in this library. Try again when it finishes.";
        },
      });
      await user.click(await rowOf("different.pdf").findByRole("button", { name: "New lecture" }));
      await waitFor(() =>
        expect(toast.error).toHaveBeenCalledWith("A job is running in this library. Try again when it finishes."),
      );
      expect(getSuppressWatchUntilForTests()).toBeLessThanOrEqual(Date.now());
    });

    it("a New lecture that moved the file keeps the watcher suppressed", async () => {
      const user = userEvent.setup();
      openReview([different()], {
        plan_update: () => ({ pending: [item(`${COURSE}/different-2.pdf`, { content_status: null })] }),
      });
      await user.click(await rowOf("different.pdf").findByRole("button", { name: "New lecture" }));
      await waitFor(() => expect(screen.getByText("different-2.pdf")).toBeInTheDocument());
      expect(getSuppressWatchUntilForTests()).toBeGreaterThan(Date.now());
    });
  });

  describe("Replace", () => {
    it("Replace asks with the replace warning first and calls replace_lecture only on confirm", async () => {
      const user = userEvent.setup();
      openReview([different()]);
      await user.click(await rowOf("different.pdf").findByRole("button", { name: "Replace" }));
      expect(
        await screen.findByText(
          "Replacing rebuilds Cell Respiration from the new file. Its reading progress, cards, quiz questions and their scores are removed.",
        ),
      ).toBeInTheDocument();
      expect(getMockIpcLog()).not.toContain("replace_lecture");

      await user.click(screen.getByRole("button", { name: "Replace and rebuild" }));
      await waitFor(() => expect(getMockIpcLog()).toContain("replace_lecture"));
      const call = getMockIpcCalls().find((c) => c.cmd === "replace_lecture");
      expect(call?.args).toEqual({ root: FIXTURE_ROOT_FALL, course: COURSE, digest: DIGEST });
    });

    it("Back from the Replace warning calls nothing and returns to the rows", async () => {
      const user = userEvent.setup();
      openReview([different()]);
      await user.click(await rowOf("different.pdf").findByRole("button", { name: "Replace" }));
      await user.click(await screen.findByRole("button", { name: "Back" }));
      expect(await rowOf("different.pdf").findByText("Looks like a different file")).toBeInTheDocument();
      expect(getMockIpcLog()).not.toContain("replace_lecture");
    });

    it("Replace on a Replace not finished row asks first and calls replace_lecture", async () => {
      const user = userEvent.setup();
      openReview([unfinished()], {
        list_digests: () => [{ ...LECTURE_ROW, source_path: UNFINISHED_PATH }],
      });
      await user.click(await rowOf("unfinished.pdf").findByRole("button", { name: "Replace" }));
      await user.click(await screen.findByRole("button", { name: "Replace and rebuild" }));
      await waitFor(() => expect(getMockIpcLog()).toContain("replace_lecture"));
    });

    it("after Replace the review plans again and shows the lecture as an ordinary row", async () => {
      const user = userEvent.setup();
      openReview([different()], {
        plan_update: () => ({ pending: [item(DIFFERENT_PATH, { rebuild: true, content_status: "different" })] }),
      });
      await user.click(await rowOf("different.pdf").findByRole("button", { name: "Replace" }));
      await user.click(await screen.findByRole("button", { name: "Replace and rebuild" }));
      expect(await rowOf("different.pdf").findByRole("textbox")).toHaveValue("1-10");
      expect(toast.error).not.toHaveBeenCalled();
    });

    it("a refused Replace shows the refusal as a toast and leaves the rows as they were", async () => {
      const user = userEvent.setup();
      openReview([different()], {
        replace_lecture: () => {
          throw "A job is running in this library. Replace the lecture when it finishes.";
        },
      });
      await user.click(await rowOf("different.pdf").findByRole("button", { name: "Replace" }));
      await user.click(await screen.findByRole("button", { name: "Replace and rebuild" }));
      await waitFor(() =>
        expect(toast.error).toHaveBeenCalledWith(
          "A job is running in this library. Replace the lecture when it finishes.",
        ),
      );
      expect(await rowOf("different.pdf").findByText("Looks like a different file")).toBeInTheDocument();
      expect(planCalls()).toHaveLength(1);
    });

    it("Replace says so when the lecture of the file cannot be found and calls nothing", async () => {
      const user = userEvent.setup();
      openReview([different()], { list_digests: () => [] });
      await user.click(await rowOf("different.pdf").findByRole("button", { name: "Replace" }));
      await waitFor(() =>
        expect(toast.error).toHaveBeenCalledWith("Couldn't tell which lecture this file belongs to."),
      );
      expect(getMockIpcLog()).not.toContain("replace_lecture");
    });

    it("Replace holds the study writes still waiting for the lecture and never sends them after the reset", async () => {
      const user = userEvent.setup();
      const sent: string[] = [];
      let healthy = false;
      let waitingWriteSentAfterReplace = false;
      let replaced = false;
      const { Wrapper } = openReview([different()], {
        study_progress: (args) => {
          const id = (args as { id: string }).id;
          if (!healthy) {
            throw new Error("worker server exited");
          }
          sent.push(id);
          if (replaced && id === "waiting") {
            waitingWriteSentAfterReplace = true;
          }
          return {};
        },
        replace_lecture: (args) => {
          replaced = true;
          return {
            digest_file: (args as { digest: string }).digest,
            removed: { cards: 1, questions: 0, nodes: 0, progress: 1 },
          };
        },
        plan_update: () => ({ pending: [] }),
      });
      const { result } = renderHook(() => useEnqueueStudyWrite(), { wrapper: Wrapper });
      const grade = (id: string, digest: string) =>
        result.current({
          key: id,
          root: FIXTURE_ROOT_FALL,
          course: COURSE,
          args: { root: FIXTURE_ROOT_FALL, course: COURSE, action: "grade", id, result: "good", digest, heading: "" },
        });
      // Another lecture's grade heads the class's queue and keeps failing; the grade of the lecture
      // to replace waits behind it, where only a hold gets it out of the persisted queue.
      grade("elsewhere", "digests/2026-09-08.md");
      grade("waiting", DIGEST);
      await waitFor(() => expect(useStudyWritesStore.getState().pending).toBe(2));

      await user.click(await rowOf("different.pdf").findByRole("button", { name: "Replace" }));
      await user.click(await screen.findByRole("button", { name: "Replace and rebuild" }));
      await waitFor(() => expect(replaced).toBe(true));
      await waitFor(() => expect(getMockIpcLog()).toContain("plan_update"));

      const persisted = (JSON.parse(window.localStorage.getItem(PENDING_STUDY_WRITES_KEY) ?? "[]") as { key: string }[]).map(
        (w) => w.key,
      );
      expect(persisted).toEqual(["elsewhere"]);
      expect(window.localStorage.getItem(HELD_STUDY_WRITES_KEY)).toBe("[]");

      healthy = true;
      await flushStudyWrites(5000);
      expect(sent).toEqual(["elsewhere"]);
      expect(waitingWriteSentAfterReplace).toBe(false);
    });

    it("a refused Replace puts the held study writes back in the queue", async () => {
      const user = userEvent.setup();
      let refuse: (reason: string) => void = () => {};
      const refusal = new Promise<never>((_, reject) => {
        refuse = reject;
      });
      const { Wrapper } = openReview([different()], {
        study_progress: () => {
          throw new Error("worker server exited");
        },
        replace_lecture: () => refusal,
      });
      const persistedKeys = () =>
        (JSON.parse(window.localStorage.getItem(PENDING_STUDY_WRITES_KEY) ?? "[]") as { key: string }[]).map(
          (w) => w.key,
        );
      const { result } = renderHook(() => useEnqueueStudyWrite(), { wrapper: Wrapper });
      result.current({
        key: "waiting",
        root: FIXTURE_ROOT_FALL,
        course: COURSE,
        args: { root: FIXTURE_ROOT_FALL, course: COURSE, action: "grade", id: "waiting", result: "good", digest: DIGEST, heading: "" },
      });
      await waitFor(() => expect(useStudyWritesStore.getState().pending).toBe(1));

      await user.click(await rowOf("different.pdf").findByRole("button", { name: "Replace" }));
      await user.click(await screen.findByRole("button", { name: "Replace and rebuild" }));
      // While replace_lecture is out the grade is held, so it can't land on the lecture it resets.
      await waitFor(() => expect(persistedKeys()).toEqual([]));

      refuse("A job is running in this library. Replace the lecture when it finishes.");
      await waitFor(() => expect(toast.error).toHaveBeenCalled());
      await waitFor(() => expect(persistedKeys()).toEqual(["waiting"]));
      expect(useStudyWritesStore.getState().pending).toBe(1);
    });
  });
});
