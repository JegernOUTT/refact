import { useMemo, useState } from "react";
import { skipToken } from "@reduxjs/toolkit/query/react";
import { Badge, Button, type BadgeTone } from "../../../components/ui";
import { useAppDispatch } from "../../../hooks";
import { useGetCausalTraceQuery } from "../../../services/refact/causal";
import type { CausalEvent } from "../../../services/refact/causalTypes";
import { useBusProjection } from "../../../services/refact/eventBus/store";
import {
  normalizeTaskBoard,
  taskBoardInterest,
  type BoardCard,
} from "../../../services/refact/tasks";
import { useGetWorktreesSummaryQuery } from "../../../services/refact/worktrees";
import { workKeyText, type WorkRow } from "../../../services/refact/workTypes";
import { humanizeIdentifier } from "../../../utils/displayNames";
import { openTask } from "../../Tasks/tasksSlice";
import { panelErrorDescription } from "../panelError";
import { openSupervision } from "./supervisionNavigation";
import {
  causalRootCandidates,
  evidenceLadder,
  recordedIso,
  rowTitle,
  type BoardEvidence,
  type EvidenceStatus,
  type EvidenceStep,
  type MergeEvidence,
} from "./workInvestigation";
import styles from "./WorkInvestigation.module.css";

const STATUS: Record<EvidenceStatus, { label: string; tone: BadgeTone }> = {
  passed: { label: "Passed", tone: "success" },
  recorded: { label: "Recorded", tone: "accent" },
  failed: { label: "Failed", tone: "danger" },
  pending: { label: "Pending", tone: "warning" },
  missing: { label: "Missing", tone: "muted" },
  unknown: { label: "Unknown", tone: "muted" },
};

export function EvidenceLadder({ steps }: { steps: EvidenceStep[] }) {
  return (
    <ol className={styles.ladder} aria-label="Evidence ladder">
      {steps.map((step) => (
        <li
          key={step.id}
          className={styles.step}
          data-step={step.id}
          data-status={step.status}
        >
          <Badge tone={STATUS[step.status].tone}>
            {STATUS[step.status].label}
          </Badge>
          <div className={styles.stepBody}>
            <strong>{step.label}</strong>
            <span>{step.detail}</span>
            <span className={styles.stepSource}>Source: {step.source}</span>
          </div>
        </li>
      ))}
    </ol>
  );
}

function useBoardEvidence(row: WorkRow, requested: boolean): BoardEvidence {
  const taskId = row.task_id ?? undefined;
  const cardId = row.card_id ?? undefined;
  const projection = useBusProjection<unknown>(
    requested && taskId && cardId ? taskBoardInterest(taskId) : undefined,
  );
  const board = useMemo(
    () => normalizeTaskBoard(projection.data) ?? undefined,
    [projection.data],
  );
  if (!taskId || !cardId) return { state: "not_board" };
  if (!requested) return { state: "not_loaded" };
  if (board)
    return {
      state: "loaded",
      board,
      card: board.cards.find((card) => card.id === cardId),
    };
  return projection.isLoading ? { state: "loading" } : { state: "unavailable" };
}

function useMergeEvidence(row: WorkRow, requested: boolean): MergeEvidence {
  const worktree = row.root.kind === "worktree";
  const inventory = useGetWorktreesSummaryQuery(
    worktree && requested ? undefined : skipToken,
  );
  if (!worktree) return { state: "not_worktree" };
  if (!requested) return { state: "not_loaded" };
  const worktrees = inventory.data?.worktrees;
  if (Array.isArray(worktrees))
    return {
      state: "loaded",
      worktree: worktrees.find((entry) => entry.id === row.root.id),
    };
  return inventory.isLoading ? { state: "loading" } : { state: "unavailable" };
}

function BoardDependencies({
  card,
  cards,
}: {
  card: BoardCard;
  cards: BoardCard[];
}) {
  const byId = new Map(cards.map((entry) => [entry.id, entry]));
  const blocks = cards.filter((entry) => entry.depends_on.includes(card.id));
  const describe = (entry: BoardCard) =>
    `${entry.title} · ${humanizeIdentifier(entry.column)}`;
  if (card.depends_on.length === 0 && blocks.length === 0)
    return (
      <p className={styles.muted}>
        The task board records no dependencies for this card.
      </p>
    );
  return (
    <div
      className={styles.section}
      role="group"
      aria-label="Board dependencies"
    >
      {card.depends_on.length > 0 && (
        <>
          <strong>Depends on</strong>
          <ul className={styles.tree}>
            {card.depends_on.map((id) => {
              const dependency = byId.get(id);
              return (
                <li key={id} className={styles.node}>
                  {dependency
                    ? describe(dependency)
                    : "A card that is no longer on this board"}
                </li>
              );
            })}
          </ul>
        </>
      )}
      {blocks.length > 0 && (
        <>
          <strong>Blocks</strong>
          <ul className={styles.tree}>
            {blocks.map((entry) => (
              <li key={entry.id} className={styles.node}>
                {describe(entry)}
              </li>
            ))}
          </ul>
        </>
      )}
    </div>
  );
}

