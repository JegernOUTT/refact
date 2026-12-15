import type { FitAddon } from "@xterm/addon-fit";
import type { Terminal } from "@xterm/xterm";
import { useEffect, useMemo, useRef, useState } from "react";

import { useAppSelector } from "../../../hooks/useAppSelector";
import type { EngineApiConnection } from "../../../services/refact/chatCommands";
import {
  ExecHttpError,
  resizeExec,
  writeProcessStdin,
  useExecProcessTopic,
  type ExecStatus,
} from "../../../services/refact/exec";

const DIM = "\u001b[2m";
const DIM_OFF = "\u001b[22m";

type TerminalRuntime = {
  terminal: Terminal;
  fitAddon: FitAddon;
  container: HTMLElement;
};

type UseExecSessionOptions = {
  processId: string;
  chatId: string;
  runtime: TerminalRuntime | null;
  connection: EngineApiConnection;
  apiKey?: string;
  interactive?: boolean;
  onStatusChange: (
    status: ExecStatus,
    exitCode?: number | null,
    endedAtMs?: number | null,
  ) => void;
  onResize?: (rows: number, cols: number) => void;
};

function isTerminalStatus(status: ExecStatus): boolean {
  return !["starting", "running"].includes(status);
}

function commandHeader(command: string): string {
  const text = Array.from(command.replace(/\r\n?|\n/g, "\n"), (char) => {
    const code = char.charCodeAt(0);
    // Metadata is display-only: escape terminal controls, including ESC and C1.
    return (code < 32 && char !== "\n") || (code >= 127 && code <= 159)
      ? `\\x${code.toString(16).padStart(2, "0")}`
      : char;
  }).join("");
  return `${DIM}$ ${text.replace(/\n/g, "\r\n")}${DIM_OFF}\r\n`;
}

export function exitNoticeText(
  status: ExecStatus,
  exitCode?: number | null,
): string {
  switch (status) {
    case "killed":
      return "process killed";
    case "timed_out":
      return "process timed out";
    case "sandbox_launcher_failed":
    case "failed":
      return "process failed";
    default:
      return exitCode === undefined || exitCode === null
        ? "process exited"
        : `process exited with code ${exitCode}`;
  }
}

export function useExecSession({
  processId,
  chatId,
  runtime,
  connection,
  apiKey,
  interactive = true,
  onStatusChange,
  onResize,
}: UseExecSessionOptions) {
  const busStatus = useAppSelector((state) => state.eventBus.status);
  const busError = useAppSelector((state) => state.eventBus.error);
  const session = useMemo(
    () => ({
      terminal: runtime?.terminal,
      connection,
      processId,
      chatId,
      interactive,
      apiKey,
      started: false,
      exitNoticeWritten: false,
      closed: false,
      admitted: false,
      scheduleResize: undefined as (() => void) | undefined,
      status: "running" as ExecStatus,
      canSend() {
        return (
          this.interactive &&
          this.admitted &&
          !this.closed &&
          !isTerminalStatus(this.status)
        );
      },
    }),
    [apiKey, chatId, connection, interactive, processId, runtime],
  );
  const [writableSession, setWritableSession] = useState<typeof session>();
  const [error, setError] = useState<{
    session: typeof session;
    message: string;
  } | null>(null);
  const reportError = (message: string | null) => {
    session.closed = message !== null;
    session.admitted = message === null;
    if (message !== null) setWritableSession(undefined);
    setError(message === null ? null : { session, message });
  };
  useExecProcessTopic(
    processId,
    chatId,
    interactive ? "raw" : "transcript",
    runtime ? session : null,
    {
      onCommand(command) {
        if (!session.terminal || session.started) return;
        session.started = true;
        session.terminal.write(commandHeader(command));
      },
      onChunks(chunks) {
        for (const chunk of chunks) {
          session.started = true;
          session.terminal?.write(chunk.text);
        }
      },
      onStatus({ status, exit_code, ended_at_ms }) {
        session.status = status;
        setWritableSession(session.canSend() ? session : undefined);
        const finished = isTerminalStatus(status);
        if (finished && !session.exitNoticeWritten) {
          session.exitNoticeWritten = true;
          session.terminal?.write(
            `\r\n${DIM}[${exitNoticeText(status, exit_code)}]${DIM_OFF}\r\n`,
          );
        }
        session.scheduleResize?.();
        onStatusChange(
          status,
          exit_code,
          finished ? ended_at_ms ?? Date.now() : undefined,
        );
      },
      onError: reportError,
    },
  );

  const onResizeRef = useRef(onResize);
  onResizeRef.current = onResize;
  useEffect(() => {
    if (!runtime) return;
    const { container, fitAddon, terminal } = runtime;
    let disposed = false;
    let inputBuffer = "";
    let inputScheduled = false;
    let syncedSize: { rows: number; cols: number } | null = null;
    const resizeQueue = { pending: false };
    let resizeScheduled = false;
    let resizing = false;
    const canSend = () => !disposed && session.canSend();
    const commandError = (cause: unknown) => {
      if (disposed) return;
      if (
        cause instanceof ExecHttpError &&
        [401, 403, 404].includes(cause.status)
      ) {
        session.closed = true;
        setWritableSession(undefined);
      }
      setError({
        session,
        message: cause instanceof Error ? cause.message : String(cause),
      });
    };
    const flushInput = async () => {
      inputScheduled = false;
      const chars = inputBuffer;
      inputBuffer = "";
      if (!chars || !canSend()) return;
      try {
        await writeProcessStdin(processId, chars, connection, chatId, apiKey);
      } catch (cause) {
        commandError(cause);
      }
    };
    const dataDisposable = interactive
      ? terminal.onData((chars) => {
          if (!canSend()) return;
          inputBuffer += chars;
          if (!inputScheduled) {
            inputScheduled = true;
            queueMicrotask(() => void flushInput());
          }
        })
      : null;

    const syncSize = async () => {
      resizeScheduled = false;
      if (disposed || resizing || !resizeQueue.pending) return;
      resizeQueue.pending = false;
      try {
        fitAddon.fit();
      } catch {
        return;
      }
      const { rows, cols } = terminal;
      if (rows <= 0 || cols <= 0) return;
      onResizeRef.current?.(rows, cols);
      if (!canSend() || (syncedSize?.rows === rows && syncedSize.cols === cols))
        return;
      resizing = true;
      try {
        await resizeExec(processId, rows, cols, connection, chatId, apiKey);
        syncedSize = { rows, cols };
      } catch (cause) {
        commandError(cause);
      } finally {
        resizing = false;
        void syncSize();
      }
    };
    const scheduleResize = () => {
      if (disposed) return;
      resizeQueue.pending = true;
      if (resizeScheduled || resizing) return;
      resizeScheduled = true;
      queueMicrotask(() => void syncSize());
    };
    session.scheduleResize = scheduleResize;
    const resizeObserver = new ResizeObserver(scheduleResize);
    resizeObserver.observe(container);
    const fonts = (document as Partial<Document>).fonts;
    void fonts?.ready.then(scheduleResize);
    scheduleResize();

    return () => {
      disposed = true;
      session.scheduleResize = undefined;
      dataDisposable?.dispose();
      resizeObserver.disconnect();
    };
  }, [apiKey, chatId, connection, interactive, processId, runtime, session]);

  return {
    writable: writableSession === session,
    connecting: interactive && !session.admitted && !session.closed,
    error:
      (error?.session === session ? error.message : null) ??
      busError?.message ??
      null,
    reconnecting:
      busStatus === "reconnecting" &&
      !session.closed &&
      !isTerminalStatus(session.status),
  };
}
