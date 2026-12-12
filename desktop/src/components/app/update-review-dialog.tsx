import { useQueryClient } from "@tanstack/react-query";
import { useEffect, useId, useRef, useState } from "react";
import { toast } from "sonner";

import { Button } from "~/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "~/components/ui/dialog";
import { Field, FieldError } from "~/components/ui/field";
import { Input } from "~/components/ui/input";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "~/components/ui/table";
import { Tooltip, TooltipContent, TooltipTrigger } from "~/components/ui/tooltip";
import { jobsStartedLines } from "~/domain/jobs";
import { PROVIDER_FALLBACK, signedOutJobMessage } from "~/domain/provider";
import {
  alignmentNote,
  DIGEST_GONE_KEEP_PROGRESS_HINT,
  DIGEST_GONE_NEW_LECTURE_HINT,
  formatRanges,
  isRemoteLibrary,
  MORE_THAN_ONE_LECTURE_HINT,
  relativeToRoot,
  replaceWarning,
  reviewKind,
  selectionsFromRangeValues,
  splitReviewRows,
  validateRangeValue,
  validateRangeValues,
} from "~/domain/update";
import { VIEWER_WRITE_REASON, viewerBlocksWrite } from "~/domain/library-role";
import { fetchAuthStatus } from "~/lib/auth-refresh";
import { suppressWatchForCall } from "~/lib/events";
import { errorMessage, invoke, keepProgress, splitSource } from "~/lib/ipc";
import { pickActiveRoot } from "~/lib/knowledge-root";
import { useEffectiveProvider } from "~/lib/queries/effective-provider";
import { lecturesOfSource, replaceLectureSafely, useLibrary } from "~/lib/queries/library";
import { useStartUpdateMutation } from "~/lib/queries/jobs";
import { qk } from "~/lib/queries/keys";
import { useSettings } from "~/lib/queries/settings";
import { cn } from "~/lib/utils";
import { useJobStore } from "~/stores/job-store";
import { useUpdatePlanStore } from "~/stores/update-plan-store";
import type { PendingSource, UpdatePlan } from "~/domain/types";

function initialRangeValues(pending: PendingSource[]): Record<string, string> {
  const values: Record<string, string> = {};
  for (const p of pending) {
    values[p.path] =
      p.suggested_ranges.length > 0 ? formatRanges(p.suggested_ranges) : "";
  }
  return values;
}

/**
 * The ranges the user typed on the rows of the plan before a re-plan, by the plan that replaced it.
 * Acting on a held row plans again and the form is made anew for the new plan (its key changes):
 * what was typed on the rows that are still there goes across in here, and a plan that came any
 * other way (a watch, an import, an auto update) has no entry and starts from the suggestions.
 */
const carriedRanges = new WeakMap<PendingSource[], Record<string, string>>();

/**
 * What the fields of the form showing each plan read now. A plan that reaches the review while a
 * row's action is out makes a new form; the re-plan that action ends with carries what was typed
 * in that newer form, not in the one it started from (C172).
 */
const shownRanges = new WeakMap<PendingSource[], Record<string, string>>();

/**
 * The ranges the user typed (a field no longer reading its suggestion) on rows that are still in
 * `next`, by path. A row that left the plan takes its range with it, and a row new to the plan has
 * no entry, so it shows its own suggestion.
 */
function typedRangesFor(
  current: PendingSource[],
  values: Record<string, string>,
  next: PendingSource[],
): Record<string, string> {
  const suggested = initialRangeValues(current);
  const stillPending = new Set(next.map((p) => p.path));
  const typed: Record<string, string> = {};
  for (const [path, value] of Object.entries(values)) {
    if (stillPending.has(path) && value !== suggested[path]) {
      typed[path] = value;
    }
  }
  return typed;
}

/** What each field of a plan starts with: the worker's suggestion, or what the user typed before a re-plan. */
function startingRanges(pending: PendingSource[]): Record<string, string> {
  return { ...initialRangeValues(pending), ...carriedRanges.get(pending) };
}

/**
 * One form per plan: a row that changed what it is (a Replace finished, a flag swapped) is a new
 * row, with its own page-range field, so the key names what each row is as well as its file.
 */
function pendingKey(pending: PendingSource[]): string {
  return pending
    .map((p) =>
      [
        p.path,
        p.content_status ?? "",
        p.rebuild === true ? "rebuild" : "",
        p.replace_pending === true ? "replace_pending" : "",
        p.lecture_count ?? "",
      ].join("\u0001"),
    )
    .join("\0");
}

