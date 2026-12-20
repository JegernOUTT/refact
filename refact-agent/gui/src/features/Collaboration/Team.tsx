import React, {
  useCallback,
  useEffect,
  useId,
  useMemo,
  useRef,
  useState,
} from "react";
import classNames from "classnames";
import type { LucideIcon } from "lucide-react";
import {
  Activity,
  ArrowLeft,
  AtSign,
  Ban,
  BookPlus,
  Bot,
  Check,
  CheckCheck,
  ClipboardList,
  ExternalLink,
  FileText,
  Gavel,
  Handshake,
  History,
  Inbox as InboxIcon,
  MessageSquare,
  Plus,
  Quote,
  Replace,
  Send,
  ShieldCheck,
  SmilePlus,
  Square,
  Target,
  Telescope,
  Trash2,
  UserPlus,
  Users,
  Vote,
  X,
} from "lucide-react";
import { Button, Icon, IconButton } from "../../components/ui";
import { useAppDispatch, useAppSelector } from "../../hooks";
import { useChatCommandRequest } from "../../hooks/useChatCommandRequest";
import type { RootState } from "../../app/store";
import {
  useCreateTaskMutation,
  type TaskMeta,
} from "../../services/refact/tasks";
import { useCreateTaskDocumentMutation } from "../../services/refact/taskDocumentsApi";
import {
  selectGoalById,
  selectThreadById,
  selectThreadModeById,
  selectThreadToolUseById,
} from "../Chat/Thread/selectors";
import { selectHost } from "../Config/configSlice";
import { push } from "../Pages/pagesSlice";
import { openTask } from "../Tasks/tasksSlice";
import { useAccountNavigation } from "../Users/AccountNavigation";
import {
  AgentSearch,
  DirectoryFooter,
  PageFooter,
  useAgentDirectory,
  usePage,
} from "./AgentList";
import { Anchors } from "./Anchors";
import { Inbox } from "./Inbox";
import {
  RUN_STATUS_LABELS,
  TEAM_VIEWS,
  agentRequestPreview,
  runPresentation,
  type AgentRequestPreview,
  type CollaborationProps,
  type TeamView,
} from "./shared";
import {
  ACTIVE_RUN_STATUSES,
  type Actor,
  type Agent,
  type Anchor,
  type Assignment,
  type AssignmentKind,
  type Decision,
  type DecisionScope,
  type DecisionStatus,
  type Question,
  type QuestionPolicy,
  type Run,
  type Snapshot,
  type Thread,
} from "./types";
import styles from "./Team.module.css";

export type TeamProps = CollaborationProps & {
  view: string;
  anchor?: Anchor | null;
  /** Reply, thread message or decision ids preselected as decision sources. */
  sources?: string[];
};

type Send = CollaborationProps["send"];

const VIEW_SET: ReadonlySet<string> = new Set<string>(TEAM_VIEWS);

function normalizeTeamView(view: string): TeamView {
  return VIEW_SET.has(view) ? (view as TeamView) : "home";
}

/** Top-level section that owns a view; used for navigation and Back. */
const SECTION_OF: Record<TeamView, TeamView> = {
  home: "home",
  decisions: "decisions",
  propose: "decisions",
  questions: "questions",
  question: "questions",
  work: "work",
  assign: "work",
  presence: "presence",
  artifacts: "artifacts",
  experts: "experts",
  inbox: "inbox",
  recap: "recap",
};

function parentView(view: TeamView): TeamView {
  const section = SECTION_OF[view];
  return section === view ? "home" : section;
}

const VIEW_TITLE: Record<TeamView, string> = {
  home: "Team",
  decisions: "Decisions",
  propose: "Propose a decision",
  questions: "Team questions",
  question: "Ask the team",
  work: "Work and handshakes",
  assign: "Assign or delegate",
  presence: "Presence and overlaps",
  artifacts: "Artifact discussions",
  experts: "Find experts",
  inbox: "Your inbox",
  recap: "Catch me up",
};

const NAV: readonly { view: TeamView; label: string; icon: LucideIcon }[] = [
  { view: "home", label: "Overview", icon: Users },
  { view: "decisions", label: "Decisions", icon: Gavel },
  { view: "questions", label: "Questions", icon: Vote },
  { view: "work", label: "Work", icon: ClipboardList },
  { view: "artifacts", label: "Artifacts", icon: FileText },
  { view: "presence", label: "Presence", icon: Activity },
  { view: "inbox", label: "Inbox", icon: InboxIcon },
  { view: "recap", label: "Catch up", icon: History },
  { view: "experts", label: "Experts", icon: Telescope },
];

type Workflow = {
  id: string;
  title: string;
  description: string;
  icon: LucideIcon;
  /** A Team view, or the message discussion owned by the thread pane. */
  target: TeamView | "thread";
};

/** The twelve collaboration workflows, each wired to a real surface. */
const TEAM_WORKFLOWS: readonly Workflow[] = [
  {
    id: "mentions",
    title: "Mentions and references",
    description:
      "Mention members, agents, goals, messages or artifacts in a discussion. Quoted references never start work.",
    icon: AtSign,
    target: "thread",
  },
  {
    id: "agents",
    title: "Ask agents",
    description:
      "Ask one or several models independently, in discussion or to consensus, within a shared turn budget.",
    icon: Bot,
    target: "thread",
  },
  {
    id: "decisions",
    title: "Decisions",
    description:
      "Propose from messages and replies, then accept, reject or supersede with a scope.",
    icon: Gavel,
    target: "decisions",
  },
  {
    id: "questions",
    title: "Team questions",
    description:
      "First answer, assigned, majority, unanimous or advisory votes from a frozen voter set.",
    icon: Vote,
    target: "questions",
  },
  {
    id: "reactions",
    title: "Reactions",
    description:
      "React on messages and replies. Emoji are social signals and never approve anything.",
    icon: SmilePlus,
    target: "thread",
  },
  {
    id: "delegation",
    title: "Delegation",
    description:
      "Assign to a member, an existing agent or a new worker, then track it as a task.",
    icon: UserPlus,
    target: "assign",
  },
  {
    id: "artifacts",
    title: "Artifact discussions",
    description:
      "Discuss a code range, diagram node, table row or other selection at a pinned revision.",
    icon: FileText,
    target: "artifacts",
  },
  {
    id: "presence",
    title: "Presence and overlaps",
    description:
      "See who is here, who is typing and which agents touch the same files.",
    icon: Activity,
    target: "presence",
  },
  {
    id: "inbox",
    title: "Personal inbox",
    description:
      "Mentions, approvals, assignments, questions and decisions addressed to you.",
    icon: InboxIcon,
    target: "inbox",
  },
  {
    id: "recap",
    title: "Catch me up",
    description:
      "Summarize what changed since you last looked, with links back to the sources.",
    icon: History,
    target: "recap",
  },
  {
    id: "experts",
    title: "Expert discovery",
    description:
      "Search accessible prior work, people and decisions, then send a previewed request.",
    icon: Telescope,
    target: "experts",
  },
  {
    id: "handshakes",
    title: "Agent handshakes",
    description:
      "Requests, reviews, challenges, handoffs and blockers between agents and people, with status.",
    icon: Handshake,
    target: "work",
  },
];

const DECISION_SCOPES: readonly {
  value: DecisionScope;
  label: string;
  hint: string;
}[] = [
  {
    value: "thread",
    label: "This discussion",
    hint: "Applies to the discussion on the anchored message.",
  },
  { value: "chat", label: "This chat", hint: "Applies to work in this chat." },
  {
    value: "task",
    label: "Linked task",
    hint: "Applies to the task this chat belongs to.",
  },
  {
    value: "project",
    label: "Project",
    hint: "Applies project-wide. It stays visible only to people with access to this chat.",
  },
];

const DECISION_STATUSES: readonly DecisionStatus[] = [
  "proposed",
  "accepted",
  "rejected",
  "superseded",
];

const POLICIES: readonly {
  value: QuestionPolicy;
  label: string;
  hint: string;
}[] = [
  {
    value: "first",
    label: "First answer",
    hint: "The first answer from an eligible voter decides.",
  },
  {
    value: "assigned",
    label: "Assigned person",
    hint: "One named member decides.",
  },
  {
    value: "majority",
    label: "Majority",
    hint: "More than half of the voter set must agree. Ties are reported, never broken silently.",
  },
  {
    value: "unanimous",
    label: "Unanimous",
    hint: "Every voter must pick the same option, otherwise it ends in disagreement.",
  },
  {
    value: "advisory",
    label: "Advisory",
    hint: "Collects opinions only. Nothing is decided automatically.",
  },
];

const ASSIGNMENT_KINDS: readonly {
  value: AssignmentKind;
  label: string;
  hint: string;
}[] = [
  {
    value: "assignment",
    label: "Assignment",
    hint: "Ask them to own a piece of work.",
  },
  {
    value: "review",
    label: "Review",
    hint: "Ask for a review of work or a result.",
  },
  {
    value: "handoff",
    label: "Handoff",
    hint: "Hand over ongoing work with its context.",
  },
  {
    value: "request",
    label: "Request",
    hint: "Ask for information or a small action.",
  },
  {
    value: "challenge",
    label: "Challenge",
    hint: "Ask them to test or argue against a conclusion.",
  },
  {
    value: "blocker",
    label: "Blocker",
    hint: "Flag something that blocks progress and needs their action.",
  },
];

const MAX_OPTIONS = 8;
const GOAL_MODES: ReadonlySet<string> = new Set([
  "agent",
  "task_agent",
  "task_planner",
]);
const NEW_WORKER = "worker";
/** Agent chips the overview mounts per page, after the workflows. */
const OVERVIEW_AGENTS = 12;

// ---------------------------------------------------------------------------
// Pure helpers

function excerpt(text: string, max = 140): string {
  const flat = text.replace(/\s+/g, " ").trim();
  return flat.length > max ? `${flat.slice(0, max - 1)}…` : flat;
}

function shortId(id: string): string {
  return id.length > 10 ? id.slice(0, 8) : id;
}

function formatTime(ms: number): string {
  if (!Number.isFinite(ms) || ms <= 0) return "";
  return new Date(ms).toLocaleString(undefined, {
    month: "short",
    day: "numeric",
    hour: "2-digit",
    minute: "2-digit",
  });
}

function isoTime(ms: number): string | undefined {
  if (!Number.isFinite(ms) || ms <= 0) return undefined;
  return new Date(ms).toISOString();
}

function unique(values: readonly string[]): string[] {
  return Array.from(new Set(values.filter((value) => value.length > 0)));
}

function humanize(value: string): string {
  const spaced = value.replace(/[_-]+/g, " ").trim();
  return spaced ? spaced.charAt(0).toUpperCase() + spaced.slice(1) : value;
}

function describeError(error: unknown): string {
  if (error instanceof Error && error.message) return error.message;
  if (typeof error === "string" && error) return error;
  if (error && typeof error === "object") {
    const record = error as Record<string, unknown>;
    const data = record.data;
    if (typeof data === "string" && data) return data;
    if (data && typeof data === "object") {
      const message = (data as Record<string, unknown>).error;
      if (typeof message === "string" && message) return message;
    }
    if (typeof record.error === "string" && record.error) return record.error;
    if (typeof record.status === "number")
      return `The server answered with status ${record.status}.`;
  }
  return "The request failed. Check the current state before retrying.";
}

type SourceInfo = {
  id: string;
  kind: "message" | "reply" | "decision";
  /** Main-conversation message that anchors the source's discussion. */
  messageId: string;
  author?: Actor;
  text: string;
  thread?: Thread;
};

/**
 * Every id the server accepts as a decision source: threaded main messages,
 * their replies and other decisions. The current anchor is added by callers.
 */
function buildSourceIndex(snapshot: Snapshot): Map<string, SourceInfo> {
  const index = new Map<string, SourceInfo>();
  for (const thread of snapshot.threads) {
    if (!index.has(thread.message_id)) {
      index.set(thread.message_id, {
        id: thread.message_id,
        kind: "message",
        messageId: thread.message_id,
        text: "",
        thread,
      });
    }
    for (const reply of thread.replies) {
      index.set(reply.id, {
        id: reply.id,
        kind: "reply",
        messageId: thread.message_id,
        author: reply.author,
        text: reply.body,
        thread,
      });
    }
  }
  for (const decision of snapshot.decisions) {
    index.set(decision.id, {
      id: decision.id,
      kind: "decision",
      messageId: decision.message_id,
      author: decision.author,
      text: decision.body,
    });
  }
  return index;
}

