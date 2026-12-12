import { useState, useEffect, useCallback, useRef } from "react";
import { useThreadId } from "../features/Chat/Thread";
import { useAppSelector } from "./useAppSelector";
import {
  saveDraftMessage,
  getDraftMessage,
  clearDraftMessage,
} from "../utils/threadStorage";
import {
  QUEUED_MESSAGE_EDIT_EVENT,
  type QueuedMessageEditDetail,
} from "../utils/queuedMessageEdit";
import { getEventBusAccount } from "../services/refact/eventBus/account";
import { useDebounceCallback } from "usehooks-ts";

export function useDraftMessage(
  onQueuedMessageEdit?: (previousValue: string) => void,
) {
  const chatId = useThreadId();
  const draftId =
    useAppSelector((state) => state.chat.threads[chatId]?.client_draft_id) ??
    chatId;
  const [value, setValueInternal] = useState<string>(() => {
    if (chatId) {
      return getDraftMessage(draftId);
    }
    return "";
  });
  const prevChatIdRef = useRef<string>(draftId);
  const isInitialMount = useRef<boolean>(true);
  const valueRef = useRef<string>(value);
  const onQueuedMessageEditRef = useRef(onQueuedMessageEdit);

  useEffect(() => {
    valueRef.current = value;
  }, [value]);

  useEffect(() => {
    onQueuedMessageEditRef.current = onQueuedMessageEdit;
  }, [onQueuedMessageEdit]);

  const debouncedSave = useDebounceCallback(saveDraftMessage, 500);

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

      const draft = getDraftMessage(draftId);
      valueRef.current = draft;
      setValueInternal(draft);
      prevChatIdRef.current = draftId;
    }
  }, [draftId, debouncedSave]);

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
  }, [chatId, debouncedSave]);

  const setValue = useCallback(
    (newValue: string | ((prev: string) => string)) => {
      const owner = getEventBusAccount();
      setValueInternal((prev) => {
        const next = typeof newValue === "function" ? newValue(prev) : newValue;
        valueRef.current = next;
        if (draftId) {
          debouncedSave(draftId, next, owner);
        }
        return next;
      });
    },
    [draftId, debouncedSave],
  );

  const clearDraft = useCallback(() => {
    if (draftId) {
      debouncedSave.cancel();
      clearDraftMessage(draftId);
      valueRef.current = "";
      setValueInternal("");
    }
  }, [draftId, debouncedSave]);

  return { value, setValue, clearDraft };
}
