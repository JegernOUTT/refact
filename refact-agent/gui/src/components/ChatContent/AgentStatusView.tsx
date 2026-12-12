import { useAppSelector } from "../../hooks/useAppSelector";
import { AgentDialog } from "./AgentDialog";
import { agentDialogRoster } from "../Tools/AgenticTool/agentDialogRoster";
import React, { useCallback, useMemo, useState } from "react";
import classNames from "classnames";
import {
  CircleAlert,
  CircleStop,
  Eye,
  FileDiff,
  Hand,
  LoaderCircle,
  Send,
  Settings,
} from "lucide-react";
import { selectToolResultByThreadAndId } from "../../features/Chat/Thread/selectors";
import { useThreadId } from "../../features/Chat/Thread";
import { sendChatSubmission } from "../../features/Chat/Thread/actions";
import { useAppDispatch } from "../../hooks/useAppDispatch";
import type { ToolCall, ToolMessage } from "../../services/refact/types";
import {
  Badge,
  Button,
  Dialog,
  FieldText,
  FieldTextarea,
  Icon,
  IconButton,
  Select,
  StatusDot,
} from "../ui";
import { useUnrecordedResultState } from "./TranscriptItem/useUnrecordedResultState";
import { TranscriptItem, type TranscriptStatus } from "./TranscriptItem";
import {
  DEFAULT_CANCEL_REASON,
  STATUS_TABS,
  countAgentAlerts,
  filterAgentStatusRows,
  formatAgentActionCommand,
  mergeAgentAlerts,
  parseAgentStatusOutput,
  type AgeFilter,
  type AgentStatusReport,
  type AgentStatusRow,
  type AgentStatusState,
  type AgentStatusTab,
  type PriorityFilter,
} from "./AgentStatusModel";
import styles from "./AgentStatusView.module.css";

const EMPTY_ALERTS = { stuck: 0, failed: 0, approval: 0 };

type AgentStatusContentProps = {
  report: AgentStatusReport;
  onSubmitCommand?: (command: string) => void | Promise<void>;
  actionsDisabled?: boolean;
};

type AgentStatusViewProps = {
  toolCall: ToolCall;
  suppliedResult?: ToolMessage;
  dialogInPreview?: boolean;
};

type DialogState =
  | { kind: "queued"; title: string; command: string }
  | { kind: "steer"; row: AgentStatusRow }
  | { kind: "cancel"; row: AgentStatusRow }
  | null;

function isStatusTab(value: string): value is AgentStatusTab {
  return STATUS_TABS.includes(value as AgentStatusTab);
}

function priorityBadgeTone(
  priority: string,
): React.ComponentProps<typeof Badge>["tone"] {
  switch (priority) {
    case "P0":
      return "danger";
    case "P1":
      return "warning";
    case "P2":
      return "accent";
    default:
      return "muted";
  }
}

function stateClass(state: AgentStatusState): string {
  switch (state) {
    case "stuck":
      return styles.stateStuck;
    case "failed":
      return styles.stateFailed;
    case "done":
      return styles.stateDone;
    case "paused":
      return styles.statePaused;
    case "running":
      return styles.stateRunning;
    case "queued":
    case "parked":
    case "cancelled":
    case "unknown":
      return styles.mutedValue;
  }
}

function stateStatus(
  state: AgentStatusState,
): React.ComponentProps<typeof StatusDot>["status"] {
  switch (state) {
    case "failed":
      return "error";
    case "done":
      return "success";
    case "stuck":
    case "paused":
      return "warning";
    case "running":
      return "running";
    case "queued":
    case "parked":
    case "cancelled":
    case "unknown":
      return "idle";
  }
}

function truncateText(text: string, limit: number): string {
  if (text.length <= limit) return text;
  return `${text.slice(0, limit - 1)}…`;
}

function tabLabel(tab: AgentStatusTab): string {
  switch (tab) {
    case "all":
      return "All";
    case "running":
      return "Running";
    case "queued":
      return "Queued";
    case "parked":
      return "Parked";
    case "stuck":
      return "Stuck";
    case "failed":
      return "Failed";
    case "done":
      return "Done";
    case "paused":
      return "Paused";
    case "cancelled":
      return "Cancelled";
    case "unknown":
      return "Unknown";
  }
}

