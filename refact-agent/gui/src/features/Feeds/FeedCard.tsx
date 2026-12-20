import { Fragment, useState } from "react";
import classNames from "classnames";
import { Pause, Play, Radio, RotateCw, Square } from "lucide-react";
import { StatusBadge } from "../../components/ui";
import {
  feedIsLive,
  type AutomationFeed,
  type AutomationFeedItem,
} from "./automation";
import { FeedButton, FeedDelivery } from "./FeedControls";
import { FeedPart } from "./FeedPart";
import {
  CHAT_MODE_LABELS,
  MODEL_OPTIONS,
  dataFacts,
  feedCountsText,
  feedStateView,
  formatClock,
  itemStateView,
  omittedItems,
  visibleItems,
} from "./feedView";
import { useChatAutomation } from "./useChatAutomation";
import { useLingering } from "./useLingering";
import styles from "./Feeds.module.css";

/** Reconnects usually settle within a request; only a lasting one is shown. */
const STALE_NOTICE_MS = 1000;

const MAX_FACT_CHARS = 240;

function clip(value: string) {
  return value.length > MAX_FACT_CHARS
    ? `${value.slice(0, MAX_FACT_CHARS)}…`
    : value;
}

function ItemBody({
  chatId,
  feed,
  item,
}: {
  chatId: string;
  feed: AutomationFeed;
  item: AutomationFeedItem;
}) {
  const facts = dataFacts(item.data);
  return (
    <>
      {facts.length > 0 && (
        <dl className={styles.facts}>
          {facts.map((fact) => (
            <Fragment key={fact.key}>
              <dt>{fact.key}</dt>
              <dd>{clip(fact.value)}</dd>
            </Fragment>
          ))}
        </dl>
      )}
      {item.parts.length > 0 && (
        <div className={styles.parts}>
          {item.parts.map((part) => (
            <FeedPart
              key={part.id}
              chatId={chatId}
              part={part}
              label={`${feed.name} #${item.seq}`}
            />
          ))}
        </div>
      )}
    </>
  );
}

function ItemHead({ item }: { item: AutomationFeedItem }) {
  const state = itemStateView(item.state);
  const at = item.observed_at_ms ?? item.accepted_at_ms;
  const clock = formatClock(at);
  return (
    <>
      <span className={styles.seq}>#{item.seq}</span>
      <span className={styles.summary}>
        {item.summary || item.kind || "Event"}
      </span>
      {item.kind && item.summary && (
        <span className={styles.kind}>{item.kind}</span>
      )}
      {item.repeats > 1 && (
        <span
          className={styles.repeats}
          title={`Repeated ${item.repeats} times`}
        >
          ×{item.repeats}
        </span>
      )}
      {item.state !== "complete" && (
        <StatusBadge
          size="xs"
          status={item.state === "open" ? "running" : item.state}
          label={state.label}
          tone={state.tone}
        />
      )}
      {clock && at !== undefined && (
        <time className={styles.muted} dateTime={new Date(at).toISOString()}>
          {clock}
        </time>
      )}
    </>
  );
}

function FeedItemRow({
  chatId,
  feed,
  item,
}: {
  chatId: string;
  feed: AutomationFeed;
  item: AutomationFeedItem;
}) {
  // Timeline entries start open so evidence is visible; readers can fold any.
  const [open, setOpen] = useState(true);
  const attrs = {
    "data-testid": "feed-item",
    "data-seq": item.seq,
    "data-item-state": item.state,
    "data-repeats": item.repeats,
    "data-revision": item.revision,
  };
  if (feed.chat === "thread")
    return (
      <li className={styles.item} {...attrs}>
        <details open={open}>
          <summary
            className={styles.itemHead}
            onClick={(event) => {
              // Own the state so the open prop and the element never disagree.
              event.preventDefault();
              setOpen((value) => !value);
            }}
          >
            <ItemHead item={item} />
          </summary>
          {open && <ItemBody chatId={chatId} feed={feed} item={item} />}
        </details>
      </li>
    );
  return (
    <li
      className={classNames(styles.item, feed.chat === "each" && styles.each)}
      {...attrs}
    >
      <div className={styles.itemHead}>
        <ItemHead item={item} />
      </div>
      <ItemBody chatId={chatId} feed={feed} item={item} />
    </li>
  );
}

function endReason(feed: AutomationFeed): string | undefined {
  for (const key of ["end_reason", "reason"] as const) {
    const value = feed[key];
    if (typeof value === "string" && value.trim()) return value.trim();
  }
  return undefined;
}

