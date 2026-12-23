import {
  exceedsChatCommandTextLimit,
  messageNeedsFile,
  stageMessageAttachments,
  type DraftAttachment,
  type UploadChoice,
} from "../../../utils/attachmentFiles";
import {
  captureChatOpenReset,
  holdChatAdds,
} from "../../../services/refact/eventBus/store";
import { createAction, createAsyncThunk } from "@reduxjs/toolkit";
import { v4 as uuidv4 } from "uuid";
import {
  type PayloadWithIdAndTitle,
  type ChatThread,
  type ReasoningEffort,
  type PayloadWithId,
  type ToolUse,
  type ImageFile,
  type TextFile,
  IntegrationMeta,
  LspChatMode,
  PayloadWithChatAndMessageId,
  PayloadWithChatAndBoolean,
} from "./types";
import type { ToolConfirmationPauseReason } from "../../../services/refact";
import { type ChatMessages } from "../../../services/refact/types";
import type {
  ChatEventEnvelope,
  ChatHistoryCursor,
} from "../../../services/refact/chatSubscription";
import type { WorktreeMeta } from "../../../services/refact/worktrees";
import type { AppDispatch, AppStore, RootState } from "../../../app/store";
import { type SystemPrompts } from "../../../services/refact/prompts";
import { ChatHistoryItem } from "../../History/historySlice";
import { ideToolCallResponse } from "../../../hooks/useEventBusForIDE";
import {
  trajectoriesApi,
  trajectoryDataToChatThread,
  isUserMessage,
} from "../../../services/refact";
import {
  applyValidatedChatSettings,
  captureUserMessageRequest,
  createFreshChat,
  sendCapturedUserMessage,
  type UserMessageRequest,
  ChatCommandHttpError,
  openChatSession,
  updateVersionedChatSettings,
  type MessageContent,
  type OrdinarySettingsPatch,
} from "../../../services/refact/chatCommands";
import {
  beginPendingSubmission,
  pendingSubmissionStore,
  type SubmissionContent,
} from "../PendingSubmission/state";
import {
  adoptFreshChat,
  draftConnectionUsable,
  draftSettingsError,
  finishFreshChatSend,
  isLocalDraftChatId,
  setFreshSendUnknown,
  replaceDraftSettings,
} from "./draftSettings";
import { sameSettingsConnection } from "./versionedSettings";
import { selectConfig, selectApiKey } from "../../Config/configSlice";
import { hasUsableEngineEndpoint } from "../../../services/refact/apiUrl";
import {
  selectIsCompanionChat,
  selectCurrentThreadId,
  selectMessagesById,
  selectModelById,
  selectRuntimeById,
} from "./selectors";
import { push } from "../../Pages/pagesSlice";
import { SETUP_MODES } from "../../Setup/setupModes";
import { setError } from "../../Errors/errorsSlice";
import type {
  DiagnosticContext,
  BuddyConversationEntry,
  BuddyThreadMeta,
} from "../../Buddy/types";
import {
  buildBuddyInvestigationPrompt,
  buildBuddyInvestigationTitle,
  type BuddyInvestigationSource,
} from "../../Buddy/investigation";
import {
  createBuddyConversationRequest,
  fetchBuddyInvestigationContextRequest,
} from "../../../services/refact/buddy";

function toMessageContent(
  content: import("../../../services/refact/types").UserMessage["content"],
): MessageContent {
  if (typeof content === "string") return content;
  if (!Array.isArray(content)) return "";
  const out: (
    | { type: "text"; text: string }
    | { type: "image_url"; image_url: { url: string } }
  )[] = [];
  for (const item of content) {
    if ("type" in item && "text" in item && (item.type as string) === "text") {
      out.push({ type: "text", text: item.text });
    } else if ("type" in item && "image_url" in item) {
      out.push({ type: "image_url", image_url: item.image_url });
    } else if ("m_type" in item && "m_content" in item) {
      const { m_type, m_content } = item;
      if (m_type === "text") {
        out.push({ type: "text", text: String(m_content) });
      } else if (
        String(m_type).startsWith("image/") &&
        !String(m_type).includes("svg")
      ) {
        out.push({
          type: "image_url",
          image_url: { url: `data:${m_type};base64,${String(m_content)}` },
        });
      }
    }
  }
  return out.length ? out : "";
}

export const prependChatHistory = createAction<{
  chatId: string;
  before: number;
  start: number;
  revision: string;
  usage_before?: ChatHistoryCursor["usage_before"];
  messages: ChatMessages;
}>("chatThread/prependChatHistory");

export const newChatAction = createAction<
  (Partial<ChatThread> & { ordinaryDraft?: true }) | undefined
>("chatThread/new");

export const newOrdinaryChat = (
  options?: Pick<Partial<ChatThread>, "mode" | "title" | "model">,
) => newChatAction({ ...options, ordinaryDraft: true });

export interface TaskMeta {
  task_id: string;
  role: string;
  agent_id?: string;
  card_id?: string;
  planner_chat_id?: string;
}

type SubmitChatMessage = {
  chatId: string;
  previewAuthor?: SubmissionContent["author"];
  content: MessageContent;
  onRequestId?: (requestId: string, clientMessageId: string) => void;
  priority?: boolean;
  contextFiles?: unknown[];
  attachments?: unknown[];
  draftAttachments?: DraftAttachment[];
  uploadChoice?: UploadChoice;
  suppressAutoEnrichment?: boolean;
  appContextIds?: string[];
  initialSettings?: OrdinarySettingsPatch;
  validatedScope?: Record<string, unknown>;
};

type ChatStore = { getState: () => RootState; dispatch: AppDispatch };

const openingChats = new WeakMap<
  ChatStore["getState"],
  Map<
    string,
    {
      state: RootState;
      isCurrent?: () => boolean;
      result: ReturnType<typeof openChatSession>;
    }
  >
