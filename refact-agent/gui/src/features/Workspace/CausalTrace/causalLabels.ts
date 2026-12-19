import type {
  CausalEvent,
  CausalKind,
  CausalPage,
} from "../../../services/refact/causalTypes";
import { humanizeIdentifier } from "../../../utils/displayNames";

const kindTitles: Record<CausalKind, string> = {
  delivery: "Message delivered",
  spawn: "Agent started",
  completion: "Agent finished",
  question: "Question asked",
  evidence: "Evidence recorded",
  decision: "Decision made",
};

/** What happened, in words, for one recorded step. */
export function eventTitle(event: CausalEvent): string {
  return kindTitles[event.kind];
}

const runtimeLabels: Record<string, string | undefined> = {
  trajectory: "Chat",
  background_agent: "Background agent",
  task_agent: "Task agent",
};

export function runtimeLabel(runtime: string): string {
  return runtimeLabels[runtime] ?? humanizeIdentifier(runtime);
}

/** Short, readable form of an opaque id; the full id stays available. */
export function shortId(id: string): string {
  return id.length <= 14 ? id : `${id.slice(0, 6)}…${id.slice(-6)}`;
}

/** How a cause reads: its step title when this page holds it. */
export function causeTitle(page: CausalPage, id: string): string | undefined {
  const event = page.events.find((held) => held.event_id === id);
  return event ? eventTitle(event) : undefined;
}

/**
 * The step a chat's causal history starts from: the event recorded when the
 * chat was spawned. Chats that were not spawned by another chat have none, and
 * the trace then reports a gap instead of inventing a start.
 */
export function chatStartEvent(chatId: string): string {
  return `spawn:${chatId}`;
}