export function FeedCard({
  chatId,
  feed,
}: {
  chatId: string;
  feed: AutomationFeed;
}) {
  const automation = useChatAutomation(chatId);
  const stale = useLingering(automation.stale, STALE_NOTICE_MS);
  const state = feedStateView(feed.state);
  const live = feedIsLive(feed);
  const paused = feed.state === "paused";
  const items = visibleItems(feed);
  const omitted = omittedItems(feed);
  const reason = endReason(feed);
  const control = (op: "pause" | "resume" | "stop") => {
    void automation.run(op, { id: feed.id });
  };
  // Wake must show what woke the agent: the engine refuses it with chat off.
  const models = MODEL_OPTIONS.filter(
    (option) => feed.chat !== "off" || option.value !== "wake",
  );
  return (
    <section
      className={styles.card}
      data-testid="feed-card"
      data-feed-id={feed.id}
      data-feed-name={feed.name}
      data-feed-state={feed.state}
      data-feed-chat={feed.chat}
      data-feed-model={feed.model}
      aria-label={`Live feed ${feed.name}`}
    >
      <div className={styles.header}>
        <div className={styles.title}>
          <Radio aria-hidden="true" />
          <span className={styles.name} title={feed.name}>
            {feed.name}
          </span>
        </div>
        <StatusBadge
          size="xs"
          status={feed.state}
          label={state.label}
          tone={state.tone}
          ariaLabel={`Feed state: ${state.label}`}
          pulse={feed.state === "running"}
        />
        <span className={styles.muted}>
          {CHAT_MODE_LABELS[feed.chat] ?? feed.chat}
        </span>
        {live && (
          <div className={styles.actions}>
            {feed.state !== "ending" && (
              <FeedButton
                icon={paused ? Play : Pause}
                aria-label={paused ? "Resume feed" : "Pause feed"}
                disabled={automation.busy}
                onClick={() => control(paused ? "resume" : "pause")}
              />
            )}
            <FeedButton
              icon={Square}
              aria-label="Stop feed"
              disabled={automation.busy}
              onClick={() => control("stop")}
            />
          </div>
        )}
      </div>
      <div className={styles.meta}>
        <span data-testid="feed-counts">{feedCountsText(feed)}</span>
        <FeedDelivery
          aria-label="Agent delivery"
          value={feed.model}
          options={models}
          disabled={!live || automation.busy}
          onValueChange={(model) => {
            if (model !== feed.model)
              void automation.run("update", { id: feed.id, model });
          }}
        />
      </div>
      {stale && (
        <p className={styles.notice} role="status" data-testid="feed-stale">
          Reconnecting — showing the last known state.
        </p>
      )}
      {automation.errorKind === "load" && automation.error && (
        <p className={styles.notice} data-tone="danger">
          <span>Couldn’t refresh this feed: {automation.error}</span>
          <FeedButton
            icon={RotateCw}
            aria-label="Retry"
            onClick={automation.refresh}
          />
        </p>
      )}
      {feed.archive_warning && (
        <p className={styles.notice} data-tone="warning">
          {feed.archive_warning}
        </p>
      )}
      {feed.gapReason && feed.gapReason !== reason && (
        <p className={styles.notice} data-tone="warning">
          Last gap: {feed.gapReason}
        </p>
      )}
      {feed.dropped > 0 && (
        <p className={styles.notice} data-tone="warning">
          {feed.dropped === 1
            ? "1 delivery was dropped under load; the timeline has a gap."
            : `${feed.dropped} deliveries were dropped under load; the timeline has gaps.`}
        </p>
      )}
      {paused && (
        <p className={styles.notice}>
          Paused — new matches are not collected until you resume.
        </p>
      )}
      {feed.state === "ending" && (
        <p className={styles.notice} role="status">
          Finishing pending captures…
        </p>
      )}
      {feed.state === "ended" && (
        <p className={styles.notice}>
          {reason ? `Ended: ${reason}` : "Ended."} Earlier deliveries stay here.
        </p>
      )}
      {items.length === 0 ? (
        <p className={styles.notice} role="status">
          {feed.state === "arming"
            ? "Arming listeners…"
            : live
              ? "Waiting for the first match…"
              : "No deliveries."}
        </p>
      ) : (
        <ol className={styles.items} aria-label={`${feed.name} deliveries`}>
          {omitted > 0 && (
            <li className={styles.notice}>
              {omitted === 1
                ? "1 earlier delivery is not shown."
                : `${omitted} earlier deliveries are not shown.`}
            </li>
          )}
          {items.map((item) => (
            <FeedItemRow
              key={item.seq}
              chatId={chatId}
              feed={feed}
              item={item}
            />
          ))}
        </ol>
      )}
    </section>
  );
}
