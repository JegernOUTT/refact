import type { FetchBaseQueryError } from "@reduxjs/toolkit/query";
import type { RootState } from "../../app/store";

export const BROWSER_SCOPE_CHANGED = "scope_changed";

const SCOPE_CHANGED_DETAIL = "The browser engine changed; try again";

/** The shell scope generation of `state`, or undefined in a store without the browser shell. */
export function browserShellGeneration(state: unknown): number | undefined {
  return (state as Partial<Pick<RootState, "browserShell">>).browserShell
    ?.generation;
}

export const browserScopeChangedError = (): FetchBaseQueryError => ({
  status: "CUSTOM_ERROR",
  error: SCOPE_CHANGED_DETAIL,
  data: { code: BROWSER_SCOPE_CHANGED, detail: SCOPE_CHANGED_DETAIL },
});

export function isBrowserScopeChanged(error: unknown): boolean {
  if (typeof error !== "object" || error === null || !("data" in error))
    return false;
  const { data } = error;
  return (
    typeof data === "object" &&
    data !== null &&
    "code" in data &&
    data.code === BROWSER_SCOPE_CHANGED
  );
}