function resolveSource(
  index: ReadonlyMap<string, SourceInfo>,
  id: string,
): SourceInfo {
  return index.get(id) ?? { id, kind: "message", messageId: id, text: "" };
}

function messageLabel(messageId: string, anchor?: Anchor | null): string {
  if (anchor)
    return `${humanize(anchor.kind)} in ${anchor.resource} @ ${
      anchor.revision
    } · ${anchor.selection}`;
  return `Main message ${shortId(messageId)}`;
}

function sourceLabel(source: SourceInfo): string {
  if (source.kind === "reply") {
    return `${source.author?.name ?? "Reply"}: ${excerpt(source.text, 90)}`;
  }
  if (source.kind === "decision") {
    return `Decision: ${excerpt(source.text, 90)}`;
  }
  return messageLabel(source.id, source.thread?.anchor);
}

function threadLabel(thread: Thread): string {
  const first = thread.replies.length > 0 ? thread.replies[0] : undefined;
  const base = messageLabel(thread.message_id, thread.anchor);
  return first ? `${base} — ${excerpt(first.body, 60)}` : base;
}

function nameOf(snapshot: Snapshot, id: string): string {
  if (id === snapshot.me.id) return `${snapshot.me.name} (you)`;
  const member = snapshot.members.find((actor) => actor.id === id);
  if (member) return member.name;
  const agent = snapshot.agents.find((candidate) => candidate.id === id);
  return agent ? agent.name : shortId(id);
}

/** Human chat members, the only eligible voters in v1. */
function userMembers(snapshot: Snapshot): Actor[] {
  const members = snapshot.members.filter((actor) => actor.kind === "user");
  if (
    snapshot.me.kind === "user" &&
    !members.some((actor) => actor.id === snapshot.me.id)
  ) {
    return [snapshot.me, ...members];
  }
  return members;
}

type AssignmentResponse = "accepted" | "declined" | "done";

/** pending -> accepted | declined | replied; accepted/replied -> done | replied. */
function assignmentResponses(status: string): AssignmentResponse[] {
  if (status === "pending") return ["accepted", "declined"];
  if (status === "accepted" || status === "replied") return ["done"];
  return [];
}

function canReplyToAssignment(status: string): boolean {
  return status === "pending" || status === "accepted" || status === "replied";
}

function questionTallies(question: Question): string[][] {
  const tallies = question.options.map((): string[] => []);
  for (const [voter, option] of Object.entries(question.votes)) {
    if (Number.isInteger(option) && option >= 0 && option < tallies.length) {
      tallies[option].push(voter);
    }
  }
  return tallies;
}

/**
 * Statuses that still accept ballots. The server lets voters cast or change
 * their vote until a question is resolved or (advisory) closed, so ties and
 * unanimous disagreements stay votable. Unknown states never are.
 */
const VOTABLE_STATUSES: ReadonlySet<string> = new Set([
  "open",
  "tie",
  "disagreement",
]);

function isVotable(question: Question): boolean {
  return VOTABLE_STATUSES.has(question.status);
}

function voteEligibility(
  question: Question,
  me: Actor,
): { eligible: boolean; reason: string | null } {
  if (question.status === "resolved" || question.status === "closed") {
    return { eligible: false, reason: "Voting is closed." };
  }
  if (!isVotable(question)) {
    return {
      eligible: false,
      reason: "Voting is unavailable while this question's state is unknown.",
    };
  }
  if (me.kind !== "user") {
    return { eligible: false, reason: "Only people vote on team questions." };
  }
  if (!question.voters.includes(me.id)) {
    return {
      eligible: false,
      reason: "You are not in this question's frozen voter set.",
    };
  }
  return { eligible: true, reason: null };
}

function decisionBrief(
  decision: Decision,
  snapshot: Snapshot,
  index: ReadonlyMap<string, SourceInfo>,
): string {
  const sources = decision.sources.map((id) => {
    const source = resolveSource(index, id);
    if (source.kind === "reply") {
      return `- Reply ${id} by ${
        source.author?.name ?? "unknown"
      } in the discussion on message ${source.messageId}`;
    }
    if (source.kind === "decision") return `- Decision ${id}`;
    return `- Main message ${id}`;
  });
  return [
    "# Decision",
    "",
    decision.body,
    "",
    `- Status: ${decision.status}`,
    `- Scope: ${decision.scope}`,
    `- Proposed by: ${decision.author.name}`,
    `- Decision id: ${decision.id}`,
    `- Source chat: ${snapshot.chat_id}, message ${decision.message_id}`,
    ...(decision.supersedes ? [`- Supersedes: ${decision.supersedes}`] : []),
    "",
    "## Sources",
    "",
    ...(sources.length ? sources : ["- None recorded"]),
    "",
    "Source discussions keep their own access rules; open them from the chat.",
  ].join("\n");
}

function decisionGoal(decision: Decision): string {
  return [
    `Carry out the accepted decision: ${decision.body.trim()}`,
    "",
    `Decision ${decision.id} (scope: ${decision.scope}), proposed by ${
      decision.author.name
    }. Sources: ${decision.sources.join(", ") || "none"}.`,
  ].join("\n");
}

function decisionQuote(decision: Decision): string {
  const body = decision.body
    .split("\n")
    .map((line) => `> ${line}`)
    .join("\n");
  return `> **Decision (${decision.status}, ${decision.scope} scope)** — ${decision.author.name}\n${body}\n`;
}

function assignmentBrief(assignment: Assignment, snapshot: Snapshot): string {
  return [
    `# ${humanize(assignment.kind)}`,
    "",
    assignment.body,
    "",
    `- From: ${assignment.author.name}`,
    `- To: ${assignment.assignee.name} (${assignment.assignee.kind})`,
    `- Status: ${assignment.status}`,
    `- Assignment id: ${assignment.id}`,
    `- Source chat: ${snapshot.chat_id}, message ${assignment.message_id}`,
    ...(assignment.reply ? ["", "## Latest reply", "", assignment.reply] : []),
  ].join("\n");
}

function questionQuote(question: Question, snapshot: Snapshot): string {
  const tallies = questionTallies(question);
  const lines = question.options.map((option, i) => {
    const mark = question.result === i ? " (result)" : "";
    return `> - ${option}: ${tallies[i].length}${mark}`;
  });
  const voters = question.voters.map((id) => nameOf(snapshot, id)).join(", ");
  return [
    `> **Question (${question.policy}, ${question.status})** — ${question.author.name}`,
    `> ${question.body}`,
    ...lines,
    `> Voters: ${voters}`,
    "",
  ].join("\n");
}

// ---------------------------------------------------------------------------
// Actions, feedback and integrations with existing task/goal endpoints

type FeedbackAction = { label: string; run: () => void };

type Feedback = {
  tone: "success" | "error";
  message: string;
  /** `card:<id>` renders inside that card; anything else renders on top. */
  scope: string;
  action?: FeedbackAction;
};

type ActionOutcome = string | { message: string; action?: FeedbackAction };

type ActionRunner = (
  scope: string,
  action: () => Promise<ActionOutcome | undefined>,
) => Promise<boolean>;

type TeamActions = {
  busy: string | null;
  feedback: Feedback | null;
  run: ActionRunner;
};

/** A failure that still offers a follow-up, e.g. opening a created task. */
class ActionError extends Error {
  constructor(
    message: string,
    readonly action?: FeedbackAction,
  ) {
    super(message);
  }
}

function useTeamActions(): TeamActions {
  const [busy, setBusy] = useState<string | null>(null);
  const [feedback, setFeedback] = useState<Feedback | null>(null);
  const busyRef = useRef<string | null>(null);
  const alive = useRef(true);
  useEffect(() => {
    alive.current = true;
    return () => {
      alive.current = false;
    };
  }, []);

  const run = useCallback<ActionRunner>(async (scope, action) => {
    if (busyRef.current !== null) return false;
    busyRef.current = scope;
    setBusy(scope);
    setFeedback(null);
    try {
      const outcome = await action();
      if (alive.current && outcome !== undefined) {
        setFeedback(
          typeof outcome === "string"
            ? { tone: "success", message: outcome, scope }
            : { tone: "success", scope, ...outcome },
        );
      }
      return true;
    } catch (error) {
      if (alive.current) {
        setFeedback({
          tone: "error",
          message: describeError(error),
          scope,
          action: error instanceof ActionError ? error.action : undefined,
        });
      }
      return false;
    } finally {
      busyRef.current = null;
      if (alive.current) setBusy(null);
    }
  }, []);

  return { busy, feedback, run };
}

function FeedbackLine({
  feedback,
  scope,
}: {
  feedback: Feedback | null;
  scope: (value: string) => boolean;
}) {
  if (!feedback || !scope(feedback.scope)) return null;
  const error = feedback.tone === "error";
  return (
    <div
      className={classNames(styles.feedback, error && styles.feedbackError)}
      role={error ? "alert" : "status"}
    >
      <span>{feedback.message}</span>
      {feedback.action ? (
        <Button
          size="sm"
          variant="soft"
          rightIcon={ExternalLink}
          onClick={feedback.action.run}
        >
          {feedback.action.label}
        </Button>
      ) : null}
    </div>
  );
}

const inCard = (id: string) => (scope: string) =>
  scope.startsWith(`card:${id}:`);
const outsideCards = (scope: string) => !scope.startsWith("card:");

type TrackingBrief = { name: string; title: string; content: string };

/** Creates a real task via POST /v1/tasks with a pinned brief document. */
function useTrackingTask() {
  const [createTask] = useCreateTaskMutation();
  const [createDocument] = useCreateTaskDocumentMutation();
  const dispatch = useAppDispatch();

  const openCreated = useCallback(
    (task: TaskMeta) => {
      dispatch(openTask({ id: task.id, name: task.name }));
      dispatch(push({ name: "task workspace", taskId: task.id }));
    },
    [dispatch],
  );

  return useCallback(
    async (brief: TrackingBrief): Promise<ActionOutcome> => {
      const task = await createTask({ name: brief.name }).unwrap();
      const action = { label: "Open task", run: () => openCreated(task) };
      try {
        await createDocument({
          taskId: task.id,
          slug: "collaboration-brief",
          name: brief.title,
          kind: "brief",
          content: brief.content,
          pinned: true,
        }).unwrap();
      } catch (error) {
        throw new ActionError(
          `Task “${
            task.name
          }” was created, but its brief was not saved: ${describeError(error)}`,
          action,
        );
      }
      return {
        message: `Task “${task.name}” created with a pinned brief.`,
        action,
      };
    },
    [createDocument, createTask, openCreated],
  );
}

type ChatGoal = {
  unavailable: string | null;
  pending: boolean;
  status: string | null;
  error: string | null;
  set: (content: string) => Promise<boolean>;
};

/** Sets the goal of this chat through the existing `set_goal` command. */
function useChatGoal(chatId: string): ChatGoal {
  const hasThread = useAppSelector(
    (state) => selectThreadById(state, chatId) !== null,
  );
  const hasGoal = useAppSelector(
    (state) => (selectGoalById(state, chatId)?.content.trim() ?? "") !== "",
  );
  const mode = useAppSelector((state) => selectThreadModeById(state, chatId));
  const toolUse = useAppSelector((state) =>
    selectThreadToolUseById(state, chatId),
  );
  const matches = useCallback(
    (state: RootState) => selectThreadById(state, chatId) !== null,
    [chatId],
  );
  const request = useChatCommandRequest(chatId, "collaboration-goal", matches);
  const { run } = request;
  const supported =
    toolUse === "agent" ||
    (mode ? GOAL_MODES.has(mode.trim().toLowerCase()) : false);
  const unavailable = !hasThread
    ? "Open this chat to set its goal."
    : hasGoal
      ? "This chat already has a goal. Change it from the goal panel."
      : !supported
        ? "Goals need Agent mode in this chat."
        : null;
  const set = useCallback(
    (content: string) =>
      run(
        { type: "set_goal", content },
        (state) => selectGoalById(state, chatId)?.content === content,
      ),
    [chatId, run],
  );
  return {
    unavailable,
    pending: request.blocked,
    status: request.status,
    error: request.error,
    set,
  };
}

