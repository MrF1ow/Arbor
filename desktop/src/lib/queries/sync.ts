import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useEffect } from "react";

import { isSyncDeferred } from "~/domain/sync";
import type {
  SyncConflictSession,
  SyncNowResult,
  SyncShowResult,
  SyncWorkerResult,
} from "~/domain/types";
import { reloadLibraryAfterSync } from "~/lib/library-reload";
import { invoke, type SyncStateRow } from "~/lib/ipc";
import { qk } from "~/lib/queries/keys";
import { useSyncUiStore } from "~/stores/sync-ui-store";

export function useSyncState(root: string | null) {
  return useQuery({
    queryKey: qk.sync(root ?? ""),
    enabled: Boolean(root),
    queryFn: () => invoke<SyncShowResult>("sync_show", { root: root! }),
  });
}

/** Query key of `sync_states`; the key registry (keys.ts) is not part of this change's scope. */
export const SYNC_STATES_KEY = ["syncStates"] as const;

/**
 * Read `sync_states` into the sync UI store: at app start (the startup `arbor://sync-state`
 * event is sent before the webview listens), when the library on screen changes, and when the
 * window gains focus. Later changes arrive as `arbor://sync-state` events.
 */
export function useSyncStatesSync(activeRoot: string | null) {
  const states = useQuery({
    queryKey: [...SYNC_STATES_KEY, activeRoot ?? ""],
    queryFn: async () => {
      // Note where the event count stood before asking: an `arbor://sync-state` that arrives
      // while the answer is on its way is newer than the answer and must not be undone by it.
      const readStartedAt = useSyncUiStore.getState().syncSeq;
      return { rows: await invoke<SyncStateRow[]>("sync_states"), readStartedAt };
    },
    refetchOnWindowFocus: "always",
    staleTime: 0,
  });
  useEffect(() => {
    if (states.data) {
      useSyncUiStore.getState().setSyncStates(states.data.rows, states.data.readStartedAt);
    }
  }, [states.data, states.dataUpdatedAt]);
}

export function useSyncConflict(root: string | null) {
  const open = useSyncUiStore((s) => root !== null && s.syncConflictRoot === root);
  return useQuery({
    queryKey: qk.syncConflict(root ?? ""),
    enabled: Boolean(root) && open,
    queryFn: () => invoke<SyncConflictSession>("read_sync_conflict", { root: root! }),
  });
}

export function useSyncSetRemoteMutation(root: string | null) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (url: string) =>
      invoke<{ remote: string }>("sync_set_remote", { root: root!, url }),
    onSuccess: () => {
      if (root) {
        void queryClient.invalidateQueries({ queryKey: qk.sync(root) });
      }
    },
  });
}

export function useSyncSetSharedMutation(root: string | null) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (shared: boolean) =>
      invoke("sync_set_shared", { root: root!, shared }),
    onSuccess: () => {
      if (root) {
        void queryClient.invalidateQueries({ queryKey: qk.sync(root) });
      }
    },
  });
}

export function useSyncNowMutation(root: string | null, course: string | null = null) {
  const queryClient = useQueryClient();
  return useMutation({
    // Note where the event count stood when Sync now was sent: an `arbor://sync-state` for this
    // library that arrives while the answer is on its way is newer than the answer.
    onMutate: () => ({ sentAt: useSyncUiStore.getState().syncSeq }),
    mutationFn: () => invoke<SyncNowResult>("sync_now", { root: root! }),
    onSuccess: (result, _variables, context) => {
      if (!root) {
        return;
      }
      if (isSyncDeferred(result)) {
        // The library's jobs were still running: the sync is owed and nothing was synced. Rust
        // announces the queued state itself, so when a sync-state event for this library came
        // in meanwhile (the owed sync may even have run and gone idle already), it is newer
        // than this answer and stays.
        const touchedAt = useSyncUiStore.getState().syncTouchedAt[root] ?? 0;
        if (touchedAt <= (context?.sentAt ?? 0)) {
          useSyncUiStore.getState().setSyncState(root, "queued", result.running);
        }
        return;
      }
      void queryClient.invalidateQueries({ queryKey: qk.sync(root) });
      if (!result.ok && result.action === "conflict") {
        useSyncUiStore.getState().openSyncConflict(root);
        void queryClient.invalidateQueries({ queryKey: qk.syncConflict(root) });
        return;
      }
      if (result.ok && result.head_changed) {
        reloadLibraryAfterSync(queryClient, root, course);
      }
    },
  });
}

export function useSyncContinueMutation(root: string | null, course: string | null = null) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: () => invoke<SyncWorkerResult>("sync_continue", { root: root! }),
    onSuccess: (result) => {
      if (!root) {
        return;
      }
      void queryClient.invalidateQueries({ queryKey: qk.sync(root) });
      void queryClient.invalidateQueries({ queryKey: qk.syncConflict(root) });
      if (!result.ok && result.action === "conflict") {
        useSyncUiStore.getState().openSyncConflict(root);
        return;
      }
      if (result.ok && result.head_changed) {
        reloadLibraryAfterSync(queryClient, root, course);
      }
    },
  });
}

/** Abort a held conflict: local commits stay, the library's jobs resume (Q40). */
export function useSyncAbortMutation(root: string | null) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: () => invoke<{ ok: boolean; action: string }>("sync_abort", { root: root! }),
    onSuccess: () => {
      if (!root) {
        return;
      }
      void queryClient.invalidateQueries({ queryKey: qk.sync(root) });
      void queryClient.invalidateQueries({ queryKey: qk.syncConflict(root) });
    },
  });
}

export function useSyncResolveMutation(root: string | null) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (input: Record<string, unknown>) =>
      invoke("sync_resolve", { root: root!, ...input }),
    onSuccess: () => {
      if (root) {
        void queryClient.invalidateQueries({ queryKey: qk.syncConflict(root) });
      }
    },
  });
}
