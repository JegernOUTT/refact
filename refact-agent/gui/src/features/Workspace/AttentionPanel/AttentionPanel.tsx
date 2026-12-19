import { useEffect, useId, useRef, useState } from "react";
import { shallowEqual } from "react-redux";
import classNames from "classnames";
import {
  BellOff,
  BellRing,
  ExternalLink,
  Inbox,
  RefreshCw,
} from "lucide-react";
import {
  Badge,
  Button,
  EmptyState,
  ErrorState,
  IconButton,
  LoadingState,
} from "../../../components/ui";
import { useAppSelector } from "../../../hooks";
import { useGetAttentionQueueQuery } from "../../../services/refact/attention";
import {
  defaultDeadlineMs,
  isApprovalKind,
  isSaturated,
  rankedWaiting,
  silentDefaults,
  type AttentionDelivery,
  type AttentionEntry,
  type AttentionQueue,
} from "../../../services/refact/attentionTypes";
import { humanizeIdentifier } from "../../../utils/displayNames";
import {
  selectPendingQuestionSetsById,
  selectThreadById,
} from "../../Chat/Thread/selectors";
import { panelErrorDescription } from "../panelError";
import { usePanelScope } from "../usePanelScope";
import { formatAge, formatDuration, shortId, useNow } from "./attentionFormat";
import {
  followPromptRoute,
  promptStateInChat,
  resolvePromptRoutes,
  type PromptRoute,
} from "./attentionRouting";
import {
  queueFreshness,
  useAttentionNotifications,
  type AttentionAlerts,
  type QueueFreshness,
} from "./useAttentionNotifications";
import styles from "./AttentionPanel.module.css";

const routeKey = (delivery: AttentionDelivery) =>
  JSON.stringify([
    delivery.chat_id,
    delivery.tool_call_id,
    delivery.question_id,
    delivery.asked_at_ms,
  ]);

function MergedWaiters({ entry }: { entry: AttentionEntry }) {
  if (entry.merged_waiters.length === 0) return null;
  const count = entry.merged_waiters.length;
  return (
    <details className={styles.merged}>
      <summary>
        {count} duplicate{count === 1 ? "" : "s"} merged · one answer settles
        all {entry.waiters.length}
      </summary>
      <ul
        className={styles.mergedList}
        aria-label={`Deduped into ${entry.question_id}`}
      >
        <li>Asked by {entry.asked_by}</li>
        {entry.merged_waiters.map((waiter) => (
          <li key={waiter}>{waiter} was merged into this same question</li>
        ))}
      </ul>
    </details>
  );
}

type OpenStatus = {
  key: string;
  state: "opening" | "shown" | "missing";
};

const openStatusText: Record<OpenStatus["state"], string> = {
  opening: "Opening the chat that holds this question…",
  shown: "The question is open in its chat. Answer it there.",
  missing:
    "The chat was asked to open, but this question did not appear on screen. If the chat opened, answer the pending question there; if it did not, the dock says why.",
};

function PromptActions({
  entry,
  onOpenChat,
}: {
  entry: AttentionEntry;
  onOpenChat?: (chatId: string) => void;
}) {
  const reasonId = useId();
  const mounted = useRef(true);
  const [status, setStatus] = useState<OpenStatus>();
  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);
  const deliveries = entry.deliveries ?? [];
  const states = useAppSelector(
    (state) =>
      deliveries.map((delivery) =>
        promptStateInChat(
          selectThreadById(state, delivery.chat_id)
            ? selectPendingQuestionSetsById(state, delivery.chat_id)
            : undefined,
          delivery,
        ),
      ),
    shallowEqual,
  );
  const titles = useAppSelector(
    (state) =>
      deliveries.map(
        (delivery) =>
          selectThreadById(state, delivery.chat_id)?.title?.trim() ?? "",
      ),
    shallowEqual,
  );
  const routing = resolvePromptRoutes(entry, {
    canOpenChat: onOpenChat !== undefined,
    promptState: (delivery) =>
      states[deliveries.indexOf(delivery)] ?? "not_loaded",
  });
  const action = isApprovalKind(entry.kind)
    ? "Review approval"
    : "Open question";
  const open = (route: PromptRoute) => {
    if (!onOpenChat || route.disabledReason) return;
    const key = routeKey(route.delivery);
    setStatus({ key, state: "opening" });
    onOpenChat(route.delivery.chat_id);
    void followPromptRoute(route.delivery).then((found) => {
      if (!mounted.current) return;
      setStatus((current) =>
        current?.key === key
          ? { key, state: found ? "shown" : "missing" }
          : current,
      );
    });
  };
  if (routing.unavailable !== undefined)
    return (
      <div className={styles.actions}>
        <Button
          size="sm"
          variant="soft"
          leftIcon={ExternalLink}
          disabled
          aria-describedby={reasonId}
        >
          {action}
        </Button>
        <p id={reasonId} className={styles.muted}>
          {routing.unavailable}
        </p>
      </div>
    );
  return (
    <div className={styles.actions}>
      <ul className={styles.routes} aria-label="Where to answer">
        {routing.routes.map((route) => {
          const key = routeKey(route.delivery);
          const index = deliveries.indexOf(route.delivery);
          const title = titles[index] ?? "";
          const chat = title || `chat ${shortId(route.delivery.chat_id)}`;
          const describedBy = route.disabledReason
            ? `${reasonId}-${index}`
            : undefined;
          return (
            <li key={key} className={styles.route}>
              <Button
                size="sm"
                variant={route.disabledReason ? "soft" : "primary"}
                leftIcon={ExternalLink}
                disabled={route.disabledReason !== undefined}
                aria-describedby={describedBy}
                title={route.delivery.chat_id}
                onClick={() => open(route)}
              >
                {action}
                <span className={styles.routeChat}> in {chat}</span>
              </Button>
              {route.disabledReason && (
                <p id={describedBy} className={styles.muted}>
                  {route.disabledReason}
                </p>
              )}
            </li>
          );
        })}
      </ul>
      {status && (
        <p role="status" className={styles.muted}>
          {openStatusText[status.state]}
        </p>
      )}
    </div>
  );
}

