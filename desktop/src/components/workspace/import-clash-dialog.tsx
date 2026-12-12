import { Fragment, useEffect, useId, useRef, useState } from "react";

import { Button } from "~/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "~/components/ui/dialog";
import {
  registerImportClashDialog,
  settleImportClash,
  useImportClashStore,
  type ClashDecision,
  type ClashRequest,
} from "~/components/workspace/use-add-files";
import { courseDisplayName } from "~/domain/course";
import type { ImportCheck, ImportChoice } from "~/domain/types";
import { cn } from "~/lib/utils";
import { liveJobs, useJobStore } from "~/stores/job-store";

/** What the user can pick for a clashing file; `update` is sent as `rebuild` for a different file. */
type ClashPick = "update" | "keep_both" | "replace" | "skip";

const BUSY_HINT = "Wait for the running job to finish";
const NAME_TAKEN_HINT = "Another file with this name is already updating or replacing it";
const MORE_THAN_ONE_LECTURE_HINT =
  "This file has more than one lecture. Delete the extra lecture's file first";
const DIGEST_GONE_HINT = "Its lecture's digest file is gone. Update rebuilds it.";

const PICK_LABEL: Record<ClashPick, string> = {
  update: "Update",
  keep_both: "Keep both",
  replace: "Replace",
  skip: "Skip",
};

const PICK_NOTE: Record<ClashPick, string> = {
  update: "The stored file is overwritten and the new and changed pages are digested. Progress is kept.",
  keep_both: "The file is stored under its own name and digested as a new lecture.",
  replace: "The lecture is rebuilt from the new file. Its progress, cards and quiz questions are removed.",
  skip: "This file is not imported.",
};

type Option = { pick: ClashPick; disabledReason: string | null };

type Row = {
  check: ImportCheck;
  label: string;
  /** Empty for a file that is already in the class: it has no choice. */
  options: Option[];
  /** What the check suggests. */
  preselected: ClashPick;
};

/** What holds a row's overwriting picks back: the jobs that run, and an earlier file of the same name. */
type Holds = { classBusy: boolean; libraryBusy: boolean; nameTaken: boolean };

function checkLabel(check: ImportCheck): string {
  if (check.error) {
    return "Couldn't read this file";
  }
  switch (check.status) {
    case "same":
      return "Already in this class";
    case "contains_old":
      return "Has the pages already digested";
    case "not_digested":
      return "Not digested yet";
    case "different":
      return "Looks like a different file";
    default:
      return "The name is already in this class";
  }
}

/** The options a row offers and why some are off, from the check and what runs now (D3, D18, Q184, Q191). */
function rowOf(check: ImportCheck, holds: Holds): Row {
  const label = checkLabel(check);
  if (check.status === "same" && !check.error) {
    return { check, label, options: [], preselected: "skip" };
  }
  const keepBoth: Option = { pick: "keep_both", disabledReason: null };
  const skip: Option = { pick: "skip", disabledReason: null };
  const known = check.status === "contains_old" || check.status === "different" || check.status === "not_digested";
  if (check.error || !known) {
    // A file that can't be read, or a check this app doesn't know: never overwrite with it.
    return { check, label, options: [keepBoth, skip], preselected: "keep_both" };
  }
  const update: Option = {
    pick: "update",
    disabledReason: holds.classBusy ? BUSY_HINT : holds.nameTaken ? NAME_TAKEN_HINT : null,
  };
  if (check.status === "not_digested") {
    return { check, label, options: [update, keepBoth, skip], preselected: "update" };
  }
  let replaceReason: string | null = null;
  if (check.lectures.length > 1) {
    replaceReason = MORE_THAN_ONE_LECTURE_HINT;
  } else if (check.lectures.length === 0) {
    replaceReason = DIGEST_GONE_HINT;
  } else if (holds.libraryBusy) {
    replaceReason = BUSY_HINT;
  } else if (holds.nameTaken) {
    replaceReason = NAME_TAKEN_HINT;
  }
  return {
    check,
    label,
    options: [update, keepBoth, { pick: "replace", disabledReason: replaceReason }, skip],
    preselected: check.status === "contains_old" ? "update" : "keep_both",
  };
}

/**
 * The user's pick, kept even when it can't be taken now (a job started since: Import waits for
 * it); else the check's suggestion; else Skip when that one can't be taken. Never Keep both, which
 * would store a second copy and digest it as a new lecture.
 */
function pickOf(row: Row, picked: ClashPick | undefined): ClashPick {
  if (picked !== undefined && row.options.some((option) => option.pick === picked)) {
    return picked;
  }
  const suggestion = row.options.find((option) => option.pick === row.preselected);
  return suggestion && suggestion.disabledReason === null ? row.preselected : "skip";
}

