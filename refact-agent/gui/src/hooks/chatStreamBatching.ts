import type { DeltaOp } from "../services/refact/chatSubscription";
import {
  isThinkingBlocksDelta,
  isToolCallDelta,
  type BackgroundAgentSummary,
} from "../services/refact/types";
import {
  hasThinkingText,
  isActivateSkillOnly,
} from "../components/ChatContent/ChatContentDisplayItems";

export const MAX_MERGED_DELTA_OPS = 256;
export const MAX_BUFFERED_STREAM_TEXT_UNITS = 2_000_000;

const ACTIVE_SMALL_STREAM_TEXT_UNITS = 8_192;
const ACTIVE_SMALL_STREAM_FLUSH_MS = 50;
const ACTIVE_LARGE_STREAM_FLUSH_MS = 125;
const BACKGROUND_STREAM_FLUSH_MS = 750;
const ACTIVE_SUBCHAT_FLUSH_MS = 125;
const BACKGROUND_SUBCHAT_FLUSH_MS = 750;

export function streamDeltaTextUnits(ops: DeltaOp[]): number {
  let textUnits = 0;
  for (const op of ops) {
    if (
      op.op === "append_content" ||
      op.op === "append_reasoning" ||
      op.op === "set_reasoning"
    ) {
      textUnits += op.text.length;
    }
  }
  return textUnits;
}

export function hasAnswerStreamDelta(ops: DeltaOp[]): boolean {
  return ops.some((op) => op.op === "append_content" && /\S/.test(op.text));
}

export function hasVisibleStreamDelta(ops: DeltaOp[]): boolean {
  if (hasAnswerStreamDelta(ops)) return true;
  let calls: DeltaOp | undefined;
  for (const op of ops) {
    if (op.op === "set_tool_calls") calls = op;
  }
  if (isToolCallDelta(calls) && isActivateSkillOnly(calls.tool_calls))
    return false;
  return ops.some((op) => {
    switch (op.op) {
      case "append_reasoning":
      case "set_reasoning":
        return /\S/.test(op.text);
      case "set_tool_calls":
        return op.tool_calls.length > 0;
      case "set_thinking_blocks": {
        const thinking = { thinking_blocks: op.blocks };
        return isThinkingBlocksDelta(thinking) && hasThinkingText(thinking);
      }
      case "add_citation":
      case "add_server_content_block":
        return true;
      default:
        return false;
    }
  });
}

export function streamDeltaFlushDelayMs(
  isActive: boolean,
  streamedTextUnits: number,
): number {
  if (!isActive) return BACKGROUND_STREAM_FLUSH_MS;
  return streamedTextUnits < ACTIVE_SMALL_STREAM_TEXT_UNITS
    ? ACTIVE_SMALL_STREAM_FLUSH_MS
    : ACTIVE_LARGE_STREAM_FLUSH_MS;
}

export function subchatFlushDelayMs(isActive: boolean): number {
  return isActive ? ACTIVE_SUBCHAT_FLUSH_MS : BACKGROUND_SUBCHAT_FLUSH_MS;
}

export function backgroundAgentFlushDelayMs(isActive: boolean): number {
  return subchatFlushDelayMs(isActive);
}

export function isImmediateBackgroundAgentUpdate(
  agent: BackgroundAgentSummary,
): boolean {
  return agent.status !== "running" && agent.status !== "queued";
}
