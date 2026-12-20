import { useMemo, useRef, useState } from "react";
import { Search } from "lucide-react";
import { Button, Icon } from "../../components/ui";
import type { Agent } from "./types";
import styles from "./AgentList.module.css";

/**
 * Bounded agent lists. A project can expose thousands of agents, so views
 * mount one page at a time, reveal more on request and search the whole
 * directory: every authorized agent stays reachable while the DOM stays
 * small. Lists that fit in one page render exactly as before, without a
 * search box or page controls.
 */

/** Rows a list mounts per page. */
export const AGENT_PAGE_SIZE = 20;

export interface Page<T> {
  /** The mounted rows: the first revealed pages, in list order. */
  shown: readonly T[];
  /** Rows the list can reveal. */
  total: number;
  size: number;
  more: () => void;
}

/**
 * The first pages of `items`. `more` reveals one more page; a different
 * `resetKey` (a new search) starts again from the first page.
 */
// eslint-disable-next-line react-refresh/only-export-components
export function usePage<T>(
  items: readonly T[],
  resetKey = "",
  size = AGENT_PAGE_SIZE,
): Page<T> {
  const [state, setState] = useState({ key: resetKey, limit: size });
  if (state.key !== resetKey) setState({ key: resetKey, limit: size });
  const limit = state.key === resetKey ? state.limit : size;
  return {
    shown: items.length > limit ? items.slice(0, limit) : items,
    total: items.length,
    size,
    more: () => setState({ key: resetKey, limit: limit + size }),
  };
}

/** Agents whose name, status, summary or files contain every query word. */
function searchAgents<T extends Agent>(
  agents: readonly T[],
  query: string,
): readonly T[] {
  const words = query.toLowerCase().split(/\s+/u).filter(Boolean);
  if (words.length === 0) return agents;
  return agents.filter((agent) => {
    const text = [
      agent.name,
      agent.status,
      agent.summary ?? "",
      ...(agent.files ?? []),
    ]
      .join("\n")
      .toLowerCase();
    return words.every((word) => text.includes(word));
  });
}

export interface AgentDirectory<T extends Agent> {
  query: string;
  setQuery: (query: string) => void;
  /** More agents than one page, or a search in progress. */
  searchable: boolean;
  page: Page<T>;
}

/** Searchable, paged view of `agents`, kept in their given order. */
// eslint-disable-next-line react-refresh/only-export-components
export function useAgentDirectory<T extends Agent>(
  agents: readonly T[],
  size = AGENT_PAGE_SIZE,
): AgentDirectory<T> {
  const [query, setQuery] = useState("");
  const key = query.trim().toLowerCase();
  const matches = useMemo(() => searchAgents(agents, key), [agents, key]);
  const page = usePage(matches, key, size);
  return {
    query,
    setQuery,
    searchable: agents.length > size || query !== "",
    page,
  };
}

/**
 * Live filter for a long directory. Enter never submits a surrounding form;
 * Escape clears a search before it reaches the panel's Back handling.
 */
export function AgentSearch<T extends Agent>({
  directory,
  label,
}: {
  directory: AgentDirectory<T>;
  label: string;
}) {
  if (!directory.searchable) return null;
  return (
    <div className={styles.search}>
      <Icon icon={Search} size="sm" tone="muted" />
      <input
        type="search"
        aria-label={label}
        placeholder="Name, status, summary or file"
        value={directory.query}
        onChange={(event) => directory.setQuery(event.target.value)}
        onKeyDown={(event) => {
          if (event.nativeEvent.isComposing) return;
          if (event.key === "Enter") event.preventDefault();
          if (event.key === "Escape" && directory.query !== "") {
            event.preventDefault();
            directory.setQuery("");
          }
        }}
        className={styles.input}
      />
    </div>
  );
}

/**
 * Announced count plus the reveal button. Revealing the last page removes
 * the button, so focus moves to the count instead of falling to the page.
 */
function Footer({
  status,
  page,
  noun,
}: {
  status: string;
  page: Page<unknown>;
  noun: string;
}) {
  const statusRef = useRef<HTMLParagraphElement>(null);
  const rest = page.total - page.shown.length;
  const reveal = () => {
    if (rest <= page.size) statusRef.current?.focus();
    page.more();
  };
  return (
    <div className={styles.footer}>
      <p
        ref={statusRef}
        tabIndex={-1}
        className={styles.status}
        aria-live="polite"
        aria-atomic="true"
      >
        {status}
      </p>
      {rest > 0 ? (
        <Button size="sm" variant="soft" onClick={reveal}>
          {`Show more ${noun}`}
        </Button>
      ) : null}
    </div>
  );
}

function showing(page: Page<unknown>, noun: string): string {
  return `Showing ${page.shown.length} of ${page.total} ${noun}`;
}

/** Count and reveal control for a list longer than one page. */
export function PageFooter({
  page,
  noun,
}: {
  page: Page<unknown>;
  noun: string;
}) {
  if (page.total <= page.size) return null;
  return <Footer status={showing(page, noun)} page={page} noun={noun} />;
}

/** Match count, no-match note and reveal control of a searchable list. */
export function DirectoryFooter<T extends Agent>({
  directory,
}: {
  directory: AgentDirectory<T>;
}) {
  if (!directory.searchable) return null;
  const { page } = directory;
  const query = directory.query.trim();
  const noun = query ? "matching agents" : "agents";
  const status =
    query && page.total === 0
      ? `No agent matches “${query}”.`
      : page.total > page.size
        ? showing(page, noun)
        : query
          ? `${page.total} matching ${page.total === 1 ? "agent" : "agents"}`
          : "";
  return <Footer status={status} page={page} noun={noun} />;
}
