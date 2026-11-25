import { parseNativeApprovals } from "../../../services/refact/buddyApprovals";
import { parseNativeDecisionSnapshot } from "../../../services/refact/buddyDecisions";
import { isAttentionSnapshot } from "../../../services/refact/buddyCompanion";
import { parseNativeWork } from "../../../services/refact/buddyNativeWork";
import { isRecord } from "../../../utils/isRecord";
import { BuddyPayloadError } from "./envelope";
import { useBuddyProjection } from "./useBuddyProjection";

function ready(body: Record<string, unknown>): void {
  if (body.status === "unavailable")
    throw new BuddyPayloadError("Buddy's project is not available");
  if (body.status === "busy")
    throw new BuddyPayloadError(
      "Open chats are busy; try refreshing the snapshot",
    );
  if (body.status !== "ready")
    throw new BuddyPayloadError("Invalid native Buddy status");
}

function truncated(body: Record<string, unknown>): boolean {
  if (typeof body.truncated !== "boolean")
    throw new BuddyPayloadError("Invalid native Buddy coverage");
  return body.truncated;
}

function string(value: unknown): value is string {
  return typeof value === "string" && value.length > 0;
}

function count(value: unknown): value is number {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= 0;
}

export function parseNativeWorkBody(body: Record<string, unknown>) {
  ready(body);
  return {
    ...parseNativeWork({ ...body, schema_version: 1 }),
    truncated: truncated(body),
  };
}

export function parseNativeAttentionBody(body: Record<string, unknown>) {
  ready(body);
  const snapshot = { ...body, schema_version: 1 };
  if (
    !isAttentionSnapshot(snapshot) ||
    snapshot.rows.length > 100 ||
    snapshot.busy_chat_ids.length > 100
  )
    throw new BuddyPayloadError("Invalid native attention snapshot");
  return { ...snapshot, truncated: truncated(body) };
}

export function parseNativeDecisionsBody(body: Record<string, unknown>) {
  ready(body);
  const snapshot = parseNativeDecisionSnapshot({ ...body, schema_version: 1 });
  if (
    !Array.isArray(body.recent) ||
    body.recent.length > 64 ||
    snapshot.questions.some((row) => row.question.status !== "pending")
  )
    throw new BuddyPayloadError("Invalid native decision coverage");
  const recent = body.recent.map((row: unknown) => {
    if (
      !isRecord(row) ||
      !string(row.project_root) ||
      row.project_root !== snapshot.project_root ||
      !string(row.chat_id) ||
      !string(row.tool_call_id) ||
      !count(row.asked_at_ms) ||
      typeof row.durable !== "boolean" ||
      (row.durable
        ? row.status !== "answered" && row.status !== "cancelled"
        : row.status !== null)
    )
      throw new BuddyPayloadError("Invalid native question resolution");
    return {
      project_root: row.project_root,
      chat_id: row.chat_id,
      tool_call_id: row.tool_call_id,
      asked_at_ms: row.asked_at_ms,
      durable: row.durable,
      status: row.status as "answered" | "cancelled" | null,
    };
  });
  return { ...snapshot, recent };
}

export function parseNativeApprovalsBody(body: Record<string, unknown>) {
  ready(body);
  const snapshot = parseNativeApprovals({ ...body, schema_version: 1 });
  if (!Array.isArray(body.receipts) || body.receipts.length > 64)
    throw new BuddyPayloadError("Invalid native approval receipts");
  const receipts = body.receipts.map((row: unknown) => {
    if (
      !isRecord(row) ||
      row.schema_version !== 1 ||
      row.project_root !== snapshot.project_root ||
      !string(row.engine_identity) ||
      !string(row.chat_id) ||
      !string(row.client_request_id) ||
      !string(row.request_identity) ||
      !string(row.target_id) ||
      !string(row.source_version) ||
      !string(row.payload_hash) ||
      !string(row.status) ||
      !string(row.followup) ||
      !count(row.version) ||
      !count(row.decision_version) ||
      (row.accepted !== null && typeof row.accepted !== "boolean") ||
      [row.source_user_id, row.reason, row.message_id].some(
        (value) => value !== null && typeof value !== "string",
      )
    )
      throw new BuddyPayloadError("Invalid native approval receipt");
    return {
      chat_id: row.chat_id,
      client_request_id: row.client_request_id,
      target_id: row.target_id,
      status: row.status,
      followup: row.followup,
    };
  });
  return { ...snapshot, receipts };
}

export const useBuddyNativeWork = (skip = false) =>
  useBuddyProjection("buddy.work", parseNativeWorkBody, skip);
export const useBuddyNativeDecisions = (skip = false) =>
  useBuddyProjection("buddy.decisions", parseNativeDecisionsBody, skip);
export const useBuddyNativeApprovals = () =>
  useBuddyProjection("buddy.approvals", parseNativeApprovalsBody);
export const useBuddyNativeAttention = (skip = false) =>
  useBuddyProjection("buddy.attention", parseNativeAttentionBody, skip);
