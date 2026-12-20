import type { PythonApprovalDecisionKind } from "./types";
import { v4 as uuidv4 } from "uuid";
import {
  buildApiUrl,
  getEngineEndpointIdentity,
  type EngineApiConfig,
} from "./apiUrl";
import type {
  ChatAttachment,
  PendingQuestionAnswer,
  QuestionResponse,
  WorkProgress,
} from "./types";
import type { PushMode } from "./chatSubscription";

export type EngineApiConnection = EngineApiConfig;
export type PortOrConnection = number | EngineApiConnection;

export function normalizeConnection(input: PortOrConnection): EngineApiConfig {
  if (typeof input === "number") {
    return { host: "ide", lspPort: input };
  }
  return input;
}

export type MessageContent =
  | string
  | (
      | { type: "text"; text: string }
      | { type: "image_url"; image_url: { url: string } }
    )[];

export type GoalBudgetCommand = {
  max_turns?: number;
  max_minutes?: number;
  max_tokens?: number;
  cooldown_ms?: number;
  no_progress_token_threshold?: number;
  no_progress_turns?: number;
};

export type OrdinarySettingsPatch = {
  model?: string;
  mode?: string;
  tool_use?: string;
  parallel_tool_calls?: boolean | null;
  context_tokens_cap?: number | null;
  auto_compression_cap?: number | null;
  include_project_info?: boolean;
  auto_enrichment_enabled?: boolean | null;
  auto_compact_enabled?: boolean | null;
  boost_reasoning?: boolean | null;
  reasoning_effort?: string | null;
  thinking_budget?: number | null;
  temperature?: number | null;
  frequency_penalty?: number | null;
  max_tokens?: number | null;
};

export type FreshChatReceipt = {
  status: "created";
  chat_id: string;
  settings_revision: string;
  client_request_id: string;
};

export type SettingsMutation = {
  expected_revision: string;
  mutation_id: string;
  patch: OrdinarySettingsPatch;
};

export type EffectiveGenerationSettings = {
  model: string;
  boost_reasoning: boolean;
  reasoning_effort: string | null;
  thinking_budget: number | null;
  max_tokens: number;
  temperature: number | null;
  top_p: number | null;
  frequency_penalty: number | null;
};

export type EffectiveDraftSettings = EffectiveGenerationSettings & {
  mode: string;
  include_project_info: boolean;
  context_tokens_cap: number | null;
  auto_compression_cap: number | null;
  tool_use?: string;
  parallel_tool_calls?: boolean | null;
  auto_enrichment_enabled?: boolean | null;
  /** Legacy response metadata; not sent as a setting. */
  code_mode_enabled?: boolean | null;
  auto_compact_enabled?: boolean | null;
};

export type DraftSettingsRequest = {
  mode?: string;
  model?: string;
  draft_settings_token?: string;
  patch?: OrdinarySettingsPatch;
};
export type DraftSettingsReceipt = {
  status: "resolved";
  client_request_id: string;
  draft_settings_token: string;
  settings: EffectiveDraftSettings;
};

type UserMessageFields = {
  draft_settings_token?: string;
  app_context_ids?: string[];
  content: MessageContent;
  attachments?: unknown[];
  context_files?: unknown[];
  suppress_auto_enrichment?: boolean;
  client_message_id?: string;
};

export type SettingsMutationResult = {
  mutation_id: string;
  status: "applied" | "replayed";
  result_revision: string;
  current_revision: string;
};

export type UserMessageReceipt = {
  status: "queued" | "duplicate";
  disposition?: string;
  client_request_id: string;
};

