import { useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { toast } from "sonner";
import { create } from "zustand";

import type { ImportCheck, ImportChoice, Settings } from "~/domain/types";
import { classifyImport, errorMessage, openDialog } from "~/lib/ipc";
import { qk } from "~/lib/queries/keys";
import { useImportSourcesMutation } from "~/lib/queries/library";
import { useSettings } from "~/lib/queries/settings";

export const CHECK_FAILED_MESSAGE = "Couldn't check these files. Nothing was imported.";

/** The files whose names clash with a source already in the class, as `classify_import` found them. */
export type ClashRequest = {
  root: string;
  course: string;
  /** Only the rows with `clash: true`. */
  checks: ImportCheck[];
  /**
   * Lower-case names of files picked from the class's own folder that share a clashing row's name.
   * Rust imports such a file in place and gives it its name first, so no other file of that name
   * may overwrite it (F138).
   */
  inPlaceNames?: string[];
};

/**
 * What the user confirmed: a choice for every clashing file, and the lectures to reset after the
 * import, each with the name of the file that replaces it.
 */
export type ClashDecision = {
  choices: Record<string, ImportChoice>;
  replaces: { digest: string; title: string; name: string }[];
};

type Pending = { request: ClashRequest; resolve: (decision: ClashDecision | null) => void };

/**
 * The question the clash dialog is to show. It lives here, not in the dialog, so the dialog can
 * be loaded on demand while the code that asks stays small.
 */
export const useImportClashStore = create<{ pending: Pending | null }>(() => ({ pending: null }));

let dialogsMounted = 0;

export const NO_DIALOG_MESSAGE = "The question about these files couldn't be shown. Nothing was imported.";

/** Cancel a question no dialog is there to show, and say why nothing was imported. */
function settleWithoutDialog(pending: Pending) {
  if (useImportClashStore.getState().pending === pending) {
    settleImportClash(null);
    toast.error(NO_DIALOG_MESSAGE);
  }
}

/**
 * A mounted `<ImportClashDialog />` says so here, and takes it back when it unmounts: then an
 * open question is answered with a cancel, not left waiting for a dialog that is gone. Not at
 * once: React's StrictMode mounts, unmounts and mounts a component again in development, so the
 * question is cancelled only if no dialog has registered again a tick later.
 */
export function registerImportClashDialog(): () => void {
  dialogsMounted += 1;
  return () => {
    dialogsMounted -= 1;
    const open = useImportClashStore.getState().pending;
    if (dialogsMounted === 0 && open) {
      setTimeout(() => {
        if (dialogsMounted === 0) {
          settleWithoutDialog(open);
        }
      }, 0);
    }
  };
}

/**
 * How long a question waits for a dialog that is not mounted yet. The shell loads the dialog on
 * demand, so one asked in the first moments of the app finds it still on its way; the answer is
 * a cancel only when none turns up.
 */
export const DIALOG_WAIT_MS = 1500;

/**
 * Ask the user what to do with each clashing file (RFC I7). Resolves with their decision, or
 * null when they cancel, or when no dialog is mounted to ask them: then nothing is imported, and
 * a toast says the question couldn't be shown.
 */
export function askImportClash(request: ClashRequest): Promise<ClashDecision | null> {
  return new Promise((resolve) => {
    useImportClashStore.getState().pending?.resolve(null);
    const pending: Pending = { request, resolve };
    useImportClashStore.setState({ pending });
    if (dialogsMounted === 0) {
      setTimeout(() => {
        if (dialogsMounted === 0) {
          settleWithoutDialog(pending);
        }
      }, DIALOG_WAIT_MS);
    }
  });
}

/** Answer the open question, and close the dialog. */
export function settleImportClash(decision: ClashDecision | null) {
  const { pending } = useImportClashStore.getState();
  useImportClashStore.setState({ pending: null });
  pending?.resolve(decision);
}

/** Answer any open question with a cancel; tests call it between cases. */
export function resetImportClashForTests() {
  settleImportClash(null);
}

/** The shape `classify_import` answers with for each picked file (RFC I4). */
function isImportCheck(row: unknown): row is ImportCheck {
  if (typeof row !== "object" || row === null) {
    return false;
  }
  const check = row as Record<string, unknown>;
  const count = (value: unknown) => value === null || typeof value === "number";
  return (
    typeof check.path === "string" &&
    typeof check.name === "string" &&
    typeof check.clash === "boolean" &&
    (check.status === null || typeof check.status === "string") &&
    count(check.old_pages) &&
    count(check.new_pages) &&
    Array.isArray(check.lectures) &&
    check.lectures.every(
      (lecture) =>
        typeof lecture === "object" &&
        lecture !== null &&
        typeof (lecture as Record<string, unknown>).digest_file === "string" &&
        typeof (lecture as Record<string, unknown>).title === "string",
    ) &&
    (check.error == null || typeof check.error === "string")
  );
}

/**
 * The library's worker runs over SSH when its entry in settings names a worker that exists
 * (Q155): a worker id that names none counts as local, as Rust's `root_is_remote` has it.
 */
function isRemoteLibrary(settings: Settings, root: string): boolean {
  const workerId = settings.knowledge_roots?.find((candidate) => candidate.path === root)?.worker_id;
  return workerId != null && Boolean(settings.workers?.some((worker) => worker.id === workerId));
}

/**
 * "+ Add files": pick lecture files and import them into the class. Files whose names match a
 * source already in the class first open the clash dialog (RFC I7): `classify_import` checks them,
 * the user chooses per file, and nothing is copied until they do. With an SSH worker, the import
 * goes on as it always did.
 */
export function useAddFiles(root: string | null, course: string) {
  const importSources = useImportSourcesMutation();
  const settings = useSettings();
  const queryClient = useQueryClient();
  const [asking, setAsking] = useState(false);

  /**
   * The settings as they are when the files are picked: the ones in hand, else the ones on their
   * way, else a fresh try. Undefined when they can't be had.
   */
  const settingsNow = async (): Promise<Settings | undefined> =>
    queryClient.getQueryData<Settings>(qk.settings()) ?? (await settings.refetch({ cancelRefetch: false })).data;

  /**
   * The clashing rows of the picked files, with the names of the files that are already in the
   * class folder and share one of theirs; null when the check failed, which has been said.
   */
  const clashesOf = async (
    root: string,
    paths: string[],
  ): Promise<{ clashes: ImportCheck[]; inPlaceNames: string[] } | null> => {
    try {
      const checks: unknown = await classifyImport(root, course, paths);
      if (!Array.isArray(checks)) {
        throw new Error("The worker's answer was not a list of files.");
      }
      if (!checks.every(isImportCheck)) {
        throw new Error("The worker's answer had a file the app couldn't read.");
      }
      const clashes = checks.filter((check) => check.clash);
      const clashNames = new Set(clashes.map((check) => check.name.toLowerCase()));
      const inPlaceNames = checks
        .filter((check) => !check.clash && clashNames.has(check.name.toLowerCase()))
        .map((check) => check.name.toLowerCase());
      return { clashes, inPlaceNames };
    } catch (error) {
      toast.error(CHECK_FAILED_MESSAGE, { description: errorMessage(error) });
      return null;
    }
  };

  const addFiles = async () => {
    if (!root) {
      return;
    }
    try {
      const picked = await openDialog({
        multiple: true,
        filters: [{ name: "Lecture files", extensions: ["pdf", "pptx", "docx"] }],
      });
      const paths = typeof picked === "string" ? [picked] : picked;
      if (!paths || paths.length === 0) {
        return;
      }
      // With an SSH worker the import goes on as it always did. Not knowing the worker, the files
      // are checked all the same: an SSH library refuses the check, which stops the import, where
      // an import with no choices would keep a clashing file as a second lecture (C152).
      const known = await settingsNow();
      if (known && isRemoteLibrary(known, root)) {
        await importSources.mutateAsync({ root, course, paths });
        return;
      }
      setAsking(true);
      const checked = await clashesOf(root, paths);
      if (!checked) {
        return;
      }
      if (checked.clashes.length === 0) {
        await importSources.mutateAsync({ root, course, paths });
        return;
      }
      const decision = await askImportClash({
        root,
        course,
        checks: checked.clashes,
        inPlaceNames: checked.inPlaceNames,
      });
      if (!decision) {
        return;
      }
      await importSources.mutateAsync({ root, course, paths, ...decision });
    } catch (error) {
      toast.error(errorMessage(error));
    } finally {
      setAsking(false);
    }
  };

  return { addFiles, busy: asking || importSources.isPending };
}
