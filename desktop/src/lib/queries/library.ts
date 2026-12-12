import { useMutation, useQueries, useQuery, useQueryClient, type QueryClient } from "@tanstack/react-query";
import { toast } from "sonner";

import type { DigestInfo, ImportChoice, ReplaceLectureResult } from "~/domain/types";
import { canUseDesktopIpc } from "~/domain/tauri";
import { presentUpdatePlanAfterImport, suppressWatch } from "~/lib/events";
import { errorMessage, invoke, libraryShow, replaceLecture } from "~/lib/ipc";
import { qk } from "~/lib/queries/keys";
import { holdStudyWritesForLecture } from "~/lib/study-writes";

export function fetchCourses(root: string) {
  return invoke<string[]>("list_courses", { root });
}

export function useLibrary(root: string | null) {
  return useQuery({
    queryKey: qk.library(root ?? ""),
    enabled: Boolean(root) && canUseDesktopIpc(),
    queryFn: () => libraryShow(root!),
  });
}

export function useCourses(root: string | null) {
  return useQuery({
    queryKey: qk.courses(root ?? ""),
    enabled: Boolean(root) && canUseDesktopIpc(),
    queryFn: () => fetchCourses(root!),
  });
}

export function useDigests(root: string | null, course: string | null) {
  return useQuery({
    queryKey: qk.digests(root ?? "", course ?? ""),
    enabled: Boolean(root && course) && canUseDesktopIpc(),
    queryFn: () =>
      invoke<DigestInfo[]>("list_digests", { root: root!, course: course! }),
  });
}

/** Stable, so `useQueries` memoizes the joined list until one class's digests change. */
function joinDigestLists(results: { data?: DigestInfo[] }[]): DigestInfo[] {
  return results.flatMap((result) => result.data ?? []);
}

/** Every class's digests in one list (paths are course-prefixed), for a library-wide Ask. */
export function useLibraryDigests(root: string | null): DigestInfo[] {
  const courses = useCourses(root);
  return useQueries({
    queries: (courses.data ?? []).map((course) => ({
      queryKey: qk.digests(root ?? "", course),
      enabled: Boolean(root) && canUseDesktopIpc(),
      queryFn: () => invoke<DigestInfo[]>("list_digests", { root: root!, course }),
    })),
    combine: joinDigestLists,
  });
}

export function useCreateCourseMutation(root: string | null) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (name: string) =>
      invoke<string>("create_course", { root: root!, name }),
    // Awaited: the caller navigates to the new class right after, and the class route must find
    // it in the refreshed list of this library, not conclude it is missing.
    onSuccess: async () => {
      if (root) {
        await queryClient.invalidateQueries({ queryKey: qk.courses(root) });
      }
    },
  });
}

export type ImportSourcesInput = {
  /**
   * The library the files were picked for, as the ask named it. It may not be the one on screen
   * when the import runs, and the import and every reset go to the one the user was asked about.
   */
  root: string;
  course: string;
  paths: string[];
  /**
   * What to do with each clashing file, by picked path (RFC I6). Absent, the import goes on as it
   * always did and a clashing file is kept as a second file.
   */
  choices?: Record<string, ImportChoice>;
  /**
   * Lectures the user confirmed to replace, each with the name of the picked file: a lecture is
   * reset once the import has stored that file over its source, and not when it didn't (D18).
   */
  replaces?: { digest: string; title: string; name: string }[];
};

/** The toast for a Replace whose file was stored but whose lecture was not reset (Q22). */
export const REPLACE_NOT_RESET_MESSAGE =
  "The file was imported but the lecture wasn't reset. Open the update review to finish.";

/**
 * Reset a lecture for Replace (D18), the one way every Replace does it: the study writes still
 * waiting for the lecture are held back first, or they would land on the reset lecture (C73), the
 * watcher is held off, then `replace_lecture` removes its reading state, cards, questions and
 * progress and flags the source for a rebuild, and every view of what it removed is marked stale.
 * The held writes are let go once the lecture is reset, and put back in the queue to be sent when
 * it is not. Rejects with what the command rejected with (a plain string to show, not parse);
 * then nothing was reset and no view is marked.
 */