>();

export function openChatForSubscription(
  store: ChatStore,
  chatId: string,
  seed?: OrdinarySettingsPatch,
) {
  const state = store.getState();
  let requests = openingChats.get(store.getState);
  if (!requests) {
    requests = new Map();
    openingChats.set(store.getState, requests);
  }
  const tracked = requests;
  const current = requests.get(chatId);
  const resetOpenedTopics = store.dispatch(captureChatOpenReset(chatId));
  if (
    !seed &&
    current &&
    sameSettingsConnection(current.state, state) &&
    (current.isCurrent?.() ?? !resetOpenedTopics)
  )
    return current.result;
  const hold = store.dispatch(
    holdChatAdds(chatId, () => sameSettingsConnection(state, store.getState())),
  );
  const request = openChatSession(
    chatId,
    selectConfig(state),
    selectApiKey(state) ?? undefined,
    seed,
  )
    .then((opened) => {
      if (!sameSettingsConnection(state, store.getState()))
        throw new Error(
          "The engine connection changed while opening the chat.",
        );
      resetOpenedTopics?.reset();
      return opened;
    })
    .finally(() => {
      hold?.release();
      if (tracked.get(chatId)?.result === request) tracked.delete(chatId);
    });
  requests.set(chatId, {
    state,
    isCurrent: hold?.isCurrent,
    result: request,
  });
  return request;
}

const explicitChatStarts = new WeakMap<
  ChatStore["getState"],
  Map<string, Promise<void>>
>();

function getExplicitChatStart(store: ChatStore, chatId: string) {
  return explicitChatStarts.get(store.getState)?.get(chatId);
}

export function seedExplicitNewChat(
  store: ChatStore,
  chatId: string,
  seed: OrdinarySettingsPatch,
) {
  let starts = explicitChatStarts.get(store.getState);
  if (!starts) {
    starts = new Map();
    explicitChatStarts.set(store.getState, starts);
  }
  const tracked = starts;
  const state = store.getState();
  const request = openChatForSubscription(store, chatId, seed).then(
    async (opened) => {
      if (opened.status === "existing") {
        const receipt = await updateVersionedChatSettings(
          chatId,
          {
            expected_revision: opened.revision,
            mutation_id: uuidv4(),
            patch: seed,
          },
          selectConfig(state),
          selectApiKey(state) ?? undefined,
        );
        if (receipt.result_revision !== receipt.current_revision)
          throw new Error(
            "The engine did not confirm the initial chat settings.",
          );
      }
      if (tracked.get(chatId) === request) tracked.delete(chatId);
    },
  );
  tracked.set(chatId, request);
  return request;
}

function isUnknownSendOutcome(error: unknown): boolean {
  if (!(error instanceof ChatCommandHttpError) || error.status !== 409)
    return false;
  try {
    const body: unknown = JSON.parse(error.body);
    return (
      body !== null &&
      typeof body === "object" &&
      "code" in body &&
      body.code === "outcome_unknown"
    );
  } catch {
    return false;
  }
}

function isDefiniteCommandRejection(error: unknown): boolean {
  if (!(error instanceof ChatCommandHttpError)) return false;
  if (error.status >= 400 && error.status < 500) return error.status !== 408;
  if (error.status !== 503) return false;
  try {
    const body: unknown = JSON.parse(error.body);
    return (
      body !== null &&
      typeof body === "object" &&
      "code" in body &&
      body.code === "engine_stopping"
    );
  } catch {
    return false;
  }
}

function isDefiniteCreationRejection(error: unknown): boolean {
  if (isDefiniteCommandRejection(error)) return true;
  if (!(error instanceof ChatCommandHttpError) || error.status !== 503)
    return false;
  const code = draftSettingsError(error).code;
  return code === "chat_settings_not_ready" || code === "chat_storage_closing";
}

export async function submitChatMessage(
  store: AppStore,
  input: SubmitChatMessage,
) {
  const state = store.getState();
  const runtime = selectRuntimeById(state, input.chatId);
  if (
    Boolean(runtime?.worker_resume_pending) ||
    Boolean(runtime?.fresh_send_pending) ||
    runtime?.fresh_send_unknown
  )
    return false;
  if (isLocalDraftChatId(input.chatId) && !runtime?.draft_settings)
    return false;
  if (!runtime?.draft_settings) return submitToChat(store, input);
  if (input.initialSettings ?? input.validatedScope) return false;
  return withFreshChat(store, input.chatId, (chatId, revision) =>
    submitToChat(store, { ...input, chatId }, revision),
  );
}

