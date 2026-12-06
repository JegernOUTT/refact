import { createAction } from "@reduxjs/toolkit";
import type { AppDispatch, RootState } from "../../../app/store";
import { hasUsableEngineEndpoint } from "../../../services/refact/apiUrl";
import { selectEngineNetworkAvailable } from "../../Connection/connectionSlice";
import {
  ChatCommandHttpError,
  type OrdinarySettingsPatch,
} from "../../../services/refact/chatCommands";

export const isLocalDraftChatId = (id: string) => id.startsWith("draft:");

export type DraftSettingsState = {
  seed: OrdinarySettingsPatch;
  creating?: string;
  unknown?: boolean;
  error?: { code?: string; detail: string };
};

type DraftStore = { getState: () => RootState; dispatch: AppDispatch };

export const replaceDraftSettings = createAction<{
  chatId: string;
  draft: DraftSettingsState;
}>("chatThread/replaceDraftSettings");

export const invalidateDraftCreation = createAction(
  "chatThread/invalidateDraftCreation",
);

export const adoptFreshChat = createAction<{
  draftId: string;
  chatId: string;
  creationId: string;
  revision: string;
}>("chatThread/adoptFreshChat");

export const finishFreshChatSend = createAction<{ chatId: string }>(
  "chatThread/finishFreshChatSend",
);

export const setFreshSendUnknown = createAction<{
  chatId: string;
  unknown: boolean;
  retrying?: boolean;
}>("chatThread/setFreshSendUnknown");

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

export function draftConnectionUsable(state: RootState) {
  return (
    hasUsableEngineEndpoint(state.config) &&
    selectEngineNetworkAvailable(state) &&
    state.connection.backendStatus !== "offline" &&
    state.eventBus.status !== "reconnecting" &&
    state.eventBus.status !== "failed"
  );
}

export function stageDraftSettings(
  store: DraftStore,
  chatId: string,
  patch: OrdinarySettingsPatch,
) {
  const draft = store.getState().chat.threads[chatId]?.draft_settings;
  if (!draft || Boolean(draft.creating) || draft.unknown) return;
  store.dispatch(
    replaceDraftSettings({
      chatId,
      draft: { seed: { ...draft.seed, ...patch } },
    }),
  );
}