function CausalStep({
  event,
  titles,
}: {
  event: CausalEvent;
  titles: ReadonlyMap<string, string>;
}) {
  const work =
    titles.get(workKeyText(event.work)) ??
    `${humanizeIdentifier(event.work.runtime)} not on this page`;
  return (
    <li className={styles.event}>
      <span className={styles.nodeLine}>
        <Badge tone="muted">{humanizeIdentifier(event.kind)}</Badge>
        <span>{work}</span>
      </span>
      <span className={styles.muted}>
        Recorded {recordedIso(event.recorded_at_ms) ?? "at an unreadable time"}{" "}
        · step {event.seq}
      </span>
      <span>
        <Button
          size="sm"
          variant="ghost"
          title={event.event_id}
          onClick={() => openSupervision("causal", event.event_id)}
        >
          Open in Causality
        </Button>
      </span>
    </li>
  );
}

function CausalChain({
  root,
  endpoint,
  titles,
}: {
  root: string;
  endpoint: string;
  titles: ReadonlyMap<string, string>;
}) {
  const trace = useGetCausalTraceQuery({ endpoint, root });
  const kind = root.startsWith("spawn:") ? "spawn" : "completion";
  if (trace.error !== undefined || (!trace.isLoading && !trace.data))
    return (
      <p role="status" className={styles.warning}>
        The recorded {kind} chain is unavailable.{" "}
        {panelErrorDescription(trace.error)}
      </p>
    );
  if (!trace.data)
    return (
      <p role="status" className={styles.muted}>
        Looking up the recorded {kind} chain.
      </p>
    );
  const page = trace.data;
  if (page.events.length === 0)
    return (
      <p className={styles.muted}>
        No {kind} event is recorded for this work. That is a gap in the record,
        not proof that it did not happen.
      </p>
    );
  const events = [...page.events].sort(
    (a, b) => a.recorded_at_ms - b.recorded_at_ms || a.seq - b.seq,
  );
  return (
    <section className={styles.section} aria-label={`Recorded ${kind} chain`}>
      <strong>
        {humanizeIdentifier(kind)} chain · {page.total} recorded step
        {page.total === 1 ? "" : "s"}
      </strong>
      {!page.complete && (
        <p className={styles.warning}>
          This chain is incomplete
          {page.gap_count > 0
            ? `: ${page.gap_count} cause${
                page.gap_count === 1 ? "" : "s"
              } could not be resolved`
            : ""}
          {page.durable ? "" : "; the durable ledger could not be read"}. Gaps
          are not bridged.
        </p>
      )}
      <ol
        className={styles.timeline}
        aria-label="Recorded events, oldest first"
      >
        {events.map((event) => (
          <CausalStep key={event.event_id} event={event} titles={titles} />
        ))}
      </ol>
      {page.returned < page.total && (
        <p className={styles.muted}>
          {page.returned} of {page.total} steps shown. Open a step in Causality
          for the rest.
        </p>
      )}
    </section>
  );
}

/**
 * Everything needed to judge one row, loaded only on explicit request: the
 * evidence ladder from the row itself, then the task board card, the
 * worktree inventory and the recorded causal chain when asked for.
 */
export function RowInvestigation({
  row,
  endpoint,
  titles,
}: {
  row: WorkRow;
  endpoint: string;
  titles: ReadonlyMap<string, string>;
}) {
  const dispatch = useAppDispatch();
  const [boardRequested, setBoardRequested] = useState(false);
  const [mergeRequested, setMergeRequested] = useState(false);
  const [causesRequested, setCausesRequested] = useState(false);
  const board = useBoardEvidence(row, boardRequested);
  const merge = useMergeEvidence(row, mergeRequested);
  const taskId = row.task_id ?? undefined;
  const roots = causalRootCandidates(row);
  return (
    <div
      className={styles.section}
      role="group"
      aria-label={`Investigation of ${rowTitle(row)}`}
    >
      <EvidenceLadder steps={evidenceLadder(row, board, merge)} />
      {board.state === "loaded" && board.card && (
        <BoardDependencies card={board.card} cards={board.board.cards} />
      )}
      <div className={styles.actions}>
        {board.state === "not_loaded" && (
          <Button
            size="sm"
            variant="outline"
            onClick={() => setBoardRequested(true)}
          >
            Load board evidence
          </Button>
        )}
        {merge.state === "not_loaded" && (
          <Button
            size="sm"
            variant="outline"
            onClick={() => setMergeRequested(true)}
          >
            Check merge state
          </Button>
        )}
        {roots.length > 0 && !causesRequested && (
          <Button
            size="sm"
            variant="outline"
            onClick={() => setCausesRequested(true)}
          >
            Look up recorded causes
          </Button>
        )}
        {taskId && (
          <Button
            size="sm"
            variant="ghost"
            onClick={() => dispatch(openTask({ id: taskId, name: "" }))}
          >
            Open task board
          </Button>
        )}
      </div>
      {causesRequested &&
        roots.map((root) => (
          <CausalChain
            key={root}
            root={root}
            endpoint={endpoint}
            titles={titles}
          />
        ))}
      {roots.length === 0 && (
        <p className={styles.muted}>
          No spawn or completion event applies to this work. Deliveries it
          received can be traced from Causality.
        </p>
      )}
    </div>
  );
}
