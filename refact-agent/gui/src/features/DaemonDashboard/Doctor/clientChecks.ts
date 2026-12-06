import type {
  OpenRouterAccountInfoResponse,
  OpenRouterHealthResponse,
  ProviderDefaults,
  ProviderListItem,
} from "../../../services/refact/providers";
import { providerSupportsAccountInfo } from "../../../services/refact/providers";
import { projectApiUrl } from "../../../services/refact/daemon";
import { resolveServerFixAction } from "./fixActions";

const MAX_CONCURRENT_PROJECTS = 3;
const REQUEST_TIMEOUT_MS = 5_000;
const MAX_HEALTH_CHECKS_PER_PROJECT = 3;
const MAX_ACCOUNT_INFO_CHECKS_PER_PROJECT = 3;

const HEALTH_CAPABLE_BASE_PROVIDERS = new Set(["openrouter", "google_gemini"]);

export type DoctorSeverity = "info" | "warning" | "critical";

export const DEFAULT_MODEL_SLOTS = [
  { key: "chat", label: "Chat" },
  { key: "chat_model_2", label: "Secondary chat" },
  { key: "task_planner_agent_model", label: "Task planner" },
  { key: "chat_light", label: "Light chat" },
  { key: "chat_thinking", label: "Thinking chat" },
  { key: "chat_buddy", label: "Buddy chat" },
] as const;

export type DefaultModelSlotKey = (typeof DEFAULT_MODEL_SLOTS)[number]["key"];

export type StaleModelFix = {
  kind: "stale_default_model";
  projectId: string;
  projectSlug: string;
  slotKey: DefaultModelSlotKey;
  staleModel: string;
  availableModels: string[];
  defaults: ProviderDefaults;
};

export type DoctorFix =
  | StaleModelFix
  | { kind: "restart_worker"; projectId: string }
  | { kind: "run_update" }
  | { kind: "open_settings" }
  | { kind: "copy_command"; command: string; label?: string; hint?: string }
  | { kind: "open_project_providers"; projectId: string; projectSlug: string };

export type DoctorFinding = {
  id: string;
  severity: DoctorSeverity;
  message: string;
  detail: string | null;
  fix: DoctorFix | null;
};

export type DoctorProject = {
  projectId: string;
  projectSlug: string;
};

export type ServerFinding = {
  id: string;
  severity: string;
  message: string;
  detail?: string | null;
  fix_action?: string | null;
};

async function fetchWithTimeout(
  url: string,
  signal?: AbortSignal,
): Promise<Response> {
  const controller = new AbortController();
  const timeout = window.setTimeout(
    () => controller.abort(),
    REQUEST_TIMEOUT_MS,
  );
  const abort = () => controller.abort();
  signal?.addEventListener("abort", abort, { once: true });
  try {
    return await fetch(url, {
      credentials: "same-origin",
      signal: controller.signal,
    });
  } finally {
    signal?.removeEventListener("abort", abort);
    window.clearTimeout(timeout);
  }
}

async function fetchJson(url: string, signal?: AbortSignal): Promise<unknown> {
  const response = await fetchWithTimeout(url, signal);
  if (!response.ok) throw new Error("Request failed");
  return (await response.json()) as unknown;
}

export function collectProviderModels(
  providerName: string,
  data: unknown,
): string[] {
  if (!data || typeof data !== "object") return [];
  const models: string[] = [];
  const value = (data as Record<string, unknown>).chat_models;
  if (!Array.isArray(value)) return models;
  for (const entry of value as unknown[]) {
    if (!entry || typeof entry !== "object") continue;
    const name = (entry as { name?: unknown }).name;
    if (typeof name === "string" && name.length > 0) {
      models.push(`${providerName}/${name}`);
    }
  }
  return models;
}

export function staleDefaultModelFindings(
  project: DoctorProject,
  defaults: ProviderDefaults,
  availableModels: string[],
): DoctorFinding[] {
  if (availableModels.length === 0) return [];
  const available = new Set(availableModels);
  const findings: DoctorFinding[] = [];
  for (const slot of DEFAULT_MODEL_SLOTS) {
    const model = defaults[slot.key]?.model?.trim();
    if (!model || available.has(model)) continue;
    findings.push({
      id: `stale_default_model:${project.projectId}:${slot.key}`,
      severity: "critical",
      message: `Default model '${model}' not found on ${project.projectSlug}`,
      detail: `The ${slot.label} slot points at a model no configured provider lists. Pick a replacement and apply it.`,
      fix: {
        kind: "stale_default_model",
        projectId: project.projectId,
        projectSlug: project.projectSlug,
        slotKey: slot.key,
        staleModel: model,
        availableModels,
        defaults,
      },
    });
  }
  return findings;
}

export function providerHealthFinding(
  project: DoctorProject,
  providerName: string,
  result: { status: number; body: OpenRouterHealthResponse | null },
): DoctorFinding | null {
  const unauthorized = result.status === 401 || result.status === 403;
  const unhealthy = result.status === 200 && result.body?.ok === false;
  if (!unauthorized && !unhealthy) return null;
  return {
    id: `provider_health:${project.projectId}:${providerName}`,
    severity: "warning",
    message: `Provider ${providerName} failed its health check on ${project.projectSlug}`,
    detail: unauthorized
      ? "Authentication failed. Update the provider credentials in the project settings."
      : result.body?.message ??
        "The provider reported an unhealthy status. Review its configuration.",
    fix: {
      kind: "open_project_providers",
      projectId: project.projectId,
      projectSlug: project.projectSlug,
    },
  };
}