export async function withFreshChat<T>(
  store: AppStore,
  draftId: string,
  admitted: (chatId: string, revision: string) => T | Promise<T>,
  signal?: AbortSignal,
): Promise<T | false> {
  const state = store.getState();
  const runtime = selectRuntimeById(state, draftId);
  const draft = runtime?.draft_settings;
  if (
    !draft ||
    Boolean(draft.creating) ||
    Boolean(draft.unknown) ||
    !draftConnectionUsable(state)
  )
    return false;
  const creationId = uuidv4();
  const currentDraft = () =>
    selectRuntimeById(store.getState(), draftId)?.draft_settings;
  store.dispatch(
    replaceDraftSettings({
      chatId: draftId,
      draft: { seed: draft.seed, creating: creationId },
    }),
  );
  let created: Awaited<ReturnType<typeof createFreshChat>>;
  try {
    created = await createFreshChat(
      state.config,
      selectApiKey(state) ?? undefined,
      creationId,
      {
        seed: Object.keys(draft.seed).length ? draft.seed : undefined,
        title: runtime.thread.title === "" ? undefined : runtime.thread.title,
      },
      "chat",
      signal,
    );
    const now = store.getState();
    if (currentDraft()?.creating !== creationId) return false;
    if (!sameSettingsConnection(state, now) || !draftConnectionUsable(now))
      throw new Error(
        "The engine connection changed while creating this chat.",
      );
    if (selectRuntimeById(now, created.chat_id))
      throw new Error(
        "The engine returned a chat identity already present in this workspace.",
      );
  } catch (cause) {
    if (currentDraft()?.creating === creationId) {
      const unknown = !isDefiniteCreationRejection(cause);
      store.dispatch(
        replaceDraftSettings({
          chatId: draftId,
          draft: {
            seed: draft.seed,
            unknown,
            error: unknown
              ? {
                  detail:
                    "Chat creation was not confirmed. Your message was not sent. Copy your draft to a new chat to try again.",
                }
              : draftSettingsError(cause),
          },
        }),
      );
    }
    return false;
  }

  const chatId = created.chat_id;
  store.dispatch(
    adoptFreshChat({
      draftId,
      chatId,
      creationId,
      revision: created.settings_revision,
    }),
  );
  try {
    if (
      !sameSettingsConnection(state, store.getState()) ||
      !draftConnectionUsable(store.getState())
    )
      return false;
    if (
      selectRuntimeById(store.getState(), chatId)?.client_draft_id !== draftId
    )
      return false;
    return await admitted(chatId, created.settings_revision);
  } finally {
    store.dispatch(finishFreshChatSend({ chatId }));
  }
}

async function submitToChat(
  store: AppStore,
  input: SubmitChatMessage,
  freshRevision?: string,
) {
  const { chatId, content } = input;
  const state = store.getState();
  const config = selectConfig(state);
  const apiKey = selectApiKey(state) ?? undefined;
  const previewText =
    typeof content === "string"
      ? content
      : content
          .flatMap((part) => (part.type === "text" ? [part.text] : []))
          .join("\n");
  const preview: SubmissionContent = {
    author: input.previewAuthor,
    text: messageNeedsFile(previewText)
      ? previewText.slice(0, 1024) + "…"
      : previewText,
    attachmentCount:
      (input.draftAttachments?.length ?? 0) +
      (input.attachments?.length ?? 0) +
      (typeof content === "string"
        ? 0
        : content.filter((part) => part.type === "image_url").length),
  };
  const pending = beginPendingSubmission(store, chatId, preview);
  const stillCurrent = () =>
    pending.isCurrentConnection() &&
    sameSettingsConnection(state, store.getState());
  const cold =
    !freshRevision && !selectRuntimeById(state, chatId)?.snapshot_received;
  const resetAfterAdmission = cold
    ? store.dispatch(captureChatOpenReset(chatId))
    : undefined;
  let attemptedPost = false;
  try {
    if (freshRevision) {
      const incarnation = freshRevision.split(".")[0];
      if (!pending.bindIncarnation(incarnation)) return false;
      store.dispatch(bindSubmissionIncarnation({ chatId, incarnation }));
    }
    const explicitStart = getExplicitChatStart(store, chatId);
    if (explicitStart) await explicitStart;
    if (
      input.initialSettings !== undefined ||
      input.validatedScope !== undefined
    ) {
      const opened = await openChatSession(
        chatId,
        config,
        apiKey,
        input.initialSettings,
      );
      if (!stillCurrent())
        throw new Error("The engine connection changed before sending.");
      const revision = opened.revision;
      const incarnation = revision.split(".")[0];
      if (!pending.bindIncarnation(incarnation))
        throw new Error(
          "The chat changed before sending. Review the target chat and try again.",
        );
      if (input.initialSettings && opened.status === "existing") {
        const updated = await updateVersionedChatSettings(
          chatId,
          {
            expected_revision: revision,
            mutation_id: uuidv4(),
            patch: input.initialSettings,
          },
          config,
          apiKey,
        );
        if (
          updated.current_revision !== updated.result_revision ||
          updated.result_revision.split(".")[0] !== incarnation
        )
          throw new Error(
            "The engine did not confirm the initial chat settings.",
          );
      }
      if (input.validatedScope) {
        if (!stillCurrent())
          throw new Error(
            "The engine connection changed before setting the chat scope.",
          );
        const linkedRevision = await applyValidatedChatSettings(
          chatId,
          input.validatedScope,
          config,
          apiKey,
        );
        if (!linkedRevision || linkedRevision.split(".")[0] !== incarnation)
          throw new Error("The engine did not confirm the chat scope.");
      }
      store.dispatch(bindSubmissionIncarnation({ chatId, incarnation }));
      resetAfterAdmission?.reset();
    }
    if (!stillCurrent())
      throw new Error("The engine connection changed before sending.");
    const companion = selectIsCompanionChat(state, chatId);
    if (
      companion &&
      (Boolean(input.draftAttachments?.length) ||
        Boolean(input.attachments?.length))
    )
      throw new Error("Buddy accepts text messages only.");
    if (companion && exceedsChatCommandTextLimit(previewText))
      throw new Error(
        "Buddy accepts text messages up to 2 MiB. Shorten this message before sending.",
      );
    const confirmedModel =
      input.uploadChoice && "upload_model" in input.uploadChoice
        ? input.uploadChoice.upload_model
        : undefined;
    let initialModel = selectModelById(state, chatId);
    const stagingCurrent = () => {
      const now = store.getState();
      if (!stillCurrent() || !selectRuntimeById(now, chatId)) return false;
      const model = selectModelById(now, chatId);
      if (freshRevision && !initialModel) initialModel = model;
      if (
        model !== initialModel ||
        (confirmedModel && model && confirmedModel !== model)
      )
        throw new Error(
          "The selected model changed. Review the attachments before sending.",
        );
      return true;
    };
    const staged =
      companion ||
      (!input.draftAttachments?.length && !messageNeedsFile(previewText))
        ? { content, attachments: [] }
        : await stageMessageAttachments(
            chatId,
            content,
            input.draftAttachments ?? [],
            input.uploadChoice,
            config,
            apiKey,
            stagingCurrent,
          );
    if (!(staged.attachments.length ? stagingCurrent() : stillCurrent()))
      throw new Error("The engine connection changed before sending.");
    const requestId = uuidv4();
    pending.sending(requestId);
    input.onRequestId?.(requestId, pending.id);
    const options = {
      apiKey,
      clientMessageId: pending.id,
      requestId,
      priority: input.priority,
      contextFiles: input.contextFiles,
      attachments: staged.attachments.length
        ? [...(input.attachments ?? []), ...staged.attachments]
        : input.attachments,
      suppressAutoEnrichment: input.suppressAutoEnrichment,
      appContextIds: input.appContextIds,
    };
    const request = captureUserMessageRequest(staged.content, options);
    if (freshRevision)
      freshSendRetries(store).set(chatId, {
        state,
        revision: freshRevision,
        request,
        clientMessageId: pending.id,
        fileIds: input.draftAttachments?.map((file) => file.id),
        preview,
      });
    let receipt;
    try {
      attemptedPost = true;
      receipt = await sendCapturedUserMessage(chatId, config, apiKey, request);
    } catch (cause) {
      if (
        freshRevision &&
        !isDefiniteCommandRejection(cause) &&
        stillCurrent()
      ) {
        store.dispatch(setFreshSendUnknown({ chatId, unknown: true }));
      } else freshSendRetries(store).delete(chatId);
      throw cause;
    }
    if (
      freshRevision &&
      stillCurrent() &&
      receipt.disposition === "outcome_unknown"
    )
      store.dispatch(setFreshSendUnknown({ chatId, unknown: true }));
    else freshSendRetries(store).delete(chatId);
    if (stillCurrent()) {
      resetAfterAdmission?.reset();
      if (receipt.status === "duplicate")
        store.dispatch(requestSseRefresh({ chatId }));
      if (receipt.disposition === "rejected") {
        const cause = new Error("The engine rejected this message.");
        pending.fail(cause.message, false);
        return false;
      }
      if (receipt.disposition === "outcome_unknown") {
        pending.fail(
          "The previous Send outcome is unknown. Resend explicitly to try again.",
          true,
        );
        return false;
      }
      pending.accepted();
    }
    return stillCurrent();
  } catch (error) {
    const definiteRejection =
      isDefiniteCommandRejection(error) && !isUnknownSendOutcome(error);
    if (attemptedPost && !definiteRejection && stillCurrent())
      resetAfterAdmission?.reset();
    pending.fail(
      error instanceof Error ? error.message : "Could not send message.",
      attemptedPost && !definiteRejection,
    );
    throw error;
  } finally {
    pending.release();
  }
}

