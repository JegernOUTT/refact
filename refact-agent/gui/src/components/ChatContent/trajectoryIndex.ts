import type { PythonRunState } from "../../features/Chat/Thread/types";
import {
  eventContentText,
  isMessageAuthor,
  type AssistantMessage,
  type EventMessage,
  type PythonApprovalRequest,
  type ToolCall,
  type UserMessage,
} from "../../services/refact/types";
import { collectErrorTexts } from "../../services/refact/recoveryPresentation";
import { humanizeIdentifier } from "../../utils/displayNames";
import { normalizeToolName } from "../../utils/toolNameAliases";
import type { ArchivedChatRow } from "./LoadChatHistory";
import type { ResultIndex } from "./ArchivedResults";
import { EDIT_TOOLS, type DisplayItem } from "./ChatContentDisplayItems";
import {
  hasFailedDelivery,
  launchStatus,
  type BackgroundAgents,
  toolRunCallState,
  isGenuineRequest,
  isInterruptedAssistant,
  type TranscriptDisplayItem,
} from "./toolRunGroups";
import { eventMessageTone } from "./EventRow/eventSubkind";
import { FINAL_REPORT_TOOLS } from "./finalReportLatest";
import { pythonRunResult } from "./ToolCard/pythonRunResult";
import {
  scriptArgs,
  scriptTitle,
  summarizePythonArgs,
} from "./ToolCard/pythonDisplay";
import { pythonAgentDialogs } from "./AgentDialog/pythonAgentDialog";
import { childResultDialog } from "./AgentDialog/agentEventDialog";
import type { AgentDialogParty, AgentDialogProps } from "./AgentDialog";

export type TrajectoryRow = TranscriptDisplayItem | ArchivedChatRow;
export type Location = {
  messageIndex: number;
  messageId?: string;
  memberKey: string;
  rowKey: string;
  toolId?: string;
  nested?: { id: string; seq: number };
  thought?: boolean;
  prose?: boolean;
  query?: string;
  grouped?: boolean;
};
export const filters = {
  sections: "Requests & reports",
  reports: "Reports",
  all: "Everything",
  people: "People",
  agents: "Agents",
  thoughts: "Thoughts",
  tools: "Tools",
  edits: "Edits",
  events: "Events",
  issues: "Failures & approvals",
};
export type Filter = keyof typeof filters;
type Category = Exclude<Filter, "all" | "sections">;
export type Destination = {
  location: Location;
  label: string;
  text: string;
  category: Category;
  section?: boolean;
  issue: boolean;
  search?: string[];
};
export type Participant = {
  id: string;
  name: string;
  kind: "agent" | "person";
  location: Location;
};
export function rowItem(row: TrajectoryRow) {
  return row.type === "archived" ? row.item : row;
}
export function members(row: TrajectoryRow) {
  const item = rowItem(row);
  return item?.type === "tool_run" ? item.members : item ? [item] : [];
}
export function locationOf(row: TrajectoryRow, item: DisplayItem): Location {
  return {
    rowKey: row.key,
    memberKey: item.key,
    grouped: rowItem(row)?.type === "tool_run",
    messageId:
      "message" in item
        ? item.message.message_id
        : item.type === "event"
          ? item.event.message_id
          : undefined,
    messageIndex:
      item.messageIndex + (row.type === "archived" ? row.messageOffset : 0),
  };
}
export function assistantCalls(
  item: Extract<DisplayItem, { type: "assistant" }>,
): ToolCall[] {
  return [
    ...(item.view?.toolCalls ?? item.message.tool_calls ?? []),
    ...(!item.view || item.view.serverTools
      ? item.message.server_executed_tools ?? []
      : []),
  ];
}
/** The last loaded message up to where one that is gone used to be. */
export function locateUpTo(rows: TrajectoryRow[], messageIndex: number) {
  for (let index = rows.length - 1; index >= 0; index--) {
    const row = rows[index];
    const item = members(row)
      .filter((entry) => locationOf(row, entry).messageIndex <= messageIndex)
      .at(-1);
    if (item) return { index, key: item.key };
  }
  return undefined;
}
export function locate(rows: TrajectoryRow[], target: Location) {
  const direct = rows.findIndex((row) => row.key === target.rowKey);
  if (direct >= 0 && !rowItem(rows[direct]))
    return { index: direct, key: target.memberKey };
  let fallback: { index: number; key: string } | undefined;
  for (let index = 0; index < rows.length; index++) {
    const row = rows[index];
    for (const item of members(row)) {
      const candidate = locationOf(row, item);
      if (
        target.messageId
          ? candidate.messageId !== target.messageId
          : candidate.messageIndex !== target.messageIndex
      )
        continue;
      const match = { index, key: item.key };
      if (
        target.toolId &&
        item.type === "assistant" &&
        assistantCalls(item).some((call) => call.id === target.toolId)
      )
        return match;
      if (
        target.thought &&
        item.type === "assistant" &&
        item.view?.reasoning !== false
      )
        return match;
      if (!target.toolId && !target.thought && target.memberKey === item.key)
        return match;
      fallback ??= match;
    }
  }
  return fallback;
}