function useCanSaveKnowledge(): boolean {
  const host = useAppSelector(selectHost);
  return useAccountNavigation(host).editKnowledge;
}

// ---------------------------------------------------------------------------
// Team surface

type ProposeDraft = {
  body: string;
  scope: DecisionScope;
  sources: string[];
  supersedes: string;
  /** Explicit anchor when the panel was opened without a selected message. */
  anchor: string;
};

type QuestionDraft = {
  body: string;
  options: string[];
  policy: QuestionPolicy;
  /** `null` means every user member of the chat. */
  voters: string[] | null;
  decider: string;
  anchor: string;
};

type AssignDraft = {
  target: string;
  kind: AssignmentKind;
  body: string;
  threadId: string;
  previewing: boolean;
};

const EMPTY_QUESTION: QuestionDraft = {
  body: "",
  options: ["", ""],
  policy: "majority",
  voters: null,
  decider: "",
  anchor: "",
};

const EMPTY_ASSIGN: AssignDraft = {
  target: "",
  kind: "assignment",
  body: "",
  threadId: "",
  previewing: false,
};

type Go = (view: TeamView) => void;

function needsMe(snapshot: Snapshot) {
  const me = snapshot.me;
  return {
    assignments: snapshot.assignments.filter(
      (item) => item.assignee.id === me.id && item.status === "pending",
    ),
    votes: snapshot.questions.filter(
      (item) => voteEligibility(item, me).eligible && !hasVoted(item, me.id),
    ),
    proposals: snapshot.decisions.filter((item) => item.status === "proposed"),
    approvals: snapshot.runs.filter(
      (run) =>
        run.approval &&
        ACTIVE_RUN_STATUSES.includes(run.status) &&
        (run.approval.owner_id === me.id || run.approval.can_take_over),
    ),
  };
}

/**
 * The Team panel: navigation for all collaboration workflows plus the
 * decision, question and delegation workflows. Presence, inbox, catch-up and
 * expert discovery render `Inbox`; artifact discussions render `Anchors`.
 *
 * Local drafts belong to one account in one chat: switching either remounts
 * the surface so nothing typed by one identity is shown to another.
 */
export function Team(props: TeamProps) {
  return (
    <TeamSurface
      key={JSON.stringify([props.snapshot.chat_id, props.snapshot.me.id])}
      {...props}
    />
  );
}

function TeamSurface(props: TeamProps) {
  const { snapshot, send, openThread, quote, messageId, close } = props;
  const [view, setView] = useState<TeamView>(() =>
    normalizeTeamView(props.view),
  );
  const requestedView = props.view;
  useEffect(() => {
    setView(normalizeTeamView(requestedView));
  }, [requestedView]);

  const actions = useTeamActions();
  const sourceIndex = useMemo(() => buildSourceIndex(snapshot), [snapshot]);

  const sourcesKey = (props.sources ?? []).join("\n");
  const [propose, setPropose] = useState<ProposeDraft>(() => ({
    body: "",
    scope: "chat",
    sources: unique(sourcesKey ? sourcesKey.split("\n") : [messageId]),
    supersedes: "",
    anchor: "",
  }));
  useEffect(() => {
    if (!sourcesKey) return;
    const incoming = sourcesKey.split("\n");
    setPropose((draft) => ({
      ...draft,
      sources: unique([...draft.sources, ...incoming]),
    }));
  }, [sourcesKey]);
  const [question, setQuestion] = useState<QuestionDraft>(EMPTY_QUESTION);
  const [assign, setAssign] = useState<AssignDraft>(EMPTY_ASSIGN);

  const headingRef = useRef<HTMLHeadingElement>(null);
  useEffect(() => {
    headingRef.current?.focus({ preventScroll: true });
  }, [view]);

  const go = useCallback<Go>((next) => {
    setView(next);
  }, []);

  const supersede = useCallback(
    (decision: Decision) => {
      setPropose((draft) => ({
        ...draft,
        supersedes: decision.id,
        scope: DECISION_SCOPES.some((item) => item.value === decision.scope)
          ? (decision.scope as DecisionScope)
          : draft.scope,
        sources: unique([...decision.sources, decision.id]),
        anchor: decision.message_id,
      }));
      go("propose");
    },
    [go],
  );

  const requestAgent = useCallback(
    (agent: Agent) => {
      setAssign((draft) => ({
        ...draft,
        target: `agent:${agent.id}`,
        kind: "request",
        previewing: false,
      }));
      go("assign");
    },
    [go],
  );

  const onKeyDown = (event: React.KeyboardEvent<HTMLElement>) => {
    if (event.key !== "Escape" || event.defaultPrevented) return;
    if (view === "home") return;
    event.preventDefault();
    event.stopPropagation();
    if (view === "assign" && assign.previewing) {
      setAssign((draft) => ({ ...draft, previewing: false }));
      return;
    }
    go(parentView(view));
  };

  const needs = needsMe(snapshot);
  const navCount: Partial<Record<TeamView, number>> = {
    decisions: needs.proposals.length,
    questions: needs.votes.length,
    work: needs.assignments.length + needs.approvals.length,
  };
  const collab: CollaborationProps = {
    snapshot,
    send,
    openThread,
    quote,
    messageId,
    close,
  };

  let content: React.ReactNode = null;
  switch (view) {
    case "home":
      content = (
        <HomeView
          snapshot={snapshot}
          messageId={messageId}
          anchor={props.anchor}
          go={go}
          openThread={openThread}
        />
      );
      break;
    case "decisions":
      content = (
        <DecisionsView
          snapshot={snapshot}
          sourceIndex={sourceIndex}
          actions={actions}
          send={send}
          openThread={openThread}
          quote={quote}
          go={go}
          onSupersede={supersede}
        />
      );
      break;
    case "propose":
      content = (
        <ProposeView
          snapshot={snapshot}
          sourceIndex={sourceIndex}
          messageId={messageId}
          draft={propose}
          setDraft={setPropose}
          actions={actions}
          send={send}
          go={go}
        />
      );
      break;
    case "questions":
      content = (
        <QuestionsView
          snapshot={snapshot}
          actions={actions}
          send={send}
          openThread={openThread}
          quote={quote}
          go={go}
        />
      );
      break;
    case "question":
      content = (
        <QuestionForm
          snapshot={snapshot}
          messageId={messageId}
          draft={question}
          setDraft={setQuestion}
          actions={actions}
          send={send}
          go={go}
        />
      );
      break;
    case "work":
      content = (
        <WorkView
          snapshot={snapshot}
          actions={actions}
          send={send}
          openThread={openThread}
          quote={quote}
          go={go}
          onRequestAgent={requestAgent}
        />
      );
      break;
    case "assign":
      content = (
        <AssignView
          snapshot={snapshot}
          messageId={messageId}
          selectedAnchor={props.anchor}
          draft={assign}
          setDraft={setAssign}
          actions={actions}
          send={send}
          go={go}
        />
      );
      break;
    case "artifacts":
      content = <Anchors {...collab} />;
      break;
    case "presence":
    case "experts":
    case "inbox":
    case "recap":
      content = <Inbox {...collab} view={view} />;
      break;
  }

  const back = parentView(view);
  return (
    <section className={styles.team} aria-label="Team" onKeyDown={onKeyDown}>
      <header className={styles.header}>
        {view !== "home" ? (
          <Button
            size="sm"
            variant="ghost"
            leftIcon={ArrowLeft}
            aria-label={`Back to ${VIEW_TITLE[back]}`}
            onClick={() => go(back)}
          >
            Back
          </Button>
        ) : null}
        <h2 ref={headingRef} tabIndex={-1} className={styles.title}>
          {VIEW_TITLE[view]}
        </h2>
        <IconButton
          aria-label="Close team panel"
          icon={X}
          size="sm"
          variant="ghost"
          onClick={close}
        />
      </header>
      <nav aria-label="Team workflows" className={styles.nav}>
        <ul className={styles.navList}>
          {NAV.map((item) => {
            const active = SECTION_OF[view] === item.view;
            const count = navCount[item.view] ?? 0;
            return (
              <li key={item.view}>
                <button
                  type="button"
                  className={classNames(
                    styles.navItem,
                    active && styles.navItemActive,
                  )}
                  aria-current={active ? "page" : undefined}
                  onClick={() => go(item.view)}
                >
                  <Icon icon={item.icon} size="sm" />
                  <span>{item.label}</span>
                  {count > 0 ? (
                    <span className={styles.count} aria-hidden="true">
                      {count}
                    </span>
                  ) : null}
                </button>
              </li>
            );
          })}
        </ul>
      </nav>
      <div className={styles.body}>
        <FeedbackLine feedback={actions.feedback} scope={outsideCards} />
        {content}
      </div>
    </section>
  );
}

// ---------------------------------------------------------------------------
// Home

function plural(count: number, one: string, many: string): string {
  return `${count} ${count === 1 ? one : many}`;
}

function HomeView({
  snapshot,
  messageId,
  anchor,
  go,
  openThread,
}: {
  snapshot: Snapshot;
  messageId: string;
  anchor?: Anchor | null;
  go: Go;
  openThread: CollaborationProps["openThread"];
}) {
  const needsId = useId();
  const peopleId = useId();
  const needs = needsMe(snapshot);
  const items: { key: string; label: string; view: TeamView }[] = [];
  if (needs.approvals.length > 0) {
    items.push({
      key: "approvals",
      label: `${plural(
        needs.approvals.length,
        "tool approval",
        "tool approvals",
      )} waiting in agent runs`,
      view: "work",
    });
  }
  if (needs.assignments.length > 0) {
    items.push({
      key: "assignments",
      label: `${plural(
        needs.assignments.length,
        "request",
        "requests",
      )} waiting for your answer`,
      view: "work",
    });
  }
  if (needs.votes.length > 0) {
    items.push({
      key: "votes",
      label: `${plural(
        needs.votes.length,
        "question",
        "questions",
      )} waiting for your vote`,
      view: "questions",
    });
  }
  if (needs.proposals.length > 0) {
    items.push({
      key: "proposals",
      label: `${plural(
        needs.proposals.length,
        "proposed decision",
        "proposed decisions",
      )} to review`,
      view: "decisions",
    });
  }
  const people = snapshot.members.filter(
    (actor) => actor.id !== snapshot.me.id,
  );
  // Projects can list thousands of agents: the workflows come first and the
  // overview mounts one page of agent chips at a time.
  const agentPage = usePage(snapshot.agents, "", OVERVIEW_AGENTS);

  return (
    <div className={styles.stack}>
      <section aria-labelledby={needsId} className={styles.panel}>
        <h3 id={needsId} className={styles.sectionTitle}>
          Needs you
        </h3>
        {items.length > 0 ? (
          <ul className={styles.plainList}>
            {items.map((item) => (
              <li key={item.key}>
                <button
                  type="button"
                  className={styles.needsItem}
                  onClick={() => go(item.view)}
                >
                  {item.label}
                </button>
              </li>
            ))}
          </ul>
        ) : (
          <p className={styles.muted}>Nothing needs you right now.</p>
        )}
      </section>
      <ul className={styles.workflowGrid} aria-label="Collaboration workflows">
        {TEAM_WORKFLOWS.map((workflow) => (
          <WorkflowCard
            key={workflow.id}
            workflow={workflow}
            onOpen={() => {
              const target = workflow.target;
              if (target === "thread")
                openThread(messageId, anchor ?? undefined);
              else go(target);
            }}
            needsMessage={workflow.target === "thread" && !messageId}
          />
        ))}
      </ul>

      <section aria-labelledby={peopleId} className={styles.panel}>
        <h3 id={peopleId} className={styles.sectionTitle}>
          People and agents
        </h3>
        <ul className={styles.chips}>
          <li className={styles.chip}>{snapshot.me.name} (you)</li>
          {people.map((actor) => (
            <li key={actor.id} className={styles.chip}>
              {actor.name}
              {actor.kind === "agent" ? " · agent" : ""}
            </li>
          ))}
          {agentPage.shown.map((agent) => (
            <li key={agent.id} className={styles.chip}>
              <Icon icon={Bot} size="sm" /> {agent.name} · {agent.status}
            </li>
          ))}
        </ul>
        <PageFooter page={agentPage} noun="agents" />
      </section>
    </div>
  );
}

