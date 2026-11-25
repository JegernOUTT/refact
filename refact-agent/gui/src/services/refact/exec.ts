import { useEffect, useMemo } from "react";
import { useStore } from "react-redux";
import type { RootState } from "../../app/store";
import { topicKeyId } from "./eventBus/protocol";
import { useAppDispatch } from "../../hooks/useAppDispatch";
import { requestBusTopicReset, useBusTopic } from "./eventBus/store";
import { buildApiUrl } from "./apiUrl";
import { normalizeConnection, type PortOrConnection } from "./chatCommands";

export type ExecStatus =
  | "starting"
  | "running"
  | "exited"
  | "sandbox_launcher_failed"
  | "failed"
  | "killed"
  | "timed_out";

export type ExecSpawnRequest = {
  command?: string;
  argv?: string[];
  cwd?: string;
  env?: Record<string, string>;
  chat_id?: string;
  pty?: boolean;
  rows?: number;
  cols?: number;
  service_name?: string;
};

export type ExecSpawnResponse = {
  process_id: string;
  status: ExecStatus;
  command_preview?: string;
};

export type ExecProcessSnapshot = {
  process_id: string;
  status: ExecStatus;
  command_preview: string;
  created_at_ms: number;
  tty: boolean;
  service_name: string | null;
  exit_code?: number | null;
  ended_at_ms?: number | null;
};

export type ExecListResponse = {
  processes: ExecProcessSnapshot[];
};

export type ExecOutputChunk = {
  seq: number;
  stream: "stdout" | "stderr" | "combined";
  text: string;
  offset?: number;
};

export type ExecKillResponse = {
  process_id: string;
  status: ExecStatus;
};

export type ExecStdinResponse = {
  process_id: string;
  status: ExecStatus;
  bytes_written: number;
  since_seq: number;
  next_seq: number;
  latest_seq: number;
};

export type ExecProcessOutput = {
  mode: "raw" | "transcript";
  start: number;
  next: number;
  chunks: ExecOutputChunk[];
  truncated: boolean;
};

export type ExecProcessPayload = {
  process: ExecProcessSnapshot & { command: string };
  output: ExecProcessOutput;
};

export type ExecProcessDelta =
  | { type: "output"; chunks: ExecOutputChunk[]; next: number }
  | { type: "status"; process: ExecProcessSnapshot };

type ExecProcessHandlers = {
  onCommand?: (command: string) => void;
  onChunks: (chunks: ExecOutputChunk[]) => void;
  onStatus?: (process: ExecProcessSnapshot) => void;
  onError: (error: string | null) => void;
};

const execStatuses = new Set<unknown>([
  "starting",
  "running",
  "exited",
  "sandbox_launcher_failed",
  "failed",
  "killed",
  "timed_out",
]);