type FreshSendRetry = {
  state: RootState;
  revision: string;
  request: UserMessageRequest;
  fileIds?: string[];
  clientMessageId: string;
  preview: SubmissionContent;
};
const retryStore = new WeakMap<AppStore, Map<string, FreshSendRetry>>();
function freshSendRetries(store: AppStore) {
  let entries = retryStore.get(store);
  if (!entries) {
    entries = new Map();
    retryStore.set(store, entries);
  }
  return entries;
}

export async function retryFreshSend(store: AppStore, chatId: string) {
  const now = store.getState();
  const rt = now.chat.threads[chatId];
  const retries = freshSendRetries(store);
  const retry = retries.get(chatId);
  if (
    !rt?.fresh_send_unknown ||
    !retry ||
    rt.fresh_settings_revision !== retry.revision ||
    !draftConnectionUsable(now) ||
    !sameSettingsConnection(retry.state, now) ||
    (retry.state.eventBus.identity &&
      retry.state.eventBus.identity.instance_id !==
        now.eventBus.identity?.instance_id)
  )
    return false;
  store.dispatch(
    setFreshSendUnknown({ chatId, unknown: false, retrying: true }),
  );
  const pending = beginPendingSubmission(
    store,
    chatId,
    retry.preview,
    retry.clientMessageId,
  );
  const current = () =>
    pending.isCurrentConnection() &&
    sameSettingsConnection(now, store.getState());
  try {
    if (!pending.bindIncarnation(retry.revision.split(".")[0])) return false;
    pending.sending(retry.request.requestId);
    const receipt = await sendCapturedUserMessage(
      chatId,
      now.config,
      selectApiKey(now) ?? undefined,
      retry.request,
    );
    if (
      !current() ||
      receipt.disposition === "rejected" ||
      receipt.disposition === "outcome_unknown"
    ) {
      pending.fail("The first Send outcome is unknown.", true);
      return false;
    }
    retries.delete(chatId);
    if (retry.fileIds?.length)
      store.dispatch(
        removeThreadAttachments({ id: chatId, fileIds: retry.fileIds }),
      );
    pending.accepted();
    if (receipt.status === "duplicate")
      store.dispatch(requestSseRefresh({ chatId }));
    return true;
  } catch {
    pending.fail("The first Send outcome is unknown.", true);
    return false;
  } finally {
    if (retries.has(chatId))
      store.dispatch(setFreshSendUnknown({ chatId, unknown: true }));
    store.dispatch(finishFreshChatSend({ chatId }));
    pending.release();
  }
}

export const sendChatSubmission =
  (input: SubmitChatMessage) =>
  (_dispatch: AppDispatch, getState: () => RootState) =>
    submitChatMessage(pendingSubmissionStore(getState), input);

export const bindSubmissionIncarnation = createAction<{
  chatId: string;
  incarnation: string;
}>("chatThread/bindSubmissionIncarnation");
export const observeSubmissionSnapshot = createAction<{
  chatId: string;
  receipts: import("./types").SubmissionReceipt[];
}>("chatThread/observeSubmissionSnapshot");