function tabCount(rows: AgentStatusRow[], tab: AgentStatusTab): number {
  if (tab === "all") return rows.length;
  return rows.filter((row) => row.state === tab).length;
}

function AgentRowCard({
  row,
  actionsDisabled,
  isSubmitting,
  onPulse,
  onDiff,
  onSteer,
  onCancel,
}: {
  row: AgentStatusRow;
  actionsDisabled: boolean;
  isSubmitting: boolean;
  onPulse: (row: AgentStatusRow) => void;
  onDiff: (row: AgentStatusRow) => void;
  onSteer: (row: AgentStatusRow) => void;
  onCancel: (row: AgentStatusRow) => void;
}) {
  const disabled = actionsDisabled || isSubmitting;
  const isVariant = /[/:]/u.test(row.cardId);

  return (
    <article className={styles.agentCard}>
      <div className={styles.agentCardHeader}>
        <div className={styles.agentCardMain}>
          <div className={styles.cardTitleRow}>
            <Badge tone={priorityBadgeTone(row.priority)}>{row.priority}</Badge>
            <a href={`#${row.cardId}`} className={styles.cardLink}>
              {row.cardId}
            </a>
            <span className={styles.cardTitle}>{row.title}</span>
          </div>
          <div className={styles.stateRow}>
            <StatusDot status={stateStatus(row.state)} />
            <span
              className={classNames(styles.stateText, stateClass(row.state))}
            >
              {row.stateText}
            </span>
          </div>
        </div>
      </div>

      <div className={styles.cardMetaGrid}>
        <div>
          <span className={styles.cellLabel}>Age</span>
          <span className={styles.cellValue}>{row.age}</span>
        </div>
        <div>
          <span className={styles.cellLabel}>Last tool</span>
          <span className={styles.cellValue}>{row.lastTool ?? "—"}</span>
        </div>
        <div>
          <span className={styles.cellLabel}>State</span>
          <span className={styles.cellValue}>{tabLabel(row.state)}</span>
        </div>
      </div>

      <div className={styles.actions}>
        <IconButton
          aria-label={`View pulse ${row.cardId}`}
          icon={Eye}
          size="sm"
          variant="ghost"
          disabled={disabled}
          onClick={() => onPulse(row)}
        />
        <IconButton
          aria-label={`View diff ${row.cardId}`}
          icon={FileDiff}
          size="sm"
          variant="ghost"
          disabled={disabled}
          onClick={() => onDiff(row)}
        />
        <IconButton
          aria-label={`Steer ${row.cardId}`}
          title={
            isVariant
              ? "Variant steering is unavailable"
              : "Request planner steering"
          }
          icon={Hand}
          size="sm"
          variant="ghost"
          disabled={disabled || isVariant}
          onClick={() => onSteer(row)}
        />
        <IconButton
          aria-label={`Cancel agent ${row.cardId}`}
          title={
            isVariant
              ? "Variant cancellation is unavailable"
              : "Request planner cancellation"
          }
          icon={CircleStop}
          size="sm"
          variant="danger"
          disabled={disabled || isVariant}
          onClick={() => onCancel(row)}
        />
      </div>

      {isVariant && (
        <div className={styles.emptyState}>
          Variant steering and cancellation are unavailable; inspection targets{" "}
          {row.cardId} only.
        </div>
      )}

      {(row.lastStatusUpdate ?? row.finalReport) && (
        <div className={styles.details} data-testid="agent-status-details">
          {row.lastStatusUpdate && (
            <div className={styles.detailBlock}>
              <span className={styles.detailLabel}>Last status update</span>
              <div className={styles.detailValue}>{row.lastStatusUpdate}</div>
            </div>
          )}
          {row.finalReport && (
            <div className={styles.detailBlock}>
              <span className={styles.detailLabel}>Final report excerpt</span>
              <div className={styles.detailValue}>
                {truncateText(row.finalReport, 300)}
              </div>
            </div>
          )}
        </div>
      )}
    </article>
  );
}