function userText({ content }: UserMessage) {
  return typeof content === "string"
    ? content
    : content
        .map((part) =>
          "m_type" in part
            ? part.m_type === "text"
              ? part.m_content
              : ""
            : part.type === "text"
              ? part.text
              : "",
        )
        .join(" ");
}
function reasoning(message: AssistantMessage) {
  if (message.reasoning_content?.trim()) return message.reasoning_content;
  return (message.thinking_blocks ?? [])
    .flatMap((block) => [
      block.thinking,
      ...(block.summary ?? []).map((entry) =>
        entry?.type === "summary_text" && typeof entry.text === "string"
          ? entry.text
          : "",
      ),
    ])
    .filter(Boolean)
    .join(" ");
}
export function messageTime(message: AssistantMessage | UserMessage) {
  if (message.role === "user" && isMessageAuthor(message.author))
    return message.author.at_ms;
  if (!message.extra) return undefined;
  for (const key of ["created_at_ms", "at_ms", "timestamp_ms"]) {
    const value = message.extra[key];
    if (
      typeof value === "number" &&
      Number.isSafeInteger(value) &&
      value > 0 &&
      Number.isFinite(new Date(value).getTime())
    )
      return value;
  }
  return undefined;
}
export function iterationBounds(
  rows: TrajectoryRow[],
  results?: ResultIndex,
  live?: Record<string, PythonRunState>,
) {
  let first: number | undefined, last: number | undefined;
  function include(start?: number, end?: number) {
    if (!start || start <= 0 || !Number.isFinite(new Date(start).getTime()))
      return;
    first = Math.min(first ?? start, start);
    if (end && end >= start && Number.isFinite(new Date(end).getTime()))
      last = Math.max(last ?? end, end);
  }
  for (let i = rows.length - 1; i >= 0; i--) {
    const row = rows[i];
    if (!rowItem(row)) break;
    const items = members(row);
    for (let j = items.length - 1; j >= 0; j--) {
      const item = items[j];
      if (
        (item.type === "user" || item.type === "deferred") &&
        item.message.role === "user" &&
        isGenuineRequest(item.message)
      ) {
        const start = messageTime(item.message);
        return {
          request: locationOf(row, item),
          start: start ?? first,
          last,
          approximate: start === undefined,
        };
      }
      if (item.type !== "assistant") continue;
      const at = messageTime(item.message);
      if (at) last = Math.max(last ?? at, at);
      for (const call of assistantCalls(item)) {
        const id = call.id ?? "";
        const archive =
          item.archivedResults ??
          (row.type === "archived" ? row.results : undefined);
        const page = archive ?? results;
        const run =
          normalizeToolName(call.function.name) === "python"
            ? pythonRunResult(item.jobResultsByToolId, id, page?.get(id)).extra
            : undefined;
        const observed = archive ? undefined : live?.[id]?.started_at_ms;
        include(call.started_at_ms, call.completed_at_ms);
        include(run?.started_at_ms ?? observed, run?.finished_at_ms);
      }
    }
  }
  return { request: undefined, start: first, last, approximate: true };
}
export function formatIteration(ms: number) {
  const seconds = Math.floor(ms / 1000),
    minutes = Math.floor(seconds / 60),
    hours = Math.floor(minutes / 60);
  const pair = (n: number) => String(n % 60).padStart(2, "0");
  if (hours) return `${hours}h ${pair(minutes)}m ${pair(seconds)}s`;
  if (minutes) return `${minutes}m ${pair(seconds)}s`;
  return `${seconds}s`;
}