/** Why a held-back row's Replace is off, or null when it is offered (I8, Q165, Q184, Q192, Q218). */
function replaceDisabledReason(p: PendingSource, kind: "different" | "replace_pending"): string | null {
  const lectures = p.lecture_count;
  if (lectures === undefined) {
    return null;
  }
  if (kind === "different" && lectures > 1) {
    return MORE_THAN_ONE_LECTURE_HINT;
  }
  if (lectures === 0) {
    return kind === "different" ? DIGEST_GONE_NEW_LECTURE_HINT : DIGEST_GONE_KEEP_PROGRESS_HINT;
  }
  return null;
}

/** The lecture a Replace confirmed in the review is about to reset. */
type ReplaceTarget = { path: string; course: string; digest: string; title: string };

function filePathDisplay(
  absolutePath: string,
  root: string | null,
): { relative: string; fileName: string; directory: string } {
  const relative = relativeToRoot(absolutePath, root);
  const slash = relative.lastIndexOf("/");
  if (slash === -1) {
    return { relative, fileName: relative, directory: "" };
  }
  return {
    relative,
    fileName: relative.slice(slash + 1),
    directory: relative.slice(0, slash),
  };
}

export function UpdateReviewDialog() {
  const open = useUpdatePlanStore((s) => s.open);
  const pending = useUpdatePlanStore((s) => s.pending);
  const close = useUpdatePlanStore((s) => s.close);
  const appendLog = useJobStore((s) => s.append);
  const skipCancelLogRef = useRef(false);

  if (!pending) {
    return null;
  }

  return (
    <Dialog
      open={open}
      disablePointerDismissal
      onOpenChange={(next) => {
        if (!next) {
          if (!skipCancelLogRef.current) {
            appendLog("Update cancelled before processing.");
          }
          skipCancelLogRef.current = false;
          close();
        }
      }}
    >
      {open ? (
        <UpdateReviewDialogForm
          key={pendingKey(pending)}
          pending={pending}
          skipCancelLogRef={skipCancelLogRef}
        />
      ) : null}
    </Dialog>
  );
}

