/**
 * Collaboration DTOs (shared contract v1).
 *
 * Mirrors the engine `crate::chat::collaboration` snapshot served by
 * `GET /v1/chats/:chat_id/collaboration` and the account inbox served by
 * `GET /v1/collaboration/inbox`. All `*_ms`, `revision`, counts, turns and
 * option indexes are numbers. Optional fields may be omitted or `null`.
 */

export type ActorKind = "user" | "agent";

export interface Actor {
  id: string;
  name: string;
  kind: ActorKind;
}

/** Typed artifact anchor; a plain message thread omits it. */
export interface Anchor {
  kind: string;
  resource: string;
  revision: string;
  selection: string;
}

export interface Reply {
  id: string;
  author: Actor;
  body: string;
  created_at_ms: number;
  mentions: string[];
  ask?: boolean | null;
  run_id?: string | null;
}

export interface Thread {
  id: string;
  /** Main-conversation message the thread is anchored to. */
  message_id: string;
  anchor?: Anchor | null;
  replies: Reply[];
  following: boolean;
  unread: number;
}

export interface Reaction {
  /** Main message id or reply id. */
  message_id: string;
  emoji: string;
  actor: Actor;
}

export interface Agent {
  id: string;
  name: string;
  kind: "agent";
  status: string;
  summary?: string | null;
  files?: string[] | null;
}

export type DecisionStatus =
  | "proposed"
  | "accepted"
  | "rejected"
  | "superseded";

/** Scope labels describe reach; they never widen anyone's access. */
export type DecisionScope = "thread" | "chat" | "project" | "task";

export interface Decision {
  id: string;
  message_id: string;
  body: string;
  author: Actor;
  /** Thread reply ids (or the anchor message id) the decision cites. */
  sources: string[];
  scope: string;
  status: DecisionStatus;
  created_at_ms: number;
  /** Earlier decision this one replaces. */
  supersedes?: string | null;
}

export type QuestionPolicy =
  | "first"
  | "assigned"
  | "majority"
  | "unanimous"
  | "advisory";

/** `closed` is the terminal state of an advisory question. */
export type QuestionStatus =
  | "open"
  | "resolved"
  | "tie"
  | "disagreement"
  | "closed";

export interface Question {
  id: string;
  message_id: string;
  body: string;
  author: Actor;
  options: string[];
  policy: QuestionPolicy;
  /** Frozen voter set: user member account ids only (v1). */
  voters: string[];
  /** Account id -> chosen option index. */
  votes: Record<string, number>;
  result?: number | null;
  status: QuestionStatus;
  created_at_ms: number;
}

export type AssignmentKind =
  | "assignment"
  | "review"
  | "handoff"
  | "request"
  | "challenge"
  | "blocker";

/**
 * pending -> accepted | declined | replied;
 * accepted -> done | replied; replied -> done | replied.
 */
export type AssignmentStatus =
  | "pending"
  | "accepted"
  | "declined"
  | "replied"
  | "done";

export interface Assignment {
  id: string;
  message_id: string;
  anchor?: Anchor | null;
  body: string;
  author: Actor;
  assignee: Actor;
  kind: string;
  status: string;
  created_at_ms: number;
  reply?: string | null;
}

export interface Presence {
  actor: Actor;
  message_id?: string | null;
  typing: boolean;
  at_ms: number;
}

export type RunStatus =
  | "running"
  | "waiting"
  | "completed"
  | "failed"
  | "cancelled"
  | "limited";

export type RunMode = "independent" | "discussion" | "consensus";

export interface RunApproval {
  id: string;
  text: string;
  owner_id: string;
  can_take_over: boolean;
}

export interface Run {
  id: string;
  thread_id: string;
  question_id: string;
  requester_id: string;
  status: RunStatus;
  mode: string;
  models: string[];
  turns: number;
  turn_cap: number;
  detail?: string | null;
  approval?: RunApproval | null;
}

export interface Snapshot {
  chat_id: string;
  revision: number;
  me: Actor;
  members: Actor[];
  agents: Agent[];
  threads: Thread[];
  reactions: Reaction[];
  decisions: Decision[];
  questions: Question[];
  assignments: Assignment[];
  presence: Presence[];
  runs: Run[];
}