export const observeSubmissionReceipt = createAction<{
  chatId: string;
  incarnation: string;
  sequence: number;
  receipt: import("./types").SubmissionReceipt;
}>("chatThread/observeSubmissionReceipt");

export function decodeSubmissionReceipt(
  value: unknown,
): import("./types").SubmissionReceipt | undefined {
  if (
    !value ||
    typeof value !== "object" ||
    !("request_id" in value) ||
    typeof value.request_id !== "string" ||
    !value.request_id
  )
    return;
  const state =
    "state" in value
      ? value.state
      : "kind" in value
        ? (
            {
              submission_accepted: "queued",
              submission_preparing: "preparing",
              submission_saved: "saved",
              submission_dispatched: "dispatched",
              submission_rejected: "rejected",
              submission_cancelled: "cancelled",
            } as Record<string, string>
          )[String(value.kind)]
        : undefined;
  if (
    state !== "queued" &&
    state !== "preparing" &&
    state !== "saved" &&
    state !== "dispatched" &&
    state !== "rejected" &&
    state !== "cancelled"
  )
    return;
  if (
    (state === "saved" || state === "dispatched") &&
    (!("message_id" in value) ||
      typeof value.message_id !== "string" ||
      !value.message_id)
  )
    return;
  return {
    requestId: value.request_id,
    state,
    ...("message_id" in value &&
      typeof value.message_id === "string" && { messageId: value.message_id }),
    ...("reason" in value &&
      typeof value.reason === "string" && { reason: value.reason }),
  };
}

export const sendIdeMessagesToCurrentChat = createAsyncThunk(
  "chatThread/sendIdeMessagesToCurrentChat",
  async (
    arg: { chatId?: string; messages: ChatMessages; priority?: boolean },
    api,
  ) => {
    const state = api.getState() as RootState;
    const chatId = arg.chatId ?? selectCurrentThreadId(state);
    if (!chatId) return;
    const store = pendingSubmissionStore(api.getState as () => RootState);

    const failures: unknown[] = [];
    for (const m of arg.messages) {
      if (!sameSettingsConnection(state, store.getState())) break;
      if (!isUserMessage(m)) continue;
      const content = toMessageContent(m.content);
      const empty =
        typeof content === "string"
          ? content.trim().length === 0
          : content.length === 0;
      if (empty) continue;
      try {
        const current = await submitChatMessage(store, {
          chatId,
          content,
          priority: arg.priority,
        });
        if (!current) break;
      } catch (error) {
        failures.push(error);
      }
    }
    if (failures.length) throw failures[0];
  },
);

export const createChatWithId = createAction<{
  id: string;
  title?: string;
  isTaskChat?: boolean;
  openTab?: boolean;
  locallyCreated?: boolean;
  activate?: boolean;
  mode?: string;
  taskMeta?: TaskMeta;
  model?: string;
  parentId?: string;
  linkType?: string;
  rootChatId?: string;
  worktree?: WorktreeMeta | null;
}>("chatThread/createWithId");

const SETUP_START_MESSAGES: Record<string, string> = {
  setup: "Start project setup for this repository.",
  setup_skills: "Help me set up project skills.",
  setup_agents_md: "Help me create or update AGENTS.md instructions.",
  setup_mcp: "Help me find and configure MCPs for this project.",
  setup_commands: "Help me define project commands.",
  setup_subagents: "Help me define project subagents.",
  setup_hooks: "Help me set up lifecycle hooks for this project.",
  setup_knowledge: "Help me seed durable project knowledge.",
};

export const openChatInModeAndStart = createAsyncThunk<
  undefined,
  { mode: string; initialMessage?: string },
  { dispatch: AppDispatch; state: RootState }
>(
  "chatThread/openChatInModeAndStart",
  async ({ mode, initialMessage }, api) => {
    const action = SETUP_MODES.find((action) => action.mode === mode);
    const state = api.getState();
    const connection = selectConfig(state);
    if (!action || !hasUsableEngineEndpoint(connection)) return undefined;
    try {
      const { chat_id: chatId } = await createFreshChat(
        connection,
        selectApiKey(state) ?? undefined,
        uuidv4(),
        {},
        { setup: action.target },
      );
      if (!sameSettingsConnection(state, api.getState())) return undefined;
      api.dispatch(createChatWithId({ id: chatId, mode }));
      api.dispatch(push({ name: "chat" }));
      await submitChatMessage(pendingSubmissionStore(api.getState), {
        chatId,
        content: initialMessage ?? SETUP_START_MESSAGES[mode],
      });
    } catch (error) {
      if (sameSettingsConnection(state, api.getState())) {
        api.dispatch(
          setError(
            error instanceof Error
              ? error.message
              : "Could not start project setup.",
          ),
        );
      }
    }
  },
);

export const newChatWithInitialMessages = createAsyncThunk(
  "chatThread/newChatWithInitialMessages",
  async (
    arg: {
      title?: string;
      mode?: string;
      messages: ChatMessages;
      priority?: boolean;
    },
    api,
  ) => {
    api.dispatch(newOrdinaryChat({ title: arg.title, mode: arg.mode }));
    const state = api.getState() as RootState;
    let chatId = state.chat.current_thread_id;
    if (!chatId) return;
    const store = pendingSubmissionStore(api.getState as () => RootState);

    const failures: unknown[] = [];
    for (const m of arg.messages) {
      if (!sameSettingsConnection(state, store.getState())) break;
      if (!isUserMessage(m)) continue;
      const content = toMessageContent(m.content);
      const empty =
        typeof content === "string"
          ? content.trim().length === 0
          : content.length === 0;
      if (empty) continue;
      try {
        const current = await submitChatMessage(store, {
          chatId,
          content,
          priority: arg.priority,
        });
        if (!current) break;
        if (!store.getState().chat.threads[chatId]) {
          const adoptedId: string | undefined = Object.values(
            store.getState().chat.threads,
          ).find((runtime) => runtime?.client_draft_id === chatId)?.thread.id;
          if (!adoptedId) break;
          chatId = adoptedId;
        }
      } catch (error) {
        failures.push(error);
      }
    }
    if (failures.length) throw failures[0];
  },
);

