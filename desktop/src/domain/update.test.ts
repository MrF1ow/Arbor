import { describe, expect, it } from "vitest";

import type { PendingSource, Settings } from "~/domain/types";
import {
  alignmentNote,
  formatRanges,
  isRemoteLibrary,
  parseRanges,
  relativeToRoot,
  reviewKind,
  selectionsFromRangeValues,
  splitReviewRows,
  validateRangeValues,
} from "~/domain/update";

describe("update range helpers", () => {
  it("relativeToRoot strips the knowledge root prefix", () => {
    const root = "/mock/knowledge/fall-2026";
    expect(relativeToRoot(`${root}/cell-biology/sources/a.pdf`, root)).toBe(
      "cell-biology/sources/a.pdf",
    );
  });

  it("relativeToRoot normalizes trailing slashes on the root", () => {
    const root = "/mock/knowledge/fall-2026///";
    expect(relativeToRoot("/mock/knowledge/fall-2026/cell-biology/a.pdf", root)).toBe(
      "cell-biology/a.pdf",
    );
  });

  it("relativeToRoot returns the original path when outside the root", () => {
    expect(relativeToRoot("/other/a.pdf", "/mock/knowledge/fall-2026")).toBe("/other/a.pdf");
  });

  it("relativeToRoot returns the path unchanged when root is missing", () => {
    expect(relativeToRoot("/mock/a.pdf", null)).toBe("/mock/a.pdf");
  });

  it("formatRanges renders singles and spans", () => {
    expect(formatRanges([[3, 3], [5, 8]])).toBe("3, 5-8");
  });

  it("parseRanges accepts blank as null", () => {
    expect(parseRanges("", 10)).toBeNull();
    expect(parseRanges("  ", 10)).toBeNull();
  });

  it("parseRanges accepts valid singles and ranges", () => {
    expect(parseRanges("8", 10)).toEqual([[8, 8]]);
    expect(parseRanges("3-5, 8", 10)).toEqual([
      [3, 5],
      [8, 8],
    ]);
  });

  it("parseRanges rejects garbage with legacy message", () => {
    expect(() => parseRanges("abc", 10)).toThrow('Invalid range "abc". Use 3-5 or 8.');
  });

  it("parseRanges rejects out-of-bounds with legacy message", () => {
    expect(() => parseRanges("0-5", 10)).toThrow("Range 0-5 is outside 1-10.");
    expect(() => parseRanges("5-11", 10)).toThrow("Range 5-11 is outside 1-10.");
  });

  it("alignmentNote matches legacy hints", () => {
    const ambiguous: PendingSource = {
      path: "a.pdf",
      course: "c",
      source_type: "pdf",
      page_count: 10,
      suggested_ranges: [],
      alignment_status: "ambiguous",
      previously_digested: false,
    };
    expect(alignmentNote(ambiguous)).toBe(
      "Alignment is uncertain. Set ranges or leave blank for the whole file.",
    );
  });

  it("alignmentNote says what a blank selection does for a changed file with no suggested pages", () => {
    const changed: PendingSource = {
      path: "a.pdf",
      course: "c",
      source_type: "pdf",
      page_count: 10,
      suggested_ranges: [],
      alignment_status: "changed",
      previously_digested: true,
    };
    expect(alignmentNote(changed)).toBe(
      "No pages need digesting. Leave blank to mark this file as up to date and drop the notes for any page it no longer has, or set ranges to digest pages anyway.",
    );
  });

  it("alignmentNote says what a blank selection does for a re-saved file whose pages all match, C175", () => {
    const identical: PendingSource = {
      path: "a.pdf",
      course: "c",
      source_type: "pdf",
      page_count: 10,
      suggested_ranges: [],
      alignment_status: "identical",
      previously_digested: true,
    };
    expect(alignmentNote(identical)).toBe(
      "No pages need digesting: its pages match the digested ones. Leave blank to mark this file as up to date, or set ranges to digest pages anyway.",
    );
    // A file no lecture holds yet is digested whole on a blank selection: no such note.
    expect(alignmentNote({ ...identical, previously_digested: false })).toBeNull();
  });

  it("alignmentNote does not claim pages were removed, since a re-saved file lost none", () => {
    const changed: PendingSource = {
      path: "a.pdf",
      course: "c",
      source_type: "pdf",
      page_count: 10,
      suggested_ranges: [],
      alignment_status: "changed",
      previously_digested: true,
    };
    expect(alignmentNote(changed)).not.toMatch(/were removed/i);
    expect(alignmentNote(changed)).not.toMatch(/skip/i);
  });

  it("alignmentNote stays silent for a changed file that has suggested pages", () => {
    const changed: PendingSource = {
      path: "a.pdf",
      course: "c",
      source_type: "pdf",
      page_count: 10,
      suggested_ranges: [[4, 6]],
      alignment_status: "changed",
      previously_digested: true,
    };
    expect(alignmentNote(changed)).toBeNull();
  });

  it("selectionsFromRangeValues uses null ranges for blank input", () => {
    const pending: PendingSource[] = [
      {
        path: "/tmp/a.pdf",
        course: "bio",
        source_type: "pdf",
        page_count: 20,
        suggested_ranges: [[1, 5]],
        alignment_status: "clean_append",
        previously_digested: false,
      },
    ];
    expect(selectionsFromRangeValues(pending, { "/tmp/a.pdf": "" })).toEqual([
      { path: "/tmp/a.pdf", ranges: null },
    ]);
  });

  it("validateRangeValues collects field errors", () => {
    const pending: PendingSource[] = [
      {
        path: "/tmp/a.pdf",
        course: "bio",
        source_type: "pdf",
        page_count: 5,
        suggested_ranges: [],
        alignment_status: "clean_append",
        previously_digested: false,
      },
    ];
    const errors = validateRangeValues(pending, { "/tmp/a.pdf": "9" });
    expect(errors["/tmp/a.pdf"]).toBe("Range 9-9 is outside 1-5.");
  });
});

