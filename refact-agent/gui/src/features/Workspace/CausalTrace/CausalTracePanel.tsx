import { useState } from "react";
import { GitBranch, RefreshCw, X } from "lucide-react";
import {
  Badge,
  Button,
  EmptyState,
  ErrorState,
  IconButton,
  LoadingState,
} from "../../../components/ui";
import { useGetCausalTraceQuery } from "../../../services/refact/causal";
import {
  causeIds,
  hasUnknownCause,
  missingCauses,
  type CausalEvent,
  type CausalPage,
  type ReplayDivergence,
  type ReplayReport,
} from "../../../services/refact/causalTypes";
import { humanizeIdentifier } from "../../../utils/displayNames";
import { panelErrorDescription } from "../panelError";
import { usePanelScope } from "../usePanelScope";
import {
  causeTitle,
  chatStartEvent,
  eventTitle,
  runtimeLabel,
  shortId,
} from "./causalLabels";
import styles from "./CausalTracePanel.module.css";

function describeDivergence(divergence: ReplayDivergence): string {
  if (divergence.kind === "cause_not_yet_admitted")
    return `Cause ${
      divergence.cause ?? "unnamed"
    } had not been admitted when this step ran.`;
  if (divergence.kind === "admission_order")
    return `Admission order diverged: recorded ${String(
      divergence.recorded,
    )}, replayed ${String(divergence.replayed)}.`;
  return `Completeness verdict diverged: recorded ${String(
    divergence.recorded,
  )}, replayed ${String(divergence.replayed)}.`;
}

function ReplaySection({ replay }: { replay: ReplayReport }) {
  return (
    <section aria-label="Replay of recorded decisions">
      <div className={styles.heading}>
        <strong>Replay</strong>
        <Badge tone={replay.finding_count > 0 ? "warning" : "muted"}>
          {replay.finding_count > 0
            ? `${replay.finding_count} divergence${
                replay.finding_count === 1 ? "" : "s"
              }`
            : "Reproduced"}
        </Badge>
      </div>
      <p className={styles.muted}>{replay.scope_note}</p>
      <p role="status" className={styles.muted}>
        {replay.finding_count === 0
          ? `${replay.steps} recorded coordination steps replayed identically.`
          : `${replay.steps} recorded coordination steps replayed; ${replay.finding_count} did not match what was recorded.`}
      </p>
      {replay.findings.length > 0 && (
        <ul className={styles.findings} aria-label="Replay divergences">
          {replay.findings.map((finding) => (
            <li
              className={styles.finding}
              key={`${finding.step}:${finding.divergence.kind}:${
                finding.divergence.cause ?? ""
              }`}
            >
              <strong className="rf-wrap-anywhere">{finding.step}</strong>{" "}
              <span className={styles.muted}>in {finding.scope}</span>
              <p className={styles.gap}>
                {describeDivergence(finding.divergence)}
              </p>
            </li>
          ))}
        </ul>
      )}
      {replay.finding_count > replay.findings.length && (
        <p className={styles.muted}>
          {replay.findings.length} of {replay.finding_count} divergences shown.
        </p>
      )}
    </section>
  );
}

function CompletenessNotice({ page }: { page: CausalPage }) {
  if (page.complete) return null;
  const reasons = [
    page.gap_count > 0
      ? `${page.gap_count} cause${
          page.gap_count === 1 ? "" : "s"
        } could not be resolved`
      : null,
    page.durable ? null : "the durable ledger could not be read",
  ].filter((reason): reason is string => reason !== null);
  return (
    <p role="status" aria-label="Trace completeness" className={styles.gap}>
      This trace is incomplete
      {reasons.length > 0 ? `: ${reasons.join(", ")}` : ""}. What is missing is
      shown as a gap, not bridged.
    </p>
  );
}

