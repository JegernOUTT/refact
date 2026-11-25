import { browserShellApi } from "../browserShellApi";

export type FindAction = "find" | "next" | "prev" | "clear";
export type FindRequest = {
  runtime_id: string;
  tab_id: string;
  query: string;
  match_case: boolean;
  whole_word: boolean;
  action: FindAction;
  find_seq: number;
};

export type FindResponse = {
  find_seq: number;
  matches: number;
  active: number;
  capped: boolean;
};

export const findApi = browserShellApi.injectEndpoints({
  endpoints: (build) => ({
    findInPage: build.mutation<FindResponse, FindRequest>({
      query: (body) => ({ path: "find", body }),
    }),
  }),
});