export type ChatCommandBase =
  | ({ type: "user_message" } & UserMessageFields)
  | ({ type: "resolve_draft_settings" } & DraftSettingsRequest)
  | {
      type: "python_approval_decision";
      request_id: string;
      decision: PythonApprovalDecisionKind;
    }
  | { type: "python_run_control"; tool_call_id: string; action: "stop" }
  | {
      type: "set_app_workspace";
      expected_revision: number;
      workspace: import("../../features/Apps/appWorkspace").AppWorkspace;
    }
  | {
      type: "recovery_retry";
      run_id: string;
      expected_revision: number;
      options: import("./chatSubscription").RecoveryPolicy;
      model?: string;
    }
  | { type: "recovery_retry_now"; run_id: string; expected_revision: number }
  | { type: "set_params_versioned"; mutation: SettingsMutation }
  | {
      type: "retry_from_index";
      index: number;
      content?: MessageContent;
      attachments?: ChatAttachment[];
      expected_message_id?: string;
      expected_settings_revision?: string;
    }
  | {
      type: "set_params";
      patch: Record<string, unknown>;
    }
  | {
      type: "set_goal";
      content: string;
      plan?: { content: string };
      budget?: GoalBudgetCommand;
    }
  | {
      type: "set_goal_budget";
      budget: GoalBudgetCommand;
    }
  | {
      type: "update_goal";
      note?: string;
      plan?: { content: string } | { note: string };
      progress?: { position: WorkProgress["position"]; result?: string };
    }
  | {
      type: "goal_control";
      action: GoalControlAction;
      work?: AdoptGoalWorkInput;
    }
  | ({ type: "adopt_goal_work" } & AdoptGoalWorkInput)
  | {
      type: "abort";
    }
  | {
      type: "tool_decision";
      tool_call_id: string;
      accepted: boolean;
    }
  | {
      type: "tool_decisions";
      decisions: { tool_call_id: string; accepted: boolean }[];
    }
  | {
      type: "answer_questions";
      tool_call_id: string;
      answers: PendingQuestionAnswer[];
      asked_at_ms?: number;
    }
  | {
      type: "submit_question_response";
      tool_call_id: string;
      asked_at_ms: number;
      response: QuestionResponse;
    }
  | {
      type: "ide_tool_result";
      tool_call_id: string;
      content: string;
      tool_failed: boolean;
    }
  | {
      type: "update_message";
      message_id: string;
      content: MessageContent;
      attachments?: unknown[];
      regenerate?: boolean;
    }
  | {
      type: "remove_message";
      message_id: string;
      regenerate?: boolean;
    }
  | {
      type: "regenerate";
    }
  | {
      type: "branch_from_chat";
      source_chat_id: string;
      up_to_message_id: string;
    }
  | {
      type: "update_pending_delivery";
      delivery_id: string;
      push?: PushMode;
      cancel?: boolean;
    }
  | {
      type: "browser_context_decision";
      pending_message_id: string;
      include_actions: boolean;
      include_console: boolean;
      include_network: boolean;
      include_mutations: boolean;
      include_screenshot: boolean;
      last_n_actions?: number | null;
      last_n_console?: number | null;
      last_n_network?: number | null;
    };

export type ChatCommand = ChatCommandBase & {
  client_request_id: string;
  priority?: boolean;
};

export type GoalControlAction = "pause" | "resume" | "stop";

export type AdoptGoalWorkInput = {
  work_id: string;
  custody_revision: number;
  state_revision: number;
};

type GoalWorkReceipt<T extends "adopted" | "stopped"> =
  | { status: T; custody: Record<string, unknown> }
  | { status: "committed_readback_blocked"; detail: string };

export type AdoptGoalWorkResult = GoalWorkReceipt<"adopted">;
export type StopGoalWorkResult = GoalWorkReceipt<"stopped">;
export type ResumeGoalWorkResult = {
  status: "resumed";
  attempt: number;
  interrupted_attempt: number | null;
  work_key: string;
};

const appliedChatParams = new Map<string, Record<string, unknown>>();
const chatParamsSyncTails = new Map<string, Promise<void>>();
const chatParamsSyncEpochs = new Map<string, number>();

function chatParamsKey(chatId: string, connection: PortOrConnection): string {
  return `${getEngineEndpointIdentity(
    normalizeConnection(connection),
  )}\n${chatId}`;
}

function normalizeParamsPatch(
  patch: Record<string, unknown>,
): Record<string, unknown> {
  return JSON.parse(JSON.stringify(patch)) as Record<string, unknown>;
}

function jsonValuesEqual(left: unknown, right: unknown): boolean {
  if (Object.is(left, right)) return true;
  if (Array.isArray(left) || Array.isArray(right)) {
    if (!Array.isArray(left) || !Array.isArray(right)) return false;
    return (
      left.length === right.length &&
      left.every((value, index) => jsonValuesEqual(value, right[index]))
    );
  }
  if (
    left === null ||
    right === null ||
    typeof left !== "object" ||
    typeof right !== "object"
  ) {
    return false;
  }
  const leftRecord = left as Record<string, unknown>;
  const rightRecord = right as Record<string, unknown>;
  const leftKeys = Object.keys(leftRecord).sort();
  const rightKeys = Object.keys(rightRecord).sort();
  return (
    leftKeys.length === rightKeys.length &&
    leftKeys.every(
      (key, index) =>
        key === rightKeys[index] &&
        jsonValuesEqual(leftRecord[key], rightRecord[key]),
    )
  );
}

