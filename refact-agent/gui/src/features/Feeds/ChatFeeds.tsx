import { useMemo } from "react";
import type { AutomationFeed } from "./automation";
import { FeedCard } from "./FeedCard";
import { useChatAutomation } from "./useChatAutomation";
import styles from "./Feeds.module.css";

/** Live feed cards inside the transcript: after their tool run or at the tail. */
export function ChatFeeds({
  chatId,
  feedIds,
  tail = false,
}: {
  chatId: string;
  feedIds: readonly string[];
  tail?: boolean;
}) {
  const { snapshot } = useChatAutomation(chatId);
  const feeds = useMemo(
    () =>
      feedIds.flatMap((id): AutomationFeed[] => {
        const feed = snapshot?.feeds.find((entry) => entry.id === id);
        return feed ? [feed] : [];
      }),
    [feedIds, snapshot],
  );
  if (feeds.length === 0) return null;
  return (
    <div
      className={styles.feeds}
      data-testid={tail ? "chat-feeds" : "anchored-feeds"}
    >
      {feeds.map((feed) => (
        <FeedCard key={feed.id} chatId={chatId} feed={feed} />
      ))}
    </div>
  );
}