function WorkflowCard({
  workflow,
  onOpen,
  needsMessage,
}: {
  workflow: Workflow;
  onOpen: () => void;
  needsMessage: boolean;
}) {
  const titleId = useId();
  const descriptionId = useId();
  return (
    <li>
      <button
        type="button"
        className={styles.workflow}
        aria-labelledby={titleId}
        aria-describedby={descriptionId}
        disabled={needsMessage}
        onClick={onOpen}
      >
        <span className={styles.workflowIcon}>
          <Icon icon={workflow.icon} />
        </span>
        <span id={titleId} className={styles.workflowTitle}>
          {workflow.title}
        </span>
        <span id={descriptionId} className={styles.workflowText}>
          {workflow.description}
          {needsMessage ? " Select a message in the chat first." : ""}
        </span>
      </button>
    </li>
  );
}

// ---------------------------------------------------------------------------
// Decisions

const DECISION_TONE: Record<DecisionStatus, string> = {
  proposed: "warning",
  accepted: "success",
  rejected: "danger",
  superseded: "muted",
};

function scopeLabel(scope: string): string {
  return (
    DECISION_SCOPES.find((item) => item.value === scope)?.label ??
    humanize(scope)
  );
}

function SourceList({
  ids,
  sourceIndex,
  openThread,
}: {
  ids: readonly string[];
  sourceIndex: ReadonlyMap<string, SourceInfo>;
  openThread: CollaborationProps["openThread"];
}) {
  if (ids.length === 0) {
    return <p className={styles.meta}>No sources recorded.</p>;
  }
  return (
    <ul aria-label="Sources" className={styles.sources}>
      {ids.map((id) => {
        const source = resolveSource(sourceIndex, id);
        const label = sourceLabel(source);
        return (
          <li key={id} className={styles.source}>
            <span className={styles.sourceText}>{label}</span>
            <Button
              size="sm"
              variant="ghost"
              aria-label={`Open ${label}`}
              onClick={() =>
                openThread(source.messageId, source.thread?.anchor ?? undefined)
              }
            >
              Open
            </Button>
          </li>
        );
      })}
    </ul>
  );
}

type DecisionFilter = "all" | DecisionStatus;

function DecisionsView({
  snapshot,
  sourceIndex,
  actions,
  send,
  openThread,
  quote,
  go,
  onSupersede,
}: {
  snapshot: Snapshot;
  sourceIndex: ReadonlyMap<string, SourceInfo>;
  actions: TeamActions;
  send: Send;
  openThread: CollaborationProps["openThread"];
  quote: CollaborationProps["quote"];
  go: Go;
  onSupersede: (decision: Decision) => void;
}) {
  const [filter, setFilter] = useState<DecisionFilter>("all");
  const goal = useChatGoal(snapshot.chat_id);
  const canSaveKnowledge = useCanSaveKnowledge();
  const track = useTrackingTask();
  const sorted = [...snapshot.decisions].sort(
    (a, b) => b.created_at_ms - a.created_at_ms,
  );
  const shown =
    filter === "all" ? sorted : sorted.filter((item) => item.status === filter);
  const filters: DecisionFilter[] = ["all", ...DECISION_STATUSES];

  return (
    <div className={styles.stack}>
      <div className={styles.toolbar}>
        <div
          role="group"
          aria-label="Filter decisions by status"
          className={styles.filters}
        >
          {filters.map((value) => {
            const count =
              value === "all"
                ? sorted.length
                : sorted.filter((item) => item.status === value).length;
            return (
              <button
                key={value}
                type="button"
                aria-pressed={filter === value}
                className={classNames(
                  styles.filter,
                  filter === value && styles.filterActive,
                )}
                onClick={() => setFilter(value)}
              >
                {value === "all" ? "All" : humanize(value)}
                <span aria-hidden="true" className={styles.filterCount}>
                  {count}
                </span>
              </button>
            );
          })}
        </div>
        <Button
          size="sm"
          variant="primary"
          leftIcon={Plus}
          onClick={() => go("propose")}
        >
          New proposal
        </Button>
      </div>

      {shown.length > 0 ? (
        <ul aria-label="Decisions" className={styles.cards}>
          {shown.map((decision) => (
            <li key={decision.id}>
              <DecisionCard
                decision={decision}
                snapshot={snapshot}
                sourceIndex={sourceIndex}
                actions={actions}
                send={send}
                openThread={openThread}
                quote={quote}
                onSupersede={onSupersede}
                goal={goal}
                canSaveKnowledge={canSaveKnowledge}
                track={track}
              />
            </li>
          ))}
        </ul>
      ) : (
        <p className={styles.empty}>
          {sorted.length === 0
            ? "No decisions yet. Propose one from a message and the replies that support it."
            : "No decisions with this status."}
        </p>
      )}
    </div>
  );
}

function DecisionCard({
  decision,
  snapshot,
  sourceIndex,
  actions,
  send,
  openThread,
  quote,
  onSupersede,
  goal,
  canSaveKnowledge,
  track,
}: {
  decision: Decision;
  snapshot: Snapshot;
  sourceIndex: ReadonlyMap<string, SourceInfo>;
  actions: TeamActions;
  send: Send;
  openThread: CollaborationProps["openThread"];
  quote: CollaborationProps["quote"];
  onSupersede: (decision: Decision) => void;
  goal: ChatGoal;
  canSaveKnowledge: boolean;
  track: ReturnType<typeof useTrackingTask>;
}) {
  const [confirmKnowledge, setConfirmKnowledge] = useState(false);
  const goalHintId = useId();
  const key = `card:${decision.id}:`;
  const busy = actions.busy !== null;
  const loading = (name: string) => actions.busy === key + name;
  const replaces = decision.supersedes
    ? snapshot.decisions.find((item) => item.id === decision.supersedes)
    : undefined;
  const supersededBy = snapshot.decisions.filter(
    (item) => item.supersedes === decision.id,
  );
  const accepted = decision.status === "accepted";

  const resolve = (status: DecisionStatus, verb: string) => {
    void actions.run(key + status, async () => {
      await send({ type: "resolve", decision_id: decision.id, status });
      return `Decision ${verb}.`;
    });
  };
  const createTask = () => {
    void actions.run(key + "task", () =>
      track({
        name: `Decision: ${excerpt(decision.body, 72)}`,
        title: "Decision brief",
        content: decisionBrief(decision, snapshot, sourceIndex),
      }),
    );
  };
  const setGoal = () => {
    void actions.run(key + "goal", async () => {
      const applied = await goal.set(decisionGoal(decision));
      if (!applied) {
        throw new Error(
          "The chat goal was not confirmed. Check the goal panel before retrying.",
        );
      }
      return "Chat goal set from this decision.";
    });
  };
  const saveKnowledge = () => {
    void actions.run(key + "knowledge", async () => {
      await send({ type: "save_knowledge", decision_id: decision.id });
      setConfirmKnowledge(false);
      return "Saved to project knowledge.";
    });
  };

  return (
    <article
      className={styles.card}
      aria-label={`Decision: ${excerpt(decision.body, 60)}`}
    >
      <header className={styles.cardHeader}>
        <span
          className={styles.badge}
          data-tone={DECISION_TONE[decision.status]}
        >
          {humanize(decision.status)}
        </span>
        <span className={styles.meta}>
          {scopeLabel(decision.scope)} · {decision.author.name} ·{" "}
          <time dateTime={isoTime(decision.created_at_ms)}>
            {formatTime(decision.created_at_ms)}
          </time>
        </span>
      </header>
      <p className={styles.cardBody}>{decision.body}</p>
      {decision.supersedes ? (
        <p className={styles.meta}>
          Supersedes:{" "}
          {replaces
            ? excerpt(replaces.body, 80)
            : `decision ${shortId(decision.supersedes)}`}
        </p>
      ) : null}
      {supersededBy.length > 0 ? (
        <p className={styles.meta}>
          Superseded by:{" "}
          {supersededBy.map((item) => excerpt(item.body, 60)).join("; ")}
        </p>
      ) : null}
      <SourceList
        ids={decision.sources}
        sourceIndex={sourceIndex}
        openThread={openThread}
      />

      <div className={styles.actions}>
        {decision.status === "proposed" ? (
          <>
            <Button
              size="sm"
              variant="primary"
              leftIcon={Check}
              loading={loading("accepted")}
              disabled={busy}
              onClick={() => resolve("accepted", "accepted")}
            >
              Accept
            </Button>
            <Button
              size="sm"
              variant="soft"
              leftIcon={Ban}
              loading={loading("rejected")}
              disabled={busy}
              onClick={() => resolve("rejected", "rejected")}
            >
              Reject
            </Button>
          </>
        ) : null}
        {accepted ? (
          <>
            <Button
              size="sm"
              variant="soft"
              leftIcon={Replace}
              disabled={busy}
              onClick={() => onSupersede(decision)}
            >
              Supersede
            </Button>
            <Button
              size="sm"
              variant="ghost"
              loading={loading("superseded")}
              disabled={busy}
              onClick={() => resolve("superseded", "marked superseded")}
            >
              Mark superseded
            </Button>
          </>
        ) : null}
        <Button
          size="sm"
          variant="ghost"
          leftIcon={Quote}
          onClick={() => quote(decisionQuote(decision))}
        >
          Quote to draft
        </Button>

        {accepted ? (
          <>
            <Button
              size="sm"
              variant="ghost"
              leftIcon={ClipboardList}
              loading={loading("task")}
              disabled={busy}
              onClick={createTask}
            >
              Create task
            </Button>
            <Button
              size="sm"
              variant="ghost"
              leftIcon={Target}
              loading={loading("goal")}
              disabled={busy || goal.pending || goal.unavailable !== null}
              aria-describedby={goal.unavailable ? goalHintId : undefined}
              onClick={setGoal}
            >
              Set as chat goal
            </Button>
            {canSaveKnowledge ? (
              <Button
                size="sm"
                variant="ghost"
                leftIcon={BookPlus}
                disabled={busy || confirmKnowledge}
                onClick={() => setConfirmKnowledge(true)}
              >
                Save to knowledge
              </Button>
            ) : null}
          </>
        ) : null}
      </div>
      {accepted && goal.unavailable ? (
        <p id={goalHintId} className={styles.hint}>
          {goal.unavailable}
        </p>
      ) : null}
      {loading("goal") && goal.status ? (
        <p className={styles.hint} role="status">
          {goal.status}
        </p>
      ) : null}

      {accepted && canSaveKnowledge && confirmKnowledge ? (
        <div
          role="group"
          aria-label="Confirm save to knowledge"
          className={styles.confirm}
        >
          <p>
            Save this accepted decision to project knowledge? Anyone who can
            read project knowledge will see its text and source references,
            including people without access to this chat.
          </p>
          <div className={styles.actions}>
            <Button
              size="sm"
              variant="primary"
              leftIcon={BookPlus}
              loading={loading("knowledge")}
              disabled={busy}
              onClick={saveKnowledge}
            >
              Confirm save to knowledge
            </Button>
            <Button
              size="sm"
              variant="ghost"
              disabled={loading("knowledge")}
              onClick={() => setConfirmKnowledge(false)}
            >
              Cancel
            </Button>
          </div>
        </div>
      ) : null}
      <FeedbackLine feedback={actions.feedback} scope={inCard(decision.id)} />
    </article>
  );
}

// ---------------------------------------------------------------------------
// Form controls

type ChoiceOption<T extends string> = {
  value: T;
  label: string;
  hint?: string;
};

function RadioOption<T extends string>({
  name,
  option,
  checked,
  onSelect,
  disabled,
}: {
  name: string;
  option: ChoiceOption<T>;
  checked: boolean;
  onSelect: (value: T) => void;
  disabled?: boolean;
}) {
  const id = useId();
  const hintId = useId();
  return (
    <div className={classNames(styles.option, checked && styles.optionChecked)}>
      <input
        id={id}
        type="radio"
        name={name}
        value={option.value}
        checked={checked}
        disabled={disabled}
        aria-describedby={option.hint ? hintId : undefined}
        onChange={() => onSelect(option.value)}
      />
      <label htmlFor={id} className={styles.optionLabel}>
        {option.label}
      </label>
      {option.hint ? (
        <span id={hintId} className={styles.optionHint}>
          {option.hint}
        </span>
      ) : null}
    </div>
  );
}

