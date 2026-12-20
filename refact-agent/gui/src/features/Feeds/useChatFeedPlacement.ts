import { useMemo, useRef } from "react";
import { useChatAutomation } from "./useChatAutomation";
import { placeFeeds, samePlacement, type FeedPlacement } from "./feedView";

type TranscriptRow = { key: string; type: string; item?: unknown };

/**
 * Where this chat's feed cards go: after the transcript row that registered
 * them, or at the tail when that row is not loaded or not reported. The result
 * only changes when a card moves, so live item updates re-render the cards,
 * not the transcript rows around them.
 */
export function useChatFeedPlacement(
  chatId: string,
  rows: readonly TranscriptRow[],
): FeedPlacement {
  const { snapshot } = useChatAutomation(chatId);
  const previous = useRef<FeedPlacement | null>(null);
  return useMemo(() => {
    const next = placeFeeds(
      (snapshot?.feeds ?? []).filter((feed) => feed.chat !== "off"),
      rows.map((row) => ({
        key: row.key,
        item: row.type === "archived" ? row.item : row,
      })),
    );
    if (previous.current && samePlacement(previous.current, next))
      return previous.current;
    previous.current = next;
    return next;
  }, [snapshot, rows]);
}
