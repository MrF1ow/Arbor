import type { UsageWindow } from "~/domain/usage";

/** "deck" for flashcards, "quiz" for the quiz: the noun the Build full copy uses. */
export type FullRunKind = "deck" | "quiz";

/**
 * The AI calls a thorough run makes: one per lecture, plus a synthesis call when there is more
 * than one lecture. A class too long for one prompt gets a few more synthesis calls, which is
 * why the copy says "About".
 */
export function fullRunCalls(lectures: number): number {
  return lectures + (lectures > 1 ? 1 : 0);
}

/** The usage window closest to its limit: the one a big run is most likely to use up. */
export function tightestWindow(windows: readonly UsageWindow[]): UsageWindow | null {
  let tightest: UsageWindow | null = null;
  for (const window of windows) {
    if (!tightest || window.used_percent > tightest.used_percent) {
      tightest = window;
    }
  }
  return tightest;
}