function TraceEvent({
  event,
  page,
  onNavigate,
  onTrace,
}: {
  event: CausalEvent;
  page: CausalPage;
  onNavigate?: (id: string) => void;
  onTrace: (id: string) => void;
}) {
  const missing = missingCauses(page, event);
  const resolved = causeIds(event).filter((id) => !missing.includes(id));
  return (
    <li className={styles.item} data-event-id={event.event_id}>
      <div className={styles.heading}>
        <strong className="rf-wrap-anywhere">{eventTitle(event)}</strong>
        <Badge tone="muted">{humanizeIdentifier(event.kind)}</Badge>
      </div>
      <span className={styles.muted} title={event.work.id}>
        {runtimeLabel(event.work.runtime)} {shortId(event.work.id)} · step{" "}
        {event.seq}
        {event.event_id === page.root ? " · traced from here" : ""}
      </span>
      <code className={styles.eventId}>{event.event_id}</code>
      <ul className={styles.edges} aria-label={`Causes of ${event.event_id}`}>
        {resolved.map((id) => (
          <li className={styles.edge} key={id}>
            <span>
              Caused by {causeTitle(page, id) ?? "a recorded step"}{" "}
              <code className={styles.eventId}>{id}</code>
            </span>
            <Button
              size="sm"
              variant="ghost"
              aria-label={`Trace from ${id}`}
              onClick={() => onTrace(id)}
            >
              Trace from here
            </Button>
          </li>
        ))}
        {missing.map((id) => (
          <li className={styles.gapEdge} key={id}>
            <span className={styles.gap}>Gap: {id} is not in this trace</span>
            <Button
              size="sm"
              variant="ghost"
              aria-label={`Trace from ${id}`}
              onClick={() => onTrace(id)}
            >
              Trace this cause
            </Button>
          </li>
        ))}
        {hasUnknownCause(event) && (
          <li className={styles.gap}>
            Gap: the producer did not record what caused this
          </li>
        )}
      </ul>
      {onNavigate && event.work.runtime === "trajectory" && (
        <Button
          size="sm"
          variant="ghost"
          onClick={() => onNavigate(event.work.id)}
        >
          Open trajectory
        </Button>
      )}
    </li>
  );
}

/** An event to trace as soon as the panel shows it; `id` makes repeats distinct. */
export type CausalTarget = { eventId: string; id: number };

export function CausalTracePanel({
  chatId,
  onNavigate,
  target,
}: {
  chatId?: string;
  onNavigate?: (id: string) => void;
  target?: CausalTarget;
}) {
  const endpoint = usePanelScope();
  return (
    <CausalTraceContents
      key={`${endpoint}:${chatId ?? ""}`}
      endpoint={endpoint}
      chatId={chatId}
      onNavigate={onNavigate}
      target={target}
    />
  );
}

