import { Loader2 } from "lucide-react";

import { downloadOrExplain, installOrExplain } from "~/components/app/app-update";
import { SettingRow } from "~/components/app/settings-section";
import { SettingsGroup } from "~/components/settings/settings-page";
import { Button } from "~/components/ui/button";
import { downloadPercent } from "~/domain/app-update";
import { useAppUpdateStore } from "~/stores/app-update-store";

function lastCheckedLabel(checkedAt: number | null): string {
  if (!checkedAt) {
    return "Not checked yet.";
  }
  return `Last checked ${new Date(checkedAt).toLocaleTimeString([], { hour: "numeric", minute: "2-digit" })}.`;
}

/** Settings › General: the running version, the update on offer and its notes. */
export function AppUpdateSettingsGroup() {
  const state = useAppUpdateStore();
  const { phase, update, disabledReason, currentVersion, error } = state;

  let description: string;
  if (disabledReason) {
    description = disabledReason;
  } else if (phase === "checking") {
    description = "Checking for updates…";
  } else if (update && phase !== "up-to-date") {
    description = `Arbor ${update.version} is available.`;
  } else if (phase === "up-to-date") {
    description = `You're up to date. ${lastCheckedLabel(state.checkedAt)}`;
  } else {
    description = lastCheckedLabel(state.checkedAt);
  }

  let control;
  if (phase === "available") {
    control = (
      <Button size="sm" data-testid="app-update-download" onClick={() => void downloadOrExplain()}>
        Download update
      </Button>
    );
  } else if (phase === "downloading") {
    const percent = downloadPercent(state.progress);
    control = (
      <Button size="sm" disabled>
        <Loader2 className="size-icon-sm animate-spin" aria-hidden />
        {percent === null ? "Downloading…" : `Downloading… ${percent}%`}
      </Button>
    );
  } else if (phase === "downloaded" || phase === "installing") {
    control = (
      <Button
        size="sm"
        disabled={phase === "installing"}
        data-testid="app-update-install"
        onClick={() => void installOrExplain()}
      >
        Restart to update
      </Button>
    );
  } else {
    control = (
      <Button
        variant="secondary"
        size="sm"
        disabled={Boolean(disabledReason) || !currentVersion || phase === "checking"}
        data-testid="app-update-check"
        onClick={() => void useAppUpdateStore.getState().check()}
      >
        {phase === "checking" ? (
          <Loader2 className="size-icon-sm animate-spin" aria-hidden />
        ) : null}
        Check for updates
      </Button>
    );
  }

  return (
    <SettingsGroup title="About Arbor">
      <SettingRow
        label={currentVersion ? `Version ${currentVersion}` : "Version"}
        description={description}
        control={control}
      />
      {error ? (
        <p className="px-4 py-3 text-small text-destructive" role="alert">
          {error}
        </p>
      ) : null}
      {update?.notes && phase !== "up-to-date" ? (
        <div className="px-4 py-3">
          <p className="mb-1.5 text-small font-medium">What's new in {update.version}</p>
          <pre className="max-h-60 overflow-auto font-sans text-small whitespace-pre-wrap text-muted-foreground">
            {update.notes}
          </pre>
        </div>
      ) : null}
    </SettingsGroup>
  );
}