export const AgentStatusContent: React.FC<AgentStatusContentProps> = ({
  report,
  onSubmitCommand,
  actionsDisabled = false,
}) => {
  const [tab, setTab] = useState<AgentStatusTab>("all");
  const [priority, setPriority] = useState<PriorityFilter>("all");
  const [ageFilter, setAgeFilter] = useState<AgeFilter>("all");
  const [dialog, setDialog] = useState<DialogState>(null);
  const [steerMessage, setSteerMessage] = useState("");
  const [cancelReason, setCancelReason] = useState(DEFAULT_CANCEL_REASON);
  const [dialogError, setDialogError] = useState<string | null>(null);
  const [isSubmitting, setIsSubmitting] = useState(false);

  const alerts = useMemo(
    () => mergeAgentAlerts(report.alerts, countAgentAlerts(report.rows)),
    [report.alerts, report.rows],
  );
  const alertCount = alerts.stuck + alerts.failed + alerts.approval;
  const minAgeMinutes = ageFilter === "all" ? null : Number(ageFilter);

  const visibleRows = useMemo(
    () => filterAgentStatusRows(report.rows, { tab, priority, minAgeMinutes }),
    [report.rows, tab, priority, minAgeMinutes],
  );

  const handleTabChange = useCallback((value: string) => {
    if (isStatusTab(value)) setTab(value);
  }, []);

  const handlePriorityChange = useCallback((value: string) => {
    if (value === "all" || value === "P0" || value === "P1" || value === "P2") {
      setPriority(value);
    }
  }, []);

  const handleAgeChange = useCallback((value: string) => {
    if (
      value === "all" ||
      value === "15" ||
      value === "60" ||
      value === "240"
    ) {
      setAgeFilter(value);
    }
  }, []);

  const submitCommand = useCallback(
    async (title: string, command: string) => {
      setDialog({ kind: "queued", title, command });
      setDialogError(null);
      setIsSubmitting(true);
      try {
        await onSubmitCommand?.(command);
      } catch (error) {
        setDialogError(error instanceof Error ? error.message : String(error));
      } finally {
        setIsSubmitting(false);
      }
    },
    [onSubmitCommand],
  );

  const openSteerDialog = useCallback((row: AgentStatusRow) => {
    setSteerMessage("");
    setDialogError(null);
    setDialog({ kind: "steer", row });
  }, []);

  const openCancelDialog = useCallback((row: AgentStatusRow) => {
    setCancelReason(DEFAULT_CANCEL_REASON);
    setDialogError(null);
    setDialog({ kind: "cancel", row });
  }, []);

  const submitSteer = useCallback(() => {
    if (!dialog || dialog.kind !== "steer") return;
    const message = steerMessage.trim();
    if (!message) return;
    void submitCommand(
      `Steer ${dialog.row.cardId}`,
      formatAgentActionCommand("steer", dialog.row.cardId, message),
    );
  }, [dialog, steerMessage, submitCommand]);

  const submitCancel = useCallback(() => {
    if (!dialog || dialog.kind !== "cancel") return;
    void submitCommand(
      `Cancel ${dialog.row.cardId}`,
      formatAgentActionCommand(
        "cancel",
        dialog.row.cardId,
        cancelReason.trim(),
      ),
    );
  }, [cancelReason, dialog, submitCommand]);

  const closeDialog = useCallback(() => {
    if (!isSubmitting) setDialog(null);
  }, [isSubmitting]);

  return (
    <div className={styles.root}>
      {alertCount > 0 && (
        <div className={styles.stickyAlerts}>
          <div
            className={classNames(
              styles.alert,
              alerts.failed > 0 && styles.alertDanger,
            )}
          >
            <Icon
              icon={CircleAlert}
              size="sm"
              tone={alerts.failed > 0 ? "danger" : "warning"}
            />
            <span>
              {alerts.stuck} stuck, {alerts.failed} failed, {alerts.approval}{" "}
              needing approval
            </span>
          </div>
        </div>
      )}

      <div
        className={styles.tabsList}
        role="tablist"
        aria-label="Agent status filters"
      >
        {STATUS_TABS.map((item) => (
          <Button
            key={item}
            role="tab"
            aria-selected={tab === item}
            size="sm"
            variant={tab === item ? "soft" : "plain"}
            onClick={() => handleTabChange(item)}
          >
            {tabLabel(item)} {tabCount(report.rows, item)}
          </Button>
        ))}
      </div>

      <div className={styles.filters}>
        <label className={styles.filterGroup}>
          <span className={styles.filterLabel}>Priority</span>
          <Select value={priority} onValueChange={handlePriorityChange}>
            <Select.Trigger aria-label="Priority filter" />
            <Select.Content>
              <Select.Item value="all">All priorities</Select.Item>
              <Select.Item value="P0">P0</Select.Item>
              <Select.Item value="P1">P1</Select.Item>
              <Select.Item value="P2">P2</Select.Item>
            </Select.Content>
          </Select>
        </label>

        <label className={styles.filterGroup}>
          <span className={styles.filterLabel}>Age</span>
          <Select value={ageFilter} onValueChange={handleAgeChange}>
            <Select.Trigger aria-label="Age filter" />
            <Select.Content>
              <Select.Item value="all">Any age</Select.Item>
              <Select.Item value="15">15m+</Select.Item>
              <Select.Item value="60">1h+</Select.Item>
              <Select.Item value="240">4h+</Select.Item>
            </Select.Content>
          </Select>
        </label>
      </div>

      <div className={styles.emptyState}>
        Actions send requests to the planner chat, not direct tool executions.
      </div>

      <div className={styles.cards} role="table">
        {visibleRows.map((row) => (
          <AgentRowCard
            key={row.cardId}
            row={row}
            actionsDisabled={actionsDisabled || !onSubmitCommand}
            isSubmitting={isSubmitting}
            onPulse={(selectedRow) => {
              void submitCommand(
                `View pulse ${selectedRow.cardId}`,
                formatAgentActionCommand("pulse", selectedRow.cardId),
              );
            }}
            onDiff={(selectedRow) => {
              void submitCommand(
                `View diff ${selectedRow.cardId}`,
                formatAgentActionCommand("diff", selectedRow.cardId),
              );
            }}
            onSteer={openSteerDialog}
            onCancel={openCancelDialog}
          />
        ))}
      </div>

      {visibleRows.length === 0 && (
        <div className={styles.emptyState}>
          {report.roster === "empty"
            ? "No agent rows returned in this response."
            : "No agents match the selected filters."}
        </div>
      )}

      <Dialog
        open={dialog !== null}
        onOpenChange={(open) => !open && closeDialog()}
      >
        <Dialog.Content className={styles.dialogContent}>
          {dialog?.kind === "queued" && (
            <>
              <Dialog.Title>{dialog.title}</Dialog.Title>
              <Dialog.Description>
                {isSubmitting
                  ? "Submitting a request to the planner chat queue."
                  : dialogError
                    ? "The request could not be submitted."
                    : "Request sent to the planner chat queue; execution is not confirmed."}
              </Dialog.Description>
              <div className={styles.commandPreview}>{dialog.command}</div>
            </>
          )}

          {dialog?.kind === "steer" && (
            <>
              <Dialog.Title>Steer {dialog.row.cardId}</Dialog.Title>
              <Dialog.Description>
                Ask the planner to send a steering message to this agent.
              </Dialog.Description>
              <FieldTextarea
                aria-label="Steering message"
                value={steerMessage}
                onChange={setSteerMessage}
                placeholder="Add guidance for the agent"
                className={styles.dialogInput}
              />
            </>
          )}

          {dialog?.kind === "cancel" && (
            <>
              <Dialog.Title>Cancel {dialog.row.cardId}</Dialog.Title>
              <Dialog.Description>
                Request cancellation from the planner and optionally edit the
                reason.
              </Dialog.Description>
              <FieldText
                aria-label="Cancel reason"
                value={cancelReason}
                onChange={setCancelReason}
              />
            </>
          )}

          {dialogError && (
            <div className={classNames(styles.alert, styles.alertDanger)}>
              <Icon icon={CircleAlert} size="sm" tone="danger" />
              <span>{dialogError}</span>
            </div>
          )}

          <div className={styles.dialogActions}>
            <Button
              variant="soft"
              onClick={closeDialog}
              disabled={isSubmitting}
            >
              {dialog?.kind === "queued" ? "Close" : "Cancel"}
            </Button>
            {dialog?.kind === "steer" && (
              <Button
                variant="primary"
                leftIcon={isSubmitting ? LoaderCircle : Send}
                onClick={submitSteer}
                disabled={isSubmitting || !steerMessage.trim()}
              >
                Send steer
              </Button>
            )}
            {dialog?.kind === "cancel" && (
              <Button
                variant="danger"
                leftIcon={isSubmitting ? LoaderCircle : CircleStop}
                onClick={submitCancel}
                disabled={isSubmitting}
              >
                Confirm cancel
              </Button>
            )}
          </div>
        </Dialog.Content>
      </Dialog>
    </div>
  );
};

