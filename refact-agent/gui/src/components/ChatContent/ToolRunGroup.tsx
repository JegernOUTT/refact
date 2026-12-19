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
import type { EventMessage, ToolCall, ToolResult } from "../../services/refact";
import { normalizeToolName } from "../../utils/toolNameAliases";
import { pythonAgentDialogs } from "./AgentDialog/pythonAgentDialog";
import { ArchivedResults, useArchivedResults } from "./ArchivedResults";
import { useStoredOpen } from "./useStoredOpen";
import {
  TRANSCRIPT_COLLAPSE_FALLBACK_MS,
  isReducedMotionForced,
  useTranscriptCollapse,
} from "./TranscriptItem/useTranscriptCollapse";
import { useTranscriptAnchoredToggle } from "./TranscriptItem/useTranscriptAnchoredToggle";
import { useCollapsedFocusGuard } from "./TranscriptItem/useCollapsedFocusGuard";
import { selectFoldedEventIndexById } from "./foldedEventSelectors";
import { eventMessageTone } from "./EventRow/eventSubkind";
import { useTranscriptPresentation } from "./transcriptPresentation";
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
import { ToolRunMembers, WINDOW_MEMBERS } from "./ToolRunMembers";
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
): ReadonlyMap<ToolCall, CallFlags> {
  const resultsById = new Map(
    results.map((result) => [result.tool_call_id, result]),
  );
  const flags = new Map<ToolCall, CallFlags>();
  for (const { call, owner } of group.owners) {
    if (!call.id) continue;
    const result = (owner.archivedResults ?? resultsById).get(call.id);
    const callState = toolRunCallState(
      call,
      owner.message,
      result,
      owner.archivedResults ? undefined : foldedEvents.get(call.id),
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
      children.includes("needs_you");
    flags.set(call, { ...callState, failed, python, attention });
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
  folding?: boolean;
  threadId: string;
  renderMember: (item: DisplayItem) => React.ReactNode;
  revealKey?: string;
  revealNonce?: number;
};

const _ToolRunGroup: React.FC<ToolRunGroupProps> = ({
  group,
  folding,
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
  const [storedOpen, , setStoredOpen] = useStoredOpen(
    group.key,
    target !== undefined,
  );
  // Focus and Detailed are views over the same history: their per-group
  // choices never touch the persisted Standard disclosure.
  const { mode, groupOpen, setGroupOpen } = useTranscriptPresentation();
  const override = mode === "standard" ? undefined : groupOpen(group.key);
  const isOpen =
    mode === "standard" ? storedOpen : override ?? mode === "detailed";
  const setOpen = React.useCallback(
    (open: boolean) => {
      if (mode === "standard") setStoredOpen(open);
      else setGroupOpen(group.key, open);
    },
    [mode, setStoredOpen, setGroupOpen, group.key],
  );
  const shownMode = React.useRef(mode);
  const modeSwitched = shownMode.current !== mode;
  React.useLayoutEffect(() => {
    if (target !== undefined) setOpen(true);
  }, [target, revealNonce, setOpen]);
  const calls = React.useMemo(
    () => group.owners.map((owner) => owner.call),
    [group.owners],
  );
  const ids = React.useMemo(
    () =>
      group.owners.flatMap(({ call, owner }) =>
        call.id && !owner.archivedResults ? [call.id] : [],
      ),
    [group.owners],
  );
  const selectResults = React.useMemo(
    () => selectManyToolResultsByThreadAndIds(threadId, ids),
    [threadId, ids],
  );
  const archived = React.useContext(ArchivedResults) !== undefined;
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
  // A display switch folds or opens every group at once; animating each one
  // would only delay the reader, so the switch lands without a transition.
  const collapse = useTranscriptCollapse(
    isOpen,
    target === undefined && !modeSwitched,
  );
  React.useLayoutEffect(() => {
    shownMode.current = mode;
  }, [mode]);
  const livePython = useAppSelector(
    (state) =>
      group.owners.map(({ call, owner }) =>
        !archived &&
        !owner.archivedResults &&
        !collapse.mounted &&
        call.id &&
        normalizeToolName(call.function.name) === "python"
          ? selectPythonRun(state, threadId, call.id)
          : undefined,
      ),
    shallowEqual,
  );
  const pinCandidates = group.owners.flatMap<{
    key: string;
    render: () => React.ReactNode;
  }>(({ call, owner }, index) => {
    const id = call.id ?? "";
    const flag = flags.get(call);
    const live = livePython[index];
    if (
      !archived &&
      !owner.archivedResults &&
      (flag?.attention === true ||
        ((group.merged || live?.status === "running") &&
          live &&
          live.status !== "finished" &&
          !flag?.python))
    ) {
      const item = pinnedToolRunItem(owner, call);
      return [{ key: item.key, render: () => renderMember(item) }];
    }
    if (normalizeToolName(call.function.name) === "python") {
      const displays = pythonDisplayProps(id, flag?.python, live?.displays);
      return displays
        ? [
            {
              key: `${owner.key}:display:${call.id ?? call.index}`,
              render: () => <ScriptDisplays {...displays} />,
            },
          ]
        : [];
    }
    return [];
  });
  // Focus hides the group body, so warnings and failure notices folded into
  // it stay pinned on the summary row instead of disappearing with it.
  const focusNotices =
    mode === "focus"
      ? group.members.flatMap((member) => {
          if (member.type !== "event" || member.dialog) return [];
          const tone = eventMessageTone(member.event);
          return tone === "warning" || tone === "danger"
            ? [{ key: member.key, render: () => renderMember(member) }]
            : [];
        })
      : [];
  const pinned = collapse.mounted
    ? []
    : [...pinCandidates, ...focusNotices].map(({ key, render }) => ({
        key,
        content: render(),
      }));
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

  const [growing, setGrowing] = React.useState(false);
  const toggle = React.useCallback(
    (trigger: HTMLElement) => {
      anchoredToggle.run(trigger, () => {
        setGrowing(!isOpen && !reducedMotion && !isReducedMotionForced());
        setOpen(!isOpen);
      });
    },
    [anchoredToggle, isOpen, setOpen, reducedMotion],
  );

  const handleRowClick = (event: React.MouseEvent<HTMLDivElement>) => {
    const button = toggleRef.current;
    if (!button) return;
    if (event.target instanceof Node && button.contains(event.target)) return;
    toggle(button);
  };

  const [revealTarget, setRevealTarget] = React.useState<string | null>(null);
  const [requested, setRequested] = React.useState(target);
  React.useLayoutEffect(() => {
    if (target !== undefined) setRequested(target);
    else if (!isOpen) setRequested(undefined);
  }, [target, isOpen]);
  React.useEffect(() => {
    if (!isOpen) setRevealTarget(null);
  }, [isOpen]);
  React.useEffect(() => {
    const onReveal = (event: Event) => {
      if (!(event instanceof CustomEvent)) return;
      const detail: unknown = event.detail;
      if (!isProcessOutputRevealDetail(detail) || detail.claimed) return;
      const matches = (result?: ToolResult) =>
        result &&
        processIdFromStartResult(result.extra, result.content) ===
          detail.processId;
      const found = results.find(matches);
      const match = group.owners.find(
        ({ call, owner }) =>
          call.id &&
          (owner.archivedResults
            ? matches(owner.archivedResults.get(call.id))
            : call.id === found?.tool_call_id),
      );
      if (!match) return;
      detail.claimed = true;
      setOpen(true);
      setRevealTarget(detail.processId);
      setRequested(match.owner.key);
    };
    window.addEventListener(PROCESS_OUTPUT_REVEAL_EVENT, onReveal);
    return () =>
      window.removeEventListener(PROCESS_OUTPUT_REVEAL_EVENT, onReveal);
  }, [results, setOpen, group.owners]);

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
  // Focus folds only settled, uneventful work. Anything that needs the reader,
  // failed, warned, is live, was just folded from the stream or is a jump
  // target keeps its summary row.
  const quiet =
    mode === "focus" &&
    override === undefined &&
    target === undefined &&
    requested === undefined &&
    revealTarget === null &&
    !folding &&
    summary.failed === 0 &&
    pinCandidates.length === 0 &&
    focusNotices.length === 0;

  if (quiet) {
    const label = `Show hidden work: ${summaryText}`;
    return (
      <section
        className={styles.root}
        data-hidden="true"
        data-presentation={mode}
        data-testid="tool-run-group"
        data-transcript-item="true"
      >
        <button
          aria-expanded={false}
          aria-label={label}
          className={styles.hiddenToggle}
          data-testid="tool-run-hidden"
          title={label}
          type="button"
          onClick={(event) =>
            anchoredToggle.run(event.currentTarget, () => setOpen(true))
          }
          onKeyDown={anchoredToggle.prepare}
          onPointerDown={anchoredToggle.prepare}
        >
          <span className={styles.icon}>
            <Layers aria-hidden focusable="false" strokeWidth={1.5} />
          </span>
          <span className={styles.hiddenSummary}>{summaryText}</span>
          <span className={styles.hiddenHint}>hidden in Focus</span>
        </button>
      </section>
    );
  }

  return (
    <section
      className={styles.root}
      data-open={isOpen}
      data-merged={group.merged}
      data-presentation={mode}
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
            summary.failed > 0 || duration !== null ? metaId : undefined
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
          <span
            className={classNames(
              styles.icon,
              folding && !isOpen && styles.folding,
            )}
            key={group.owners.length}
          >
            <Layers aria-hidden focusable="false" strokeWidth={1.5} />
          </span>
          <span className={styles.summary} data-testid="tool-run-summary">
            <span className={styles.verb} data-tool-run-count="">
              {summary.count}
            </span>
            {summary.tools && (
              <span className={styles.tools}> · {summary.tools}</span>
            )}
          </span>
          <span className={styles.spacer} />
        </button>
        <span id={metaId} className={styles.metaGroup}>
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
          className={styles.panelGrid}
          data-direct={isOpen && !growing}
          data-growing={growing && group.members.length > WINDOW_MEMBERS}
          onAnimationEnd={(event) => {
            if (event.currentTarget === event.target) setGrowing(false);
          }}
          data-expanded={collapse.expanded}
          data-tool-run-panel=""
          data-open={isOpen}
          id={panelId}
          ref={setPanelRef}
          onTransitionEnd={(event) => {
            collapse.onTransitionEnd(event);
            if (event.target === event.currentTarget) setGrowing(false);
          }}
        >
          <div className={styles.panelShell}>
            {summary.count && (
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
                {summary.parts.map((part) => (
                  <React.Fragment key={part.category}>
                    {" "}
                    · <SummaryPart part={part} />
                  </React.Fragment>
                ))}
              </p>
            )}
            <div className={styles.members} data-testid="tool-run-members">
              <ToolRunExpandedProvider value={isOpen}>
                <ToolRunMembers
                  members={group.members}
                  renderMember={renderMember}
                  target={target ?? requested}
                />
              </ToolRunExpandedProvider>
            </div>
          </div>
        </div>
      ) : null}
    </section>
  );
};

export const ToolRunGroup = React.memo(_ToolRunGroup);