function changedParams(
  applied: Record<string, unknown>,
  requested: Record<string, unknown>,
): Record<string, unknown> {
  return Object.fromEntries(
    Object.entries(requested).filter(
      ([key, value]) =>
        !Object.prototype.hasOwnProperty.call(applied, key) ||
        !jsonValuesEqual(applied[key], value),
    ),
  );
}

function mergeAppliedParams(
  applied: Record<string, unknown>,
  delta: Record<string, unknown>,
): Record<string, unknown> {
  const next = { ...applied, ...delta };
  if (Object.prototype.hasOwnProperty.call(delta, "worktree_id")) {
    delete next.worktree;
  } else if (delta.worktree === null) {
    delete next.worktree_id;
  }
  return next;
}

export function resetChatParamsSyncState(): void {
  appliedChatParams.clear();
  chatParamsSyncTails.clear();
  chatParamsSyncEpochs.clear();
}

export function invalidateChatParamsSyncState(
  chatId: string,
  connection: PortOrConnection,
): void {
  const key = chatParamsKey(chatId, connection);
  appliedChatParams.delete(key);
  if (chatParamsSyncTails.has(key)) {
    chatParamsSyncEpochs.set(key, (chatParamsSyncEpochs.get(key) ?? 0) + 1);
  } else {
    chatParamsSyncEpochs.delete(key);
  }
}

function commandUrl(connection: PortOrConnection, chatId: string): string {
  return buildApiUrl(
    normalizeConnection(connection),
    `/v1/chats/${encodeURIComponent(chatId)}/commands`,
  );
}

function queueItemUrl(
  connection: PortOrConnection,
  chatId: string,
  clientRequestId: string,
): string {
  return buildApiUrl(
    normalizeConnection(connection),
    `/v1/chats/${encodeURIComponent(chatId)}/queue/${encodeURIComponent(
      clientRequestId,
    )}`,
  );
}

export class ChatCommandHttpError extends Error {
  constructor(
    public readonly status: number,
    message: string,
    /** The response body as sent by the engine. */
    public readonly body = "",
  ) {
    super(message);
  }
}

export class ChatSettingsConflictError extends ChatCommandHttpError {
  constructor(body: string) {
    super(
      409,
      "Chat settings changed. Review the current settings before editing again.",
      body,
    );
    this.name = "ChatSettingsConflictError";
  }
}

function isSettingsConflict(body: string): boolean {
  try {
    const payload: unknown = JSON.parse(body);
    return (
      !!payload &&
      typeof payload === "object" &&
      (("status" in payload && payload.status === "settings_conflict") ||
        ("code" in payload && payload.code === "settings_conflict"))
    );
  } catch {
    return false;
  }
}

async function postChatCommand(
  chatId: string,
  connection: PortOrConnection,
  apiKey: string | undefined,
  command:
    | ChatCommandBase
    | { type: "open_chat"; seed?: OrdinarySettingsPatch }
    | { type: "open_chat"; resume_worker: string },
  priority?: boolean,
  clientRequestId = uuidv4(),
  signal?: AbortSignal,
): Promise<Response> {
  return postChatCommandBody(
    chatId,
    connection,
    apiKey,
    JSON.stringify({
      ...command,
      client_request_id: clientRequestId,
      priority,
    }),
    signal,
  );
}

async function postChatCommandBody(
  chatId: string,
  connection: PortOrConnection,
  apiKey: string | undefined,
  body: string,
  signal?: AbortSignal,
): Promise<Response> {
  const headers: Record<string, string> = {
    "Content-Type": "application/json",
  };

  if (apiKey) {
    headers.Authorization = `Bearer ${apiKey}`;
  }

  const response = await fetch(commandUrl(connection, chatId), {
    method: "POST",
    headers,
    body,
    ...(signal ? { signal } : {}),
  });

  if (!response.ok) {
    const text = await response.text();
    if (response.status === 409 && isSettingsConflict(text)) {
      throw new ChatSettingsConflictError(text);
    }
    throw new ChatCommandHttpError(
      response.status,
      `Failed to send command: ${response.status} ${response.statusText} - ${text}`,
      text,
    );
  }
  return response;
}

async function sendRawChatCommand(
  chatId: string,
  connection: PortOrConnection,
  apiKey: string | undefined,
  command: ChatCommandBase,
  priority?: boolean,
  clientRequestId = uuidv4(),
  signal?: AbortSignal,
): Promise<string> {
  await postChatCommand(
    chatId,
    connection,
    apiKey,
    command,
    priority,
    clientRequestId,
    signal,
  );
  return clientRequestId;
}