export const AgentStatusView: React.FC<AgentStatusViewProps> = ({
  toolCall,
  suppliedResult,
  dialogInPreview,
}) => {
  const chatId = useThreadId();
  const unrecorded = useUnrecordedResultState(toolCall.id);
  const dispatch = useAppDispatch();

  const maybeResult = useAppSelector(
    (state) =>
      suppliedResult ??
      selectToolResultByThreadAndId(state, chatId, toolCall.id),
  );
  const content =
    maybeResult && typeof maybeResult.content === "string"
      ? maybeResult.content
      : null;
  const report = useMemo(
    () => (content ? parseAgentStatusOutput(content) : null),
    [content],
  );

  const alerts = report
    ? mergeAgentAlerts(report.alerts, countAgentAlerts(report.rows))
    : EMPTY_ALERTS;
  const parsed = report !== null && report.roster !== "unparsed";
  const dialog = useMemo(
    () =>
      !dialogInPreview &&
      maybeResult &&
      !maybeResult.tool_failed &&
      maybeResult.tool_call_id === toolCall.id
        ? agentDialogRoster("check_agents", {}, content)
        : null,
    [content, dialogInPreview, maybeResult, toolCall.id],
  );
  const rowCount = parsed ? report.rows.length : null;
  const failed = maybeResult?.tool_failed === true;
  const status: TranscriptStatus = !maybeResult
    ? unrecorded.status
    : failed
      ? "failed"
      : alerts.failed > 0
        ? "failed"
        : alerts.approval > 0 || alerts.stuck > 0
          ? "needs_you"
          : "done";
  const statusLabel = !maybeResult
    ? unrecorded.statusLabel
    : !failed && alerts.failed > 0
      ? `${alerts.failed} failed`
      : alerts.approval > 0
        ? `${alerts.approval} need approval`
        : alerts.stuck > 0
          ? `${alerts.stuck} stuck`
          : undefined;
  const facts = parsed
    ? [
        { label: "Agents", value: String(rowCount) },
        ...(report.coverage
          ? [{ label: "Coverage", value: report.coverage }]
          : []),
        {
          label: "Alerts",
          value: `${alerts.stuck} stuck · ${alerts.failed} failed · ${alerts.approval} approval`,
        },
      ]
    : [];

  const handleSubmitCommand = useCallback(
    async (command: string) => {
      await dispatch(
        sendChatSubmission({ chatId, content: command, priority: true }),
      );
    },
    [chatId, dispatch],
  );

  return (
    <TranscriptItem
      data-testid="agent-status-view"
      preview={dialog && <AgentDialog {...dialog} />}
      icon={<Settings aria-hidden />}
      verb="Agents"
      target={rowCount !== null ? `${rowCount} cards` : undefined}
      status={status}
      statusLabel={statusLabel}
      summary={facts}
      output={
        parsed ? (
          <AgentStatusContent
            report={report}
            onSubmitCommand={handleSubmitCommand}
            actionsDisabled={!chatId || failed}
          />
        ) : undefined
      }
      error={failed ? content : undefined}
      raw={[
        { label: "Arguments", value: toolCall.function.arguments },
        ...(content !== null ? [{ label: "Response", value: content }] : []),
      ]}
      openKey={toolCall.id ? `agent_status:${toolCall.id}` : undefined}
      defaultOpen={status === "needs_you"}
    />
  );
};

export default AgentStatusView;
