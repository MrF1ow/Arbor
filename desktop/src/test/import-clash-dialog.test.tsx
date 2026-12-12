import { act, cleanup, render, renderHook, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { StrictMode } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { ImportClashDialog } from "~/components/workspace/import-clash-dialog";
import {
  askImportClash,
  DIALOG_WAIT_MS,
  NO_DIALOG_MESSAGE,
  resetImportClashForTests,
  useAddFiles,
  useImportClashStore,
} from "~/components/workspace/use-add-files";
import { HELD_STUDY_WRITES_KEY, PENDING_STUDY_WRITES_KEY } from "~/domain/study-writes";
import type { ImportCheck, Settings, SshWorker } from "~/domain/types";
import { qk } from "~/lib/queries/keys";
import { flushStudyWrites, resetStudyWriteQueueForTests, useEnqueueStudyWrite } from "~/lib/study-writes";
import { resetJobStoreForTests, useJobStore } from "~/stores/job-store";
import { useUpdatePlanStore } from "~/stores/update-plan-store";
import { useStudyWritesStore } from "~/stores/study-writes-store";
import { fixtureSettings, FIXTURE_ROOT_FALL } from "~/test/fixtures/data";
import { clearMockIpcLog, getMockIpcCalls, getMockIpcLog } from "~/test/mock-handlers";
import { clearTauriMocks } from "~/test/mock-ipc";
import { renderAppAtRoute, renderWithProviders } from "~/test/render";
import { toast } from "sonner";

vi.mock("sonner", async (importOriginal) => {
  const actual = await importOriginal<typeof import("sonner")>();
  return {
    ...actual,
    toast: { ...actual.toast, error: vi.fn(), success: vi.fn(), info: vi.fn(), warning: vi.fn() },
  };
});

const COURSE = "cell-biology";
const DIGEST = "digests/2026-09-01.md";
const CHANGED_PLAN = { pending: [] };
const KNOWLEDGE_SETTINGS = {
  delete_sources_after_digest: false,
  auto_update: false,
  watch_enabled: false,
  auto_generate: { flashcards: false, quiz: false },
  sync_after_commit: false,
};

function check(path: string, over: Partial<ImportCheck> = {}): ImportCheck {
  return {
    path,
    name: path.split("/").pop() ?? path,
    clash: true,
    status: "contains_old",
    old_pages: 10,
    new_pages: 14,
    lectures: [{ digest_file: DIGEST, title: "Cell Respiration" }],
    ...over,
  };
}

const SSH_WORKER: SshWorker = {
  id: "w-ssh",
  label: "Lab server",
  host: "lab.example.com",
  port: 22,
  worker_cmd: "arbor-worker",
  remote_root: "/srv/arbor",
};

/** The fixture settings with the active library given a worker id, and the SSH workers that exist. */
function settingsWithWorker(workerId: string | null, workers: SshWorker[]): Settings {
  return {
    ...fixtureSettings,
    workers,
    knowledge_roots: fixtureSettings.knowledge_roots.map((entry) =>
      entry.path === FIXTURE_ROOT_FALL ? { ...entry, worker_id: workerId } : entry,
    ),
  } as Settings;
}

function noClash(path: string): ImportCheck {
  return check(path, { clash: false, status: null, old_pages: null, new_pages: null, lectures: [] });
}

function AddFilesProbe({ root = FIXTURE_ROOT_FALL }: { root?: string }) {
  const { addFiles, busy } = useAddFiles(root, COURSE);
  return (
    <button type="button" disabled={busy} onClick={() => void addFiles()}>
      Add files
    </button>
  );
}

function Harness({ root, mountDialog = true }: { root?: string; mountDialog?: boolean }) {
  return (
    <>
      <AddFilesProbe root={root} />
      {mountDialog ? <ImportClashDialog /> : null}
    </>
  );
}

type Fixtures = NonNullable<Parameters<typeof renderWithProviders>[1]>["fixtures"];

/** Renders the Add files button and the dialog; the pick and the check answer as given. */
function setup(
  picked: string[],
  checks: ImportCheck[] | Error,
  extra: Fixtures = {},
  seedSettings?: Settings,
  mountDialog = true,
) {
  clearMockIpcLog();
  return renderWithProviders(<Harness mountDialog={mountDialog} />, {
    minimal: true,
    seedSettings,
    fixtures: {
      "plugin:dialog|open": () => picked,
      classify_import: () => {
        if (checks instanceof Error) {
          throw checks;
        }
        return checks;
      },
      import_sources: (args) => ((args as { paths: string[] }).paths ?? []).map((p) => p.split("/").pop() ?? p),
      // Nothing was renamed since the check: each lecture is still made from the file named for it.
      list_digests: () =>
        (checks instanceof Error ? [] : checks).flatMap((c) =>
          c.lectures.map((lecture) => ({
            title: lecture.title,
            date: "2026-09-01",
            path: `${COURSE}/${lecture.digest_file}`,
            unit: null,
            source_path: `${COURSE}/${c.name}`,
          })),
        ),
      plan_update: () => CHANGED_PLAN,
      get_knowledge_settings: () => KNOWLEDGE_SETTINGS,
      ...extra,
      ...(seedSettings ? { get_settings: () => seedSettings } : {}),
    },
  });
}

async function openDialog(user: ReturnType<typeof userEvent.setup>) {
  await user.click(screen.getByRole("button", { name: "Add files" }));
  const dialog = await screen.findByRole("dialog");
  // One question, one dialog.
  expect(document.querySelectorAll('[data-slot="dialog-content"]')).toHaveLength(1);
  return dialog;
}

function rowOf(name: string) {
  return screen.getByRole("group", { name: new RegExp(name.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")) });
}

function importCall() {
  return getMockIpcCalls().find((c) => c.cmd === "import_sources")?.args as
    | { choices?: Record<string, string>; paths: string[]; course: string }
    | undefined;
}

describe("import clash dialog", () => {
  beforeEach(() => {
    resetJobStoreForTests();
    useUpdatePlanStore.setState({ pending: null, open: false, trigger: "manual" });
  });

  afterEach(() => {
    resetImportClashForTests();
    cleanup();
    clearTauriMocks();
    resetStudyWriteQueueForTests();
    window.localStorage.removeItem(PENDING_STUDY_WRITES_KEY);
    window.localStorage.removeItem(HELD_STUDY_WRITES_KEY);
    vi.clearAllMocks();
  });

  describe("what a row shows and preselects (classify_import)", () => {
    it("preselects Update for a file with the pages already digested and Keep both for a different file", async () => {
      const user = userEvent.setup();
      setup(
        ["/tmp/old.pdf", "/tmp/other.pdf", "/tmp/fresh.pdf", "/tmp/unreadable.pdf"],
        [
          check("/tmp/old.pdf", { status: "contains_old" }),
          check("/tmp/other.pdf", { status: "different", lectures: [{ digest_file: "digests/2026-09-08.md", title: "Membranes" }] }),
          check("/tmp/fresh.pdf", { status: "not_digested", old_pages: 0, lectures: [] }),
          check("/tmp/unreadable.pdf", { status: "different", new_pages: null, error: "bad xref" }),
        ],
      );
      await openDialog(user);
      const checked = (name: string) =>
        within(rowOf(name))
          .getAllByRole("radio")
          .filter((radio) => radio.getAttribute("aria-checked") === "true")
          .map((radio) => radio.textContent);
      expect(checked("old.pdf")).toEqual(["Update"]);
      expect(checked("other.pdf")).toEqual(["Keep both"]);
      expect(checked("fresh.pdf")).toEqual(["Update"]);
      expect(checked("unreadable.pdf")).toEqual(["Keep both"]);
    });

    it("labels each row by what the content check found", async () => {
      const user = userEvent.setup();
      setup(
        ["/tmp/old.pdf", "/tmp/other.pdf", "/tmp/fresh.pdf", "/tmp/unreadable.pdf"],
        [
          check("/tmp/old.pdf", { status: "contains_old" }),
          check("/tmp/other.pdf", { status: "different" }),
          check("/tmp/fresh.pdf", { status: "not_digested", old_pages: 0, lectures: [] }),
          check("/tmp/unreadable.pdf", { status: "different", new_pages: null, error: "bad xref" }),
        ],
      );
      await openDialog(user);
      expect(within(rowOf("old.pdf")).getByText("Has the pages already digested")).toBeInTheDocument();
      expect(within(rowOf("other.pdf")).getByText("Looks like a different file")).toBeInTheDocument();
      expect(within(rowOf("fresh.pdf")).getByText("Not digested yet")).toBeInTheDocument();
      expect(within(rowOf("unreadable.pdf")).getByText("Couldn't read this file")).toBeInTheDocument();
    });

    it("titles the dialog 'These names are already in this class', not with a row's own label", async () => {
      const user = userEvent.setup();
      setup(["/tmp/old.pdf"], [check("/tmp/old.pdf", { status: "contains_old" })]);
      const dialog = await openDialog(user);
      expect(within(dialog).getByRole("heading", { name: "These names are already in this class" })).toBeInTheDocument();
      expect(within(dialog).queryByText("Already in this class")).not.toBeInTheDocument();
    });

    it("names the class the files were picked for in its description", async () => {
      const user = userEvent.setup();
      setup(["/tmp/old.pdf"], [check("/tmp/old.pdf")]);
      const dialog = await openDialog(user);
      expect(within(dialog).getByText("A file with this name is already in Cell Biology. Choose what to do with it.")).toBeInTheDocument();
      cleanup();
      clearTauriMocks();
      resetImportClashForTests();
      setup(["/tmp/a.pdf", "/tmp/b.pdf"], [check("/tmp/a.pdf"), check("/tmp/b.pdf", { name: "b.pdf" })]);
      const many = await openDialog(userEvent.setup());
      expect(
        within(many).getByText("These files have the same names as files already in Cell Biology. Choose what to do with each."),
      ).toBeInTheDocument();
    });

    it("shows the lecture's title and both page counts, and offers an unreadable file only Keep both and Skip", async () => {
      const user = userEvent.setup();
      setup(["/tmp/old.pdf", "/tmp/bad.pdf"], [
        check("/tmp/old.pdf"),
        check("/tmp/bad.pdf", { status: "different", new_pages: null, error: "bad xref" }),
      ]);
      await openDialog(user);
      expect(within(rowOf("old.pdf")).getByText("Cell Respiration")).toBeInTheDocument();
      expect(within(rowOf("old.pdf")).getByText(/10 pages.*14 pages/)).toBeInTheDocument();
      const names = within(rowOf("bad.pdf"))
        .getAllByRole("radio")
        .map((radio) => radio.textContent);
      expect(names).toEqual(["Keep both", "Skip"]);
    });

    it("a not_digested row offers Update, Keep both and Skip and no Replace", async () => {
      const user = userEvent.setup();
      setup(["/tmp/fresh.pdf"], [check("/tmp/fresh.pdf", { status: "not_digested", old_pages: 0, lectures: [] })]);
      await openDialog(user);
      const radios = within(rowOf("fresh.pdf"))
        .getAllByRole("radio")
        .map((radio) => radio.textContent);
      expect(radios).toEqual(["Update", "Keep both", "Skip"]);
      expect(screen.queryByText(/digest file is gone/)).not.toBeInTheDocument();
    });
  });

  it("offers a check this app does not know only Keep both and Skip", async () => {
    const user = userEvent.setup();
    setup(["/tmp/odd.pdf"], [check("/tmp/odd.pdf", { status: "something_new" as never })]);
    await openDialog(user);
    const radios = within(rowOf("odd.pdf")).getAllByRole("radio");
    expect(radios.map((radio) => radio.textContent)).toEqual(["Keep both", "Skip"]);
    expect(radios[0]).toHaveAttribute("aria-checked", "true");
  });

  describe("what is sent to import_sources", () => {
    it("a same row reads 'Already in this class', has no choice and is sent as skip", async () => {
      const user = userEvent.setup();
      setup(["/tmp/same.pdf", "/tmp/brand-new.pdf"], [
        check("/tmp/same.pdf", { status: "same", new_pages: 10 }),
        noClash("/tmp/brand-new.pdf"),
      ]);
      await openDialog(user);
      const row = rowOf("same.pdf");
      expect(within(row).getByText("Already in this class")).toBeInTheDocument();
      expect(within(row).queryAllByRole("radio")).toHaveLength(0);
      await user.click(screen.getByRole("button", { name: "Import" }));
      await waitFor(() => expect(importCall()).toBeDefined());
      expect(importCall()).toMatchObject({
        course: COURSE,
        paths: ["/tmp/same.pdf", "/tmp/brand-new.pdf"],
        choices: { "/tmp/same.pdf": "skip" },
      });
      // A file that doesn't clash gets no choice.
      expect(importCall()?.choices).not.toHaveProperty("/tmp/brand-new.pdf");
    });

    it("sends the preselected choice of each row as it stands", async () => {
      const user = userEvent.setup();
      setup(["/tmp/old.pdf", "/tmp/other.pdf", "/tmp/fresh.pdf"], [
        check("/tmp/old.pdf", { status: "contains_old" }),
        check("/tmp/other.pdf", { status: "different" }),
        check("/tmp/fresh.pdf", { status: "not_digested", old_pages: 0, lectures: [] }),
      ]);
      await openDialog(user);
      await user.click(screen.getByRole("button", { name: "Import" }));
      await waitFor(() => expect(importCall()).toBeDefined());
      expect(importCall()?.choices).toEqual({
        "/tmp/old.pdf": "update",
        "/tmp/other.pdf": "keep_both",
        "/tmp/fresh.pdf": "update",
      });
    });

    it("Update on a different row is sent as rebuild", async () => {
      const user = userEvent.setup();
      setup(["/tmp/other.pdf"], [check("/tmp/other.pdf", { status: "different" })]);
      await openDialog(user);
      await user.click(within(rowOf("other.pdf")).getByRole("radio", { name: "Update" }));
      await user.click(screen.getByRole("button", { name: "Import" }));
      await waitFor(() => expect(importCall()).toBeDefined());
      expect(importCall()?.choices).toEqual({ "/tmp/other.pdf": "rebuild" });
    });

    it("Update on a different row of a file with two lectures is also sent as rebuild", async () => {
      const user = userEvent.setup();
      setup(["/tmp/other.pdf"], [
        check("/tmp/other.pdf", {
          status: "different",
          lectures: [
            { digest_file: "digests/2026-09-01.md", title: "Cell Respiration" },
            { digest_file: "digests/2026-09-08.md", title: "Membranes" },
          ],
        }),
      ]);
      await openDialog(user);
      await user.click(within(rowOf("other.pdf")).getByRole("radio", { name: "Update" }));
      await user.click(screen.getByRole("button", { name: "Import" }));
      await waitFor(() => expect(importCall()).toBeDefined());
      expect(importCall()?.choices).toEqual({ "/tmp/other.pdf": "rebuild" });
    });

    it("an Update the user picks on a not_digested row is sent as update, and Keep both as keep_both", async () => {
      const user = userEvent.setup();
      setup(["/tmp/old.pdf", "/tmp/fresh.pdf"], [
        check("/tmp/old.pdf", { status: "contains_old" }),
        check("/tmp/fresh.pdf", { status: "not_digested", old_pages: 0, lectures: [] }),
      ]);
      await openDialog(user);
      await user.click(within(rowOf("old.pdf")).getByRole("radio", { name: "Keep both" }));
      await user.click(screen.getByRole("button", { name: "Import" }));
      await waitFor(() => expect(importCall()).toBeDefined());
      expect(importCall()?.choices).toEqual({ "/tmp/old.pdf": "keep_both", "/tmp/fresh.pdf": "update" });
    });

    it("Cancel imports nothing", async () => {
      const user = userEvent.setup();
      setup(["/tmp/old.pdf"], [check("/tmp/old.pdf")]);
      await openDialog(user);
      await user.click(screen.getByRole("button", { name: "Cancel" }));
      await waitFor(() => expect(screen.queryByRole("dialog")).not.toBeInTheDocument());
      expect(getMockIpcLog()).not.toContain("import_sources");
      expect(getMockIpcLog()).not.toContain("replace_lecture");
    });

    it("no clash: no dialog, and the import goes on as before with no choices", async () => {
      const user = userEvent.setup();
      setup(["/tmp/a.pdf"], [noClash("/tmp/a.pdf")]);
      await user.click(screen.getByRole("button", { name: "Add files" }));
      await waitFor(() => expect(importCall()).toBeDefined());
      expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
      expect(importCall()?.choices).toBeUndefined();
      expect(getMockIpcLog()).toContain("classify_import");
      expect(toast.success).toHaveBeenCalledWith("Added 1 file(s)");
    });
  });

  describe("Replace", () => {
    it("warns first, then imports with the replace choice and calls replace_lecture after the import", async () => {
      const user = userEvent.setup();
      setup(["/tmp/other.pdf"], [check("/tmp/other.pdf", { status: "different" })]);
      await openDialog(user);
      await user.click(within(rowOf("other.pdf")).getByRole("radio", { name: "Replace" }));
      await user.click(screen.getByRole("button", { name: "Import" }));
      expect(
        await screen.findByText(
          "Replacing rebuilds Cell Respiration from the new file. Its reading progress, cards, quiz questions and their scores are removed.",
        ),
      ).toBeInTheDocument();
      // Nothing happens until the warning is confirmed.
      expect(getMockIpcLog()).not.toContain("import_sources");
      expect(getMockIpcLog()).not.toContain("replace_lecture");

      await user.click(screen.getByRole("button", { name: "Replace and import" }));
      await waitFor(() => expect(getMockIpcLog()).toContain("plan_update"));
      expect(importCall()?.choices).toEqual({ "/tmp/other.pdf": "replace" });
      const replaceCall = getMockIpcCalls().find((c) => c.cmd === "replace_lecture");
      expect(replaceCall?.args).toEqual({ root: FIXTURE_ROOT_FALL, course: COURSE, digest: DIGEST });
      const log = getMockIpcLog();
      expect(log.indexOf("import_sources")).toBeLessThan(log.indexOf("replace_lecture"));
      // The review is planned after the lecture is reset, so it sees the rebuild.
      expect(log.indexOf("replace_lecture")).toBeLessThan(log.indexOf("plan_update"));
    });

    it("Back from the warning returns to the choices and imports nothing", async () => {
      const user = userEvent.setup();
      setup(["/tmp/other.pdf"], [check("/tmp/other.pdf", { status: "different" })]);
      await openDialog(user);
      await user.click(within(rowOf("other.pdf")).getByRole("radio", { name: "Replace" }));
      await user.click(screen.getByRole("button", { name: "Import" }));
      await user.click(await screen.findByRole("button", { name: "Back" }));
      expect(await screen.findByRole("button", { name: "Import" })).toBeInTheDocument();
      expect(getMockIpcLog()).not.toContain("import_sources");
    });

    it("a second Enter on the Replace warning does not import: Back has the focus", async () => {
      const user = userEvent.setup();
      setup(["/tmp/other.pdf"], [check("/tmp/other.pdf", { status: "different" })]);
      await openDialog(user);
      await user.click(within(rowOf("other.pdf")).getByRole("radio", { name: "Replace" }));
      screen.getByRole("button", { name: "Import" }).focus();
      await user.keyboard("{Enter}");
      await screen.findByText(/^Replacing rebuilds Cell Respiration/);
      await waitFor(() => expect(document.activeElement).toBe(screen.getByRole("button", { name: "Back" })));
      await user.keyboard("{Enter}");
      expect(getMockIpcLog()).not.toContain("import_sources");
      expect(getMockIpcLog()).not.toContain("replace_lecture");
    });

    it("Enter pressed again after Back does not cancel the dialog or import", async () => {
      const user = userEvent.setup();
      setup(["/tmp/other.pdf"], [check("/tmp/other.pdf", { status: "different" })]);
      await openDialog(user);
      await user.click(within(rowOf("other.pdf")).getByRole("radio", { name: "Replace" }));
      screen.getByRole("button", { name: "Import" }).focus();
      await user.keyboard("{Enter}");
      await waitFor(() => expect(document.activeElement).toBe(screen.getByRole("button", { name: "Back" })));
      await user.keyboard("{Enter}");
      expect(await screen.findByRole("button", { name: "Import" })).toBeInTheDocument();
      await user.keyboard("{Enter}");
      expect(screen.getByRole("dialog")).toBeInTheDocument();
      expect(getMockIpcLog()).not.toContain("import_sources");
    });

    it("does not reset a lecture whose file import_sources left alone", async () => {
      const user = userEvent.setup();
      // Rust skipped the file: its bytes matched by import time, or its clash had gone.
      setup(["/tmp/other.pdf"], [check("/tmp/other.pdf", { status: "different" })], {
        import_sources: () => [],
      });
      await openDialog(user);
      await user.click(within(rowOf("other.pdf")).getByRole("radio", { name: "Replace" }));
      await user.click(screen.getByRole("button", { name: "Import" }));
      await user.click(await screen.findByRole("button", { name: "Replace and import" }));
      await waitFor(() => expect(getMockIpcLog()).toContain("plan_update"));
      expect(getMockIpcLog()).toContain("import_sources");
      expect(getMockIpcLog()).not.toContain("replace_lecture");
    });

    it("tells the user when the file was imported but the lecture was not reset, and still plans the update", async () => {
      const user = userEvent.setup();
      setup(["/tmp/other.pdf"], [check("/tmp/other.pdf", { status: "different" })], {
        replace_lecture: () => {
          throw "A job is running in this library. Replace the lecture when it finishes.";
        },
      });
      await openDialog(user);
      await user.click(within(rowOf("other.pdf")).getByRole("radio", { name: "Replace" }));
      await user.click(screen.getByRole("button", { name: "Import" }));
      await user.click(await screen.findByRole("button", { name: "Replace and import" }));
      await waitFor(() => expect(getMockIpcLog()).toContain("plan_update"));
      expect(toast.error).toHaveBeenCalledWith(
        "The file was imported but the lecture wasn't reset. Open the update review to finish.",
        { description: "A job is running in this library. Replace the lecture when it finishes." },
      );
    });

    it("holds the study writes still waiting for the lecture before it calls replace_lecture, and never sends them after the reset (C73)", async () => {
      const user = userEvent.setup();
      const sent: string[] = [];
      let healthy = false;
      let waitingWriteSentAfterReplace = false;
      let replaced = false;
      const { Wrapper } = setup(["/tmp/other.pdf"], [check("/tmp/other.pdf", { status: "different" })], {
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
          return { digest_file: (args as { digest: string }).digest, removed: { cards: 1, questions: 0, nodes: 0, progress: 1 } };
        },
      });
      const { result } = renderHook(() => useEnqueueStudyWrite(), { wrapper: Wrapper });
      const grade = (id: string, digest: string) =>
        result.current({
          key: id,
          root: FIXTURE_ROOT_FALL,
          course: COURSE,
          args: { root: FIXTURE_ROOT_FALL, course: COURSE, action: "grade", id, result: "good", digest, heading: "" },
        });
      // The other lecture's grade is first in the class lane and keeps failing; the grade of the
      // lecture to replace waits behind it, where only a hold gets it out of the persisted queue.
      grade("elsewhere", "digests/2026-09-08.md");
      grade("waiting", DIGEST);
      await waitFor(() => expect(useStudyWritesStore.getState().pending).toBe(2));

      await openDialog(user);
      await user.click(within(rowOf("other.pdf")).getByRole("radio", { name: "Replace" }));
      await user.click(screen.getByRole("button", { name: "Import" }));
      await user.click(await screen.findByRole("button", { name: "Replace and import" }));
      await waitFor(() => expect(getMockIpcLog()).toContain("plan_update"));

      // The reset ran, so the waiting grade is gone from the queue and from storage, not just marked.
      const persisted = (JSON.parse(window.localStorage.getItem(PENDING_STUDY_WRITES_KEY) ?? "[]") as { key: string }[]).map((w) => w.key);
      expect(persisted).toEqual(["elsewhere"]);
      expect(useStudyWritesStore.getState().pending).toBe(1);
      expect(window.localStorage.getItem(HELD_STUDY_WRITES_KEY)).toBe("[]");

      // The worker comes back: the other lecture's grade is saved; the replaced lecture's never is.
      healthy = true;
      await flushStudyWrites(5000);
      expect(sent).toEqual(["elsewhere"]);
      expect(waitingWriteSentAfterReplace).toBe(false);
      expect(replaced).toBe(true);
      expect(useStudyWritesStore.getState().pending).toBe(0);
    });

    it("does not send a grade made while replace_lecture runs, though another lecture's failing grade heads the class's queue (C148)", async () => {
      const user = userEvent.setup();
      const events: string[] = [];
      let healthy = false;
      let finishReset!: () => void;
      const gate = new Promise<void>((resolve) => (finishReset = resolve));
      const { Wrapper } = setup(["/tmp/other.pdf"], [check("/tmp/other.pdf", { status: "different" })], {
        study_progress: (args) => {
          if (!healthy) {
            throw new Error("worker server exited");
          }
          events.push(`sent:${(args as { id: string }).id}`);
          return {};
        },
        replace_lecture: async (args) => {
          events.push("replace:start");
          await gate;
          events.push("replace:done");
          return { digest_file: (args as { digest: string }).digest, removed: { cards: 1, questions: 0, nodes: 0, progress: 1 } };
        },
      });
      const { result } = renderHook(() => useEnqueueStudyWrite(), { wrapper: Wrapper });
      const grade = (id: string, digest: string) =>
        result.current({
          key: id,
          root: FIXTURE_ROOT_FALL,
          course: COURSE,
          args: { root: FIXTURE_ROOT_FALL, course: COURSE, action: "grade", id, result: "good", digest, heading: "" },
        });
      // Another lecture's grade fails at the head of the class's queue.
      grade("elsewhere", "digests/2026-09-08.md");
      await waitFor(() => expect(useStudyWritesStore.getState().pending).toBe(1));
      await openDialog(user);
      await user.click(within(rowOf("other.pdf")).getByRole("radio", { name: "Replace" }));
      await user.click(screen.getByRole("button", { name: "Import" }));
      await user.click(await screen.findByRole("button", { name: "Replace and import" }));
      await waitFor(() => expect(events).toContain("replace:start"));

      grade("during-replace", DIGEST);
      finishReset();
      await waitFor(() => expect(getMockIpcLog()).toContain("plan_update"));
      healthy = true;
      await flushStudyWrites(5000);

      expect(events).toEqual(["replace:start", "replace:done", "sent:elsewhere"]);
    });
  });

  describe("what a question is bound to", () => {
    it("imports into, and resets a lecture of, the library and class the files were picked for, not the ones on screen when the user confirms (C151)", async () => {
      const user = userEvent.setup();
      clearMockIpcLog();
      function Picker({ root, course }: { root: string; course: string }) {
        const { addFiles } = useAddFiles(root, course);
        return (
          <button type="button" onClick={() => void addFiles()}>
            Add files
          </button>
        );
      }
      const ui = (root: string, course: string) => (
        <>
          <Picker root={root} course={course} />
          <ImportClashDialog />
        </>
      );
      const { rerender } = renderWithProviders(ui(FIXTURE_ROOT_FALL, COURSE), {
        minimal: true,
        fixtures: {
          "plugin:dialog|open": () => ["/tmp/other.pdf"],
          classify_import: () => [check("/tmp/other.pdf", { status: "different" })],
          import_sources: () => ["other.pdf"],
          list_digests: () => [{ title: "Cell Respiration", date: "2026-09-01", path: `${COURSE}/${DIGEST}`, unit: null, source_path: `${COURSE}/other.pdf` }],
          plan_update: () => CHANGED_PLAN,
          get_knowledge_settings: () => KNOWLEDGE_SETTINGS,
        },
      });
      await openDialog(user);
      await user.click(within(rowOf("other.pdf")).getByRole("radio", { name: "Replace" }));
      await user.click(screen.getByRole("button", { name: "Import" }));
      // The library on screen changes while the warning is read.
      rerender(ui("/mock/knowledge/shared-study-group", "collab-notes"));
      await user.click(await screen.findByRole("button", { name: "Replace and import" }));
      await waitFor(() => expect(getMockIpcLog()).toContain("replace_lecture"));

      const where = getMockIpcCalls()
        .filter((c) => ["classify_import", "import_sources", "list_digests", "replace_lecture"].includes(c.cmd))
        .map((c) => [c.cmd, (c.args as { root: string }).root, (c.args as { course: string }).course]);
      expect(where).toEqual([
        ["classify_import", FIXTURE_ROOT_FALL, COURSE],
        ["import_sources", FIXTURE_ROOT_FALL, COURSE],
        ["list_digests", FIXTURE_ROOT_FALL, COURSE],
        ["replace_lecture", FIXTURE_ROOT_FALL, COURSE],
      ]);
    });

    it("gives a second question about the same files from another class a fresh form, not the first one's picks (F144)", async () => {
      const user = userEvent.setup();
      setup(["/tmp/old.pdf"], [check("/tmp/old.pdf")]);
      await openDialog(user);
      const checked = () =>
        within(rowOf("old.pdf"))
          .getAllByRole("radio")
          .filter((radio) => radio.getAttribute("aria-checked") === "true")
          .map((radio) => radio.textContent);
      await user.click(within(rowOf("old.pdf")).getByRole("radio", { name: "Keep both" }));
      expect(checked()).toEqual(["Keep both"]);

      act(() => {
        void askImportClash({ root: FIXTURE_ROOT_FALL, course: "genetics", checks: [check("/tmp/old.pdf")] });
      });

      await waitFor(() => expect(checked()).toEqual(["Update"]));
    });
  });

  describe("when no dialog can answer", () => {
    it("an ask with no dialog mounted settles as cancelled after a short wait and imports nothing", async () => {
      const user = userEvent.setup();
      setup(["/tmp/old.pdf"], [check("/tmp/old.pdf")], {}, undefined, false);
      await user.click(screen.getByRole("button", { name: "Add files" }));
      await waitFor(() => expect(getMockIpcLog()).toContain("classify_import"));
      // Still waiting for a dialog that may be on its way.
      expect(screen.getByRole("button", { name: "Add files" })).toBeDisabled();
      await waitFor(() => expect(screen.getByRole("button", { name: "Add files" })).toBeEnabled(), {
        timeout: DIALOG_WAIT_MS + 2000,
      });
      expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
      expect(getMockIpcLog()).not.toContain("import_sources");
    });

    it("tells the user why nothing was imported when no dialog answers", async () => {
      const user = userEvent.setup();
      setup(["/tmp/old.pdf"], [check("/tmp/old.pdf")], {}, undefined, false);
      await user.click(screen.getByRole("button", { name: "Add files" }));
      await waitFor(() => expect(toast.error).toHaveBeenCalledWith(NO_DIALOG_MESSAGE), {
        timeout: DIALOG_WAIT_MS + 2000,
      });
      expect(getMockIpcLog()).not.toContain("import_sources");
    });

    it("keeps a waiting question when the dialog mounts under StrictMode, which mounts, unmounts and mounts it again", async () => {
      let answer: unknown = "open";
      void askImportClash({ root: FIXTURE_ROOT_FALL, course: COURSE, checks: [check("/tmp/old.pdf")] }).then((decision) => {
        answer = decision;
      });
      // Rendered bare, as the dev build does at the app's root: the providers' own layers would hide it.
      await act(async () => {
        render(
          <StrictMode>
            <ImportClashDialog />
          </StrictMode>,
        );
      });
      expect(await screen.findByRole("dialog")).toBeInTheDocument();
      await act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 20));
      });
      expect(answer).toBe("open");
      expect(useImportClashStore.getState().pending).not.toBeNull();
      expect(toast.error).not.toHaveBeenCalled();
      expect(screen.getByRole("dialog")).toBeInTheDocument();
    });

    it("still cancels an open question a tick after the last dialog unmounts, and says why", async () => {
      renderWithProviders(<ImportClashDialog />, { minimal: true });
      let answer: unknown = "open";
      void askImportClash({ root: FIXTURE_ROOT_FALL, course: COURSE, checks: [check("/tmp/old.pdf")] }).then((decision) => {
        answer = decision;
      });
      expect(await screen.findByRole("dialog")).toBeInTheDocument();
      cleanup();
      await waitFor(() => expect(answer).toBeNull());
      expect(toast.error).toHaveBeenCalledWith(NO_DIALOG_MESSAGE);
    });

    it("a question asked before the dialog has mounted is shown once it does", async () => {
      const answer = askImportClash({ root: FIXTURE_ROOT_FALL, course: COURSE, checks: [check("/tmp/old.pdf")] });
      renderWithProviders(<ImportClashDialog />, { minimal: true });
      const dialog = await screen.findByRole("dialog");
      await userEvent.setup().click(within(dialog).getByRole("button", { name: "Cancel" }));
      await expect(answer).resolves.toBeNull();
    });

    it("unmounting the dialog settles an open question as cancelled", async () => {
      renderWithProviders(<ImportClashDialog />, { minimal: true });
      let answer: unknown = "open";
      void askImportClash({ root: FIXTURE_ROOT_FALL, course: COURSE, checks: [check("/tmp/old.pdf")] }).then((decision) => {
        answer = decision;
      });
      expect(await screen.findByRole("dialog")).toBeInTheDocument();
      cleanup();
      await waitFor(() => expect(answer).toBeNull());
    });

    it("a row of an unexpected shape is a failed check and leaves the next question working", async () => {
      const user = userEvent.setup();
      let answer: unknown = [{ ...check("/tmp/old.pdf"), lectures: undefined }];
      setup(["/tmp/old.pdf"], [], { classify_import: () => answer });
      await user.click(screen.getByRole("button", { name: "Add files" }));
      await waitFor(() => expect(toast.error).toHaveBeenCalled());
      expect(toast.error).toHaveBeenCalledWith("Couldn't check these files. Nothing was imported.", {
        description: "The worker's answer had a file the app couldn't read.",
      });
      expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
      expect(getMockIpcLog()).not.toContain("import_sources");
      await waitFor(() => expect(screen.getByRole("button", { name: "Add files" })).toBeEnabled());

      answer = [check("/tmp/old.pdf")];
      await user.click(screen.getByRole("button", { name: "Add files" }));
      expect(await screen.findByRole("dialog")).toBeInTheDocument();
    });
  });

  it("the app shell mounts the dialog, so a clash found from + Add files asks in the app", async () => {
    const user = userEvent.setup();
    clearMockIpcLog();
    // The shell loads the dialog on demand: have it ready, so the click is not first to ask.
    await import("~/components/workspace/import-clash-dialog");
    await renderAppAtRoute(`/course/${COURSE}/overview`, {
      "plugin:dialog|open": () => ["/tmp/old.pdf"],
      classify_import: () => [check("/tmp/old.pdf")],
      import_sources: () => ["old.pdf"],
      plan_update: () => CHANGED_PLAN,
    });
    await user.click(await screen.findByRole("button", { name: "+ Add files" }));
    const dialog = await screen.findByRole("dialog");
    expect(within(dialog).getByText("These names are already in this class")).toBeInTheDocument();
    await user.click(within(dialog).getByRole("button", { name: "Import" }));
    await waitFor(() => expect(importCall()?.choices).toEqual({ "/tmp/old.pdf": "update" }));
  });

  describe("what is disabled and why", () => {
    it("disables Update while a job runs in the class, preselects Skip instead, and says why", async () => {
      useJobStore.getState().start("job-1", { isUpdate: true, root: FIXTURE_ROOT_FALL, course: COURSE, status: "running" });
      const user = userEvent.setup();
      setup(["/tmp/old.pdf"], [check("/tmp/old.pdf", { status: "contains_old" })]);
      await openDialog(user);
      const row = rowOf("old.pdf");
      expect(within(row).getByRole("radio", { name: "Update" })).toBeDisabled();
      expect(within(row).getByRole("radio", { name: "Replace" })).toBeDisabled();
      expect(within(row).getByRole("radio", { name: "Keep both" })).toBeEnabled();
      expect(within(row).getByRole("radio", { name: "Skip" })).toHaveAttribute("aria-checked", "true");
      expect(within(row).getByText("Wait for the running job to finish")).toBeInTheDocument();
      await user.click(screen.getByRole("button", { name: "Import" }));
      await waitFor(() => expect(importCall()).toBeDefined());
      expect(importCall()?.choices).toEqual({ "/tmp/old.pdf": "skip" });
    });

    it("keeps an Update the user picked when a job starts, holds Import back with the hint, and sends it once the job ends", async () => {
      const user = userEvent.setup();
      setup(["/tmp/old.pdf"], [check("/tmp/old.pdf", { status: "contains_old" })]);
      await openDialog(user);
      await user.click(within(rowOf("old.pdf")).getByRole("radio", { name: "Update" }));
      useJobStore.getState().start("job-9", { isUpdate: true, root: FIXTURE_ROOT_FALL, course: COURSE, status: "queued" });
      const update = () => within(rowOf("old.pdf")).getByRole("radio", { name: "Update" });
      await waitFor(() => expect(update()).toBeDisabled());
      expect(update()).toHaveAttribute("aria-checked", "true");
      const importButton = screen.getByRole("button", { name: "Import" });
      expect(importButton).toBeDisabled();
      expect(within(screen.getByRole("dialog")).getAllByText("Wait for the running job to finish").length).toBeGreaterThan(0);
      expect(getMockIpcLog()).not.toContain("import_sources");

      useJobStore
        .getState()
        .finish({ job_id: "job-9", status: "succeeded", summary: null, operation: "update", root: FIXTURE_ROOT_FALL });
      await waitFor(() => expect(screen.getByRole("button", { name: "Import" })).toBeEnabled());
      await user.click(screen.getByRole("button", { name: "Import" }));
      await waitFor(() => expect(importCall()).toBeDefined());
      expect(importCall()?.choices).toEqual({ "/tmp/old.pdf": "update" });
    });

    it("keeps a Replace the user picked when a job starts elsewhere in the library, and holds Import back", async () => {
      const user = userEvent.setup();
      setup(["/tmp/old.pdf"], [check("/tmp/old.pdf", { status: "contains_old" })]);
      await openDialog(user);
      await user.click(within(rowOf("old.pdf")).getByRole("radio", { name: "Replace" }));
      useJobStore.getState().start("job-10", { isUpdate: true, root: FIXTURE_ROOT_FALL, course: "genetics", status: "running" });
      const replace = () => within(rowOf("old.pdf")).getByRole("radio", { name: "Replace" });
      await waitFor(() => expect(replace()).toBeDisabled());
      expect(replace()).toHaveAttribute("aria-checked", "true");
      expect(screen.getByRole("button", { name: "Import" })).toBeDisabled();
      expect(getMockIpcLog()).not.toContain("import_sources");
    });

    it("lets only one file of a name update or replace the stored file, and preselects Skip for the others", async () => {
      const user = userEvent.setup();
      setup(["/a/notes.pdf", "/b/notes.pdf"], [
        check("/a/notes.pdf", { name: "notes.pdf", status: "contains_old" }),
        check("/b/notes.pdf", { name: "Notes.PDF", status: "contains_old" }),
      ]);
      await openDialog(user);
      const [first, second] = screen.getAllByRole("group");
      expect(within(first!).getByRole("radio", { name: "Update" })).toHaveAttribute("aria-checked", "true");
      expect(within(second!).getByRole("radio", { name: "Update" })).toBeDisabled();
      expect(within(second!).getByRole("radio", { name: "Replace" })).toBeDisabled();
      expect(within(second!).getByRole("radio", { name: "Skip" })).toHaveAttribute("aria-checked", "true");
      expect(within(second!).getByText("Another file with this name is already updating or replacing it")).toBeInTheDocument();
      await user.click(screen.getByRole("button", { name: "Import" }));
      await waitFor(() => expect(importCall()).toBeDefined());
      expect(importCall()?.choices).toEqual({ "/a/notes.pdf": "update", "/b/notes.pdf": "skip" });
    });

    it("frees the name for the other file when the first one stops updating it", async () => {
      const user = userEvent.setup();
      setup(["/a/notes.pdf", "/b/notes.pdf"], [
        check("/a/notes.pdf", { name: "notes.pdf", status: "different" }),
        check("/b/notes.pdf", { name: "notes.pdf", status: "different" }),
      ]);
      await openDialog(user);
      const [first, second] = screen.getAllByRole("group");
      await user.click(within(first!).getByRole("radio", { name: "Update" }));
      expect(within(second!).getByRole("radio", { name: "Update" })).toBeDisabled();
      expect(within(second!).getByRole("radio", { name: "Replace" })).toBeDisabled();
      await user.click(within(first!).getByRole("radio", { name: "Keep both" }));
      await user.click(within(second!).getByRole("radio", { name: "Replace" }));
      await user.click(screen.getByRole("button", { name: "Import" }));
      await user.click(await screen.findByRole("button", { name: "Replace and import" }));
      await waitFor(() => expect(importCall()).toBeDefined());
      expect(importCall()?.choices).toEqual({ "/a/notes.pdf": "keep_both", "/b/notes.pdf": "replace" });
    });

    describe("a file picked from the class's own folder holds its name (F138)", () => {
      const inPlace = `${FIXTURE_ROOT_FALL}/${COURSE}/notes.pdf`;
      const outside = "/home/me/Downloads/notes.pdf";

      it("disables Update and Replace on the clashing row of that name, says why, and sends Keep both", async () => {
        const user = userEvent.setup();
        // classify_import: a file inside the class folder is not a clash (C31); the outside one is.
        setup([inPlace, outside], [noClash(inPlace), check(outside, { status: "different" })]);
        await openDialog(user);
        const row = rowOf("notes.pdf");
        expect(within(row).getByRole("radio", { name: "Update" })).toBeDisabled();
        expect(within(row).getByRole("radio", { name: "Replace" })).toBeDisabled();
        expect(within(row).getByText("Another file with this name is already updating or replacing it")).toBeInTheDocument();
        expect(within(row).getByRole("radio", { name: "Keep both" })).toHaveAttribute("aria-checked", "true");
        await user.click(screen.getByRole("button", { name: "Import" }));
        await waitFor(() => expect(importCall()).toBeDefined());
        expect(importCall()?.choices).toEqual({ [outside]: "keep_both" });
        expect(getMockIpcLog()).not.toContain("replace_lecture");
      });

      it("preselects Skip, not Update, for a file with the pages already digested, whatever the case of the name", async () => {
        const user = userEvent.setup();
        const upper = inPlace.replace("notes.pdf", "NOTES.pdf");
        setup([outside, upper], [check(outside, { status: "contains_old" }), noClash(upper)]);
        await openDialog(user);
        const row = rowOf("notes.pdf");
        expect(within(row).getByRole("radio", { name: "Update" })).toBeDisabled();
        expect(within(row).getByRole("radio", { name: "Skip" })).toHaveAttribute("aria-checked", "true");
        await user.click(screen.getByRole("button", { name: "Import" }));
        await waitFor(() => expect(importCall()).toBeDefined());
        expect(importCall()?.choices).toEqual({ [outside]: "skip" });
      });

      it("leaves a clashing row of another name as it was", async () => {
        const user = userEvent.setup();
        setup([inPlace, "/tmp/old.pdf"], [noClash(inPlace), check("/tmp/old.pdf", { status: "contains_old" })]);
        await openDialog(user);
        expect(within(rowOf("old.pdf")).getByRole("radio", { name: "Update" })).toBeEnabled();
        expect(within(rowOf("old.pdf")).getByRole("radio", { name: "Update" })).toHaveAttribute("aria-checked", "true");
      });
    });

    it("a job in another class leaves Update on but disables Replace, which needs the whole library idle", async () => {
      useJobStore.getState().start("job-2", { isUpdate: true, root: FIXTURE_ROOT_FALL, course: "genetics", status: "queued" });
      const user = userEvent.setup();
      setup(["/tmp/old.pdf"], [check("/tmp/old.pdf", { status: "contains_old" })]);
      await openDialog(user);
      const row = rowOf("old.pdf");
      expect(within(row).getByRole("radio", { name: "Update" })).toBeEnabled();
      expect(within(row).getByRole("radio", { name: "Update" })).toHaveAttribute("aria-checked", "true");
      expect(within(row).getByRole("radio", { name: "Replace" })).toBeDisabled();
      expect(within(row).getByText("Wait for the running job to finish")).toBeInTheDocument();
    });

    it("a job in another library disables nothing", async () => {
      useJobStore.getState().start("job-3", { isUpdate: true, root: "/mock/other-library", course: COURSE, status: "running" });
      const user = userEvent.setup();
      setup(["/tmp/old.pdf"], [check("/tmp/old.pdf", { status: "contains_old" })]);
      await openDialog(user);
      const row = rowOf("old.pdf");
      expect(within(row).getByRole("radio", { name: "Update" })).toBeEnabled();
      expect(within(row).getByRole("radio", { name: "Replace" })).toBeEnabled();
    });

    it("re-enables Update when the job ends while the dialog is open", async () => {
      useJobStore.getState().start("job-4", { isUpdate: true, root: FIXTURE_ROOT_FALL, course: COURSE, status: "running" });
      const user = userEvent.setup();
      setup(["/tmp/old.pdf"], [check("/tmp/old.pdf", { status: "contains_old" })]);
      await openDialog(user);
      expect(within(rowOf("old.pdf")).getByRole("radio", { name: "Update" })).toBeDisabled();
      useJobStore
        .getState()
        .finish({ job_id: "job-4", status: "succeeded", summary: null, operation: "update", root: FIXTURE_ROOT_FALL });
      await waitFor(() => expect(within(rowOf("old.pdf")).getByRole("radio", { name: "Update" })).toBeEnabled());
    });

    it("disables Replace for a file with more than one lecture and says to delete the extra lecture's file", async () => {
      const user = userEvent.setup();
      setup(["/tmp/split.pdf"], [
        check("/tmp/split.pdf", {
          status: "contains_old",
          lectures: [
            { digest_file: "digests/2026-09-01.md", title: "Cell Respiration" },
            { digest_file: "digests/2026-09-08.md", title: "Membranes" },
          ],
        }),
      ]);
      await openDialog(user);
      const row = rowOf("split.pdf");
      expect(within(row).getByRole("radio", { name: "Replace" })).toBeDisabled();
      expect(
        within(row).getByText("This file has more than one lecture. Delete the extra lecture's file first"),
      ).toBeInTheDocument();
      expect(within(row).getByText("Cell Respiration, Membranes")).toBeInTheDocument();
      expect(within(row).getByRole("radio", { name: "Update" })).toBeEnabled();
    });

    it("a row whose lecture's digest file is gone shows the file name and a disabled Replace with its hint", async () => {
      const user = userEvent.setup();
      setup(["/tmp/gone.pdf"], [check("/tmp/gone.pdf", { status: "contains_old", lectures: [] })]);
      await openDialog(user);
      const row = rowOf("gone.pdf");
      expect(within(row).getByText("gone.pdf")).toBeInTheDocument();
      expect(within(row).getByRole("radio", { name: "Replace" })).toBeDisabled();
      expect(within(row).getByText("Its lecture's digest file is gone. Update rebuilds it.")).toBeInTheDocument();
      // Update rebuilds it.
      expect(within(row).getByRole("radio", { name: "Update" })).toBeEnabled();
    });
  });

  describe("when the check fails or the library has an SSH worker", () => {
    it("a failed classify_import imports nothing and says so", async () => {
      const user = userEvent.setup();
      setup(["/tmp/old.pdf"], new Error("worker server exited"));
      await user.click(screen.getByRole("button", { name: "Add files" }));
      await waitFor(() => expect(toast.error).toHaveBeenCalled());
      expect(toast.error).toHaveBeenCalledWith("Couldn't check these files. Nothing was imported.", {
        description: "worker server exited",
      });
      expect(getMockIpcLog()).not.toContain("import_sources");
      expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    });

    it("an answer that is not a list is a failed check too", async () => {
      const user = userEvent.setup();
      setup(["/tmp/old.pdf"], [], { classify_import: () => null });
      await user.click(screen.getByRole("button", { name: "Add files" }));
      await waitFor(() => expect(toast.error).toHaveBeenCalled());
      expect(toast.error).toHaveBeenCalledWith("Couldn't check these files. Nothing was imported.", {
        description: "The worker's answer was not a list of files.",
      });
      expect(getMockIpcLog()).not.toContain("import_sources");
    });

    it("no dialog and no classify_import for a library with an SSH worker: the import goes on as before", async () => {
      const user = userEvent.setup();
      const remote = settingsWithWorker("w-ssh", [SSH_WORKER]);
      setup(["/tmp/old.pdf"], [check("/tmp/old.pdf")], {}, remote);
      await user.click(screen.getByRole("button", { name: "Add files" }));
      await waitFor(() => expect(importCall()).toBeDefined());
      expect(getMockIpcLog()).not.toContain("classify_import");
      expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
      expect(importCall()?.choices).toBeUndefined();
    });

    it("before the settings have loaded, an SSH library is not taken for a local one: no classify_import, the import goes on as before", async () => {
      const user = userEvent.setup();
      const remote = settingsWithWorker("w-ssh", [SSH_WORKER]);
      clearMockIpcLog();
      // Not seeded: the settings are still on their way when "+ Add files" is clicked.
      renderWithProviders(<Harness />, {
        fixtures: {
          "plugin:dialog|open": () => ["/tmp/old.pdf"],
          get_settings: () => new Promise((resolve) => setTimeout(() => resolve(remote), 150)),
          classify_import: () => [check("/tmp/old.pdf")],
          import_sources: () => ["old.pdf"],
          plan_update: () => CHANGED_PLAN,
          get_knowledge_settings: () => KNOWLEDGE_SETTINGS,
        },
      });
      await user.click(screen.getByRole("button", { name: "Add files" }));
      await waitFor(() => expect(importCall()).toBeDefined());
      expect(getMockIpcLog()).not.toContain("classify_import");
      expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
      expect(importCall()?.choices).toBeUndefined();
    });

    describe("when the settings can't be had at all (C152)", () => {
      /** Renders with `get_settings` failing: the library's worker is not known. */
      function setupWithoutSettings(fixtures: Fixtures) {
        clearMockIpcLog();
        return renderWithProviders(<Harness />, {
          fixtures: {
            "plugin:dialog|open": () => ["/tmp/old.pdf"],
            get_settings: () => {
              throw new Error("settings unreadable");
            },
            plan_update: () => CHANGED_PLAN,
            get_knowledge_settings: () => KNOWLEDGE_SETTINGS,
            ...fixtures,
          },
        });
      }

      it("still checks the files, and asks about a clash instead of importing a second copy", async () => {
        const user = userEvent.setup();
        setupWithoutSettings({ classify_import: () => [check("/tmp/old.pdf")] });
        await openDialog(user);
        expect(getMockIpcLog()).toContain("classify_import");
        expect(getMockIpcLog()).not.toContain("import_sources");
      });

      it("imports nothing when the check is refused, as an SSH library refuses it", async () => {
        const user = userEvent.setup();
        setupWithoutSettings({
          classify_import: () => {
            throw "Not available with a remote worker yet";
          },
        });
        await user.click(screen.getByRole("button", { name: "Add files" }));
        await waitFor(() => expect(toast.error).toHaveBeenCalled());
        expect(toast.error).toHaveBeenCalledWith("Couldn't check these files. Nothing was imported.", {
          description: "Not available with a remote worker yet",
        });
        expect(getMockIpcLog()).not.toContain("import_sources");
      });
    });

    it("a worker id that names no worker counts as local, as Rust has it: the files are checked, and the library is remote once a worker has that id (C153)", async () => {
      const user = userEvent.setup();
      const { queryClient } = setup(["/tmp/old.pdf"], [check("/tmp/old.pdf")], {}, settingsWithWorker("ghost", []));
      await openDialog(user);
      expect(getMockIpcLog()).toContain("classify_import");
      await user.click(screen.getByRole("button", { name: "Cancel" }));
      await waitFor(() => expect(screen.queryByRole("dialog")).not.toBeInTheDocument());

      // The worker the id names is added: the same library is now remote, and the import goes on.
      clearMockIpcLog();
      queryClient.setQueryData(qk.settings(), settingsWithWorker("ghost", [{ ...SSH_WORKER, id: "ghost" }]));
      await user.click(screen.getByRole("button", { name: "Add files" }));
      await waitFor(() => expect(importCall()).toBeDefined());
      expect(getMockIpcLog()).not.toContain("classify_import");
    });

    it("a local worker id of null counts as a local worker", async () => {
      const user = userEvent.setup();
      const local = settingsWithWorker(null, [SSH_WORKER]);
      setup(["/tmp/old.pdf"], [check("/tmp/old.pdf")], {}, local);
      await openDialog(user);
      expect(getMockIpcLog()).toContain("classify_import");
    });
  });

  it("when import_sources is refused the user sees the refusal as it is worded", async () => {
    const user = userEvent.setup();
    setup(["/tmp/old.pdf"], [check("/tmp/old.pdf")], {
      import_sources: () => {
        throw "A job is running in this class. Try again when it finishes.";
      },
    });
    await openDialog(user);
    await user.click(screen.getByRole("button", { name: "Import" }));
    await waitFor(() => expect(toast.error).toHaveBeenCalled());
    expect(toast.error).toHaveBeenCalledWith("A job is running in this class. Try again when it finishes.");
    expect(getMockIpcLog()).not.toContain("replace_lecture");
  });
});