export async function createFreshChat(
  connection: PortOrConnection,
  apiKey: string | undefined,
  clientRequestId: string,
  input: { seed?: OrdinarySettingsPatch; title?: string },
  entry: "chat" | "review" | { setup: string } = "chat",
  signal?: AbortSignal,
): Promise<FreshChatReceipt> {
  const response = await fetch(
    buildApiUrl(
      normalizeConnection(connection),
      typeof entry === "object"
        ? `/v1/setup-chats/${encodeURIComponent(entry.setup)}`
        : entry === "review"
          ? "/v1/review-chats"
          : "/v1/chats",
    ),
    {
      method: "POST",
      headers: {
        "Content-Type": "application/json",
        ...(apiKey ? { Authorization: `Bearer ${apiKey}` } : {}),
      },
      body: JSON.stringify({ client_request_id: clientRequestId, ...input }),
      ...(signal ? { signal } : {}),
    },
  );
  if (!response.ok) {
    const body = await response.text();
    throw new ChatCommandHttpError(
      response.status,
      `Could not create chat: ${response.status} ${response.statusText}`,
      body,
    );
  }
  const receipt: unknown = await response.json();
  if (
    typeof receipt !== "object" ||
    !receipt ||
    !("status" in receipt) ||
    receipt.status !== "created" ||
    !("chat_id" in receipt) ||
    typeof receipt.chat_id !== "string" ||
    !/^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/.test(receipt.chat_id) ||
    !("settings_revision" in receipt) ||
    !isSettingsRevision(receipt.settings_revision) ||
    !("client_request_id" in receipt) ||
    receipt.client_request_id !== clientRequestId
  )
    throw new Error("The engine did not confirm the new chat identity.");
  return {
    status: "created",
    chat_id: receipt.chat_id,
    settings_revision: receipt.settings_revision,
    client_request_id: clientRequestId,
  };
}

export function isSettingsRevision(value: unknown): value is string {
  return typeof value === "string" && value.trim().length > 0;
}

export function revisionPrecedes(observed: string, revision: string): boolean {
  const token = /^[0-9a-f]{32}\.[0-9a-f]{16}$/;
  return (
    token.test(observed) &&
    token.test(revision) &&
    observed.slice(0, 32) === revision.slice(0, 32) &&
    observed < revision
  );
}

function isSettingsMutationResult(
  value: unknown,
  id: string,
): value is SettingsMutationResult {
  return (
    !!value &&
    typeof value === "object" &&
    "mutation_id" in value &&
    value.mutation_id === id &&
    "status" in value &&
    (value.status === "applied" || value.status === "replayed") &&
    "result_revision" in value &&
    isSettingsRevision(value.result_revision) &&
    "current_revision" in value &&
    isSettingsRevision(value.current_revision)
  );
}

async function readCommandReceipt(
  response: Response,
): Promise<Record<string, unknown>> {
  try {
    const payload: unknown = await response.json();
    if (payload && typeof payload === "object" && !Array.isArray(payload)) {
      return payload as Record<string, unknown>;
    }
  } catch {
    // A successful HTTP status is not a confirmed outcome without its receipt.
  }
  throw new Error("The engine did not confirm the command outcome.");
}

export async function openChatSession(
  chatId: string,
  connection: PortOrConnection,
  apiKey?: string,
  seed?: OrdinarySettingsPatch,
  signal?: AbortSignal,
): Promise<{
  status: "created" | "existing";
  revision: string;
}> {
  const id = uuidv4();
  const response = await postChatCommand(
    chatId,
    connection,
    apiKey,
    { type: "open_chat", seed },
    undefined,
    id,
    signal,
  );
  return readOpenReceipt(response, id);
}

export async function resumeChatSession(
  chatId: string,
  connection: PortOrConnection,
  apiKey: string | undefined,
  worker: string,
  signal: AbortSignal,
) {
  const id = uuidv4();
  const response = await postChatCommand(
    chatId,
    connection,
    apiKey,
    { type: "open_chat", resume_worker: worker },
    undefined,
    id,
    signal,
  );
  const opened = await readOpenReceipt(response, id);
  if (opened.status !== "existing")
    throw new Error("The engine did not confirm an existing chat.");
}

async function readOpenReceipt(response: Response, id: string) {
  const payload = await readCommandReceipt(response);
  if (
    response.status !== 200 ||
    payload.client_request_id !== id ||
    (payload.status !== "created" && payload.status !== "existing") ||
    !isSettingsRevision(payload.settings_revision) ||
    typeof payload.incarnation !== "string" ||
    !/^[0-9a-f]{32}$/.test(payload.incarnation) ||
    !payload.settings_revision.startsWith(`${payload.incarnation}.`)
  )
    throw new Error("The engine did not confirm the open chat revision.");
  return {
    status: payload.status,
    revision: payload.settings_revision,
  } as const;
}

