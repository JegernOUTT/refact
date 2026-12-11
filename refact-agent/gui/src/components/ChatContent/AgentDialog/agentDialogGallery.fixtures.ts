import {
  Eye,
  GitBranch,
  Hourglass,
  LayoutGrid,
  Lock,
  MessageSquare,
  RefreshCw,
  Send,
  Shield,
  Users,
  X,
  type LucideIcon,
} from "lucide-react";
import type {
  AgentDialogCardRow,
  AgentDialogProps,
  AgentDialogStatusTone,
} from "./AgentDialog";
import type { AgentDialogParty } from "./AgentDialogBubble";

export type AgentDialogGalleryFamily = "agent" | "task-board" | "chat-mail";

export type AgentDialogGalleryShape = AgentDialogProps["variant"];

export type AgentDialogGalleryControl =
  | { kind: "open"; label: string; agent: string }
  | { kind: "action"; label: string; primary: boolean };

export type AgentDialogGalleryCase = {
  id: string;
  title: string;
  family: AgentDialogGalleryFamily;
  shape: AgentDialogGalleryShape;
  dialogs: readonly AgentDialogProps[];
  missingControls: readonly AgentDialogGalleryControl[];
  unrendered: readonly string[];
};

export const agentDialogGalleryBubbleLimits: readonly string[] = [
  "time in the header",
  "via as code in the footer",
  "status as plain footer text",
  "recipient name without an avatar",
];

type BubbleSpec = {
  dir: "in" | "out";
  from: string;
  to: string;
  label: string;
  via: string;
  status: string;
  time: string;
  text: string;
};

const QUESTION =
  "Should unauthenticated health checks (`/v1/ping`) count toward the limit?";
const ANSWER = "No. `/v1/ping` bypasses the limiter; add a test for that.";
const RESULT =
  "Added 8 tests in tests/rate_limit.rs: per-user buckets, IP fallback, `Retry-After`, two users behind one IP, and the `/v1/ping` bypass. All pass.";

function openChat(agent: string): AgentDialogGalleryControl {
  return { kind: "open", label: `Open ${agent} ›`, agent };
}

function agent(name: string): AgentDialogParty {
  return { id: `chat-${name}`, name, kind: "agent" };
}

function bubble(spec: BubbleSpec): AgentDialogProps {
  return {
    variant: "bubble",
    ariaLabel: `${spec.label} from ${spec.from} to ${spec.to}`,
    direction: spec.dir === "in" ? "incoming" : "outgoing",
    sender: agent(spec.from),
    recipient: agent(spec.to),
    label: spec.label,
    body: spec.text,
    status: spec.status,
    meta: [
      { label: "Via", value: spec.via },
      { label: "Time", value: spec.time },
    ],
  };
}

function note(icon: LucideIcon, text: string, via: string): AgentDialogProps {
  return { variant: "note", icon, text, via };
}

function card(
  heading: string,
  via: string,
  rows: readonly AgentDialogCardRow[],
): AgentDialogProps {
  return { variant: "card", heading, via, rows };
}

type RowStatus = Pick<
  AgentDialogCardRow,
  "status" | "statusTone" | "statusCheck"
>;

function statusBadge(state: "running" | "done"): RowStatus {
  return state === "running"
    ? { status: "Running", statusTone: "warning" }
    : { status: "Done", statusTone: "success", statusCheck: true };
}

function badge(status: string, statusTone: AgentDialogStatusTone): RowStatus {
  return { status, statusTone };
}

function agentRow(
  name: string,
  secondary: string,
  status: RowStatus,
): AgentDialogCardRow {
  return { id: `chat-${name}`, name, secondary, ...status, avatar: true };
}

