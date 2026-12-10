import { fullRunCalls, tightestWindow } from "~/domain/full-run";
import type { UsageWindow } from "~/domain/usage";
import { useEffectiveProvider } from "~/lib/queries/effective-provider";
import { useDigests } from "~/lib/queries/library";
import { useProviderUsage } from "~/lib/queries/provider-usage";

/** What a Build full run will spend, for its confirm dialog and the empty state's picker. */
export type FullRunFacts = {
  lectures: number;
  calls: number;
  /** The provider's window closest to its limit; null when the provider reports none. */
  usage: UsageWindow | null;
};

export function useFullRunFacts(root: string | null, course: string): FullRunFacts {
  const digests = useDigests(root, course);
  const effective = useEffectiveProvider(root);
  const usage = useProviderUsage(effective.providerId);
  const lectures = digests.data?.length ?? 0;
  return {
    lectures,
    calls: fullRunCalls(lectures),
    usage: usage.data ? tightestWindow(usage.data.windows) : null,
  };
}