export async function updateVersionedChatSettings(
  chatId: string,
  mutation: SettingsMutation,
  connection: PortOrConnection,
  apiKey?: string,
): Promise<SettingsMutationResult> {
  const response = await postChatCommand(chatId, connection, apiKey, {
    type: "set_params_versioned",
    mutation,
  });
  const payload = await readCommandReceipt(response);
  if (
    !isSettingsMutationResult(payload.settings, mutation.mutation_id) ||
    payload.status !== payload.settings.status
  ) {
    throw new Error(
      "The engine did not confirm the settings mutation outcome.",
    );
  }
  return payload.settings;
}

export async function resolveDraftSettings(
  chatId: string,
  connection: PortOrConnection,
  apiKey: string | undefined,
  requestId: string,
  input: DraftSettingsRequest,
): Promise<DraftSettingsReceipt> {
  const response = await postChatCommand(
    chatId,
    connection,
    apiKey,
    { type: "resolve_draft_settings", ...input },
    undefined,
    requestId,
  );
  const receipt = await readCommandReceipt(response);
  const settings = receipt.settings;
  if (
    !("status" in receipt) ||
    receipt.status !== "resolved" ||
    !("client_request_id" in receipt) ||
    receipt.client_request_id !== requestId ||
    !("draft_settings_token" in receipt) ||
    typeof receipt.draft_settings_token !== "string" ||
    !receipt.draft_settings_token.trim() ||
    !settings ||
    typeof settings !== "object" ||
    !("model" in settings) ||
    typeof settings.model !== "string" ||
    !settings.model.trim() ||
    !("mode" in settings) ||
    typeof settings.mode !== "string" ||
    !settings.mode.trim() ||
    !("boost_reasoning" in settings) ||
    typeof settings.boost_reasoning !== "boolean" ||
    !("max_tokens" in settings) ||
    typeof settings.max_tokens !== "number" ||
    settings.max_tokens <= 0 ||
    !("include_project_info" in settings) ||
    typeof settings.include_project_info !== "boolean"
  )
    throw new Error("The engine did not confirm the draft settings.");
  return receipt as DraftSettingsReceipt;
}

type UserMessageOptions = {
  apiKey?: string;
  priority?: boolean;
  contextFiles?: unknown[];
  suppressAutoEnrichment?: boolean;
  appContextIds?: string[];
  clientMessageId: string;
  requestId: string;
  attachments?: unknown[];
  draftSettingsToken?: string;
  signal?: AbortSignal;
};

export type UserMessageRequest = Readonly<{ requestId: string; body: string }>;

export function captureUserMessageRequest(
  content: MessageContent,
  options: UserMessageOptions,
): UserMessageRequest {
  return {
    requestId: options.requestId,
    body: JSON.stringify({
      type: "user_message",
      ...userMessageFields(
        content,
        options.contextFiles,
        options.suppressAutoEnrichment,
        options.appContextIds,
        options.clientMessageId,
      ),
      ...(options.draftSettingsToken
        ? { draft_settings_token: options.draftSettingsToken }
        : {}),
      ...(options.attachments?.length
        ? { attachments: options.attachments }
        : {}),
      client_request_id: options.requestId,
      priority: options.priority ?? false,
    }),
  };
}

export function sendUserMessage(
  chatId: string,
  content: MessageContent,
  connection: PortOrConnection,
  options: UserMessageOptions,
): Promise<UserMessageReceipt> {
  return sendCapturedUserMessage(
    chatId,
    connection,
    options.apiKey,
    captureUserMessageRequest(content, options),
    options.signal,
  );
}

export async function sendCapturedUserMessage(
  chatId: string,
  connection: PortOrConnection,
  apiKey: string | undefined,
  request: UserMessageRequest,
  signal?: AbortSignal,
): Promise<UserMessageReceipt> {
  const response = await postChatCommandBody(
    chatId,
    connection,
    apiKey,
    request.body,
    signal,
  );
  const payload = await readCommandReceipt(response);
  if (
    payload.client_request_id !== request.requestId ||
    (payload.status !== "queued" && payload.status !== "duplicate") ||
    (payload.status === "queued"
      ? response.status !== 202
      : response.status !== 200) ||
    (payload.disposition !== undefined &&
      typeof payload.disposition !== "string")
  ) {
    throw new Error("The engine did not confirm that the message was queued.");
  }
  return {
    status: payload.status,
    client_request_id: request.requestId,
    disposition: payload.disposition,
  };
}