function DefaultNotice({
  entry,
  queue,
  now,
}: {
  entry: AttentionEntry;
  queue: AttentionQueue;
  now: number;
}) {
  const deadline = defaultDeadlineMs(entry, queue);
  if (deadline === undefined) return null;
  return (
    <p className={styles.warning}>
      Defaults to &quot;{entry.default_answer}&quot;{" "}
      {deadline > now ? `in ${formatDuration(deadline - now)}` : "now"} if
      nobody answers.
    </p>
  );
}

function WaitingItem({
  entry,
  queue,
  now,
  focused,
  onOpenChat,
}: {
  entry: AttentionEntry;
  queue: AttentionQueue;
  now: number;
  focused: boolean;
  onOpenChat?: (chatId: string) => void;
}) {
  const textId = useId();
  const runs = entry.blocked_runs;
  return (
    <li
      className={classNames(styles.item, focused && styles.focused)}
      data-question-id={entry.question_id}
      aria-current={focused ? "true" : undefined}
      aria-labelledby={textId}
    >
      <div className={styles.heading}>
        <strong className="rf-wrap-anywhere">Rank {entry.rank}</strong>
        <span className={styles.badges}>
          {entry.irreversible && <Badge tone="danger">Irreversible</Badge>}
          <Badge tone={entry.priority === "blocking" ? "warning" : "muted"}>
            {humanizeIdentifier(entry.priority)}
          </Badge>
        </span>
      </div>
      <p className={styles.text} id={textId}>
        {entry.text}
      </p>
      <p className={styles.meta}>
        {humanizeIdentifier(entry.kind)} · blocks {runs} run
        {runs === 1 ? "" : "s"} · waiting {formatAge(entry.asked_at_ms, now)}
        {entry.presented ? "" : " · held for the next batch"}
      </p>
      <span className={styles.muted} aria-label={`Rank reason ${entry.rank}`}>
        {entry.rank_reason}
      </span>
      <MergedWaiters entry={entry} />
      <DefaultNotice entry={entry} queue={queue} now={now} />
      <PromptActions entry={entry} onOpenChat={onOpenChat} />
    </li>
  );
}

function SettledItem({
  entry,
  now,
  focused,
}: {
  entry: AttentionEntry;
  now: number;
  focused: boolean;
}) {
  const defaulted = entry.state === "defaulted";
  return (
    <li
      className={classNames(styles.item, focused && styles.focused)}
      data-question-id={entry.question_id}
      aria-current={focused ? "true" : undefined}
    >
      <div className={styles.heading}>
        <strong className="rf-wrap-anywhere">
          {humanizeIdentifier(entry.state)}
        </strong>
        <Badge tone={defaulted ? "warning" : "muted"}>
          {defaulted ? "Answered by timeout" : humanizeIdentifier(entry.state)}
        </Badge>
      </div>
      <p className={styles.text}>{entry.text}</p>
      <p className={styles.meta}>
        {humanizeIdentifier(entry.kind)}
        {entry.settled_at_ms !== undefined && entry.settled_at_ms !== null
          ? ` · settled ${formatAge(entry.settled_at_ms, now)} ago`
          : ""}
      </p>
      {defaulted && (
        <p className={styles.warning} role="status">
          Nobody answered in time. The documented default &quot;
          {entry.default_used}&quot; was applied without your consent.
        </p>
      )}
      <MergedWaiters entry={entry} />
    </li>
  );
}

