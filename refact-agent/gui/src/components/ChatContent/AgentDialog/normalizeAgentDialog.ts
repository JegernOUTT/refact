import type { AgentDialogBubbleProps } from "./AgentDialogBubble";

export type SubagentLaunchReceipt = {
  preview: boolean;
  failed: boolean;
  task: unknown;
  activeChatId: string | undefined;
  agentId: string | null;
  kind: string | null;
  status: string | null;
  parentChatId: string | null;
  childChatId: string | null;
};

function present(value: string | null | undefined): value is string {
  return typeof value === "string" && value.trim() !== "";
}

export function subagentAssignmentDialog(
  receipt: SubagentLaunchReceipt,
): AgentDialogBubbleProps | null {
  const { task, agentId, parentChatId, childChatId, activeChatId } = receipt;
  if (receipt.kind !== "subagent" || receipt.status !== "queued") return null;
  if (receipt.preview || receipt.failed) return null;
  if (typeof task !== "string" || task.trim() === "") return null;
  if (!present(agentId) || !present(parentChatId) || !present(childChatId)) {
    return null;
  }
  if (childChatId === parentChatId) return null;
  if (present(activeChatId) && activeChatId !== parentChatId) return null;
  return {
    ariaLabel: `Assignment from chat ${parentChatId} to chat ${childChatId}`,
    direction: "outgoing",
    sender: { id: parentChatId, name: null, kind: "agent" },
    recipient: { id: childChatId, name: null, kind: "agent" },
    label: "Assignment",
    body: task,
  };
}