export async function replaceLectureSafely(
  queryClient: QueryClient,
  root: string,
  course: string,
  digest: string,
): Promise<ReplaceLectureResult> {
  const held = await holdStudyWritesForLecture(root, course, digest);
  suppressWatch(5000);
  let result: ReplaceLectureResult;
  try {
    result = await replaceLecture(root, course, digest);
  } catch (error) {
    held.release();
    throw error;
  }
  try {
    held.discard();
  } catch {
    // The hold is dropped before its copy is stored, so a refused storage write leaves only a stale
    // held copy, which the next start drops by writeId. The lecture is reset: say so (C160).
  }
  const stale: (readonly unknown[])[] = [
    qk.readingState(root),
    ["studyJson", root, course],
    qk.quizProgress(root, course),
    qk.digestStats(root, course),
    qk.courseStats(root, course),
    qk.courseOverview(root, course),
    qk.todayRoot(root),
    ["search", root],
  ];
  for (const queryKey of stale) {
    void queryClient.invalidateQueries({ queryKey });
  }
  return result;
}

/** A picked file's name: the last part of its path, in the spelling it has. */
function storedName(entry: string): string {
  return entry.split(/[\\/]/).pop() ?? entry;
}

/**
 * The toast for a Replace whose file was stored but whose lecture the source check could not tie
 * to it (C155): `list_digests` names one source per lecture, so a lecture made from more than one
 * file can't be confirmed either way. It says nothing about the source having changed.
 */
export function replaceNotConfirmedMessage(name: string, title: string): string {
  return `${name} was imported, but ${title} wasn't reset because Arbor couldn't confirm it's that lecture's file. Review the update to rebuild it.`;
}

/**
 * The source each lecture of a class is made from as `list_digests` has it now, by the lecture's
 * course-prefixed path. Rejects when the list can't be had.
 */
async function lectureSources(root: string, course: string): Promise<Map<string, string | null>> {
  const listed = await invoke<DigestInfo[]>("list_digests", { root, course });
  return new Map(listed.map((row) => [row.path, row.source_path ?? null]));
}

/**
 * The lectures a source made, as `list_digests` has them now: those whose source is this file,
 * named from the library root as a plan item names it. The update review's Replace finds the
 * lecture to reset here (RFC I8): a plan item carries only how many lectures its source has.
 * Rejects when the list can't be had.
 */
export async function lecturesOfSource(
  root: string,
  course: string,
  sourcePath: string,
): Promise<{ digest: string; title: string }[]> {
  const listed = await invoke<DigestInfo[]>("list_digests", { root, course });
  return listed
    .filter((row) => row.source_path === sourcePath && row.path.startsWith(`${course}/`))
    .map((row) => ({ digest: row.path.slice(course.length + 1), title: row.title }));
}

export function useImportSourcesMutation() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: async (input: ImportSourcesInput) => {
      const { root, course } = input;
      suppressWatch(5000);
      const imported = await invoke<string[]>("import_sources", {
        root,
        course,
        paths: input.paths,
        ...(input.choices && Object.keys(input.choices).length > 0 ? { choices: input.choices } : {}),
      });
      // A name in the answer is not proof that the file went over the lecture's source: Rust lists
      // the same name when the clash was gone by import time (a sync or a rename moved the source)
      // and copied the file in as a new file. So a lecture is reset only if the names say the
      // import stored the file (Rust leaves a file alone whose bytes match by now, and keeps one
      // beside another) and the lecture's source is exactly that stored file (C147). The
      // comparison with the picked name is without case, as Rust's clash check is, but the one
      // with the lecture's source is not: Rust answers with the stored file's own spelling, and
      // with sources that differ only by case in a class it overwrites the exact spelling, so a
      // source of another spelling was not written over (C154). A name that a picked file with no
      // choice also carries is the class's own stored file imported in place, which Rust lists
      // under that name and lets take it first; the name can't be told to come from the replacing
      // file, so that lecture is left for the update review.
      // Rust answers each stored file by its bare name, which on Linux and macOS may hold a `\` (C157).
      const stored = imported;
      const inPlace = new Set(
        input.paths
          .filter((path) => input.choices?.[path] === undefined)
          .map((path) => storedName(path).toLowerCase()),
      );
      const toReset = new Map<string, { name: string; title: string; spellings: string[] }>();
      for (const { digest, title, name } of input.replaces ?? []) {
        const key = name.toLowerCase();
        const spellings = stored.filter((entry) => entry.toLowerCase() === key);
        if (spellings.length > 0 && !inPlace.has(key) && !toReset.has(digest)) {
          toReset.set(digest, { name, title, spellings });
        }
      }
      if (toReset.size > 0) {
        const sources = await lectureSources(root, course).catch((error: unknown) => error);
        for (const [digest, { name, title, spellings }] of toReset) {
          // A failure is a toast, not a failed import: the file is stored and the update review finishes the Replace.
          try {
            if (!(sources instanceof Map)) {
              throw sources;
            }
            const source = sources.get(`${course}/${digest}`);
            if (!spellings.some((spelling) => source === `${course}/${spelling}`)) {
              toast.error(replaceNotConfirmedMessage(name, title));
              continue;
            }
            await replaceLectureSafely(queryClient, root, course, digest);
          } catch (error) {
            toast.error(REPLACE_NOT_RESET_MESSAGE, { description: errorMessage(error) });
          }
        }
      }
      return imported;
    },
    onSuccess: async (imported, { root }) => {
      if (imported.length > 0) {
        toast.success(`Added ${imported.length} file(s)`);
      } else {
        toast.info("No new files were added.");
      }
      void queryClient.invalidateQueries({ queryKey: qk.courses(root) });
      await presentUpdatePlanAfterImport(root);
    },
  });
}

