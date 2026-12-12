import { LayoutGrid, MessageSquare, Send } from "lucide-react";
import { humanizeIdentifier } from "../../../utils/displayNames";
import { isRecord } from "../../../utils/isRecord";
import { nonBlank } from "../../ChatContent/AgentDialog/agentRoute";
import type {
  AgentDialogCardProps,
  AgentDialogCardRow,
} from "../../ChatContent/AgentDialog";
import { parseAgentStatusOutput } from "../../ChatContent/AgentStatusModel";
import { discoveryResult } from "./compactCollaboration";
import {
  detailValue,
  headingTitle,
  type RecordValue,
} from "./agenticRowShared";
import { parseOverviewAgents } from "./agenticRowAgents";

function statusChip(
  raw: string,
): Pick<AgentDialogCardRow, "status" | "statusTone" | "statusCheck"> {
  const word = raw.replace(/^(?:⏳|🟢|✋|✅|❌|⏹|⚠|🔒|⏸)\s+/u, "");
  if (word === "completed" || word === "done")
    return { status: "Done", statusTone: "success", statusCheck: true };
  if (word === "waiting_for_approval" || word === "waiting for approval")
    return { status: "Needs approval", statusTone: "warning" };
  return {
    status: word.includes("(") ? word : humanizeIdentifier(word),
    statusTone: ["closed", "cancelled"].includes(word) ? "muted" : "warning",
  };
}

function uniqueRows(
  via: string,
  heading: string,
  rows: AgentDialogCardRow[],
): AgentDialogCardProps | null {
  if (new Set(rows.map((row) => row.id)).size !== rows.length) return null;
  return { variant: "card", heading, via, rows };
}

export function agentDialogRoster(
  name: string,
  args: RecordValue,
  content: string | null,
  extra?: RecordValue,
): AgentDialogCardProps | null {
  const rows: AgentDialogCardRow[] = [];
  if (name === "agent_list") {
    const roster = extra?.agent_dialog_roster;
    if (!isRecord(roster) || !Array.isArray(roster.rows)) return null;
    for (const item of roster.rows) {
      if (
        !isRecord(item) ||
        !nonBlank(item.agent_id) ||
        typeof item.title !== "string" ||
        !nonBlank(item.status)
      )
        return null;
      rows.push({
        id: item.agent_id,
        name: item.agent_id,
        secondary: item.title,
        avatar: true,
        ...statusChip(item.status),
      });
    }
    return uniqueRows(
      name,
      rows.length ? "Subagents" : "No matching subagents",
      rows,
    );
  }
  if (name === "agent_mailbox") {
    const mailbox = extra?.mailbox;
    if (
      !isRecord(mailbox) ||
      !Array.isArray(mailbox.rows) ||
      typeof mailbox.limit !== "number" ||
      typeof mailbox.total !== "number" ||
      typeof mailbox.offset !== "number" ||
      mailbox.offset < 0 ||
      mailbox.limit < 1 ||
      mailbox.rows.length > mailbox.limit ||
      mailbox.rows.length > mailbox.total
    )
      return null;
    for (const item of mailbox.rows) {
      if (
        !isRecord(item) ||
        !nonBlank(item.delivery_id) ||
        !nonBlank(item.status)
      )
        return null;
      rows.push({
        id: item.delivery_id,
        name: item.delivery_id,
        icon: Send,
        secondary: nonBlank(item.preview) ? item.preview : null,
        status: humanizeIdentifier(item.status),
      });
    }
    return uniqueRows(name, "Mailbox", rows);
  }
  if (!content) return null;
  if (
    name === "agent_status" &&
    nonBlank(args.agent_id) &&
    detailValue(content, "Agent ID") === args.agent_id
  ) {
    const status = detailValue(content, "Status");
    if (!status) return null;
    return uniqueRows(name, "Status", [
      {
        id: args.agent_id,
        name: args.agent_id,
        secondary: detailValue(content, "Progress") ?? headingTitle(content),
        avatar: true,
        ...statusChip(status),
      },
    ]);
  }
  if (name === "agents_overview" && content.startsWith("# Agents Overview\n")) {
    const agents = parseOverviewAgents(content, () => null);
    if (!agents.length) return null;
    return uniqueRows(
      name,
      "Agents",
      agents.map((agent) => ({
        id: agent.agentId,
        name: agent.agentId,
        secondary: `${agent.title} · step ${agent.step}`,
        avatar: true,
        ...statusChip(agent.state),
      })),
    );
  }
  if (name === "check_agents") {
    const report = parseAgentStatusOutput(content);
    if (report?.roster !== "parsed" || !report.rows.length) return null;
    return uniqueRows(
      name,
      "Card agents",
      report.rows.map((row) => ({
        id: row.cardId,
        name: `${row.cardId} · ${row.title}`,
        secondary: row.lastStatusUpdate ?? row.age,
        ...statusChip(
          row.approvalRequired ? "waiting_for_approval" : row.state,
        ),
      })),
    );
  }
  if (
    name === "task_questions_list" &&
    content.startsWith(
      "# Unanswered Planner Questions\n\n| Card | Title | Question ID | Urgency | Question |\n|---|---|---|---|---|\n",
    )
  ) {
    for (const line of content.trim().split("\n").slice(4)) {
      const fields = line
        .split(/(?<!\\)\|/u)
        .map((field) =>
          field.trim().replace(/\\\|/gu, "|").replace(/<br>/gu, " "),
        );
      if (fields.length !== 7 || !fields[1] || !fields[3] || !fields[5])
        return null;
      rows.push({
        id: fields[3],
        name: fields[1].replace(/`/gu, ""),
        secondary: fields[5],
        status: fields[4],
        icon: MessageSquare,
      });
    }
    return uniqueRows(name, "Open questions", rows);
  }
  if (name === "board_discover" && args.task_id === undefined) {
    const board = discoveryResult(content);
    if (board?.projection_unavailable !== false || !Array.isArray(board.cards))
      return null;
    for (const item of board.cards) {
      if (!isRecord(item) || !nonBlank(item.card_id) || !nonBlank(item.task_id))
        return null;
      rows.push({
        id: `${item.task_id}:${item.card_id}`,
        name: [item.card_id, nonBlank(item.title) && item.title]
          .filter(Boolean)
          .join(" · "),
        secondary: item.task_id,
        status: nonBlank(item.column) ? humanizeIdentifier(item.column) : null,
        icon: LayoutGrid,
      });
    }
    return uniqueRows(name, "Board · partial coverage", rows);
  }
  return null;
}
