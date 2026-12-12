import type { PendingSource, Selection, Settings } from "~/domain/types";

export function relativeToRoot(path: string, root: string | null | undefined): string {
  if (!root) {
    return path;
  }
  const normalizedRoot = root.replace(/\/+$/, "");
  if (path === normalizedRoot) {
    return "";
  }
  const prefix = `${normalizedRoot}/`;
  if (path.startsWith(prefix)) {
    return path.slice(prefix.length);
  }
  return path;
}

export function formatRanges(ranges: [number, number][]): string {
  return ranges
    .map(([start, end]) => (start === end ? String(start) : `${start}-${end}`))
    .join(", ");
}

export function parseRanges(raw: string, pageCount: number): [number, number][] | null {
  const text = raw.trim();
  if (text === "") return null;
  const ranges: [number, number][] = [];
  for (const part of text.split(",")) {
    const bit = part.trim();
    const match = bit.match(/^(\d+)(?:\s*-\s*(\d+))?$/);
    if (!match) throw new Error(`Invalid range "${bit}". Use 3-5 or 8.`);
    const start = Number(match[1]);
    const end = match[2] === undefined ? start : Number(match[2]);
    if (start < 1 || end > pageCount || start > end) {
      throw new Error(`Range ${start}-${end} is outside 1-${pageCount}.`);
    }
    ranges.push([start, end]);
  }
  return ranges;
}

export function alignmentNote(p: PendingSource): string | null {
  if (p.alignment_status === "ambiguous") {
    return "Alignment is uncertain. Set ranges or leave blank for the whole file.";
  }
  if (p.alignment_status === "changed" && p.suggested_ranges.length === 0) {
    // A blank selection here runs the delete-only plan: the notes of pages the file no longer has
    // are dropped and the file is stamped current. The plan item doesn't say whether any page was
    // cut (a re-save or an edit of a page never digested lands here too), so the note claims none (F82).
    return "No pages need digesting. Leave blank to mark this file as up to date and drop the notes for any page it no longer has, or set ranges to digest pages anyway.";
  }
  if (p.alignment_status === "identical" && p.suggested_ranges.length === 0 && p.previously_digested) {
    // A re-saved file whose pages all match: a blank selection only stamps it current (C175).
    return "No pages need digesting: its pages match the digested ones. Leave blank to mark this file as up to date, or set ranges to digest pages anyway.";
  }
  return null;
}

/**
 * The library's worker runs over SSH when its entry in settings names a worker that exists
 * (Q155): a worker id that names none counts as local, as Rust's `root_is_remote` has it.
 */
export function isRemoteLibrary(
  settings: Settings | null | undefined,
  root: string | null | undefined,
): boolean {
  if (!settings || !root) {
    return false;
  }
  const workerId = settings.knowledge_roots?.find((candidate) => candidate.path === root)?.worker_id;
  return workerId != null && Boolean(settings.workers?.some((worker) => worker.id === workerId));
}

/**
 * What a pending item is in the update review (RFC I8):
 * - `different`: the file in place doesn't look like the one its lecture was built from and nobody
 *   chose to rebuild it, so the worker holds it back until the user picks New lecture or Replace;
 * - `replace_pending`: Replace was confirmed but not finished, whatever the content check says (Q67);
 * - `update`: any other file, with its page-range field.
 * With an SSH worker nothing is held back, so every item is an ordinary row there (D23, Q159, Q188);
 * an item from an older remote worker has none of the fields and reads the same way.
 */
export type ReviewKind = "update" | "different" | "replace_pending";

export function reviewKind(p: PendingSource, remote: boolean): ReviewKind {
  if (remote) {
    return "update";
  }
  if (p.replace_pending === true) {
    return "replace_pending";
  }
  if (p.content_status === "different" && p.rebuild !== true) {
    return "different";
  }
  return "update";
}

/**
 * The items Confirm and an auto-update run send (`sendable`) and the ones they never do, which
 * the user acts on through their own buttons (`heldBack`, Q189, Q199, Q207).
 */
export function splitReviewRows(
  pending: PendingSource[],
  remote: boolean,
): { sendable: PendingSource[]; heldBack: PendingSource[] } {
  const sendable: PendingSource[] = [];
  const heldBack: PendingSource[] = [];
  for (const p of pending) {
    (reviewKind(p, remote) === "update" ? sendable : heldBack).push(p);
  }
  return { sendable, heldBack };
}

/** Replace's hint when its file has more than one lecture: I5's refusal as worded (Q165). */
export const MORE_THAN_ONE_LECTURE_HINT =
  "This file has more than one lecture. Delete the extra lecture's file first";
/** Replace's hint on a "Looks like a different file" row whose lecture's digest file is gone (Q184, Q192). */
export const DIGEST_GONE_NEW_LECTURE_HINT =
  "Its lecture's digest file is gone. New lecture digests this file again.";
/** Replace's hint on a "Replace not finished" row whose lecture's digest file is gone (Q218). */
export const DIGEST_GONE_KEEP_PROGRESS_HINT =
  "Its lecture's digest file is gone. Keep progress rebuilds it.";

/** The warning before a Replace runs, as the import dialog words it (Outcome 6). */
export function replaceWarning(title: string): string {
  return `Replacing rebuilds ${title} from the new file. Its reading progress, cards, quiz questions and their scores are removed.`;
}

export function selectionsFromPending(pending: PendingSource[]): Selection[] {
  return pending.map((p) => ({
    path: p.path,
    ranges: p.suggested_ranges.length > 0 ? p.suggested_ranges : null,
  }));
}

export function selectionsFromRangeValues(
  pending: PendingSource[],
  rangeValues: Record<string, string>,
): Selection[] {
  return pending.map((p) => ({
    path: p.path,
    ranges: parseRanges(rangeValues[p.path] ?? "", p.page_count),
  }));
}

export function validateRangeValue(
  raw: string,
  pageCount: number,
): string | null {
  try {
    parseRanges(raw, pageCount);
    return null;
  } catch (error) {
    return error instanceof Error ? error.message : String(error);
  }
}

export function validateRangeValues(
  pending: PendingSource[],
  rangeValues: Record<string, string>,
): Record<string, string> {
  const errors: Record<string, string> = {};
  for (const p of pending) {
    try {
      parseRanges(rangeValues[p.path] ?? "", p.page_count);
    } catch (error) {
      errors[p.path] = error instanceof Error ? error.message : String(error);
    }
  }
  return errors;
}
