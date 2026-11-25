import type {
  CreateCronRequest,
  CronTask,
} from "../../../services/refact/schedulerApi";
import { projectApiUrl } from "../../../services/refact/daemon";

export type ProjectCronGroup = {
  projectId: string;
  slug: string;
  tasks: CronTask[];
  error: boolean;
};

export function formatRelativeMs(timestampMs: number): string {
  const remaining = timestampMs - Date.now();
  if (remaining <= 0) return "due";
  const seconds = Math.round(remaining / 1_000);
  if (seconds < 90) return `in ${String(seconds)}s`;
  const minutes = Math.round(seconds / 60);
  if (minutes < 90) return `in ${String(minutes)}m`;
  const hours = Math.floor(minutes / 60);
  if (hours < 48) return `in ${String(hours)}h ${String(minutes % 60)}m`;
  return `in ${String(Math.floor(hours / 24))}d`;
}

async function extractErrorMessage(response: Response): Promise<string> {
  try {
    const data: unknown = await response.json();
    if (data && typeof data === "object") {
      if ("detail" in data && typeof data.detail === "string") {
        return data.detail;
      }
      if ("error" in data && typeof data.error === "string") {
        return data.error;
      }
    }
  } catch {
    return `Scheduler request failed (${String(response.status)})`;
  }
  return `Scheduler request failed (${String(response.status)})`;
}

async function requestJson(
  url: string,
  init: RequestInit = {},
): Promise<unknown> {
  const response = await fetch(url, {
    credentials: "same-origin",
    ...init,
    headers: {
      "Content-Type": "application/json",
      ...init.headers,
    },
  });
  if (!response.ok) {
    throw new Error(await extractErrorMessage(response));
  }
  return (await response.json()) as unknown;
}

export async function createProjectCron(
  daemonBase: string,
  projectId: string,
  request: CreateCronRequest,
): Promise<void> {
  await requestJson(projectApiUrl(daemonBase, projectId, "/scheduler/cron"), {
    method: "POST",
    body: JSON.stringify(request),
  });
}

export async function setProjectCronEnabled(
  daemonBase: string,
  projectId: string,
  id: string,
  enabled: boolean,
): Promise<void> {
  await requestJson(
    projectApiUrl(
      daemonBase,
      projectId,
      `/scheduler/cron/${encodeURIComponent(id)}`,
    ),
    { method: "PATCH", body: JSON.stringify({ enabled }) },
  );
}

export async function runProjectCron(
  daemonBase: string,
  projectId: string,
  id: string,
): Promise<void> {
  await requestJson(
    projectApiUrl(
      daemonBase,
      projectId,
      `/scheduler/cron/${encodeURIComponent(id)}/run`,
    ),
    { method: "POST" },
  );
}

export async function deleteProjectCron(
  daemonBase: string,
  projectId: string,
  id: string,
): Promise<void> {
  await requestJson(
    projectApiUrl(
      daemonBase,
      projectId,
      `/scheduler/cron/${encodeURIComponent(id)}`,
    ),
    { method: "DELETE" },
  );
}
