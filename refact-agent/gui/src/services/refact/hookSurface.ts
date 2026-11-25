import type { BusError } from "./eventBus/client";
import { useBusConnection, useBusProjection } from "./eventBus/store";

const trusts = [
  "global",
  "trusted_project",
  "untrusted_project",
  "installed_plugin",
] as const;
const outcomes = [
  "allow",
  "deny",
  "rewrite",
  "timeout",
  "cancelled",
  "failed",
  "observed",
  "skipped",
] as const;
const verdicts = [
  "allow",
  "deny",
  "rewrite",
  "observed",
  "recursion_blocked",
  "rewrite_accepted",
  "rewrite_refused",
] as const;

export interface HookRegistration {
  event: string;
  kind: "control" | "observation";
  trust: (typeof trusts)[number];
  runs: boolean;
  blocked_reason: string | null;
}

export interface HookRun {
  trust: "global" | "trusted_project";
  outcome: (typeof outcomes)[number];
  decided: boolean;
}

export interface HookActivity {
  event: string;
  kind: "control" | "observation" | "rewrite_revalidation";
  verdict: (typeof verdicts)[number];
  runs: HookRun[];
  run_count: number;
  at_ms: number;
}

export interface HookSurface {
  enabled: boolean;
  registrations: HookRegistration[];
  recent: HookActivity[];
  registered: number;
  runnable: number;
  blocked: number;
  denials: number;
  max_recursion_depth: number;
}

const object = (value: unknown): value is Record<string, unknown> =>
  typeof value === "object" && value !== null && !Array.isArray(value);
const integer = (value: unknown): value is number =>
  typeof value === "number" && Number.isSafeInteger(value) && value >= 0;

function isRegistration(value: unknown): value is HookRegistration {
  return (
    object(value) &&
    typeof value.event === "string" &&
    (value.kind === "control" || value.kind === "observation") &&
    trusts.some((trust) => trust === value.trust) &&
    typeof value.runs === "boolean" &&
    (!value.runs ||
      value.trust === "global" ||
      value.trust === "trusted_project") &&
    (value.blocked_reason === null || typeof value.blocked_reason === "string")
  );
}

function isRun(value: unknown): value is HookRun {
  return (
    object(value) &&
    (value.trust === "global" || value.trust === "trusted_project") &&
    outcomes.some((outcome) => outcome === value.outcome) &&
    typeof value.decided === "boolean"
  );
}

function isActivity(value: unknown): value is HookActivity {
  return (
    object(value) &&
    typeof value.event === "string" &&
    (value.kind === "control" ||
      value.kind === "observation" ||
      value.kind === "rewrite_revalidation") &&
    verdicts.some((verdict) => verdict === value.verdict) &&
    Array.isArray(value.runs) &&
    value.runs.every(isRun) &&
    value.runs.filter((run) => run.decided).length <= 1 &&
    integer(value.run_count) &&
    value.run_count >= value.runs.length &&
    integer(value.at_ms)
  );
}

export function isDenial(activity: HookActivity): boolean {
  return (
    activity.verdict === "deny" ||
    activity.verdict === "recursion_blocked" ||
    activity.verdict === "rewrite_refused"
  );
}

function isHookSurface(value: unknown): value is HookSurface {
  return (
    object(value) &&
    typeof value.enabled === "boolean" &&
    Array.isArray(value.registrations) &&
    value.registrations.every(isRegistration) &&
    Array.isArray(value.recent) &&
    value.recent.every(isActivity) &&
    value.registered === value.registrations.length &&
    value.runnable ===
      value.registrations.filter((entry) => entry.runs).length &&
    value.blocked ===
      value.registrations.filter((entry) => !entry.runs).length &&
    value.denials === value.recent.filter(isDenial).length &&
    integer(value.max_recursion_depth)
  );
}

const topic = { topic: "catalog.hooks" };

export function useHookSurface(): {
  surface: HookSurface | undefined;
  isLoading: boolean;
  error: BusError | { status: "CUSTOM_ERROR" } | undefined;
} {
  const query = useBusProjection<unknown>(topic);
  const connection = useBusConnection();
  const failed = connection.status === "failed";
  const surface =
    !failed && !query.isFetching && !query.isError && isHookSurface(query.data)
      ? query.data
      : undefined;
  return {
    surface,
    isLoading: !failed && query.isFetching,
    error:
      query.error ??
      (failed ? connection.error : undefined) ??
      (!query.isFetching && query.data !== undefined && surface === undefined
        ? { status: "CUSTOM_ERROR" }
        : undefined),
  };
}
