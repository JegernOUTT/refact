import type { BaseQueryApi } from "@reduxjs/toolkit/query";
import {
  browserShellApi,
  browserShellBaseQuery,
  browserShellError,
  isShellStalePrompt,
  isShellStaleRuntime,
  isShellTabGone,
} from "../browserShellApi";

export type ShellOk = { ok: true };

export type DialogRespondRequest = {
  runtime_id: string;
  tab_id: string;
  dialog_id: string;
  accept: boolean;
  prompt_text?: string;
  suppress_further?: boolean;
};

export type AuthRespondRequest = {
  runtime_id: string;
  tab_id: string;
  auth_id: string;
  action: "provide" | "cancel";
  username?: string;
  password?: string;
};

export type ChooserCancelRequest = {
  runtime_id: string;
  tab_id: string;
  chooser_id: string;
};

export const promptsApi = browserShellApi.injectEndpoints({
  endpoints: (build) => ({
    cancelChooser: build.mutation<ShellOk, ChooserCancelRequest>({
      query: (body) => ({ path: "chooser/cancel", body }),
    }),
  }),
});

// Nothing is left to answer: the event channel removes the prompt, so callers stay quiet.
export function isPromptGone(error: unknown): boolean {
  return (
    isShellStalePrompt(error) ||
    isShellStaleRuntime(error) ||
    isShellTabGone(error) ||
    browserShellError(error).code === "not_found"
  );
}

export type ShellRequestStore = Pick<BaseQueryApi, "dispatch" | "getState">;

export type ShellRequestOutcome<T> =
  | { ok: true; data: T }
  | { ok: false; error: unknown };

export type ShellRequest<T> = {
  outcome: Promise<ShellRequestOutcome<T>>;
  abort: () => void;
};

// Not an RTK Query endpoint: its dispatched actions carry the request in `meta.arg`, where Redux DevTools and middleware can keep what a user typed or picked.
export function sendShellRequest<T>(
  store: ShellRequestStore,
  path: string,
  body: unknown,
): ShellRequest<T> {
  const controller = new AbortController();
  const outcome = (async (): Promise<ShellRequestOutcome<T>> => {
    try {
      const result = await browserShellBaseQuery(
        { path, body },
        {
          signal: controller.signal,
          abort: () => controller.abort(),
          dispatch: store.dispatch,
          getState: store.getState,
          extra: undefined,
          endpoint: path,
          type: "mutation",
        },
        {},
      );
      return result.error === undefined
        ? { ok: true, data: result.data as T }
        : { ok: false, error: result.error };
    } catch (error) {
      return { ok: false, error };
    }
  })();
  return { outcome, abort: () => controller.abort() };
}

export const sendDialogResponse = (
  store: ShellRequestStore,
  request: DialogRespondRequest,
) => sendShellRequest<ShellOk>(store, "dialog/respond", request);

export const sendAuthResponse = (
  store: ShellRequestStore,
  request: AuthRespondRequest,
) => sendShellRequest<ShellOk>(store, "auth/respond", request);