function SilentDefaultNotice({ queue }: { queue: AttentionQueue }) {
  const defaults = silentDefaults(queue);
  if (defaults.length === 0) return null;
  return (
    <p role="status" aria-label="Silent defaults" className={styles.warning}>
      {defaults.length} question{defaults.length === 1 ? "" : "s"} timed out
      into a default instead of being answered.
    </p>
  );
}

export type AttentionPanelProps = {
  /** Opens a chat through the authorized internal link navigation. */
  onOpenChat?: (chatId: string) => void;
  /** A question to bring into view, from a supervision request. */
  focusQuestionId?: string;
};

export function AttentionPanel({
  onOpenChat,
  focusQuestionId,
}: AttentionPanelProps = {}) {
  const endpoint = usePanelScope();
  // Alerts outlive a change of chat or model in this tab, so they are owned
  // here rather than by the per-scope contents below.
  const projection = useGetAttentionQueueQuery({ endpoint });
  const { currentData, error, isFetching } = projection;
  const busStatus = useAppSelector((state) => state.eventBus.status);
  const freshness = queueFreshness(busStatus, isFetching);
  const alerts = useAttentionNotifications({
    queue: currentData,
    error,
    freshness,
  });
  return (
    <AttentionContents
      key={endpoint}
      projection={projection}
      onOpenChat={onOpenChat}
      focusQuestionId={focusQuestionId}
      alerts={alerts}
      freshness={freshness}
    />
  );
}

const freshnessLabel: Record<QueueFreshness, string> = {
  live: "Live",
  refreshing: "Refreshing",
  stale: "Stale",
};

const freshnessText: Record<QueueFreshness, string> = {
  live: "Updates arrive as soon as the engine changes the queue.",
  refreshing: "Showing the current snapshot until the new one arrives.",
  stale:
    "This client is not connected. This is the last snapshot it received; answers and new decisions from elsewhere appear once it reconnects.",
};

function alertText(alerts: AttentionAlerts, freshness: QueueFreshness) {
  if (alerts.permission === "unsupported")
    return "Desktop alerts are not available in this window.";
  if (alerts.permission === "denied")
    return "Desktop alerts are blocked for this site. Allow notifications in the browser's site settings, then turn them on here.";
  if (!alerts.enabled)
    return "Desktop alerts are off. When on, only this device is alerted, while this tab is in the background and Attention stays open.";
  if (freshness === "stale")
    return "Desktop alerts are on for this device, paused while the queue is stale.";
  const last =
    alerts.lastAlertCount === undefined
      ? ""
      : ` The last alert covered ${alerts.lastAlertCount} new decision${
          alerts.lastAlertCount === 1 ? "" : "s"
        }.`;
  return `Desktop alerts are on for this device only, while this tab is in the background and Attention stays open. They show counts, never question text or names.${last}`;
}

function SupervisionScope({
  alerts,
  freshness,
}: {
  alerts: AttentionAlerts;
  freshness: QueueFreshness;
}) {
  const offerable =
    alerts.permission === "default" || alerts.permission === "granted";
  return (
    <section className={styles.scope} aria-label="Supervision scope">
      <p className={styles.scopeRow} data-freshness={freshness}>
        <Badge
          tone={
            freshness === "stale"
              ? "warning"
              : freshness === "live"
                ? "success"
                : "muted"
          }
        >
          {freshnessLabel[freshness]}
        </Badge>
        <span>{freshnessText[freshness]}</span>
      </p>
      <p className={styles.scopeRow}>
        <Badge tone="muted">Server-wide queue</Badge>
        <span>
          Every client connected to this project sees these decisions; an answer
          from any of them settles it for all.
        </span>
      </p>
      <div className={styles.scopeRow}>
        <Badge tone={alerts.enabled ? "accent" : "muted"}>
          Alerts: this device
        </Badge>
        <span>{alertText(alerts, freshness)}</span>
        {alerts.enabled ? (
          <Button
            size="sm"
            variant="ghost"
            leftIcon={BellOff}
            onClick={alerts.disable}
          >
            Turn off desktop alerts
          </Button>
        ) : (
          offerable && (
            <Button
              size="sm"
              variant="soft"
              leftIcon={BellRing}
              loading={alerts.requesting}
              disabled={alerts.requesting}
              onClick={() => void alerts.enable()}
            >
              Turn on desktop alerts
            </Button>
          )
        )}
      </div>
      {alerts.failure !== undefined && (
        <p className={styles.warning} role="status">
          {alerts.failure}
        </p>
      )}
      {alerts.returned && (
        <p className={styles.muted} role="status">
          Opened from a desktop alert. Nothing was answered: open a question
          below to answer it in the chat that asked.
        </p>
      )}
    </section>
  );
}

