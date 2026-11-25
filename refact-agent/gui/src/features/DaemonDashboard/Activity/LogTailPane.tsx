import { useEffect, useMemo, useRef, useState } from "react";

import { Badge, Button, Select, Surface } from "../../../components/ui";
import { useAppSelector, useConfig } from "../../../hooks";
import {
  resolveDaemonLogsUrl,
  useGetEnginesQuery,
  useDaemonLogProjection,
  type DaemonLogSnapshot,
  type DaemonWorker,
} from "../../../services/refact/daemon";
import { newLogLines } from "./activityState";
import styles from "./ActivityPage.module.css";

type LogTailPaneProps = {
  projectIdParam?: string;
  workers: DaemonWorker[];
};

export function LogTailPane({ projectIdParam, workers }: LogTailPaneProps) {
  const config = useConfig();
  const { data: engineSnapshot } = useGetEnginesQuery();
  const [target, setTarget] = useState(projectIdParam ?? "daemon");
  const [downloadError, setDownloadError] = useState<string | null>(null);
  const [downloading, setDownloading] = useState(false);
  const outputRef = useRef<HTMLPreElement>(null);
  const unavailable = target.startsWith("attached:");
  const projectId = target === "daemon" || unavailable ? null : target;
  const log = useDaemonLogProjection(projectId, !unavailable);
  const busStatus = useAppSelector((state) => state.eventBus.status);
  const instance = useAppSelector(
    (state) => state.eventBus.identity?.instance_id,
  );
  const streamStatus =
    unavailable || log.isError
      ? "Unavailable"
      : log.isLoading
        ? "connecting"
        : busStatus;
  const [view, setView] = useState<{
    instance: string;
    target: string;
    frozen?: DaemonLogSnapshot;
    cleared?: DaemonLogSnapshot;
  }>();
  const snapshotAvailable = !!instance && !!log.data && !log.isError;
  const currentView =
    snapshotAvailable && view?.instance === instance && view.target === target
      ? view
      : undefined;
  const frozen = currentView?.frozen;
  const cleared = currentView?.cleared;
  const paused = frozen !== undefined;
  const snapshot = snapshotAvailable ? frozen ?? log.data : undefined;
  const lines = useMemo(
    () => snapshot && newLogLines(snapshot.lines, cleared?.lines),
    [snapshot, cleared],
  );
  const selectedWorker = workers.find(
    (worker) => worker.project_id === projectId,
  );

  useEffect(() => {
    if (projectIdParam) setTarget(projectIdParam);
  }, [projectIdParam]);

  useEffect(() => {
    setDownloadError(null);
  }, [target]);

  useEffect(() => {
    if (
      !snapshotAvailable ||
      view?.instance !== instance ||
      view.target !== target
    )
      setView(undefined);
  }, [snapshotAvailable, target, instance, view]);

  useEffect(() => {
    if (paused) return;
    const output = outputRef.current;
    if (output) output.scrollTop = output.scrollHeight;
  }, [lines, paused]);

  async function downloadLog() {
    setDownloading(true);
    setDownloadError(null);
    try {
      const response = await fetch(
        resolveDaemonLogsUrl(config, projectId, 10_000),
      );
      if (!response.ok) throw new Error(`Download failed (${response.status})`);
      const blob = await response.blob();
      const url = URL.createObjectURL(blob);
      const link = document.createElement("a");
      link.href = url;
      link.download = projectId
        ? `worker-${selectedWorker?.slug ?? projectId}.log`
        : "daemon.log";
      document.body.appendChild(link);
      link.click();
      link.remove();
      URL.revokeObjectURL(url);
    } catch (error) {
      setDownloadError(
        error instanceof Error ? error.message : "Download failed",
      );
    } finally {
      setDownloading(false);
    }
  }

  const statusTone =
    streamStatus === "connected"
      ? "success"
      : streamStatus === "reconnecting"
        ? "warning"
        : "muted";

  return (
    <Surface className={styles.logPane} variant="glass" radius="card">
      <div className={styles.paneHeader}>
        <div>
          <h2>Log tail</h2>
          <p>
            {lines?.length ?? 0} retained lines
            {snapshot !== cleared && snapshot?.retention_boundary
              ? " · Earlier output not retained"
              : ""}
          </p>
        </div>
        <Badge tone={statusTone} variant="soft">
          {streamStatus}
        </Badge>
      </div>
      <div className={styles.logControls}>
        <Select value={target} onValueChange={setTarget}>
          <Select.Trigger aria-label="Choose log source" />
          <Select.Content>
            <Select.Item value="daemon">Daemon log</Select.Item>
            {engineSnapshot?.engines
              .filter((engine) => engine.kind === "attached")
              .map((engine) => (
                <Select.Item key={engine.id} value={engine.id}>
                  {engine.label} (attached)
                </Select.Item>
              ))}
            {workers.map((worker) => (
              <Select.Item key={worker.project_id} value={worker.project_id}>
                {worker.slug}
              </Select.Item>
            ))}
          </Select.Content>
        </Select>
        <Button
          disabled={!snapshotAvailable}
          aria-pressed={paused}
          onClick={() => {
            if (instance && log.data)
              setView({
                instance,
                target,
                cleared,
                frozen: paused ? undefined : log.data,
              });
          }}
          size="sm"
          variant={paused ? "soft" : "ghost"}
        >
          {paused ? "Resume" : "Pause"}
        </Button>
        <Button
          disabled={!snapshotAvailable}
          onClick={() => {
            if (instance && snapshot)
              setView({ instance, target, frozen, cleared: snapshot });
          }}
          size="sm"
          variant="ghost"
        >
          Clear
        </Button>
        <Button
          disabled={unavailable}
          loading={downloading}
          onClick={() => void downloadLog()}
          size="sm"
          variant="ghost"
        >
          Download
        </Button>
      </div>
      {downloadError ? (
        <p className={styles.downloadError} role="alert">
          {downloadError}
        </p>
      ) : null}
      <div className={`${styles.logOutput} scrollX`}>
        <pre ref={outputRef} aria-label="Engine log output" aria-live="off">
          {unavailable
            ? "Live logs unavailable for attached engines. No log request is made."
            : log.isError
              ? "Live log projection unavailable."
              : lines?.length
                ? lines.join("\n")
                : "Waiting for log output…"}
        </pre>
      </div>
    </Surface>
  );
}
