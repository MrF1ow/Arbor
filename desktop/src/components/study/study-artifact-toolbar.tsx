import { RefreshCw } from "lucide-react";
import { useState, type ReactNode } from "react";

import { UnsavedBadge } from "~/components/app/unsaved-badge";
import { BuildFullDialog } from "~/components/study/build-full";
import type { FullRunFacts } from "~/components/study/use-full-run-facts";
import { useStudyModelLabel } from "~/components/study/use-study-model-label";
import { Button } from "~/components/ui/button";
import type { FullRunKind } from "~/domain/full-run";
import { VIEWER_WRITE_REASON } from "~/domain/library-role";

/** The thorough whole-class run: its button opens a confirm that names what it will spend. */
export type BuildFullOption = {
  kind: FullRunKind;
  className: string;
  facts: FullRunFacts;
  onConfirm: () => void;
};

/**
 * "Digests updated since last generation.", Refresh from digests, Build full deck/quiz, and the
 * model that would run it.
 */
export function StudyArtifactToolbar({
  stale,
  viewerBlocked,
  jobDisabled,
  onRefresh,
  buildFull,
  modelHint,
  trailing,
}: {
  stale: boolean;
  viewerBlocked: boolean;
  jobDisabled: boolean;
  onRefresh: () => void;
  /** "Build full deck…": every topic of every lecture, after a confirm. */
  buildFull?: BuildFullOption;
  modelHint: string | null;
  /** Pinned to the right end of the row (Restart on the quiz). */
  trailing?: ReactNode;
}) {
  const modelLabel = useStudyModelLabel();
  const [confirmOpen, setConfirmOpen] = useState(false);
  return (
    <div className="flex w-full flex-wrap items-center gap-2 text-caption text-muted-foreground">
      {stale ? (
        <span className="inline-flex items-center gap-1 text-faint-foreground">
          <RefreshCw className="size-icon-sm" aria-hidden />
          Digests updated since last generation.
        </span>
      ) : null}
      <UnsavedBadge />
      <Button
        type="button"
        variant="ghost"
        size="xs"
        disabled={jobDisabled}
        title={viewerBlocked ? VIEWER_WRITE_REASON : undefined}
        onClick={onRefresh}
      >
        Refresh from digests
      </Button>
      {buildFull ? (
        <Button
          type="button"
          variant="ghost"
          size="xs"
          disabled={jobDisabled}
          title={viewerBlocked ? VIEWER_WRITE_REASON : undefined}
          onClick={() => setConfirmOpen(true)}
        >
          Build full {buildFull.kind}…
        </Button>
      ) : null}
      {buildFull ? (
        <BuildFullDialog
          open={confirmOpen}
          onOpenChange={setConfirmOpen}
          kind={buildFull.kind}
          className={buildFull.className}
          facts={buildFull.facts}
          onConfirm={buildFull.onConfirm}
        />
      ) : null}
      {modelHint ? <span>{modelHint}</span> : modelLabel ? <span>{modelLabel}</span> : null}
      {trailing ? <div className="ml-auto">{trailing}</div> : null}
    </div>
  );
}
