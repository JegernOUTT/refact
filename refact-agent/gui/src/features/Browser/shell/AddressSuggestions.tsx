import { useEffect, useState } from "react";
import { skipToken } from "@reduxjs/toolkit/query";
import {
  shortText,
  visibleText,
} from "../../../components/ChatContent/ToolCard/safeText";
import { useAppSelector } from "../../../hooks";
import { useSuggestBrowserHistoryQuery } from "../../../services/refact/browserShell/history";
import { browserAddress } from "../browserAddress";
import { selectShellTabs } from "./browserShellSlice";
import type { ShellTabProps } from "./types";
import styles from "./AddressBar.module.css";

const HISTORY_DEBOUNCE_MS = 180;
const HISTORY_QUERY_LIMIT = 512;
const OPEN_TAB_LIMIT = 5;

export type AddressSuggestion = {
  value: string;
  label: JSX.Element;
  url: string;
} & (
  | { kind: "tab"; tabId: string }
  | { kind: "history"; rawUrl: string }
  | { kind: "go" }
);

function optionLabel(title: string, action: string, url?: string) {
  return (
    <span className={styles.suggestion}>
      <span className="rf-truncate">{shortText(title).shown}</span>
      <span className={styles.suggestionMeta}>
        {url && <span className="rf-truncate">{shortText(url).shown}</span>}
        <span className="rf-truncate">{action}</span>
      </span>
    </span>
  );
}

type Completion = { text: string; url: string };

function completeHost(url: string, prefix: string): Completion | undefined {
  const parsed = new URL(url);
  if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return;
  if (
    !parsed.host.startsWith(prefix.toLowerCase()) ||
    parsed.host.length <= prefix.length
  )
    return;
  return {
    text: prefix + parsed.host.slice(prefix.length),
    url: `${parsed.origin}/`,
  };
}

export function useAddressSuggestions(
  { runtimeId, tabId }: ShellTabProps,
  draft: string | undefined,
) {
  const q = draft?.trim() ?? "";
  const lower = q.toLowerCase();
  const tabs = useAppSelector(
    (state) =>
      selectShellTabs(state, q ? runtimeId : null)
        .filter(
          (tab) =>
            tab.tab_id !== tabId &&
            !tab.crashed &&
            (visibleText(tab.title).toLowerCase().includes(lower) ||
              visibleText(tab.url).toLowerCase().includes(lower)),
        )
        .slice(0, OPEN_TAB_LIMIT),
    (previous, next) =>
      previous.length === next.length &&
      previous.every((tab, index) => {
        const candidate = next[index];
        return (
          tab.tab_id === candidate.tab_id &&
          tab.url === candidate.url &&
          tab.title === candidate.title
        );
      }),
  );
  const destination = browserAddress(q);
  const canQuery = destination !== undefined || /^[\p{L}\p{N}._-]+$/u.test(q);
  const search = canQuery
    ? Array.from(q).slice(0, HISTORY_QUERY_LIMIT).join("")
    : "";
  const [debounced, setDebounced] = useState("");
  useEffect(() => {
    if (!search) {
      setDebounced("");
      return;
    }
    const timer = window.setTimeout(
      () => setDebounced(search),
      HISTORY_DEBOUNCE_MS,
    );
    return () => window.clearTimeout(timer);
  }, [search]);
  const { currentData } = useSuggestBrowserHistoryQuery(
    runtimeId && search && search === debounced ? { q: search } : skipToken,
  );
  const options: AddressSuggestion[] = [];
  if (!q) return { options, completion: undefined };
  for (const { tab_id: id, url, title } of tabs) {
    options.push({
      kind: "tab",
      value: `tab:${id}`,
      tabId: id,
      url,
      label: optionLabel(
        title || url,
        "Switch to tab",
        title ? url : undefined,
      ),
    });
  }
  const seen = new Set(options.map((option) => browserAddress(option.url)));
  let completion: Completion | undefined;
  for (const row of currentData?.items ?? []) {
    const url = browserAddress(row.url);
    if (!url) continue;
    if (Object.is(row.typed, true) && q === draft)
      completion ??= completeHost(url, q);
    if (seen.has(url)) continue;
    seen.add(url);
    options.push({
      kind: "history",
      value: `history:${row.url}`,
      url,
      rawUrl: row.url,
      label: optionLabel(
        row.title || url,
        "History",
        row.title ? url : undefined,
      ),
    });
  }
  if (destination)
    options.push({
      kind: "go",
      value: "go",
      url: destination,
      label: optionLabel(`Go to ${destination}`, "Typed address"),
    });
  return { options, completion };
}
