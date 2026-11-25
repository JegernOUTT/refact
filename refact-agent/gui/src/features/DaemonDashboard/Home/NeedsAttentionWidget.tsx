import { AlertTriangle, CheckCircle2 } from "lucide-react";

import { Badge, EmptyState, Icon, Surface } from "../../../components/ui";
import type { DaemonWorker } from "../../../services/refact/daemon";
import type { FailedProjectCron } from "./homeFanout";
import type { DashboardPage } from "../dashboardSlice";
import styles from "./Home.module.css";

type NeedsAttentionWidgetProps = {
  coverageUnknown?: boolean;
  workersUnavailable?: boolean;
  crashedWorkers: DaemonWorker[];
  failedCrons: FailedProjectCron[];
  loading: boolean;
  onNavigate: (page: DashboardPage) => void;
};

export function NeedsAttentionWidget({
  coverageUnknown = false,
  workersUnavailable = false,
  crashedWorkers,
  failedCrons,
  loading,
  onNavigate,
}: NeedsAttentionWidgetProps) {
  const itemCount = crashedWorkers.length + failedCrons.length;
  return (
    <Surface
      as="section"
      className={styles.widget}
      radius="card"
      variant="glass"
      aria-labelledby="attention-heading"
    >
      <div className={styles.widgetHeader}>
        <div>
          <h3 id="attention-heading">Needs attention</h3>
          <p>Actionable daemon and project health signals.</p>
        </div>
        <Icon
          icon={itemCount > 0 ? AlertTriangle : CheckCircle2}
          size="md"
          tone={itemCount > 0 ? "warning" : "success"}
        />
      </div>
      {coverageUnknown && (
        <p className={styles.muted}>
          Scheduled-run health is unavailable for some projects.
        </p>
      )}
      {loading ? (
        <p className={styles.muted}>Checking project health…</p>
      ) : workersUnavailable ? (
        <p role="alert" className={styles.muted}>
          Worker health is unavailable. Last-known information is not a current
          health check.
        </p>
      ) : itemCount === 0 ? (
        <EmptyState
          description={
            coverageUnknown
              ? "No worker failures reported. Scheduled-run coverage is unknown."
              : "Workers and scheduled runs look healthy."
          }
          icon={CheckCircle2}
          title={coverageUnknown ? "No worker alerts" : "All clear"}
        />
      ) : (
        <ul className={styles.list}>
          {crashedWorkers.map((worker) => (
            <li key={worker.project_id}>
              <button
                className={styles.listButton}
                onClick={() => onNavigate("projects")}
                type="button"
              >
                <span className={styles.rowCopy}>
                  <strong>{worker.slug} worker crashed</strong>
                  <span>
                    {worker.last_error ?? "Restart the project worker."}
                  </span>
                </span>
                <Badge tone="danger" variant="soft">
                  Projects
                </Badge>
              </button>
            </li>
          ))}
          {failedCrons.map((cron) => (
            <li key={`${cron.projectId}:${cron.id}`}>
              <button
                className={styles.listButton}
                onClick={() => onNavigate("scheduler")}
                type="button"
              >
                <span className={styles.rowCopy}>
                  <strong>{cron.description} failed</strong>
                  <span>
                    {cron.projectSlug}
                    {cron.error ? ` · ${cron.error}` : ""}
                  </span>
                </span>
                <Badge tone="warning" variant="soft">
                  Scheduler
                </Badge>
              </button>
            </li>
          ))}
        </ul>
      )}
    </Surface>
  );
}
