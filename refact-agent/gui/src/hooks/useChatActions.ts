import { useCallback } from "react";
import { useStore } from "react-redux";
import { v4 as uuidv4 } from "uuid";
import type { AppStore, RootState } from "../app/store";
import { appContextsConsumed } from "../features/Apps/appsSlice";
import { useVerifiedSession } from "../features/Auth/AuthGate/authPermissions";
import {
  markAppContextsInFlight,
  selectStagedAppContextsById,
  sentAppContextIds,
  takeAppContextSubmission,
} from "../components/ChatForm/appContext";
import { useAppSelector } from "./useAppSelector";
import { useAppDispatch } from "./useAppDispatch";
import { selectConfig, selectApiKey } from "../features/Config/configSlice";
import {
  selectContextRebuildRequiredById,
  selectIsInterruptedById,
  selectIsStreamingById,
  selectIsWaitingById,
  selectMessagesById,
  selectRecoveryById,
  selectRuntimeById,
  selectSubmittedChatId,
  selectSessionStateById,
  selectThreadPauseById,
  selectThreadImagesById,
  selectSendImmediatelyById,
  selectManualPreviewItemsById,
  selectManualPreviewRanById,
} from "../features/Chat/Thread/selectors";
import {
  selectBackendStatus,
  selectEngineNetworkAvailable,
} from "../features/Connection/connectionSlice";
import { useThreadId } from "../features/Chat/Thread";
import {
  resetThreadImages,
  setSendImmediately,
  clearManualPreviewItems,
} from "../features/Chat/Thread";
import {
  removeThreadAttachments,
  submitChatMessage,
  markQueuedCommandCancelled,
  requestSseRefresh,
} from "../features/Chat/Thread/actions";
import {
  regenerate as regenerateApi,
  setGoal as setGoalApi,
  updateGoal as updateGoalApi,
  goalControl as goalControlApi,
  abortGeneration,
  respondToToolConfirmation,
  respondToToolConfirmations,
  updateMessage as updateMessageApi,
  removeMessage as removeMessageApi,
  cancelQueuedItem,
  updateQueuedItemPriority,
  updatePendingDelivery as updatePendingDeliveryApi,
  type GoalControlAction,
  type MessageContent,
} from "../services/refact/chatCommands";
import type { PushMode } from "../services/refact/chatSubscription";
import type { ChatAttachment } from "../services/refact/types";
import {
  MAX_ATTACHED_IMAGES,
  messageNeedsFile,
  selectedFileCount,
  stageMessageAttachments,
  type DraftAttachment,
  type UploadChoice,
} from "../utils/attachmentFiles";
import {
  sameSettingsConnection,
  stageOrdinarySettings,
} from "../features/Chat/Thread/versionedSettings";
import { useChatCommandRequest } from "./useChatCommandRequest";

const useAppStore = useStore.withTypes<AppStore>();

export function selectHistoryEditBlockReason(state: RootState, chatId: string) {
  if (
    !selectEngineNetworkAvailable(state) ||
    selectBackendStatus(state) === "offline"
  )
    return "Reconnect before submitting the edit.";
  if (selectContextRebuildRequiredById(state, chatId))
    return "Rebuild context before retrying.";
  if (selectIsInterruptedById(state, chatId))
    return "Recover this chat before retrying.";
  const recovery = selectRecoveryById(state, chatId);
  if (
    selectIsStreamingById(state, chatId) ||
    selectIsWaitingById(state, chatId) ||
    selectThreadPauseById(state, chatId) ||
    selectSessionStateById(state, chatId) === "paused" ||
    recovery?.state === "waiting" ||
    recovery?.state === "attempting"
  )
    return "Wait for the current turn to finish before submitting the edit.";
  const runtime = selectRuntimeById(state, chatId);
  const settings = runtime?.settings_intent;
  if (settings?.failure) return settings.failure.detail;
  if (
    !runtime?.settings_revision ||
    (settings?.ordinary ??
      settings?.validated ??
      settings?.active ??
      settings?.unresolved) !== undefined ||
    (settings?.receipt &&
      settings.receipt.revision !== runtime.settings_revision)
  )
    return "Waiting for the engine to confirm chat settings.";
  return undefined;
}

