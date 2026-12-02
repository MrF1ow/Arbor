import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import type { QueryClient } from "@tanstack/react-query";

import { citationJobArgs } from "~/domain/citations";
import { conceptJobArgs, diagramJobArgs } from "~/domain/concepts";
import { flashcardJobArgs } from "~/domain/flashcards";
import { JOB_START_LABEL } from "~/domain/job-labels";
import { quizJobArgs } from "~/domain/quiz";
import type { JobEventRow, JobSummary, SshWorker, UpdatePlan } from "~/domain/types";
import { invoke, type StudyJobScope } from "~/lib/ipc";
import { qk } from "~/lib/queries/keys";
import { useJobStore } from "~/stores/job-store";

type StudyJobInput = StudyJobScope & {
  course: string;
  force: boolean;
  model: string;
  provider: string;
};

/** `start_study_job` args for the optional lecture scope or passage text; absent when unscoped. */
function scopeArgs(input: StudyJobScope): StudyJobScope {
  return {
    ...(input.digests && input.digests.length > 0 ? { digests: input.digests } : {}),
    ...(input.fromText ? { fromText: input.fromText } : {}),
  };
}

function afterStudyJobStarted(
  queryClient: QueryClient,
  root: string | null,
  jobId: string,
  label?: string,
) {
  useJobStore.getState().start(jobId, { ...(label ? { label } : {}), root });
  if (root) {
    void queryClient.invalidateQueries({ queryKey: qk.jobs(root) });
  }
}

export function useInitArborDb(root: string | null) {
  return useQuery({
    queryKey: qk.arborDb(root ?? ""),
    enabled: Boolean(root),
    staleTime: Number.POSITIVE_INFINITY,
    queryFn: () => invoke("init_arbor_db", { root: root! }),
  });
}

export function useJobs(root: string | null) {
  const dbReady = useInitArborDb(root);
  return useQuery({
    queryKey: qk.jobs(root ?? ""),
    enabled: Boolean(root) && dbReady.isSuccess,
    queryFn: () => invoke<JobSummary[]>("list_jobs", { root: root!, limit: 15 }),
  });
}

export function useJobEvents(root: string | null, jobId: string | null) {
  return useQuery({
    queryKey: qk.jobEvents(root ?? "", jobId ?? ""),
    enabled: Boolean(root && jobId),
    queryFn: () =>
      invoke<JobEventRow[]>("get_job_events", { root: root!, jobId: jobId! }),
  });
}

export function usePlanUpdateMutation(root: string | null) {
  return useMutation({
    mutationFn: () => invoke<UpdatePlan>("plan_update", { root: root! }),
  });
}

/**
 * An Update starts one job per class, so `start_update` hands back a list of job ids (empty
 * when a folder-watch update found every class already queued). The job store still follows
 * one job: the last one started. The multi-job store replaces this.
 */
export function startUpdateJobsInStore(jobIds: string[], root: string | null) {
  for (const jobId of jobIds) {
    useJobStore.getState().start(jobId, { isUpdate: true, label: JOB_START_LABEL.update, root });
  }
}

export function useStartUpdateMutation(root: string | null) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (input: Record<string, unknown>) =>
      invoke<string[]>("start_update", { root: root!, ...input }),
    onSuccess: (jobIds) => {
      startUpdateJobsInStore(jobIds, root);
      if (root) {
        void queryClient.invalidateQueries({ queryKey: qk.jobs(root) });
      }
    },
  });
}

/** Cancel one job: a waiting one is dropped at once, a running one is told to stop. */
export function useCancelJobMutation() {
  return useMutation({
    mutationFn: (jobId: string) => invoke("cancel_job", { jobId }),
  });
}

export function useCancelAllJobsMutation() {
  return useMutation({
    mutationFn: () => invoke("cancel_all_jobs"),
  });
}

/** The old single-job Cancel: it now cancels every job, as `cancel_update` does in Rust. */
export function useCancelUpdateMutation() {
  return useCancelAllJobsMutation();
}

export function useStartStudyJobMutation(root: string | null) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (args: Record<string, unknown>) =>
      invoke<string>("start_study_job", args),
    onSuccess: (jobId, args) => {
      const skill = typeof args.skill === "string" ? args.skill : "";
      const labelBySkill: Record<string, string> = {
        flashcards: JOB_START_LABEL.flashcards,
        quiz: JOB_START_LABEL.quiz,
        concepts: JOB_START_LABEL.concepts,
        diagrams: JOB_START_LABEL.diagrams,
        citations: JOB_START_LABEL.citations,
      };
      afterStudyJobStarted(queryClient, root, jobId, labelBySkill[skill]);
    },
  });
}

export function useStartFlashcardJobMutation(root: string | null) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (input: StudyJobInput) =>
      invoke<string>(
        "start_study_job",
        {
          ...flashcardJobArgs(root!, input.course, input.force, input.model, input.provider),
          ...scopeArgs(input),
        },
      ),
    onSuccess: (jobId) =>
      afterStudyJobStarted(queryClient, root, jobId, JOB_START_LABEL.flashcards),
  });
}

export function useStartQuizJobMutation(root: string | null) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (input: StudyJobInput) =>
      invoke<string>(
        "start_study_job",
        {
          ...quizJobArgs(root!, input.course, input.force, input.model, input.provider),
          ...scopeArgs(input),
        },
      ),
    onSuccess: (jobId) => afterStudyJobStarted(queryClient, root, jobId, JOB_START_LABEL.quiz),
  });
}

export function useStartConceptJobMutation(root: string | null) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (input: StudyJobInput) =>
      invoke<string>(
        "start_study_job",
        {
          ...conceptJobArgs(root!, input.course, input.force, input.model, input.provider),
          ...scopeArgs(input),
        },
      ),
    onSuccess: (jobId) =>
      afterStudyJobStarted(queryClient, root, jobId, JOB_START_LABEL.concepts),
  });
}

export function useStartDiagramJobMutation(root: string | null) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (input: StudyJobInput) =>
      invoke<string>(
        "start_study_job",
        {
          ...diagramJobArgs(root!, input.course, input.force, input.model, input.provider),
          ...scopeArgs(input),
        },
      ),
    onSuccess: (jobId) =>
      afterStudyJobStarted(queryClient, root, jobId, JOB_START_LABEL.diagrams),
  });
}

export function useStartCitationJobMutation(root: string | null) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (input: StudyJobInput) =>
      invoke<string>(
        "start_study_job",
        {
          ...citationJobArgs(root!, input.course, input.force, input.model, input.provider),
          ...scopeArgs(input),
        },
      ),
    onSuccess: (jobId) =>
      afterStudyJobStarted(queryClient, root, jobId, JOB_START_LABEL.citations),
  });
}

export function useTestWorkerConnectionMutation() {
  return useMutation({
    mutationFn: (worker: SshWorker) => invoke<string>("test_worker_connection", { worker }),
  });
}