export async function applyValidatedChatSettings(
  chatId: string,
  patch: Record<string, unknown>,
  connection: PortOrConnection,
  apiKey?: string,
): Promise<string | undefined> {
  const response = await postChatCommand(chatId, connection, apiKey, {
    type: "set_params",
    patch,
  });
  const payload = await readCommandReceipt(response);
  return payload.status === "applied" &&
    isSettingsRevision(payload.settings_revision)
    ? payload.settings_revision
    : undefined;
}

async function sendChangedChatParams(
  chatId: string,
  connection: PortOrConnection,
  apiKey: string | undefined,
  patch: Record<string, unknown>,
  priority?: boolean,
): Promise<void> {
  const normalizedPatch = normalizeParamsPatch(patch);
  if (Object.keys(normalizedPatch).length === 0) return;

  const key = chatParamsKey(chatId, connection);
  const previousTail = chatParamsSyncTails.get(key) ?? Promise.resolve();
  const currentSync = previousTail
    .catch(() => undefined)
    .then(async () => {
      const epoch = chatParamsSyncEpochs.get(key) ?? 0;
      const applied = appliedChatParams.get(key) ?? {};
      const delta = changedParams(applied, normalizedPatch);
      if (Object.keys(delta).length === 0) return;

      await sendRawChatCommand(
        chatId,
        connection,
        apiKey,
        { type: "set_params", patch: delta },
        priority,
      );
      if ((chatParamsSyncEpochs.get(key) ?? 0) === epoch) {
        appliedChatParams.set(key, mergeAppliedParams(applied, delta));
      }
    });
  chatParamsSyncTails.set(key, currentSync);

  try {
    await currentSync;
  } finally {
    if (chatParamsSyncTails.get(key) === currentSync) {
      chatParamsSyncTails.delete(key);
      if (!appliedChatParams.has(key)) {
        chatParamsSyncEpochs.delete(key);
      }
    }
  }
}

export async function sendChatCommand(
  chatId: string,
  connection: PortOrConnection,
  apiKey: string | undefined,
  command: ChatCommandBase,
  priority?: boolean,
  clientRequestId?: string,
  signal?: AbortSignal,
): Promise<string | undefined> {
  if (
    clientRequestId !== undefined &&
    (!clientRequestId.trim() || clientRequestId.length > 256)
  ) {
    throw new Error("Client request ID must contain 1–256 characters");
  }
  if (command.type === "set_params" && clientRequestId === undefined) {
    await sendChangedChatParams(
      chatId,
      connection,
      apiKey,
      command.patch,
      priority,
    );
    return;
  }
  return sendRawChatCommand(
    chatId,
    connection,
    apiKey,
    command,
    priority,
    clientRequestId,
    signal,
  );
}

function userMessageFields(
  content: MessageContent,
  contextFiles?: unknown[],
  suppressAutoEnrichment?: boolean,
  appContextIds?: string[],
  clientMessageId?: string,
): UserMessageFields {
  const fields: UserMessageFields = { content };
  if (appContextIds?.length) fields.app_context_ids = appContextIds;
  if (contextFiles?.length) fields.context_files = contextFiles;
  if (suppressAutoEnrichment) fields.suppress_auto_enrichment = true;
  if (clientMessageId !== undefined) fields.client_message_id = clientMessageId;
  return fields;
}

export async function regenerate(
  chatId: string,
  connection: PortOrConnection,
  apiKey?: string,
): Promise<void> {
  await sendChatCommand(chatId, connection, apiKey, {
    type: "regenerate",
  } as ChatCommandBase);
}

export async function updateChatParams(
  chatId: string,
  params: Record<string, unknown>,
  connection: PortOrConnection,
  apiKey?: string,
): Promise<void> {
  await sendChatCommand(chatId, connection, apiKey, {
    type: "set_params",
    patch: params,
  } as ChatCommandBase);
}

export async function setGoal(
  chatId: string,
  content: string,
  connection: PortOrConnection,
  apiKey?: string,
  _budget?: GoalBudgetCommand,
  plan?: { content: string },
): Promise<void> {
  const command: ChatCommandBase = {
    type: "set_goal",
    content,
    ...(plan === undefined ? {} : { plan }),
  };
  await sendChatCommand(chatId, connection, apiKey, command);
}

export async function updateGoal(
  chatId: string,
  note: string | undefined,
  connection: PortOrConnection,
  apiKey?: string,
  plan?: { content: string } | { note: string },
): Promise<void> {
  await sendChatCommand(chatId, connection, apiKey, {
    type: "update_goal",
    ...(note === undefined ? {} : { note }),
    ...(plan === undefined ? {} : { plan }),
  });
}