function CausalTraceContents({
  endpoint,
  chatId,
  onNavigate,
  target,
}: {
  endpoint: string;
  chatId?: string;
  onNavigate?: (id: string) => void;
  target?: CausalTarget;
}) {
  const initial = target?.eventId.trim() ?? "";
  const [draft, setDraft] = useState(initial);
  const [root, setRoot] = useState(initial);
  const [appliedTarget, setAppliedTarget] = useState(target?.id);
  const [manualOpen, setManualOpen] = useState(!chatId && !initial);
  const [cursor, setCursor] = useState<string>();
  if (target && target.id !== appliedTarget) {
    setAppliedTarget(target.id);
    setRoot(target.eventId.trim());
    setDraft(target.eventId.trim());
    setCursor(undefined);
  }
  const first = useGetCausalTraceQuery({ endpoint, root, chatId });
  const later = useGetCausalTraceQuery(
    { endpoint, root, chatId, cursor },
    { skip: !cursor },
  );
  const { data: page, isFetching, isLoading, error } = cursor ? later : first;
  const refresh = () => {
    setCursor(undefined);
    first.refetch();
  };
  const trace = (id: string) => {
    const next = id.trim();
    if (next === "") return;
    setCursor(undefined);
    setDraft(next);
    setRoot(next);
  };
  const clear = () => {
    setCursor(undefined);
    setRoot("");
  };
  return (
    <section className={styles.panel} aria-label="Causal trace">
      <header className={styles.heading}>
        <h2>Causal trace</h2>
        <IconButton
          aria-label="Refresh causal trace"
          icon={RefreshCw}
          variant="ghost"
          size="sm"
          onClick={refresh}
          disabled={isFetching || root === ""}
        />
      </header>
      <p className={styles.muted}>
        What caused what, across agents and runtimes, as it was recorded.
      </p>
      {root !== "" && (
        <div className={styles.tracing}>
          <span className={styles.muted}>
            Tracing <code className={styles.eventId}>{root}</code>
          </span>
          <IconButton
            aria-label="Stop tracing this event"
            icon={X}
            variant="ghost"
            size="sm"
            onClick={clear}
          />
        </div>
      )}
      <details
        className={styles.manual}
        open={manualOpen}
        onToggle={(toggle) => setManualOpen(toggle.currentTarget.open)}
      >
        <summary>Advanced: trace an event id</summary>
        <form
          className={styles.rootForm}
          onSubmit={(submit) => {
            submit.preventDefault();
            trace(draft);
          }}
        >
          <input
            aria-label="Root event id"
            className={styles.rootInput}
            placeholder="Event id, e.g. delivery:abc"
            value={draft}
            onChange={(change) => setDraft(change.target.value)}
          />
          <Button size="sm" type="submit" disabled={draft.trim() === ""}>
            Trace
          </Button>
        </form>
      </details>
      {isFetching && page && (
        <p role="status">
          Refreshing snapshot. Previously loaded data may be stale.
        </p>
      )}
      {root === "" ? (
        <EmptyState
          icon={GitBranch}
          title="No event selected"
          description={
            chatId
              ? "Trace this chat from the step that started it, or open Causality from a work item to trace that item."
              : "Open Causality from a work item to trace it, or enter a recorded event id under Advanced."
          }
          action={
            chatId ? (
              <Button size="sm" onClick={() => trace(chatStartEvent(chatId))}>
                Trace this chat
              </Button>
            ) : undefined
          }
          variant="compact"
        />
      ) : error !== undefined || (!isLoading && !page) ? (
        <ErrorState
          title="Trace unavailable"
          description={panelErrorDescription(error)}
          retry={<Button onClick={refresh}>Refresh</Button>}
        />
      ) : !page ? (
        <LoadingState label="Loading causal trace" />
      ) : (
        <>
          <p role="status" className={styles.muted}>
            {page.total} recorded step{page.total === 1 ? "" : "s"} ·{" "}
            {page.returned} shown
          </p>
          <CompletenessNotice page={page} />
          <ReplaySection replay={page.replay} />
          <div className={styles.body}>
            {page.events.length === 0 ? (
              <EmptyState
                icon={GitBranch}
                title="Nothing recorded for this event"
                description="No causal event with this id is still held. That is a gap in the record, not proof that nothing happened."
                variant="compact"
              />
            ) : (
              <ul className={styles.list} aria-label="Recorded steps">
                {page.events.map((event) => (
                  <TraceEvent
                    key={event.event_id}
                    event={event}
                    page={page}
                    onNavigate={onNavigate}
                    onTrace={trace}
                  />
                ))}
              </ul>
            )}
          </div>
          <footer className={styles.heading}>
            <Button
              size="sm"
              variant="ghost"
              onClick={refresh}
              disabled={!cursor}
            >
              First page
            </Button>
            <Button
              size="sm"
              variant="ghost"
              disabled={!page.next_cursor || isFetching}
              onClick={() => setCursor(page.next_cursor)}
            >
              Next page
            </Button>
          </footer>
        </>
      )}
    </section>
  );
}
