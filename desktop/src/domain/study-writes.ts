export type StudyWrite = {
  key: string;
  writeId: string;
  root: string;
  course: string;
  args: Record<string, unknown>;
};

export const PENDING_STUDY_WRITES_KEY = "arbor.pendingStudyWrites";

/**
 * Writes taken out of the queue by `hold` and not yet released or discarded. They are kept apart
 * from the queue's own copy so that nothing sends them while a Replace decides their fate, and
 * so that an app quit in that time doesn't lose them: the next start sends them again (see `hold`).
 */
export const HELD_STUDY_WRITES_KEY = "arbor.heldStudyWrites";

/**
 * Study writes taken out of the retry queue for a while (C73). `release` puts them back to be
 * sent; `discard` lets them go for good.
 */
export type StudyWriteHold = {
  /** The held writes, oldest first. */
  writes(): StudyWrite[];
  /** A held write that landed after all (it was already on its way): it is not held any more. */
  landed(writeId: string): void;
  /** Put the held writes back at the front of the queue, in their order, and send them. */
  release(): void;
  /** The held writes are not to be sent: what they were for no longer exists. */
  discard(): void;
};

const DEFAULT_DELAYS = [1000, 5000, 30000];
const FAILING_AFTER_MS = 5000;
const MAX_NON_TRANSIENT_ATTEMPTS = 5;

export function studyWriteLaneKey(w: Pick<StudyWrite, "root" | "course">): string {
  return `${w.root}|${w.course}`;
}

export function isTransientStudyWriteError(error: unknown): boolean {
  const msg = String(error instanceof Error ? error.message : error).toLowerCase();
  if (msg.includes("timed out")) return true;
  if (msg.includes("worker server")) return true;
  if (msg.includes("failed to launch")) return true;
  if (msg.includes("worker exited")) return true;
  if (msg.includes("pool shut down")) return true;
  if (msg.includes("network")) return true;
  if (msg.includes("econnrefused")) return true;
  if (msg.includes("econnreset")) return true;
  if (msg.includes("enotfound")) return true;
  if (msg.includes("connection refused")) return true;
  if (msg.includes("connection reset")) return true;
  if (msg.includes("broken pipe")) return true;
  if (msg.includes("i/o error")) return true;
  if (msg.includes("io error")) return true;
  return false;
}

export function studyWriteFailingStatus(
  pending: number,
  headFailSince: number | null,
  now: number,
): boolean {
  return (
    pending > 0 &&
    headFailSince !== null &&
    now - headFailSince >= FAILING_AFTER_MS
  );
}