/** What `import_sources` is sent for a pick: Update on a different file rebuilds the same lecture (D3). */
function importChoiceOf(row: Row, pick: ClashPick): ImportChoice {
  if (row.options.length === 0) {
    return "skip";
  }
  return pick === "update" && row.check.status === "different" ? "rebuild" : pick;
}

function pageCount(count: number): string {
  return count === 1 ? "1 page" : `${count} pages`;
}

function pagesNote(check: ImportCheck): string | null {
  const stored = check.old_pages;
  const incoming = check.new_pages;
  if (incoming === null || stored === null || stored === 0) {
    return incoming === null ? null : `${pageCount(incoming)} in the new file`;
  }
  return `${pageCount(stored)} stored · ${pageCount(incoming)} in the new file`;
}

function replaceWarning(title: string): string {
  return `Replacing rebuilds ${title} from the new file. Its reading progress, cards, quiz questions and their scores are removed.`;
}

/** One form per question: the same files asked about for another class or library start afresh (F144). */
function formKey({ root, course, checks }: ClashRequest): string {
  return [root, course, ...checks.map((check) => check.path)].join("\0");
}

/** Mounted once in the app shell: it shows the question `askImportClash` was given. */
export function ImportClashDialog() {
  const pending = useImportClashStore((s) => s.pending);
  useEffect(() => registerImportClashDialog(), []);
  if (!pending) {
    return null;
  }
  return (
    <Dialog
      open
      onOpenChange={(next) => {
        if (!next) {
          settleImportClash(null);
        }
      }}
    >
      <ImportClashForm key={formKey(pending.request)} request={pending.request} />
    </Dialog>
  );
}

function ImportClashForm({ request }: { request: ClashRequest }) {
  const { root, course } = request;
  // The class the files were picked for, which may not be the one on screen by now.
  const className = courseDisplayName(course);
  // A job of this class, or one that covers the whole library, can't have its source overwritten.
  const classBusy = useJobStore((s) =>
    liveJobs(s).some((job) => job.root === root && (job.course === course || job.course === null)),
  );
  const libraryBusy = useJobStore((s) => liveJobs(s).some((job) => job.root === root));
  const [picked, setPicked] = useState<Record<string, ClashPick>>({});
  const [confirming, setConfirming] = useState(false);
  const backRef = useRef<HTMLButtonElement>(null);
  const holdId = useId();

  // Rust lets one file of a name overwrite its stored file; the others fall back to a second copy
  // (D3). So the first file to pick Update or Replace holds the name, and the later ones can't. A
  // file picked from the class's own folder holds its name from the start: Rust imports it in
  // place and gives it the name first, whatever the order of the pick (F138).
  const namesTaken = new Set<string>(request.inPlaceNames ?? []);
  const decided = request.checks.map((check) => {
    const key = check.name.toLowerCase();
    const row = rowOf(check, { classBusy, libraryBusy, nameTaken: namesTaken.has(key) });
    const pick = pickOf(row, picked[check.path]);
    if (pick === "update" || pick === "replace") {
      namesTaken.add(key);
    }
    return { row, pick };
  });
  const replaced = decided.filter(({ pick }) => pick === "replace");
  // A pick that can't be taken now (a job runs since the user chose it) holds the import back.
  const holds = [
    ...new Set(
      decided.flatMap(({ row, pick }) => {
        const reason = row.options.find((option) => option.pick === pick)?.disabledReason;
        return reason ? [reason] : [];
      }),
    ),
  ];
  const held = holds.length > 0;
  const warning = confirming && replaced.length > 0;

  useEffect(() => {
    if (warning) {
      // The warning is read before it is passed: Enter again goes Back, never on to the import.
      backRef.current?.focus();
    }
  }, [warning]);

  const decision = (): ClashDecision => ({
    choices: Object.fromEntries(decided.map(({ row, pick }) => [row.check.path, importChoiceOf(row, pick)])),
    replaces: replaced.map(({ row }) => ({
      digest: row.check.lectures[0]!.digest_file,
      title: row.check.lectures[0]!.title,
      name: row.check.name,
    })),
  });

  const heldNote = held ? (
    <p id={holdId} className="text-caption text-faint-foreground sm:mr-auto sm:self-center">
      {holds.join(". ")}
    </p>
  ) : null;

  return (
    <DialogContent className={warning ? "max-w-lg" : "max-w-2xl"}>
      {warning ? (
        <Fragment key="replace-warning">
          <DialogHeader>
            <DialogTitle>{replaced.length === 1 ? "Replace this lecture?" : "Replace these lectures?"}</DialogTitle>
            <DialogDescription>This can't be undone.</DialogDescription>
          </DialogHeader>
          <div className="flex flex-col gap-2 text-sm text-foreground">
            {replaced.map(({ row }) => (
              <p key={row.check.path}>{replaceWarning(row.check.lectures[0]!.title)}</p>
            ))}
          </div>
          <DialogFooter>
            {heldNote}
            <Button ref={backRef} variant="outline" onClick={() => setConfirming(false)}>
              Back
            </Button>
            <Button
              variant="destructive"
              disabled={held}
              aria-describedby={held ? holdId : undefined}
              onClick={() => settleImportClash(decision())}
            >
              Replace and import
            </Button>
          </DialogFooter>
        </Fragment>
      ) : (
        <Fragment key="choices">
          <DialogHeader>
            <DialogTitle>These names are already in this class</DialogTitle>
            <DialogDescription>
              {decided.length === 1
                ? `A file with this name is already in ${className}. Choose what to do with it.`
                : `These files have the same names as files already in ${className}. Choose what to do with each.`}
            </DialogDescription>
          </DialogHeader>
          <ul className="flex max-h-96 flex-col gap-3 overflow-y-auto">
            {decided.map(({ row, pick }) => (
              <ClashRow
                key={row.check.path}
                row={row}
                pick={pick}
                onPick={(next) => setPicked((prev) => ({ ...prev, [row.check.path]: next }))}
              />
            ))}
          </ul>
          <DialogFooter>
            {heldNote}
            <Button variant="outline" onClick={() => settleImportClash(null)}>
              Cancel
            </Button>
            <Button
              disabled={held}
              aria-describedby={held ? holdId : undefined}
              onClick={() => (replaced.length > 0 ? setConfirming(true) : settleImportClash(decision()))}
            >
              Import
            </Button>
          </DialogFooter>
        </Fragment>
      )}
    </DialogContent>
  );
}

