import { useMemo, useRef, useState } from "react";

import type { StudyJobScope } from "~/lib/ipc";
import { VIEWER_WRITE_REASON, viewerBlocksWrite } from "~/domain/library-role";
import { PROVIDER_FALLBACK, signedOutJobMessage } from "~/domain/provider";
import { fetchAuthStatus } from "~/lib/auth-refresh";
import { useEffectiveProvider } from "~/lib/queries/effective-provider";
import type { StudySkill } from "~/lib/queries/jobs";
import { useLibrary } from "~/lib/queries/library";
import { jobForClass, liveStudyCourses, useJobStore } from "~/stores/job-store";

type StudyJobInput = StudyJobScope & {
  course: string;
  force: boolean;
  model: string;
  provider: string;
};

export function useStudyJobLauncher(
  activeRoot: string | null,
  options: {
    /** The skill this launcher starts: a class's own live job for it blocks another one. */
    skill: StudySkill;
    /**
     * The class the button belongs to. Given, `jobDisabled` also holds while that class has a
     * queued or running job for the skill; a view that launches for several classes leaves it
     * out and asks `busyFor(course)` instead.
     */
    course?: string | null;
    mutateAsync: (input: StudyJobInput) => Promise<string>;
    isPending: boolean;
    startedMessage: (jobId: string) => string;
    failedMessage: string;
  },
) {
  const library = useLibrary(activeRoot);
  const role = library.data?.present === true ? library.data.role : null;
  const viewerBlocked = viewerBlocksWrite(role);
  const effective = useEffectiveProvider(activeRoot);
  const appendLog = useJobStore((s) => s.append);
  const [modelHint, setModelHint] = useState<string | null>(null);
  // Class and skill launches that have not answered yet (see `launchStudyJob`).
  const launching = useRef(new Set<string>());

  // Another class's job never blocks this button: the scheduler queues same-class work behind
  // the digest and lets other classes run beside it. What does block it is this class's own
  // queued or running job for the same skill, which a second click would only duplicate (and
  // spend the provider's quota on twice).
  const { skill, course: buttonCourse = null } = options;
  const busyKey = useJobStore((s) =>
    activeRoot ? liveStudyCourses(s, activeRoot, skill).join("\0") : "",
  );
  const busyCourses = useMemo(() => new Set(busyKey ? busyKey.split("\0") : []), [busyKey]);
  const busyFor = (course: string) => busyCourses.has(course);
  const jobDisabled =
    viewerBlocked || options.isPending || (buttonCourse !== null && busyFor(buttonCourse));

  async function launchStudyJob(course: string, force: boolean, opts?: StudyJobScope) {
    if (!activeRoot || viewerBlocked || !effective.providerId) {
      return;
    }
    // A job is in the store only once its start call has answered, and the auth check and that
    // call are both awaited: a click that lands before then is caught by the disabled state only
    // once it renders. The in-flight guard below is set synchronously, so a second launch for the
    // same class and skill makes no second job; the live-job check covers the time after.
    if (jobForClass(useJobStore.getState(), activeRoot, course, skill)) {
      return;
    }
    const providerId = effective.providerId;
    const modelId = effective.modelId?.trim();
    if (!modelId) {
      setModelHint("Select a model in Settings.");
      return;
    }
    const launchKey = `${activeRoot}\0${skill}\0${course}`;
    if (launching.current.has(launchKey)) {
      return;
    }
    launching.current.add(launchKey);
    try {
      setModelHint(null);
      const providerLabel =
        PROVIDER_FALLBACK.find((p) => p.id === providerId)?.label ?? providerId;
      try {
        const auth = await fetchAuthStatus(providerId, true);
        if (!auth.authenticated) {
          appendLog(signedOutJobMessage(providerLabel, auth.reason));
          return;
        }
      } catch (error) {
        appendLog(signedOutJobMessage(providerLabel, String(error)));
        return;
      }
      try {
        const jobId = await options.mutateAsync({
          course,
          force,
          model: modelId,
          provider: providerId,
          ...(opts?.digests && opts.digests.length > 0 ? { digests: opts.digests } : {}),
          ...(opts?.fromText ? { fromText: opts.fromText } : {}),
          ...(opts?.thorough ? { thorough: true } : {}),
        });
        appendLog(options.startedMessage(jobId));
      } catch (error) {
        appendLog(`${options.failedMessage}: ${error}`);
      }
    } finally {
      launching.current.delete(launchKey);
    }
  }

  return {
    viewerBlocked,
    viewerWriteReason: VIEWER_WRITE_REASON,
    modelHint,
    clearModelHint: () => setModelHint(null),
    jobDisabled,
    /** True while `course` has a queued or running job for this launcher's skill. */
    busyFor,
    launchStudyJob,
  };
}
