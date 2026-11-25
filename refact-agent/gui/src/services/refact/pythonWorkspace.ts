import { useMemo } from "react";
import { useBusProjection } from "./eventBus/store";

export type PythonWorkspace = {
  schema: 1;
  chat_id: string;
  exists: boolean;
  workspace_dir: string;
  artifacts_dir: string;
  session: {
    status: "none" | "idle" | "running" | "background";
    live: boolean;
    state_persisted: boolean;
    state_bytes: number;
    saved_at_ms: number | null;
    last_run_id: string | null;
    reset_reason: string | null;
    variables: { name: string; type_name: string }[];
    variables_truncated: boolean;
    /** Optional: total variables in the session when the list was capped. */
    variables_total?: number;
    /** Optional: the last run restored this session from disk. */
    last_run_restored?: boolean;
    /** Optional: the variables could not be listed, so an empty list says nothing. */
    variables_unknown?: boolean;
  };
  artifacts: {
    path: string;
    rel_path: string;
    bytes: number;
    modified_at_ms: number;
  }[];
  artifacts_truncated: boolean;
  runs: {
    run_id: string;
    status: string;
    started_at_ms: number;
    finished_at_ms: number | null;
    calls_total: number;
    background: boolean;
    /** Optional one-sentence description of what the run's script does. */
    description?: string;
    /** Optional count of the run's model calls. */
    llm_calls?: number;
    /** Optional count of the displays the run showed. */
    displays_total?: number;
    /** Optional count of the engine changes the run applied. */
    engine_changes?: number;
    /** Optional: the run's scripts could write files only under ARTIFACTS_DIR. */
    read_only?: boolean;
  }[];
  runs_truncated: boolean;
  disk: { workspace_bytes: number; quota_bytes: number };
};
const record = (value: unknown): value is Record<string, unknown> =>
  typeof value === "object" && value !== null && !Array.isArray(value);
const count = (value: unknown): value is number =>
  typeof value === "number" && Number.isSafeInteger(value) && value >= 0;
const nullableString = (value: unknown) =>
  value === null || typeof value === "string";
/** Copy of a record without the listed optional keys whose value fails its check. */
function keepValid(
  value: Record<string, unknown>,
  checks: Record<string, (item: unknown) => boolean>,
): Record<string, unknown> {
  return Object.fromEntries(
    Object.entries(value).filter(
      ([key, item]) => !(key in checks) || checks[key](item),
    ),
  );
}
const isString = (value: unknown) => typeof value === "string";
const isBoolean = (value: unknown) => typeof value === "boolean";
export function dropInvalidOptionals(value: unknown): unknown {
  if (!record(value) || !record(value.session)) return value;
  const result = {
    ...value,
    session: {
      ...keepValid(value.session, {
        variables_total: count,
        last_run_restored: isBoolean,
        variables_unknown: isBoolean,
      }),
      variables: Array.isArray(value.session.variables)
        ? value.session.variables.map((variable: unknown) =>
            record(variable)
              ? { name: variable.name, type_name: variable.type_name }
              : variable,
          )
        : value.session.variables,
    },
    runs: Array.isArray(value.runs)
      ? value.runs.map((run: unknown) =>
          record(run)
            ? keepValid(run, {
                description: isString,
                code_preview: () => false,
                llm_calls: count,
                displays_total: count,
                engine_changes: count,
                read_only: isBoolean,
              })
            : run,
        )
      : value.runs,
  };
  return keepValid(result, {
    displays: () => false,
    displays_truncated: () => false,
  });
}
const list = (
  value: unknown,
  guard: (item: Record<string, unknown>) => boolean,
) =>
  Array.isArray(value) &&
  value.every((item: unknown) => record(item) && guard(item));
export function isPythonWorkspace(value: unknown): value is PythonWorkspace {
  if (!record(value) || !record(value.session) || !record(value.disk))
    return false;
  const session = value.session;
  return (
    value.schema === 1 &&
    typeof value.chat_id === "string" &&
    typeof value.exists === "boolean" &&
    typeof value.workspace_dir === "string" &&
    typeof value.artifacts_dir === "string" &&
    typeof session.status === "string" &&
    ["none", "idle", "running", "background"].includes(session.status) &&
    typeof session.live === "boolean" &&
    typeof session.state_persisted === "boolean" &&
    count(session.state_bytes) &&
    (session.saved_at_ms === null || count(session.saved_at_ms)) &&
    nullableString(session.last_run_id) &&
    nullableString(session.reset_reason) &&
    typeof session.variables_truncated === "boolean" &&
    (session.variables_total === undefined || count(session.variables_total)) &&
    (session.last_run_restored === undefined ||
      isBoolean(session.last_run_restored)) &&
    (session.variables_unknown === undefined ||
      isBoolean(session.variables_unknown)) &&
    list(
      session.variables,
      (v) => typeof v.name === "string" && typeof v.type_name === "string",
    ) &&
    typeof value.artifacts_truncated === "boolean" &&
    list(
      value.artifacts,
      (v) =>
        typeof v.path === "string" &&
        typeof v.rel_path === "string" &&
        count(v.bytes) &&
        count(v.modified_at_ms),
    ) &&
    typeof value.runs_truncated === "boolean" &&
    list(
      value.runs,
      (v) =>
        typeof v.run_id === "string" &&
        typeof v.status === "string" &&
        count(v.started_at_ms) &&
        (v.finished_at_ms === null || count(v.finished_at_ms)) &&
        count(v.calls_total) &&
        typeof v.background === "boolean" &&
        (v.description === undefined || isString(v.description)) &&
        (v.llm_calls === undefined || count(v.llm_calls)) &&
        (v.displays_total === undefined || count(v.displays_total)) &&
        (v.engine_changes === undefined || count(v.engine_changes)) &&
        (v.read_only === undefined || isBoolean(v.read_only)),
    ) &&
    count(value.disk.workspace_bytes) &&
    count(value.disk.quota_bytes)
  );
}
export function parsePythonWorkspace(
  value: unknown,
  chatId: string,
): PythonWorkspace | undefined {
  const data = dropInvalidOptionals(value);
  if (!isPythonWorkspace(data) || data.chat_id !== chatId) return undefined;
  return {
    ...data,
    session: {
      ...data.session,
      variables: data.session.variables.slice(0, 500),
      variables_truncated:
        data.session.variables_truncated || data.session.variables.length > 500,
    },
    artifacts: data.artifacts.slice(0, 500),
    artifacts_truncated:
      data.artifacts_truncated || data.artifacts.length > 500,
    runs: data.runs.slice(0, 500),
    runs_truncated: data.runs_truncated || data.runs.length > 500,
  };
}

export function usePythonWorkspace(chatId: string | null | undefined) {
  const { data, isLoading, isError, isFetching, refetch } =
    useBusProjection<unknown>(
      chatId ? { topic: "python.workspace", chat_id: chatId } : undefined,
    );
  const currentData = useMemo(
    () =>
      chatId && data !== undefined
        ? parsePythonWorkspace(data, chatId)
        : undefined,
    [chatId, data],
  );
  return {
    currentData: isError ? undefined : currentData,
    isLoading,
    isError: isError || (data !== undefined && currentData === undefined),
    isFetching,
    refresh: refetch,
  };
}
