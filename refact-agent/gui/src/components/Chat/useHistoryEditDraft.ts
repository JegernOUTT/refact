import { useCallback, useEffect, useRef, useState } from "react";
import {
  selectIsCompanionChat,
  selectMessagesById,
} from "../../features/Chat/Thread";
import type { ImageFile, TextFile } from "../../features/Chat/Thread/types";
import { useAppSelector } from "../../hooks/useAppSelector";
import {
  selectHistoryEditBlockReason,
  useHistoryEdit,
} from "../../hooks/useChatActions";
import { useCapsForToolUse } from "../../hooks/useCapsForToolUse";
import { selectEngineNetworkAvailable } from "../../features/Connection";
import type { UserMessage } from "../../services/refact";
import { buildImageDataUrl } from "../../utils/imageDataUrl";
import type { ComposerHistoryEdit } from "../ChatForm/ChatForm";
import type { EditAttachments } from "../../hooks/useAttachedImages";

type EditDraft = {
  key: number;
  messageId: string;
  value: string;
  images: ImageFile[];
  textFiles: TextFile[];
};

function createEditDraft(
  key: number,
  messageId: string,
  content: UserMessage["content"],
): EditDraft {
  const draft: EditDraft = {
    key,
    messageId,
    value: "",
    images: [],
    textFiles: [],
  };
  if (typeof content === "string") return { ...draft, value: content };
  for (const part of content) {
    if ("type" in part) {
      if (part.type === "text") draft.value += part.text;
      else
        draft.images.push({
          name: `Image ${draft.images.length + 1}`,
          content: part.image_url.url.length ? part.image_url.url : null,
          type: "",
        });
    } else if (part.m_type === "text") {
      draft.value += part.m_content;
    } else if (part.m_type.startsWith("image/")) {
      draft.images.push({
        name: `Image ${draft.images.length + 1}`,
        content: buildImageDataUrl(part.m_type, part.m_content),
        type: part.m_type,
      });
    }
  }
  return draft;
}

function editContent(edit: EditDraft): UserMessage["content"] {
  const text = edit.textFiles.reduce((acc, file) => {
    const ext = file.name.split(".").pop() ?? "";
    return `\`\`\`${ext} ${file.name}\n${file.content}\n\`\`\`\n\n${acc}`;
  }, edit.value.trim());
  if (!edit.images.length) return text;
  return [
    ...(text ? [{ type: "text" as const, text }] : []),
    ...edit.images.flatMap((image) =>
      typeof image.content === "string"
        ? [{ type: "image_url" as const, image_url: { url: image.content } }]
        : [],
    ),
  ];
}

export function useHistoryEditDraftState() {
  const [edit, setEdit] = useState<EditDraft>();
  const nextKey = useRef(0);
  return { edit, setEdit, nextKey };
}

export type HistoryEditDraftState = ReturnType<typeof useHistoryEditDraftState>;