function record(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

function counter(value: unknown): value is number {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= 0;
}

function processRow(value: unknown): value is ExecProcessSnapshot {
  return (
    record(value) &&
    typeof value.process_id === "string" &&
    execStatuses.has(value.status) &&
    typeof value.command_preview === "string" &&
    counter(value.created_at_ms) &&
    typeof value.tty === "boolean" &&
    (value.service_name === null || typeof value.service_name === "string") &&
    (value.exit_code == null || Number.isInteger(value.exit_code)) &&
    (value.ended_at_ms == null || counter(value.ended_at_ms))
  );
}

export function isExecList(value: unknown): value is ExecListResponse {
  return (
    record(value) &&
    Array.isArray(value.processes) &&
    value.processes.every(processRow)
  );
}

function outputChunks(value: unknown): value is ExecOutputChunk[] {
  return (
    Array.isArray(value) &&
    value.every(
      (chunk: unknown) =>
        record(chunk) &&
        counter(chunk.seq) &&
        (chunk.stream === "combined" ||
          chunk.stream === "stdout" ||
          chunk.stream === "stderr") &&
        typeof chunk.text === "string" &&
        (chunk.offset === undefined ||
          (counter(chunk.offset) && chunk.offset > chunk.seq)),
    )
  );
}

function processOutput(value: unknown): value is ExecProcessOutput {
  return (
    record(value) &&
    (value.mode === "raw" || value.mode === "transcript") &&
    counter(value.start) &&
    counter(value.next) &&
    value.start <= value.next &&
    typeof value.truncated === "boolean" &&
    outputChunks(value.chunks)
  );
}

function applyChunks(
  mode: ExecProcessOutput["mode"],
  cursor: number,
  chunks: ExecOutputChunk[],
  next: number,
): ExecOutputChunk[] | undefined {
  const pending: ExecOutputChunk[] = [];
  for (const chunk of chunks) {
    const end = mode === "raw" ? chunk.offset : chunk.seq + 1;
    if (end === undefined || chunk.seq > cursor || end > next) return;
    if (end <= cursor) continue;
    if (chunk.seq < cursor) {
      const bytes = new TextEncoder().encode(chunk.text);
      if (bytes.length !== end - chunk.seq) return;
      const start = cursor - chunk.seq;
      if ((bytes[start] & 0xc0) === 0x80) return;
      pending.push({
        ...chunk,
        seq: cursor,
        text: new TextDecoder("utf-8", { ignoreBOM: true }).decode(
          bytes.subarray(start),
        ),
      });
    } else {
      pending.push(chunk);
    }
    cursor = end;
  }
  return cursor >= next ? pending : undefined;
}

export function useExecProcessTopic(
  processId: string | undefined,
  chatId: string,
  variant: "raw" | "transcript",
  source: object | null,
  handlers: ExecProcessHandlers,
) {
  const dispatch = useAppDispatch();
  const interest = useMemo(
    () =>
      source && processId
        ? {
            topic: "exec.process",
            chat_id: chatId,
            resource_id: processId,
            variant,
          }
        : undefined,
    [chatId, processId, source, variant],
  );
  const subscription = useMemo(
    () => ({
      interest,
      next: undefined as number | undefined,
      mode: variant as ExecProcessOutput["mode"],
      resetPending: false,
    }),
    [interest, variant],
  );
  const store = useStore<RootState>();
  useEffect(() => {
    const projectId = store.getState().eventBus.identity?.project_id;
    if (!interest || !projectId) return;
    const id = topicKeyId({
      topic: "exec.process",
      scope: {
        kind: "project",
        project_id: projectId,
        chat_id: chatId,
        resource_id: processId,
        variant,
      },
    });
    if (!store.getState().eventBus.byKey[id]?.ready) return;
    subscription.resetPending = true;
    dispatch(requestBusTopicReset(interest));
  }, [chatId, dispatch, interest, processId, store, subscription, variant]);
  useBusTopic(interest, (frame) => {
    if (
      !interest ||
      frame.scope.kind !== "project" ||
      frame.scope.chat_id !== chatId ||
      frame.scope.resource_id !== processId ||
      frame.scope.variant !== variant
    )
      return;
    const reset = () => {
      if (subscription.resetPending) return;
      subscription.resetPending = true;
      dispatch(requestBusTopicReset(interest));
    };
    const payload = frame.payload;
    if (frame.type === "unavailable") {
      const code =
        record(payload) && typeof payload.code === "string"
          ? ` (${payload.code})`
          : "";
      handlers.onError(`Process output unavailable${code}`);
      return;
    }
    if (
      frame.type === "delta" &&
      (subscription.next === undefined || subscription.resetPending)
    ) {
      reset();
      return;
    }
    if (!record(payload)) {
      handlers.onError("Invalid process output");
      return;
    }
    if (frame.type === "snapshot") {
      const { process, output } = payload;
      if (
        !processRow(process) ||
        process.process_id !== processId ||
        !("command" in process) ||
        typeof process.command !== "string" ||
        !processOutput(output)
      ) {
        handlers.onError("Invalid process snapshot");
        return;
      }
      const cursor =
        subscription.mode === output.mode
          ? subscription.next ?? output.start
          : output.start;
      const chunks = applyChunks(
        output.mode,
        Math.max(cursor, output.start),
        output.chunks,
        output.next,
      );
      if (!chunks) {
        handlers.onError("Invalid process output offsets");
        return;
      }
      subscription.mode = output.mode;
      subscription.next = Math.max(cursor, output.next);
      subscription.resetPending = false;
      handlers.onError(null);
      handlers.onCommand?.(process.command);
      handlers.onChunks(chunks);
      handlers.onStatus?.(process);
    } else if (
      payload.type === "status" &&
      processRow(payload.process) &&
      payload.process.process_id === processId
    ) {
      handlers.onStatus?.(payload.process);
    } else if (
      payload.type === "output" &&
      subscription.next !== undefined &&
      counter(payload.next) &&
      outputChunks(payload.chunks)
    ) {
      const chunks = applyChunks(
        subscription.mode,
        subscription.next,
        payload.chunks,
        payload.next,
      );
      if (!chunks) {
        reset();
        return;
      }
      subscription.next = Math.max(subscription.next, payload.next);
      handlers.onChunks(chunks);
    } else {
      handlers.onError("Invalid process update");
    }
  });
}

export class ExecHttpError extends Error {
  readonly status: number;

  constructor(message: string, status: number) {
    super(message);
    this.name = "ExecHttpError";
    this.status = status;
  }
}

function execUrl(
  connection: PortOrConnection,
  path: string,
  query?: Record<string, string | number | boolean | null | undefined>,
): string {
  return buildApiUrl(normalizeConnection(connection), path, query);
}

function execHeaders(apiKey?: string): Record<string, string> {
  const headers: Record<string, string> = {
    "Content-Type": "application/json",
  };
  if (apiKey) headers.Authorization = `Bearer ${apiKey}`;
  return headers;
}

function execErrorMessage(body: string, status: number): string {
  const text = body.trim();
  if (!text) return `Exec request failed: ${status}`;
  try {
    const parsed: unknown = JSON.parse(text);
    if (
      parsed &&
      typeof parsed === "object" &&
      "detail" in parsed &&
      typeof parsed.detail === "string" &&
      parsed.detail.trim()
    ) {
      return parsed.detail.trim();
    }
  } catch {
    return text;
  }
  return text;
}

async function execRequest<T>(
  connection: PortOrConnection,
  path: string,
  apiKey: string | undefined,
  init?: RequestInit,
  query?: Record<string, string | number | boolean | null | undefined>,
): Promise<T> {
  const response = await fetch(execUrl(connection, path, query), {
    ...init,
    headers: {
      ...execHeaders(apiKey),
      ...init?.headers,
    },
  });
  if (!response.ok) {
    throw new ExecHttpError(
      execErrorMessage(await response.text(), response.status),
      response.status,
    );
  }
  return (await response.json()) as T;
}

export function spawnExec(
  request: ExecSpawnRequest,
  connection: PortOrConnection,
  apiKey?: string,
): Promise<ExecSpawnResponse> {
  return execRequest(connection, "/v1/exec/spawn", apiKey, {
    method: "POST",
    body: JSON.stringify(request),
  });
}

export function killExec(
  processId: string,
  connection: PortOrConnection,
  chatId: string,
  apiKey?: string,
): Promise<ExecKillResponse> {
  return execRequest(
    connection,
    `/v1/exec/${encodeURIComponent(processId)}/kill`,
    apiKey,
    { method: "POST", body: "{}" },
    { chat_id: chatId },
  );
}

export function resizeExec(
  processId: string,
  rows: number,
  cols: number,
  connection: PortOrConnection,
  chatId: string,
  apiKey?: string,
): Promise<Record<string, never>> {
  return execRequest(
    connection,
    `/v1/exec/${encodeURIComponent(processId)}/resize`,
    apiKey,
    {
      method: "POST",
      body: JSON.stringify({ rows, cols, chat_id: chatId }),
    },
  );
}

export function writeProcessStdin(
  processId: string,
  chars: string,
  connection: PortOrConnection,
  chatId: string,
  apiKey?: string,
): Promise<ExecStdinResponse> {
  return execRequest(
    connection,
    `/v1/exec/${encodeURIComponent(processId)}/stdin`,
    apiKey,
    {
      method: "POST",
      body: JSON.stringify({ chars, chat_id: chatId }),
    },
  );
}
