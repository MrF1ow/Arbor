import { describe, expect, it } from "vitest";

import { formatWorkerEvent } from "~/domain/worker-events";
import type { WorkerEvent } from "~/domain/types";

const EVENT_CASES: WorkerEvent[] = [
  { type: "run_started", model_id: "m1" },
  { type: "nothing_to_process" },
  { type: "planned", total: 3 } as WorkerEvent,
  { type: "course_started", course_dir: "cell-biology", sources: 2 },
  { type: "source_started", source: "a.pdf", ranges: [[1, 3]] },
  { type: "source_done", digest: "d1" },
  { type: "source_failed", source: "a.pdf", message: "fail" },
  { type: "source_deleted", source: "a.pdf" },
  { type: "course_synthesis_started", digest_count: 2 },
  { type: "course_synthesis_done" },
  { type: "course_synthesis_failed", message: "nope" },
  { type: "course_done", course_dir: "cell-biology", digests: 1 },
  { type: "stage", stage: "digest", status: "running", detail: "x" },
  { type: "warning", message: "warn" },
  { type: "cancelled" },
  { type: "committed", commit: "abc", courses: ["cell-biology"] },
  { type: "sync_done", action: "pull", commit: "abc" },
  { type: "run_done", processed: 1, failed: 0, skipped: 0 },
  { type: "auth_failed", reason: "no key" },
  { type: "error", message: "err" },
  { type: "skill_started", skill: "flashcards" },
  { type: "skill_progress", skill: "flashcards", attempt: 1, attempts: 3, message: "retry" },
  { type: "skill_done", skill: "flashcards", file: "flashcards.json" },
  { type: "skill_failed", skill: "flashcards", message: "bad" },
  { type: "skill_stale_skipped", skill: "flashcards" },
  { type: "citation_failed", path: "citations.json", id: "c1", reason: "bad cite" },
  { type: "sync_conflict", message: "conflict" },
  { type: "worker_exit" },
  { type: "custom_unknown", message: "hello" } as WorkerEvent,
];

describe("formatWorkerEvent", () => {
  it("formats stage events with step metadata", () => {
    const formatted = formatWorkerEvent({
      type: "stage",
      stage: "digest",
      status: "running",
      detail: "page 3",
    });
    expect(formatted.line).toContain("digest: running");
    expect(formatted.step).toBe("digest");
    expect(formatted.status).toBe("running");
  });

  it("formats the planned event as a readable line, not the raw type", () => {
    const formatted = formatWorkerEvent({ type: "planned", total: 3 } as WorkerEvent);
    expect(formatted.line).toBe("Planned 3 source(s)");
    expect(formatted.step).toBeNull();
    expect(formatted.status).toBe("running");
  });

  it("marks failures", () => {
    const formatted = formatWorkerEvent({ type: "error", message: "boom" });
    expect(formatted.status).toBe("failed");
  });

  it("formats a rate-limited skill failure as a short wait line", () => {
    const formatted = formatWorkerEvent({
      type: "skill_failed",
      skill: "diagrams",
      kind: "rate_limited",
      exit_code: 1,
      message:
        "Codex is rate limited (HTTP 429) and its own retries ran out. Wait and try again.\nERROR: exceeded retry limit, last status: 429 Too Many Requests",
    });
    expect(formatted.status).toBe("failed");
    expect(formatted.line).toBe(
      "Study diagrams failed: The provider is rate limited (HTTP 429). Wait and try again.",
    );
    expect(formatted.line).not.toContain("WARN");
    expect(formatted.line).not.toContain("exceeded retry limit");
  });

  it("formats a quota failure as a short wait line", () => {
    const formatted = formatWorkerEvent({
      type: "error",
      kind: "quota",
      message: "Codex has reached its usage limit.",
    });
    expect(formatted.status).toBe("failed");
    expect(formatted.line).toBe(
      "Error: The provider usage limit was reached. Wait and try again.",
    );
  });

  it("keeps the step name on a rate-limited chunk failure", () => {
    const formatted = formatWorkerEvent({
      type: "chunk_failed",
      kind: "rate_limited",
      message: "Codex is rate limited (HTTP 429) and its own retries ran out. Wait and try again.",
    });
    expect(formatted.status).toBe("failed");
    expect(formatted.line).toBe(
      "chunk_failed: The provider is rate limited (HTTP 429). Wait and try again.",
    );
  });

  it("says which files a queued job skipped because an earlier job already digested them (Q22)", () => {
    const formatted = formatWorkerEvent({
      type: "skipped_already_digested",
      paths: ["Bio/week1.pdf", "Bio/week2.pdf"],
    });
    expect(formatted.line).toBe("Skipped (already digested): Bio/week1.pdf, Bio/week2.pdf");
    expect(formatted.status).toBe("running");
  });

  it("ends a queued job whose files were all digested with a nothing-to-process line naming them (Q22)", () => {
    const formatted = formatWorkerEvent({
      type: "nothing_to_process",
      already_digested: ["Bio/week1.pdf", "Bio/week2.pdf"],
    });
    expect(formatted.line).toBe(
      "Nothing to process: Bio/week1.pdf, Bio/week2.pdf were already digested",
    );
    expect(formatted.status).toBe("done");
  });

  it("points the plain nothing-to-process line at the update review for a different file and an unfinished Replace alike, not at everything being up to date", () => {
    const line = "Nothing to process. Files that wait for your choice, if any, are in the update review.";
    expect(formatWorkerEvent({ type: "nothing_to_process", already_digested: [] }).line).toBe(line);
    expect(formatWorkerEvent({ type: "nothing_to_process" }).line).toBe(line);
  });

  it("reads commit_paths as a commit about to happen, not as a raw event name", () => {
    const formatted = formatWorkerEvent({
      type: "commit_paths",
      paths: ["Bio/digests/a.md", "Bio/arbor-course.json"],
    });
    expect(formatted.line).toBe("Committing 2 file(s)");
    expect(formatted.status).toBe("running");
  });

  it("tells a deferred sync it waits for the library's jobs (Q29)", () => {
    expect(
      formatWorkerEvent({
        type: "sync_deferred",
        message: "Sync will run when this library's jobs finish.",
      }).line,
    ).toBe("Sync will run when this library's jobs finish.");
    expect(formatWorkerEvent({ type: "sync_deferred" }).line).toBe(
      "Sync will run when this library's jobs finish.",
    );
  });

  it("covers every renderEvent case from legacy", () => {
    for (const ev of EVENT_CASES) {
      const formatted = formatWorkerEvent(ev, "Grok");
      expect(formatted.line.length).toBeGreaterThan(0);
    }
    const authLine = formatWorkerEvent({ type: "auth_failed", reason: "x" }, "Grok").line;
    expect(authLine).toContain("Grok is not authenticated");
  });
});