export const newIntegrationChat = createAction<{
  integration: IntegrationMeta;
  messages: ChatMessages;
  request_attempt_id: string;
}>("chatThread/newIntegrationChat");

export const setLastUserMessageId = createAction<PayloadWithChatAndMessageId>(
  "chatThread/setLastUserMessageId",
);

export const setIsNewChatSuggested = createAction<PayloadWithChatAndBoolean>(
  "chatThread/setIsNewChatSuggested",
);

export const setIsNewChatSuggestionRejected =
  createAction<PayloadWithChatAndBoolean>(
    "chatThread/setIsNewChatSuggestionRejected",
  );

export const backUpMessages = createAction<
  PayloadWithId & {
    messages: ChatThread["messages"];
  }
>("chatThread/backUpMessages");

export type SetChatModelPayload = {
  chatId?: string;
  model: string;
  modelMaxContextTokens?: number;
  previousModelMaxContextTokens?: number;
};

export const setChatModel = createAction<SetChatModelPayload>(
  "chatThread/setChatModel",
);
export const getSelectedChatModel = (state: RootState) => {
  const runtime = state.chat.threads[state.chat.current_thread_id] as
    | { thread: { model: string } }
    | undefined;
  return runtime?.thread.model ?? "";
};

export const setSystemPrompt = createAction<SystemPrompts>(
  "chatThread/setSystemPrompt",
);

export const removeChatFromCache = createAction<PayloadWithId>(
  "chatThread/removeChatFromCache",
);

export const restoreChat = createAction<ChatHistoryItem>(
  "chatThread/restoreChat",
);

export const updateOpenThread = createAction<{
  id: string;
  thread: Partial<ChatThread>;
}>("chatThread/updateOpenThread");

export const updateChatRuntimeFromSessionState = createAction<{
  id: string;
  session_state:
    | "idle"
    | "generating"
    | "executing_tools"
    | "paused"
    | "waiting_ide"
    | "waiting_user_input"
    | "interrupted"
    | "completed"
    | "error";
  error?: string;
  source?: "sidebar";
}>("chatThread/updateChatRuntimeFromSessionState");

export const switchToThread = createAction<
  PayloadWithId & { openTab?: boolean }
>("chatThread/switchToThread");

export const closeThread = createAction<PayloadWithId & { force?: boolean }>(
  "chatThread/closeThread",
);

export const reorderOpenThreads = createAction<{
  sourceId: string;
  targetId: string;
}>("chatThread/reorderOpenThreads");

export const setThreadPauseReasons = createAction<{
  id: string;
  pauseReasons: ToolConfirmationPauseReason[];
}>("chatThread/setPauseReasons");

export const clearThreadPauseReasons = createAction<PayloadWithId>(
  "chatThread/clearPauseReasons",
);

export const setThreadConfirmationStatus = createAction<{
  id: string;
  wasInteracted: boolean;
  confirmationStatus: boolean;
}>("chatThread/setConfirmationStatus");

export const addThreadAttachment = createAction<{
  id: string;
  file: DraftAttachment;
}>("chatThread/addAttachment");
export const removeThreadAttachments = createAction<{
  id: string;
  fileIds: string[];
}>("chatThread/removeAttachments");

export const addThreadImage = createAction<{ id: string; image: ImageFile }>(
  "chatThread/addImage",
);

export const removeThreadImageByIndex = createAction<{
  id: string;
  index: number;
}>("chatThread/removeImageByIndex");

export const resetThreadImages = createAction<PayloadWithId>(
  "chatThread/resetImages",
);

export const addThreadTextFile = createAction<{ id: string; file: TextFile }>(
  "chatThread/addTextFile",
);

export const removeThreadTextFileByIndex = createAction<{
  id: string;
  index: number;
}>("chatThread/removeTextFileByIndex");

export const resetThreadTextFiles = createAction<PayloadWithId>(
  "chatThread/resetTextFiles",
);

export const clearChatError = createAction<PayloadWithId>(
  "chatThread/clearError",
);

export const enableSend = createAction<PayloadWithId>("chatThread/enableSend");
export const setPreventSend = createAction<PayloadWithId>(
  "chatThread/preventSend",
);
export const setAreFollowUpsEnabled = createAction<boolean>(
  "chat/setAreFollowUpsEnabled",
);

export const setToolUse = createAction<ToolUse>("chatThread/setToolUse");

export const setThreadMode = createAction<{
  chatId: string;
  mode: string;
  threadDefaults?: {
    include_project_info?: boolean;
    auto_approve_editing_tools?: boolean;
    auto_approve_dangerous_commands?: boolean;
  };
}>("chatThread/setThreadMode");

export const setThreadWorktree = createAction<{
  chatId: string;
  worktree: WorktreeMeta | null;
}>("chatThread/setThreadWorktree");

export const setBoostReasoning = createAction<PayloadWithChatAndBoolean>(
  "chatThread/setBoostReasoning",
);

export const setAutoApproveEditingTools =
  createAction<PayloadWithChatAndBoolean>(
    "chatThread/setAutoApproveEditingTools",
  );

export const setAutoApproveDangerousCommands =
  createAction<PayloadWithChatAndBoolean>(
    "chatThread/setAutoApproveDangerousCommands",
  );

export const saveTitle = createAction<PayloadWithIdAndTitle>(
  "chatThread/saveTitle",
);

export const setSendImmediately = createAction<
  boolean | PayloadWithChatAndBoolean
