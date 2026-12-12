import type { ContextType } from "react";
import {
  normalizePythonRunExtra,
  type PythonDisplay,
  type PythonRunExtra,
  type ToolResult,
} from "../../../services/refact/types";
import type { ToolJobResultsContext } from "./ToolJobResultsContext";

const EMPTY_DISPLAYS: PythonDisplay[] = [];

export function pythonRunResult(
  jobs: ContextType<typeof ToolJobResultsContext>,
  toolCallId: string,
  result: ToolResult | undefined,
) {
  const delivered = (jobs[toolCallId] ?? [])
    .map((job) => job.message)
    .filter((message) => message.role === "tool")
    .reverse();
  for (const message of delivered) {
    const normalized = normalizePythonRunExtra(message.extra?.python);
    if (normalized)
      return {
        message,
        extra: normalized,
        rawContent: typeof message.content === "string" ? message.content : "",
      };
  }
  return {
    message: result,
    extra: normalizePythonRunExtra(result?.extra?.python),
    rawContent: typeof result?.content === "string" ? result.content : "",
  };
}

export function pythonDisplayProps(
  toolCallId: string,
  extra: PythonRunExtra | undefined,
  liveDisplays: readonly PythonDisplay[] | undefined,
) {
  const displays = (extra ? extra.displays : liveDisplays) ?? EMPTY_DISPLAYS;
  if (displays.length === 0 && (extra?.displays_total ?? 0) === 0) return null;
  return {
    displays,
    total: extra?.displays_total,
    baseDir: extra?.workspace_dir ? extra.workspace_dir : undefined,
    runKey: toolCallId || undefined,
  };
}
