import { createAction } from "@reduxjs/toolkit";
import { v4 as uuidv4 } from "uuid";
import type { AppDispatch, RootState } from "../../../app/store";
import { hasUsableEngineEndpoint } from "../../../services/refact/apiUrl";
import {
  ChatCommandHttpError,
  resolveDraftSettings,
  type DraftSettingsReceipt,
  type OrdinarySettingsPatch,
  type UserMessageRequest,
} from "../../../services/refact/chatCommands";
import { sameSettingsConnection } from "./versionedSettings";

export type DraftSettingsState = {
  initialMode?: string;
  receipt?: DraftSettingsReceipt;
  needsReview?: boolean;
  unknown?: boolean;
  retry?: DraftSendRetry;
  maxTokensOverridden?: boolean;
  active?: string;
  queued?: OrdinarySettingsPatch;
  error?: { code?: string; detail: string };
  denied?: boolean;
  sending?: boolean;
  admitted?: boolean;
};

export type DraftSendRetry = {
  request: UserMessageRequest;
  clientMessageId: string;
  text: string;
  imageCount: number;
};

export function canRetryDraftSend(state: RootState, chatId: string) {
  const draft = state.chat.threads[chatId]?.draft_settings;
  return Boolean(
    draft?.unknown &&
      draft.retry &&
      !draft.sending &&
      !draft.denied &&
      draftConnectionUsable(state),
  );
}

type DraftStore = { getState: () => RootState; dispatch: AppDispatch };

export const replaceDraftSettings = createAction<{
  chatId: string;
  draft: DraftSettingsState;
}>("chatThread/replaceDraftSettings");

export const clearDraftSettingsAuthority = createAction<{
  keepReceipt: boolean;
}>("chatThread/clearDraftSettingsAuthority");

export function draftSettingsError(error: unknown) {
  if (error instanceof ChatCommandHttpError) {
    try {
      const body: unknown = JSON.parse(error.body);
      if (
        body &&
        typeof body === "object" &&
        "code" in body &&
        "error" in body &&
        typeof body.code === "string" &&
        typeof body.error === "string"
      ) {
        return { code: body.code, detail: body.error };
      }
    } catch {
      /* An HTTP error may not have a JSON body. */
    }
  }
  return {
    detail:
      error instanceof Error
        ? error.message
        : "Could not confirm draft settings.",
  };
}

export function loseDraftSettingsAuthority(
  draft: DraftSettingsState,
  denied?: boolean,
  keepReceipt = false,
): DraftSettingsState {
  return {
    initialMode: draft.initialMode,
    ...(keepReceipt
      ? {
          receipt: draft.receipt,
          maxTokensOverridden: draft.maxTokensOverridden,
        }
      : {}),
    unknown: Boolean(draft.unknown) || Boolean(draft.sending),
    retry: keepReceipt && !denied ? draft.retry : undefined,
    needsReview: true,
    denied,
    error: {
      detail: denied
        ? "The engine denied access to this draft. Open a new chat to continue."
        : "The engine connection changed. Refresh and review your draft settings before sending.",
    },
  };
}

export function draftConnectionUsable(state: RootState) {
  return (
    hasUsableEngineEndpoint(state.config) &&
    state.connection.browserOnline &&
    state.connection.backendStatus !== "offline" &&
    state.eventBus.status !== "reconnecting" &&
    state.eventBus.status !== "failed"
  );
}

function put(store: DraftStore, chatId: string, draft: DraftSettingsState) {
  store.dispatch(replaceDraftSettings({ chatId, draft }));
}