function RadioGroup<T extends string>({
  legend,
  options,
  value,
  onChange,
}: {
  legend: string;
  options: readonly ChoiceOption<T>[];
  value: T;
  onChange: (value: T) => void;
}) {
  const legendId = useId();
  const name = useId();
  return (
    <fieldset
      role="radiogroup"
      aria-labelledby={legendId}
      className={styles.fieldset}
    >
      <legend id={legendId} className={styles.legend}>
        {legend}
      </legend>
      <div className={styles.optionGrid}>
        {options.map((option) => (
          <RadioOption
            key={option.value}
            name={name}
            option={option}
            checked={value === option.value}
            onSelect={onChange}
          />
        ))}
      </div>
    </fieldset>
  );
}

function CheckOption({
  label,
  checked,
  onToggle,
  hint,
}: {
  label: string;
  checked: boolean;
  onToggle: () => void;
  hint?: string;
}) {
  const id = useId();
  const hintId = useId();
  return (
    <div className={classNames(styles.option, checked && styles.optionChecked)}>
      <input
        id={id}
        type="checkbox"
        checked={checked}
        aria-describedby={hint ? hintId : undefined}
        onChange={onToggle}
      />
      <label htmlFor={id} className={styles.optionLabel}>
        {label}
      </label>
      {hint ? (
        <span id={hintId} className={styles.optionHint}>
          {hint}
        </span>
      ) : null}
    </div>
  );
}

function FormProblem({ problem }: { problem: string | null }) {
  if (!problem) return null;
  return <p className={styles.hint}>{problem}</p>;
}

function Field({
  label,
  hint,
  children,
}: {
  label: string;
  hint?: string;
  children: (id: string, hintId: string | undefined) => React.ReactNode;
}) {
  const id = useId();
  const hintId = useId();
  return (
    <div className={styles.field}>
      <label htmlFor={id} className={styles.label}>
        {label}
      </label>
      {children(id, hint ? hintId : undefined)}
      {hint ? (
        <span id={hintId} className={styles.optionHint}>
          {hint}
        </span>
      ) : null}
    </div>
  );
}

function AnchorField({
  snapshot,
  messageId,
  anchor,
  valueKey = "message_id",
  value,
  onChange,
}: {
  snapshot: Snapshot;
  messageId: string;
  anchor?: Anchor | null;
  valueKey?: "id" | "message_id";
  value: string;
  onChange: (value: string) => void;
}) {
  if (messageId) {
    return (
      <p className={styles.meta}>
        Anchored to {messageLabel(messageId, anchor)}.
      </p>
    );
  }
  if (snapshot.threads.length === 0) {
    return (
      <p className={styles.hint}>
        Select a message in the chat to anchor this.
      </p>
    );
  }
  return (
    <Field label="Anchor message">
      {(id) => (
        <select
          id={id}
          className={styles.select}
          value={value}
          onChange={(event) => onChange(event.target.value)}
        >
          <option value="">Choose a discussion…</option>
          {snapshot.threads.map((thread) => (
            <option key={thread.id} value={thread[valueKey]}>
              {threadLabel(thread)}
            </option>
          ))}
        </select>
      )}
    </Field>
  );
}

// ---------------------------------------------------------------------------
// Propose a decision

function ProposeView({
  snapshot,
  sourceIndex,
  messageId,
  draft,
  setDraft,
  actions,
  send,
  go,
}: {
  snapshot: Snapshot;
  sourceIndex: ReadonlyMap<string, SourceInfo>;
  messageId: string;
  draft: ProposeDraft;
  setDraft: React.Dispatch<React.SetStateAction<ProposeDraft>>;
  actions: TeamActions;
  send: Send;
  go: Go;
}) {
  const selected = new Set(draft.sources);
  const toggle = (id: string) => {
    setDraft((current) => ({
      ...current,
      sources: current.sources.includes(id)
        ? current.sources.filter((item) => item !== id)
        : [...current.sources, id],
    }));
  };
  const currentThread = messageId
    ? snapshot.threads.find((thread) => thread.message_id === messageId)
    : undefined;
  const otherThreads = snapshot.threads.filter(
    (thread) => thread.message_id !== messageId,
  );
  const decisions = snapshot.decisions.filter(
    (item) => item.status !== "rejected" || selected.has(item.id),
  );
  const known = new Set<string>([
    messageId,
    ...(currentThread?.replies.map((reply) => reply.id) ?? []),
    ...otherThreads.flatMap((thread) => [
      thread.message_id,
      ...thread.replies.map((reply) => reply.id),
    ]),
    ...decisions.map((item) => item.id),
  ]);
  const extra = draft.sources.filter((id) => !known.has(id));
  const firstSource = draft.sources.length > 0 ? draft.sources[0] : undefined;
  const anchorId =
    messageId ||
    draft.anchor ||
    (firstSource ? resolveSource(sourceIndex, firstSource).messageId : "");
  const supersedable = snapshot.decisions.filter(
    (item) => item.status === "accepted" || item.id === draft.supersedes,
  );
  const busy = actions.busy !== null;
  const problem = !draft.body.trim()
    ? "Write the decision to propose."
    : draft.sources.length === 0
      ? "Choose at least one source message, reply or decision."
      : !anchorId
        ? "Choose the message this decision belongs to."
        : null;

  const submit = (event: React.FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (problem !== null || busy) return;
    const body = draft.body.trim();
    const submitted = draft;
    void actions.run("view:propose", async () => {
      await send({
        type: "propose",
        message_id: anchorId,
        body,
        sources: draft.sources,
        scope: draft.scope,
        ...(draft.supersedes ? { supersedes: draft.supersedes } : {}),
      });
      setDraft((current) =>
        current === submitted
          ? {
              body: "",
              scope: submitted.scope,
              sources: messageId ? [messageId] : [],
              supersedes: "",
              anchor: "",
            }
          : current,
      );
      go("decisions");
      return "Decision proposed. Members can now accept or reject it.";
    });
  };

  const sourcesLegendId = useId();
  const sourceOption = (id: string, label?: string) => (
    <CheckOption
      key={id}
      label={label ?? sourceLabel(resolveSource(sourceIndex, id))}
      checked={selected.has(id)}
      onToggle={() => toggle(id)}
    />
  );
  const otherSelected = otherThreads.some(
    (thread) =>
      selected.has(thread.message_id) ||
      thread.replies.some((reply) => selected.has(reply.id)),
  );

  return (
    <form
      className={styles.form}
      aria-label="Propose decision"
      onSubmit={submit}
    >
      <AnchorField
        snapshot={snapshot}
        messageId={messageId}
        value={anchorId}
        onChange={(anchor) => setDraft((current) => ({ ...current, anchor }))}
      />
      <Field
        label="Decision"
        hint="State the conclusion so it stands on its own."
      >
        {(id, hintId) => (
          <textarea
            id={id}
            aria-describedby={hintId}
            className={styles.textarea}
            rows={4}
            value={draft.body}
            onChange={(event) => {
              const body = event.target.value;
              setDraft((current) => ({ ...current, body }));
            }}
          />
        )}
      </Field>
      <RadioGroup
        legend="Scope"
        options={DECISION_SCOPES}
        value={draft.scope}
        onChange={(scope) => setDraft((current) => ({ ...current, scope }))}
      />
      <p className={styles.hint}>
        Scope says where the decision applies. It never widens who can see it.
      </p>

      <fieldset aria-labelledby={sourcesLegendId} className={styles.fieldset}>
        <legend id={sourcesLegendId} className={styles.legend}>
          Sources
        </legend>
        <p className={styles.optionHint}>
          Cite the messages, replies and decisions behind this proposal.{" "}
          {plural(draft.sources.length, "source", "sources")} selected.
        </p>
        {messageId ? (
          <div className={styles.sourceGroup}>
            <h4 className={styles.groupTitle}>This discussion</h4>
            {sourceOption(
              messageId,
              messageLabel(messageId, currentThread?.anchor),
            )}
            {currentThread?.replies.map((reply) => sourceOption(reply.id))}
          </div>
        ) : null}
        {otherThreads.length > 0 ? (
          <details className={styles.details} open={otherSelected}>
            <summary className={styles.summary}>
              Other discussions ({otherThreads.length})
            </summary>
            {otherThreads.map((thread) => (
              <div key={thread.id} className={styles.sourceGroup}>
                {sourceOption(thread.message_id)}
                {thread.replies.map((reply) => sourceOption(reply.id))}
              </div>
            ))}
          </details>
        ) : null}
        {decisions.length > 0 ? (
          <div className={styles.sourceGroup}>
            <h4 className={styles.groupTitle}>Decisions</h4>
            {decisions.map((item) => sourceOption(item.id))}
          </div>
        ) : null}
        {extra.length > 0 ? (
          <div className={styles.sourceGroup}>
            <h4 className={styles.groupTitle}>Other selected sources</h4>
            {extra.map((id) => sourceOption(id))}
          </div>
        ) : null}
      </fieldset>

      <Field label="Supersedes">
        {(id) => (
          <select
            id={id}
            className={styles.select}
            value={draft.supersedes}
            onChange={(event) => {
              const supersedes = event.target.value;
              setDraft((current) => ({ ...current, supersedes }));
            }}
          >
            <option value="">Nothing</option>
            {supersedable.map((item) => (
              <option key={item.id} value={item.id}>
                {excerpt(item.body, 80)}
              </option>
            ))}
          </select>
        )}
      </Field>
      <FormProblem problem={problem} />
      <div className={styles.actions}>
        <Button
          type="submit"
          variant="primary"
          leftIcon={Gavel}
          loading={actions.busy === "view:propose"}
          disabled={busy || problem !== null}
        >
          Propose decision
        </Button>
        <Button variant="ghost" onClick={() => go("decisions")}>
          Cancel
        </Button>
      </div>
    </form>
  );
}

// ---------------------------------------------------------------------------
// Questions

const QUESTION_STATUS: Partial<
  Record<string, { label: string; tone: string }>
> = {
  open: { label: "Open", tone: "info" },
  resolved: { label: "Decided", tone: "success" },
  tie: { label: "Tie", tone: "warning" },
  disagreement: { label: "Disagreement", tone: "danger" },
  closed: { label: "Closed", tone: "muted" },
};

function questionStatus(status: string): { label: string; tone: string } {
  return QUESTION_STATUS[status] ?? { label: humanize(status), tone: "muted" };
}

function policyLabel(policy: string): string {
  return (
    POLICIES.find((item) => item.value === policy)?.label ?? humanize(policy)
  );
}

function questionOutcome(
  question: Question,
  snapshot: Snapshot,
): string | null {
  const tallies = questionTallies(question);
  switch (question.status) {
    case "resolved": {
      const result = question.result;
      return typeof result === "number" &&
        result >= 0 &&
        result < question.options.length
        ? `Decided: “${question.options[result]}”.`
        : "Decided.";
    }
    case "tie": {
      const top = Math.max(0, ...tallies.map((voters) => voters.length));
      const tied = question.options.filter(
        (_, index) => top > 0 && tallies[index].length === top,
      );
      const names = tied.map((option) => `“${option}”`).join(" and ");
      return `Tie${
        names ? ` between ${names}` : ""
      }. No option is chosen yet; voters can change their votes to break the tie.`;
    }
    case "disagreement": {
      if (question.policy === "majority") {
        const needed = Math.floor(question.voters.length / 2) + 1;
        return `No option has a majority yet: it needs ${needed} of ${question.voters.length} votes. Voters can change their votes to reach a majority.`;
      }
      if (question.policy === "unanimous") {
        return "Voters disagree, so there is no unanimous answer yet. Voters can change their votes until everyone agrees.";
      }
      return "Voters disagree, so no option is chosen yet. Voters can change their votes.";
    }
    case "closed":
      return "Advisory poll closed. The tally informs the team; it does not decide.";
    default:
      if (question.policy === "assigned" && question.voters.length > 0) {
        return `Waiting for ${nameOf(snapshot, question.voters[0])} to decide.`;
      }
      return null;
  }
}