export function useHistoryEdit(chatId: string) {
  const store = useAppStore();
  const chatExists = useCallback(
    (state: RootState) => selectRuntimeById(state, chatId) !== null,
    [chatId],
  );
  const { run, isCurrent, pending, phase, uncertain, error, checkStatus } =
    useChatCommandRequest(chatId, "history-edit", chatExists);
  const dispatch = useAppDispatch();
  const retryFromIndex = useCallback(
    async (
      messageId: string,
      newContent: MessageContent,
      edit?: {
        files: DraftAttachment[];
        stored: ChatAttachment[];
        choice?: UploadChoice;
      },
    ) => {
      const state = store.getState();
      const reason = selectHistoryEditBlockReason(state, chatId);
      if (reason) throw new Error(reason);
      const revision = selectRuntimeById(state, chatId)?.settings_revision;
      if (!revision) throw new Error("Chat settings are not confirmed.");
      const index = selectMessagesById(state, chatId).findIndex(
        (message) =>
          message.role === "user" && message.message_id === messageId,
      );
      if (index === -1)
        throw new Error("This message is no longer in the chat.");
      const current = () => {
        const now = store.getState();
        return (
          isCurrent() &&
          sameSettingsConnection(state, now) &&
          selectRuntimeById(now, chatId)?.settings_revision === revision &&
          !selectHistoryEditBlockReason(now, chatId) &&
          selectMessagesById(now, chatId)[index]?.message_id === messageId
        );
      };
      const stored = edit?.stored ?? [];
      if (
        selectedFileCount(stored) + (edit?.files.length ?? 0) >
        MAX_ATTACHED_IMAGES
      )
        throw new Error("Attach at most 50 files per message.");
      if (
        edit?.choice &&
        "upload_model" in edit.choice &&
        edit.choice.upload_model !==
          selectRuntimeById(state, chatId)?.thread.model
      )
        throw new Error(
          "The selected model changed. Review your upload choice.",
        );
      const staged = edit
        ? await stageMessageAttachments(
            chatId,
            newContent,
            edit.files,
            edit.choice,
            selectConfig(state),
            selectApiKey(state) ?? undefined,
            current,
          )
        : { content: newContent, attachments: [] };
      if (!current())
        throw new Error("The chat changed before the edit could be sent.");
      const attachments = [...stored, ...staged.attachments];
      const requestId = uuidv4();
      return run(
        {
          type: "retry_from_index",
          index:
            index + (selectRuntimeById(state, chatId)?.history?.start ?? 0),
          content: staged.content,
          ...(attachments.length > 0 && { attachments }),
          expected_message_id: messageId,
          expected_settings_revision: revision,
        },
        (current) =>
          selectMessagesById(current, chatId).some(
            (message) =>
              message.role === "user" &&
              message.extra?.history_edit_request_id === requestId,
          ),
        requestId,
      );
    },
    [chatId, isCurrent, run, store],
  );
  const refreshStatus = useCallback(() => {
    dispatch(requestSseRefresh({ chatId }));
    return checkStatus();
  }, [chatId, checkStatus, dispatch]);
  return {
    retryFromIndex,
    pending,
    phase,
    uncertain,
    error,
    checkStatus: refreshStatus,
  };
}

export function composerWaitsForReceipt(
  draft: boolean,
  content: string,
  files?: DraftAttachment[],
) {
  return draft || Boolean(files?.length) || messageNeedsFile(content);
}

