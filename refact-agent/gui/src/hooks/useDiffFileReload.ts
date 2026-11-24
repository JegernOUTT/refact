import { useEffect, useRef } from "react";
import { useAppSelector } from "./useAppSelector";
import { useEventsBusForIDE } from "./useEventBusForIDE";
import { selectMessages } from "../features/Chat/Thread/selectors";
import { selectConfig } from "../features/Config/configSlice";
import {
  isDiffChunk,
  isDiffMessage,
  isToolMessage,
  normalizePythonRunExtra,
  type DiffChunk,
} from "../services/refact";
import { nativeToolJobResult } from "../components/ChatContent/ChatContentDisplayItems";

// Note this won't work if the chat is in the cache.
export function useDiffFileReload() {
  const messages = useAppSelector(selectMessages);
  const configIdeHost = useAppSelector(selectConfig).host;
  const { setForceReloadFileByPath } = useEventsBusForIDE();

  const processedMessageIds = useRef(new Set<string>());
  const prevMessageCount = useRef(0);

  useEffect(() => {
    if (messages.length < prevMessageCount.current) {
      processedMessageIds.current.clear();
    }

    prevMessageCount.current = messages.length;

    if (messages.length === 0 || configIdeHost !== "jetbrains") {
      return;
    }

    const uniqueFilePaths = new Set<string>();

    function addPaths(path: string, rename: unknown) {
      uniqueFilePaths.add(path);
      if (typeof rename === "string" && rename) uniqueFilePaths.add(rename);
    }

    function addDiffPaths(diffs: unknown[]) {
      diffs
        .filter((diff): diff is DiffChunk => isDiffChunk(diff))
        .forEach((diff) => addPaths(diff.file_name, diff.file_name_rename));
    }

    messages.forEach((message, index) => {
      if (isDiffMessage(message)) {
        const messageId = `${message.role}-${index + 1}`;
        if (processedMessageIds.current.has(messageId)) return;
        processedMessageIds.current.add(messageId);
        message.content.forEach((diff) =>
          addPaths(diff.file_name, diff.file_name_rename),
        );
        return;
      }

      const tool = isToolMessage(message)
        ? message
        : message.role === "event"
          ? nativeToolJobResult(message)?.message
          : undefined;
      if (tool?.role !== "tool") return;

      const run = normalizePythonRunExtra(tool.extra?.python);
      if (!run) return;
      const runKey = `python-${run.run_id}`;
      if (processedMessageIds.current.has(runKey)) return;
      processedMessageIds.current.add(runKey);

      run.calls.forEach(({ diffs, changed_files }) => {
        addDiffPaths(diffs);
        changed_files?.forEach(({ file_name, file_name_rename }) =>
          addPaths(file_name, file_name_rename),
        );
      });
      run.files_written.forEach(({ path, diffs }) => {
        uniqueFilePaths.add(path);
        addDiffPaths(diffs);
      });
      run.changed_files?.forEach(({ file_name, file_name_rename }) =>
        addPaths(file_name, file_name_rename),
      );
    });

    uniqueFilePaths.forEach((filePath) => {
      setForceReloadFileByPath(filePath);
    });
  }, [messages, configIdeHost, setForceReloadFileByPath]);
}