function item(over: Partial<PendingSource> = {}): PendingSource {
  return {
    path: "Biology/week3/notes.pdf",
    course: "Biology",
    source_type: "pdf",
    page_count: 10,
    suggested_ranges: [[1, 10]],
    alignment_status: "changed",
    previously_digested: true,
    lecture_count: 1,
    content_status: "contains_old",
    shifted: false,
    rebuild: false,
    replace_pending: false,
    ...over,
  };
}

describe("update review rows", () => {
  it("reviewKind reads a different file with no rebuild flag as a different row", () => {
    expect(reviewKind(item({ content_status: "different" }), false)).toBe("different");
  });

  it("reviewKind reads a different file flagged for a rebuild as an ordinary update row", () => {
    expect(reviewKind(item({ content_status: "different", rebuild: true }), false)).toBe("update");
  });

  it("reviewKind reads replace_pending as Replace not finished whatever the content check says", () => {
    expect(reviewKind(item({ replace_pending: true, content_status: "same" }), false)).toBe(
      "replace_pending",
    );
    expect(reviewKind(item({ replace_pending: true, content_status: "different" }), false)).toBe(
      "replace_pending",
    );
  });

  it("reviewKind reads every item as an ordinary update row with a remote worker", () => {
    expect(reviewKind(item({ content_status: "different" }), true)).toBe("update");
    expect(reviewKind(item({ replace_pending: true }), true)).toBe("update");
  });

  it("reviewKind reads an item from an older worker with none of the new fields as an ordinary row", () => {
    const old: PendingSource = {
      path: "Biology/a.pdf",
      course: "Biology",
      source_type: "pdf",
      page_count: 3,
      suggested_ranges: [],
      alignment_status: "clean_append",
      previously_digested: false,
    };
    expect(reviewKind(old, false)).toBe("update");
  });

  it("reviewKind reads a new source with a null content status as an ordinary row", () => {
    expect(reviewKind(item({ content_status: null, previously_digested: false }), false)).toBe("update");
  });

  it("splitReviewRows keeps the rows Confirm never sends apart from the rest", () => {
    const ordinary = item({ path: "Biology/a.pdf" });
    const different = item({ path: "Biology/b.pdf", content_status: "different" });
    const unfinished = item({ path: "Biology/c.pdf", replace_pending: true });
    expect(splitReviewRows([ordinary, different, unfinished], false)).toEqual({
      sendable: [ordinary],
      heldBack: [different, unfinished],
    });
  });

  it("splitReviewRows sends every row with a remote worker", () => {
    const different = item({ path: "Biology/b.pdf", content_status: "different" });
    const unfinished = item({ path: "Biology/c.pdf", replace_pending: true });
    expect(splitReviewRows([different, unfinished], true)).toEqual({
      sendable: [different, unfinished],
      heldBack: [],
    });
  });
});

describe("isRemoteLibrary", () => {
  const worker = {
    id: "w-ssh",
    label: "Lab server",
    host: "lab.example.com",
    port: 22,
    worker_cmd: "arbor-worker",
    remote_root: "/srv/arbor",
  };
  function settings(workerId: string | null | undefined, workers = [worker]): Settings {
    return {
      knowledge_root: "/lib",
      knowledge_roots: [{ path: "/lib", kind: "personal", name: "Lib", worker_id: workerId }],
      workers,
    } as unknown as Settings;
  }

  it("isRemoteLibrary is true when the library names a worker that exists", () => {
    expect(isRemoteLibrary(settings("w-ssh"), "/lib")).toBe(true);
  });

  it("isRemoteLibrary is false for a library with no worker id or a worker id that names none", () => {
    expect(isRemoteLibrary(settings(null), "/lib")).toBe(false);
    expect(isRemoteLibrary(settings(undefined), "/lib")).toBe(false);
    expect(isRemoteLibrary(settings("gone"), "/lib")).toBe(false);
    expect(isRemoteLibrary(settings("w-ssh", []), "/lib")).toBe(false);
  });

  it("isRemoteLibrary is false for a library the settings do not list and for no settings", () => {
    expect(isRemoteLibrary(settings("w-ssh"), "/other")).toBe(false);
    expect(isRemoteLibrary(undefined, "/lib")).toBe(false);
  });
});
