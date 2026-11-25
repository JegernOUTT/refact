import { buildApiUrl, type EngineApiConfig } from "../apiUrl";
import { BROWSER_SHELL_ROOT, browserShellApi } from "../browserShellApi";
import type { ShellDownload } from "../browserShellEvents";

type DownloadRequest = { download_id: string };
type FetchDownloadRequest = { runtime_id: string; tab_id: string; url: string };

export const downloadsApi = browserShellApi.injectEndpoints({
  endpoints: (build) => ({
    cancelDownload: build.mutation<{ ok: true }, DownloadRequest>({
      query: (body) => ({ path: "downloads/cancel", body }),
    }),
    removeDownload: build.mutation<{ ok: true }, DownloadRequest>({
      query: (body) => ({ path: "downloads/remove", body }),
    }),
    fetchDownload: build.mutation<
      { download: ShellDownload },
      FetchDownloadRequest
    >({
      query: (body) => ({ path: "downloads/fetch", body }),
    }),
  }),
});

export const {
  useCancelDownloadMutation,
  useRemoveDownloadMutation,
  useFetchDownloadMutation,
} = downloadsApi;

export function downloadContentUrl(
  config: EngineApiConfig,
  downloadId: string,
): string {
  const url = buildApiUrl(config, `${BROWSER_SHELL_ROOT}downloads/content`, {
    download_id: downloadId,
  });
  // The daemon bootstraps fetch/EventSource rewriting, but not anchor navigation.
  const prefix = (
    window as Window & { __REFACT_DAEMON_PROJECT_API_PREFIX__?: string }
  ).__REFACT_DAEMON_PROJECT_API_PREFIX__;
  return prefix && url.startsWith(BROWSER_SHELL_ROOT) ? `${prefix}${url}` : url;
}
