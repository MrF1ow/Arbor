import { useEffect, useRef } from "react";

import { toast } from "~/components/ui/toast";
import { useJobStore } from "~/stores/job-store";
import { useUiStore } from "~/stores/ui-store";

/**
 * One toast per failed job, whichever library or class it ran in. Watching the finished job's id
 * (not just the status) keeps a second failure from being swallowed when two jobs fail in a row.
 */
export function JobFailureToast() {
  const lastFinishedJobId = useJobStore((s) => s.lastFinishedJobId);
  const lastFinishedStatus = useJobStore((s) => s.lastFinishedStatus);
  const prevJobId = useRef(lastFinishedJobId);
  const setLogOpen = useUiStore((s) => s.setLogOpen);

  useEffect(() => {
    if (prevJobId.current !== lastFinishedJobId && lastFinishedStatus === "failed") {
      toast.error("Last job failed", {
        action: {
          label: "View log",
          onClick: () => setLogOpen(true),
        },
      });
    }
    prevJobId.current = lastFinishedJobId;
  }, [lastFinishedJobId, lastFinishedStatus, setLogOpen]);

  return null;
}
