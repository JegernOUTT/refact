import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import { useAppSelector } from "../../../hooks/useAppSelector";
import {
  selectCapabilities,
  selectConfig,
} from "../../../features/Config/configSlice";
import {
  getEngineEndpointIdentity,
  hasUsableEngineEndpoint,
} from "../../../services/refact/apiUrl";
import { killExec, useExecProcessTopic } from "../../../services/refact/exec";
import { canSubscribe } from "../../../services/refact/eventBus/account";
import type { ToolEnrichmentReference } from "../../../services/refact/types";
import { ideOpenFile } from "../../../hooks/useEventBusForIDE";
import { usePostMessage } from "../../../hooks/usePostMessage";

type ActionState = {
  source: object;
  stopping?: boolean;
  error?: string;
};

export const MAX_TRANSCRIPT_CHARS = 30_000;

function errorText(cause: unknown): string {
  return cause instanceof Error ? cause.message : String(cause);
}

export function useExecProcessActions(
  processId: string | undefined,
  threadId: string,
  toolCallId: string | undefined,
  logPath: string | null,
) {
  const config = useAppSelector(selectConfig);
  const capabilities = useAppSelector(selectCapabilities);
  const postMessage = usePostMessage();
  const host = config.host;
  const endpointIdentity = getEngineEndpointIdentity(config);
  const canAccessProcess = canSubscribe("exec.process");
  const canReadTranscript = Boolean(
    canAccessProcess &&
      processId &&
      threadId &&
      hasUsableEngineEndpoint(config),
  );
  const canOpenInIde =
    capabilities.openFileInIde &&
    ((host === "vscode" && typeof window.acquireVsCodeApi === "function") ||
      (host === "jetbrains" &&
        typeof window.postIntellijMessage === "function") ||
      (host === "ide" &&
        (typeof window.acquireVsCodeApi === "function" ||
          typeof window.postIntellijMessage === "function")));
  const source = useMemo(
    () => ({
      endpointIdentity,
      threadId,
      toolCallId,
      processId,
      logPath,
      apiKey: config.apiKey,
      canReadTranscript,
      canOpenInIde,
    }),
    [
      endpointIdentity,
      threadId,
      toolCallId,
      processId,
      logPath,
      config.apiKey,
      canReadTranscript,
      canOpenInIde,
    ],
  );
  const sourceRef = useRef<object | null>(source);
  sourceRef.current = source;
  const [state, setState] = useState<ActionState | null>(null);
  const current = state?.source === source ? state : null;
  useEffect(() => {
    sourceRef.current = source;
    return () => {
      sourceRef.current = null;
    };
  }, [source]);

  const openLog = useCallback(() => {
    if (!logPath || !canOpenInIde) return;
    try {
      postMessage(ideOpenFile({ file_path: logPath }));
    } catch (cause) {
      setState({ source, error: errorText(cause) });
    }
  }, [canOpenInIde, logPath, postMessage, source]);

  const openPath = useCallback(
    (reference: ToolEnrichmentReference) => {
      if (!canOpenInIde) return;
      postMessage(
        ideOpenFile({
          file_path: reference.target,
          line: reference.line1 ?? undefined,
        }),
      );
    },
    [canOpenInIde, postMessage],
  );

  const [openedSource, setOpenedSource] = useState<object | null>(null);
  const [transcriptState, setTranscript] = useState<{
    source: object;
    content?: string;
    error?: string;
  } | null>(null);
  const transcriptOpen = openedSource === source && canReadTranscript;
  const transcript =
    transcriptOpen && transcriptState?.source === source
      ? transcriptState
      : null;
  const busError = useAppSelector((state) => state.eventBus.error);
  useExecProcessTopic(
    processId,
    threadId,
    "transcript",
    transcriptOpen ? source : null,
    {
      onChunks(chunks) {
        const output = chunks.map((chunk) => chunk.text).join("");
        setTranscript((previous) => ({
          source,
          content: (
            (previous?.source === source ? previous.content ?? "" : "") + output
          ).slice(-MAX_TRANSCRIPT_CHARS),
        }));
      },
      onError(error) {
        if (error)
          setTranscript((previous) => ({
            source,
            error,
            content: previous?.source === source ? previous.content : undefined,
          }));
      },
    },
  );
  const closeTranscript = () => {
    setTranscript(null);
    setOpenedSource(null);
  };
  const toggleTranscript = () => {
    if (transcriptOpen) closeTranscript();
    else setOpenedSource(source);
  };

  const stop = useCallback(async () => {
    if (!canReadTranscript || !processId || current?.stopping) return;
    setState({ source, stopping: true });
    try {
      await killExec(processId, config, threadId, config.apiKey ?? undefined);
      if (sourceRef.current === source) setState(null);
    } catch (cause) {
      if (sourceRef.current !== source) return;
      setState({ source, error: errorText(cause) });
    }
  }, [
    canReadTranscript,
    config,
    current?.stopping,
    processId,
    source,
    threadId,
  ]);

  return {
    canOpenInIde,
    canAccessProcess,
    canReadTranscript,
    state: current,
    openLog,
    openPath,
    transcriptOpen,
    transcriptContent:
      !transcript?.error && !busError ? transcript?.content : undefined,
    transcriptError: transcriptOpen
      ? transcript?.error ?? busError?.message
      : undefined,
    toggleTranscript,
    closeTranscript,
    stop,
  };
}