function QuestionsView({
  snapshot,
  actions,
  send,
  openThread,
  quote,
  go,
}: {
  snapshot: Snapshot;
  actions: TeamActions;
  send: Send;
  openThread: CollaborationProps["openThread"];
  quote: CollaborationProps["quote"];
  go: Go;
}) {
  const sorted = [...snapshot.questions].sort((a, b) => {
    const open = Number(b.status === "open") - Number(a.status === "open");
    return open !== 0 ? open : b.created_at_ms - a.created_at_ms;
  });
  return (
    <div className={styles.stack}>
      <div className={styles.toolbar}>
        <p className={styles.hint}>
          Votes record what the team thinks. They never approve tool calls,
          merges or other actions.
        </p>
        <Button
          size="sm"
          variant="primary"
          leftIcon={Plus}
          onClick={() => go("question")}
        >
          New question
        </Button>
      </div>
      {sorted.length > 0 ? (
        <ul aria-label="Questions" className={styles.cards}>
          {sorted.map((question) => (
            <li key={question.id}>
              <QuestionCard
                question={question}
                snapshot={snapshot}
                actions={actions}
                send={send}
                openThread={openThread}
                quote={quote}
              />
            </li>
          ))}
        </ul>
      ) : (
        <p className={styles.empty}>
          No questions yet. Ask the team to choose between options.
        </p>
      )}
    </div>
  );
}

function hasVoted(question: Question, id: string): boolean {
  return Object.prototype.hasOwnProperty.call(question.votes, id);
}

function QuestionCard({
  question,
  snapshot,
  actions,
  send,
  openThread,
  quote,
}: {
  question: Question;
  snapshot: Snapshot;
  actions: TeamActions;
  send: Send;
  openThread: CollaborationProps["openThread"];
  quote: CollaborationProps["quote"];
}) {
  const me = snapshot.me;
  const key = `card:${question.id}:`;
  const tallies = questionTallies(question);
  const { eligible, reason } = voteEligibility(question, me);
  const myVote = hasVoted(question, me.id) ? question.votes[me.id] : null;
  const answered = question.voters.filter((id) => hasVoted(question, id));
  const waiting = question.voters.filter((id) => !hasVoted(question, id));
  const status = questionStatus(question.status);
  const outcome = questionOutcome(question, snapshot);
  const busy = actions.busy !== null;
  const total = Math.max(1, question.voters.length);
  const thread = snapshot.threads.find(
    (item) => item.message_id === question.message_id,
  );

  const vote = (option: number) => {
    void actions.run(key + "vote", async () => {
      await send({ type: "vote", question_id: question.id, option });
      return `Vote recorded for “${question.options[option]}”.`;
    });
  };

  return (
    <article
      className={styles.card}
      aria-label={`Question: ${excerpt(question.body, 60)}`}
    >
      <header className={styles.cardHeader}>
        <span className={styles.badge} data-tone={status.tone}>
          {status.label}
        </span>
        <span className={styles.meta}>
          {policyLabel(question.policy)} · {question.author.name} ·{" "}
          <time dateTime={isoTime(question.created_at_ms)}>
            {formatTime(question.created_at_ms)}
          </time>
        </span>
      </header>
      <p className={styles.cardBody}>{question.body}</p>
      <ol aria-label="Options" className={styles.ballot}>
        {question.options.map((option, index) => {
          const voters = tallies[index];
          const mine = myVote === index;
          const isResult = question.result === index;
          return (
            <li
              key={`${index}:${option}`}
              className={classNames(
                styles.ballotRow,
                isResult && styles.ballotResult,
              )}
            >
              <div className={styles.ballotHead}>
                <span className={styles.ballotOption}>{option}</span>
                {isResult ? (
                  <span className={styles.badge} data-tone="success">
                    Result
                  </span>
                ) : null}
                <span className={styles.meta}>
                  {plural(voters.length, "vote", "votes")}
                </span>
                {eligible ? (
                  <Button
                    size="sm"
                    variant={mine ? "primary" : "soft"}
                    leftIcon={mine ? Check : Vote}
                    aria-label={`Vote ${option}`}
                    aria-pressed={mine}
                    loading={actions.busy === key + "vote"}
                    disabled={busy || mine}
                    onClick={() => vote(index)}
                  >
                    Vote
                  </Button>
                ) : null}
              </div>
              <progress
                className={styles.bar}
                max={total}
                value={voters.length}
                aria-hidden="true"
              />
              {voters.length > 0 ? (
                <p className={styles.meta}>
                  {voters.map((id) => nameOf(snapshot, id)).join(", ")}
                </p>
              ) : null}
            </li>
          );
        })}
      </ol>

      <p className={styles.meta}>
        Voters ({question.voters.length}, fixed when asked):{" "}
        {answered.length > 0
          ? `answered — ${answered
              .map((id) => nameOf(snapshot, id))
              .join(", ")}`
          : "no answers yet"}
        {waiting.length > 0 && isVotable(question)
          ? `; waiting on ${waiting
              .map((id) => nameOf(snapshot, id))
              .join(", ")}`
          : ""}
      </p>
      {outcome ? (
        <p className={styles.outcome} data-tone={status.tone}>
          {outcome}
        </p>
      ) : null}
      {reason &&
      question.status !== "resolved" &&
      question.status !== "closed" ? (
        <p className={styles.hint}>{reason}</p>
      ) : null}
      {question.policy === "advisory" ? (
        <p className={styles.hint}>
          Advisory: results inform the team and never decide or approve
          anything.
        </p>
      ) : null}
      <div className={styles.actions}>
        <Button
          size="sm"
          variant="ghost"
          leftIcon={MessageSquare}
          onClick={() =>
            openThread(question.message_id, thread?.anchor ?? undefined)
          }
        >
          Open discussion
        </Button>
        <Button
          size="sm"
          variant="ghost"
          leftIcon={Quote}
          onClick={() => quote(questionQuote(question, snapshot))}
        >
          Quote to draft
        </Button>
      </div>
      <FeedbackLine feedback={actions.feedback} scope={inCard(question.id)} />
    </article>
  );
}

// ---------------------------------------------------------------------------
// Ask the team

function QuestionForm({
  snapshot,
  messageId,
  draft,
  setDraft,
  actions,
  send,
  go,
}: {
  snapshot: Snapshot;
  messageId: string;
  draft: QuestionDraft;
  setDraft: React.Dispatch<React.SetStateAction<QuestionDraft>>;
  actions: TeamActions;
  send: Send;
  go: Go;
}) {
  const optionsLegendId = useId();
  const votersLegendId = useId();
  const members = userMembers(snapshot);
  const memberIds = members.map((member) => member.id);
  const chosen = draft.voters ?? memberIds;
  const voters =
    draft.policy === "assigned"
      ? draft.decider
        ? [draft.decider]
        : []
      : chosen.filter((id) => memberIds.includes(id));
  const filled = draft.options
    .map((option) => option.trim())
    .filter((option) => option.length > 0);
  const duplicate =
    new Set(filled.map((option) => option.toLowerCase())).size !==
    filled.length;
  const anchorId = messageId || draft.anchor;
  const busy = actions.busy !== null;
  const problem = !draft.body.trim()
    ? "Write the question."
    : filled.length < 2
      ? "Add at least two options."
      : duplicate
        ? "Options must be different."
        : draft.policy === "assigned" && !draft.decider
          ? "Choose who decides."
          : voters.length === 0
            ? "Choose at least one voter."
            : !anchorId
              ? "Choose the message this question belongs to."
              : null;

  const setOption = (index: number, value: string) => {
    setDraft((current) => ({
      ...current,
      options: current.options.map((option, i) =>
        i === index ? value : option,
      ),
    }));
  };
  const addOption = () => {
    setDraft((current) =>
      current.options.length >= MAX_OPTIONS
        ? current
        : { ...current, options: [...current.options, ""] },
    );
  };
  const removeOption = (index: number) => {
    setDraft((current) =>
      current.options.length <= 2
        ? current
        : {
            ...current,
            options: current.options.filter((_, i) => i !== index),
          },
    );
  };
  const toggleVoter = (id: string) => {
    setDraft((current) => {
      const selected = current.voters ?? memberIds;
      return {
        ...current,
        voters: selected.includes(id)
          ? selected.filter((voter) => voter !== id)
          : [...selected, id],
      };
    });
  };

  const submit = (event: React.FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (problem !== null || busy) return;
    const body = draft.body.trim();
    const submitted = draft;
    void actions.run("view:question", async () => {
      await send({
        type: "question",
        message_id: anchorId,
        body,
        options: filled,
        policy: draft.policy,
        voters,
      });
      setDraft((current) =>
        current === submitted
          ? { ...EMPTY_QUESTION, policy: submitted.policy }
          : current,
      );
      go("questions");
      return "Question posted to the team.";
    });
  };
  const youHint = (id: string) => (id === snapshot.me.id ? "You" : undefined);

  return (
    <form className={styles.form} aria-label="Ask the team" onSubmit={submit}>
      <AnchorField
        snapshot={snapshot}
        messageId={messageId}
        value={draft.anchor}
        onChange={(anchor) => setDraft((current) => ({ ...current, anchor }))}
      />
      <Field label="Question">
        {(id) => (
          <textarea
            id={id}
            className={styles.textarea}
            rows={3}
            value={draft.body}
            onChange={(event) => {
              const body = event.target.value;
              setDraft((current) => ({ ...current, body }));
            }}
          />
        )}
      </Field>

      <fieldset aria-labelledby={optionsLegendId} className={styles.fieldset}>
        <legend id={optionsLegendId} className={styles.legend}>
          Options
        </legend>
        {draft.options.map((value, index) => (
          <div key={index} className={styles.optionRow}>
            <Field label={`Option ${index + 1}`}>
              {(id) => (
                <input
                  id={id}
                  className={styles.input}
                  value={value}
                  onChange={(event) => setOption(index, event.target.value)}
                />
              )}
            </Field>
            {draft.options.length > 2 ? (
              <IconButton
                aria-label={`Remove option ${index + 1}`}
                icon={Trash2}
                size="sm"
                variant="ghost"
                onClick={() => removeOption(index)}
              />
            ) : null}
          </div>
        ))}
        <div className={styles.actions}>
          <Button
            size="sm"
            variant="ghost"
            leftIcon={Plus}
            disabled={draft.options.length >= MAX_OPTIONS}
            onClick={addOption}
          >
            Add option
          </Button>
        </div>
      </fieldset>
      <RadioGroup
        legend="Decision rule"
        options={POLICIES}
        value={draft.policy}
        onChange={(policy) => setDraft((current) => ({ ...current, policy }))}
      />

      {draft.policy === "assigned" ? (
        <RadioGroup
          legend="Who decides"
          options={members.map((member) => ({
            value: member.id,
            label: member.name,
            hint: youHint(member.id),
          }))}
          value={draft.decider}
          onChange={(decider) =>
            setDraft((current) => ({ ...current, decider }))
          }
        />
      ) : (
        <fieldset aria-labelledby={votersLegendId} className={styles.fieldset}>
          <legend id={votersLegendId} className={styles.legend}>
            Voters
          </legend>
          <p className={styles.optionHint}>
            Only people in this chat vote; agents cannot. The voter set is fixed
            when you post.
          </p>
          {members.map((member) => (
            <CheckOption
              key={member.id}
              label={member.name}
              hint={youHint(member.id)}
              checked={voters.includes(member.id)}
              onToggle={() => toggleVoter(member.id)}
            />
          ))}
        </fieldset>
      )}
      <p className={styles.hint}>
        Votes never approve tool calls or other actions.
      </p>
      <FormProblem problem={problem} />
      <div className={styles.actions}>
        <Button
          type="submit"
          variant="primary"
          leftIcon={Send}
          loading={actions.busy === "view:question"}
          disabled={busy || problem !== null}
        >
          Post question
        </Button>
        <Button variant="ghost" onClick={() => go("questions")}>
          Cancel
        </Button>
      </div>
    </form>
  );
}

// ---------------------------------------------------------------------------
// Work, delegation and handshakes

const ASSIGNMENT_TONE: Partial<Record<string, string>> = {
  pending: "warning",
  accepted: "info",
  replied: "info",
  done: "success",
  declined: "danger",
};

type ResponseStatus = AssignmentResponse | "replied";

const RESPONSES: Record<
  ResponseStatus,
  { label: string; done: string; icon: LucideIcon }
