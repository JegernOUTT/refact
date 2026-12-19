import classNames from "classnames";
import { Bot } from "lucide-react";
import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";

import {
  Badge,
  Button,
  EmptyState,
  ErrorState,
  LoadingState,
  Icon,
  SegmentedControl,
} from "../../components/ui";
import { useAppDispatch, useAppSelector } from "../../hooks";
import { receiveAgentRosterProjection } from "../../services/refact/backgroundAgents";
import {
  requestBusTopicReset,
  subscribeToBus,
} from "../../services/refact/eventBus/store";
import { hasUsableEngineEndpoint } from "../../services/refact/apiUrl";
import {
  activeBackgroundAgents,
  aggregateBackgroundAgentUsage,
  buildBackgroundAgentsTree,
  flattenBackgroundAgentTree,
  reconcileBackgroundAgents,
  selectMessagesById,
  selectThreadById,
  type AgentTreeNode as AgentTreeNodeModel,
} from "../Chat/Thread";
import type { ChatMessages } from "../../services/refact/types";
import {
  agentRecoveryRequested,
  agentRosterClosed,
  selectAgentRoster,
  selectAgentRosterSource,
  selectAgentsTimelineFilter,
  selectDisclosedAgentPool,
  selectAgentsPanelTab,
  tabChanged,
  timelineFilterChanged,
  type AgentRosterSource,
} from "./agentsPanelSlice";
import { formatCostUsd } from "./agentActivity";
import { buildAgentCommunication } from "./agentCommunication";
import { selectAgentDigestScope, useDigestCursor } from "./agentDigestCursor";
import { buildAgentDigest, buildAgentTimeline } from "./agentTimeline";
import { AgentCommunication } from "./AgentCommunication";
import { AgentDigest } from "./AgentDigest";
import { AgentTimeline } from "./AgentTimeline";
import { AgentTreeNode, type AgentReveal } from "./AgentTreeNode";
import {
  useAgentChatNavigation,
  useAgentRosterGuard,
} from "./useAgentRosterGuard";
import styles from "./AgentsPanel.module.css";

export type AgentsSectionProps = {
  chatId: string | null;
  onNavigate?: (chatId: string) => void;
};

const RELATIVE_TIME_TICK_MS = 60_000;
const NO_MESSAGES: ChatMessages = [];

function formatTokens(tokens: number): string {
  if (tokens < 1000) return `${tokens} tokens`;
  if (tokens < 1_000_000) {
    return `${(tokens / 1000).toFixed(tokens >= 10_000 ? 0 : 1)}k tokens`;
  }
  return `${(tokens / 1_000_000).toFixed(1)}M tokens`;
}

/** Wall clock for relative times; re-renders once a minute, never fetches. */
function useNow(): number {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    const timer = window.setInterval(
      () => setNow(Date.now()),
      RELATIVE_TIME_TICK_MS,
    );
    return () => window.clearInterval(timer);
  }, []);
  return now;
}

function findAgentPath(
  nodes: readonly AgentTreeNodeModel[],
  agentId: string,
): string[] | null {
  for (const node of nodes) {
    if (node.agent.agent_id === agentId) return [agentId];
    const nested = findAgentPath(node.children, agentId);
    if (nested) return [node.agent.agent_id, ...nested];
  }
  return null;
}

