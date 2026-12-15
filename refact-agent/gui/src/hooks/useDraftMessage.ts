import { useState, useEffect, useCallback, useRef } from "react";
import { selectRuntimeById, useThreadId } from "../features/Chat/Thread";
import { useAppSelector } from "./useAppSelector";
import {
  prepareDraftSave,
  getDraftSnapshot,
  clearDraftMessage,
  type DraftSnapshot,
} from "../utils/threadStorage";
import {
  QUEUED_MESSAGE_EDIT_EVENT,
  type QueuedMessageEditDetail,
} from "../utils/queuedMessageEdit";
import { useDebounceCallback } from "usehooks-ts";

export function useDraftMessage(
  onQueuedMessageEdit?: (previousValue: string) => void,
) {
  const chatId = useThreadId();
  const draftId =
    useAppSelector(
      (state) => selectRuntimeById(state, chatId)?.client_draft_id,
    ) ?? chatId;
  const generation = useRef<DraftSnapshot["generation"]>(null);
  const pendingEdit = useRef(false);
  const loadDraft = useCallback(() => {
    const stored = getDraftSnapshot(draftId);
    pendingEdit.current = false;
    generation.current = stored.generation;
    return stored.content;
  }, [draftId]);
  const [value, setValueInternal] = useState(loadDraft);
  const prevChatIdRef = useRef<string>(draftId);
  const isInitialMount = useRef<boolean>(true);
  const valueRef = useRef<string>(value);
  const onQueuedMessageEditRef = useRef(onQueuedMessageEdit);

  useEffect(() => {
    onQueuedMessageEditRef.current = onQueuedMessageEdit;
  }, [onQueuedMessageEdit]);

  const save = useCallback((commit: ReturnType<typeof prepareDraftSave>) => {
    pendingEdit.current = false;
    generation.current = commit();
  }, []);
  const debouncedSave = useDebounceCallback(save, 500);

  const captureDraft = useCallback((): DraftSnapshot => {
    debouncedSave.flush();
    return { content: valueRef.current, generation: generation.current };
  }, [debouncedSave]);

  useEffect(() => {
    return () => {
      debouncedSave.flush();
    };
  }, [debouncedSave]);

  useEffect(() => {
    if (isInitialMount.current) {
      isInitialMount.current = false;
      return;
    }

    if (draftId && draftId !== prevChatIdRef.current) {
      debouncedSave.flush();

      const draft = loadDraft();
      valueRef.current = draft;
      setValueInternal(draft);
      prevChatIdRef.current = draftId;
    }
  }, [draftId, debouncedSave, loadDraft]);

  useEffect(() => {
    if (!chatId) return;
    const handleQueuedMessageEdit = (event: Event) => {
      const detail = (event as CustomEvent<QueuedMessageEditDetail>).detail;
      if (detail.chatId !== chatId) return;
      const previous = valueRef.current;
      detail.composers.push({
        value: previous,
        apply: (next) => {
          debouncedSave.cancel();
          pendingEdit.current = false;
          generation.current = getDraftSnapshot(draftId).generation;
          valueRef.current = next;
          setValueInternal(next);
          onQueuedMessageEditRef.current?.(previous);
        },
      });
    };
    window.addEventListener(QUEUED_MESSAGE_EDIT_EVENT, handleQueuedMessageEdit);
    return () =>
      window.removeEventListener(
        QUEUED_MESSAGE_EDIT_EVENT,
        handleQueuedMessageEdit,
      );
  }, [chatId, draftId, debouncedSave]);

  const setValue = useCallback(
    (newValue: string | ((prev: string) => string)) => {
      const next =
        typeof newValue === "function" ? newValue(valueRef.current) : newValue;
      valueRef.current = next;
      setValueInternal(next);
      if (draftId) {
        pendingEdit.current = true;
        debouncedSave(prepareDraftSave(draftId, next));
      }
    },
    [draftId, debouncedSave],
  );

  const clearDraft = useCallback(
    (expected?: DraftSnapshot) => {
      if (!draftId) return false;
      if (
        expected &&
        (pendingEdit.current ||
          expected.generation !== generation.current ||
          expected.content !== valueRef.current)
      )
        return false;
      if (!clearDraftMessage(draftId, expected) && expected) return false;
      debouncedSave.cancel();
      pendingEdit.current = false;
      generation.current = null;
      valueRef.current = "";
      setValueInternal("");
      return true;
    },
    [draftId, debouncedSave],
  );

  return { value, setValue, clearDraft, captureDraft };
}
