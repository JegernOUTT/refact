import type { AutomationFeed, AutomationFeedItem } from "./automation";

export type FeedTone = "accent" | "success" | "warning" | "danger" | "muted";

const FEED_STATE_VIEW: Partial<
  Record<string, { label: string; tone: FeedTone }>
> = {
  arming: { label: "Arming", tone: "muted" },
  running: { label: "Watching", tone: "accent" },
  paused: { label: "Paused", tone: "warning" },
  ending: { label: "Finishing", tone: "muted" },
  ended: { label: "Ended", tone: "muted" },
};

export function feedStateView(state: string): {
  label: string;
  tone: FeedTone;
} {
  return FEED_STATE_VIEW[state] ?? { label: state || "Unknown", tone: "muted" };
}

const ITEM_STATE_VIEW: Partial<
  Record<string, { label: string; tone: FeedTone }>
> = {
  open: { label: "Collecting", tone: "accent" },
  complete: { label: "Complete", tone: "success" },
  partial: { label: "Partial", tone: "warning" },
  failed: { label: "Failed", tone: "danger" },
  cancelled: { label: "Cancelled", tone: "muted" },
};

export function itemStateView(state: string): {
  label: string;
  tone: FeedTone;
} {
  return ITEM_STATE_VIEW[state] ?? { label: state || "Unknown", tone: "muted" };
}

export const CHAT_MODE_LABELS: Partial<Record<string, string>> = {
  latest: "Latest only",
  thread: "Timeline",
  each: "Each delivery",
};

export const MODEL_OPTIONS = [
  { value: "off", label: "Chat only" },
  { value: "next", label: "Next request" },
  { value: "wake", label: "Wake agent" },
] as const;

export function feedCountsText(feed: AutomationFeed): string {
  const parts = [`${feed.matched} matched`, `${feed.emitted} shown`];
  if (feed.dropped > 0) parts.push(`${feed.dropped} dropped`);
  return parts.join(" · ");
}

/** The items a chat mode presents: one sample for `latest`, all otherwise. */
export function visibleItems(feed: AutomationFeed): AutomationFeedItem[] {
  if (feed.chat === "latest") return feed.items.slice(-1);
  return feed.items;
}

/** Older deliveries the engine no longer returns for this card. */
export function omittedItems(feed: AutomationFeed): number {
  if (feed.chat === "latest") return 0;
  return Math.max(0, feed.emitted - feed.items.length);
}

export function formatClock(ms: number | undefined): string | null {
  if (ms === undefined) return null;
  const date = new Date(ms);
  if (Number.isNaN(date.getTime())) return null;
  return date.toLocaleTimeString(undefined, {
    hour: "2-digit",
    minute: "2-digit",
    second: "2-digit",
  });
}

/** Short `key: value` facts for an item's structured data. */
export function dataFacts(
  data: unknown,
  limit = 6,
): { key: string; value: string }[] {
  if (data === null || data === undefined) return [];
  if (typeof data !== "object" || Array.isArray(data)) {
    const value = typeof data === "string" ? data : JSON.stringify(data);
    return value ? [{ key: "value", value }] : [];
  }
  return Object.entries(data as Record<string, unknown>)
    .filter(([, value]) => value !== null && value !== undefined)
    .slice(0, limit)
    .map(([key, value]) => ({
      key,
      value: typeof value === "string" ? value : JSON.stringify(value),
    }));
}

type ToolCallCarrier = {
  type: string;
  message?: { tool_calls?: readonly { id?: string | null }[] | null };
  members?: readonly ToolCallCarrier[];
  owners?: readonly { owner: ToolCallCarrier }[];
};

/** Tool call ids rendered by one transcript row, including folded tool runs. */
export function rowToolCallIds(item: ToolCallCarrier | undefined): string[] {
  if (!item) return [];
  if (item.type === "assistant")
    return (item.message?.tool_calls ?? []).flatMap((call) =>
      call.id ? [call.id] : [],
    );
  if (item.type === "tool_run")
    return [
      ...(item.members ?? []).flatMap(rowToolCallIds),
      ...(item.owners ?? []).flatMap(({ owner }) => rowToolCallIds(owner)),
    ];
  return [];
}

export type FeedPlacement = {
  /** Feed ids shown right after the row (by key) that registered them. */
  byRow: ReadonlyMap<string, readonly string[]>;
  /** Feed ids without a loaded registering row, shown at the transcript tail. */
  tail: readonly string[];
};

export const EMPTY_PLACEMENT: FeedPlacement = { byRow: new Map(), tail: [] };

/** Anchors each feed once, to the last row rendering its registering call. */
export function placeFeeds(
  feeds: readonly Pick<AutomationFeed, "id" | "tool_call_id">[],
  rows: readonly { key: string; item?: unknown }[],
): FeedPlacement {
  if (feeds.length === 0) return EMPTY_PLACEMENT;
  const wanted = new Set(
    feeds.flatMap((feed) => (feed.tool_call_id ? [feed.tool_call_id] : [])),
  );
  const rowOfCall = new Map<string, string>();
  if (wanted.size > 0) {
    for (const row of rows) {
      for (const id of rowToolCallIds(row.item as ToolCallCarrier | undefined))
        if (wanted.has(id)) rowOfCall.set(id, row.key);
    }
  }
  const byRow = new Map<string, string[]>();
  const tail: string[] = [];
  for (const feed of feeds) {
    const key = feed.tool_call_id
      ? rowOfCall.get(feed.tool_call_id)
      : undefined;
    if (key === undefined) tail.push(feed.id);
    else byRow.set(key, [...(byRow.get(key) ?? []), feed.id]);
  }
  return { byRow, tail };
}

/** Equal placements describe the same cards in the same places. */
export function samePlacement(a: FeedPlacement, b: FeedPlacement): boolean {
  const same = (x: readonly string[], y: readonly string[] | undefined) =>
    y !== undefined && x.length === y.length && x.every((id, i) => id === y[i]);
  if (!same(a.tail, b.tail) || a.byRow.size !== b.byRow.size) return false;
  for (const [key, ids] of a.byRow)
    if (!same(ids, b.byRow.get(key))) return false;
  return true;
}