export function requestDraftSettings(
  store: DraftStore,
  chatId: string,
  patch?: OrdinarySettingsPatch,
  refresh = false,
) {
  const state = store.getState();
  const draft = state.chat.threads[chatId]?.draft_settings;
  if (
    !draft ||
    Boolean(draft.denied) ||
    Boolean(draft.sending) ||
    Boolean(draft.unknown) ||
    Boolean(draft.admitted) ||
    !draftConnectionUsable(state)
  )
    return;
  if (draft.needsReview && !refresh) return;
  if (draft.active) {
    if (patch)
      put(store, chatId, { ...draft, queued: { ...draft.queued, ...patch } });
    return;
  }
  if (!patch && !refresh && (Boolean(draft.receipt) || Boolean(draft.error)))
    return;
  const id = uuidv4();
  const receipt = draft.receipt;
  const active = {
    ...draft,
    active: id,
    queued: undefined,
    error: undefined,
    needsReview: undefined,
  };
  put(store, chatId, active);
  const current = () => {
    const now = store.getState();
    const next = now.chat.threads[chatId]?.draft_settings;
    return sameSettingsConnection(state, now) && next?.active === id
      ? next
      : undefined;
  };
  void resolveDraftSettings(
    chatId,
    state.config,
    state.config.apiKey ?? undefined,
    id,
    {
      ...(receipt
        ? { draft_settings_token: receipt.draft_settings_token }
        : { mode: patch?.mode ?? draft.initialMode, model: patch?.model }),
      ...(patch ? { patch } : {}),
    },
  ).then(
    (resolved) => {
      const next = current();
      if (!next) return;
      const switchedModel = receipt?.settings.model !== resolved.settings.model;
      put(store, chatId, {
        ...next,
        active: undefined,
        queued: undefined,
        receipt: resolved,
        maxTokensOverridden:
          patch && "max_tokens" in patch
            ? patch.max_tokens != null
            : !switchedModel && next.maxTokensOverridden,
      });
      if (next.queued) requestDraftSettings(store, chatId, next.queued);
    },
    (cause: unknown) => {
      const next = current();
      if (!next) return;
      const error = draftSettingsError(cause);
      const denied =
        cause instanceof ChatCommandHttpError &&
        [401, 403].includes(cause.status) &&
        error.code !== "settings_field_not_allowed";
      if (denied) {
        put(store, chatId, loseDraftSettingsAuthority(next, true));
        return;
      }
      put(store, chatId, {
        initialMode: next.initialMode,
        receipt:
          error.code === "draft_settings_stale" ? undefined : next.receipt,
        maxTokensOverridden:
          error.code === "draft_settings_stale"
            ? undefined
            : next.maxTokensOverridden,
        needsReview: error.code === "draft_settings_stale",
        error,
      });
      if (next.queued && error.code !== "draft_settings_stale") {
        requestDraftSettings(store, chatId, next.queued);
      }
    },
  );
}

export function finishDraftSend(
  store: DraftStore,
  chatId: string,
  token: string,
  outcome:
    | { accepted: true }
    | {
        accepted: false;
        cause: unknown;
        unknown?: boolean;
        terminal?: boolean;
      },
) {
  const draft = store.getState().chat.threads[chatId]?.draft_settings;
  if (!draft?.sending || draft.receipt?.draft_settings_token !== token) return;
  if (outcome.accepted) {
    put(store, chatId, {
      ...draft,
      sending: false,
      admitted: true,
      unknown: undefined,
      retry: undefined,
      error: undefined,
    });
    return;
  }
  const error = draftSettingsError(outcome.cause);
  const denied =
    outcome.cause instanceof ChatCommandHttpError &&
    [401, 403].includes(outcome.cause.status);
  if (denied) {
    put(store, chatId, loseDraftSettingsAuthority(draft, true));
    return;
  }
  put(store, chatId, {
    ...draft,
    sending: false,
    error,
    unknown: outcome.unknown,
    retry: outcome.unknown && !outcome.terminal ? draft.retry : undefined,
    needsReview: error.code === "draft_settings_stale",
    receipt:
      error.code === "draft_settings_stale" && !outcome.unknown
        ? undefined
        : draft.receipt,
  });
}
