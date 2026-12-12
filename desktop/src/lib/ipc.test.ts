import { afterEach, describe, expect, it } from "vitest";
import { mockIPC } from "@tauri-apps/api/mocks";
import { clearTauriMocks } from "~/test/mock-ipc";

import { TAURI_UNAVAILABLE } from "~/domain/tauri";
import type { Command } from "~/lib/ipc";
import {
  applyAutoNames,
  classifyImport,
  invoke,
  keepProgress,
  openDialog,
  replaceLecture,
  splitSource,
} from "~/lib/ipc";
import ipcSource from "~/lib/ipc.ts?raw";

describe("ipc", () => {
  afterEach(() => {
    clearTauriMocks();
  });

  it("preserves error messages verbatim", async () => {
    mockIPC(() => {
      throw "worker server exited";
    });
    await expect(invoke("get_settings")).rejects.toThrow("worker server exited");
  });

  it("rejects outside Tauri", async () => {
    clearTauriMocks();
    await expect(invoke("get_settings")).rejects.toThrow(TAURI_UNAVAILABLE);
  });

  it("starts a folder picker in the home folder", async () => {
    const calls: { cmd: string; args: unknown }[] = [];
    mockIPC((cmd, args) => {
      calls.push({ cmd, args });
      if (cmd === "plugin:path|resolve_directory") {
        return "/home/student";
      }
      if (cmd === "plugin:dialog|open") {
        return "/home/student/Knowledge";
      }
      return null;
    });
    await expect(openDialog({ directory: true, multiple: false })).resolves.toBe(
      "/home/student/Knowledge",
    );
    const open = calls.find((c) => c.cmd === "plugin:dialog|open");
    expect(open?.args).toMatchObject({
      options: { directory: true, multiple: false, defaultPath: "/home/student" },
    });
  });

  it("keeps an explicit start folder and leaves file pickers alone", async () => {
    const opens: unknown[] = [];
    mockIPC((cmd, args) => {
      if (cmd === "plugin:path|resolve_directory") {
        throw new Error("home folder should not be resolved");
      }
      if (cmd === "plugin:dialog|open") {
        opens.push(args);
      }
      return null;
    });
    await openDialog({ directory: true, defaultPath: "/srv/notes" });
    await openDialog({ multiple: true });
    expect(opens[0]).toMatchObject({ options: { defaultPath: "/srv/notes" } });
    expect((opens[1] as { options: object }).options).not.toHaveProperty("defaultPath");
  });

  it("still opens the folder picker when the home folder can't be resolved", async () => {
    const opens: unknown[] = [];
    mockIPC((cmd, args) => {
      if (cmd === "plugin:path|resolve_directory") {
        throw new Error("no home");
      }
      if (cmd === "plugin:dialog|open") {
        opens.push(args);
      }
      return null;
    });
    await openDialog({ directory: true });
    expect((opens[0] as { options: object }).options).not.toHaveProperty("defaultPath");
  });

  it("sends the import and lecture commands their arguments by camelCase name and returns their results", async () => {
    const calls: { cmd: string; args: unknown }[] = [];
    mockIPC((cmd, args) => {
      calls.push({ cmd, args });
      switch (cmd) {
        case "classify_import":
          return [];
        case "replace_lecture":
          return { digest_file: "digests/2026-09-01.md", removed: { cards: 3, questions: 2, nodes: 1, progress: 4 } };
        case "split_source":
          return { from: "Bio/notes.pdf", to: "Bio/notes-2.pdf" };
        case "apply_auto_names":
          return { moves: [{ from: "Bio/notes-2.pdf", to: "Bio/Cell Respiration.pdf" }], failures: [] };
        default:
          return null;
      }
    });
    await expect(classifyImport("/lib", "Bio", ["/tmp/a.pdf"], "Unit 2")).resolves.toEqual([]);
    await expect(replaceLecture("/lib", "Bio", "digests/2026-09-01.md")).resolves.toEqual({
      digest_file: "digests/2026-09-01.md",
      removed: { cards: 3, questions: 2, nodes: 1, progress: 4 },
    });
    await expect(splitSource("/lib", "Bio", "Bio/notes.pdf")).resolves.toEqual({
      from: "Bio/notes.pdf",
      to: "Bio/notes-2.pdf",
    });
    await expect(keepProgress("/lib", "Bio", "Bio/notes.pdf")).resolves.toBeUndefined();
    await expect(applyAutoNames("/lib")).resolves.toEqual({
      moves: [{ from: "Bio/notes-2.pdf", to: "Bio/Cell Respiration.pdf" }],
      failures: [],
    });
    expect(calls).toEqual([
      { cmd: "classify_import", args: { root: "/lib", course: "Bio", paths: ["/tmp/a.pdf"], subfolder: "Unit 2" } },
      { cmd: "replace_lecture", args: { root: "/lib", course: "Bio", digest: "digests/2026-09-01.md" } },
      { cmd: "split_source", args: { root: "/lib", course: "Bio", path: "Bio/notes.pdf" } },
      { cmd: "keep_progress", args: { root: "/lib", course: "Bio", path: "Bio/notes.pdf" } },
      { cmd: "apply_auto_names", args: { root: "/lib" } },
    ]);
  });

  it("leaves the subfolder out of classify_import when there is none", async () => {
    const calls: { cmd: string; args: unknown }[] = [];
    mockIPC((cmd, args) => {
      calls.push({ cmd, args });
      return [];
    });
    await classifyImport("/lib", "Bio", ["/tmp/a.pdf"]);
    expect(calls[0]?.args).toEqual({ root: "/lib", course: "Bio", paths: ["/tmp/a.pdf"] });
  });

  it("keeps the Command inventory doc comment directly above the union", () => {
    expect(ipcSource).toContain(
      "/** IPC commands the 0.6 UI may invoke (0.5.2 inventory; `list_providers` excluded). */\nexport type Command =",
    );
  });
});

// Compile-time guard: list_providers must not be a Command.
type ExpectExcluded = "list_providers" extends Command ? true : false;
const _listProvidersExcluded: ExpectExcluded = false;
void _listProvidersExcluded;
