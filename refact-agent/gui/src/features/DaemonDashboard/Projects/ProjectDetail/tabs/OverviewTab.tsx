import { useIndexingStatus } from "../../../../../services/refact/ragStatus";
import { Badge, Surface } from "../../../../../components/ui";
import type { DaemonWorker } from "../../../../../services/refact/daemon";
import type { CodeIntelOverview } from "../../../../../services/refact/types";
import { workerPresentation } from "../../projectRagStatus";
import { codeIntelData, useProjectResource } from "../projectResource";
import { WorkerGate } from "../WorkerGate";
import { Fact, ResourceView } from "./shared";
import styles from "../ProjectDetail.module.css";

type OverviewTabProps = {
  worker: DaemonWorker;
};

function parseOverview(data: unknown): CodeIntelOverview | null {
  return codeIntelData<CodeIntelOverview>(data);
}

function formatBytes(bytes: number): string {
  if (bytes >= 1_073_741_824) {
    return `${(bytes / 1_073_741_824).toFixed(1)} GB`;
  }
  return `${Math.max(1, Math.round(bytes / 1_048_576))} MB`;
}

function formatUptime(totalSeconds: number): string {
  if (totalSeconds < 60) return `${Math.max(0, Math.floor(totalSeconds))}s`;
  const hours = Math.floor(totalSeconds / 3_600);
  const minutes = Math.floor((totalSeconds % 3_600) / 60);
  return hours > 0 ? `${hours}h ${minutes}m` : `${minutes}m`;
}

function IndexBrain({ projectId }: { projectId: string }) {
  const indexing = useIndexingStatus(projectId);
  const overview = useProjectResource(
    {
      topic: "codeintel.status",
      project_id: projectId,
      variant: "overview-e30",
    },
    parseOverview,
  );

  return (
    <>
      <Surface className={styles.section} radius="card" variant="glass">
        <h3 className={styles.sectionTitle}>Index brain</h3>
        {indexing.status === "ready" ? (
          <dl className={styles.factGrid}>
            <Fact
              label="CodeGraph"
              value={
                indexing.data.state === "indexing"
                  ? `indexing · ${indexing.data.queued} queued`
                  : indexing.data.state
              }
            />
            <Fact label="Nodes" value={indexing.data.counts?.nodes ?? "—"} />
            <Fact label="Edges" value={indexing.data.counts?.edges ?? "—"} />
            <Fact label="Files" value={indexing.data.counts?.files ?? "—"} />
          </dl>
        ) : indexing.status === "unavailable" ? (
          <p className={styles.muted} role="status">
            Index status is unavailable.
          </p>
        ) : (
          <p className={styles.muted}>Loading…</p>
        )}
      </Surface>
      <Surface className={styles.section} radius="card" variant="glass">
        <h3 className={styles.sectionTitle}>Code graph</h3>
        <ResourceView
          errorText="Code graph overview is unavailable."
          resource={overview}
        >
          {(data) => (
            <dl className={styles.factGrid}>
              <Fact label="Symbols" value={data.counts.nodes} />
              <Fact label="References" value={data.counts.edges} />
              <Fact label="Indexed files" value={data.counts.files} />
              <Fact label="Communities" value={data.community_count} />
              <Fact label="Dead code candidates" value={data.dead_code_count} />
            </dl>
          )}
        </ResourceView>
      </Surface>
    </>
  );
}

export function OverviewTab({ worker }: OverviewTabProps) {
  const presentation = workerPresentation(worker);

  return (
    <div className={styles.tabBody}>
      <Surface className={styles.section} radius="card" variant="glass">
        <h3 className={styles.sectionTitle}>Identity</h3>
        <dl className={styles.factGrid}>
          <Fact label="Slug" value={worker.slug} />
          <Fact label="Root" value={worker.root} mono />
          <Fact label="Project id" value={worker.project_id} mono />
          <Fact label="Pinned" value={worker.pinned ? "Yes" : "No"} />
        </dl>
      </Surface>
      <Surface className={styles.section} radius="card" variant="glass">
        <h3 className={styles.sectionTitle}>Worker</h3>
        <dl className={styles.factGrid}>
          <Fact
            label="State"
            value={
              <Badge tone={presentation.tone} variant="soft">
                {presentation.label}
              </Badge>
            }
          />
          {typeof worker.rss_bytes === "number" ? (
            <Fact label="Memory" value={formatBytes(worker.rss_bytes)} />
          ) : null}
          {typeof worker.cpu_percent === "number" ? (
            <Fact label="CPU" value={`${worker.cpu_percent.toFixed(1)}%`} />
          ) : null}
          {typeof worker.uptime_secs === "number" ? (
            <Fact label="Uptime" value={formatUptime(worker.uptime_secs)} />
          ) : null}
          <Fact label="LSP clients" value={worker.lsp_clients} />
          <Fact label="Busy chats" value={worker.busy_chats} />
          <Fact label="Exec running" value={worker.exec_running} />
        </dl>
        {worker.last_error ? (
          <p className={styles.workerError}>{worker.last_error}</p>
        ) : null}
      </Surface>
      <WorkerGate worker={worker}>
        <IndexBrain projectId={worker.project_id} />
      </WorkerGate>
    </div>
  );
}
