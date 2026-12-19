import type { NativeApprovalSession } from "../../../services/refact/buddyApprovals";

function plural(count: number, noun: string): string {
  return `${count} ${noun}${count === 1 ? "" : "s"}`;
}

export function waitingApprovals(
  sessions: readonly Pick<
    NativeApprovalSession,
    "tools" | "browser_request_id"
  >[],
): number {
  return sessions.filter(
    (session) =>
      session.tools.length > 0 || Boolean(session.browser_request_id),
  ).length;
}

export function waitingSummary(
  questions: number | undefined,
  approvals: number | undefined,
  partial = false,
): string {
  if (questions === undefined || approvals === undefined) return "";
  const parts = [
    questions > 0 ? plural(questions, "question") : null,
    approvals > 0 ? plural(approvals, "approval") : null,
  ].filter((part): part is string => part !== null);
  if (parts.length === 0)
    return partial ? "" : "No questions or approvals are waiting for you.";
  const verb = questions + approvals === 1 ? "is" : "are";
  const count = parts.join(" and ");
  return `${partial ? `At least ${count}` : count} ${verb} waiting for you.`;
}
