import type { DaemonWorker } from "../../../services/refact/daemon";
import { useIndexingStatus } from "../../../services/refact/ragStatus";

export function useProjectIndexingStatus(
  _daemonBase: string,
  projectId: string,
) {
  return useIndexingStatus(projectId);
}

export function workerStateName(worker: DaemonWorker): string {
  const state: unknown = worker.state;
  return typeof state === "string" ? state : "failed";
}

export function isReadyWorker(worker: DaemonWorker): boolean {
  return workerStateName(worker) === "ready";
}

export type WorkerPresentation = {
  label: string;
  tone: "success" | "warning" | "danger" | "muted";
};

export function workerPresentation(worker: DaemonWorker): WorkerPresentation {
  switch (workerStateName(worker)) {
    case "ready":
      return { label: "Ready", tone: "success" };
    case "starting":
      return { label: "Starting", tone: "warning" };
    case "stopping":
      return { label: "Stopping", tone: "warning" };
    case "crashed":
    case "failed":
      return { label: "Crashed", tone: "danger" };
    default:
      return { label: "Stopped", tone: "muted" };
  }
}