function AgentsSectionContents({
  chatId,
  source,
  onNavigate,
}: {
  chatId: string;
  source: AgentRosterSource;
  onNavigate?: (chatId: string) => void;
}) {
  const dispatch = useAppDispatch();
  const tab = useAppSelector(selectAgentsPanelTab);
  const timelineFilter = useAppSelector(selectAgentsTimelineFilter);
  const agentPool = useAppSelector(selectDisclosedAgentPool);
  const fetchedAgents = useAppSelector((state) =>
    selectAgentRoster(state, chatId),
  );
  const { denied, failure, transportStale } = useAppSelector(
    (state) => state.agentsPanel,
  );
  const ready = useAppSelector((state) =>
    hasUsableEngineEndpoint(state.config),
  );
  const busStatus = useAppSelector((state) => state.eventBus.status);
  const digestScope = useAppSelector(selectAgentDigestScope);
  const { cursor, persistent, markRead } = useDigestCursor(digestScope, chatId);
  const { store, isCurrent } = useAgentRosterGuard(chatId, source);
  const navigateToChat = useAgentChatNavigation(chatId, source, onNavigate);
  const now = useNow();
  // Only this chat's already-loaded transcript, read while the timeline is
  // shown; never another chat's thread and no extra fetch or subscription.
  const messages = useAppSelector((state) =>
    tab === "timeline" && selectThreadById(state, chatId)?.id === chatId
      ? selectMessagesById(state, chatId)
      : NO_MESSAGES,
  );
  const interest = useMemo(
    () => ({ topic: "agents.status", chat_id: chatId }),
    [chatId],
  );
  const [unavailable, setUnavailable] = useState(false);
  const [reveal, setReveal] = useState<AgentReveal | null>(null);
  const revealToken = useRef(0);

  useLayoutEffect(() => {
    if (!ready || denied) return;
    const unsubscribe = dispatch(
      subscribeToBus(interest, (frame) => {
        const result = dispatch(
          receiveAgentRosterProjection(source, chatId, frame),
        );
        if (result !== undefined) setUnavailable(result === "unavailable");
      }),
    );
    return () => {
      unsubscribe();
      dispatch(agentRosterClosed({ source, chatId }));
    };
  }, [dispatch, ready, denied, interest, source, chatId]);

  const isError =
    unavailable || busStatus === "failed" || busStatus === "reconnecting";
  const isFetching =
    ready && !failure && !isError && fetchedAgents === undefined;

  const combinedAgents = useMemo(
    () =>
      fetchedAgents !== undefined
        ? reconcileBackgroundAgents(agentPool, fetchedAgents)
        : {},
    [agentPool, fetchedAgents],
  );
  const tree = useMemo(
    () => buildBackgroundAgentsTree(combinedAgents, chatId),
    [combinedAgents, chatId],
  );
  const roster = useMemo(() => flattenBackgroundAgentTree(tree), [tree]);
  const activeAgents = useMemo(() => activeBackgroundAgents(roster), [roster]);
  const activeIds = useMemo(
    () => new Set(activeAgents.map((agent) => agent.agent_id)),
    [activeAgents],
  );
  const visibleTree = useMemo(() => {
    if (tab === "all") return tree;
    const filter = (nodes: typeof tree): typeof tree =>
      nodes.flatMap((node) => {
        const children = filter(node.children);
        return activeIds.has(node.agent.agent_id) || children.length > 0
          ? [{ ...node, children }]
          : [];
      });
    return filter(tree);
  }, [activeIds, tab, tree]);
  const visibleCount = flattenBackgroundAgentTree(visibleTree).length;
  const aggregate = aggregateBackgroundAgentUsage(roster);
  const cost = formatCostUsd(aggregate.costTotal);
  const milestones = useMemo(() => buildAgentTimeline(roster), [roster]);
  const digest = useMemo(
    () => buildAgentDigest(roster, milestones, cursor),
    [roster, milestones, cursor],
  );
  const rosterShown = fetchedAgents !== undefined;
  const communication = useMemo(
    () =>
      rosterShown ? buildAgentCommunication(messages, chatId, roster) : [],
    [rosterShown, messages, chatId, roster],
  );
  const stale = isError || transportStale;
  const showDigest =
    rosterShown && (digest.unseen.length > 0 || digest.waiting.length > 0);

  const handleMarkRead = () => {
    const watermark = digest.watermark;
    if (
      watermark === null ||
      stale ||
      !isCurrent() ||
      selectAgentDigestScope(store.getState()) !== digestScope
    )
      return;
    markRead(watermark);
  };

  const handleReveal = useCallback(
    (agentId: string) => {
      if (!isCurrent()) return;
      const path = findAgentPath(tree, agentId);
      if (!path) return;
      const nextTab =
        tab === "active" && activeIds.has(agentId) ? "active" : "all";
      if (tab !== nextTab) dispatch(tabChanged(nextTab));
      revealToken.current += 1;
      setReveal({ agentId, path, token: revealToken.current });
    },
    [activeIds, dispatch, isCurrent, tab, tree],
  );
  const handleRevealed = useCallback((token: number) => {
    setReveal((current) => (current?.token === token ? null : current));
  }, []);
  const openTimeline = useCallback(() => {
    if (isCurrent()) dispatch(tabChanged("timeline"));
  }, [dispatch, isCurrent]);

  return (
    <>
      <header className={styles.panelHeader}>
        <div className={styles.titleRow}>
          <div className={styles.panelTitle}>
            <Icon icon={Bot} size="sm" />
            <span>Agents</span>
            <Badge
              tone="accent"
              aria-label={`${aggregate.runningCount} running agents`}
            >
              {aggregate.runningCount}
            </Badge>
            {digest.waiting.length > 0 && (
              <Badge
                tone="warning"
                aria-label={`${digest.waiting.length} ${
                  digest.waiting.length === 1 ? "agent" : "agents"
                } waiting for you`}
                title="Waiting for your answer or approval"
              >
                {digest.waiting.length}
              </Badge>
            )}
          </div>
          <div
            className={styles.aggregateUsage}
            data-testid="agents-aggregate-usage"
            title={`${formatTokens(aggregate.tokensTotal)}${
              cost ? ` · ${cost}` : ""
            }`}
          >
            {formatTokens(aggregate.tokensTotal)}
            {cost ? ` · ${cost}` : ""}
          </div>
        </div>
        <SegmentedControl
          aria-label="Agents filter"
          className={styles.tabs}
          layout="content"
          name={`agents-tab-${chatId}`}
          options={[
            { value: "active", label: `Active (${activeAgents.length})` },
            {
              value: "all",
              label: `All (${roster.length})`,
            },
            { value: "timeline", label: "Timeline" },
          ]}
          size="sm"
          value={tab}
          onValueChange={(value) => {
            if (value === "active" || value === "all" || value === "timeline")
              dispatch(tabChanged(value));
          }}
        />
      </header>
      <div className={styles.panelBody}>
        {(isError || Boolean(failure) || !ready || transportStale) && (
          <ErrorState
            title="Could not refresh agents"
            description={
              Boolean(failure) || !ready
                ? "Agent data is hidden until access is revalidated for this connection and project."
                : fetchedAgents !== undefined
                  ? "Showing last known agent data, which may be out of date."
                  : "Agent data is unavailable. Retry to load this chat's agents."
            }
            retry={
              busStatus === "failed" ? undefined : (
                <Button
                  size="sm"
                  variant="soft"
                  disabled={isFetching || !ready}
                  onClick={() => {
                    if (denied) dispatch(agentRecoveryRequested());
                    else dispatch(requestBusTopicReset(interest));
                  }}
                >
                  Retry
                </Button>
              )
            }
          />
        )}
        {isFetching && <LoadingState label="Loading agents…" />}
        {showDigest && (
          <AgentDigest
            digest={digest}
            now={now}
            canMarkRead={!stale && digest.watermark !== null}
            persistent={persistent}
            onMarkRead={handleMarkRead}
            onReveal={handleReveal}
            onOpenTimeline={openTimeline}
          />
        )}
        {tab === "timeline" ? (
          rosterShown && (
            <>
              <AgentTimeline
                milestones={milestones}
                filter={timelineFilter}
                onFilterChange={(value) =>
                  dispatch(timelineFilterChanged(value))
                }
                cursor={cursor}
                now={now}
                onReveal={handleReveal}
                onOpenChat={navigateToChat}
              />
              <AgentCommunication
                entries={communication}
                now={now}
                onReveal={handleReveal}
                onOpenChat={navigateToChat}
              />
            </>
          )
        ) : visibleCount === 0 &&
          !isError &&
          !failure &&
          ready &&
          !isFetching ? (
          <EmptyState
            description={
              tab === "active"
                ? "No agents are running."
                : "No agents in this chat."
            }
            icon={Bot}
            title="No agents"
            variant="compact"
          />
        ) : visibleCount > 0 ? (
          <ul className={classNames(styles.tree, "rf-stagger")}>
            {visibleTree.map((node) => (
              <AgentTreeNode
                chatId={chatId}
                source={source}
                key={node.agent.agent_id}
                node={node}
                onNavigate={onNavigate}
                now={now}
                reveal={reveal}
                onRevealed={handleRevealed}
                unseenAgentIds={digest.unseenAgentIds}
              />
            ))}
          </ul>
        ) : null}
      </div>
    </>
  );
}

export function AgentsSection({ chatId, onNavigate }: AgentsSectionProps) {
  const source = useAppSelector(selectAgentRosterSource);
  return (
    <section aria-label="Agents" className={styles.panel}>
      {chatId === null ? (
        <div className={styles.panelBody}>
          <EmptyState
            icon={Bot}
            title="Open a chat to see its agents"
            variant="compact"
          />
        </div>
      ) : (
        <AgentsSectionContents
          key={JSON.stringify([chatId, source])}
          chatId={chatId}
          source={source}
          onNavigate={onNavigate}
        />
      )}
    </section>
  );
}