>("chatThread/setSendImmediately");

export const setChatMode = createAction<
  LspChatMode | { chatId?: string; mode: LspChatMode }
>("chatThread/setChatMode");

export const setIntegrationData = createAction<
  | (Partial<IntegrationMeta> & { chatId?: string })
  | { chatId?: string; value: Partial<IntegrationMeta> | null }
  | null
>("chatThread/setIntegrationData");

export const setIsWaitingForResponse = createAction<{
  id: string;
  value: boolean;
}>("chatThread/setIsWaiting");

export const markThreadSseError = createAction<{
  id: string;
  error: string;
  final?: boolean;
  /** Only the live stream is lost; the chat itself can still come back. */
  recoverable?: boolean;
}>("chatThread/markSseError");

export const clearThreadSubscriptionFailure = createAction<{ id: string }>(
  "chatThread/clearSubscriptionFailure",
);

export const setMaxNewTokens = createAction<
  number | { chatId?: string; value: number }
>("chatThread/setMaxNewTokens");

export const fixBrokenToolMessages = createAction<PayloadWithId>(
  "chatThread/fixBrokenToolMessages",
);

export const upsertToolCall = createAction<
  Parameters<typeof ideToolCallResponse>[0] & { replaceOnly?: boolean }
>("chatThread/upsertToolCall");

export const setIncreaseMaxTokens = createAction<
  boolean | PayloadWithChatAndBoolean
>("chatThread/setIncreaseMaxTokens");

export const setIncludeProjectInfo = createAction<PayloadWithChatAndBoolean>(
  "chatThread/setIncludeProjectInfo",
);

export const setReasoningEffort = createAction<{
  chatId: string;
  value: ReasoningEffort | null;
}>("chatThread/setReasoningEffort");

export const setThinkingBudget = createAction<{
  chatId: string;
  value: number | null;
}>("chatThread/setThinkingBudget");

export const setTemperature = createAction<{
  chatId: string;
  value: number | null;
}>("chatThread/setTemperature");

export const setFrequencyPenalty = createAction<{
  chatId: string;
  value: number | null;
}>("chatThread/setFrequencyPenalty");

export const setMaxTokens = createAction<{
  chatId: string;
  value: number | null;
}>("chatThread/setMaxTokens");

export const setAutoCompressionCap = createAction<{
  chatId: string;
  value: number | null;
}>("chatThread/setAutoCompressionCap");

export const setContextTokensCap = createAction<{
  chatId: string;
  value: number | null;
}>("chatThread/setContextTokensCap");

export const setParallelToolCalls = createAction<{
  chatId: string;
  value: boolean | null;
}>("chatThread/setParallelToolCalls");

export const clearPythonLiveState = createAction<{ id: string }>(
  "chatThread/clearPythonLiveState",
);

export const removePythonApproval = createAction<{
  id: string;
  requestId: string;
}>("chatThread/removePythonApproval");

export const beginChatSettingsStream = createAction<{
  chatId: string;
  streamId: string;
}>("chatThread/beginChatSettingsStream");

export const clearChatSettingsConnection = createAction<{
  keepProfile: boolean;
}>("chatThread/clearChatSettingsConnection");

export const observeChatSettingsHeader = createAction<{
  chatId: string;
  revision?: string;
  supported?: boolean;
  thread?: import("../../../services/refact/chatSubscription").ThreadParams;
}>("chatThread/observeChatSettingsHeader");

export const replaceChatSettingsIntent = createAction<{
  chatId: string;
  intent: import("./versionedSettings").SettingsIntent | undefined;
}>("chatThread/replaceChatSettingsIntent");

export const applyChatEvent = createAction<ChatEventEnvelope>(
  "chatThread/applyChatEvent",
);

export type IdeToolRequiredPayload = {
  chatId: string;
  toolCallId: string;
  toolName: string;
  args: unknown;
};

export const ideToolRequired = createAction<IdeToolRequiredPayload>(
  "chatThread/ideToolRequired",
);

export const hydratePersistedChatTabs = createAction(
  "chatThread/hydratePersistedChatTabs",
);

export const requestSseRefresh = createAction<{ chatId: string }>(
  "chatThread/requestSseRefresh",
);

export const markQueuedCommandCancelled = createAction<{
  chatId: string;
  clientRequestId: string;
}>("chatThread/markQueuedCommandCancelled");

export const setAutoEnrichmentEnabled = createAction<PayloadWithChatAndBoolean>(
  "chatThread/setAutoEnrichmentEnabled",
);

export const setAutoCompactEnabled = createAction<PayloadWithChatAndBoolean>(
  "chatThread/setAutoCompactEnabled",
);

export const markMemoryEnrichmentUserTouched = createAction<{ chatId: string }>(
  "chatThread/markMemoryEnrichmentUserTouched",
);

export const setManualPreviewItems = createAction<{
  chatId: string;
  items: import("./types").ManualPreviewItem[];
}>("chatThread/setManualPreviewItems");

export const removeManualPreviewItem = createAction<{
  chatId: string;
  index: number;
}>("chatThread/removeManualPreviewItem");

export const clearManualPreviewItems = createAction<{ chatId: string }>(
  "chatThread/clearManualPreviewItems",
);

export const clearSseRefreshRequest = createAction(
  "chatThread/clearSseRefreshRequest",
);

export const setTaskWidgetExpanded = createAction<{
  id: string;
  expanded: boolean;
}>("chatThread/setTaskWidgetExpanded");

export const setTaskGoalExpanded = createAction<{
  id: string;
  expanded: boolean;
}>("chatThread/setTaskGoalExpanded");

export const openBuddyChat = createAction<{ chat_id: string; title?: string }>(
  "chat/openBuddyChat",
);

export const newBuddyChatAction = createAction<{ chat_id: string }>(
  "chat/newBuddyChat",
);

