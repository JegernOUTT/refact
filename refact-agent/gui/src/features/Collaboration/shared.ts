import type {
  Actor,
  Anchor,
  Reaction,
  Reply,
  Run,
  Snapshot,
  Thread,
} from "./types";

export type CollaborationSend = (cmd: {
  type: string;
  [key: string]: unknown;
}) => Promise<void>;

/**
 * Props handed to every collaboration surface (threads, Team, Inbox,
 * Anchors). `send` attaches a fresh `request_id` automatically and resolves
 * after the server accepted the command and the snapshot was refreshed.
 * `messageId` is the currently selected main-conversation anchor.
 */
export interface CollaborationProps {
  snapshot: Snapshot;
  send: CollaborationSend;
  openThread: (messageId: string, anchor?: Anchor) => void;
  quote: (text: string) => void;
  messageId: string;
  close: () => void;
}

export type TeamView =
  | "home"
  | "decisions"
  | "propose"
  | "questions"
  | "question"
  | "work"
  | "assign"
  | "presence"
  | "artifacts"
  | "experts"
  | "inbox"
  | "recap";

export const TEAM_VIEWS: readonly TeamView[] = [
  "home",
  "decisions",
  "propose",
  "questions",
  "question",
  "work",
  "assign",
  "presence",
  "artifacts",
  "experts",
  "inbox",
  "recap",
];

export const TEAM_VIEW_LABELS: Record<TeamView, string> = {
  home: "Team",
  decisions: "Decisions",
  propose: "Propose decision",
  questions: "Questions",
  question: "Ask the team",
  work: "Work",
  assign: "Assign",
  presence: "Presence",
  artifacts: "Artifacts",
  experts: "Experts",
  inbox: "Inbox",
  recap: "Catch me up",
};

/** Store-side expiry of presence and typing; heartbeats stay below them. */
export const PRESENCE_TTL_MS = 30_000;
export const TYPING_TTL_MS = 8_000;
export const PRESENCE_HEARTBEAT_MS = 20_000;
export const TYPING_HEARTBEAT_MS = 5_000;

// ---------------------------------------------------------------------------
// Threads and anchors.

/** Both plain (no anchor) or equal on kind, resource, revision and selection. */
export function sameAnchor(
  a: Anchor | null | undefined,
  b: Anchor | null | undefined,
): boolean {
  if (!a || !b) return !a && !b;
  return (
    a.kind === b.kind &&
    a.resource === b.resource &&
    a.revision === b.revision &&
    a.selection === b.selection
  );
}

/** Stable key of one discussion: main message plus optional typed anchor. */
export function threadKey(
  messageId: string,
  anchor: Anchor | null | undefined,
) {
  return anchor
    ? JSON.stringify([
        messageId,
        anchor.kind,
        anchor.resource,
        anchor.revision,
        anchor.selection,
      ])
    : messageId;
}

export function findThread(
  snapshot: Snapshot | undefined,
  messageId: string,
  anchor?: Anchor | null,
): Thread | undefined {
  return snapshot?.threads.find(
    (thread) =>
      thread.message_id === messageId && sameAnchor(thread.anchor, anchor),
  );
}

/** Every thread on one main message, the plain thread first. */
export function messageThreads(
  snapshot: Snapshot | undefined,
  messageId: string,
): Thread[] {
  const threads =
    snapshot?.threads.filter((thread) => thread.message_id === messageId) ?? [];
  return [...threads].sort(
    (a, b) => Number(Boolean(a.anchor)) - Number(Boolean(b.anchor)),
  );
}

/**
 * Main messages anchoring at least one persisted contribution. Opening a
 * composer or reacting never locks a message; the first reply does.
 */
export function lockedMessageIds(snapshot: Snapshot | undefined): Set<string> {
  const locked = new Set<string>();
  for (const thread of snapshot?.threads ?? []) {
    if (thread.replies.length > 0) locked.add(thread.message_id);
  }
  return locked;
}

export type RewindGuard = {
  /** The message itself anchors a discussion. */
  anchored: (messageId: string) => boolean;
  /** Editing or rewinding from this message would erase a later anchor. */
  rewindBlocked: (messageId: string) => boolean;
  /** Regenerating after the last user message would erase an anchor. */
  retryBlocked: boolean;
};

/**
 * Guard history rewrites against erasing anchors. `ordered` lists the
 * loaded main-conversation message ids in transcript order (`null` for rows
 * without an id); `lastUser` is the index of the last user row. Rows outside
 * the loaded window are older than every loaded row, so any anchor may sit
 * after them.
 */
