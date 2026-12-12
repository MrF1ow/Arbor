import type { QueryClient } from "@tanstack/react-query";
import { useQueryClient } from "@tanstack/react-query";
import { createContext, useContext, useEffect } from "react";
import { toast } from "sonner";

import {
  createStudyWriteQueue,
  type StudyWrite,
  type StudyWriteHold,
} from "~/domain/study-writes";
import { invoke } from "~/lib/ipc";
import { qk } from "~/lib/queries/keys";
import { useStudyWritesStore } from "~/stores/study-writes-store";

type StudyWriteQueue = ReturnType<typeof createStudyWriteQueue>;

const StudyWritesContext = createContext<StudyWriteQueue | null>(null);

let moduleStudyWriteQueue: StudyWriteQueue | null = null;
let moduleQueueClient: QueryClient | null = null;
let moduleQueueRestored = false;

/**
 * Writes on their way to the worker right now, by write id, with a promise that settles when
 * the send has, true when it landed (C73): a write already sent can't be taken back, so Replace
 * waits for it to land before it resets the lecture.
 */
const writesInFlight = new Map<string, { write: StudyWrite; settled: Promise<boolean> }>();

/**
 * `study_today` is a cold worker spawn per library, and the always-mounted sidebar observes it,
 * so a review session of rapid grades must not refetch it once per grade. Marking the key stale
 * is therefore a trailing debounce per library: one refetch after the burst goes quiet.
 */
export const TODAY_REFRESH_DEBOUNCE_MS = 2000;

const todayRefreshTimers = new Map<string, ReturnType<typeof setTimeout>>();

/** Mark one library's Today stale once writes to it have been quiet for `TODAY_REFRESH_DEBOUNCE_MS`. */
export function scheduleTodayRefresh(queryClient: QueryClient, root: string) {
  const existing = todayRefreshTimers.get(root);
  if (existing) {
    clearTimeout(existing);
  }
  todayRefreshTimers.set(
    root,
    setTimeout(() => {
      todayRefreshTimers.delete(root);
      void queryClient.invalidateQueries({ queryKey: qk.todayRoot(root) });
    }, TODAY_REFRESH_DEBOUNCE_MS),
  );
}

function clearTodayRefreshTimers() {
  todayRefreshTimers.forEach((timer) => clearTimeout(timer));
  todayRefreshTimers.clear();
}

function studyWriteStatusLabel(pending: number, failing: boolean): string | null {
  if (!failing || pending === 0) {
    return null;
  }
  return pending === 1 ? "1 unsaved · Retry" : `${pending} unsaved · Retry`;
}

function landed() {
  return true;
}

function failed() {
  return false;
}

function ensureStudyWriteQueue(
  queryClient: QueryClient,
  setStatus: (status: { pending: number; failing: boolean }) => void,
): StudyWriteQueue {
  if (moduleStudyWriteQueue && moduleQueueClient === queryClient) {
    return moduleStudyWriteQueue;
  }
  moduleQueueClient = queryClient;
  moduleStudyWriteQueue = createStudyWriteQueue({
    send: async (w: StudyWrite) => {
      const sending = invoke("study_progress", w.args);
      writesInFlight.set(w.writeId, { write: w, settled: sending.then(landed, failed) });
      try {
        await sending;
      } finally {
        writesInFlight.delete(w.writeId);
      }
    },
    storage: window.localStorage,
    onStatus: setStatus,
    onSent: (w) => {
      // A grade moves Today (this library only, coalesced), the lecture badges, the class stats and the due count.
      void queryClient.invalidateQueries({
        queryKey: qk.courseOverview(w.root, w.course),
      });
      scheduleTodayRefresh(queryClient, w.root);
      void queryClient.invalidateQueries({ queryKey: qk.digestStats(w.root, w.course) });
      void queryClient.invalidateQueries({ queryKey: qk.courseStats(w.root, w.course) });
      const action = w.args.action;
      if (action === "quiz") {
        void queryClient.invalidateQueries({
          queryKey: qk.quizProgress(w.root, w.course),
        });
      }
    },
    onDropped: (_write, error) => {
      const reason = String(error instanceof Error ? error.message : error);
      toast.error(`A grade couldn't be saved: ${reason}`);
    },
  });
  return moduleStudyWriteQueue;
}

export function resetStudyWriteQueueForTests() {
  moduleStudyWriteQueue = null;
  moduleQueueClient = null;
  moduleQueueRestored = false;
  writesInFlight.clear();
  clearTodayRefreshTimers();
}

export async function flushStudyWritesForRootSwitch(timeoutMs = 3000): Promise<void> {
  await flushStudyWrites(timeoutMs);
}

export async function flushStudyWrites(timeoutMs = 3000): Promise<void> {
  if (!moduleStudyWriteQueue) {
    return;
  }
  await moduleStudyWriteQueue.flush(timeoutMs);
}