function filesFor<T>(files: Partial<Record<string, T[]>>, id: string) {
  return files[id] ?? [];
}

export function trajectoryIndex(
  rows: TrajectoryRow[],
  chatId: string,
  results: ResultIndex,
  {
    live,
    approvals = [],
    pauses = [],
    folded,
    agents = {},
  }: {
    live?: Record<string, PythonRunState>;
    approvals?: readonly PythonApprovalRequest[];
    pauses?: readonly { tool_call_id: string }[];
    folded?: ReadonlyMap<string, EventMessage>;
    agents?: BackgroundAgents;
  } = {},
) {
  const entries: Destination[] = [];
  const people = new Map<string, Participant>();
  let reply: Destination | undefined;
  function finish() {
    if (reply) {
      reply.section = true;
      reply.category = "reports";
      reply = undefined;
    }
  }
  function addParty(party: AgentDialogParty | undefined, location: Location) {
    if (!party?.name) return;
    people.set(`${party.kind}:${party.id}`, {
      ...party,
      name: party.name,
      location,
    });
  }
  function dialogue(dialog: AgentDialogProps | undefined, location: Location) {
    if (dialog?.variant !== "bubble") return;
    addParty(dialog.sender, location);
    addParty(dialog.recipient, location);
    return [
      dialog.sender.name,
      dialog.recipient?.name,
      dialog.label,
      dialog.body,
    ].join(" ");
  }
  for (const row of rows) {
    for (const item of members(row)) {
      const location = locationOf(row, item);
      const add = (
        category: Category,
        label: string,
        text: string,
        section = false,
        where = location,
        search?: string[],
        issue = category === "issues",
      ) => {
        const entry = {
          category,
          label,
          text,
          location: where,
          section: section || issue,
          issue,
          search,
        };
        entries.push(entry);
        return entry;
      };
      switch (item.type) {
        case "user": {
          if (!isGenuineRequest(item.message)) {
            add("events", "Tool result", userText(item.message));
            break;
          }
          finish();
          const author = item.message.author;
          const name = isMessageAuthor(author) ? author.name : undefined;
          if (name && author) addParty({ ...author, kind: "person" }, location);
          add(
            "people",
            name ? `Request · ${name}` : "Request",
            userText(item.message),
            true,
          );
          break;
        }
        case "assistant": {
          const { message, view } = item;
          const archive =
            item.archivedResults ??
            (row.type === "archived" ? row.results : undefined);
          const page = archive ?? results;
          if (view?.reasoning !== false) {
            const text = reasoning(message);
            if (text)
              add("thoughts", "Thought", text, false, {
                ...location,
                thought: true,
              });
          }
          if (message.finish_reason === "error")
            add("issues", "Error", message.content ?? "");
          else if (view?.prose !== false && message.content?.trim()) {
            const body = dialogue(
              childResultDialog(message, chatId) ?? undefined,
              location,
            );
            const entry = add(
              body ? "agents" : "people",
              body ? "Result" : "Reply",
              body ?? message.content,
              Boolean(body),
              { ...location, prose: true },
            );
            if (
              !body &&
              !isInterruptedAssistant(message) &&
              !item.isStreaming &&
              message.finish_reason !== "abort"
            )
              reply = entry;
            if (!people.has(`agent:${chatId}`))
              addParty(
                { name: "Lead agent", id: chatId, kind: "agent" },
                location,
              );
          }
          for (const call of assistantCalls(item)) {
            const id = call.id ?? "",
              name = normalizeToolName(call.function.name) ?? "tool";
            const where = { ...location, toolId: call.id };
            const result = page.get(id);
            const agent =
              name === "subagent" ? launchStatus(agents, result) : undefined;
            const report = FINAL_REPORT_TOOLS.has(name),
              issue =
                name === "ask_questions" ||
                agent === "failed" ||
                agent === "needs_you" ||
                (!archive &&
                  pauses.some((reason) => reason.tool_call_id === id)) ||
                hasFailedDelivery(item, id) ||
                toolRunCallState(
                  call,
                  message,
                  result,
                  archive ? undefined : folded?.get(id),
                  chatId,
                ).failed;
            const args = call.function.arguments;
            const attachments = [
              ...filesFor(item.contextFilesByToolId, id),
              ...filesFor(item.diffsByToolId, id),
            ].map((file) => file.file_name);
            const output = eventContentText(result?.content);
            if (name !== "python") {
              add(
                report
                  ? "reports"
                  : EDIT_TOOLS.has(name)
                    ? "edits"
                    : item.dialogCallIds?.includes(id)
                      ? "agents"
                      : "tools",
                report ? "Report" : humanizeIdentifier(name),
                summarizePythonArgs(args) || attachments.join(", ") || output,
                report,
                where,
                [name, args, output, ...attachments],
                issue,
              );
              continue;
            }
            const { extra, message: stored } = pythonRunResult(
              item.jobResultsByToolId,
              id,
              result,
            );
            const title = scriptTitle({
              ...scriptArgs(args),
              storedDescription: extra?.description,
              codePreview: extra?.code_preview,
            }).text;
            const calls =
              extra?.calls ?? (!archive ? live?.[id]?.calls : undefined) ?? [];
            const dialogs = new Map(
              pythonAgentDialogs(extra, stored, chatId).map(
                ({ record, dialog }) => [record.seq, dialog],
              ),
            );
            const pending =
              !extra && !archive
                ? approvals.filter((approval) => approval.tool_call_id === id)
                : [];
            let hasNestedApproval = false;
            for (const record of calls) {
              const child = {
                ...where,
                nested: { id: record.call_id, seq: record.seq },
              };
              const dialog = dialogs.get(record.seq);
              const body =
                dialog && dialog.variant !== "delivery"
                  ? dialogue(dialog, child)
                  : undefined;
              const launch =
                record.tool === "subagent" && dialog?.variant === "bubble"
                  ? launchStatus(agents, record.native)
                  : undefined;
              const waiting = pending.some(
                (approval) =>
                  approval.call_id === record.call_id &&
                  approval.run_id === live?.[id]?.run_id,
              );
              hasNestedApproval ||= waiting;
              const needsAttention =
                waiting ||
                launch === "failed" ||
                launch === "needs_you" ||
                record.status === "failed" ||
                record.status === "denied";
              const edit =
                EDIT_TOOLS.has(record.tool) ||
                record.diffs.length > 0 ||
                Boolean(record.changed_files?.length);
              add(
                body ? "agents" : edit ? "edits" : "tools",
                record.tool === "cat"
                  ? "Read"
                  : record.tool === "shell"
                    ? "Run"
                    : humanizeIdentifier(record.tool),
                body ??
                  (summarizePythonArgs(record.args_preview) || record.summary),
                false,
                child,
                [
                  record.tool,
                  record.args_preview,
                  record.summary,
                  ...(record.changed_files ?? []).map((file) => file.file_name),
                ],
                needsAttention,
              );
            }
            const needsAttention =
              issue ||
              (pending.length > 0 && !hasNestedApproval) ||
              extra?.status === "failed" ||
              extra?.status === "timed_out" ||
              extra?.status === "limit_exceeded";
            add(
              "tools",
              title,
              extra ? extra.result_preview || extra.stdout_preview : "",
              false,
              where,
              [args, output, ...attachments],
              needsAttention,
            );
          }
          break;
        }
        case "event": {
          const text =
            dialogue(item.dialog, location) ??
            eventContentText(item.event.content);
          const report =
            item.event.subkind === "verifier_report" ||
            (item.dialog?.variant === "bubble" &&
              ["Result", "Report"].includes(item.dialog.label));
          const issue =
            eventMessageTone(item.event) === "danger" ||
            item.event.subkind === "tool_decision" ||
            item.event.source === "agents.approval";
          add(
            report
              ? "reports"
              : issue
                ? "issues"
                : item.dialog
                  ? "agents"
                  : "events",
            item.dialog?.variant === "bubble"
              ? item.dialog.label
              : humanizeIdentifier(item.event.subkind),
            text,
            report || issue,
            location,
            [item.event.source],
            issue,
          );
          break;
        }
        case "error":
          add(
            "issues",
            "Error",
            collectErrorTexts(item.errors).join(" "),
            true,
          );
          break;
        case "skill_report":
          add("reports", item.skillName, item.report, true);
          break;
        case "skill_activated":
          add("events", "Skill activated", item.name);
          break;
        case "context_files":
          add(
            "events",
            "Context added",
            item.files.map((f) => f.file_name).join(", "),
          );
          break;
        case "diff_group":
          add(
            "edits",
            "Changes",
            item.diffs
              .flatMap((diff) => diff.content.map((file) => file.file_name))
              .join(", "),
          );
          break;
        case "plain_text":
          add(
            item.goalCompletion ? "reports" : "events",
            item.goalCompletion ? "Report" : "Note",
            item.content,
            item.goalCompletion,
          );
          break;
        case "summarization":
          add("events", "Earlier context summarized", item.message.content);
          break;
        case "tool_job_result":
          add(
            item.result.message.role === "tool" &&
              item.result.message.tool_failed
              ? "issues"
              : "tools",
            humanizeIdentifier(item.result.toolName),
            eventContentText(item.result.message.content),
          );
          break;
        case "system":
          add("events", "System", item.content);
          break;
        case "trace": {
          const message = item.message;
          if (message.role === "user" && isMessageAuthor(message.author))
            addParty({ ...message.author, kind: "person" }, location);
          add(
            "events",
            message.role,
            JSON.stringify(message),
            message.role === "user",
          );
          break;
        }
        case "deferred":
          if (item.message.role === "error") {
            add("issues", "Error", item.message.content);
            break;
          }
          if (item.message.role === "context_file") {
            add(
              "events",
              "Context added",
              Array.isArray(item.message.content)
                ? item.message.content.map((file) => file.file_name).join(", ")
                : "",
            );
            break;
          }
          if (item.message.role === "user" && isGenuineRequest(item.message)) {
            finish();
            add("people", "Request", userText(item.message), true);
            break;
          }
          add(
            "events",
            "Message details",
            eventContentText(item.message.content),
          );
          break;
      }
    }
  }
  finish();
  return { entries, people: [...people.values()] };
}
export function destinations(
  entries: Destination[],
  filter: Filter,
  query: string,
) {
  const terms = query.trim().toLowerCase().split(/\s+/u).filter(Boolean);
  return entries.filter((entry) => {
    if (
      filter === "sections"
        ? !entry.section
        : filter !== "all" &&
          !(filter === "issues" && entry.issue) &&
          entry.category !== filter &&
          !(filter === "tools" && entry.location.toolId)
    )
      return false;
    return terms.every((term) =>
      [entry.label, entry.text, ...(entry.search ?? [])].some((value) =>
        value.toLowerCase().includes(term),
      ),
    );
  });
}