type OpenableBuddyChatKind = "chat" | "setup" | "workflow";

function normalizeOpenableBuddyChatKind(
  kind: BuddyConversationEntry["kind"],
): OpenableBuddyChatKind | null {
  if (kind === "chat" || kind === "setup" || kind === "workflow") return kind;
  return null;
}

function describeError(error: unknown): string {
  if (error instanceof Error && error.message.trim()) return error.message;
  return "Unknown error";
}

export const openExistingBuddyChat = createAsyncThunk<
  undefined,
  BuddyConversationEntry,
  { dispatch: AppDispatch; state: RootState }
>("chat/openExistingBuddyChat", async (entry, thunkApi) => {
  const openableKind = normalizeOpenableBuddyChatKind(entry.kind);
  if (!openableKind) {
    throw new Error(`Buddy conversation kind ${entry.kind} cannot be opened`);
  }

  const buddyMeta: BuddyThreadMeta = {
    is_buddy_chat: true,
    buddy_chat_kind: openableKind,
    workflow_id: openableKind === "workflow" ? entry.id : null,
  };

  const fallback: ChatHistoryItem = {
    id: entry.id,
    title: entry.title || "Untitled",
    model: "",
    mode: "buddy",
    tool_use: "agent",
    messages: [],
    context_tokens_cap: undefined,
    include_project_info: true,
    increase_max_tokens: false,
    last_user_message_id: "",
    buddy_meta: buddyMeta,
    createdAt: entry.created_at,
    updatedAt: entry.updated_at,
  };
  let hydrated = false;

  try {
    const result = await thunkApi
      .dispatch(
        trajectoriesApi.endpoints.getTrajectory.initiate(entry.id, {
          forceRefetch: true,
          subscribe: false,
        }),
      )
      .unwrap();

    const thread = trajectoryDataToChatThread(result);
    const historyItem: ChatHistoryItem = {
      ...thread,
      createdAt: result.created_at,
      updatedAt: result.updated_at,
      title: result.title,
      isTitleGenerated: result.isTitleGenerated,
      buddy_meta: buddyMeta,
    };
    thunkApi.dispatch(restoreChat(historyItem));
    hydrated = true;
  } catch (error) {
    const message = `Buddy could not load saved messages for this chat. ${describeError(
      error,
    )}`;
    thunkApi.dispatch(
      restoreChat({
        ...fallback,
        messages: [
          {
            role: "assistant",
            content: message,
            message_id: `buddy-hydration-failed-${entry.id}`,
            finish_reason: "error",
          },
        ],
        session_state: "error",
      }),
    );
    thunkApi.dispatch(
      updateChatRuntimeFromSessionState({
        id: entry.id,
        session_state: "error",
        error: message,
      }),
    );
  }

  if (hydrated) {
    thunkApi.dispatch(requestSseRefresh({ chatId: entry.id }));
  }
  thunkApi.dispatch(push({ name: "chat" }));

  return undefined;
});

export const startBuddyInvestigation = createAsyncThunk<
  { chat_id: string; title: string } | undefined,
  {
    triggerText: string;
    triggerSource: BuddyInvestigationSource;
    sourceChatId?: string;
    diagnostic?: DiagnosticContext | null;
  },
  { dispatch: AppDispatch; state: RootState }
>(
  "chat/startBuddyInvestigation",
  async ({ triggerText, triggerSource, sourceChatId, diagnostic }, api) => {
    const state = api.getState();
    const connection = selectConfig(state);
    if (!hasUsableEngineEndpoint(connection)) return undefined;

    const apiKey = selectApiKey(state) ?? undefined;
    const messages = sourceChatId
      ? selectMessagesById(state, sourceChatId)
      : [];
    const title = buildBuddyInvestigationTitle(triggerText);

    const [meta, context] = await Promise.all([
      createBuddyConversationRequest(connection, apiKey, { title }),
      fetchBuddyInvestigationContextRequest(connection, apiKey, {
        error: triggerText,
        source_file: diagnostic?.source_file ?? undefined,
        tool_name: diagnostic?.tool_name ?? undefined,
        chat_id: sourceChatId ?? diagnostic?.chat_id ?? undefined,
        diagnostic_id: diagnostic?.diagnostic_id,
        collected_at: diagnostic?.collected_at ?? undefined,
      }).catch(() => ({
        logs: "Investigation logs were unavailable.",
        internal_context: "Internal setup/config context was unavailable.",
        repo_owner: "smallcloudai",
        repo_name: "refact",
      })),
    ]);

    api.dispatch(newBuddyChatAction({ chat_id: meta.chat_id }));
    api.dispatch(openBuddyChat({ chat_id: meta.chat_id, title: meta.title }));
    api.dispatch(push({ name: "chat" }));

    try {
      const prompt = buildBuddyInvestigationPrompt({
        triggerSource,
        triggerText,
        sourceChatId,
        messages,
        diagnostic,
        logs: context.logs,
        internalContext: context.internal_context,
        repoOwner: context.repo_owner,
        repoName: context.repo_name,
      });

      await submitChatMessage(pendingSubmissionStore(api.getState), {
        chatId: meta.chat_id,
        content: prompt,
        suppressAutoEnrichment: true,
        initialSettings: { mode: "buddy", include_project_info: true },
        validatedScope: {
          title: meta.title,
          buddy_meta: {
            is_buddy_chat: true,
            buddy_chat_kind: "investigation",
            workflow_id: null,
          },
        },
      });
    } catch (error) {
      api.dispatch(
        updateChatRuntimeFromSessionState({
          id: meta.chat_id,
          session_state: "error",
          error: `Buddy investigation setup failed. ${describeError(error)}`,
        }),
      );
      throw error;
    }

    return { chat_id: meta.chat_id, title: meta.title };
  },
);
