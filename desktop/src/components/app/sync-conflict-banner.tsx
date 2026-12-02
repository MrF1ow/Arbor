import { useMemo } from "react";

import { Button } from "~/components/ui/button";
import { libraryNameForRoot } from "~/domain/course";
import { syncConflictBannerText } from "~/domain/sync";
import { useSettings } from "~/lib/queries/settings";
import { conflictedRoots, useSyncUiStore } from "~/stores/sync-ui-store";

/**
 * One banner per library held for a sync conflict, whichever library is on screen: the library's
 * jobs wait until the conflict is resolved or the sync aborted, so the user must be able to see
 * why and get to the dialog from anywhere.
 */
export function SyncConflictBanner() {
  const syncStates = useSyncUiStore((s) => s.syncStates);
  const openSyncConflict = useSyncUiStore((s) => s.openSyncConflict);
  const settings = useSettings();
  const roots = useMemo(() => conflictedRoots({ syncStates }), [syncStates]);
  const libraries = settings.data?.knowledge_roots ?? [];

  if (roots.length === 0) {
    return null;
  }
  return (
    <div className="flex shrink-0 flex-col" data-testid="sync-conflict-banners">
      {roots.map((root) => {
        const name = libraryNameForRoot(root, libraries);
        return (
          <div
            key={root}
            role="alert"
            data-testid={`sync-conflict-banner-${name}`}
            className="flex flex-wrap items-center gap-3 border-b border-border bg-destructive-surface px-4 py-2 text-small text-destructive"
          >
            <p className="min-w-0 flex-1">{syncConflictBannerText(name)}</p>
            <Button
              type="button"
              variant="outline"
              size="sm"
              aria-label={`Resolve conflicts in ${name}`}
              onClick={() => openSyncConflict(root)}
            >
              Resolve conflicts
            </Button>
          </div>
        );
      })}
    </div>
  );
}
