import {
  createApi,
  fetchBaseQuery,
  type BaseQueryFn,
  type FetchArgs,
  type FetchBaseQueryError,
} from "@reduxjs/toolkit/query/react";
import type { RootState } from "../../app/store";
import { buildApiUrlFromState } from "./apiUrl";
import { prepareBrowserHeaders, projectBrowserErrorMessage } from "./browser";
import {
  browserScopeChangedError,
  browserShellGeneration,
  isBrowserScopeChanged,
} from "./browserShellGeneration";

export const BROWSER_SHELL_ROOT = "/v1/browser/project/";

/** A request to `/v1/browser/project/<path>`; POST with a JSON body unless `method` says GET. */
export type BrowserShellRequest = {
  path: string;
  method?: "GET" | "POST";
  body?: unknown;
  params?: Record<string, string | number | boolean>;
  responseHandler?: FetchArgs["responseHandler"];
  timeout?: number;
};

const rawBaseQuery = fetchBaseQuery({
  prepareHeaders: (headers, api) =>
    prepareBrowserHeaders(headers, (api.getState() as RootState).config.apiKey),
});

export const browserShellBaseQuery: BaseQueryFn<
  BrowserShellRequest,
  unknown,
  FetchBaseQueryError
> = async (request, api, extraOptions) => {
  const {
    path,
    method = "POST",
    body,
    params,
    responseHandler,
    timeout,
  } = request;
  const generation = browserShellGeneration(api.getState());
  const result = await rawBaseQuery(
    {
      url: buildApiUrlFromState(
        api.getState() as RootState,
        `${BROWSER_SHELL_ROOT}${path.replace(/^\/+/, "")}`,
      ),
      method,
      ...(method === "POST" ? { body: body ?? {} } : {}),
      ...(params ? { params } : {}),
      ...(responseHandler ? { responseHandler } : {}),
      ...(timeout !== undefined ? { timeout } : {}),
    },
    api,
    extraOptions,
  );
  return browserShellGeneration(api.getState()) === generation
    ? result
    : { error: browserScopeChangedError() };
};

/**
 * Base API of the browser shell. Feature packages add their routes with
 * `browserShellApi.injectEndpoints` in `services/refact/browserShell/<feature>.ts`
 * (tags through `enhanceEndpoints({ addTagTypes })`); the store registers it once.
 */
export const browserShellApi = createApi({
  reducerPath: "browserShellApi",
  baseQuery: browserShellBaseQuery,
  endpoints: () => ({}),
});

export type BrowserShellErrorCode =
  | "untrusted_caller"
  | "not_found"
  | "stale_runtime"
  | "tab_busy"
  | "stale_prompt"
  | "tab_gone"
  | "invalid_request"
  | "too_many_subscribers"
  | "not_implemented"
  | "scope_changed";

export type BrowserShellError = {
  status: number | null;
  code: string | null;
  holder: "agent" | "user" | null;
  detail: string;
};

const isRecord = (value: unknown): value is Record<string, unknown> =>
  typeof value === "object" && value !== null && !Array.isArray(value);

export function browserShellError(error: unknown): BrowserShellError {
  const detail = projectBrowserErrorMessage(error);
  if (!isRecord(error))
    return { status: null, code: null, holder: null, detail };
  const status =
    typeof error.status === "number"
      ? error.status
      : typeof error.originalStatus === "number"
        ? error.originalStatus
        : null;
  const data = isRecord(error.data) ? error.data : {};
  return {
    status,
    code: typeof data.code === "string" ? data.code : null,
    holder:
      data.holder === "agent" || data.holder === "user" ? data.holder : null,
    detail,
  };
}

export const isBrowserShellError = (
  error: unknown,
  code: BrowserShellErrorCode,
): boolean => browserShellError(error).code === code;

export const isShellStaleRuntime = (error: unknown) =>
  isBrowserShellError(error, "stale_runtime");

export const isShellTabBusy = (error: unknown) =>
  isBrowserShellError(error, "tab_busy");

export function shellTabBusyHolder(error: unknown): "agent" | "user" | null {
  const parsed = browserShellError(error);
  return parsed.code === "tab_busy" ? parsed.holder : null;
}

export const isShellStalePrompt = (error: unknown) =>
  isBrowserShellError(error, "stale_prompt");

export function isShellTabGone(error: unknown): boolean {
  const { status, code } = browserShellError(error);
  return code === "tab_gone" || (status === 410 && code === null);
}

export function isShellNotImplemented(error: unknown): boolean {
  const { status, code } = browserShellError(error);
  return code === "not_implemented" || status === 501;
}

export const isShellUntrustedCaller = (error: unknown) =>
  isBrowserShellError(error, "untrusted_caller");

export const isShellScopeChanged = isBrowserScopeChanged;

export function browserShellErrorMessage(error: unknown): string {
  const { code, holder, status, detail } = browserShellError(error);
  if (code === "tab_busy" && holder === "agent")
    return "The agent is using this tab — retry";
  if (code === "stale_prompt")
    return "This prompt was already answered or closed";
  if (code === "stale_runtime") return "The browser restarted; try again";
  if (code === "not_implemented" || status === 501)
    return "This browser feature is not available yet";
  return detail;
}