function FocusNotice({
  queue,
  focusQuestionId,
}: {
  queue: AttentionQueue;
  focusQuestionId?: string;
}) {
  if (focusQuestionId === undefined) return null;
  const held = [...queue.waiting, ...queue.settled].some(
    (entry) => entry.question_id === focusQuestionId,
  );
  if (held) return null;
  return (
    <p role="status" className={styles.warning}>
      The requested question is no longer in the attention queue.
    </p>
  );
}

function AttentionContents({
  projection,
  onOpenChat,
  focusQuestionId,
  alerts,
  freshness,
}: {
  projection: ReturnType<typeof useGetAttentionQueueQuery>;
  alerts: AttentionAlerts;
  freshness: QueueFreshness;
} & AttentionPanelProps) {
  const {
    currentData: queue,
    isFetching,
    isLoading,
    error,
    refetch,
  } = projection;
  const now = useNow();
  const body = useRef<HTMLDivElement>(null);
  const focusPresent =
    focusQuestionId !== undefined &&
    queue !== undefined &&
    [...queue.waiting, ...queue.settled].some(
      (entry) => entry.question_id === focusQuestionId,
    );
  useEffect(() => {
    if (!focusPresent) return;
    const item = Array.from(
      body.current?.querySelectorAll<HTMLElement>("[data-question-id]") ?? [],
    ).find((node) => node.dataset.questionId === focusQuestionId);
    item?.scrollIntoView({ block: "nearest" });
  }, [focusPresent, focusQuestionId]);
  const waiting = queue ? rankedWaiting(queue) : [];
  return (
    <section className={styles.panel} aria-label="Attention queue">
      <header className={styles.heading}>
        <h2>Attention</h2>
        <IconButton
          aria-label="Refresh attention queue"
          icon={RefreshCw}
          variant="ghost"
          size="sm"
          onClick={refetch}
          disabled={isFetching}
        />
      </header>
      <p className={styles.muted}>
        What is waiting on you, ranked by the work stalled behind it. Open a
        question to answer it in the chat that asked.
      </p>
      {error !== undefined || (!isLoading && !queue) ? (
        <ErrorState
          title="Attention queue unavailable"
          description={panelErrorDescription(error)}
          retry={<Button onClick={refetch}>Refresh</Button>}
        />
      ) : !queue ? (
        <LoadingState label="Loading attention queue" />
      ) : (
        <>
          <p role="status" className={styles.summary}>
            <strong>{waiting.length} waiting</strong> of {queue.cap} allowed
            {isSaturated(queue)
              ? " · saturated, new low-priority questions are refused"
              : ""}
          </p>
          <SupervisionScope alerts={alerts} freshness={freshness} />
          <SilentDefaultNotice queue={queue} />
          <FocusNotice queue={queue} focusQuestionId={focusQuestionId} />
          <div className={styles.body} ref={body}>
            {waiting.length === 0 ? (
              <EmptyState
                icon={Inbox}
                title="Nothing is waiting on you"
                description="No question is currently queued for your attention."
                variant="compact"
              />
            ) : (
              <ul className={styles.list} aria-label="Waiting questions">
                {waiting.map((entry) => (
                  <WaitingItem
                    key={entry.question_id}
                    entry={entry}
                    queue={queue}
                    now={now}
                    focused={entry.question_id === focusQuestionId}
                    onOpenChat={onOpenChat}
                  />
                ))}
              </ul>
            )}
            {queue.settled.length > 0 && (
              <section aria-label="Settled without you">
                <div className={styles.heading}>
                  <strong>Settled</strong>
                  <Badge tone={queue.silent_defaults > 0 ? "warning" : "muted"}>
                    {queue.silent_defaults} defaulted
                  </Badge>
                </div>
                <ul className={styles.list}>
                  {queue.settled.map((entry) => (
                    <SettledItem
                      key={entry.question_id}
                      entry={entry}
                      now={now}
                      focused={entry.question_id === focusQuestionId}
                    />
                  ))}
                </ul>
              </section>
            )}
          </div>
        </>
      )}
    </section>
  );
}
