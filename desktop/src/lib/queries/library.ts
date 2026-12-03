import { useMutation, useQueries, useQuery, useQueryClient } from "@tanstack/react-query";
import { toast } from "sonner";

import type { DigestInfo, LibraryShowResult } from "~/domain/types";
import { canUseDesktopIpc } from "~/domain/tauri";
import { presentUpdatePlanAfterImport, suppressWatch } from "~/lib/events";
import { invoke } from "~/lib/ipc";
import { qk } from "~/lib/queries/keys";

export function fetchCourses(root: string) {
  return invoke<string[]>("list_courses", { root });
}

export function useLibrary(root: string | null) {
  return useQuery({
    queryKey: qk.library(root ?? ""),
    enabled: Boolean(root) && canUseDesktopIpc(),
    queryFn: () => invoke<LibraryShowResult>("library_show", { root: root! }),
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

export function useImportSourcesMutation(root: string | null) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (input: { course: string; paths: string[] }) => {
      suppressWatch(5000);
      return invoke<string[]>("import_sources", {
        root: root!,
        course: input.course,
        paths: input.paths,
      });
    },
    onSuccess: async (imported) => {
      if (root) {
        toast.success(`Added ${imported.length} file(s)`);
        void queryClient.invalidateQueries({ queryKey: qk.courses(root) });
        await presentUpdatePlanAfterImport(root);
      }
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
