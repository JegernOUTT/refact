import { useCallback, useEffect, useRef, useState } from "react";
import {
  selectIsCompanionChat,
  selectMessagesById,
} from "../../features/Chat/Thread";
import type { ImageFile, TextFile } from "../../features/Chat/Thread/types";
import { useAppSelector } from "../../hooks/useAppSelector";
import { useStore } from "react-redux";
import type { AppStore } from "../../app/store";
import { selectApiKey } from "../../features/Config/configSlice";
import { buildApiUrlFromState } from "../../services/refact/apiUrl";
import { sameSettingsConnection } from "../../features/Chat/Thread/versionedSettings";
import { readAttachmentBytes } from "../ChatContent/attachmentPreview";
import {
  selectHistoryEditBlockReason,
  useHistoryEdit,
} from "../../hooks/useChatActions";
import { useCapsForToolUse } from "../../hooks/useCapsForToolUse";
import { selectEngineNetworkAvailable } from "../../features/Connection";
import {
  decodeChatAttachment,
  type ChatAttachment,
  type UserMessage,
} from "../../services/refact/types";
import type { MessageContent } from "../../services/refact/chatCommands";
import {
  attachmentSupportsUpload,
  MAX_ATTACHED_IMAGES,
  selectedFileCount,
  type DraftAttachment,
  type UploadChoice,
} from "../../utils/attachmentFiles";
import { buildImageDataUrl } from "../../utils/imageDataUrl";
import type { ComposerHistoryEdit } from "../ChatForm/ChatForm";
import type { EditAttachments } from "../../hooks/useAttachedImages";