export type RenameLectureResult = {
  digest: string;
  title: string;
  source_path: string | null;
  source_renamed: boolean;
  commit: string | null;
  warning: string | null;
};

/**
 * Rename a lecture: its title and, when the lecture is the only one made from it, its source
 * file. The digest path stays put, so nothing keyed on it (progress, chats, selection) moves.
 */
export function useRenameLectureMutation(root: string | null, course: string) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (input: { digest: string; title: string }) => {
      // The source file moves inside the class folder; that is not a new file to digest.
      suppressWatch(5000);
      return invoke<RenameLectureResult>("rename_lecture", {
        root: root!,
        course,
        digest: input.digest,
        title: input.title,
      });
    },
    onSuccess: (result) => {
      if (!root) {
        return;
      }
      if (result.warning) {
        toast.warning(`Renamed, but not committed yet: ${result.warning}`);
      }
      void queryClient.invalidateQueries({ queryKey: qk.digests(root, course) });
      void queryClient.invalidateQueries({ queryKey: qk.markdown(root, result.digest) });
      void queryClient.invalidateQueries({ queryKey: qk.courseOverview(root, course) });
      void queryClient.invalidateQueries({ queryKey: ["search", root] });
    },
  });
}

export function useInitKnowledgeRepoMutation() {
  return useMutation({
    mutationFn: (path: string) => invoke<boolean>("init_knowledge_repo", { path }),
  });
}

export function useInitArborDbMutation(root: string | null) {
  return useMutation({
    mutationFn: () => invoke("init_arbor_db", { root: root! }),
  });
}

export function useLibrarySetMembersMutation(root: string | null) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (members: { email: string; role: string }[]) =>
      invoke("library_set_members", { root: root!, members }),
    onSuccess: () => {
      if (root) {
        void queryClient.invalidateQueries({ queryKey: qk.library(root) });
      }
    },
  });
}

export function useLibrarySetProviderMutation(root: string | null) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (input: { id: string; model: string } | { clear: true }) => {
      if ("clear" in input) {
        return invoke("library_set_provider", {
          root: root!,
          id: null,
          model: null,
          clear: true,
        });
      }
      return invoke("library_set_provider", {
        root: root!,
        id: input.id,
        model: input.model,
        clear: false,
      });
    },
    onSuccess: () => {
      if (root) {
        void queryClient.invalidateQueries({ queryKey: qk.library(root) });
        void queryClient.invalidateQueries({ queryKey: ["models", root] });
        void queryClient.invalidateQueries({ queryKey: ["models"] });
      }
    },
  });
}

export function useCreateSharedLibraryMutation() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (input: { root: string; name: string | null }) =>
      invoke<{ name: string }>("create_shared_library", input),
    onSuccess: (_data, vars) => {
      void queryClient.invalidateQueries({ queryKey: qk.settings() });
      void queryClient.invalidateQueries({ queryKey: qk.library(vars.root) });
    },
  });
}

export function useJoinLibraryMutation() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (input: { url: string; dest: string }) =>
      invoke("join_library", input),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: qk.settings() });
    },
  });
}

export function useReindexKnowledgeMutation(root: string | null) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: () => invoke<{ documents: number }>("reindex_knowledge", { root: root! }),
    onSuccess: () => {
      if (root) {
        void queryClient.invalidateQueries({ queryKey: ["search", root] });
      }
    },
  });
}

export function useStartFolderWatchMutation() {
  return useMutation({
    mutationFn: (root: string) => invoke("start_folder_watch", { root }),
  });
}

export function useSetProviderSecretMutation() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (input: { providerId: string; secret: string }) =>
      invoke("set_provider_secret", input),
    onSuccess: (_data, vars) => {
      void queryClient.invalidateQueries({ queryKey: qk.providerSecret(vars.providerId) });
    },
  });
}

export function useClearProviderSecretMutation() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (providerId: string) => invoke("clear_provider_secret", { providerId }),
    onSuccess: (_data, providerId) => {
      void queryClient.invalidateQueries({ queryKey: qk.providerSecret(providerId) });
    },
  });
}