export type InboxKind =
  | "mention"
  | "reply"
  | "approval"
  | "decision_proposed"
  | "decision_resolved"
  | "question"
  | "question_resolved"
  | "assignment"
  | "review"
  | "handoff"
  | "request"
  | "challenge"
  | "blocker"
  | "assignment_response";

export interface InboxItem {
  id: string;
  chat_id: string;
  message_id: string;
  /** One of {@link InboxKind}; unknown kinds render generically. */
  kind: string;
  title: string;
  created_at_ms: number;
  read: boolean;
  thread_id?: string | null;
}

export interface InboxResponse {
  items: InboxItem[];
}

export interface CollaborationErrorBody {
  error: string;
}

/**
 * Every command carries a client request id for safe retries. First
 * contributions (reply, ask, propose, question, assign) also carry the main
 * history revision when one is known, so a stale first post is refused.
 */
export interface CommandBase {
  type: string;
  request_id: string;
}

export interface ReplyCommand {
  type: "reply";
  message_id: string;
  body: string;
  mentions?: string[];
  anchor?: Anchor;
  /** Main history revision the author saw; set by the client at POST. */
  history_revision?: string;
}

export interface ReactCommand {
  type: "react";
  message_id: string;
  emoji: string;
  add: boolean;
}

export interface FollowCommand {
  type: "follow";
  thread_id: string;
  following: boolean;
}

/**
 * Automatic seen moves the read cursor through the last rendered reply;
 * a manual "mark thread read" sends `all`. Never both.
 */
export type SeenCommand =
  | { type: "seen"; thread_id: string; through_reply_id: string }
  | { type: "seen"; thread_id: string; all: true };

export interface PresenceCommand {
  type: "presence";
  message_id?: string;
  typing: boolean;
}

export interface ReadInboxCommand {
  type: "read_inbox";
  item_id: string;
}

export interface AskCommand {
  type: "ask";
  message_id: string;
  body: string;
  mentions?: string[];
  anchor?: Anchor;
  models?: string[];
  mode?: RunMode;
  turn_cap?: number;
  /** Existing agent, reached through confirmed mail. */
  agent_id?: string;
  /** Main history revision the author saw; set by the client at POST. */
  history_revision?: string;
}

export interface CancelRunCommand {
  type: "cancel_run";
  run_id: string;
}

export interface ApprovalCommand {
  type: "takeover" | "approve" | "deny";
  run_id: string;
  approval_id: string;
}

export interface ProposeCommand {
  type: "propose";
  message_id: string;
  body: string;
  sources: string[];
  scope: DecisionScope;
  supersedes?: string;
  /** Main history revision the author saw; set by the client at POST. */
  history_revision?: string;
}

export interface ResolveCommand {
  type: "resolve";
  decision_id: string;
  status: DecisionStatus;
}

export interface QuestionCommand {
  type: "question";
  message_id: string;
  body: string;
  options: string[];
  policy: QuestionPolicy;
  voters: string[];
  /** Main history revision the author saw; set by the client at POST. */
  history_revision?: string;
}

export interface VoteCommand {
  type: "vote";
  question_id: string;
  option: number;
}

export interface AssignCommand {
  type: "assign";
  message_id: string;
  anchor?: Anchor;
  body: string;
  assignee_id: string;
  kind: AssignmentKind;
  /** Main history revision the author saw; set by the client at POST. */
  history_revision?: string;
}

export interface RespondCommand {
  type: "respond";
  assignment_id: string;
  status: Exclude<AssignmentStatus, "pending">;
  /** Required when status is `replied`. */
  body?: string;
}

export type CollaborationCommand =
  | ReplyCommand
  | ReactCommand
  | FollowCommand
  | SeenCommand
  | PresenceCommand
  | ReadInboxCommand
  | AskCommand
  | CancelRunCommand
  | ApprovalCommand
  | ProposeCommand
  | ResolveCommand
  | QuestionCommand
  | VoteCommand
  | AssignCommand
  | RespondCommand;

/** Default shared agent-turn budget for one Ask discussion. */
export const DEFAULT_TURN_CAP = 100;

export const ACTIVE_RUN_STATUSES: readonly RunStatus[] = ["running", "waiting"];
