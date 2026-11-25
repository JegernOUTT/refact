import type { CronTask } from "../../../services/refact/schedulerApi";
import type { DaemonWorker } from "../../../services/refact/daemon";

export type RecentProjectChat = {
  id: string;
  projectId: string;
  projectSlug: string;
  title: string;
  updatedAt: string;
};

export type FailedProjectCron = {
  id: string;
  projectId: string;
  projectSlug: string;
  description: string;
  error: string | null;
};

function cronFailed(task: CronTask): boolean {
  const statuses = [
    task.last_status,
    ...task.recent_runs.map((run) => run.status),
  ]
    .filter((status): status is string => typeof status === "string")
    .map((status) => status.toLowerCase());
  return (
    Boolean(task.last_error) ||
    task.recent_runs.some((run) => Boolean(run.error)) ||
    statuses.some((status) => status === "failed" || status === "error")
  );
}

export function failedProjectCrons(
  worker: DaemonWorker,
  tasks: CronTask[],
): FailedProjectCron[] {
  return tasks.filter(cronFailed).map((cron) => ({
    id: cron.id,
    projectId: worker.project_id,
    projectSlug: worker.slug,
    description: cron.description || "Scheduled task",
    error:
      cron.last_error ??
      cron.recent_runs.find((run) => run.error)?.error ??
      null,
  }));
}