> = {
  accepted: { label: "Accept", done: "Accepted.", icon: Check },
  declined: { label: "Decline", done: "Declined.", icon: Ban },
  done: { label: "Mark done", done: "Marked done.", icon: CheckCheck },
  replied: { label: "Send reply", done: "Reply sent.", icon: Send },
};

function kindLabel(kind: string): string {
  return (
    ASSIGNMENT_KINDS.find((item) => item.value === kind)?.label ??
    humanize(kind)
  );
}

function WorkSection({
  title,
  empty,
  count,
  before,
  after,
  children,
}: {
  title: string;
  empty: string;
  count: number;
  /** Shown above and below the cards when there are any. */
  before?: React.ReactNode;
  after?: React.ReactNode;
  children: React.ReactNode;
}) {
  const id = useId();
  return (
    <section aria-labelledby={id} className={styles.panel}>
      <div className={styles.sectionHead}>
        <h3 id={id} className={styles.sectionTitle}>
          {title}
        </h3>
        {count > 0 ? (
          <span className={styles.filterCount} aria-hidden="true">
            {count}
          </span>
        ) : null}
      </div>
      {count > 0 ? (
        <>
          {before}
          <ul className={styles.cards}>{children}</ul>
          {after}
        </>
      ) : (
        <p className={styles.empty}>{empty}</p>
      )}
    </section>
  );
}

function WorkView({
  snapshot,
  actions,
  send,
  openThread,
  quote,
  go,
  onRequestAgent,
}: {
  snapshot: Snapshot;
  actions: TeamActions;
  send: Send;
  openThread: CollaborationProps["openThread"];
  quote: CollaborationProps["quote"];
  go: Go;
  onRequestAgent: (agent: Agent) => void;
}) {
  const me = snapshot.me;
  const track = useTrackingTask();
  const agents = useAgentDirectory(snapshot.agents);
  const sorted = [...snapshot.assignments].sort(
    (a, b) => b.created_at_ms - a.created_at_ms,
  );
  const mine = sorted.filter((item) => item.assignee.id === me.id);
  const requested = sorted.filter(
    (item) => item.author.id === me.id && item.assignee.id !== me.id,
  );
  const others = sorted.filter(
    (item) => item.author.id !== me.id && item.assignee.id !== me.id,
  );
  const runs = [...snapshot.runs].sort(
    (a, b) =>
      Number(ACTIVE_RUN_STATUSES.includes(b.status)) -
      Number(ACTIVE_RUN_STATUSES.includes(a.status)),
  );
  const card = (assignment: Assignment) => (
    <li key={assignment.id}>
      <AssignmentCard
        assignment={assignment}
        snapshot={snapshot}
        actions={actions}
        send={send}
        openThread={openThread}
        quote={quote}
        track={track}
      />
    </li>
  );

  return (
    <div className={styles.stack}>
      <div className={styles.toolbar}>
        <p className={styles.hint}>
          Requests, reviews, handoffs and agent work tied to this chat.
          Accepting work never hands over goals, approvals or cancellation.
        </p>
        <Button
          size="sm"
          variant="primary"
          leftIcon={UserPlus}
          onClick={() => go("assign")}
        >
          Assign or delegate
        </Button>
      </div>
      <WorkSection
        title="Assigned to you"
        empty="Nothing is assigned to you."
        count={mine.length}
      >
        {mine.map(card)}
      </WorkSection>
      <WorkSection
        title="Requested by you"
        empty="You have not assigned anything here yet."
        count={requested.length}
      >
        {requested.map(card)}
      </WorkSection>
      <WorkSection
        title="Other team work"
        empty="No other assignments in this chat."
        count={others.length}
      >
        {others.map(card)}
      </WorkSection>
      <WorkSection
        title="Agent runs"
        empty="No agent runs in this chat."
        count={runs.length}
      >
        {runs.map((run) => (
          <li key={run.id}>
            <RunCard
              run={run}
              snapshot={snapshot}
              actions={actions}
              send={send}
              openThread={openThread}
            />
          </li>
        ))}
      </WorkSection>
      <WorkSection
        title="Project agents"
        empty="No other agents are visible in this project."
        count={snapshot.agents.length}
        before={
          <AgentSearch directory={agents} label="Search project agents" />
        }
        after={<DirectoryFooter directory={agents} />}
      >
        {agents.page.shown.map((agent) => (
          <li key={agent.id}>
            <AgentRow agent={agent} onRequest={onRequestAgent} />
          </li>
        ))}
      </WorkSection>
    </div>
  );
}

function AssignmentCard({
  assignment,
  snapshot,
  actions,
  send,
  openThread,
  quote,
  track,
}: {
  assignment: Assignment;
  snapshot: Snapshot;
  actions: TeamActions;
  send: Send;
  openThread: CollaborationProps["openThread"];
  quote: CollaborationProps["quote"];
  track: ReturnType<typeof useTrackingTask>;
}) {
  const [reply, setReply] = useState("");
  const me = snapshot.me;
  const key = `card:${assignment.id}:`;
  const busy = actions.busy !== null;
  const answerable = assignment.assignee.id === me.id;
  const responses = answerable ? assignmentResponses(assignment.status) : [];
  const canReply = answerable && canReplyToAssignment(assignment.status);
  const label = kindLabel(assignment.kind);
  const trimmed = reply.trim();

  const respond = (status: ResponseStatus) => {
    // Only the text sent with this response is cleared on success; anything
    // typed while the request was in flight stays in the composer.
    const submitted = reply;
    void actions.run(key + status, async () => {
      await send({
        type: "respond",
        assignment_id: assignment.id,
        status,
        ...(trimmed ? { body: trimmed } : {}),
      });
      setReply((current) => (current === submitted ? "" : current));
      return RESPONSES[status].done;
    });
  };
  const createTask = () => {
    void actions.run(key + "task", () =>
      track({
        name: `${label}: ${excerpt(assignment.body, 72)}`,
        title: `${label} brief`,
        content: assignmentBrief(assignment, snapshot),
      }),
    );
  };

  return (
    <article
      className={styles.card}
      aria-label={`${label}: ${excerpt(assignment.body, 60)}`}
    >
      <header className={styles.cardHeader}>
        <span
          className={styles.badge}
          data-tone={ASSIGNMENT_TONE[assignment.status] ?? "muted"}
        >
          {humanize(assignment.status)}
        </span>
        <span className={styles.meta}>
          {label} · {assignment.author.name} → {assignment.assignee.name}
          {assignment.assignee.kind === "agent" ? " (agent)" : ""} ·{" "}
          <time dateTime={isoTime(assignment.created_at_ms)}>
            {formatTime(assignment.created_at_ms)}
          </time>
        </span>
      </header>
      <p className={styles.cardBody}>{assignment.body}</p>
      {assignment.reply ? (
        <blockquote className={styles.reply}>
          <span className={styles.meta}>
            Latest reply from {assignment.assignee.name}
          </span>
          <p className={styles.cardBody}>{assignment.reply}</p>
        </blockquote>
      ) : null}
      {assignment.assignee.kind === "agent" &&
      assignment.author.id === me.id &&
      assignment.status === "pending" ? (
        <p className={styles.hint}>
          Sent to {assignment.assignee.name} through project mail. Its answer
          returns to this chat&apos;s discussion.
        </p>
      ) : null}
      {canReply ? (
        <Field label="Reply">
          {(id) => (
            <textarea
              id={id}
              className={styles.textarea}
              rows={2}
              value={reply}
              onChange={(event) => setReply(event.target.value)}
            />
          )}
        </Field>
      ) : null}

      <div className={styles.actions}>
        {responses.map((status) => (
          <Button
            key={status}
            size="sm"
            variant={status === "declined" ? "soft" : "primary"}
            leftIcon={RESPONSES[status].icon}
            loading={actions.busy === key + status}
            disabled={busy}
            onClick={() => respond(status)}
          >
            {RESPONSES[status].label}
          </Button>
        ))}
        {canReply ? (
          <Button
            size="sm"
            variant="soft"
            leftIcon={Send}
            loading={actions.busy === key + "replied"}
            disabled={busy || !trimmed}
            onClick={() => respond("replied")}
          >
            Send reply
          </Button>
        ) : null}
        <Button
          size="sm"
          variant="ghost"
          leftIcon={MessageSquare}
          onClick={() =>
            openThread(assignment.message_id, assignment.anchor ?? undefined)
          }
        >
          Open discussion
        </Button>
        <Button
          size="sm"
          variant="ghost"
          leftIcon={ClipboardList}
          loading={actions.busy === key + "task"}
          disabled={busy}
          onClick={createTask}
        >
          Track as task
        </Button>
        <Button
          size="sm"
          variant="ghost"
          leftIcon={Quote}
          onClick={() => quote(assignmentQuote(assignment))}
        >
          Quote to draft
        </Button>
      </div>
      <FeedbackLine feedback={actions.feedback} scope={inCard(assignment.id)} />
    </article>
  );
}

function quoteLines(text: string): string {
  return text
    .split("\n")
    .map((line) => `> ${line}`)
    .join("\n");
}

function assignmentQuote(assignment: Assignment): string {
  const head = `> **${kindLabel(assignment.kind)}** — ${
    assignment.author.name
  } → ${assignment.assignee.name} (${assignment.status})`;
  const reply = assignment.reply
    ? `\n>\n> Reply: ${assignment.reply.replace(/\n/g, "\n> ")}`
    : "";
  return `${head}\n${quoteLines(assignment.body)}${reply}\n`;
}

function RunCard({
  run,
  snapshot,
  actions,
  send,
  openThread,
}: {
  run: Run;
  snapshot: Snapshot;
  actions: TeamActions;
  send: Send;
  openThread: CollaborationProps["openThread"];
}) {
  const me = snapshot.me;
  const key = `card:${run.id}:`;
  const busy = actions.busy !== null;
  const active = ACTIVE_RUN_STATUSES.includes(run.status);
  const thread = snapshot.threads.find((item) => item.id === run.thread_id);
  const question = thread?.replies.find(
    (reply) => reply.id === run.question_id,
  );
  const approval = active ? run.approval : null;
  const shown = runPresentation(run, snapshot.agents);
  const tone = active
    ? run.status === "waiting"
      ? "warning"
      : "info"
    : run.status === "completed"
      ? "success"
      : run.status === "failed"
        ? "danger"
        : "muted";

  const decide = (type: "approve" | "deny" | "takeover", done: string) => {
    if (!approval) return;
    void actions.run(key + type, async () => {
      await send({ type, run_id: run.id, approval_id: approval.id });
      return done;
    });
  };
  const cancel = () => {
    void actions.run(key + "cancel", async () => {
      await send({ type: "cancel_run", run_id: run.id });
      return "Run stopped. Changes it already made are not undone.";
    });
  };

  return (
    <article className={styles.card} aria-label={`Run ${run.status}`}>
      <header className={styles.cardHeader}>
        <span className={styles.badge} data-tone={tone}>
          {RUN_STATUS_LABELS[run.status]}
        </span>
        <span className={styles.meta}>
          {[shown.mode, shown.who, shown.progress]
            .filter((part): part is string => Boolean(part))
            .concat(`asked by ${nameOf(snapshot, run.requester_id)}`)
            .join(" · ")}
        </span>
      </header>
      {question ? <p className={styles.cardBody}>{question.body}</p> : null}
      {run.detail ? <p className={styles.meta}>{run.detail}</p> : null}
      {approval ? (
        <div role="group" aria-label="Tool approval" className={styles.confirm}>
          <p className={styles.approvalText}>
            <Icon icon={ShieldCheck} size="sm" /> {approval.text}
          </p>
          <p className={styles.meta}>
            Approval owner: {nameOf(snapshot, approval.owner_id)}
          </p>
          {approval.owner_id === me.id ? (
            <div className={styles.actions}>
              <Button
                size="sm"
                variant="primary"
                leftIcon={Check}
                loading={actions.busy === key + "approve"}
                disabled={busy}
                onClick={() => decide("approve", "Tool call approved.")}
              >
                Approve
              </Button>
              <Button
                size="sm"
                variant="soft"
                leftIcon={Ban}
                loading={actions.busy === key + "deny"}
                disabled={busy}
                onClick={() => decide("deny", "Tool call denied.")}
              >
                Deny
              </Button>
            </div>
          ) : approval.can_take_over ? (
            <Button
              size="sm"
              variant="soft"
              leftIcon={UserPlus}
              loading={actions.busy === key + "takeover"}
              disabled={busy}
              onClick={() => decide("takeover", "You now own this approval.")}
            >
              Take over
            </Button>
          ) : (
            <p className={styles.hint}>Only the approval owner can answer.</p>
          )}
        </div>
      ) : null}

      <div className={styles.actions}>
        {thread ? (
          <Button
            size="sm"
            variant="ghost"
            leftIcon={MessageSquare}
            onClick={() =>
              openThread(thread.message_id, thread.anchor ?? undefined)
            }
          >
            Open discussion
          </Button>
        ) : null}
        {active && run.requester_id === me.id ? (
          <Button
            size="sm"
            variant="soft"
            leftIcon={Square}
            loading={actions.busy === key + "cancel"}
            disabled={busy}
            onClick={cancel}
          >
            Cancel run
          </Button>
        ) : null}
      </div>
      <FeedbackLine feedback={actions.feedback} scope={inCard(run.id)} />
    </article>
  );
}

