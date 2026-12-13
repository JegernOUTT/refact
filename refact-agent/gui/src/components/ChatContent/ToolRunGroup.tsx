import React from "react";
import classNames from "classnames";
import { ChevronDown, Layers } from "lucide-react";
import { shallowEqual } from "react-redux";
import { useAppSelector } from "../../hooks/useAppSelector";
import { useReducedMotion } from "../../hooks/useReducedMotion";
import {
  selectBackgroundAgentsByThread,
  selectManyToolResultsByThreadAndIds,
  selectPythonApprovals,
  selectPythonRun,
  selectThreadConfirmationById,
} from "../../features/Chat/Thread/selectors";
import type { EventMessage, ToolResult } from "../../services/refact";
import { normalizeToolName } from "../../utils/toolNameAliases";
import { pythonAgentDialogs } from "./AgentDialog/pythonAgentDialog";
import { useArchivedResults } from "./ArchivedResults";
import { useStoredOpen } from "./useStoredOpen";
import {
  TRANSCRIPT_COLLAPSE_FALLBACK_MS,
  isReducedMotionForced,
  useTranscriptCollapse,
} from "./TranscriptItem/useTranscriptCollapse";
import { useTranscriptAnchoredToggle } from "./TranscriptItem/useTranscriptAnchoredToggle";
import { useCollapsedFocusGuard } from "./TranscriptItem/useCollapsedFocusGuard";
import { selectFoldedEventIndexById } from "./foldedEventSelectors";
import { processIdFromStartResult } from "./ToolCard/execToolModel";
import {
  pythonDisplayProps,
  pythonRunResult,
} from "./ToolCard/pythonRunResult";
import { ScriptDisplays } from "./ToolCard/ScriptDisplays";
import type { DisplayItem } from "./ChatContentDisplayItems";
import {
  formatToolRunDuration,
  hasFailedDelivery,
  launchStatus,
  type BackgroundAgents,
  pinnedToolRunItem,
  summarizeToolRun,
  toolRunCallState,
  toolRunSummaryText,
  type DisplayItemToolRun,
  type ToolRunCallState,
  type ToolRunSummaryPart,
} from "./toolRunGroups";
import {
  PROCESS_OUTPUT_REVEAL_EVENT,
  isProcessOutputRevealDetail,
  revealProcessOutput,
} from "./revealProcessOutput";
import styles from "./ToolRunGroup.module.css";
import { ToolRunExpandedProvider } from "./useDeferredChatMessages";

type CallFlags = ToolRunCallState & { attention: boolean };

function computeCallFlags(
  group: DisplayItemToolRun,
  threadId: string,
  results: readonly ToolResult[],
  pausedIds: ReadonlySet<string>,
  foldedEvents: ReadonlyMap<string, EventMessage>,
  agents: BackgroundAgents,
): ReadonlyMap<string, CallFlags> {
  const resultsById = new Map(
    results.map((result) => [result.tool_call_id, result]),
  );
  const flags = new Map<string, CallFlags>();
  for (const { call, owner } of group.owners) {
    if (!call.id) continue;
    const result = resultsById.get(call.id);
    const callState = toolRunCallState(
      call,
      owner.message,
      result,
      foldedEvents.get(call.id),
      threadId,
    );
    const name = normalizeToolName(call.function.name);
    const run =
      name === "python"
        ? pythonRunResult(owner.jobResultsByToolId, call.id, result)
        : undefined;
    const python = run?.extra;
    const launches = python?.calls.some((record) => record.tool === "subagent")
      ? pythonAgentDialogs(python, run?.message, threadId).filter(
          ({ record, dialog }) =>
            record.tool === "subagent" && dialog.variant === "bubble",
        )
      : [];
    const children = launches.map(({ record }) =>
      launchStatus(agents, record.native),
    );
    const agent =
      name === "subagent" ? launchStatus(agents, result) : undefined;
    const failed =
      callState.failed ||
      hasFailedDelivery(owner, call.id) ||
      children.includes("failed") ||
      agent === "failed" ||
      (python !== undefined &&
        (python.status === "failed" ||
          python.status === "timed_out" ||
          python.status === "limit_exceeded" ||
          python.calls.some(
            (nested) =>
              nested.status === "failed" || nested.status === "denied",
          )));
    const attention =
      pausedIds.has(call.id) ||
      callState.busy ||
      agent === "needs_you" ||
      children.some((status) => status !== "done") ||
      (group.merged &&
        (failed || agent === "cancelled" || python?.status === "cancelled"));
    flags.set(call.id, { ...callState, failed, python, attention });
  }
  return flags;
}

