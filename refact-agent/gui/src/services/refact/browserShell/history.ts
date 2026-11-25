import { browserShellApi } from "../browserShellApi";

export type BrowserHistorySuggestion = {
  url: string;
  title: string;
  score: number;
  typed: boolean;
  source: "history";
};
type HistoryDeleteRequest =
  | { urls: string[] }
  | { from_ms: number; to_ms: number }
  | { all: true };
const historyApi = browserShellApi
  .enhanceEndpoints({ addTagTypes: ["BrowserHistory"] })
  .injectEndpoints({
    endpoints: (build) => ({
      suggestBrowserHistory: build.query<
        { items: BrowserHistorySuggestion[] },
        { q: string; limit?: number }
      >({
        query: (body) => ({ path: "history/suggest", body }),
        providesTags: ["BrowserHistory"],
        keepUnusedDataFor: 0,
      }),
      deleteBrowserHistory: build.mutation<
        { deleted: number },
        HistoryDeleteRequest
      >({
        query: (body) => ({ path: "history/delete", body }),
        invalidatesTags: (result) => (result ? ["BrowserHistory"] : []),
      }),
    }),
  });

export const {
  useSuggestBrowserHistoryQuery,
  useDeleteBrowserHistoryMutation,
} = historyApi;