/**
 * `digests/<stem>.md` from any spelling of a study write's digest, as the worker's `digest_key`
 * reads it: `digests/<stem>.md`, `<class>/digests/<stem>.md`, or the bare file name `<stem>.md`. A
 * stem has no slash, so the last `digests/` is the folder, even in a class named `digests`.
 */
function lectureKey(digest: unknown): string | null {
  if (typeof digest !== "string" || digest === "") {
    return null;
  }
  const normalized = digest.replace(/\\/g, "/");
  const at = normalized.lastIndexOf("digests/");
  if (at >= 0) {
    return normalized.slice(at);
  }
  // The worker takes a name with no folder, as `is_bare_digest_filename` has it, to be in `digests/`.
  const bare = !/[\\/]/.test(digest) && digest !== "." && digest !== "..";
  return bare ? `digests/${digest}` : normalized;
}

/**
 * What `holdStudyWritesForLecture` took: `count` writes, held until Replace knows whether the
 * lecture was reset.
 */
export type LectureWritesHold = {
  /** The writes actually held: not those that were on their way and landed. */
  count: number;
  /** The lecture was not reset: put the writes back in the queue, in order, and send them. */
  release(): void;
  /** The lecture was reset: the writes are not sent. */
  discard(): void;
};

const NO_WRITES_HELD: LectureWritesHold = { count: 0, release: noopRelease, discard: noopRelease };

function noopRelease() {}

/**
 * Hold the study writes of one lecture back from the retry queue, before Replace resets it (C73):
 * sent afterwards they would land on the rebuilt lecture. Held rather than flushed because the
 * user is told Replace removes the lecture's progress, so a waiting grade has nothing to land on,
 * and a failing worker would hold a flush up; held rather than dropped because Replace can still
 * fail, and then the lecture keeps its progress and the grades must reach it (`release`). The
 * writes are out of the queue and its persisted copy at once, and kept in a persisted hold, so a
 * quit before the reset's outcome loses nothing and a quit after `discard` resends nothing. A write
 * of the lecture enqueued while the hold is open (a card graded while the reset runs) is held too,
 * and settled with the rest. Writes of other lectures and classes stay queued. A write already on its way to the worker can't be
 * taken back: this waits for it to land, however long the worker takes, so it is on the old lecture
 * when the reset runs; if it fails instead it is held with the rest and not tried again.
 */
export async function holdStudyWritesForLecture(
  root: string,
  course: string,
  digest: string,
): Promise<LectureWritesHold> {
  if (!moduleStudyWriteQueue) {
    return NO_WRITES_HELD;
  }
  const lecture = lectureKey(digest);
  const ofLecture = (w: StudyWrite) =>
    lecture !== null &&
    w.root === root &&
    w.course === course &&
    lectureKey((w.args as { digest?: unknown } | undefined)?.digest) === lecture;
  const onItsWay = [...writesInFlight.entries()].filter(([, { write }]) => ofLecture(write));
  const hold: StudyWriteHold = moduleStudyWriteQueue.hold(ofLecture);
  try {
    const outcomes = await Promise.all(onItsWay.map(([, { settled }]) => settled));
    onItsWay.forEach(([writeId], index) => {
      if (outcomes[index]) {
        hold.landed(writeId);
      }
    });
  } catch (error) {
    // No handle reaches the caller, so no one else can let the hold go: an open hold would take
    // every later write of the lecture and never send it (C159).
    try {
      hold.release();
    } catch {
      // The hold is dropped before its writes are stored; the next start merges them back.
    }
    throw error;
  }
  return { count: hold.writes().length, release: hold.release, discard: hold.discard };
}

export function StudyWritesProvider({ children }: { children: React.ReactNode }) {
  const queryClient = useQueryClient();
  const setStatus = useStudyWritesStore((s) => s.setStatus);
  const queue = ensureStudyWriteQueue(queryClient, setStatus);

  useEffect(() => {
    if (moduleQueueRestored) {
      return;
    }
    moduleQueueRestored = true;
    queue.restore();
  }, [queue]);

  return (
    <StudyWritesContext.Provider value={queue}>{children}</StudyWritesContext.Provider>
  );
}

function useStudyWriteQueue() {
  const queue = useContext(StudyWritesContext);
  if (!queue) {
    throw new Error("useStudyWriteQueue requires StudyWritesProvider");
  }
  return queue;
}

export function useEnqueueStudyWrite() {
  const queue = useStudyWriteQueue();
  return (write: Omit<StudyWrite, "writeId">) => {
    const writeId = crypto.randomUUID();
    queue.enqueue({
      ...write,
      writeId,
      args: { ...write.args, writeId },
    });
  };
}

export function useStudyWriteStatus() {
  const pending = useStudyWritesStore((s) => s.pending);
  const failing = useStudyWritesStore((s) => s.failing);
  const queue = useStudyWriteQueue();
  const label = studyWriteStatusLabel(pending, failing);
  return {
    pending,
    failing,
    label,
    retry: () => {
      void queue.flush(3000);
    },
  };
}

export { studyWriteStatusLabel };