export function goalControl(
  chatId: string,
  action: GoalControlAction,
  connection: PortOrConnection,
  apiKey?: string,
): Promise<undefined>;
export function goalControl(
  chatId: string,
  action: "stop",
  connection: PortOrConnection,
  apiKey: string | undefined,
  work: AdoptGoalWorkInput,
): Promise<StopGoalWorkResult>;
export async function goalControl(
  chatId: string,
  action: GoalControlAction,
  connection: PortOrConnection,
  apiKey?: string,
  work?: AdoptGoalWorkInput,
): Promise<StopGoalWorkResult | undefined> {
  if (work) {
    const response = await postChatCommand(chatId, connection, apiKey, {
      type: "goal_control",
      action,
      work,
    });
    return readGoalWorkReceipt(response, chatId, "stopped", "goal stop");
  }
  await sendChatCommand(chatId, connection, apiKey, {
    type: "goal_control",
    action,
  });
  return undefined;
}

/** Resumes adopted work in its receiver at the pinned custody and state revisions. */
export async function resumeGoalWork(
  chatId: string,
  work: AdoptGoalWorkInput,
  connection: PortOrConnection,
  apiKey?: string,
): Promise<ResumeGoalWorkResult> {
  const response = await postChatCommand(chatId, connection, apiKey, {
    type: "goal_control",
    action: "resume",
    work,
  });
  const receipt = await readCommandReceipt(response);
  if (
    receipt.status === "resumed" &&
    typeof receipt.attempt === "number" &&
    typeof receipt.work_key === "string"
  ) {
    return {
      status: "resumed",
      attempt: receipt.attempt,
      interrupted_attempt:
        typeof receipt.interrupted_attempt === "number"
          ? receipt.interrupted_attempt
          : null,
      work_key: receipt.work_key,
    };
  }
  throw new Error("The engine did not confirm the goal resume outcome.");
}

export async function adoptGoalWork(
  chatId: string,
  input: AdoptGoalWorkInput,
  connection: PortOrConnection,
  apiKey?: string,
): Promise<AdoptGoalWorkResult> {
  const response = await postChatCommand(chatId, connection, apiKey, {
    type: "adopt_goal_work",
    ...input,
  });
  return readGoalWorkReceipt(response, chatId, "adopted", "goal adoption");
}

async function readGoalWorkReceipt<T extends "adopted" | "stopped">(
  response: Response,
  chatId: string,
  status: T,
  operation: string,
): Promise<GoalWorkReceipt<T>> {
  const receipt = await readCommandReceipt(response);
  if (
    receipt.status === "committed_readback_blocked" &&
    typeof receipt.detail === "string"
  ) {
    return { status: receipt.status, detail: receipt.detail };
  }
  const custody = receipt.custody;
  if (
    receipt.status === status &&
    custody &&
    typeof custody === "object" &&
    !Array.isArray(custody) &&
    "controller_chat_id" in custody &&
    custody.controller_chat_id === chatId
  ) {
    return {
      status,
      custody: custody as Record<string, unknown>,
    };
  }
  throw new Error(`The engine did not confirm the ${operation} outcome.`);
}

export async function abortGeneration(
  chatId: string,
  connection: PortOrConnection,
  apiKey?: string,
): Promise<void> {
  await sendChatCommand(chatId, connection, apiKey, {
    type: "abort",
  } as ChatCommandBase);
}

export async function respondToToolConfirmation(
  chatId: string,
  toolCallId: string,
  accepted: boolean,
  connection: PortOrConnection,
  apiKey?: string,
): Promise<void> {
  await sendChatCommand(chatId, connection, apiKey, {
    type: "tool_decision",
    tool_call_id: toolCallId,
    accepted,
  } as ChatCommandBase);
}

export async function respondToToolConfirmations(
  chatId: string,
  decisions: { tool_call_id: string; accepted: boolean }[],
  connection: PortOrConnection,
  apiKey?: string,
): Promise<void> {
  await sendChatCommand(chatId, connection, apiKey, {
    type: "tool_decisions",
    decisions,
  } as ChatCommandBase);
}

export async function answerQuestions(
  chatId: string,
  toolCallId: string,
  answers: PendingQuestionAnswer[],
  connection: PortOrConnection,
  apiKey?: string,
  askedAtMs?: number,
): Promise<string> {
  const clientRequestId = await sendChatCommand(
    chatId,
    connection,
    apiKey,
    {
      type: "answer_questions",
      tool_call_id: toolCallId,
      answers,
      ...(askedAtMs === undefined ? {} : { asked_at_ms: askedAtMs }),
    },
    true,
  );
  if (!clientRequestId) {
    throw new Error("Answer command was not sent");
  }
  return clientRequestId;
}