function SummaryPart({ part }: { part: ToolRunSummaryPart }) {
  return (
    <>
      <span className={styles.verb}>{part.verb}</span>
      {part.rest ? ` ${part.rest}` : null}
      {part.stats ? (
        <>
          {" "}
          <span className={styles.added}>+{part.stats.added}</span>{" "}
          <span className={styles.removed}>−{part.stats.removed}</span>
        </>
      ) : null}
    </>
  );
}

export type ToolRunGroupProps = {
  group: DisplayItemToolRun;
  threadId: string;
  renderMember: (item: DisplayItem) => React.ReactNode;
  revealKey?: string;
  revealNonce?: number;
};

const _ToolRunGroup: React.FC<ToolRunGroupProps> = ({
  group,
  threadId,
  renderMember,
  revealKey,
  revealNonce,
}) => {
  const target =
    revealKey !== undefined &&
    group.members.some((member) => member.key === revealKey)
      ? revealKey
      : undefined;
  const [isOpen, , setOpen] = useStoredOpen(group.key, target !== undefined);
  React.useLayoutEffect(() => {
    if (target !== undefined) setOpen(true);
  }, [target, revealNonce, setOpen]);
  const calls = React.useMemo(
    () => group.owners.map((owner) => owner.call),
    [group.owners],
  );
  const ids = React.useMemo(
    () => calls.flatMap((call) => (call.id ? [call.id] : [])),
    [calls],
  );
  const selectResults = React.useMemo(
    () => selectManyToolResultsByThreadAndIds(threadId, ids),
    [threadId, ids],
  );
  const results = useArchivedResults(ids, useAppSelector(selectResults));
  const pauseReasons = useAppSelector(
    (state) => selectThreadConfirmationById(state, threadId).pause_reasons,
  );
  const pythonApprovals = useAppSelector((state) =>
    selectPythonApprovals(state, threadId),
  );
  const agents = useAppSelector((state) =>
    selectBackgroundAgentsByThread(state, threadId),
  );
  const foldedList = useAppSelector((state) => {
    const index = selectFoldedEventIndexById(
      state,
      threadId,
    ).processEventByToolCallId;
    return ids.map((id) => index.get(id));
  }, shallowEqual);
  const flags = React.useMemo(() => {
    const folded = new Map<string, EventMessage>();
    ids.forEach((id, index) => {
      const event = foldedList[index];
      if (event) folded.set(id, event);
    });
    const paused = new Set(pauseReasons.map((reason) => reason.tool_call_id));
    pythonApprovals.forEach((approval) => paused.add(approval.tool_call_id));
    return computeCallFlags(group, threadId, results, paused, folded, agents);
  }, [
    group,
    threadId,
    results,
    ids,
    foldedList,
    pauseReasons,
    pythonApprovals,
    agents,
  ]);
  const summary = React.useMemo(
    () =>
      summarizeToolRun(calls, flags, group.diffsByToolId, group.cards, group),
    [group, calls, flags],
  );
  const collapse = useTranscriptCollapse(isOpen, target === undefined);
  const livePython = useAppSelector(
    (state) =>
      group.owners.map(({ call }) =>
        !collapse.mounted &&
        call.id &&
        normalizeToolName(call.function.name) === "python"
          ? selectPythonRun(state, threadId, call.id)
          : undefined,
      ),
    shallowEqual,
  );
  const pinned = collapse.mounted
    ? []
    : group.owners.flatMap<{ key: string; content: React.ReactNode }>(
        ({ call, owner }, index) => {
          const id = call.id ?? "";
          const flag = flags.get(id);
          const live = livePython[index];
          if (
            flag?.attention === true ||
            ((group.merged || live?.status === "running") &&
              live &&
              live.status !== "finished" &&
              !flag?.python)
          ) {
            const item = pinnedToolRunItem(owner, call);
            return [{ key: item.key, content: renderMember(item) }];
          }
          if (
            !group.merged &&
            normalizeToolName(call.function.name) === "python"
          ) {
            const displays = pythonDisplayProps(
              id,
              flag?.python,
              live?.displays,
            );
            return displays
              ? [
                  {
                    key: `${owner.key}:display:${call.id ?? call.index}`,
                    content: <ScriptDisplays {...displays} />,
                  },
                ]
              : [];
          }
          return [];
        },
      );
  const [panelNode, setPanelNode] = React.useState<HTMLDivElement | null>(null);
  const panelRef = collapse.panelRef;
  const setPanelRef = React.useCallback(
    (node: HTMLDivElement | null) => {
      panelRef.current = node;
      setPanelNode(node);
    },
    [panelRef],
  );
  const guardRef = React.useMemo(() => ({ current: panelNode }), [panelNode]);
  useCollapsedFocusGuard(guardRef, !isOpen);
  const anchoredToggle = useTranscriptAnchoredToggle(panelRef);
  const toggleRef = React.useRef<HTMLButtonElement>(null);
  const panelId = React.useId();
  const metaId = React.useId();
  const reducedMotion = useReducedMotion();

  const toggle = React.useCallback(
    (trigger: HTMLElement) => {
      anchoredToggle.run(trigger, () => setOpen(!isOpen));
    },
    [anchoredToggle, isOpen, setOpen],
  );

  const handleRowClick = (event: React.MouseEvent<HTMLDivElement>) => {
    const button = toggleRef.current;
    if (!button) return;
    if (event.target instanceof Node && button.contains(event.target)) return;
    toggle(button);
  };

  const [revealTarget, setRevealTarget] = React.useState<string | null>(null);
  React.useEffect(() => {
    if (!isOpen) setRevealTarget(null);
  }, [isOpen]);
  React.useEffect(() => {
    const onReveal = (event: Event) => {
      if (!(event instanceof CustomEvent)) return;
      const detail: unknown = event.detail;
      if (!isProcessOutputRevealDetail(detail) || detail.claimed) return;
      const owns = results.some(
        (result) =>
          processIdFromStartResult(result.extra, result.content) ===
          detail.processId,
      );
      if (!owns) return;
      detail.claimed = true;
      setOpen(true);
      setRevealTarget(detail.processId);
    };
    window.addEventListener(PROCESS_OUTPUT_REVEAL_EVENT, onReveal);
    return () =>
      window.removeEventListener(PROCESS_OUTPUT_REVEAL_EVENT, onReveal);
  }, [results, setOpen]);

  React.useEffect(() => {
    if (!revealTarget || !collapse.expanded) return;
    let done = false;
    const reveal = () => {
      if (done) return;
      done = true;
      revealProcessOutput(revealTarget);
      setRevealTarget(null);
    };
    const onEnd = (event: TransitionEvent) => {
      if (event.target === panelNode) reveal();
    };
    panelNode?.addEventListener("transitionend", onEnd);
    const timer = window.setTimeout(
      reveal,
      reducedMotion || isReducedMotionForced()
        ? 0
        : TRANSCRIPT_COLLAPSE_FALLBACK_MS,
    );
    return () => {
      done = true;
      panelNode?.removeEventListener("transitionend", onEnd);
      window.clearTimeout(timer);
    };
  }, [revealTarget, collapse.expanded, panelNode, reducedMotion]);

  const summaryText = toolRunSummaryText(summary);
  const duration =
    summary.durationMs !== null
      ? formatToolRunDuration(summary.durationMs)
      : null;

  return (
    <section
      className={styles.root}
      data-open={isOpen}
      data-merged={Boolean(summary.label)}
      data-testid="tool-run-group"
      data-transcript-item="true"
    >
      <div
        className={styles.row}
        data-expandable="true"
        data-testid="tool-run-row"
        data-transcript-row=""
        onClick={handleRowClick}
      >
        <button
          aria-controls={panelId}
          aria-describedby={
            summary.failed > 0 ||
            duration !== null ||
            summary.count !== undefined
              ? metaId
              : undefined
          }
          aria-expanded={isOpen}
          aria-label={summaryText}
          className={styles.toggle}
          data-testid="tool-run-toggle"
          ref={toggleRef}
          title={summaryText}
          type="button"
          onClick={(event) => toggle(event.currentTarget)}
          onKeyDown={anchoredToggle.prepare}
          onPointerDown={anchoredToggle.prepare}
        >
          <span className={styles.icon}>
            <Layers aria-hidden focusable="false" strokeWidth={1.5} />
          </span>
          <span className={styles.summary} data-testid="tool-run-summary">
            {summary.label ? (
              <span className={styles.verb}>{summary.label}</span>
            ) : (
              summary.parts.map((part, index) => (
                <React.Fragment key={part.category}>
                  {index > 0 ? " · " : null}
                  <SummaryPart part={part} />
                </React.Fragment>
              ))
            )}
          </span>
          <span className={styles.spacer} />
        </button>
        <span id={metaId} className={styles.metaGroup}>
          {summary.count ? (
            <span data-tool-run-count="">{summary.count}</span>
          ) : null}
          {summary.failed > 0 ? (
            <span
              className={styles.pill}
              data-tone="failed"
              data-visible="true"
              data-testid="tool-run-failed"
            >
              {summary.failed} failed
            </span>
          ) : null}
          {duration ? (
            <span className={styles.duration} data-testid="tool-run-duration">
              {duration}
            </span>
          ) : null}
        </span>
        <ChevronDown aria-hidden className={styles.chevron} />
      </div>
      {pinned.length > 0 && !collapse.mounted ? (
        <div className={styles.pinned} data-testid="tool-run-pinned">
          {pinned.map((item) => (
            <div className={styles.member} key={item.key}>
              {item.content}
            </div>
          ))}
        </div>
      ) : null}
      {collapse.mounted ? (
        <div
          className={classNames("rf-expand-grid", styles.panelGrid)}
          data-expanded={collapse.expanded}
          data-tool-run-panel=""
          data-open={isOpen}
          id={panelId}
          ref={setPanelRef}
          onTransitionEnd={collapse.onTransitionEnd}
        >
          <div className={styles.panelShell}>
            {summary.label && (
              <p data-tool-run-details="">
                {summary.interval &&
                  `${new Date(
                    summary.interval.start,
                  ).toLocaleTimeString()} – ${new Date(
                    summary.interval.end,
                  ).toLocaleTimeString()} · `}
                {group.members.length === 1
                  ? "1 entry"
                  : `${group.members.length} entries`}
                {duration && ` · ${duration} elapsed`}
              </p>
            )}
            <div className={styles.members} data-testid="tool-run-members">
              <ToolRunExpandedProvider value={isOpen}>
                {group.members.map((member) => (
                  <div
                    className={styles.member}
                    key={member.key}
                    data-member-key={member.key}
                  >
                    {renderMember(member)}
                  </div>
                ))}
              </ToolRunExpandedProvider>
            </div>
          </div>
        </div>
      ) : null}
    </section>
  );
};

export const ToolRunGroup = React.memo(_ToolRunGroup);