function UpdateReviewDialogForm({
  pending,
  skipCancelLogRef,
}: {
  pending: PendingSource[];
  skipCancelLogRef: React.MutableRefObject<boolean>;
}) {
  const trigger = useUpdatePlanStore((s) => s.trigger);
  const close = useUpdatePlanStore((s) => s.close);
  const settings = useSettings();
  const activeRoot = pickActiveRoot(settings.data);
  const library = useLibrary(activeRoot);
  const role = library.data?.present === true ? library.data.role : null;
  const viewerBlocked = viewerBlocksWrite(role);
  const effective = useEffectiveProvider(activeRoot);
  const startUpdate = useStartUpdateMutation(activeRoot);
  const queryClient = useQueryClient();
  const appendLog = useJobStore((s) => s.append);
  const inputRefs = useRef<(HTMLInputElement | null)[]>([]);
  const formId = useId();

  // With an SSH worker nothing is held back: every row is an ordinary update row (D23, Q159, Q188).
  const remote = isRemoteLibrary(settings.data, activeRoot);
  // Confirm sends `sendable`; a different file and a "Replace not finished" source are acted on
  // through their own buttons and are never sent by it (Q189, Q199, Q206).
  const { sendable, heldBack } = splitReviewRows(pending, remote);

  const [rangeValues, setRangeValues] = useState(() => startingRanges(pending));
  // What the fields read now, for a re-plan that finishes after the user typed more (C162).
  const rangeValuesRef = useRef(rangeValues);
  useEffect(() => {
    rangeValuesRef.current = rangeValues;
    shownRanges.set(pending, rangeValues);
  }, [pending, rangeValues]);
  const [errors, setErrors] = useState<Record<string, string>>({});
  // The file whose New lecture, Keep progress or Replace is running: the other buttons wait for it.
  const [acting, setActing] = useState<string | null>(null);
  const [replaceTarget, setReplaceTarget] = useState<ReplaceTarget | null>(null);
  // Whether a class owes a synthesis or a commit, which Confirm starts with no file (Q223). Only
  // asked for when no file is left to send: the plan the review was opened with doesn't carry it.
  const [owed, setOwed] = useState(false);

  const fileCount = sendable.length;
  const hasErrors = Object.keys(errors).length > 0;
  const needsOwedCheck = sendable.length === 0 && heldBack.length > 0 && Boolean(activeRoot);

  useEffect(() => {
    if (!needsOwedCheck || !activeRoot) {
      return;
    }
    let current = true;
    invoke<UpdatePlan>("plan_update", { root: activeRoot })
      .then((plan) => {
        if (current) {
          setOwed((plan.synthesis_pending ?? []).length > 0);
        }
      })
      .catch(() => {
        // Nothing is known to be owed, so Confirm stays off.
      });
    return () => {
      current = false;
    };
  }, [needsOwedCheck, activeRoot]);

  const setFieldError = (path: string, message: string | null) => {
    setErrors((prev) => {
      if (!message) {
        if (!(path in prev)) {
          return prev;
        }
        const next = { ...prev };
        delete next[path];
        return next;
      }
      return { ...prev, [path]: message };
    });
  };

  const runValidation = () => {
    const next = validateRangeValues(sendable, rangeValues);
    setErrors(next);
    return next;
  };

  const onCancel = () => {
    appendLog("Update cancelled before processing.");
    skipCancelLogRef.current = true;
    close();
  };

  const onConfirm = async () => {
    const nextErrors = runValidation();
    if (
      Object.keys(nextErrors).length > 0 ||
      // A row's action is out: Enter starts nothing, as the disabled Confirm button doesn't (C174).
      acting !== null ||
      viewerBlocked ||
      !activeRoot ||
      !effective.modelId ||
      !effective.providerId ||
      (sendable.length === 0 && !owed)
    ) {
      return;
    }
    const providerId = effective.providerId;
    const providerLabel = PROVIDER_FALLBACK.find((p) => p.id === providerId)?.label ?? providerId;
    const auth = await fetchAuthStatus(providerId, true);
    if (!auth.authenticated) {
      appendLog(signedOutJobMessage(providerLabel, auth.reason ?? ""));
      return;
    }
    try {
      // No file to send: the update runs only the work a class owes, as the status pill's does.
      const selections = selectionsFromRangeValues(sendable, rangeValues);
      const jobIds = await startUpdate.mutateAsync({
        model: effective.modelId,
        provider: providerId,
        selections,
        trigger,
      });
      // One job per class: each gets its own line.
      for (const line of jobsStartedLines(jobIds)) {
        appendLog(line);
      }
      skipCancelLogRef.current = true;
      close();
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      appendLog(`Update failed to start: ${message}`);
    }
  };

  const onBlurValidate = () => {
    setErrors(validateRangeValues(sendable, rangeValues));
  };

  const onRangeChange = (path: string, pageCount: number, value: string) => {
    setRangeValues((prev) => ({ ...prev, [path]: value }));
    setFieldError(path, validateRangeValue(value, pageCount));
  };

  const onRangeKeyDown = (index: number, event: React.KeyboardEvent<HTMLInputElement>) => {
    if (event.key === "Escape") {
      event.preventDefault();
      onCancel();
      return;
    }
    if (event.key !== "Enter") {
      return;
    }
    event.preventDefault();
    const current = sendable[index]!;
    const fieldError = validateRangeValue(rangeValues[current.path] ?? "", current.page_count);
    setFieldError(current.path, fieldError);
    if (fieldError) {
      return;
    }
    const nextIndex = index + 1;
    if (nextIndex < sendable.length) {
      inputRefs.current[nextIndex]?.focus();
      return;
    }
    const allErrors = validateRangeValues(sendable, rangeValues);
    setErrors(allErrors);
    if (Object.keys(allErrors).length > 0) {
      return;
    }
    void onConfirm();
  };

  /**
   * Plan again after a row was acted on, and show what is left; close when nothing is. A review the
   * user closed while the row's action ran, or while this plan was out, stays closed (C169).
   */
  const replan = async (root: string) => {
    if (!useUpdatePlanStore.getState().open) {
      return;
    }
    const plan = await invoke<UpdatePlan>("plan_update", { root });
    const shown = useUpdatePlanStore.getState();
    if (!shown.open) {
      return;
    }
    if (plan.pending.length === 0) {
      skipCancelLogRef.current = true;
      close();
      return;
    }
    // A newer plan (a watch, an auto-update hand-off, the pill's Update) may have reached the review
    // while the action ran: what the user typed in its form, and its trigger, go across (C172).
    const shownPlan = shown.pending ?? pending;
    const typed =
      shownPlan === pending ? rangeValuesRef.current : (shownRanges.get(shownPlan) ?? {});
    carriedRanges.set(plan.pending, typedRangesFor(shownPlan, typed, plan.pending));
    useUpdatePlanStore.getState().setPendingPlan(plan.pending, true, shown.trigger);
  };

  const refreshLibrary = (root: string) => {
    void queryClient.invalidateQueries({ queryKey: qk.library(root) });
    void queryClient.invalidateQueries({ queryKey: qk.courses(root) });
    void queryClient.invalidateQueries({ queryKey: ["digests", root] });
    void queryClient.invalidateQueries({ queryKey: ["courseOverview", root] });
  };

  /** Run one row's action; a refusal is a plain string and is shown as it is worded. */
  const act = async (path: string, action: (root: string) => Promise<void>) => {
    if (!activeRoot) {
      return;
    }
    setActing(path);
    try {
      await action(activeRoot);
    } catch (error) {
      toast.error(errorMessage(error));
    } finally {
      setActing(null);
    }
  };

  const onNewLecture = (p: PendingSource) =>
    act(p.path, async (root) => {
      // The file moves inside the class folder; that is not a new file to digest on its own. A
      // refusal moved nothing, so the watcher is let go again (C170).
      const lift = suppressWatchForCall(5000);
      try {
        await splitSource(root, p.course, relativeToRoot(p.path, root));
      } catch (error) {
        lift();
        throw error;
      }
      refreshLibrary(root);
      await replan(root);
    });

  const onKeepProgress = (p: PendingSource) =>
    act(p.path, async (root) => {
      await keepProgress(root, p.course, relativeToRoot(p.path, root));
      await replan(root);
    });

  const onReplace = (p: PendingSource) =>
    act(p.path, async (root) => {
      const lectures = await lecturesOfSource(root, p.course, relativeToRoot(p.path, root));
      if (lectures.length === 0) {
        toast.error("Couldn't tell which lecture this file belongs to.");
        return;
      }
      if (lectures.length > 1) {
        toast.error(MORE_THAN_ONE_LECTURE_HINT);
        return;
      }
      setReplaceTarget({ path: p.path, course: p.course, ...lectures[0]! });
    });

  const onReplaceConfirmed = (target: ReplaceTarget) =>
    act(target.path, async (root) => {
      try {
        // The one way every Replace resets a lecture: the lecture's waiting study writes are held
        // so no grade lands on it, and put back if the reset is refused (D18).
        await replaceLectureSafely(queryClient, root, target.course, target.digest);
      } catch (error) {
        setReplaceTarget(null);
        throw error;
      }
      setReplaceTarget(null);
      await replan(root);
    });

  const confirmDisabled =
    viewerBlocked ||
    hasErrors ||
    !effective.modelId ||
    startUpdate.isPending ||
    acting !== null ||
    (sendable.length === 0 && !owed);

  if (replaceTarget) {
    return (
      <DialogContent className="max-w-lg" showCloseButton={false}>
        <DialogHeader>
          <DialogTitle>Replace this lecture?</DialogTitle>
          <DialogDescription>This can't be undone.</DialogDescription>
        </DialogHeader>
        <p className="text-sm text-foreground">{replaceWarning(replaceTarget.title)}</p>
        <DialogFooter>
          <Button
            variant="outline"
            disabled={acting !== null}
            onClick={() => setReplaceTarget(null)}
          >
            Back
          </Button>
          <Button
            variant="destructive"
            disabled={acting !== null}
            onClick={() => void onReplaceConfirmed(replaceTarget)}
          >
            Replace and rebuild
          </Button>
        </DialogFooter>
      </DialogContent>
    );
  }

  return (
    <DialogContent
      className="max-h-dialog-tall max-w-2xl grid-rows-[auto_minmax(0,1fr)_auto]"
      showCloseButton={false}
    >
      <DialogHeader>
        <DialogTitle>Files to process</DialogTitle>
        <DialogDescription>
          {fileCount} file(s) to process.
          {heldBack.length > 0 ? ` ${heldBack.length} file(s) wait for your choice.` : ""} Ranges
          like <code>151-300</code> or <code>40-55, 120-122</code>. Leave blank for the whole file.
        </DialogDescription>
      </DialogHeader>
      <div className="min-h-0 overflow-y-auto">
        <Table>
          <TableHeader>
            <TableRow>
              <TableHead className="w-1/2">File</TableHead>
              <TableHead className="w-16">Pages</TableHead>
              <TableHead>Ranges</TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {pending.map((p) => {
              const kind = reviewKind(p, remote);
              const { relative, fileName, directory } = filePathDisplay(p.path, activeRoot);
              const fileCell = (
                <TableCell className="w-1/2 min-w-0">
                  <Tooltip>
                    <TooltipTrigger
                      render={
                        <span className="block min-w-0">
                          <span className="block truncate text-sm font-medium">{fileName}</span>
                          {directory ? (
                            <span className="block truncate text-2xs text-faint-foreground">
                              {directory}
                            </span>
                          ) : null}
                        </span>
                      }
                    />
                    <TooltipContent>{p.path}</TooltipContent>
                  </Tooltip>
                </TableCell>
              );
              if (kind !== "update") {
                return (
                  <TableRow key={p.path}>
                    {fileCell}
                    <TableCell className="text-muted-foreground">{p.page_count}</TableCell>
                    <TableCell>
                      <HeldRowChoice
                        item={p}
                        kind={kind}
                        disabled={viewerBlocked || acting !== null}
                        viewerBlocked={viewerBlocked}
                        onNewLecture={() => void onNewLecture(p)}
                        onKeepProgress={() => void onKeepProgress(p)}
                        onReplace={() => void onReplace(p)}
                      />
                    </TableCell>
                  </TableRow>
                );
              }
              const index = sendable.indexOf(p);
              const note = alignmentNote(p);
              const ambiguous = p.alignment_status === "ambiguous";
              const inputId = `${formId}-range-${index}`;
              const errorId = `${inputId}-error`;
              const fieldError = errors[p.path];
              return (
                <TableRow key={p.path}>
                  {fileCell}
                  <TableCell className="text-muted-foreground">{p.page_count}</TableCell>
                  <TableCell>
                    <Field data-invalid={Boolean(fieldError)}>
                      <Input
                        id={inputId}
                        ref={(el) => {
                          inputRefs.current[index] = el;
                        }}
                        value={rangeValues[p.path] ?? ""}
                        placeholder="all"
                        aria-label={`Ranges for ${relative}`}
                        aria-invalid={Boolean(fieldError)}
                        aria-describedby={fieldError ? errorId : undefined}
                        onChange={(e) => onRangeChange(p.path, p.page_count, e.target.value)}
                        onBlur={onBlurValidate}
                        onKeyDown={(e) => onRangeKeyDown(index, e)}
                      />
                      {fieldError ? (
                        <FieldError id={errorId}>{fieldError}</FieldError>
                      ) : null}
                      {note ? (
                        <p
                          className={cn(
                            "text-xs",
                            ambiguous ? "text-destructive" : "text-faint-foreground",
                          )}
                        >
                          {note}
                        </p>
                      ) : null}
                    </Field>
                  </TableCell>
                </TableRow>
              );
            })}
          </TableBody>
        </Table>
      </div>
      <DialogFooter>
        <Button variant="outline" onClick={onCancel}>
          Cancel
        </Button>
        <span className="inline-flex" title={viewerBlocked ? VIEWER_WRITE_REASON : undefined}>
          <Button disabled={confirmDisabled} onClick={() => void onConfirm()}>
            Confirm
          </Button>
        </span>
      </DialogFooter>
    </DialogContent>
  );
}