export async function submitQuestionResponse(
  chatId: string,
  toolCallId: string,
  askedAtMs: number,
  response: QuestionResponse,
  clientRequestId: string,
  connection: PortOrConnection,
  apiKey?: string,
  signal?: AbortSignal,
): Promise<void> {
  await sendRawChatCommand(
    chatId,
    connection,
    apiKey,
    {
      type: "submit_question_response",
      tool_call_id: toolCallId,
      asked_at_ms: askedAtMs,
      response,
    },
    true,
    clientRequestId,
    signal,
  );
}

export async function updateMessage(
  chatId: string,
  messageId: string,
  content: MessageContent,
  connection: PortOrConnection,
  apiKey?: string,
  regenerate?: boolean,
): Promise<void> {
  await sendChatCommand(chatId, connection, apiKey, {
    type: "update_message",
    message_id: messageId,
    content,
    regenerate,
  } as ChatCommandBase);
}

export async function removeMessage(
  chatId: string,
  messageId: string,
  connection: PortOrConnection,
  apiKey?: string,
  regenerate?: boolean,
): Promise<void> {
  await sendChatCommand(chatId, connection, apiKey, {
    type: "remove_message",
    message_id: messageId,
    regenerate,
  } as ChatCommandBase);
}

export async function branchFromChat(
  targetChatId: string,
  sourceChatId: string,
  upToMessageId: string,
  connection: PortOrConnection,
  apiKey?: string,
): Promise<void> {
  await sendChatCommand(targetChatId, connection, apiKey, {
    type: "branch_from_chat",
    source_chat_id: sourceChatId,
    up_to_message_id: upToMessageId,
  } as ChatCommandBase);
}

export async function sendBrowserContextDecision(
  chatId: string,
  connection: PortOrConnection,
  decision: {
    pending_message_id: string;
    include_actions: boolean;
    include_console: boolean;
    include_network: boolean;
    include_mutations: boolean;
    include_screenshot: boolean;
    last_n_actions?: number | null;
    last_n_console?: number | null;
    last_n_network?: number | null;
  },
  apiKey?: string,
): Promise<void> {
  await sendChatCommand(chatId, connection, apiKey, {
    type: "browser_context_decision",
    ...decision,
  });
}

/**
 * Change or cancel a pending delivery (queued item) that is not a legacy user
 * message. Delivered items are immutable, so the engine rejects unknown ids.
 */
export async function updatePendingDelivery(
  chatId: string,
  deliveryId: string,
  update: { push?: PushMode; cancel?: boolean },
  connection: PortOrConnection,
  apiKey?: string,
): Promise<void> {
  await sendChatCommand(chatId, connection, apiKey, {
    type: "update_pending_delivery",
    delivery_id: deliveryId,
    ...(update.push === undefined ? {} : { push: update.push }),
    ...(update.cancel === undefined ? {} : { cancel: update.cancel }),
  });
}

export async function cancelQueuedItem(
  chatId: string,
  clientRequestId: string,
  connection: PortOrConnection,
  apiKey?: string,
): Promise<boolean> {
  const headers: Record<string, string> = {};
  if (apiKey) {
    headers.Authorization = `Bearer ${apiKey}`;
  }
  const response = await fetch(
    queueItemUrl(connection, chatId, clientRequestId),
    {
      method: "DELETE",
      headers,
    },
  );
  return response.ok;
}

export async function updateQueuedItemPriority(
  chatId: string,
  clientRequestId: string,
  priority: boolean,
  connection: PortOrConnection,
  apiKey?: string,
): Promise<boolean> {
  const headers: Record<string, string> = {
    "Content-Type": "application/json",
  };
  if (apiKey) {
    headers.Authorization = `Bearer ${apiKey}`;
  }
  const response = await fetch(
    queueItemUrl(connection, chatId, clientRequestId),
    {
      method: "PATCH",
      headers,
      body: JSON.stringify({ priority }),
    },
  );
  return response.ok;
}

export async function sendPythonApprovalDecision(
  chatId: string,
  requestId: string,
  decision: PythonApprovalDecisionKind,
  connection: PortOrConnection,
  apiKey?: string,
): Promise<void> {
  await sendChatCommand(chatId, connection, apiKey, {
    type: "python_approval_decision",
    request_id: requestId,
    decision,
  });
}

export async function sendPythonRunControl(
  chatId: string,
  toolCallId: string,
  action: "stop",
  connection: PortOrConnection,
  apiKey?: string,
): Promise<void> {
  await sendChatCommand(chatId, connection, apiKey, {
    type: "python_run_control",
    tool_call_id: toolCallId,
    action,
  });
}