type EditDraft = {
  key: number;
  messageId: string;
  value: string;
  images: ImageFile[];
  textFiles: TextFile[];
  files: DraftAttachment[];
  storedFiles: ChatAttachment[];
  invalidAttachment: boolean;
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
    files: [],
    storedFiles: [],
    invalidAttachment: false,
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
    } else if (part.m_type === "attachment") {
      const attachment = decodeChatAttachment(part);
      if (attachment) {
        const { upload_model: _oldModel, ...file } = attachment;
        draft.storedFiles.push(file);
      } else draft.invalidAttachment = true;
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

function editValue(edit: EditDraft) {
  return edit.value.length >= 1024 ? edit.value : edit.value.trim();
}

function editContent(edit: EditDraft): MessageContent {
  const text = edit.textFiles.reduce((acc, file) => {
    const ext = file.name.split(".").pop() ?? "";
    return `\`\`\`${ext} ${file.name}\n${file.content}\n\`\`\`\n\n${acc}`;
  }, editValue(edit));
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
  const store = useStore.withTypes<AppStore>()();
  const loading = useRef<AbortController>();
  useEffect(() => () => loading.current?.abort(), [chatId]);
  const submitting = useRef(false);
  const [staging, setStaging] = useState(false);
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
  const original = edit?.storedFiles.find((file) => file.as_message);
  const replacingOriginal =
    edit && original && (edit.textFiles.length > 0 || !!editValue(edit));
  const needsLinkSlot =
    replacingOriginal &&
    selectedFileCount(edit.storedFiles) + edit.files.length >=
      MAX_ATTACHED_IMAGES;
  const requestInFlight = staging || pending || uncertain;
  const blockReason =
    (!targetExists ? "This message is no longer in the chat." : undefined) ??
    (!online ? "Reconnect before submitting the edit." : undefined) ??
    runtimeBlockReason ??
    (edit?.invalidAttachment
      ? "This message contains an invalid attachment and cannot be edited."
      : undefined) ??
    (needsLinkSlot
      ? `All ${MAX_ATTACHED_IMAGES} file slots are in use. Remove the original message link from this edit, or remove another file to keep the link. The original stays in chat artifacts.`
      : undefined) ??
    (edit?.images.some((image) => typeof image.content !== "string")
      ? "Remove the unavailable image before submitting the edit."
      : edit?.images.length && !isMultimodalitySupportedForCurrentModel
        ? "Remove the images or select a model that supports them."
        : undefined);
  const onEditMessage = useCallback(
    (messageId: string, displayedContent?: UserMessage["content"]) => {
      if (companion || requestInFlight || submitting.current) return;
      const message = messages.find(
        (message) => message.message_id === messageId,
      );
      if (
        message?.role !== "user" ||
        (message.deferred_output && displayedContent === undefined)
      )
        return;
      const content =
        message.deferred_output && displayedContent !== undefined
          ? displayedContent
          : message.content;
      setLocalError(undefined);
      const key = ++nextKey.current;
      setEdit((current) =>
        current?.messageId === messageId
          ? { ...current, key }
          : createEditDraft(key, messageId, content),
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

  const loadOriginal = async () => {
    if (
      !edit ||
      !original ||
      edit.value ||
      requestInFlight ||
      submitting.current
    )
      return;
    const state = store.getState();
    const url = buildApiUrlFromState(
      state,
      `/v1/chats/${encodeURIComponent(chatId)}/attachments/${encodeURIComponent(
        original.path,
      )}`,
    );
    const apiKey = selectApiKey(state);
    const controller = new AbortController();
    loading.current = controller;
    submitting.current = true;
    setStaging(true);
    setLocalError(undefined);
    try {
      const response = await fetch(url, {
        signal: controller.signal,
        redirect: "error",
        cache: "no-store",
        headers: apiKey ? { Authorization: `Bearer ${apiKey}` } : undefined,
      });
      if (!response.ok)
        throw new Error(
          `Could not load the original message (${response.status}).`,
        );
      const blob = await readAttachmentBytes(response, original.bytes);
      const text = new TextDecoder("utf-8", {
        fatal: true,
        ignoreBOM: true,
      }).decode(await blob.arrayBuffer());
      if (!sameSettingsConnection(state, store.getState()))
        throw new Error(
          "The engine connection changed before loading the message.",
        );
      if (!controller.signal.aborted)
        setEdit((current) =>
          current?.key === edit.key &&
          !current.value &&
          current.storedFiles.includes(original)
            ? {
                ...current,
                value: text,
                storedFiles: current.storedFiles.filter(
                  (file) => file !== original,
                ),
              }
            : current,
        );
    } catch (error) {
      if (!controller.signal.aborted)
        setLocalError(error instanceof Error ? error.message : String(error));
    } finally {
      controller.abort();
      loading.current = undefined;
      submitting.current = false;
      setStaging(false);
    }
  };

  const submit = async (choice?: UploadChoice) => {
    if (
      !edit ||
      blockReason !== undefined ||
      requestInFlight ||
      submitting.current ||
      (!edit.value.trim() &&
        !edit.images.length &&
        !edit.textFiles.length &&
        !edit.files.length &&
        !edit.storedFiles.length)
    )
      return;
    const key = edit.key;
    submitting.current = true;
    setStaging(true);
    setRequestOwner(key);
    setLocalError(undefined);
    try {
      const stored = edit.storedFiles.map(
        ({ as_message, link_only, ...file }): ChatAttachment => ({
          ...file,
          ...(as_message
            ? replacingOriginal
              ? { link_only: true }
              : { as_message }
            : {}),
          ...(!as_message && attachmentSupportsUpload(file) && choice
            ? choice
            : link_only
              ? { link_only }
              : {}),
        }),
      );
      if (
        await retryFromIndex(edit.messageId, editContent(edit), {
          files: edit.files,
          stored,
          choice,
        })
      )
        closeEdit(key);
    } catch (error) {
      setLocalError(error instanceof Error ? error.message : String(error));
    } finally {
      submitting.current = false;
      setStaging(false);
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
    files: edit.files,
    storedFiles: edit.storedFiles,
    insertFile: (file) =>
      update((current) => ({ ...current, files: [...current.files, file] })),
    removeFile: (index) =>
      update((current) => ({
        ...current,
        files: current.files.filter((_, i) => i !== index),
      })),
    removeStoredFile: (index) =>
      update((current) => ({
        ...current,
        storedFiles: current.storedFiles.filter((_, i) => i !== index),
      })),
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
    onLoadOriginal:
      original && !edit.value && original.bytes <= 4 * 1024 * 1024
        ? () => {
            void loadOriginal();
          }
        : undefined,
    onCancelLoad: loading.current ? () => loading.current?.abort() : undefined,
    onSubmit: (choice) => {
      void submit(choice);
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
    pending: pending || staging,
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
