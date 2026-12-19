import React, { useCallback, useMemo, useSyncExternalStore } from "react";
import { Bell, Bot, Workflow } from "lucide-react";
import { useAppDispatch } from "../../hooks/useAppDispatch";
import { useAppSelector } from "../../hooks/useAppSelector";
import {
  flattenBackgroundAgentTree,
  selectBackgroundAgentsTree,
  selectIsCompanionChat,
} from "../../features/Chat/Thread/selectors";
import {
  setDockOpen,
  setDockSection,
} from "../../features/Workspace/workspaceSlice";
import {
  canSubscribe,
  watchEventBusAccount,
} from "../../services/refact/eventBus/account";
import { parseAttentionQueue } from "../../services/refact/attentionTypes";
import { useCoordinationProjection } from "../../services/refact/work";
import { Icon } from "../ui";
import { visibleText } from "./ToolCard/safeText";
import {
  agentCountLabel,
  attentionDescription,
  glanceDescription,
  glanceParts,
  isGlanceRelevant,
  summarizeAgents,
  summarizeAttention,
} from "./agentGlance";
import {
  openSupervision,
  type SupervisionView,
} from "../../features/Workspace/WorkPanel/supervisionNavigation";
import styles from "./AgentGlanceStrip.module.css";

const ATTENTION_INTEREST = { topic: "attention" };

function useCanSubscribe(topic: "attention" | "work.overview"): boolean {
  return useSyncExternalStore(
    watchEventBusAccount,
    () => canSubscribe(topic),
    () => canSubscribe(topic),
  );
}

/**
 * A one-row glance at the agents this chat started and the questions waiting
 * on the reader, with direct routes into supervision. It renders nothing
 * until there is agent work or a waiting question.
 */
export const AgentGlanceStrip: React.FC<{ chatId: string }> = ({ chatId }) => {
  const dispatch = useAppDispatch();
  const companion = useAppSelector((state) =>
    selectIsCompanionChat(state, chatId),
  );
  const tree = useAppSelector((state) =>
    selectBackgroundAgentsTree(state, chatId),
  );
  const glance = useMemo(
    () => summarizeAgents(flattenBackgroundAgentTree(tree)),
    [tree],
  );
  // Coordination topics are operator scoped. Members never subscribe, and the
  // routes into project supervision only appear where the panel can load.
  const attentionAllowed = useCanSubscribe("attention") && !companion;
  const workAllowed = useCanSubscribe("work.overview") && !companion;
  const queue = useCoordinationProjection(
    attentionAllowed ? ATTENTION_INTEREST : undefined,
    parseAttentionQueue,
  );
  const attention = useMemo(
    () => (queue.data ? summarizeAttention(queue.data) : null),
    [queue.data],
  );

  const open = useCallback(
    (view: SupervisionView) => {
      dispatch(setDockSection("agents"));
      dispatch(setDockOpen(true));
      openSupervision(view);
    },
    [dispatch],
  );

  if (companion || !isGlanceRelevant(glance, attention)) return null;

  const parts = glanceParts(glance);
  const description = glanceDescription(glance);
  const waiting = attention?.waiting ?? 0;
  const tone =
    glance.needsYou > 0 || waiting > 0
      ? "attention"
      : glance.failed > 0 ||
          glance.review > 0 ||
          (attention?.defaulted ?? 0) > 0
        ? "issue"
        : glance.working > 0
          ? "active"
          : "settled";
  const latest = glance.latest;
  const attentionLabel = attention
    ? `Attention: ${attentionDescription(attention)}`
    : "Attention";

  return (
    <section
      aria-label="Agent activity"
      className={styles.strip}
      data-testid="agent-glance-strip"
      data-tone={tone}
    >
      {glance.total > 0 ? (
        <button
          type="button"
          className={styles.summary}
          data-testid="agent-glance-summary"
          aria-label={`${description}. Open agent supervision`}
          title={description}
          onClick={() => open("agents")}
        >
          <Icon
            icon={Bot}
            size="sm"
            tone={tone === "attention" ? "warning" : "muted"}
          />
          <span className={styles.total}>{agentCountLabel(glance.total)}</span>
          {parts.map((part) => (
            <span
              key={part.kind}
              className={styles.part}
              data-kind={part.kind}
              data-count={part.count}
              data-testid={`agent-glance-${part.kind}`}
            >
              <span className={styles.count}>{part.count}</span>
              <span className={styles.partLabel}> {part.label}</span>
            </span>
          ))}
          {latest ? (
            <span
              className={styles.activity}
              data-testid="agent-glance-activity"
            >
              <bdi>{visibleText(latest.title)}</bdi>
              {latest.detail ? ` · ${visibleText(latest.detail)}` : null}
            </span>
          ) : null}
        </button>
      ) : (
        <span className={styles.summary} data-testid="agent-glance-summary">
          <Icon icon={Bell} size="sm" tone="warning" />
          <span className={styles.total}>
            {waiting} {waiting === 1 ? "question" : "questions"} waiting
          </span>
        </span>
      )}
      <span className={styles.actions}>
        {attentionAllowed && !queue.isError ? (
          <button
            type="button"
            className={styles.action}
            data-testid="agent-glance-attention"
            data-count={waiting}
            aria-label={`${attentionLabel}. Open attention inbox`}
            title={attentionLabel}
            onClick={() => open("attention")}
          >
            <Icon
              icon={Bell}
              size="sm"
              tone={waiting > 0 ? "warning" : "muted"}
            />
            <span className={styles.actionLabel}>Attention</span>
            {waiting > 0 ? (
              <span className={styles.badge}>{waiting}</span>
            ) : null}
          </button>
        ) : null}
        {workAllowed ? (
          <button
            type="button"
            className={styles.action}
            data-testid="agent-glance-project"
            aria-label="Open project work supervision"
            title="Project work"
            onClick={() => open("work")}
          >
            <Icon icon={Workflow} size="sm" tone="muted" />
            <span className={styles.actionLabel}>Project</span>
          </button>
        ) : null}
      </span>
    </section>
  );
};

AgentGlanceStrip.displayName = "AgentGlanceStrip";