/**
 * What a row Confirm never sends shows instead of a page-range field (RFC I8, Q206): a different
 * file offers New lecture (the one to take) or Replace; a Replace that was confirmed but not
 * finished offers Replace or Keep progress. Replace is off where the lecture can't be reset.
 */
function HeldRowChoice({
  item,
  kind,
  disabled,
  viewerBlocked,
  onNewLecture,
  onKeepProgress,
  onReplace,
}: {
  item: PendingSource;
  kind: "different" | "replace_pending";
  disabled: boolean;
  viewerBlocked: boolean;
  onNewLecture: () => void;
  onKeepProgress: () => void;
  onReplace: () => void;
}) {
  const hintId = useId();
  const reason = replaceDisabledReason(item, kind);
  const different = kind === "different";
  return (
    <div className="flex flex-col gap-1.5" title={viewerBlocked ? VIEWER_WRITE_REASON : undefined}>
      <p className="text-sm font-medium text-foreground">
        {different ? "Looks like a different file" : "Replace not finished"}
      </p>
      <p className="text-xs text-faint-foreground">
        {different
          ? "New lecture keeps the old lecture and digests this file as a new one. Replace rebuilds the old lecture from it."
          : "The new file is stored but its lecture was not reset. Replace removes the lecture's progress and rebuilds it. Keep progress rebuilds it and keeps its progress."}
      </p>
      <div className="flex flex-wrap gap-2">
        {different ? (
          <Button size="sm" disabled={disabled} onClick={onNewLecture}>
            New lecture
          </Button>
        ) : null}
        <Button
          size="sm"
          variant="outline"
          disabled={disabled || reason !== null}
          aria-describedby={reason ? hintId : undefined}
          onClick={onReplace}
        >
          Replace
        </Button>
        {different ? null : (
          <Button size="sm" disabled={disabled} onClick={onKeepProgress}>
            Keep progress
          </Button>
        )}
      </div>
      {reason ? (
        <p id={hintId} className="text-xs text-faint-foreground">
          {reason}
        </p>
      ) : null}
    </div>
  );
}
