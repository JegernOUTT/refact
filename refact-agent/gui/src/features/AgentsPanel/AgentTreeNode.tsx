import classNames from "classnames";
import {
  Check,
  ChevronRight,
  CircleStop,
  Copy,
  MessageSquare,
  Send,
} from "lucide-react";
import { useEffect, useId, useRef, useState, type ReactNode } from "react";

import {
  Badge,
  Button,
  IconButton,
  Popover,
  StatusDot,
  Tooltip,
  type StatusDotStatus,
} from "../../components/ui";
import {
  COLLAPSE_ANIMATION_MS,
  useDelayedUnmount,
} from "../../components/shared/useDelayedUnmount";
import { useCopyToClipboard } from "../../hooks";
import {
  useCancelBackgroundAgentMutation,
  useMessageBackgroundAgentMutation,
  type BackgroundAgentSummary,
} from "../../services/refact";
import type { AgentTreeNode as AgentTreeNodeModel } from "../Chat/Thread";
import { useAppDispatch } from "../../hooks/useAppDispatch";
import { setError } from "../Errors/errorsSlice";
import { setInformation } from "../Errors/informationSlice";
import { backgroundAgentErrorText } from "../../services/refact/backgroundAgentErrors";
import {
  firstLine,
  formatCostUsd,
  formatRelativeTime,
  formatTokenCount,
  isTerminalAgent,
  parseRecordedTime,
  summarizeAgent,
  type AgentTone,
  type EvidenceBasis,
} from "./agentActivity";
import { type AgentRosterSource } from "./agentsPanelSlice";
import {
  useAgentChatNavigation,
  useAgentRosterGuard,
} from "./useAgentRosterGuard";
import styles from "./AgentsPanel.module.css";

/** A request to expand `path` (root first) and focus its last agent. */
export type AgentReveal = {
  agentId: string;
  path: readonly string[];
  token: number;
};

export type AgentTreeNodeProps = {
  chatId: string;
  source: AgentRosterSource;
  node: AgentTreeNodeModel;
  depth?: number;
  onNavigate?: (chatId: string) => void;
  /** Clock used for relative times; omit to hide them. */
  now?: number;
  reveal?: AgentReveal | null;
  onRevealed?: (token: number) => void;
  /** Agents with milestones newer than the chat's last-seen cursor. */
  unseenAgentIds?: ReadonlySet<string>;
};

const MAX_COLLAPSED_EVIDENCE = 3;

const STATUS_DOT: Record<BackgroundAgentSummary["status"], StatusDotStatus> = {
  queued: "idle",
  running: "running",
  waiting_for_approval: "warning",
  completed: "success",
  failed: "error",
  cancelled: "idle",
  interrupted: "warning",
};

export function BasisTag({ basis }: { basis: EvidenceBasis }) {
  return (
    <span
      className={styles.basisTag}
      data-basis={basis}
      title={
        basis === "reported"
          ? "Reported by the agent; not verified by the engine"
          : "Recorded by the engine"
      }
    >
      {basis === "reported" ? "Reported" : "Observed"}
    </span>
  );
}

function DetailBlock({
  label,
  basis,
  tone,
  children,
}: {
  label: string;
  basis?: EvidenceBasis;
  tone?: AgentTone;
  children: ReactNode;
}) {
  return (
    <section className={styles.detailBlock} aria-label={label}>
      <div className={styles.detailLabel} data-tone={tone}>
        <span>{label}</span>
        {basis && <BasisTag basis={basis} />}
      </div>
      {children}
    </section>
  );
}

function detailFiles(agent: BackgroundAgentSummary): string[] {
  return [...new Set([...agent.edited_files, ...agent.target_files])];
}

function relativeAnchor(
  agent: BackgroundAgentSummary,
): { at: number; iso: string; prefix: string } | null {
  if (isTerminalAgent(agent)) {
    const finished = parseRecordedTime(agent.finished_at);
    if (finished !== null && agent.finished_at)
      return { at: finished, iso: agent.finished_at, prefix: "Finished" };
  }
  const active = parseRecordedTime(agent.last_activity);
  if (active !== null && agent.last_activity)
    return { at: active, iso: agent.last_activity, prefix: "Last active" };
  return null;
}

