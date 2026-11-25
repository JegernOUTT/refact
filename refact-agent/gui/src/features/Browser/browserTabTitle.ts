import {
  shortText,
  visibleText,
} from "../../components/ChatContent/ToolCard/safeText";
import type { ProjectBrowserTab } from "../../services/refact/browser";
import type { ShellAgentStep } from "../../services/refact/browserShellEvents";

const MAX_URL_TITLE_LENGTH = 48;

export type BrowserTabTitleSource = {
  name?: string | null;
  title?: string | null;
  url?: string | null;
};

export const nonBlank = (
  text: string | null | undefined,
): string | undefined => (text?.trim() ? text.trim() : undefined);

const truncate = (text: string): string =>
  text.length > MAX_URL_TITLE_LENGTH
    ? `${text.slice(0, MAX_URL_TITLE_LENGTH - 1)}…`
    : text;

/** Host and path of a page URL for display (invisible characters shown as markers). */
export function browserUrlLabel(url: string | null | undefined): string {
  const trimmed = url?.trim() ?? "";
  if (!trimmed || trimmed === "about:blank") return "";
  try {
    const parsed = new URL(trimmed);
    if (!parsed.host) return truncate(visibleText(trimmed));
    const path = parsed.pathname === "/" ? "" : parsed.pathname;
    return truncate(visibleText(`${parsed.host}${path}`));
  } catch {
    return truncate(visibleText(trimmed));
  }
}

/** Tab title: tool-given name, page title, host and path, "New tab" for about:blank. */
export function browserTabTitle(
  tab: BrowserTabTitleSource | undefined,
): string {
  const url = nonBlank(tab?.url);
  const title = nonBlank(tab?.title);
  const blank = url === "about:blank" || (!url && title === "about:blank");
  const label =
    nonBlank(tab?.name) ??
    (blank && title === "about:blank" ? undefined : title);
  if (label) return visibleText(label);
  if (blank) return "New tab";
  return browserUrlLabel(url) || "Browser tab";
}

export const browserAgentStepLabel = (step: ShellAgentStep): string =>
  shortText(
    `Step ${step.index} · ${step.action}${
      step.summary ? `: ${step.summary}` : ""
    }`,
  ).shown;

export const browserTabOwnerChatId = (
  tab: Pick<ProjectBrowserTab, "last_chat" | "opened_by_chat">,
): string | null => tab.last_chat ?? tab.opened_by_chat;

const mostRecent = (
  tabs: readonly ProjectBrowserTab[],
): ProjectBrowserTab | undefined =>
  tabs.reduce<ProjectBrowserTab | undefined>(
    (best, tab) =>
      !best ||
      (tab.last_used_ms ?? Number.NEGATIVE_INFINITY) >
        (best.last_used_ms ?? Number.NEGATIVE_INFINITY)
        ? tab
        : best,
    undefined,
  );

export const mostRecentChatTab = (
  tabs: readonly ProjectBrowserTab[],
  chatId: string,
): ProjectBrowserTab | undefined =>
  mostRecent(tabs.filter((tab) => tab.last_chat === chatId));
