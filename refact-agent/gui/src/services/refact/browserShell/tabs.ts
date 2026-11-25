import {
  normalizeProjectBrowserStatus,
  type ProjectBrowserStatus,
} from "../browser";
import { browserShellApi } from "../browserShellApi";

export type BrowserTabInitiator = "user" | "agent";

export type BrowserTabAccess = "shared" | "user_only";

/** Contract §4 `POST tab` bodies; every reply is the status, `new_tab_id` set for new/duplicate/reopen. */
export type BrowserTabOpRequest =
  | {
      op: "new";
      url?: string;
      chat_id?: string;
      opener_tab_id?: string;
      background?: boolean;
      initiator?: BrowserTabInitiator;
    }
  | { op: "close"; tab_id: string; run_unload_handlers?: boolean }
  | { op: "duplicate"; tab_id: string }
  | { op: "reopen_closed" }
  | { op: "set_access"; tab_id: string; agent_access: BrowserTabAccess };

export type BrowserFaviconRequest = {
  runtime_id: string;
  tab_id: string;
  rev: number;
};

/** Favicon bytes kept in the cache; object URLs are made by whoever shows them. */
export type BrowserFavicon = { mime: string; base64: string };

const BASE64_CHUNK = 0x8000;

function toBase64(bytes: Uint8Array): string {
  let binary = "";
  for (let start = 0; start < bytes.length; start += BASE64_CHUNK)
    binary += String.fromCharCode(
      ...bytes.subarray(start, start + BASE64_CHUNK),
    );
  return btoa(binary);
}

/** A Blob of the cached favicon bytes, for an object URL owned by the caller. */
export function browserFaviconBlob(favicon: BrowserFavicon): Blob {
  const binary = atob(favicon.base64);
  const bytes = new Uint8Array(binary.length);
  for (let index = 0; index < binary.length; index += 1)
    bytes[index] = binary.charCodeAt(index);
  return new Blob([bytes], { type: favicon.mime });
}

export const BROWSER_TAB_ROUTE = "tab";
export const BROWSER_FAVICON_ROUTE = "favicon";
const FAVICON_KEEP_UNUSED_SECONDS = 10;

const unexpected = (route: string) => ({
  status: "CUSTOM_ERROR" as const,
  error: `Unexpected response from /v1/browser/project/${route}`,
});

export const tabsApi = browserShellApi.injectEndpoints({
  endpoints: (build) => ({
    browserTabOp: build.mutation<ProjectBrowserStatus, BrowserTabOpRequest>({
      async queryFn(body, _api, _extraOptions, baseQuery) {
        const response = await baseQuery({ path: BROWSER_TAB_ROUTE, body });
        if (response.error) return { error: response.error };
        const status = normalizeProjectBrowserStatus(response.data);
        return status
          ? { data: status }
          : { error: unexpected(BROWSER_TAB_ROUTE) };
      },
    }),
    browserFavicon: build.query<BrowserFavicon, BrowserFaviconRequest>({
      async queryFn(args, _api, _extraOptions, baseQuery) {
        const response = await baseQuery({
          path: BROWSER_FAVICON_ROUTE,
          method: "GET",
          params: args,
          responseHandler: (reply) => (reply.ok ? reply.blob() : reply.text()),
        });
        if (response.error) return { error: response.error };
        const image = response.data;
        if (!(image instanceof Blob) || !image.type.startsWith("image/"))
          return { error: unexpected(BROWSER_FAVICON_ROUTE) };
        return {
          data: {
            mime: image.type,
            base64: toBase64(new Uint8Array(await image.arrayBuffer())),
          },
        };
      },
      keepUnusedDataFor: FAVICON_KEEP_UNUSED_SECONDS,
    }),
  }),
});

export const { useBrowserTabOpMutation, useBrowserFaviconQuery } = tabsApi;