function ClashRow({ row, pick, onPick }: { row: Row; pick: ClashPick; onPick: (pick: ClashPick) => void }) {
  const { check } = row;
  const nameId = useId();
  const hintId = useId();
  const titles = check.lectures.map((lecture) => lecture.title).join(", ");
  const pages = pagesNote(check);
  // One line per reason: Update and Replace can both be held back by the same running job.
  const hints = [...new Set(row.options.flatMap((o) => (o.disabledReason ? [o.disabledReason] : [])))];
  return (
    <li role="group" aria-labelledby={nameId} className="flex flex-col gap-2 rounded-lg border border-border bg-background p-3">
      <div className="flex flex-col gap-0.5">
        <span id={nameId} className="truncate font-medium text-foreground">
          {check.name}
        </span>
        {titles ? <span className="truncate text-small text-muted-foreground">{titles}</span> : null}
        <span className="flex flex-wrap items-center gap-x-2 text-caption text-faint-foreground">
          <span>{row.label}</span>
          {pages ? <span>{pages}</span> : null}
        </span>
        {check.error ? <span className="text-caption text-faint-foreground">{check.error}</span> : null}
      </div>
      {row.options.length > 0 ? (
        <div className="flex flex-col gap-1.5">
          <div role="radiogroup" aria-label={`What to do with ${check.name}`} className="flex flex-wrap gap-1.5">
            {row.options.map((option) => {
              const selected = option.pick === pick;
              return (
                <button
                  key={option.pick}
                  type="button"
                  role="radio"
                  aria-checked={selected}
                  aria-describedby={option.disabledReason ? hintId : undefined}
                  disabled={option.disabledReason !== null}
                  onClick={() => onPick(option.pick)}
                  className={cn(
                    "rounded-lg border px-3 py-1 text-small transition-colors disabled:cursor-not-allowed disabled:opacity-50",
                    selected
                      ? "border-primary bg-card text-foreground ring-1 ring-primary"
                      : "border-border bg-background text-muted-foreground hover:bg-muted",
                    option.pick === "replace" && selected && "border-destructive ring-destructive",
                  )}
                >
                  {PICK_LABEL[option.pick]}
                </button>
              );
            })}
          </div>
          <p className="text-caption text-muted-foreground">{PICK_NOTE[pick]}</p>
          {hints.length > 0 ? (
            <p id={hintId} className="flex flex-col text-caption text-faint-foreground">
              {hints.map((hint) => (
                <span key={hint}>{hint}</span>
              ))}
            </p>
          ) : null}
        </div>
      ) : null}
    </li>
  );
}