export function createRewindGuard(
  ordered: readonly (string | null | undefined)[],
  locked: ReadonlySet<string>,
  lastUser: number,
): RewindGuard {
  const index = new Map<string, number>();
  ordered.forEach((id, position) => {
    if (id) index.set(id, position);
  });
  let lastLocked = -1;
  for (const id of locked) {
    const position = index.get(id);
    if (position !== undefined && position > lastLocked) lastLocked = position;
  }
  return {
    anchored: (messageId) => locked.has(messageId),
    rewindBlocked: (messageId) => {
      if (locked.has(messageId)) return true;
      const position = index.get(messageId);
      if (position === undefined) return locked.size > 0;
      return position < lastLocked;
    },
    retryBlocked: lastLocked >= 0 && lastLocked > lastUser,
  };
}

// ---------------------------------------------------------------------------
// Reactions.

export type ReactionGroup = {
  emoji: string;
  count: number;
  mine: boolean;
  actors: Actor[];
};

export const REACTION_CHOICES = [
  "👍",
  "❤️",
  "👀",
  "✅",
  "🎉",
  "🚀",
  "🤔",
  "👎",
  "⚠️",
  "😂",
  "🙏",
  "💡",
  "❓",
  "🧪",
  "🔍",
  "📌",
  "🛑",
  "😄",
  "❌",
] as const;

/** Unique actors per emoji on one target, in first-reaction order. */
export function reactionGroups(
  reactions: readonly Reaction[],
  targetId: string,
  meId: string | undefined,
): ReactionGroup[] {
  const groups = new Map<string, ReactionGroup>();
  for (const reaction of reactions) {
    if (reaction.message_id !== targetId) continue;
    const group = groups.get(reaction.emoji) ?? {
      emoji: reaction.emoji,
      count: 0,
      mine: false,
      actors: [],
    };
    if (group.actors.some((actor) => actor.id === reaction.actor.id)) continue;
    group.actors.push(reaction.actor);
    group.count = group.actors.length;
    if (reaction.actor.id === meId) group.mine = true;
    groups.set(reaction.emoji, group);
  }
  return [...groups.values()];
}

export function reactionLabel(group: ReactionGroup): string {
  const names = group.actors.map((actor) => actor.name).join(", ");
  return `${group.emoji} ${group.count} — ${names}`;
}

// ---------------------------------------------------------------------------
// Runs.

export function isActiveRun(run: Pick<Run, "status">): boolean {
  return run.status === "running" || run.status === "waiting";
}

export function threadRuns(snapshot: Snapshot | undefined, threadId: string) {
  return snapshot?.runs.filter((run) => run.thread_id === threadId) ?? [];
}

/** The run a question started or an answer belongs to. */
export function replyRun(
  snapshot: Snapshot | undefined,
  reply: Reply,
): Run | undefined {
  return snapshot?.runs.find(
    (run) =>
      run.question_id === reply.id ||
      (reply.run_id !== null &&
        reply.run_id !== undefined &&
        run.id === reply.run_id),
  );
}

export const RUN_STATUS_LABELS: Record<Run["status"], string> = {
  running: "Working",
  waiting: "Waiting for approval",
  completed: "Answered",
  failed: "Failed",
  cancelled: "Stopped",
  limited: "Limit reached",
};

// ---------------------------------------------------------------------------
// Presence.

export function typingActors(
  snapshot: Snapshot | undefined,
  messageId: string,
  now: number,
): Actor[] {
  if (!snapshot) return [];
  return snapshot.presence
    .filter(
      (entry) =>
        entry.typing &&
        entry.message_id === messageId &&
        entry.actor.id !== snapshot.me.id &&
        now - entry.at_ms < TYPING_TTL_MS,
    )
    .map((entry) => entry.actor);
}

export function presentActors(
  snapshot: Snapshot | undefined,
  now: number,
): Actor[] {
  if (!snapshot) return [];
  const seen = new Set<string>();
  const out: Actor[] = [];
  for (const entry of snapshot.presence) {
    if (now - entry.at_ms >= PRESENCE_TTL_MS || seen.has(entry.actor.id))
      continue;
    seen.add(entry.actor.id);
    out.push(entry.actor);
  }
  return out;
}

/** Default selected anchor: the open thread, else the latest committed row. */
export function defaultAnchor(
  committed: readonly string[],
  current?: string,
): string | undefined {
  if (current && committed.includes(current)) return current;
  return committed.at(-1);
}

// ---------------------------------------------------------------------------
// Typed mentions. Only participants picked from the roster count; a name
// that merely appears in code, a code fence or a quoted line never does.

export type MentionCandidate = {
  id: string;
  name: string;
  kind: "user" | "agent";
  detail?: string;
};

