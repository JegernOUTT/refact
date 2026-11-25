import { useState } from "react";

import { Badge, Button, FieldError } from "../../../components/ui";
import { selectConfig } from "../../Config/configSlice";
import { useAppSelector } from "../../../hooks";
import {
  resolveDaemonBaseUrl,
  useGetDaemonSchedulerStatusQuery,
  useGetDaemonInfoQuery,
  useRestartProjectMutation,
} from "../../../services/refact/daemon";
import { isReadyWorker } from "../Projects/projectRagStatus";
import { CreateJobDialog } from "./CreateJobDialog";
import { CrossProjectJobList } from "./CrossProjectJobList";
import {
  deleteProjectCron,
  formatRelativeMs,
  runProjectCron,
  setProjectCronEnabled,
} from "./schedulerFanout";
import type { CronTask } from "../../../services/refact/schedulerApi";
import { useDaemonWorkerProjections } from "./useDaemonWorkerProjections";
import styles from "./Scheduler.module.css";

function clockLabel(status: {
  enabled: boolean;
  jobs: number;
  next_wake_ms: number | null;
}): string {
  const state = status.enabled ? "on" : "off";
  const jobs = `${String(status.jobs)} ${status.jobs === 1 ? "job" : "jobs"}`;
  const wake =
    status.next_wake_ms !== null && status.next_wake_ms > 0
      ? `next wake ${formatRelativeMs(status.next_wake_ms)}`
      : "no wake scheduled";
  return `Clock ${state} · ${jobs} · ${wake}`;
}

export function SchedulerPage() {
  const config = useAppSelector(selectConfig);
  const daemonBase = resolveDaemonBaseUrl(config);
  const {
    data: daemonInfo,
    error: daemonError,
    isLoading,
  } = useGetDaemonInfoQuery();
  const { data: cronStatus } = useGetDaemonSchedulerStatusQuery();
  const [restartProject] = useRestartProjectMutation();

  const workers = daemonInfo?.workers ?? [];
  const cronPending = daemonInfo?.status.cron_pending ?? {};
  const readyWorkers = workers.filter(isReadyWorker);
  const stoppedWorkers = workers.filter((worker) => !isReadyWorker(worker));
  const projections = useDaemonWorkerProjections<CronTask[]>(
    "scheduler.cron",
    readyWorkers.map((worker) => worker.project_id),
  );
  const groups = readyWorkers
    .map((worker) => {
      const projection = projections.get(worker.project_id);
      const tasks = projection?.data;
      return {
        projectId: worker.project_id,
        slug: worker.slug,
        tasks: Array.isArray(tasks) ? tasks : [],
        error: !projection?.isLoading && !Array.isArray(tasks),
      };
    })
    .sort((left, right) => left.slug.localeCompare(right.slug));
  const loading =
    isLoading ||
    [...projections.values()].some((projection) => projection.isLoading);
  const hadErrors = Boolean(daemonError) || groups.some((group) => group.error);

  const [busyTaskId, setBusyTaskId] = useState<string | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);
  const [createOpen, setCreateOpen] = useState(false);
  const [wakingProjectId, setWakingProjectId] = useState<string | null>(null);

  async function withTaskAction(taskId: string, action: () => Promise<void>) {
    setBusyTaskId(taskId);
    setActionError(null);
    try {
      await action();
    } catch (error) {
      setActionError(
        error instanceof Error ? error.message : "Scheduler request failed",
      );
    } finally {
      setBusyTaskId(null);
    }
  }

  const handleRunNow = (projectId: string, id: string) =>
    void withTaskAction(id, () => runProjectCron(daemonBase, projectId, id));

  const handleToggleEnabled = (
    projectId: string,
    id: string,
    enabled: boolean,
  ) =>
    void withTaskAction(id, () =>
      setProjectCronEnabled(daemonBase, projectId, id, enabled),
    );

  const handleDelete = (projectId: string, id: string) =>
    void withTaskAction(id, () => deleteProjectCron(daemonBase, projectId, id));

  async function handleWake(projectId: string) {
    setWakingProjectId(projectId);
    setActionError(null);
    try {
      await restartProject(projectId).unwrap();
    } catch {
      setActionError("Could not wake the project worker.");
    } finally {
      setWakingProjectId(null);
    }
  }

  const taskCounts = Object.fromEntries(
    groups.map((group) => [group.projectId, group.tasks.length]),
  );

  return (
    <section aria-labelledby="scheduler-heading" className={styles.page}>
      <header className={styles.pageHeader}>
        <div>
          <h2 id="scheduler-heading">Scheduler</h2>
          <p>Scheduled jobs across every project the daemon knows about.</p>
        </div>
        <div className={styles.headerSide}>
          {cronStatus ? (
            <Badge
              data-testid="scheduler-clock"
              tone={cronStatus.enabled ? "success" : "muted"}
              variant="soft"
            >
              {clockLabel(cronStatus)}
            </Badge>
          ) : null}
          <Button
            disabled={workers.length === 0}
            onClick={() => setCreateOpen(true)}
            variant="primary"
          >
            New job
          </Button>
        </div>
      </header>

      {hadErrors ? (
        <p className={styles.muted}>
          Some projects did not answer; their jobs may be missing below.
        </p>
      ) : null}
      {actionError ? <FieldError>{actionError}</FieldError> : null}

      <CrossProjectJobList
        busyTaskId={busyTaskId}
        cronPending={cronPending}
        groups={groups}
        loading={loading}
        onDelete={handleDelete}
        onRunNow={handleRunNow}
        onToggleEnabled={handleToggleEnabled}
        onWake={(projectId) => void handleWake(projectId)}
        stoppedWorkers={stoppedWorkers}
        wakingProjectId={wakingProjectId}
      />

      <CreateJobDialog
        daemonBase={daemonBase}
        onOpenChange={setCreateOpen}
        onWake={(projectId) => void handleWake(projectId)}
        open={createOpen}
        taskCounts={taskCounts}
        wakingProjectId={wakingProjectId}
        workers={workers}
      />
    </section>
  );
}
