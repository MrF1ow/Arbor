import { useNavigate } from "@tanstack/react-router";
import { ArrowDownCircle, Loader2, RotateCw } from "lucide-react";
import { useEffect } from "react";
import { toast } from "sonner";

import { Button } from "~/components/ui/button";
import {
  APP_UPDATE_POLL_INTERVAL_MS,
  APP_UPDATE_STARTUP_DELAY_MS,
  appUpdatePillLabel,
} from "~/domain/app-update";
import { useAppUpdateStore } from "~/stores/app-update-store";

/** Check quietly 15 s after launch and then hourly. Mounted once, in the app shell. */
export function useAppUpdatePoller() {
  useEffect(() => {
    const store = useAppUpdateStore.getState();
    let interval: ReturnType<typeof setInterval> | undefined;
    const first = setTimeout(() => {
      void useAppUpdateStore.getState().check();
      interval = setInterval(
        () => void useAppUpdateStore.getState().check(),
        APP_UPDATE_POLL_INTERVAL_MS,
      );
    }, APP_UPDATE_STARTUP_DELAY_MS);
    void store.loadStatus();
    return () => {
      clearTimeout(first);
      if (interval) {
        clearInterval(interval);
      }
    };
  }, []);
}

export async function installOrExplain() {
  const ok = await useAppUpdateStore.getState().install();
  if (!ok) {
    const error = useAppUpdateStore.getState().error;
    if (error) {
      toast.error(error);
    }
  }
}

export async function downloadOrExplain() {
  const ok = await useAppUpdateStore.getState().download();
  if (!ok) {
    const error = useAppUpdateStore.getState().error;
    if (error) {
      toast.error(`Update download failed: ${error}`);
    }
  }
}

/** Top-bar button: shown only while an update is on offer, downloading or ready. */
export function AppUpdatePill() {
  const state = useAppUpdateStore();
  const navigate = useNavigate();
  const label = appUpdatePillLabel(state);
  if (!label) {
    return null;
  }
  const busy = state.phase === "downloading" || state.phase === "installing";
  const onClick = () => {
    if (state.phase === "available") {
      // Let the user read what's new and start it from Settings.
      void navigate({ to: "/settings/general" });
    } else if (state.phase === "downloaded") {
      void installOrExplain();
    }
  };
  return (
    <Button
      type="button"
      variant="secondary"
      className="h-6.75 shrink-0 gap-1.5 px-2.5 py-1 text-small"
      disabled={busy}
      data-testid="app-update-pill"
      onClick={onClick}
    >
      {busy ? (
        <Loader2 className="size-icon-sm animate-spin" aria-hidden />
      ) : state.phase === "downloaded" ? (
        <RotateCw className="size-icon-sm" aria-hidden />
      ) : (
        <ArrowDownCircle className="size-icon-sm" aria-hidden />
      )}
      {label}
    </Button>
  );
}