export function mentionCandidates(
  snapshot: Snapshot | undefined,
  query: string,
  limit = 8,
): MentionCandidate[] {
  if (!snapshot) return [];
  const seen = new Set<string>([snapshot.me.id]);
  const all: MentionCandidate[] = [];
  for (const member of snapshot.members) {
    if (seen.has(member.id)) continue;
    seen.add(member.id);
    all.push({ id: member.id, name: member.name, kind: member.kind });
  }
  for (const agent of snapshot.agents) {
    if (seen.has(agent.id)) continue;
    seen.add(agent.id);
    all.push({
      id: agent.id,
      name: agent.name,
      kind: "agent",
      detail: agent.summary ?? agent.status,
    });
  }
  const needle = query.toLowerCase();
  return all
    .map((candidate) => ({
      candidate,
      rank: candidate.name.toLowerCase().startsWith(needle)
        ? 0
        : candidate.name.toLowerCase().includes(needle)
          ? 1
          : 2,
    }))
    .filter(({ rank }) => rank < 2)
    .sort((a, b) => a.rank - b.rank)
    .slice(0, limit)
    .map(({ candidate }) => candidate);
}

/** Blank out fenced code, inline code and quoted lines, keeping offsets. */
export function maskInertText(text: string): string {
  const blank = (match: string) => match.replace(/[^\n]/g, " ");
  return text
    .replace(/(^|\n)(```|~~~)[\s\S]*?(\n\2[^\n]*(?=\n|$)|$)/g, blank)
    .replace(/`[^`\n]*`/g, blank)
    .replace(/(^|\n)[ \t]*>[^\n]*/g, blank);
}

export type MentionQuery = { start: number; end: number; query: string };

/** The `@query` being typed at `caret`, unless it sits in code or a quote. */
export function activeMentionQuery(
  text: string,
  caret: number,
): MentionQuery | null {
  const before = text.slice(0, caret);
  const match = /(^|[\s(])@([^\s@`>]{0,40})$/.exec(before);
  if (!match) return null;
  const start = caret - match[2].length - 1;
  if (maskInertText(text).charAt(start) !== "@") return null;
  return { start, end: caret, query: match[2] };
}

export function insertMention(
  text: string,
  at: MentionQuery,
  candidate: MentionCandidate,
): { text: string; caret: number } {
  const token = `@${candidate.name} `;
  return {
    text: text.slice(0, at.start) + token + text.slice(at.end),
    caret: at.start + token.length,
  };
}

function escapeRegExp(value: string) {
  return value.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

/** Picked mentions whose `@name` still appears outside code and quotes. */
export function liveMentions(
  text: string,
  picked: readonly MentionCandidate[],
): MentionCandidate[] {
  const visible = maskInertText(text);
  const out: MentionCandidate[] = [];
  const seen = new Set<string>();
  for (const candidate of picked) {
    if (seen.has(candidate.id)) continue;
    const pattern = new RegExp(
      `(^|[\\s(])@${escapeRegExp(candidate.name)}(?=$|[\\s.,;:!?)])`,
    );
    if (!pattern.test(visible)) continue;
    seen.add(candidate.id);
    out.push(candidate);
  }
  return out;
}

/** Known participants named with `@name` outside code and quotes. */
export function referencedParticipants(
  text: string,
  snapshot: Snapshot | undefined,
): MentionCandidate[] {
  if (!snapshot || !text.includes("@")) return [];
  return liveMentions(text, mentionCandidates(snapshot, "", Infinity));
}

// ---------------------------------------------------------------------------
// Existing-agent requests: preview exactly what leaves this chat.

export type AgentRequestPreview = {
  recipient: MentionCandidate;
  question: string;
  sourceChat: string;
  sourceMessageId: string;
  anchor?: Anchor | null;
  returnAudience: string;
};

export function agentRequestPreview(input: {
  recipient: MentionCandidate;
  question: string;
  chatAlias: string;
  messageId: string;
  anchor?: Anchor | null;
  members: readonly Actor[];
}): AgentRequestPreview {
  const people = input.members.filter((member) => member.kind === "user");
  return {
    recipient: input.recipient,
    question: input.question.trim(),
    sourceChat: input.chatAlias,
    sourceMessageId: input.messageId,
    anchor: input.anchor ?? null,
    returnAudience:
      people.length > 0
        ? `This thread — visible to everyone with access to this chat (${people
            .map((member) => member.name)
            .join(", ")})`
        : "This thread — visible to everyone with access to this chat",
  };
}

/** Engine refusal of a rewrite that would change or erase an anchor. */
export function isAnchorLockError(message: string | null | undefined) {
  return Boolean(
    message &&
      /message_locked|has a discussion thread|Branch from here/i.test(message),
  );
}

export function quoteReply(reply: Pick<Reply, "author" | "body">): string {
  return `${reply.author.name} (thread): ${reply.body}`;
}

export function formatTime(ms: number): string {
  if (!ms) return "";
  return new Date(ms).toLocaleTimeString([], {
    hour: "2-digit",
    minute: "2-digit",
  });
}