export function AgentTreeNode({
  chatId,
  source,
  node,
  depth = 0,
  onNavigate,
  now,
  reveal = null,
  onRevealed,
  unseenAgentIds,
}: AgentTreeNodeProps) {
  const { agent, children } = node;
  const dispatch = useAppDispatch();
  const { store, isCurrent, isSourceCurrent } = useAgentRosterGuard(
    chatId,
    source,
  );
  const navigateToChat = useAgentChatNavigation(chatId, source, onNavigate);
  const copyToClipboard = useCopyToClipboard();
  const [expanded, setExpanded] = useState(false);
  const [messageOpen, setMessageOpen] = useState(false);
  const [message, setMessage] = useState("");
  const [copied, setCopied] = useState<"id" | "branch" | null>(null);
  const [revealed, setRevealed] = useState(false);
  const rowRef = useRef<HTMLDivElement>(null);
  const detailsId = useId();
  const messageId = useId();
  const [cancelAgent, cancelState] = useCancelBackgroundAgentMutation();
  const [messageAgent, messageState] = useMessageBackgroundAgentMutation();
  const terminal = isTerminalAgent(agent);
  const hasChildren = children.length > 0;
  const summary = summarizeAgent(agent);
  const { headline, blocker, activity, usage } = summary;
  const files = detailFiles(agent);
  const questions = agent.questions ?? [];
  const cost = formatCostUsd(usage.costUsd);
  const hasDetails = [
    hasChildren,
    agent.progress,
    agent.goal_summary,
    agent.error,
    agent.result_summary,
    agent.diff_summary,
    agent.conflict_summary,
    files.length,
    questions.length,
    agent.worktree_branch,
    agent.merge_status,
    agent.started_at,
    agent.finished_at,
    agent.last_activity,
    activity,
    summary.evidence.length,
    usage.model,
    usage.tokens,
    cost,
  ].some(Boolean);
  const title = summary.title;
  const rawTitle = agent.title || agent.agent_id;
  const showMessageForm = messageOpen && !terminal;
  const unseen = unseenAgentIds?.has(agent.agent_id) ?? false;
  const outcome = terminal ? summary.reportedResult : summary.reportedProgress;
  const collapsedEvidence = summary.evidence
    .filter(
      (fact) =>
        fact.basis === "observed" &&
        !(fact.key === "questions" && blocker?.kind === "question") &&
        !(
          fact.key === "steps" && headline.detail === `step ${agent.step_count}`
        ),
    )
    .slice(0, MAX_COLLAPSED_EVIDENCE);
  const anchor = relativeAnchor(agent);

  const expandedMotion = useDelayedUnmount(expanded, COLLAPSE_ANIMATION_MS);
  const messageMotion = useDelayedUnmount(
    showMessageForm,
    COLLAPSE_ANIMATION_MS,
  );
  const renderDetails = expanded || expandedMotion.shouldRender;
  const renderMessageForm = showMessageForm || messageMotion.shouldRender;

  const revealIndex = reveal ? reveal.path.indexOf(agent.agent_id) : -1;
  useEffect(() => {
    if (!reveal || revealIndex === -1) return;
    if (revealIndex < reveal.path.length - 1) {
      setExpanded(true);
      return;
    }
    const row = rowRef.current;
    if (row) {
      if (typeof row.scrollIntoView === "function")
        row.scrollIntoView({ block: "nearest" });
      row.focus({ preventScroll: true });
    }
    setRevealed(true);
    onRevealed?.(reveal.token);
  }, [reveal, revealIndex, onRevealed]);

  const handleCopy = (target: "id" | "branch", value: string) => {
    if (!isCurrent()) return;
    copyToClipboard(value);
    setCopied(target);
    window.setTimeout(() => setCopied(null), 1600);
    dispatch(
      setInformation(`${target === "id" ? "Agent ID" : "Branch"} copied.`),
    );
  };

  const handleCancel = async () => {
    if (!isCurrent() || cancelState.isLoading) return;
    try {
      await cancelAgent({
        agentId: agent.agent_id,
        chatId,
        source,
        subtree: true,
      }).unwrap();
      if (!isCurrent()) return;
      dispatch(
        setInformation("Cancellation requested for this agent subtree."),
      );
    } catch (error) {
      if (isSourceCurrent())
        dispatch(
          setError(
            backgroundAgentErrorText(error, store.getState().config.apiKey),
          ),
        );
    }
  };

  const handleMessage = async () => {
    const text = message.trim();
    if (!isCurrent() || !text || messageState.isLoading) return;
    try {
      await messageAgent({
        agentId: agent.agent_id,
        chatId,
        source,
        text,
      }).unwrap();
      if (!isCurrent()) return;
      setMessage("");
      setMessageOpen(false);
      dispatch(setInformation("Message accepted for delivery to agent."));
    } catch (error) {
      if (isSourceCurrent())
        dispatch(
          setError(
            backgroundAgentErrorText(error, store.getState().config.apiKey),
          ),
        );
    }
  };

  return (
    <li className={classNames(styles.node, "rf-enter-rise")} data-depth={depth}>
      <div
        ref={rowRef}
        className={styles.nodeRow}
        data-testid={`agent-row-${agent.agent_id}`}
        data-revealed={revealed || undefined}
        tabIndex={-1}
        onBlur={(event) => {
          if (
            revealed &&
            !(
              event.relatedTarget instanceof Node &&
              event.currentTarget.contains(event.relatedTarget)
            )
          )
            setRevealed(false);
        }}
      >
        <div className={styles.titleLine}>
          <StatusDot
            aria-hidden="true"
            pulse={!terminal && agent.status === "running"}
            size="small"
            status={STATUS_DOT[agent.status]}
          />
          <button
            type="button"
            className={styles.nodeTitle}
            disabled={!agent.child_chat_id}
            title={rawTitle}
            onClick={() => navigateToChat(agent.child_chat_id)}
          >
            {title}
          </button>
          <div className={styles.nodeActions}>
            {!terminal && (
              <Tooltip content="Send message">
                <IconButton
                  aria-expanded={messageOpen}
                  aria-controls={messageId}
                  aria-label={`Message ${rawTitle}`}
                  icon={MessageSquare}
                  size="sm"
                  variant="plain"
                  onClick={(event) => {
                    event.stopPropagation();
                    setMessageOpen((value) => !value);
                  }}
                />
              </Tooltip>
            )}
            <Tooltip content={copied === "id" ? "Copied" : "Copy agent ID"}>
              <IconButton
                aria-label="Copy agent ID"
                icon={copied === "id" ? Check : Copy}
                size="sm"
                variant="plain"
                onClick={(event) => {
                  event.stopPropagation();
                  handleCopy("id", agent.agent_id);
                }}
              />
            </Tooltip>
            {agent.worktree_branch && (
              <Tooltip content={copied === "branch" ? "Copied" : "Copy branch"}>
                <IconButton
                  aria-label="Copy branch"
                  icon={copied === "branch" ? Check : Copy}
                  size="sm"
                  variant="plain"
                  onClick={(event) => {
                    event.stopPropagation();
                    handleCopy("branch", agent.worktree_branch ?? "");
                  }}
                />
              </Tooltip>
            )}
            {!terminal && (
              <Popover>
                <Popover.Trigger asChild>
                  <IconButton
                    aria-label={`Cancel ${rawTitle}`}
                    disabled={cancelState.isLoading}
                    icon={CircleStop}
                    onClick={(event) => event.stopPropagation()}
                    size="sm"
                    variant="danger"
                  />
                </Popover.Trigger>
                <Popover.Content maxWidth="280px">
                  <div className={styles.confirmPopover}>
                    <strong>Cancel this agent subtree?</strong>
                    <span>Running child agents will be cancelled too.</span>
                    <div className={styles.confirmActions}>
                      <Popover.Close asChild>
                        <Button size="sm" variant="soft">
                          Keep running
                        </Button>
                      </Popover.Close>
                      <Popover.Close asChild>
                        <Button
                          size="sm"
                          variant="danger"
                          onClick={() => void handleCancel()}
                        >
                          Cancel subtree
                        </Button>
                      </Popover.Close>
                    </div>
                  </div>
                </Popover.Content>
              </Popover>
            )}
          </div>
        </div>
        <div
          className={styles.stateLine}
          data-testid={`agent-state-${agent.agent_id}`}
        >
          <span className={styles.stateLabel} data-tone={headline.tone}>
            {headline.label}
          </span>
          {headline.detail && (
            <span
              className={styles.stateDetail}
              title={headline.title ?? headline.detail}
            >
              {headline.detail}
            </span>
          )}
        </div>
        {outcome && (
          <div className={styles.outcomeLine}>
            <BasisTag basis="reported" />
            <span className={styles.outcomeText} title={outcome}>
              {firstLine(outcome) ?? outcome}
            </span>
          </div>
        )}
        <div className={styles.metaLine}>
          {unseen && (
            <Badge
              className={styles.metaChip}
              size="xs"
              tone="accent"
              title="New since you last marked agents read"
            >
              New
            </Badge>
          )}
          {collapsedEvidence.map((fact) => (
            <Badge
              key={fact.key}
              className={styles.metaChip}
              size="xs"
              tone={fact.tone}
              title={[fact.label, fact.title].filter(Boolean).join(": ")}
            >
              {fact.value}
            </Badge>
          ))}
          {anchor && now !== undefined && (
            <time
              className={styles.relativeTime}
              dateTime={anchor.iso}
              title={`${anchor.prefix} ${new Date(anchor.at).toLocaleString()}`}
            >
              {formatRelativeTime(anchor.at, now)}
            </time>
          )}
          {hasDetails && (
            <button
              type="button"
              aria-expanded={expanded}
              aria-controls={detailsId}
              aria-label={`${expanded ? "Collapse" : "Expand"} ${rawTitle}`}
              className={styles.expandChip}
              onClick={(event) => {
                event.stopPropagation();
                setExpanded((value) => !value);
              }}
            >
              <ChevronRight
                aria-hidden="true"
                className={styles.expandChevron}
                size={12}
              />
              {hasChildren ? `${children.length} agents` : "Details"}
            </button>
          )}
        </div>
      </div>
      {renderMessageForm && (
        <div
          id={messageId}
          className="rf-expand-grid"
          data-open={messageMotion.isAnimatingOpen}
          aria-hidden={!showMessageForm}
          {...(!showMessageForm ? { inert: "" } : {})}
        >
          <div>
            <form
              className={styles.messageForm}
              onSubmit={(event) => {
                event.preventDefault();
                void handleMessage();
              }}
            >
              <input
                aria-label={`Message for ${rawTitle}`}
                autoFocus
                className={styles.messageInput}
                placeholder="Send a message"
                value={message}
                onChange={(event) => setMessage(event.target.value)}
              />
              <IconButton
                aria-label="Send message"
                disabled={!message.trim()}
                icon={Send}
                loading={messageState.isLoading}
                size="sm"
                type="submit"
                variant="primary"
              />
            </form>
          </div>
        </div>
      )}
      {renderDetails && (
        <div
          id={detailsId}
          className="rf-expand-grid"
          data-open={expandedMotion.isAnimatingOpen}
          aria-hidden={!expanded}
          {...(!expanded ? { inert: "" } : {})}
        >
          <div>
            <div
              className={styles.nodeDetails}
              data-testid={`agent-details-${agent.agent_id}`}
            >
              {agent.goal_summary && (
                <DetailBlock label="Goal">
                  <p>{agent.goal_summary}</p>
                </DetailBlock>
              )}
              {blocker?.detail && (
                <DetailBlock label={blocker.label} tone={blocker.tone}>
                  <p
                    className={classNames(
                      (blocker.kind === "failed" || blocker.kind === "error") &&
                        styles.errorSummary,
                    )}
                  >
                    {blocker.detail}
                  </p>
                </DetailBlock>
              )}
              {activity && (
                <DetailBlock label="Now">
                  <p>
                    {[activity.label, activity.fullDetail]
                      .filter(Boolean)
                      .join(" · ")}
                  </p>
                  <code className={styles.rawTool} title="Raw tool call">
                    {activity.raw}
                  </code>
                </DetailBlock>
              )}
              {summary.reportedProgress && (
                <DetailBlock label="Progress" basis="reported">
                  <p>{summary.reportedProgress}</p>
                </DetailBlock>
              )}
              {summary.reportedResult && (
                <DetailBlock label="Result" basis="reported">
                  <p>{summary.reportedResult}</p>
                </DetailBlock>
              )}
              {agent.error && blocker?.detail !== agent.error.trim() && (
                <DetailBlock label="Error" basis="observed" tone="danger">
                  <p className={styles.errorSummary}>{agent.error}</p>
                </DetailBlock>
              )}
              {summary.evidence.length > 0 && (
                <DetailBlock label="Evidence">
                  <ul className={styles.evidenceList}>
                    {summary.evidence.map((fact) => (
                      <li key={fact.key} title={fact.title}>
                        <BasisTag basis={fact.basis} />
                        <span className={styles.evidenceLabel}>
                          {fact.label}
                        </span>
                        <span data-tone={fact.tone}>{fact.value}</span>
                      </li>
                    ))}
                  </ul>
                </DetailBlock>
              )}
              {agent.diff_summary && (
                <DetailBlock label="Diff" basis="observed">
                  <pre className={styles.diffStat}>{agent.diff_summary}</pre>
                </DetailBlock>
              )}
              {agent.conflict_summary &&
                blocker?.detail !== agent.conflict_summary.trim() && (
                  <DetailBlock label="Conflicts" basis="observed" tone="danger">
                    <p>{agent.conflict_summary}</p>
                  </DetailBlock>
                )}
              {files.length > 0 && (
                <div className={styles.fileList}>
                  {files.map((file) => (
                    <Badge key={file} tone="muted" title={file}>
                      {file}
                    </Badge>
                  ))}
                </div>
              )}
              {agent.worktree_branch && (
                <div className={styles.branchRow}>
                  <span>{agent.worktree_branch}</span>
                </div>
              )}
              {(agent.started_at ??
                agent.finished_at ??
                agent.last_activity) && (
                <div className={styles.timestamps}>
                  {agent.started_at && (
                    <span>
                      Started {new Date(agent.started_at).toLocaleString()}
                    </span>
                  )}
                  {agent.last_activity && (
                    <span>
                      Active {new Date(agent.last_activity).toLocaleString()}
                    </span>
                  )}
                  {agent.finished_at && (
                    <span>
                      Finished {new Date(agent.finished_at).toLocaleString()}
                    </span>
                  )}
                </div>
              )}
              {questions.length > 0 && (
                <div className={styles.questions}>
                  {questions.map((question) => (
                    <div key={question.id} className={styles.question}>
                      <span>{question.text}</span>
                      <span>{question.answer ?? "Awaiting answer"}</span>
                    </div>
                  ))}
                </div>
              )}
              {(usage.model ?? usage.tokens ?? cost) && (
                <div className={styles.usageRow} aria-label="Usage">
                  {usage.model && (
                    <span className={styles.usageModel} title={usage.model}>
                      {usage.model}
                    </span>
                  )}
                  {usage.tokens !== null && (
                    <span>{formatTokenCount(usage.tokens)} tokens</span>
                  )}
                  {cost && <span>{cost}</span>}
                </div>
              )}
            </div>
            {hasChildren && (
              <ul className={classNames(styles.children, "rf-stagger")}>
                {children.map((child) => (
                  <AgentTreeNode
                    chatId={chatId}
                    source={source}
                    key={child.agent.agent_id}
                    depth={depth + 1}
                    node={child}
                    onNavigate={onNavigate}
                    now={now}
                    reveal={reveal}
                    onRevealed={onRevealed}
                    unseenAgentIds={unseenAgentIds}
                  />
                ))}
              </ul>
            )}
          </div>
        </div>
      )}
    </li>
  );
}