export function createStudyWriteQueue(deps: {
  send: (w: StudyWrite) => Promise<void>;
  storage: Pick<Storage, "getItem" | "setItem">;
  onStatus: (s: { pending: number; failing: boolean }) => void;
  onSent?: (w: StudyWrite) => void;
  onDropped?: (w: StudyWrite, error: unknown) => void;
  delays?: number[];
  now?: () => number;
  setTimer?: (fn: () => void, ms: number) => ReturnType<typeof setTimeout>;
  clearTimer?: (id: ReturnType<typeof setTimeout>) => void;
}): {
  enqueue(w: StudyWrite): void;
  flush(timeoutMs?: number): Promise<void>;
  restore(): void;
  pending(): number;
  /**
   * Take every write that matches out of the queue and out of its persisted copy, for a Replace to
   * decide their fate (C73). A match that is on its way to the worker right now is held too: if it
   * fails it is not tried again. A write that lands is not undone; `StudyWriteHold.landed` says so.
   * The hold stays open until `release` or `discard`: a write that matches and is enqueued in the
   * meantime joins it (persisted with the rest), so it is not sent in the middle of the reset, or
   * after it.
   *
   * What a quit does: the held writes are persisted under `HELD_STUDY_WRITES_KEY`, and the next
   * start puts them back in the queue to be sent. A quit after `discard` leaves nothing to send,
   * so a reset that finished never has them resent. A quit while the reset itself is running is
   * the one case where nobody knows whether it finished: the writes are sent again then, because
   * a grade sent to a lecture that was reset is a mistake the worker can refuse and say so, and
   * a grade lost without a word cannot be got back.
   *
   * When storage refuses a write, `hold` throws and no hold is open: the queue and the writes
   * waiting in it are as they were, and later writes of the lecture are sent as usual.
   */
  hold(match: (w: StudyWrite) => boolean): StudyWriteHold;
} {
  const delays = deps.delays ?? DEFAULT_DELAYS;
  const now = deps.now ?? (() => Date.now());
  const setTimer = deps.setTimer ?? ((fn, ms) => setTimeout(fn, ms));
  const clearTimer = deps.clearTimer ?? ((id) => clearTimeout(id));

  function loadStored(key: string): StudyWrite[] {
    const raw = deps.storage.getItem(key);
    if (!raw) return [];
    try {
      const parsed = JSON.parse(raw) as StudyWrite[];
      if (!Array.isArray(parsed)) return [];
      return parsed
        .filter(
          (item) =>
            item &&
            typeof item.key === "string" &&
            typeof item.root === "string" &&
            typeof item.course === "string" &&
            item.args &&
            typeof item.args === "object",
        )
        .map((item) => {
          const writeId =
            typeof item.writeId === "string" && item.writeId
              ? item.writeId
              : globalThis.crypto.randomUUID();
          // Tauri maps camelCase invoke keys to the snake_case Rust parameter.
          return { ...item, writeId, args: { ...item.args, writeId } };
        });
    } catch {
      return [];
    }
  }

  // Load persisted writes now, so an enqueue before restore() can't
  // overwrite them in storage. restore() starts sending them.
  let queue: StudyWrite[] = loadStored(PENDING_STUDY_WRITES_KEY);
  // A hold the last session never settled (it quit between taking writes and the reset's outcome):
  // its writes go back in the queue now, ahead of the rest, and the held copy is emptied.
  const leftHeld = loadStored(HELD_STUDY_WRITES_KEY);
  if (leftHeld.length > 0) {
    const known = new Set(queue.map((item) => item.writeId));
    queue = [...leftHeld.filter((item) => !known.has(item.writeId)), ...queue];
    deps.storage.setItem(PENDING_STUDY_WRITES_KEY, JSON.stringify(queue));
    deps.storage.setItem(HELD_STUDY_WRITES_KEY, "[]");
  }
  // One entry per hold that is still open: its writes, shrinking as they land, and what it holds.
  const holds = new Map<StudyWrite[], (w: StudyWrite) => boolean>();
  const drainingLanes = new Set<string>();
  const laneFailSince = new Map<string, number>();
  const laneWait = new Map<
    string,
    { timer: ReturnType<typeof setTimeout>; cancel: () => void }
  >();
  const flushWaiters: Array<() => void> = [];

  function persist() {
    deps.storage.setItem(PENDING_STUDY_WRITES_KEY, JSON.stringify(queue));
  }

  function persistHeld() {
    deps.storage.setItem(HELD_STUDY_WRITES_KEY, JSON.stringify([...holds.keys()].flat()));
  }

  function earliestLaneFailSince(): number | null {
    let earliest: number | null = null;
    for (const lane of activeLanes()) {
      const head = headForLane(lane);
      if (!head) continue;
      const since = laneFailSince.get(lane);
      if (since === undefined) continue;
      if (earliest === null || since < earliest) {
        earliest = since;
      }
    }
    return earliest;
  }

  function activeLanes(): Set<string> {
    const lanes = new Set<string>();
    for (const item of queue) {
      lanes.add(studyWriteLaneKey(item));
    }
    return lanes;
  }

  function emitStatus() {
    const pending = queue.length;
    const failing = studyWriteFailingStatus(
      pending,
      earliestLaneFailSince(),
      now(),
    );
    deps.onStatus({ pending, failing });
  }

  function notifyFlushWaiters() {
    if (queue.length === 0 && drainingLanes.size === 0) {
      for (const wake of flushWaiters.splice(0)) {
        wake();
      }
    }
  }

  function delayForAttempt(attempt: number): number {
    const index = Math.min(attempt, delays.length - 1);
    return delays[index] ?? 30000;
  }

  function clearLaneWait(lane: string) {
    const pending = laneWait.get(lane);
    if (pending) {
      clearTimer(pending.timer);
      pending.cancel();
      laneWait.delete(lane);
    }
  }

  function waitMs(lane: string, ms: number): Promise<void> {
    clearLaneWait(lane);
    return new Promise((resolve) => {
      let settled = false;
      const finish = () => {
        if (settled) return;
        settled = true;
        laneWait.delete(lane);
        resolve();
      };
      const timer = setTimer(finish, ms);
      laneWait.set(lane, { timer, cancel: finish });
    });
  }

  function headForLane(lane: string): StudyWrite | undefined {
    return queue.find((item) => studyWriteLaneKey(item) === lane);
  }

  function removeWrite(target: StudyWrite) {
    const index = queue.indexOf(target);
    if (index >= 0) {
      queue.splice(index, 1);
    }
  }

  function dropHead(lane: string, head: StudyWrite, error: unknown) {
    removeWrite(head);
    laneFailSince.delete(lane);
    persist();
    emitStatus();
    deps.onDropped?.(head, error);
    notifyFlushWaiters();
  }

  async function drainLane(lane: string): Promise<void> {
    if (drainingLanes.has(lane)) {
      return;
    }
    drainingLanes.add(lane);
    try {
      while (true) {
        const head = headForLane(lane);
        if (!head) {
          laneFailSince.delete(lane);
          break;
        }
        let attempt = 0;
        let sent = false;
        while (!sent) {
          // A hold took it out while it waited to be tried again: it is the hold's now.
          if (!queue.includes(head)) {
            break;
          }
          try {
            await deps.send(head);
            sent = true;
            laneFailSince.delete(lane);
            removeWrite(head);
            persist();
            emitStatus();
            deps.onSent?.(head);
            notifyFlushWaiters();
          } catch (error) {
            if (!queue.includes(head)) {
              // Held while on its way: its failure is not a dropped grade, and it is not tried again.
              break;
            }
            if (laneFailSince.get(lane) === undefined) {
              laneFailSince.set(lane, now());
            }
            emitStatus();
            const transient = isTransientStudyWriteError(error);
            attempt += 1;
            if (!transient && attempt >= MAX_NON_TRANSIENT_ATTEMPTS) {
              dropHead(lane, head, error);
              sent = true;
              break;
            }
            const backoff = delayForAttempt(attempt - 1);
            await waitMs(lane, backoff);
          }
        }
      }
    } finally {
      drainingLanes.delete(lane);
      clearLaneWait(lane);
      emitStatus();
      notifyFlushWaiters();
    }
  }

  function startDrainAll() {
    for (const lane of activeLanes()) {
      void drainLane(lane);
    }
  }

  function flushAllLanesNow() {
    for (const lane of activeLanes()) {
      clearLaneWait(lane);
    }
    startDrainAll();
  }

  return {
    enqueue(w: StudyWrite) {
      // A write of a lecture that is being reset belongs to the hold, not to the queue (C148).
      for (const [live, match] of holds) {
        if (match(w)) {
          live.push(w);
          persistHeld();
          return;
        }
      }
      queue.push(w);
      persist();
      emitStatus();
      startDrainAll();
    },
    flush(timeoutMs = 3000) {
      flushAllLanesNow();
      return new Promise<void>((resolve) => {
        const finish = () => {
          const idx = flushWaiters.indexOf(wake);
          if (idx >= 0) {
            flushWaiters.splice(idx, 1);
          }
          resolve();
        };
        const wake = () => finish();
        if (queue.length === 0 && drainingLanes.size === 0) {
          resolve();
          return;
        }
        flushWaiters.push(wake);
        startDrainAll();
        if (timeoutMs > 0) {
          setTimer(finish, timeoutMs);
        }
      });
    },
    restore() {
      // Pick up anything another session persisted since construction.
      const known = new Set(queue.map((item) => item.writeId));
      const extra = loadStored(PENDING_STUDY_WRITES_KEY).filter((item) => !known.has(item.writeId));
      queue = [...extra, ...queue];
      persist();
      emitStatus();
      if (queue.length > 0) {
        startDrainAll();
      }
    },
    pending() {
      return queue.length;
    },
    hold(match: (w: StudyWrite) => boolean): StudyWriteHold {
      const taken = queue.filter(match);
      const live: StudyWrite[] = [...taken];
      const queueBefore = queue;
      holds.set(live, match);
      if (taken.length > 0) {
        const takenSet = new Set(taken);
        // Lanes whose head was taken may be waiting out a backoff for it: wake them to move on.
        const wake = [...activeLanes()].filter((lane) => {
          const head = headForLane(lane);
          return head !== undefined && takenSet.has(head);
        });
        try {
          persistHeld();
          queue = queue.filter((item) => !takenSet.has(item));
          persist();
        } catch (error) {
          // A storage write failed: the hold is not opened (C156). No hold stays registered, or
          // every later write of the lecture would be diverted into it and never sent, and the
          // queue is as it was. The held copy is put back as it was too, if storage allows.
          holds.delete(live);
          queue = queueBefore;
          try {
            persistHeld();
          } catch {
            // Storage is failing: the held copy is left, and the next start merges it back by writeId.
          }
          throw error;
        }
        for (const lane of wake) {
          clearLaneWait(lane);
        }
        emitStatus();
        notifyFlushWaiters();
      }
      return {
        writes: () => [...live],
        landed(writeId: string) {
          const at = live.findIndex((item) => item.writeId === writeId);
          if (at >= 0 && holds.has(live)) {
            live.splice(at, 1);
            persistHeld();
          }
        },
        release() {
          if (!holds.delete(live)) {
            return;
          }
          // A write another open hold matches stays held: that lecture's reset is still running (C158).
          const back: StudyWrite[] = [];
          for (const item of live) {
            const other = [...holds].find(([, match]) => match(item));
            if (other) {
              other[0].push(item);
            } else {
              back.push(item);
            }
          }
          const inQueue = new Set(queue.map((item) => item.writeId));
          queue = [...back.filter((item) => !inQueue.has(item.writeId)), ...queue];
          live.length = 0;
          // The queue's copy first: a quit between the two leaves a duplicate the next start drops.
          persist();
          persistHeld();
          emitStatus();
          startDrainAll();
        },
        discard() {
          if (!holds.delete(live)) {
            return;
          }
          live.length = 0;
          persistHeld();
        },
      };
    },
  };
}
