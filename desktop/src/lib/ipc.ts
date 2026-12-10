import { invoke as tauriInvoke } from "@tauri-apps/api/core";
import { listen as tauriListen } from "@tauri-apps/api/event";
import { homeDir } from "@tauri-apps/api/path";
import { confirm as tauriConfirm, open as tauriOpen } from "@tauri-apps/plugin-dialog";

import { hasTauriInvoke, TAURI_UNAVAILABLE } from "~/domain/tauri";

/** `start_chat` input added by the PR 138 backend: scope the answer to lectures, or focus on one passage. */
export type StartChatScope = {
  digests?: string[];
  focus?: { digest: string; heading: string | null; text: string };
};

/** `start_study_job` input added by the PR 138 backend: scope generation to lectures, or to a passage's text. */
export type StudyJobScope = {
  digests?: string[];
  fromText?: string;
  /** Flashcards or quiz for the whole class covering every topic: a pass per lecture plus a synthesis pass. */
  thorough?: boolean;
};

/** One library's sync state, as `sync_states` answers it and `arbor://sync-state` announces it. */
export type SyncStateRow = {
  root: string;
  state: "idle" | "queued" | "syncing" | "conflict";
  /** Jobs running in the library. */
  running: number;
};

/** IPC commands the 0.6 UI may invoke (0.5.2 inventory; `list_providers` excluded). */
export type Command =
  | "app_update_check"
  | "app_update_download"
  | "app_update_install"
  | "app_update_status"
  | "append_card"
  | "rename_lecture"
  | "append_chat_thread_lines"
  | "cancel_all_jobs"
  | "cancel_job"
  | "check_auth"
  | "create_chat_thread"
  | "delete_all_chat_threads"
  | "delete_chat_thread"
  | "clear_provider_secret"
  | "create_course"
  | "read_course_meta"
  | "set_course_meta"
  | "create_shared_library"
  | "get_job_events"
  | "get_knowledge_settings"
  | "get_settings"
  | "import_sources"
  | "init_arbor_db"
  | "init_knowledge_repo"
  | "join_library"
  | "library_set_members"
  | "library_set_provider"
  | "library_show"
  | "list_courses"
  | "list_digests"
  | "list_jobs"
  | "list_models"
  | "plan_update"
  | "provider_secret_status"
  | "list_chat_threads"
  | "read_chat_thread"
  | "rename_chat_thread"
  | "set_chat_thread_mode"
  | "read_markdown"
  | "read_provider_usage"
  | "read_reading_state"
  | "read_quiz_progress"
  | "read_study_json"
  | "read_sync_conflict"
  | "reindex_knowledge"
  | "save_knowledge_settings"
  | "search_knowledge"
  | "save_settings"
  | "set_provider_secret"
  | "skill_index"
  | "skill_install"
  | "skill_run"
  | "skill_uninstall"
  | "cancel_dictation"
  | "open_privacy_settings"
  | "start_dictation"
  | "stop_dictation"
  | "start_chat"
  | "start_folder_watch"
  | "start_study_job"
  | "start_update"
  | "study_artifact_stale"
  | "study_plan"
  | "study_plan_status"
  | "study_plan_toggle"
  | "study_progress"
  | "study_today"
  | "sync_abort"
  | "sync_continue"
  | "sync_now"
  | "sync_resolve"
  | "sync_set_remote"
  | "sync_set_shared"
  | "sync_show"
  | "sync_states"
  | "test_worker_connection"
  | "usage_summary"
  | "write_reading_state";

function rejectUnavailable(): Promise<never> {
  return Promise.reject(new Error(TAURI_UNAVAILABLE));
}

function normalizeInvokeError(error: unknown): Error {
  if (error instanceof Error) {
    return error;
  }
  return new Error(String(error));
}

export async function invoke<T>(cmd: Command, args?: Record<string, unknown>): Promise<T> {
  if (!hasTauriInvoke(globalThis)) {
    return rejectUnavailable();
  }
  try {
    return await tauriInvoke<T>(cmd, args);
  } catch (error) {
    throw normalizeInvokeError(error);
  }
}

export function listen<T>(
  event: string,
  handler: (event: { payload: T }) => void,
): Promise<() => void> {
  if (!hasTauriInvoke(globalThis)) {
    return rejectUnavailable();
  }
  return tauriListen<T>(event, handler);
}

function safeUnlisten(unlisten: (() => void) | undefined): void {
  if (!unlisten) {
    return;
  }
  try {
    const result = unlisten() as void | Promise<void>;
    if (result !== undefined && typeof (result as Promise<void>).catch === "function") {
      void (result as Promise<void>).catch(() => {});
    }
  } catch {
    // Disposal must never throw or reject.
  }
}

/** Cancellation-safe Tauri event subscription; returns a synchronous disposer. */
export function subscribe<T>(
  event: string,
  handler: (event: { payload: T }) => void,
): () => void {
  if (!hasTauriInvoke(globalThis)) {
    return () => {};
  }
  let disposed = false;
  let unlisten: (() => void) | undefined;
  void listen<T>(event, handler).then((fn) => {
    if (disposed) {
      safeUnlisten(fn);
    } else {
      unlisten = fn;
    }
  });
  return () => {
    disposed = true;
    safeUnlisten(unlisten);
  };
}

export async function openDialog(
  opts: Parameters<typeof tauriOpen>[0],
): Promise<string | string[] | null> {
  if (!hasTauriInvoke(globalThis)) {
    return rejectUnavailable();
  }
  // GTK's folder chooser opens on Recent without a start folder, and there Open
  // stays disabled, so a typed path is never accepted (issue #70).
  if (opts?.directory && !opts.defaultPath) {
    const home = await homeDir().catch(() => null);
    if (home) {
      return tauriOpen({ ...opts, defaultPath: home });
    }
  }
  return tauriOpen(opts);
}

export function confirmDialog(
  message: string,
  options?: string | Parameters<typeof tauriConfirm>[1],
): Promise<boolean> {
  if (!hasTauriInvoke(globalThis)) {
    return rejectUnavailable();
  }
  return tauriConfirm(message, options);
}

export const ipc = {
  invoke,
  listen,
  subscribe,
  openDialog,
  confirmDialog,
};