function AgentRow({
  agent,
  onRequest,
}: {
  agent: Agent;
  onRequest: (agent: Agent) => void;
}) {
  const files = agent.files ?? [];
  return (
    <article className={styles.card} aria-label={`Agent ${agent.name}`}>
      <header className={styles.cardHeader}>
        <span
          className={styles.badge}
          data-tone={agent.status === "running" ? "info" : "muted"}
        >
          {humanize(agent.status)}
        </span>
        <span className={styles.cardTitle}>{agent.name}</span>
      </header>
      {agent.summary ? (
        <p className={styles.cardBody}>{agent.summary}</p>
      ) : null}
      {files.length > 0 ? (
        <p className={styles.meta}>
          Files: {files.slice(0, 6).join(", ")}
          {files.length > 6 ? ` and ${files.length - 6} more` : ""}
        </p>
      ) : null}
      <div className={styles.actions}>
        <Button
          size="sm"
          variant="soft"
          leftIcon={Send}
          aria-label={`Send request to ${agent.name}`}
          onClick={() => onRequest(agent)}
        >
          Send request
        </Button>
      </div>
    </article>
  );
}

// ---------------------------------------------------------------------------
// Assign or delegate

type AssignTarget =
  | { kind: "member"; actor: Actor }
  | { kind: "agent"; agent: Agent }
  | { kind: "worker" };

function resolveTarget(snapshot: Snapshot, value: string): AssignTarget | null {
  if (value === NEW_WORKER) return { kind: "worker" };
  const [kind, ...rest] = value.split(":");
  const id = rest.join(":");
  if (kind === "member") {
    const actor = snapshot.members.find((member) => member.id === id);
    return actor ? { kind: "member", actor } : null;
  }
  if (kind === "agent") {
    const agent = snapshot.agents.find((candidate) => candidate.id === id);
    return agent ? { kind: "agent", agent } : null;
  }
  return null;
}

function AssignView({
  snapshot,
  messageId,
  selectedAnchor,
  draft,
  setDraft,
  actions,
  send,
  go,
}: {
  snapshot: Snapshot;
  messageId: string;
  selectedAnchor?: Anchor | null;
  draft: AssignDraft;
  setDraft: React.Dispatch<React.SetStateAction<AssignDraft>>;
  actions: TeamActions;
  send: Send;
  go: Go;
}) {
  const legendId = useId();
  const groupName = useId();
  const chatTitle = useAppSelector(
    (state) => selectThreadById(state, snapshot.chat_id)?.title ?? "",
  );
  const me = snapshot.me;
  const people = snapshot.members.filter(
    (member) => member.kind === "user" && member.id !== me.id,
  );
  const agents = useAgentDirectory(snapshot.agents);
  const target = resolveTarget(snapshot, draft.target);
  const chosen = snapshot.threads.find((item) => item.id === draft.threadId);
  const anchorId = messageId || (chosen?.message_id ?? "");
  const anchor = messageId ? selectedAnchor : chosen?.anchor;
  const body = draft.body.trim();
  const busy = actions.busy !== null;

  const problem = !target
    ? "Choose who should do this."
    : !body
      ? "Write the instructions."
      : !anchorId
        ? "Choose the message this belongs to."
        : null;
  const submitLabel =
    target?.kind === "agent"
      ? "Preview request"
      : target?.kind === "worker"
        ? "Start worker"
        : "Assign";
  const choose = (value: string) => {
    setDraft((current) => ({ ...current, target: value, previewing: false }));
  };
  // The chosen agent stays visible and checked even when it is past the
  // mounted page or outside the current search.
  const chosenAgent = target?.kind === "agent" ? target.agent : null;
  const pinned =
    chosenAgent &&
    !agents.page.shown.some((agent) => agent.id === chosenAgent.id)
      ? chosenAgent
      : null;
  const agentOption = (agent: Agent, held: boolean) => {
    const state = agent.summary
      ? `${humanize(agent.status)} · ${agent.summary}`
      : humanize(agent.status);
    return (
      <RadioOption
        key={agent.id}
        name={groupName}
        option={{
          value: `agent:${agent.id}`,
          label: agent.name,
          hint: held ? `Selected · ${state}` : state,
        }}
        checked={draft.target === `agent:${agent.id}`}
        onSelect={choose}
      />
    );
  };

  // Forms reset only the draft that was submitted; edits made while the
  // request was in flight are kept.
  const clearSubmitted = (submitted: AssignDraft) => {
    setDraft((current) => (current === submitted ? EMPTY_ASSIGN : current));
  };
  const assignTo = (assigneeId: string, done: string) => {
    const submitted = draft;
    void actions.run("view:assign", async () => {
      await send({
        type: "assign",
        message_id: anchorId,
        ...(anchor ? { anchor } : {}),
        body,
        assignee_id: assigneeId,
        kind: draft.kind,
      });
      clearSubmitted(submitted);
      go("work");
      return done;
    });
  };
  const startWorker = () => {
    const submitted = draft;
    void actions.run("view:assign", async () => {
      await send({
        type: "ask",
        message_id: anchorId,
        body,
        ...(anchor ? { anchor } : {}),
      });
      clearSubmitted(submitted);
      go("work");
      return "Worker started in this checkout with this chat's tool permissions. Its answer returns to the discussion.";
    });
  };

  const submit = (event: React.FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (problem !== null || busy || !target) return;
    if (target.kind === "agent") {
      setDraft((current) => ({ ...current, previewing: true }));
    } else if (target.kind === "worker") {
      startWorker();
    } else {
      assignTo(
        target.actor.id,
        `${kindLabel(draft.kind)} sent to ${target.actor.name}.`,
      );
    }
  };

  if (draft.previewing && target?.kind === "agent" && anchorId && body) {
    const agent = target.agent;
    const preview = agentRequestPreview({
      recipient: {
        id: agent.id,
        name: agent.name,
        kind: "agent",
        detail: agent.summary ?? agent.status,
      },
      question: draft.body,
      chatAlias: chatTitle || snapshot.chat_id,
      messageId: anchorId,
      anchor,
      members: snapshot.members,
    });
    return (
      <AgentPreview
        preview={preview}
        kind={draft.kind}
        sending={actions.busy === "view:assign"}
        busy={busy}
        onSend={() =>
          assignTo(
            agent.id,
            `Request sent to ${agent.name}. Its answer returns to this chat.`,
          )
        }
        onEdit={() =>
          setDraft((current) => ({ ...current, previewing: false }))
        }
      />
    );
  }

  return (
    <form
      className={styles.form}
      aria-label="Assign or delegate"
      onSubmit={submit}
    >
      <AnchorField
        snapshot={snapshot}
        messageId={messageId}
        anchor={anchor}
        valueKey="id"
        value={draft.threadId}
        onChange={(threadId) =>
          setDraft((current) => ({ ...current, threadId }))
        }
      />
      <fieldset
        role="radiogroup"
        aria-labelledby={legendId}
        className={styles.fieldset}
      >
        <legend id={legendId} className={styles.legend}>
          Assign to
        </legend>
        {people.length > 0 ? (
          <div className={styles.sourceGroup}>
            <h4 className={styles.groupTitle}>People</h4>
            {people.map((member) => (
              <RadioOption
                key={member.id}
                name={groupName}
                option={{ value: `member:${member.id}`, label: member.name }}
                checked={draft.target === `member:${member.id}`}
                onSelect={choose}
              />
            ))}
          </div>
        ) : null}

        {snapshot.agents.length > 0 ? (
          <div className={styles.sourceGroup}>
            <h4 className={styles.groupTitle}>Existing agents</h4>
            <AgentSearch directory={agents} label="Search existing agents" />
            {pinned ? agentOption(pinned, true) : null}
            {agents.page.shown.map((agent) => agentOption(agent, false))}
            <DirectoryFooter directory={agents} />
          </div>
        ) : null}
        <div className={styles.sourceGroup}>
          <h4 className={styles.groupTitle}>New agent</h4>
          <RadioOption
            name={groupName}
            option={{
              value: NEW_WORKER,
              label: "New worker",
              hint: "Starts an agent on this message in this checkout, with this chat's model and tool permissions.",
            }}
            checked={draft.target === NEW_WORKER}
            onSelect={choose}
          />
        </div>
      </fieldset>

      {target?.kind === "worker" ? null : (
        <RadioGroup
          legend="Kind"
          options={ASSIGNMENT_KINDS}
          value={draft.kind}
          onChange={(kind) => setDraft((current) => ({ ...current, kind }))}
        />
      )}
      <Field
        label="Instructions"
        hint={
          target?.kind === "agent"
            ? "Only this text, the source message and its artifact anchor are sent. You review it before sending."
            : "Track it as a task from Work after sending if it needs follow-up."
        }
      >
        {(id, hintId) => (
          <textarea
            id={id}
            aria-describedby={hintId}
            className={styles.textarea}
            rows={4}
            value={draft.body}
            onChange={(event) => {
              const text = event.target.value;
              setDraft((current) => ({
                ...current,
                body: text,
                previewing: false,
              }));
            }}
          />
        )}
      </Field>
      <FormProblem problem={problem} />
      <div className={styles.actions}>
        <Button
          type="submit"
          variant="primary"
          leftIcon={target?.kind === "worker" ? Bot : Send}
          loading={actions.busy === "view:assign"}
          disabled={busy || problem !== null}
        >
          {submitLabel}
        </Button>
        <Button variant="ghost" onClick={() => go("work")}>
          Cancel
        </Button>
      </div>
    </form>
  );
}

function AgentPreview({
  preview,
  kind,
  sending,
  busy,
  onSend,
  onEdit,
}: {
  preview: AgentRequestPreview;
  kind: AssignmentKind;
  sending: boolean;
  busy: boolean;
  onSend: () => void;
  onEdit: () => void;
}) {
  const headingId = useId();
  const anchor = preview.anchor;
  return (
    <section aria-labelledby={headingId} className={styles.preview}>
      <h3 id={headingId} className={styles.sectionTitle}>
        Outgoing request preview
      </h3>
      <dl className={styles.previewList}>
        <dt>To</dt>
        <dd>{preview.recipient.name}</dd>
        <dt>Kind</dt>
        <dd>{kindLabel(kind)}</dd>
        <dt>Message</dt>
        <dd className={styles.previewText}>{preview.question}</dd>
        <dt>Source</dt>
        <dd>
          {preview.sourceChat} · message {preview.sourceMessageId}
        </dd>
        {anchor ? (
          <>
            <dt>Artifact anchor</dt>
            <dd>
              {humanize(anchor.kind)} · {anchor.resource} @ {anchor.revision} ·{" "}
              {anchor.selection}
            </dd>
          </>
        ) : null}
        <dt>Replies return to</dt>
        <dd>{preview.returnAudience}</dd>
      </dl>
      <p className={styles.hint}>
        Nothing else is sent: no chat history, files or attachments. The agent
        gains no authority over this chat, its goal or its approvals.
      </p>
      <div className={styles.actions}>
        <Button
          variant="primary"
          leftIcon={Send}
          loading={sending}
          disabled={busy}
          onClick={onSend}
        >
          Send to {preview.recipient.name}
        </Button>
        <Button variant="ghost" disabled={sending} onClick={onEdit}>
          Edit request
        </Button>
      </div>
    </section>
  );
}