export function useChatActions(
  explicitChatId?: string,
  { composerOwnsDraftImages = false } = {},
) {
  const dispatch = useAppDispatch();
  const store = useAppStore();
  const config = useAppSelector(selectConfig);
  const session = useVerifiedSession();
  const sendingAccount =
    config.host === "web" &&
    session?.mode === "on" &&
    session.caller.kind !== "unauthenticated"
      ? session.caller.account
      : null;
  const apiKey = useAppSelector(selectApiKey);
  const contextId = useThreadId();
  const chatId = explicitChatId ?? contextId;
  const contextRebuildRequired = useAppSelector((state) =>
    selectContextRebuildRequiredById(state, chatId),
  );
  const attachedImages = useAppSelector((state) =>
    selectThreadImagesById(state, chatId),
  );
  const sendImmediately = useAppSelector((state) =>
    selectSendImmediatelyById(state, chatId),
  );
  const manualPreviewItems = useAppSelector((state) =>
    selectManualPreviewItemsById(state, chatId),
  );
  const manualPreviewRan = useAppSelector((state) =>
    selectManualPreviewRanById(state, chatId),
  );

  /**
   * Build message content with attached images if any.
   */
  const buildMessageContent = useCallback(
    (text: string): MessageContent => {
      if (attachedImages.length === 0) {
        return text;
      }

      const imageContents: { type: "image_url"; image_url: { url: string } }[] =
        [];
      for (const img of attachedImages) {
        if (typeof img.content === "string") {
          imageContents.push({
            type: "image_url",
            image_url: { url: img.content },
          });
        }
      }

      if (imageContents.length === 0) {
        return text;
      }

      if (text.trim().length === 0) {
        return imageContents;
      }

      return [{ type: "text" as const, text }, ...imageContents];
    },
    [attachedImages],
  );

  const submit = useCallback(
    async (
      question: string,
      priority?: boolean,
      files?: DraftAttachment[],
      choice?: UploadChoice,
    ) => {
      if (!chatId) return;
      const stateAtSend = store.getState();
      const content = buildMessageContent(question);
      const frozenAppContexts = takeAppContextSubmission(chatId);
      const isEmpty =
        typeof content === "string" ? !content.trim() : !content.length;
      if (isEmpty && !files?.length && !frozenAppContexts.length) return;
      const releaseAppContexts = markAppContextsInFlight(
        chatId,
        frozenAppContexts,
      );
      try {
        const contextFiles = manualPreviewItems.map(
          (item) => item.context_file,
        );
        const current = await submitChatMessage(store, {
          chatId,
          content,
          draftAttachments: files,
          uploadChoice: choice,
          previewAuthor: sendingAccount
            ? {
                id: sendingAccount.id,
                name: sendingAccount.username,
                at_ms: Date.now(),
              }
            : undefined,
          priority: priority ?? sendImmediately,
          contextFiles,
          suppressAutoEnrichment: manualPreviewRan && contextFiles.length > 0,
          appContextIds: frozenAppContexts.length
            ? frozenAppContexts.map((item) => item.id)
            : undefined,
        });
        const stateAfterSend = store.getState();
        if (!current || !sameSettingsConnection(stateAtSend, stateAfterSend))
          return;
        const sentChatId = selectSubmittedChatId(stateAfterSend, chatId);
        if (!sentChatId) return;
        if (files?.length)
          dispatch(
            removeThreadAttachments({
              id: sentChatId,
              fileIds: files.map((file) => file.id),
            }),
          );
        const consumedIds = sentAppContextIds(
          selectStagedAppContextsById(stateAfterSend, sentChatId),
          frozenAppContexts,
        );
        if (consumedIds.length)
          dispatch(
            appContextsConsumed({ chatId: sentChatId, ids: consumedIds }),
          );
        if (
          selectManualPreviewItemsById(stateAfterSend, sentChatId) ===
            manualPreviewItems &&
          selectManualPreviewRanById(stateAfterSend, sentChatId) ===
            manualPreviewRan
        ) {
          dispatch(clearManualPreviewItems({ chatId: sentChatId }));
        }
        const composerWillSettleImages =
          composerOwnsDraftImages &&
          composerWaitsForReceipt(
            Boolean(selectRuntimeById(stateAtSend, chatId)?.draft_settings),
            question,
            files,
          );
        if (
          !composerWillSettleImages &&
          attachedImages.length > 0 &&
          selectThreadImagesById(store.getState(), sentChatId) ===
            attachedImages
        )
          dispatch(resetThreadImages({ id: sentChatId }));
        if (
          selectSendImmediatelyById(stateAfterSend, sentChatId) ===
          sendImmediately
        )
          dispatch(setSendImmediately({ chatId: sentChatId, value: false }));
        return true;
      } finally {
        releaseAppContexts();
      }
    },
    [
      chatId,
      buildMessageContent,
      attachedImages,
      composerOwnsDraftImages,
      dispatch,
      store,
      sendImmediately,
      sendingAccount,
      manualPreviewItems,
      manualPreviewRan,
    ],
  );
  const submitWithPending = useCallback(
    async (question: string, priority?: boolean) => {
      await submit(question, priority);
    },
    [submit],
  );

  /**
   * Abort the current generation.
   */
  const abort = useCallback(
    async (targetChatId?: string) => {
      const id = targetChatId ?? chatId;
      if (!id) return;
      await abortGeneration(id, config, apiKey ?? undefined);
    },
    [chatId, config, apiKey],
  );

  /**
   * Update chat parameters (model, mode, etc.).
   */
  const setParams = useCallback(
    (params: { model?: string; mode?: string; boost_reasoning?: boolean }) => {
      if (!chatId) return;
      stageOrdinarySettings(store, chatId, params);
    },
    [chatId, store],
  );

  const setGoal = useCallback(
    async (content: string) => {
      if (!chatId) return;
      await setGoalApi(chatId, content, config, apiKey ?? undefined);
    },
    [chatId, config, apiKey],
  );

  const updateGoal = useCallback(
    async (note: string) => {
      if (!chatId) return;
      await updateGoalApi(chatId, note, config, apiKey ?? undefined);
    },
    [chatId, config, apiKey],
  );

  const controlGoal = useCallback(
    async (action: GoalControlAction) => {
      if (!chatId) return;
      await goalControlApi(chatId, action, config, apiKey ?? undefined);
    },
    [chatId, config, apiKey],
  );

  /**
   * Respond to tool confirmation (accept or reject).
   */
  const respondToTool = useCallback(
    async (toolCallId: string, accepted: boolean) => {
      if (!chatId) return;
      await respondToToolConfirmation(
        chatId,
        toolCallId,
        accepted,
        config,
        apiKey ?? undefined,
      );
    },
    [chatId, config, apiKey],
  );

  /**
   * Respond to multiple tool confirmations at once (batch).
   */
  const respondToTools = useCallback(
    async (decisions: { tool_call_id: string; accepted: boolean }[]) => {
      if (!chatId || decisions.length === 0) return;
      await respondToToolConfirmations(
        chatId,
        decisions,
        config,
        apiKey ?? undefined,
      );
    },
    [chatId, config, apiKey],
  );

  const updateMessage = useCallback(
    async (
      messageId: string,
      newContent: MessageContent,
      regenerate?: boolean,
    ) => {
      if (!chatId) return;
      if (regenerate && contextRebuildRequired)
        throw new Error("Rebuild context before regenerating.");
      await updateMessageApi(
        chatId,
        messageId,
        newContent,
        config,
        apiKey ?? undefined,
        regenerate,
      );
    },
    [chatId, config, apiKey, contextRebuildRequired],
  );

  const removeMessage = useCallback(
    async (messageId: string, regenerate?: boolean) => {
      if (!chatId) return;
      if (regenerate && contextRebuildRequired)
        throw new Error("Rebuild context before regenerating.");
      await removeMessageApi(
        chatId,
        messageId,
        config,
        apiKey ?? undefined,
        regenerate,
      );
    },
    [chatId, config, apiKey, contextRebuildRequired],
  );

  const regenerate = useCallback(async () => {
    if (!chatId) return;
    if (contextRebuildRequired)
      throw new Error("Rebuild context before regenerating.");
    await regenerateApi(chatId, config, apiKey ?? undefined);
  }, [chatId, config, apiKey, contextRebuildRequired]);

  const cancelQueued = useCallback(
    async (clientRequestId: string) => {
      if (!chatId) return false;
      const cancelled = await cancelQueuedItem(
        chatId,
        clientRequestId,
        config,
        apiKey ?? undefined,
      );
      dispatch(
        cancelled
          ? markQueuedCommandCancelled({ chatId, clientRequestId })
          : requestSseRefresh({ chatId }),
      );
      return cancelled;
    },
    [chatId, config, apiKey, dispatch],
  );

  const setQueuedPriority = useCallback(
    async (clientRequestId: string, priority: boolean) => {
      if (!chatId) return false;
      const updated = await updateQueuedItemPriority(
        chatId,
        clientRequestId,
        priority,
        config,
        apiKey ?? undefined,
      );
      if (!updated) dispatch(requestSseRefresh({ chatId }));
      return updated;
    },
    [chatId, config, apiKey, dispatch],
  );

  const updatePendingDelivery = useCallback(
    async (
      deliveryId: string,
      update: { push?: PushMode; cancel?: boolean },
    ) => {
      if (!chatId) return;
      try {
        await updatePendingDeliveryApi(
          chatId,
          deliveryId,
          update,
          config,
          apiKey ?? undefined,
        );
      } catch (error) {
        dispatch(requestSseRefresh({ chatId }));
        throw error;
      }
    },
    [chatId, config, apiKey, dispatch],
  );

  return {
    sendingAccount,
    submit,
    submitWithPending,
    abort,
    setParams,
    setGoal,
    updateGoal,
    controlGoal,
    respondToTool,
    respondToTools,
    updateMessage,
    removeMessage,
    regenerate,
    cancelQueued,
    setQueuedPriority,
    updatePendingDelivery,
  };
}

export default useChatActions;