export const agentDialogGalleryCases: readonly AgentDialogGalleryCase[] = [
  {
    id: "subagent",
    title: "Start a subagent",
    family: "agent",
    shape: "bubble",
    dialogs: [
      bubble({
        dir: "out",
        from: "fern-27",
        to: "otter-41",
        label: "Assignment",
        via: "subagent",
        status: "running",
        time: "10:47",
        text: "Write unit tests for `RateLimiter`.\nExpected result: a short summary with the test names.",
      }),
    ],
    missingControls: [openChat("otter-41")],
    unrendered: [],
  },
  {
    id: "agent_message",
    title: "Parent → child",
    family: "agent",
    shape: "bubble",
    dialogs: [
      bubble({
        dir: "out",
        from: "fern-27",
        to: "otter-41",
        label: "Message",
        via: "agent_message",
        status: "delivered · append",
        time: "10:48",
        text: "Also cover the 429 response body.",
      }),
    ],
    missingControls: [],
    unrendered: ["muted tone on the Message badge"],
  },
  {
    id: "agent_message · to parent",
    title: "Child → parent note",
    family: "agent",
    shape: "bubble",
    dialogs: [
      bubble({
        dir: "in",
        from: "otter-41",
        to: "fern-27",
        label: "Note",
        via: "agent_message",
        status: "delivered",
        time: "10:48",
        text: "Tests compile; running them now.",
      }),
    ],
    missingControls: [],
    unrendered: ["muted tone on the Note badge"],
  },
  {
    id: "agent_message · expects_reply",
    title: "Child asks a question",
    family: "agent",
    shape: "bubble",
    dialogs: [
      bubble({
        dir: "in",
        from: "otter-41",
        to: "fern-27",
        label: "Question",
        via: "agent_message",
        status: "waiting for an answer",
        time: "10:49",
        text: QUESTION,
      }),
    ],
    missingControls: [],
    unrendered: ["warn tone on the Question badge"],
  },
  {
    id: "agent_message · reply_to",
    title: "Parent answers",
    family: "agent",
    shape: "bubble",
    dialogs: [
      bubble({
        dir: "out",
        from: "fern-27",
        to: "otter-41",
        label: "Answer",
        via: "agent_message",
        status: "answers q-1",
        time: "10:49",
        text: ANSWER,
      }),
    ],
    missingControls: [],
    unrendered: ["success tone on the Answer badge"],
  },
  {
    id: "background result",
    title: "Child finished",
    family: "agent",
    shape: "bubble",
    dialogs: [
      bubble({
        dir: "in",
        from: "otter-41",
        to: "fern-27",
        label: "Result",
        via: "background result",
        status: "completed",
        time: "10:52",
        text: RESULT,
      }),
    ],
    missingControls: [openChat("otter-41")],
    unrendered: ["success tone on the Result badge"],
  },
  {
    id: "agent_result",
    title: "Parent reads a result",
    family: "agent",
    shape: "bubble",
    dialogs: [
      bubble({
        dir: "in",
        from: "moss-16",
        to: "quill-90",
        label: "Result",
        via: "agent_result",
        status: "fetched on request",
        time: "yesterday",
        text: "Bisected to 9e7006e: the daemon test races the port release.",
      }),
    ],
    missingControls: [],
    unrendered: ["success tone on the Result badge"],
  },
  {
    id: "agent_lifecycle · continue",
    title: "Ask a finished child for more",
    family: "agent",
    shape: "bubble",
    dialogs: [
      bubble({
        dir: "out",
        from: "fern-27",
        to: "otter-41",
        label: "Continue",
        via: "agent_lifecycle",
        status: "queued",
        time: "10:55",
        text: "Also add a property test for the bucket refill.",
      }),
    ],
    missingControls: [],
    unrendered: [],
  },
  {
    id: "agent_approval",
    title: "Child needs approval",
    family: "agent",
    shape: "bubble",
    dialogs: [
      bubble({
        dir: "in",
        from: "moss-16",
        to: "quill-90",
        label: "Approval",
        via: "agent_approval",
        status: "waiting",
        time: "11:02",
        text: "May I run `cargo clean`? It deletes target/.",
      }),
      bubble({
        dir: "out",
        from: "quill-90",
        to: "moss-16",
        label: "Approved",
        via: "agent_approval",
        status: "approve",
        time: "11:02",
        text: "Approved once: `cargo clean`.",
      }),
    ],
    missingControls: [
      { kind: "action", label: "Approve once", primary: true },
      { kind: "action", label: "Reject", primary: false },
    ],
    unrendered: [
      "warn tone on the Approval badge",
      "success tone on the Approved badge",
    ],
  },
  {
    id: "agent_message · peer",
    title: "Another chat writes (peer grant)",
    family: "agent",
    shape: "bubble",
    dialogs: [
      bubble({
        dir: "in",
        from: "heron-14",
        to: "otter-41",
        label: "Peer",
        via: "agent_message",
        status: "informational",
        time: "10:50",
        text: "The 429 toast reads `Retry-After`; please keep it.",
      }),
    ],
    missingControls: [],
    unrendered: ["muted tone on the Peer badge"],
  },
  {
    id: "wait",
    title: "Waiting on a child",
    family: "agent",
    shape: "note",
    dialogs: [note(Hourglass, "Waiting for otter-41 · 0:42", "wait")],
    missingControls: [],
    unrendered: [
      "thinking dots in place of the hourglass icon",
      "alias chip for otter-41",
    ],
  },
  {
    id: "agent_cancel",
    title: "Cancel a child",
    family: "agent",
    shape: "note",
    dialogs: [
      note(
        X,
        "quill-90 cancelled moss-16: superseded by the fix in ash-71",
        "agent_cancel",
      ),
    ],
    missingControls: [],
    unrendered: ["alias chip for quill-90", "alias chip for moss-16"],
  },
  {
    id: "agent_lifecycle · inspect / recover / close",
    title: "Lifecycle changes",
    family: "agent",
    shape: "note",
    dialogs: [
      note(Eye, "fern-27 inspected otter-41 (revision 12)", "inspect"),
      note(
        RefreshCw,
        "quill-90 recovered moss-16 on its saved history",
        "recover",
      ),
      note(Lock, "quill-90 closed moss-16", "close"),
    ],
    missingControls: [],
    unrendered: [
      "alias chip for fern-27",
      "alias chip for otter-41",
      "alias chip for quill-90",
      "alias chip for moss-16",
    ],
  },
  {
    id: "agent_peer_grant",
    title: "Let another chat send mail",
    family: "agent",
    shape: "note",
    dialogs: [
      note(
        Shield,
        "iris-22 let heron-14 mail otter-41 for 1 h",
        "agent_peer_grant · mail",
      ),
    ],
    missingControls: [],
    unrendered: [
      "alias chip for iris-22",
      "alias chip for heron-14",
      "alias chip for otter-41",
    ],
  },
  {
    id: "team_seat",
    title: "Take a seat in a team",
    family: "agent",
    shape: "note",
    dialogs: [
      note(
        Users,
        "otter-41 took the tester seat in team ratelimit",
        "team_seat · claim",
      ),
    ],
    missingControls: [],
    unrendered: ["alias chip for otter-41", "bold seat and team names"],
  },
  {
    id: "team_role_grant",
    title: "Role-based access",
    family: "agent",
    shape: "note",
    dialogs: [
      note(
        Shield,
        "fern-27 let the tester seat (otter-41) mail heron-14",
        "team_role_grant",
      ),
    ],
    missingControls: [],
    unrendered: [
      "alias chip for fern-27",
      "alias chip for otter-41",
      "alias chip for heron-14",
    ],
  },
  {
    id: "agent_status",
    title: "One agent",
    family: "agent",
    shape: "card",
    dialogs: [
      card("Status", "agent_status", [
        agentRow(
          "otter-41",
          "Running cargo test rate_limit · 2 min",
          statusBadge("running"),
        ),
      ]),
    ],
    missingControls: [],
    unrendered: [],
  },
  {
    id: "agent_list",
    title: "Children of this chat",
    family: "agent",
    shape: "card",
    dialogs: [
      card("Subagents of fern-27", "agent_list", [
        agentRow(
          "otter-41",
          "Write tests for RateLimiter",
          statusBadge("done"),
        ),
        agentRow("lark-55", "Draft the docs page", badge("Cancelled", "muted")),
      ]),
    ],
    missingControls: [],
    unrendered: [],
  },
  {
    id: "agents_overview",
    title: "Tree and open questions",
    family: "agent",
    shape: "card",
    dialogs: [
      card("Agents under fern-27", "agents_overview", [
        agentRow(
          "otter-41",
          "1 open question: “Should unauthenticated health checks…”",
          badge("Question", "warning"),
        ),
        agentRow(
          "heron-14",
          "Peer of iris-22 · may mail otter-41 for 1 h",
          badge("Peer", "muted"),
        ),
      ]),
    ],
    missingControls: [],
    unrendered: [],
  },
  {
    id: "agent_mailbox",
    title: "What this chat sent",
    family: "agent",
    shape: "card",
    dialogs: [
      card("Mailbox of fern-27", "agent_mailbox", [
        {
          id: "mail-1",
          name: "→ otter-41",
          secondary: "Answer to q-1 · delivered",
          icon: Send,
        },
        {
          id: "mail-2",
          name: "→ otter-41",
          secondary: "Message · delivered",
          icon: Send,
        },
        {
          id: "mail-3",
          name: "→ moss-16",
          secondary: "Message · expired, no boundary within 10 min",
          icon: Send,
        },
      ]),
    ],
    missingControls: [],
    unrendered: [],
  },
  {
    id: "spawn_agent",
    title: "Planner assigns a card",
    family: "task-board",
    shape: "bubble",
    dialogs: [
      bubble({
        dir: "out",
        from: "cedar-12",
        to: "lark-55",
        label: "Assignment",
        via: "spawn_agent",
        status: "running · T-3",
        time: "09:30",
        text: "Card T-3: build the Users page with roles and invite links.",
      }),
    ],
    missingControls: [],
    unrendered: [],
  },
  {
    id: "agent_ask_planner",
    title: "Worker asks the planner",
    family: "task-board",
    shape: "bubble",
    dialogs: [
      bubble({
        dir: "in",
        from: "lark-55",
        to: "cedar-12",
        label: "Question",
        via: "agent_ask_planner",
        status: "urgency: block",
        time: "09:41",
        text: "Should invite links expire by default?",
      }),
    ],
    missingControls: [],
    unrendered: ["warn tone on the Question badge"],
  },
  {
    id: "planner_reply",
    title: "Planner answers",
    family: "task-board",
    shape: "bubble",
    dialogs: [
      bubble({
        dir: "out",
        from: "cedar-12",
        to: "lark-55",
        label: "Answer",
        via: "planner_reply",
        status: "delivered",
        time: "09:42",
        text: "Yes, after 7 days.",
      }),
    ],
    missingControls: [],
    unrendered: ["success tone on the Answer badge"],
  },
  {
    id: "agent_finish",
    title: "Worker reports back",
    family: "task-board",
    shape: "bubble",
    dialogs: [
      bubble({
        dir: "in",
        from: "lark-55",
        to: "cedar-12",
        label: "Report",
        via: "agent_finish",
        status: "completed · T-3",
        time: "10:15",
        text: "T-3 done: Users page with roles, invite links and chat access.",
      }),
    ],
    missingControls: [],
    unrendered: ["success tone on the Report badge"],
  },
  {
    id: "check_agents",
    title: "Card agents at a glance",
    family: "task-board",
    shape: "card",
    dialogs: [
      card("Card agents", "check_agents", [
        {
          id: "T-3",
          name: "T-3 · lark-55",
          secondary: "Users page",
          ...statusBadge("done"),
          avatar: { seed: "lark-55" },
        },
        {
          id: "T-4",
          name: "T-4 · vale-38",
          secondary: "Share button in chats",
          ...statusBadge("running"),
          avatar: { seed: "vale-38" },
        },
        {
          id: "T-5",
          name: "T-5 · rush-71",
          secondary: "Password storage",
          ...badge("Needs approval", "warning"),
          avatar: { seed: "rush-71" },
        },
      ]),
    ],
    missingControls: [],
    unrendered: [],
  },
  {
    id: "task_questions_list",
    title: "Questions on cards",
    family: "task-board",
    shape: "card",
    dialogs: [
      card("Questions", "task_questions_list", [
        {
          id: "T-3-question",
          name: "T-3",
          secondary: "Should invite links expire by default? · answered",
          icon: MessageSquare,
        },
        {
          id: "T-5-question",
          name: "T-5",
          secondary: "Use argon2 for password hashes? · open",
          icon: MessageSquare,
        },
      ]),
    ],
    missingControls: [],
    unrendered: [],
  },
  {
    id: "board_discover",
    title: "Read the board",
    family: "task-board",
    shape: "card",
    dialogs: [
      card("Board", "board_discover", [
        {
          id: "T-4",
          name: "T-4 Share button in chats",
          secondary: "Claimed by vale-38 · reviewer cedar-12 · depends on T-3",
          icon: LayoutGrid,
        },
      ]),
    ],
    missingControls: [],
    unrendered: [],
  },
  {
    id: "chats.mail · note",
    title: "A note to another chat",
    family: "chat-mail",
    shape: "bubble",
    dialogs: [
      bubble({
        dir: "in",
        from: "heron-14",
        to: "otter-41",
        label: "Note",
        via: "chat mail",
        status: "note",
        time: "10:50",
        text: "Heads-up: the 429 toast reads `Retry-After`.",
      }),
    ],
    missingControls: [],
    unrendered: ["muted tone on the Note badge"],
  },
  {
    id: "chats.mail · request",
    title: "A tracked request",
    family: "chat-mail",
    shape: "bubble",
    dialogs: [
      bubble({
        dir: "in",
        from: "iris-22",
        to: "fern-27",
        label: "Request",
        via: "chat mail",
        status: "r-12 · open",
        time: "11:10",
        text: "Can the 429 response include `X-RateLimit-Remaining`?",
      }),
    ],
    missingControls: [],
    unrendered: [],
  },
  {
    id: "chats.mail · assignment",
    title: "Hand work to another chat",
    family: "chat-mail",
    shape: "bubble",
    dialogs: [
      bubble({
        dir: "out",
        from: "fern-27",
        to: "sage-56",
        label: "Assignment",
        via: "chat mail",
        status: "work: rate-limit UI",
        time: "11:12",
        text: "Show the remaining quota in the toolbar.",
      }),
    ],
    missingControls: [],
    unrendered: [],
  },
  {
    id: "chats.reply",
    title: "Answer a request",
    family: "chat-mail",
    shape: "bubble",
    dialogs: [
      bubble({
        dir: "out",
        from: "fern-27",
        to: "iris-22",
        label: "Reply",
        via: "chat mail",
        status: "done · r-12",
        time: "11:20",
        text: "Added `X-RateLimit-Remaining`.",
      }),
    ],
    missingControls: [],
    unrendered: ["success tone on the Reply badge"],
  },
  {
    id: "chats.withdraw",
    title: "Withdraw a request",
    family: "chat-mail",
    shape: "note",
    dialogs: [note(X, "iris-22 withdrew request r-12", "chats.withdraw")],
    missingControls: [],
    unrendered: ["alias chip for iris-22"],
  },
  {
    id: "chats.branch",
    title: "Branch a chat",
    family: "chat-mail",
    shape: "note",
    dialogs: [
      note(
        GitBranch,
        "fern-27 branched sage-60 to try a sliding window",
        "chats.branch",
      ),
    ],
    missingControls: [],
    unrendered: ["alias chip for fern-27", "alias chip for sage-60"],
  },
];
