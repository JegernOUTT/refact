import type { BaseQueryApi } from "@reduxjs/toolkit/query";
import type { ProjectBrowserInputFence } from "../browser";
import { browserShellBaseQuery } from "../browserShellApi";

export type ClipboardTarget = ProjectBrowserInputFence & {
  spatial_revision: string;
};
export type ClipboardCopyRequest = ClipboardTarget & {
  action: "copy" | "cut";
};
export type ClipboardCopyResponse = {
  text: string | null;
  html: string | null;
};
export type ClipboardPasteRequest = ClipboardTarget & {
  text: string;
  html?: string;
};
export type ClipboardPasteResponse = { mode: "paste_event" | "insert_text" };

/** `clipboard/paste` limits: text and html each in characters, the whole JSON body in UTF-8 bytes. */
export const CLIPBOARD_PASTE_MAX_CHARS = 60_000;
export const CLIPBOARD_BODY_MAX_BYTES = 64 * 1024;
/** A clipboard request that has not answered by then is abandoned, so the input queue moves on. */
export const CLIPBOARD_REQUEST_DEADLINE_MS = 10_000;

const isRecord = (value: unknown): value is Record<string, unknown> =>
  typeof value === "object" && value !== null && !Array.isArray(value);

const optionalText = (value: unknown): value is string | null =>
  typeof value === "string" || value === null;

export function parseClipboardCopy(value: unknown): ClipboardCopyResponse {
  if (!isRecord(value))
    throw new Error("Unexpected response from clipboard/copy");
  const { text, html } = value;
  if (!optionalText(text) || !optionalText(html))
    throw new Error("Unexpected response from clipboard/copy");
  return { text, html };
}

export function parseClipboardPaste(value: unknown): ClipboardPasteResponse {
  if (
    !isRecord(value) ||
    (value.mode !== "paste_event" && value.mode !== "insert_text")
  )
    throw new Error("Unexpected response from clipboard/paste");
  return { mode: value.mode };
}

/**
 * Where the first `limit` Unicode scalars of `text` end (a UTF-16 index), stopping before a lone surrogate.
 * Walks at most `limit` scalars, whatever the length of `text`; `complete` says nothing was cut.
 */
export function scalarPrefix(text: string, limit: number) {
  let end = 0;
  let count = 0;
  for (const scalar of text) {
    const unit = scalar.charCodeAt(0);
    if (
      count === limit ||
      (scalar.length === 1 && unit >= 0xd800 && unit <= 0xdfff)
    )
      return { end, count, complete: false };
    end += scalar.length;
    count += 1;
  }
  return { end, count, complete: true };
}

const utf8 = new TextEncoder();

/**
 * The paste body for what the user pasted: text and html within their character caps and the whole body
 * within 64 KiB. Html that does not fit is dropped and text is shortened, which `reduced` reports; no
 * `request` when nothing is left to paste.
 */
export function boundedClipboardPaste(
  target: ClipboardTarget,
  text: string,
  html?: string,
): { request?: ClipboardPasteRequest; reduced: boolean } {
  const head = scalarPrefix(text, CLIPBOARD_PASTE_MAX_CHARS);
  const plain = text.slice(0, head.end);
  let reduced = !head.complete;
  const fits = (body: ClipboardPasteRequest) =>
    utf8.encode(JSON.stringify(body)).length <= CLIPBOARD_BODY_MAX_BYTES;
  if (html) {
    const rich = scalarPrefix(html, CLIPBOARD_PASTE_MAX_CHARS);
    const body = { ...target, text: plain, html };
    if (rich.complete && fits(body)) return { request: body, reduced };
    reduced = true;
  }
  if (!plain) return { reduced };
  if (fits({ ...target, text: plain }))
    return { request: { ...target, text: plain }, reduced };
  const scalars = [...plain];
  let min = 0;
  let max = scalars.length;
  while (min < max) {
    const mid = Math.ceil((min + max) / 2);
    if (fits({ ...target, text: scalars.slice(0, mid).join("") })) min = mid;
    else max = mid - 1;
  }
  const shortened = scalars.slice(0, min).join("");
  return shortened
    ? { request: { ...target, text: shortened }, reduced: true }
    : { reduced: true };
}

export type ClipboardRequestResult<T> =
  | { ok: true; data: T }
  | { ok: false; error: unknown; timedOut: boolean; cancelled: boolean };

/**
 * Posts one clipboard route. Not an RTK Query endpoint: its actions would keep the clipboard contents (the
 * paste body in `meta.arg`, the copied text in the result) in the store, where Redux DevTools and middleware
 * record them. It gives up after `deadlineMs` and when `signal` aborts.
 */
export async function clipboardRequest<T>(
  store: Pick<BaseQueryApi, "dispatch" | "getState">,
  path: "clipboard/copy" | "clipboard/paste",
  body: ClipboardCopyRequest | ClipboardPasteRequest,
  parse: (value: unknown) => T,
  {
    signal,
    deadlineMs = CLIPBOARD_REQUEST_DEADLINE_MS,
  }: { signal?: AbortSignal; deadlineMs?: number } = {},
): Promise<ClipboardRequestResult<T>> {
  const controller = new AbortController();
  const deadline = { passed: false };
  const cancel = () => controller.abort();
  if (signal?.aborted) cancel();
  else signal?.addEventListener("abort", cancel, { once: true });
  const timer = setTimeout(() => {
    deadline.passed = true;
    controller.abort();
  }, deadlineMs);
  try {
    const result = await browserShellBaseQuery(
      { path, body },
      {
        signal: controller.signal,
        abort: cancel,
        dispatch: store.dispatch,
        getState: store.getState,
        extra: undefined,
        endpoint: path,
        type: "mutation",
      },
      {},
    );
    if (result.error !== undefined)
      return {
        ok: false,
        error: result.error,
        timedOut: deadline.passed,
        cancelled: !deadline.passed && controller.signal.aborted,
      };
    try {
      return { ok: true, data: parse(result.data) };
    } catch (error) {
      return { ok: false, error, timedOut: false, cancelled: false };
    }
  } finally {
    clearTimeout(timer);
    signal?.removeEventListener("abort", cancel);
  }
}