export function useHistoryEditDraft(
  chatId: string,
  { edit, setEdit, nextKey }: HistoryEditDraftState,
) {
  const submitting = useRef(false);
  const [requestOwner, setRequestOwner] = useState<number>();
  const checkingStatus = useRef<number>();
  const [localError, setLocalError] = useState<string>();
  const { retryFromIndex, pending, uncertain, error, phase, checkStatus } =
    useHistoryEdit(chatId);
  const { isMultimodalitySupportedForCurrentModel } = useCapsForToolUse();
  const online = useAppSelector(selectEngineNetworkAvailable);
  const companion = useAppSelector((state) =>
    selectIsCompanionChat(state, chatId),
  );
  const messages = useAppSelector((state) => selectMessagesById(state, chatId));
  const runtimeBlockReason = useAppSelector((state) =>
    selectHistoryEditBlockReason(state, chatId),
  );
  const targetExists =
    !!edit &&
    messages.some(
      (message) =>
        message.role === "user" && message.message_id === edit.messageId,
    );
  const requestInFlight = pending || uncertain;
  const blockReason =
    (!targetExists ? "This message is no longer in the chat." : undefined) ??
    (!online ? "Reconnect before submitting the edit." : undefined) ??
    runtimeBlockReason ??
    (edit?.images.some((image) => typeof image.content !== "string")
      ? "Remove the unavailable image before submitting the edit."
      : edit?.images.length && !isMultimodalitySupportedForCurrentModel
        ? "Remove the images or select a model that supports them."
        : undefined);
  const onEditMessage = useCallback(
    (messageId: string) => {
      if (companion || requestInFlight || submitting.current) return;
      const message = messages.find(
        (message) => message.message_id === messageId,
      );
      if (message?.role !== "user") return;
      setLocalError(undefined);
      const key = ++nextKey.current;
      setEdit((current) =>
        current?.messageId === messageId
          ? { ...current, key }
          : createEditDraft(key, messageId, message.content),
      );
    },
    [companion, messages, nextKey, requestInFlight, setEdit],
  );

  const closeEdit = useCallback(
    (key: number) => {
      setEdit((current) => (current?.key === key ? undefined : current));
    },
    [setEdit],
  );
  useEffect(() => {
    if (!requestInFlight && checkingStatus.current !== undefined) {
      if (phase === "applied") closeEdit(checkingStatus.current);
      checkingStatus.current = undefined;
    }
  }, [phase, requestInFlight, closeEdit]);

  const submit = async () => {
    if (
      !edit ||
      blockReason !== undefined ||
      requestInFlight ||
      submitting.current ||
      (!edit.value.trim() && !edit.images.length && !edit.textFiles.length)
    )
      return;
    const key = edit.key;
    submitting.current = true;
    setRequestOwner(key);
    setLocalError(undefined);
    try {
      if (await retryFromIndex(edit.messageId, editContent(edit)))
        closeEdit(key);
    } catch (error) {
      setLocalError(error instanceof Error ? error.message : String(error));
    } finally {
      submitting.current = false;
    }
  };

  const update = (change: (current: EditDraft) => EditDraft) => {
    if (!edit || requestInFlight || submitting.current) return;
    const key = edit.key;
    setEdit((current) => (current?.key === key ? change(current) : current));
  };
  const scopedAttachments: EditAttachments | undefined = edit && {
    key: edit.key,
    locked: requestInFlight,
    images: edit.images,
    textFiles: edit.textFiles,
    insertImage: (image) =>
      update((current) => ({ ...current, images: [...current.images, image] })),
    removeImage: (index) =>
      update((current) => ({
        ...current,
        images: current.images.filter((_, i) => i !== index),
      })),
    insertTextFile: (file) =>
      update((current) => ({
        ...current,
        textFiles: [...current.textFiles, file],
      })),
    removeTextFile: (index) =>
      update((current) => ({
        ...current,
        textFiles: current.textFiles.filter((_, i) => i !== index),
      })),
  };
  const composer: ComposerHistoryEdit | undefined = edit && {
    key: edit.key,
    value: edit.value,
    onChange: (value) => update((current) => ({ ...current, value })),
    onSubmit: () => {
      void submit();
    },
    onCancel: () => {
      if (!requestInFlight && !submitting.current) closeEdit(edit.key);
    },
    onCheckStatus: uncertain
      ? () => {
          checkingStatus.current = edit.key;
          void checkStatus();
        }
      : undefined,
    pending,
    locked: requestInFlight,
    blockReason,
    error:
      localError ??
      (requestOwner === edit.key ? error ?? undefined : undefined),
  };
  return {
    composer,
    attachments: { edit: scopedAttachments, preserveDraftImages: !companion },
    onEditMessage:
      companion || requestInFlight || edit !== undefined
        ? undefined
        : onEditMessage,
    messageId: edit?.messageId,
  };
}