export function quotaFinding(
  project: DoctorProject,
  providerName: string,
  info: OpenRouterAccountInfoResponse,
  meter?: { id: string; label: string },
): DoctorFinding | null {
  const { limit, remaining, usage } = info.data;
  const exhausted =
    (typeof remaining === "number" && remaining <= 0) ||
    (typeof limit === "number" &&
      typeof usage === "number" &&
      limit > 0 &&
      usage >= limit);
  if (!exhausted) return null;
  return {
    id: `quota:${project.projectId}:${providerName}:${
      meter?.id ?? "account-info"
    }`,
    severity: "warning",
    message: `Quota reached for ${providerName} on ${project.projectSlug}: ${
      meter?.label ?? "reported budget"
    }`,
    detail: meter
      ? "This meter has no remaining allowance. Other limits and budgets may still have room."
      : "The provider reported an exhausted budget. Check the provider’s quota details for its scope and reset.",
    fix: {
      kind: "open_project_providers",
      projectId: project.projectId,
      projectSlug: project.projectSlug,
    },
  };
}

export function checkFailedFinding(
  project: DoctorProject,
  checkName: string,
): DoctorFinding {
  return {
    id: `check_failed:${project.projectId}:${checkName}`,
    severity: "info",
    message: `Check failed: ${checkName} on ${project.projectSlug}`,
    detail:
      "This check is unavailable. The project worker may be busy or unreachable.",
    fix: null,
  };
}

function normalizeSeverity(severity: string): DoctorSeverity {
  return severity === "critical" || severity === "warning" ? severity : "info";
}

export function normalizeServerFindings(
  findings: ServerFinding[],
): DoctorFinding[] {
  return findings.map((finding) => ({
    id: `server:${finding.id}`,
    severity: normalizeSeverity(finding.severity),
    message: finding.message,
    detail: finding.detail ?? null,
    fix: resolveServerFixAction(finding.fix_action),
  }));
}

export async function fetchServerFindings(
  daemonBase: string,
  signal: AbortSignal,
): Promise<DoctorFinding[]> {
  const data = await fetchJson(`${daemonBase}/daemon/v1/doctor`, signal);
  if (
    !data ||
    typeof data !== "object" ||
    !("findings" in data) ||
    !Array.isArray(data.findings)
  ) {
    throw new Error("Invalid daemon doctor report");
  }
  return normalizeServerFindings(data.findings as ServerFinding[]);
}

export type ConfiguredProject = {
  project: DoctorProject;
  configured: ProviderListItem[];
};

function isAborted(signal: AbortSignal): boolean {
  return signal.aborted;
}

async function checkProject(
  daemonBase: string,
  { project, configured }: ConfiguredProject,
  findings: DoctorFinding[],
  signal: AbortSignal,
): Promise<void> {
  const healthProviders = configured
    .filter((provider) =>
      HEALTH_CAPABLE_BASE_PROVIDERS.has(provider.base_provider),
    )
    .slice(0, MAX_HEALTH_CHECKS_PER_PROJECT);
  for (const provider of healthProviders) {
    if (isAborted(signal)) return;
    try {
      const response = await fetchWithTimeout(
        projectApiUrl(
          daemonBase,
          project.projectId,
          `/providers/${encodeURIComponent(provider.name)}/health`,
        ),
        signal,
      );
      let body: OpenRouterHealthResponse | null = null;
      try {
        body = (await response.json()) as OpenRouterHealthResponse;
      } catch {
        body = null;
      }
      const finding = providerHealthFinding(project, provider.name, {
        status: response.status,
        body,
      });
      if (finding) findings.push(finding);
    } catch {
      if (!isAborted(signal)) {
        findings.push(
          checkFailedFinding(project, `${provider.name} provider health`),
        );
      }
    }
  }

  const accountInfoProviders = configured
    .filter((provider) => providerSupportsAccountInfo(provider.base_provider))
    .slice(0, MAX_ACCOUNT_INFO_CHECKS_PER_PROJECT);
  for (const provider of accountInfoProviders) {
    if (signal.aborted) return;
    try {
      const info = (await fetchJson(
        projectApiUrl(
          daemonBase,
          project.projectId,
          `/providers/${encodeURIComponent(provider.name)}/account-info`,
        ),
        signal,
      )) as OpenRouterAccountInfoResponse;
      const finding = quotaFinding(project, provider.name, info);
      if (finding) findings.push(finding);
    } catch {
      continue;
    }
  }
}

export async function runClientChecks(
  daemonBase: string,
  projects: ConfiguredProject[],
  signal: AbortSignal,
): Promise<DoctorFinding[]> {
  const findings: DoctorFinding[] = [];
  let nextIndex = 0;

  async function runWorker() {
    while (nextIndex < projects.length && !signal.aborted) {
      const worker = projects[nextIndex];
      nextIndex += 1;
      await checkProject(daemonBase, worker, findings, signal);
    }
  }

  await Promise.all(
    Array.from(
      { length: Math.min(MAX_CONCURRENT_PROJECTS, projects.length) },
      runWorker,
    ),
  );
  return findings;
}
