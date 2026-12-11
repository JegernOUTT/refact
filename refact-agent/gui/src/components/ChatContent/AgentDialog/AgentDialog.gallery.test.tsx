import { LayoutGrid, MessageSquare, Send, Users, X } from "lucide-react";
import { describe, expect, it } from "vitest";
import { render, within } from "../../../utils/test-utils";
import { Avatar } from "../../ui";
import avatarStyles from "../../ui/Avatar/Avatar.module.css";
import badgeStyles from "../../ui/Badge/Badge.module.css";
import iconStyles from "../../ui/Icon/Icon.module.css";
import listRowStyles from "../../ui/ListRow/ListRow.module.css";
import {
  AgentDialog,
  type AgentDialogCardRow,
  type AgentDialogProps,
} from "./AgentDialog";
import dialogStyles from "./AgentDialog.module.css";
import bubbleStyles from "./AgentDialogBubble.module.css";
import {
  agentDialogGalleryBubbleLimits,
  agentDialogGalleryCases,
  type AgentDialogGalleryCase,
  type AgentDialogGalleryControl,
} from "./agentDialogGallery.fixtures";

type Tone = "accent" | "muted" | "warn" | "success";

type BubbleFacts = {
  from: string;
  to: string;
  label: string;
  tone: Tone;
  body: string;
  code?: string[];
  status: string;
  via: string;
  time: string;
};

type BubbleExpectation = BubbleFacts & {
  shape: "bubble";
  direction: "incoming" | "outgoing";
};

type NoteExpectation = {
  shape: "note";
  icon: string;
  text: string;
  chips: string[];
  via: string;
};

type RowExpectation = {
  name: string;
  secondary: string;
  status?: { text: string; tone: Tone; check?: true };
  avatar?: string;
  icon?: "send" | "msg" | "grid";
};

type CardExpectation = {
  shape: "card";
  heading: string;
  via: string;
  rows: RowExpectation[];
};

type DialogExpectation = BubbleExpectation | NoteExpectation | CardExpectation;

type ControlExpectation =
  | { kind: "open"; agent: string }
  | { kind: "action"; label: string; primary: boolean };

type CaseExpectation = {
  id: string;
  title: string;
  family: "agent" | "task-board" | "chat-mail";
  dialogs: DialogExpectation[];
  controls?: ControlExpectation[];
  unrendered?: string[];
};

const QUESTION =
  "Should unauthenticated health checks (/v1/ping) count toward the limit?";
const ANSWER = "No. /v1/ping bypasses the limiter; add a test for that.";
const RESULT =
  "Added 8 tests in tests/rate_limit.rs: per-user buckets, IP fallback, Retry-After, two users behind one IP, and the /v1/ping bypass. All pass.";

const incoming = (facts: BubbleFacts): BubbleExpectation => ({
  shape: "bubble",
  direction: "incoming",
  ...facts,
});

const outgoing = (facts: BubbleFacts): BubbleExpectation => ({
  shape: "bubble",
  direction: "outgoing",
  ...facts,
});

const note = (
  icon: string,
  text: string,
  chips: string[],
  via: string,
): NoteExpectation => ({ shape: "note", icon, text, chips, via });

const card = (
  heading: string,
  via: string,
  rows: RowExpectation[],
): CardExpectation => ({ shape: "card", heading, via, rows });

const chipLimits = (...aliases: string[]) =>
  aliases.map((alias) => `alias chip for ${alias}`);

const gallery: CaseExpectation[] = [
  {
    id: "subagent",
    title: "Start a subagent",
    family: "agent",
    dialogs: [
      outgoing({
        from: "fern-27",
        to: "otter-41",
        label: "Assignment",
        tone: "accent",
        body: "Write unit tests for RateLimiter. Expected result: a short summary with the test names.",
        code: ["RateLimiter"],
        status: "running",
        via: "subagent",
        time: "10:47",
      }),
    ],
    controls: [{ kind: "open", agent: "otter-41" }],
  },
  {
    id: "agent_message",
    title: "Parent → child",
    family: "agent",
    dialogs: [
      outgoing({
        from: "fern-27",
        to: "otter-41",
        label: "Message",
        tone: "muted",
        body: "Also cover the 429 response body.",
        status: "delivered · append",
        via: "agent_message",
        time: "10:48",
      }),
    ],
    unrendered: ["muted tone on the Message badge"],
  },
  {
    id: "agent_message · to parent",
    title: "Child → parent note",
    family: "agent",
    dialogs: [
      incoming({
        from: "otter-41",
        to: "fern-27",
        label: "Note",
        tone: "muted",
        body: "Tests compile; running them now.",
        status: "delivered",
        via: "agent_message",
        time: "10:48",
      }),
    ],
    unrendered: ["muted tone on the Note badge"],
  },
  {
    id: "agent_message · expects_reply",
    title: "Child asks a question",
    family: "agent",
    dialogs: [
      incoming({
        from: "otter-41",
        to: "fern-27",
        label: "Question",
        tone: "warn",
        body: QUESTION,
        code: ["/v1/ping"],
        status: "waiting for an answer",
        via: "agent_message",
        time: "10:49",
      }),
    ],
    unrendered: ["warn tone on the Question badge"],
  },
  {
    id: "agent_message · reply_to",
    title: "Parent answers",
    family: "agent",
    dialogs: [
      outgoing({
        from: "fern-27",
        to: "otter-41",
        label: "Answer",
        tone: "success",
        body: ANSWER,
        code: ["/v1/ping"],
        status: "answers q-1",
        via: "agent_message",
        time: "10:49",
      }),
    ],
    unrendered: ["success tone on the Answer badge"],
  },
  {
    id: "background result",
    title: "Child finished",
    family: "agent",
    dialogs: [
      incoming({
        from: "otter-41",
        to: "fern-27",
        label: "Result",
        tone: "success",
        body: RESULT,
        code: ["Retry-After", "/v1/ping"],
        status: "completed",
        via: "background result",
        time: "10:52",
      }),
    ],
    controls: [{ kind: "open", agent: "otter-41" }],
    unrendered: ["success tone on the Result badge"],
  },
  {
    id: "agent_result",
    title: "Parent reads a result",
    family: "agent",
    dialogs: [
      incoming({
        from: "moss-16",
        to: "quill-90",
        label: "Result",
        tone: "success",
        body: "Bisected to 9e7006e: the daemon test races the port release.",
        status: "fetched on request",
        via: "agent_result",
        time: "yesterday",
      }),
    ],
    unrendered: ["success tone on the Result badge"],
  },
  {
    id: "agent_lifecycle · continue",
    title: "Ask a finished child for more",
    family: "agent",
    dialogs: [
      outgoing({
        from: "fern-27",
        to: "otter-41",
        label: "Continue",
        tone: "accent",
        body: "Also add a property test for the bucket refill.",
        status: "queued",
        via: "agent_lifecycle",
        time: "10:55",
      }),
    ],
  },
  {
    id: "agent_approval",
    title: "Child needs approval",
    family: "agent",
    dialogs: [
      incoming({
        from: "moss-16",
        to: "quill-90",
        label: "Approval",
        tone: "warn",
        body: "May I run cargo clean? It deletes target/.",
        code: ["cargo clean"],
        status: "waiting",
        via: "agent_approval",
        time: "11:02",
      }),
      outgoing({
        from: "quill-90",
        to: "moss-16",
        label: "Approved",
        tone: "success",
        body: "Approved once: cargo clean.",
        code: ["cargo clean"],
        status: "approve",
        via: "agent_approval",
        time: "11:02",
      }),
    ],
    controls: [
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
    dialogs: [
      incoming({
        from: "heron-14",
        to: "otter-41",
        label: "Peer",
        tone: "muted",
        body: "The 429 toast reads Retry-After; please keep it.",
        code: ["Retry-After"],
        status: "informational",
        via: "agent_message",
        time: "10:50",
      }),
    ],
    unrendered: ["muted tone on the Peer badge"],
  },
  {
    id: "wait",
    title: "Waiting on a child",
    family: "agent",
    dialogs: [
      note("hourglass", "Waiting for otter-41 · 0:42", ["otter-41"], "wait"),
    ],
    unrendered: [
      "thinking dots in place of the hourglass icon",
      ...chipLimits("otter-41"),
    ],
  },
  {
    id: "agent_cancel",
    title: "Cancel a child",
    family: "agent",
    dialogs: [
      note(
        "x",
        "quill-90 cancelled moss-16: superseded by the fix in ash-71",
        ["quill-90", "moss-16"],
        "agent_cancel",
      ),
    ],
    unrendered: chipLimits("quill-90", "moss-16"),
  },
  {
    id: "agent_lifecycle · inspect / recover / close",
    title: "Lifecycle changes",
    family: "agent",
    dialogs: [
      note(
        "eye",
        "fern-27 inspected otter-41 (revision 12)",
        ["fern-27", "otter-41"],
        "inspect",
      ),
      note(
        "refresh-cw",
        "quill-90 recovered moss-16 on its saved history",
        ["quill-90", "moss-16"],
        "recover",
      ),
      note("lock", "quill-90 closed moss-16", ["quill-90", "moss-16"], "close"),
    ],
    unrendered: chipLimits("fern-27", "otter-41", "quill-90", "moss-16"),
  },
  {
    id: "agent_peer_grant",
    title: "Let another chat send mail",
    family: "agent",
    dialogs: [
      note(
        "shield",
        "iris-22 let heron-14 mail otter-41 for 1 h",
        ["iris-22", "heron-14", "otter-41"],
        "agent_peer_grant · mail",
      ),
    ],
    unrendered: chipLimits("iris-22", "heron-14", "otter-41"),
  },
  {
    id: "team_seat",
    title: "Take a seat in a team",
    family: "agent",
    dialogs: [
      note(
        "users",
        "otter-41 took the tester seat in team ratelimit",
        ["otter-41"],
        "team_seat · claim",
      ),
    ],
    unrendered: [...chipLimits("otter-41"), "bold seat and team names"],
  },
  {
    id: "team_role_grant",
    title: "Role-based access",
    family: "agent",
    dialogs: [
      note(
        "shield",
        "fern-27 let the tester seat (otter-41) mail heron-14",
        ["fern-27", "otter-41", "heron-14"],
        "team_role_grant",
      ),
    ],
    unrendered: chipLimits("fern-27", "otter-41", "heron-14"),
  },
  {
    id: "agent_status",
    title: "One agent",
    family: "agent",
    dialogs: [
      card("Status", "agent_status", [
        {
          name: "otter-41",
          secondary: "Running cargo test rate_limit · 2 min",
          status: { text: "Running", tone: "warn" },
          avatar: "otter-41",
        },
      ]),
    ],
  },
  {
    id: "agent_list",
    title: "Children of this chat",
    family: "agent",
    dialogs: [
      card("Subagents of fern-27", "agent_list", [
        {
          name: "otter-41",
          secondary: "Write tests for RateLimiter",
          status: { text: "Done", tone: "success", check: true },
          avatar: "otter-41",
        },
        {
          name: "lark-55",
          secondary: "Draft the docs page",
          status: { text: "Cancelled", tone: "muted" },
          avatar: "lark-55",
        },
      ]),
    ],
  },
  {
    id: "agents_overview",
    title: "Tree and open questions",
    family: "agent",
    dialogs: [
      card("Agents under fern-27", "agents_overview", [
        {
          name: "otter-41",
          secondary: "1 open question: “Should unauthenticated health checks…”",
          status: { text: "Question", tone: "warn" },
          avatar: "otter-41",
        },
        {
          name: "heron-14",
          secondary: "Peer of iris-22 · may mail otter-41 for 1 h",
          status: { text: "Peer", tone: "muted" },
          avatar: "heron-14",
        },
      ]),
    ],
  },
  {
    id: "agent_mailbox",
    title: "What this chat sent",
    family: "agent",
    dialogs: [
      card("Mailbox of fern-27", "agent_mailbox", [
        {
          name: "→ otter-41",
          secondary: "Answer to q-1 · delivered",
          icon: "send",
        },
        { name: "→ otter-41", secondary: "Message · delivered", icon: "send" },
        {
          name: "→ moss-16",
          secondary: "Message · expired, no boundary within 10 min",
          icon: "send",
        },
      ]),
    ],
  },
  {
    id: "spawn_agent",
    title: "Planner assigns a card",
    family: "task-board",
    dialogs: [
      outgoing({
        from: "cedar-12",
        to: "lark-55",
        label: "Assignment",
        tone: "accent",
        body: "Card T-3: build the Users page with roles and invite links.",
        status: "running · T-3",
        via: "spawn_agent",
        time: "09:30",
      }),
    ],
  },
  {
    id: "agent_ask_planner",
    title: "Worker asks the planner",
    family: "task-board",
    dialogs: [
      incoming({
        from: "lark-55",
        to: "cedar-12",
        label: "Question",
        tone: "warn",
        body: "Should invite links expire by default?",
        status: "urgency: block",
        via: "agent_ask_planner",
        time: "09:41",
      }),
    ],
    unrendered: ["warn tone on the Question badge"],
  },
  {
    id: "planner_reply",
    title: "Planner answers",
    family: "task-board",
    dialogs: [
      outgoing({
        from: "cedar-12",
        to: "lark-55",
        label: "Answer",
        tone: "success",
        body: "Yes, after 7 days.",
        status: "delivered",
        via: "planner_reply",
        time: "09:42",
      }),
    ],
    unrendered: ["success tone on the Answer badge"],
  },
  {
    id: "agent_finish",
    title: "Worker reports back",
    family: "task-board",
    dialogs: [
      incoming({
        from: "lark-55",
        to: "cedar-12",
        label: "Report",
        tone: "success",
        body: "T-3 done: Users page with roles, invite links and chat access.",
        status: "completed · T-3",
        via: "agent_finish",
        time: "10:15",
      }),
    ],
    unrendered: ["success tone on the Report badge"],
  },
  {
    id: "check_agents",
    title: "Card agents at a glance",
    family: "task-board",
    dialogs: [
      card("Card agents", "check_agents", [
        {
          name: "T-3 · lark-55",
          secondary: "Users page",
          status: { text: "Done", tone: "success", check: true },
          avatar: "lark-55",
        },
        {
          name: "T-4 · vale-38",
          secondary: "Share button in chats",
          status: { text: "Running", tone: "warn" },
          avatar: "vale-38",
        },
        {
          name: "T-5 · rush-71",
          secondary: "Password storage",
          status: { text: "Needs approval", tone: "warn" },
          avatar: "rush-71",
        },
      ]),
    ],
  },
  {
    id: "task_questions_list",
    title: "Questions on cards",
    family: "task-board",
    dialogs: [
      card("Questions", "task_questions_list", [
        {
          name: "T-3",
          secondary: "Should invite links expire by default? · answered",
          icon: "msg",
        },
        {
          name: "T-5",
          secondary: "Use argon2 for password hashes? · open",
          icon: "msg",
        },
      ]),
    ],
  },
  {
    id: "board_discover",
    title: "Read the board",
    family: "task-board",
    dialogs: [
      card("Board", "board_discover", [
        {
          name: "T-4 Share button in chats",
          secondary: "Claimed by vale-38 · reviewer cedar-12 · depends on T-3",
          icon: "grid",
        },
      ]),
    ],
  },
  {
    id: "chats.mail · note",
    title: "A note to another chat",
    family: "chat-mail",
    dialogs: [
      incoming({
        from: "heron-14",
        to: "otter-41",
        label: "Note",
        tone: "muted",
        body: "Heads-up: the 429 toast reads Retry-After.",
        code: ["Retry-After"],
        status: "note",
        via: "chat mail",
        time: "10:50",
      }),
    ],
    unrendered: ["muted tone on the Note badge"],
  },
  {
    id: "chats.mail · request",
    title: "A tracked request",
    family: "chat-mail",
    dialogs: [
      incoming({
        from: "iris-22",
        to: "fern-27",
        label: "Request",
        tone: "accent",
        body: "Can the 429 response include X-RateLimit-Remaining?",
        code: ["X-RateLimit-Remaining"],
        status: "r-12 · open",
        via: "chat mail",
        time: "11:10",
      }),
    ],
  },
  {
    id: "chats.mail · assignment",
    title: "Hand work to another chat",
    family: "chat-mail",
    dialogs: [
      outgoing({
        from: "fern-27",
        to: "sage-56",
        label: "Assignment",
        tone: "accent",
        body: "Show the remaining quota in the toolbar.",
        status: "work: rate-limit UI",
        via: "chat mail",
        time: "11:12",
      }),
    ],
  },
  {
    id: "chats.reply",
    title: "Answer a request",
    family: "chat-mail",
    dialogs: [
      outgoing({
        from: "fern-27",
        to: "iris-22",
        label: "Reply",
        tone: "success",
        body: "Added X-RateLimit-Remaining.",
        code: ["X-RateLimit-Remaining"],
        status: "done · r-12",
        via: "chat mail",
        time: "11:20",
      }),
    ],
    unrendered: ["success tone on the Reply badge"],
  },
  {
    id: "chats.withdraw",
    title: "Withdraw a request",
    family: "chat-mail",
    dialogs: [
      note("x", "iris-22 withdrew request r-12", ["iris-22"], "chats.withdraw"),
    ],
    unrendered: chipLimits("iris-22"),
  },
  {
    id: "chats.branch",
    title: "Branch a chat",
    family: "chat-mail",
    dialogs: [
      note(
        "git-branch",
        "fern-27 branched sage-60 to try a sliding window",
        ["fern-27", "sage-60"],
        "chats.branch",
      ),
    ],
    unrendered: chipLimits("fern-27", "sage-60"),
  },
];

const inventory: [string, string, string][] = [
  ["subagent", "Start a subagent", "bubble"],
  ["agent_message", "Parent → child", "bubble"],
  ["agent_message · to parent", "Child → parent note", "bubble"],
  ["agent_message · expects_reply", "Child asks a question", "bubble"],
  ["agent_message · reply_to", "Parent answers", "bubble"],
  ["background result", "Child finished", "bubble"],
  ["agent_result", "Parent reads a result", "bubble"],
  ["agent_lifecycle · continue", "Ask a finished child for more", "bubble"],
  ["agent_approval", "Child needs approval", "bubble"],
  ["agent_message · peer", "Another chat writes (peer grant)", "bubble"],
  ["wait", "Waiting on a child", "note"],
  ["agent_cancel", "Cancel a child", "note"],
  ["agent_lifecycle · inspect / recover / close", "Lifecycle changes", "note"],
  ["agent_peer_grant", "Let another chat send mail", "note"],
  ["team_seat", "Take a seat in a team", "note"],
  ["team_role_grant", "Role-based access", "note"],
  ["agent_status", "One agent", "card"],
  ["agent_list", "Children of this chat", "card"],
  ["agents_overview", "Tree and open questions", "card"],
  ["agent_mailbox", "What this chat sent", "card"],
  ["spawn_agent", "Planner assigns a card", "bubble"],
  ["agent_ask_planner", "Worker asks the planner", "bubble"],
  ["planner_reply", "Planner answers", "bubble"],
  ["agent_finish", "Worker reports back", "bubble"],
  ["check_agents", "Card agents at a glance", "card"],
  ["task_questions_list", "Questions on cards", "card"],
  ["board_discover", "Read the board", "card"],
  ["chats.mail · note", "A note to another chat", "bubble"],
  ["chats.mail · request", "A tracked request", "bubble"],
  ["chats.mail · assignment", "Hand work to another chat", "bubble"],
  ["chats.reply", "Answer a request", "bubble"],
  ["chats.withdraw", "Withdraw a request", "note"],
  ["chats.branch", "Branch a chat", "note"],
];

const CONTROLS =
  'a, button, input, select, textarea, iframe, form, [role="button"], [role="link"], [contenteditable]';

const toneClass: Record<Tone, string> = {
  accent: badgeStyles.accent,
  muted: badgeStyles.muted,
  warn: badgeStyles.warning,
  success: badgeStyles.success,
};

const iconToneClass: Record<Tone, string> = {
  accent: iconStyles["tone-accent"],
  muted: iconStyles["tone-muted"],
  warn: iconStyles["tone-warning"],
  success: iconStyles["tone-success"],
};

const rowIconClass: Record<NonNullable<RowExpectation["icon"]>, string> = {
  send: "lucide-send",
  msg: "lucide-message-square",
  grid: "lucide-layout-grid",
};

const badgeTones = [
  badgeStyles.default,
  badgeStyles.accent,
  badgeStyles.success,
  badgeStyles.warning,
  badgeStyles.danger,
  badgeStyles.muted,
];

function galleryCase(id: string): AgentDialogGalleryCase {
  const found = agentDialogGalleryCases.find((entry) => entry.id === id);
  if (found === undefined) throw new Error(`missing gallery case ${id}`);
  return found;
}

function expectationFor(id: string): CaseExpectation {
  const found = gallery.find((entry) => entry.id === id);
  if (found === undefined) throw new Error(`missing expectation ${id}`);
  return found;
}

function renderDialogs(
  id: string,
  dialogs: readonly AgentDialogProps[],
): HTMLElement {
  const { container } = render(
    <>
      {dialogs.map((dialog, index) => (
        <AgentDialog key={`${id}-${index}`} {...dialog} />
      ))}
    </>,
  );
  return container;
}

function flat(element: Element | null): string {
  return (element?.textContent ?? "").replace(/\s+/g, " ").trim();
}

function only(parent: Element, selector: string): Element {
  const found = parent.querySelectorAll(selector);
  expect(found).toHaveLength(1);
  return found[0];
}

function follows(first: Node, second: Node): boolean {
  return Boolean(
    first.compareDocumentPosition(second) & Node.DOCUMENT_POSITION_FOLLOWING,
  );
}

function shapeOf(part: Element): DialogExpectation["shape"] {
  if (part.tagName === "ARTICLE") return "bubble";
  if (part.getAttribute("role") === "note") return "note";
  return "card";
}

function artOf(avatar: Element | null): string | null {
  return avatar?.querySelector("svg")?.innerHTML ?? null;
}

function seededArt(seed: string): string | null {
  const { container, unmount } = render(
    <Avatar name={seed} kind="agent" decorative />,
  );
  const art = artOf(container.querySelector(`.${avatarStyles.avatar}`));
  unmount();
  return art;
}

function expectAvatar(
  avatar: Element | null,
  seed: string,
  limits: readonly string[],
) {
  expect(avatar).not.toBeNull();
  const expected = seededArt(seed);
  expect(expected).not.toBeNull();
  if (artOf(avatar) !== expected) {
    expect(limits).toContain(`avatar seeded by ${seed}`);
  }
}

function expectTone(
  badge: Element,
  label: string,
  tone: Tone,
  limits: readonly string[],
) {
  expect(toneClass[tone]).toBeTruthy();
  if (!badge.classList.contains(toneClass[tone])) {
    expect(limits).toContain(`${tone} tone on the ${label} badge`);
  }
}

function expectBubble(
  part: Element,
  expected: BubbleExpectation,
  limits: readonly string[],
) {
  expect(part).toHaveAttribute(
    "aria-label",
    `${expected.label} from ${expected.from} to ${expected.to}`,
  );
  expect(part).toHaveAttribute("data-direction", expected.direction);
  const header = only(part, `.${bubbleStyles.header}`);
  const names = Array.from(header.querySelectorAll(`.${bubbleStyles.name}`));
  expect(names.map((name) => name.textContent)).toEqual([
    expected.from,
    expected.to,
  ]);
  names.forEach((name) => expect(name).toBeVisible());
  const arrow = within(header as HTMLElement).getByLabelText("to");
  expect(follows(names[0], arrow)).toBe(true);
  expect(follows(arrow, names[1])).toBe(true);
  expectAvatar(
    names[0].parentElement?.querySelector(`.${avatarStyles.avatar}`) ?? null,
    expected.from,
    limits,
  );
  const label = only(header, `.${badgeStyles.badge}`);
  expect(label.textContent).toBe(expected.label);
  expect(label).toBeVisible();
  expectTone(label, expected.label, expected.tone, limits);
  const body = only(part, `.${bubbleStyles.body}`);
  expect(flat(body)).toBe(expected.body);
  expect(body).toBeVisible();
  expect(
    Array.from(body.querySelectorAll("code")).map((code) => code.textContent),
  ).toEqual(expected.code ?? []);
  const meta = only(part, `.${bubbleStyles.meta}`);
  expect(only(meta, `.${badgeStyles.badge}`).textContent).toBe(expected.status);
  expect(
    Array.from(meta.querySelectorAll("[title]")).map((item) => [
      item.getAttribute("title"),
      item.textContent,
    ]),
  ).toEqual([
    ["Via", expected.via],
    ["Time", expected.time],
  ]);
}

function expectNote(
  part: Element,
  expected: NoteExpectation,
  limits: readonly string[],
) {
  const [icon, text, via] = Array.from(part.children);
  expect(part.children).toHaveLength(3);
  expect(icon).toHaveClass(`lucide-${expected.icon}`);
  expect(icon).toHaveAttribute("aria-hidden", "true");
  expect(text.textContent).toBe(expected.text);
  expect(text).toBeVisible();
  expect(via.tagName).toBe("CODE");
  expect(via.textContent).toBe(expected.via);
  const chips = Array.from(text.querySelectorAll(`.${avatarStyles.avatar}`));
  let from = 0;
  expected.chips.forEach((alias, index) => {
    const at = expected.text.indexOf(alias, from);
    expect(at).toBeGreaterThanOrEqual(from);
    from = at + alias.length;
    if (artOf(chips[index] ?? null) !== seededArt(alias)) {
      expect(limits).toContain(`alias chip for ${alias}`);
    }
  });
}

function expectRowStatus(
  badge: Element,
  expected: NonNullable<RowExpectation["status"]>,
) {
  expect(badge).toBeVisible();
  expect(badgeTones.filter((tone) => badge.classList.contains(tone))).toEqual([
    toneClass[expected.tone],
  ]);
  const icons = Array.from(badge.querySelectorAll("svg"));
  expect(icons).toHaveLength(expected.check === true ? 1 : 0);
  if (expected.check === true) {
    expect(icons[0]).toHaveClass("lucide-check", iconToneClass[expected.tone]);
    expect(icons[0]).toHaveAttribute("aria-hidden", "true");
    expect(badge.firstChild).toBe(icons[0]);
  }
  expect(badge.textContent).toBe(expected.text);
}

function expectRowLeading(item: HTMLElement, expected: RowExpectation) {
  const slots = Array.from(item.querySelectorAll(`.${listRowStyles.leading}`));
  const avatars = Array.from(item.querySelectorAll(`.${avatarStyles.avatar}`));
  expect(item.querySelectorAll("svg.lucide")).toHaveLength(
    (expected.icon === undefined ? 0 : 1) +
      (expected.status?.check === true ? 1 : 0),
  );
  if (expected.icon === undefined && expected.avatar === undefined) {
    expect(slots).toHaveLength(0);
    expect(avatars).toHaveLength(0);
    return;
  }
  expect(slots).toHaveLength(1);
  expect(slots[0].children).toHaveLength(1);
  const visual = slots[0].children[0];
  if (expected.icon !== undefined) {
    expect(avatars).toHaveLength(0);
    expect(visual.tagName.toLowerCase()).toBe("svg");
    expect(visual).toHaveClass(
      "lucide",
      rowIconClass[expected.icon],
      iconToneClass.muted,
    );
    expect(visual).toHaveAttribute("aria-hidden", "true");
    expect(visual).not.toHaveAttribute("aria-label");
    return;
  }
  expect(avatars).toEqual([visual]);
  expect(visual).toHaveClass(avatarStyles.agent);
  expect(visual).toHaveAttribute("aria-hidden", "true");
  const expectedArt =
    expected.avatar === undefined ? null : seededArt(expected.avatar);
  expect(expectedArt).not.toBeNull();
  expect(artOf(visual)).toBe(expectedArt);
}

function expectRow(item: HTMLElement, expected: RowExpectation) {
  const title = only(item, `.${listRowStyles.title}`);
  expect(title.textContent).toBe(expected.name);
  expect(title).toBeVisible();
  expect(only(item, `.${listRowStyles.subtitle}`).textContent).toBe(
    expected.secondary,
  );
  const badges = Array.from(item.querySelectorAll(`.${badgeStyles.badge}`));
  expect(badges.map((badge) => badge.textContent)).toEqual(
    expected.status === undefined ? [] : [expected.status.text],
  );
  if (expected.status !== undefined) {
    expectRowStatus(badges[0], expected.status);
  }
  expectRowLeading(item, expected);
  expect(item.textContent).toBe(
    `${expected.name}${expected.secondary}${expected.status?.text ?? ""}`,
  );
}

function expectCard(part: Element, expected: CardExpectation) {
  const header = only(part, `.${dialogStyles.header}`);
  const heading = within(header as HTMLElement).getByText(expected.heading);
  expect(heading).toBeVisible();
  expect(heading.textContent).toBe(expected.heading);
  const list = within(part as HTMLElement).getByRole("list", {
    name: expected.heading,
  });
  expect(within(part as HTMLElement).getAllByRole("list")).toEqual([list]);
  expect(
    Array.from(part.querySelectorAll("code")).map((code) => code.textContent),
  ).toEqual([expected.via]);
  const items = within(list).getAllByRole("listitem");
  expect(items).toHaveLength(expected.rows.length);
  items.forEach((item, index) => expectRow(item, expected.rows[index]));
}

function expectGallery(container: HTMLElement, expected: CaseExpectation) {
  const limits = expected.unrendered ?? [];
  const parts = Array.from(
    container.querySelectorAll(`article, [role="note"], .${dialogStyles.card}`),
  );
  expect(parts.map(shapeOf)).toEqual(
    expected.dialogs.map((dialog) => dialog.shape),
  );
  parts.forEach((part, index) => {
    const dialog = expected.dialogs[index];
    if (dialog.shape === "bubble") expectBubble(part, dialog, limits);
    else if (dialog.shape === "note") expectNote(part, dialog, limits);
    else expectCard(part, dialog);
  });
}

function approvedControl(
  control: ControlExpectation,
): AgentDialogGalleryControl {
  return control.kind === "open"
    ? { kind: "open", label: `Open ${control.agent} ›`, agent: control.agent }
    : control;
}

function otherChat(container: HTMLElement): string | null {
  const bubble = only(container, "article");
  const names = Array.from(bubble.querySelectorAll(`.${bubbleStyles.name}`));
  const other =
    bubble.getAttribute("data-direction") === "outgoing" ? names[1] : names[0];
  return other.textContent;
}

function expectControls(
  container: HTMLElement,
  expected: CaseExpectation,
  missing: readonly AgentDialogGalleryControl[],
) {
  const approved = (expected.controls ?? []).map(approvedControl);
  const rendered = Array.from(container.querySelectorAll(CONTROLS)).map(
    (control) => control.textContent,
  );
  rendered.forEach((label) =>
    expect(approved.map((control) => control.label)).toContain(label),
  );
  expect(missing).toEqual(
    approved.filter((control) => !rendered.includes(control.label)),
  );
  for (const control of approved) {
    if (control.kind === "open") {
      expect(otherChat(container)).toBe(control.agent);
    }
  }
}

function expectCase(
  container: HTMLElement,
  entry: AgentDialogGalleryCase,
  expected: CaseExpectation,
) {
  expect(entry.unrendered).toEqual(expected.unrendered ?? []);
  expectGallery(container, expected);
  expectControls(container, expected, entry.missingControls);
}

function viaOf(part: Element): string | null {
  if (part.tagName === "ARTICLE") {
    return part.querySelector('[title="Via"]')?.textContent ?? null;
  }
  return part.querySelector("code")?.textContent ?? null;
}

describe("AgentDialog gallery inventory", () => {
  it("lists every approved case once, in gallery order, with its title and shape", () => {
    expect(
      agentDialogGalleryCases.map((entry) => [
        entry.id,
        entry.title,
        entry.shape,
      ]),
    ).toEqual(inventory);
    expect(gallery.map((entry) => [entry.id, entry.title])).toEqual(
      inventory.map(([id, title]) => [id, title]),
    );
    expect(new Set(agentDialogGalleryCases.map((entry) => entry.id)).size).toBe(
      inventory.length,
    );
  });

  it("builds every dialog of a case in the shape the case names", () => {
    for (const entry of agentDialogGalleryCases) {
      expect(entry.dialogs.length).toBeGreaterThan(0);
      expect(entry.dialogs.map((dialog) => dialog.variant)).toEqual(
        entry.dialogs.map(() => entry.shape),
      );
    }
  });

  it.each(gallery.map((expected) => [expected.id, expected] as const))(
    "files %s under its family and records what the renderer cannot show",
    (id, expected) => {
      const entry = galleryCase(id);
      expect(entry.family).toBe(expected.family);
      expect(entry.unrendered).toEqual(expected.unrendered ?? []);
    },
  );

  it("records the bubble layout facts the shared bubble does not show", () => {
    expect(agentDialogGalleryBubbleLimits).toEqual([
      "time in the header",
      "via as code in the footer",
      "status as plain footer text",
      "recipient name without an avatar",
    ]);
  });
});

describe("AgentDialog gallery rendering", () => {
  it.each(gallery.map((expected) => [expected.id, expected] as const))(
    "renders %s through the shared dialog",
    (id, expected) => {
      const entry = galleryCase(id);
      expectCase(renderDialogs(id, entry.dialogs), entry, expected);
    },
  );

  it("keeps agent messaging, task-board and chat-mail cases apart by their tool", () => {
    const vias = new Map<string, Set<string | null>>();
    for (const entry of agentDialogGalleryCases) {
      const container = renderDialogs(entry.id, entry.dialogs);
      const parts = container.querySelectorAll(
        `article, [role="note"], .${dialogStyles.card}`,
      );
      const family = vias.get(entry.family) ?? new Set<string | null>();
      parts.forEach((part) => family.add(viaOf(part)));
      vias.set(entry.family, family);
    }
    expect(vias.get("chat-mail")).toEqual(
      new Set(["chat mail", "chats.withdraw", "chats.branch"]),
    );
    expect(vias.get("task-board")).toEqual(
      new Set([
        "spawn_agent",
        "agent_ask_planner",
        "planner_reply",
        "agent_finish",
        "check_agents",
        "task_questions_list",
        "board_discover",
      ]),
    );
    expect(vias.get("agent")).toEqual(
      new Set([
        "subagent",
        "agent_message",
        "background result",
        "agent_result",
        "agent_lifecycle",
        "agent_approval",
        "wait",
        "agent_cancel",
        "inspect",
        "recover",
        "close",
        "agent_peer_grant · mail",
        "team_seat · claim",
        "team_role_grant",
        "agent_status",
        "agent_list",
        "agents_overview",
        "agent_mailbox",
      ]),
    );
  });

  it.each(["subagent", "background result"])(
    "records the Open otter-41 control of %s as missing until navigation is wired",
    (id) => {
      const entry = galleryCase(id);
      const container = renderDialogs(id, entry.dialogs);
      expect(otherChat(container)).toBe("otter-41");
      expect(entry.missingControls).toEqual([
        { kind: "open", label: "Open otter-41 ›", agent: "otter-41" },
      ]);
      expect(
        within(container).queryByRole("button", { name: /^Open / }),
      ).toBeNull();
    },
  );

  it("shows the approval decision as a reply and draws no actions without an action adapter", () => {
    const entry = galleryCase("agent_approval");
    const container = renderDialogs("agent_approval", entry.dialogs);
    const [request, decision] = within(container).getAllByRole("article");
    expect(request).toHaveAttribute("data-direction", "incoming");
    expect(request).toHaveAttribute(
      "aria-label",
      "Approval from moss-16 to quill-90",
    );
    expect(decision).toHaveAttribute("data-direction", "outgoing");
    expect(decision).toHaveAttribute(
      "aria-label",
      "Approved from quill-90 to moss-16",
    );
    expect(follows(request, decision)).toBe(true);
    expect(entry.missingControls).toEqual([
      { kind: "action", label: "Approve once", primary: true },
      { kind: "action", label: "Reject", primary: false },
    ]);
    expect(within(request).queryByRole("button")).toBeNull();
    expect(within(decision).queryByRole("button")).toBeNull();
  });
});

describe("AgentDialog gallery passive data", () => {
  const markup =
    '<button>Approve once</button> <a href="https://example.com">Open otter-41 ›</a> [Open otter-41 ›](https://example.com/chat) <iframe src="https://example.com"></iframe> <input value="x"> <form><select></select></form>';

  const party = { id: "chat-markup", name: markup, kind: "agent" as const };

  const passive: [string, AgentDialogProps][] = [
    [
      "bubble",
      {
        variant: "bubble",
        ariaLabel: markup,
        direction: "incoming",
        sender: party,
        recipient: party,
        label: markup,
        body: markup,
        status: markup,
        meta: [{ label: "Via", value: markup }],
      },
    ],
    ["note", { variant: "note", icon: X, text: markup, via: markup }],
    [
      "card",
      {
        variant: "card",
        heading: markup,
        via: markup,
        rows: [
          {
            id: "row",
            name: markup,
            secondary: markup,
            status: markup,
            avatar: true,
          },
        ],
      },
    ],
  ];

  it.each(passive)(
    "cannot fabricate controls from markup in %s data",
    (variant, dialog) => {
      const container = renderDialogs(variant, [dialog]);
      expect(container.querySelector(CONTROLS)).toBeNull();
      expect(container.textContent).toContain("Approve once");
      expect(container.textContent).toContain("Open otter-41 ›");
    },
  );
});

describe("AgentDialog gallery checks", () => {
  function bubbleOf(id: string, index = 0) {
    const dialog = galleryCase(id).dialogs[index];
    if (dialog.variant !== "bubble") throw new Error(`${id} is not a bubble`);
    return dialog;
  }

  function noteOf(id: string, index = 0) {
    const dialog = galleryCase(id).dialogs[index];
    if (dialog.variant !== "note") throw new Error(`${id} is not a note`);
    return dialog;
  }

  function cardOf(id: string) {
    const dialog = galleryCase(id).dialogs[0];
    if (dialog.variant !== "card") throw new Error(`${id} is not a card`);
    return dialog;
  }

  function checks(
    id: string,
    dialogs: readonly AgentDialogProps[],
    entry: Partial<AgentDialogGalleryCase> = {},
    expected: Partial<CaseExpectation> = {},
  ) {
    const container = renderDialogs(id, dialogs);
    return () =>
      expectCase(
        container,
        { ...galleryCase(id), ...entry },
        { ...expectationFor(id), ...expected },
      );
  }

  it("rejects a bubble whose direction is reversed", () => {
    const dialog = bubbleOf("subagent");
    expect(
      checks("subagent", [{ ...dialog, direction: "incoming" }]),
    ).toThrow();
  });

  it("rejects a bubble whose sender and recipient are swapped", () => {
    const dialog = bubbleOf("agent_message · to parent");
    expect(
      checks("agent_message · to parent", [
        {
          ...dialog,
          sender: dialog.recipient ?? dialog.sender,
          recipient: dialog.sender,
        },
      ]),
    ).toThrow();
  });

  it("rejects a pending question shown as delivered", () => {
    const dialog = bubbleOf("agent_message · expects_reply");
    expect(
      checks("agent_message · expects_reply", [
        { ...dialog, status: "delivered" },
      ]),
    ).toThrow();
  });

  it("rejects list rows merged into one", () => {
    const dialog = cardOf("agent_list");
    const [first, second] = dialog.rows;
    expect(
      checks("agent_list", [
        {
          ...dialog,
          rows: [
            {
              ...first,
              name: `${first.name ?? ""}, ${second.name ?? ""}`,
              secondary: `${first.secondary ?? ""}; ${second.secondary ?? ""}`,
            },
          ],
        },
      ]),
    ).toThrow();
  });

  it("rejects an expired mailbox row shown as delivered", () => {
    const dialog = cardOf("agent_mailbox");
    expect(
      checks("agent_mailbox", [
        {
          ...dialog,
          rows: dialog.rows.map((row) =>
            row.id === "mail-3"
              ? { ...row, secondary: "Message · delivered" }
              : row,
          ),
        },
      ]),
    ).toThrow();
  });

  it("rejects card rows whose statuses are dropped", () => {
    const dialog = cardOf("check_agents");
    expect(
      checks("check_agents", [
        {
          ...dialog,
          rows: dialog.rows.map((row) => ({ ...row, status: null })),
        },
      ]),
    ).toThrow();
  });

  it.each<[string, number, Partial<AgentDialogCardRow>]>([
    ["Done in the warning tone", 0, { statusTone: "warning" }],
    ["Done in the default muted tone", 0, { statusTone: null }],
    ["Done without its check", 0, { statusCheck: false }],
    ["Running in the muted tone", 1, { statusTone: "muted" }],
    ["Running with a check", 1, { statusCheck: true }],
    ["Needs approval in the default muted tone", 2, { statusTone: undefined }],
    ["Needs approval in the success tone", 2, { statusTone: "success" }],
  ])("rejects a check_agents row showing %s", (_case, index, change) => {
    const dialog = cardOf("check_agents");
    expect(
      checks("check_agents", [
        {
          ...dialog,
          rows: dialog.rows.map((row, at) =>
            at === index ? { ...row, ...change } : row,
          ),
        },
      ]),
    ).toThrow();
  });

  it.each([
    ["agent_status", 0, badgeStyles.warning],
    ["agent_list", 1, badgeStyles.muted],
    ["agents_overview", 0, badgeStyles.warning],
    ["agents_overview", 1, badgeStyles.muted],
  ])("rejects an accent badge substituted on %s row %i", (id, index, tone) => {
    const container = renderDialogs(id, galleryCase(id).dialogs);
    const badge = within(container)
      .getAllByRole("listitem")
      [index].querySelector(`.${badgeStyles.badge}`);
    expect(badge).toHaveClass(tone);
    badge?.classList.replace(tone, badgeStyles.accent);
    expect(() =>
      expectCase(container, galleryCase(id), expectationFor(id)),
    ).toThrow();
  });

  it("rejects an accent tone added beside the approved row tone", () => {
    const container = renderDialogs(
      "agent_status",
      galleryCase("agent_status").dialogs,
    );
    const badge = within(container)
      .getByRole("listitem")
      .querySelector(`.${badgeStyles.badge}`);
    expect(badge).toHaveClass(badgeStyles.warning);
    badge?.classList.add(badgeStyles.accent);
    expect(() =>
      expectCase(
        container,
        galleryCase("agent_status"),
        expectationFor("agent_status"),
      ),
    ).toThrow();
  });

  it("rejects a wrong row tone even when the mismatch is recorded", () => {
    const dialog = cardOf("agent_status");
    const limits = ["warn tone on the Running badge"];
    expect(
      checks(
        "agent_status",
        [
          {
            ...dialog,
            rows: dialog.rows.map((row) => ({ ...row, statusTone: "muted" })),
          },
        ],
        { unrendered: limits },
        { unrendered: limits },
      ),
    ).toThrow();
  });

  it("rejects a Done check that is not decorative or not in the Done tone", () => {
    for (const change of [
      (icon: Element) => icon.removeAttribute("aria-hidden"),
      (icon: Element) =>
        icon.classList.replace(
          iconStyles["tone-success"],
          iconStyles["tone-muted"],
        ),
    ]) {
      const container = renderDialogs(
        "agent_list",
        galleryCase("agent_list").dialogs,
      );
      const icon = container.querySelector("svg.lucide-check");
      expect(icon).not.toBeNull();
      if (icon !== null) change(icon);
      expect(() =>
        expectCase(
          container,
          galleryCase("agent_list"),
          expectationFor("agent_list"),
        ),
      ).toThrow();
    }
  });

  it("rejects a card whose visible heading is hidden while the list keeps its name", () => {
    const container = renderDialogs(
      "agent_status",
      galleryCase("agent_status").dialogs,
    );
    const heading = within(container).getByText("Status");
    heading.hidden = true;
    expect(
      within(container).getByRole("list", { name: "Status" }),
    ).toBeTruthy();
    expect(() =>
      expectCase(
        container,
        galleryCase("agent_status"),
        expectationFor("agent_status"),
      ),
    ).toThrow();
  });

  it("rejects a card without a visible heading even when the list is named", () => {
    const container = renderDialogs(
      "agent_status",
      galleryCase("agent_status").dialogs,
    );
    const list = within(container).getByRole("list", { name: "Status" });
    within(container).getByText("Status").remove();
    list.removeAttribute("aria-labelledby");
    list.setAttribute("aria-label", "Status");
    expect(within(container).getByRole("list", { name: "Status" })).toBe(list);
    expect(() =>
      expectCase(
        container,
        galleryCase("agent_status"),
        expectationFor("agent_status"),
      ),
    ).toThrow();
  });

  it("rejects a visible heading whose list has no accessible name", () => {
    const container = renderDialogs(
      "agent_status",
      galleryCase("agent_status").dialogs,
    );
    within(container).getByRole("list").removeAttribute("aria-labelledby");
    expect(within(container).getByText("Status")).toBeVisible();
    expect(() =>
      expectCase(
        container,
        galleryCase("agent_status"),
        expectationFor("agent_status"),
      ),
    ).toThrow();
  });

  it.each(["subagent", "background result"])(
    "rejects an Open control of %s that targets the wrong chat",
    (id) => {
      expect(
        checks(id, galleryCase(id).dialogs, {
          missingControls: [
            { kind: "open", label: "Open fern-27 ›", agent: "fern-27" },
          ],
        }),
      ).toThrow();
      expect(
        checks(
          id,
          galleryCase(id).dialogs,
          {
            missingControls: [
              { kind: "open", label: "Open fern-27 ›", agent: "fern-27" },
            ],
          },
          { controls: [{ kind: "open", agent: "fern-27" }] },
        ),
      ).toThrow();
    },
  );

  it("rejects an Open control that is neither drawn nor recorded", () => {
    expect(
      checks("background result", galleryCase("background result").dialogs, {
        missingControls: [],
      }),
    ).toThrow();
  });

  it("rejects approval actions that are neither drawn nor recorded", () => {
    expect(
      checks("agent_approval", galleryCase("agent_approval").dialogs, {
        missingControls: [],
      }),
    ).toThrow();
  });

  it("rejects a control the approved presentation does not have", () => {
    const container = renderDialogs(
      "subagent",
      galleryCase("subagent").dialogs,
    );
    const button = document.createElement("button");
    button.textContent = "Open fern-27 ›";
    container.appendChild(button);
    expect(() =>
      expectCase(
        container,
        galleryCase("subagent"),
        expectationFor("subagent"),
      ),
    ).toThrow();
  });

  it("rejects the wait note when it misstates the waiting text", () => {
    const dialog = noteOf("wait");
    expect(
      checks("wait", [{ ...dialog, text: "Waiting on otter-41 · 0:42" }]),
    ).toThrow();
  });

  it("rejects a result that is not the reference sample", () => {
    const dialog = bubbleOf("background result");
    expect(
      checks("background result", [
        {
          ...dialog,
          body: "Added 5 tests in `rate_limit.rs`. All pass.",
        },
      ]),
    ).toThrow();
  });

  it("rejects a label tone mismatch that is not recorded", () => {
    const id = "agent_message · expects_reply";
    expect(
      checks(
        id,
        galleryCase(id).dialogs,
        { unrendered: [] },
        { unrendered: [] },
      ),
    ).toThrow();
  });

  it("rejects missing alias chips that are not recorded", () => {
    expect(
      checks(
        "agent_cancel",
        galleryCase("agent_cancel").dialogs,
        { unrendered: ["alias chip for quill-90"] },
        { unrendered: ["alias chip for quill-90"] },
      ),
    ).toThrow();
  });

  it.each<[string, Partial<AgentDialogCardRow>]>([
    ["its composite title", { avatar: true }],
    ["its card id", { avatar: { seed: "T-3" } }],
    ["another row's alias", { avatar: { seed: "vale-38" } }],
    ["no avatar", { avatar: false }],
    ["an icon in place of its avatar", { avatar: false, icon: Users }],
  ])("rejects the first check_agents avatar seeded by %s", (_case, change) => {
    const dialog = cardOf("check_agents");
    const changed = [
      {
        ...dialog,
        rows: dialog.rows.map((row, at) =>
          at === 0 ? { ...row, ...change } : row,
        ),
      },
    ];
    const limits = ["avatar seeded by lark-55"];
    expect(checks("check_agents", changed)).toThrow();
    expect(
      checks(
        "check_agents",
        changed,
        { unrendered: limits },
        { unrendered: limits },
      ),
    ).toThrow();
  });

  it.each([
    ["agent_mailbox", "send"],
    ["task_questions_list", "msg"],
    ["board_discover", "grid"],
  ])("rejects %s rows without their %s icon, recorded or not", (id, icon) => {
    const dialog = cardOf(id);
    const plain = [
      { ...dialog, rows: dialog.rows.map((row) => ({ ...row, icon: null })) },
    ];
    const limits = [`${icon} icon on each row`];
    expect(checks(id, plain)).toThrow();
    expect(
      checks(id, plain, { unrendered: limits }, { unrendered: limits }),
    ).toThrow();
  });

  it.each([
    ["agent_mailbox", MessageSquare],
    ["task_questions_list", LayoutGrid],
    ["board_discover", Send],
  ])("rejects %s rows drawing the wrong icon", (id, icon) => {
    const dialog = cardOf(id);
    expect(
      checks(id, [
        { ...dialog, rows: dialog.rows.map((row) => ({ ...row, icon })) },
      ]),
    ).toThrow();
  });

  it("rejects row icons moved out of the leading slot", () => {
    const container = renderDialogs(
      "agent_mailbox",
      galleryCase("agent_mailbox").dialogs,
    );
    for (const item of within(container).getAllByRole("listitem")) {
      const slot = only(item, `.${listRowStyles.leading}`);
      const icon = only(slot, "svg.lucide-send");
      only(item, `.${listRowStyles.title}`).append(icon);
      slot.remove();
      expect(item.querySelector("svg.lucide-send")).not.toBeNull();
    }
    expect(() =>
      expectCase(
        container,
        galleryCase("agent_mailbox"),
        expectationFor("agent_mailbox"),
      ),
    ).toThrow();
  });

  it("rejects a status check standing in for a missing row icon", () => {
    const dialog = cardOf("board_discover");
    const [expected] = expectationFor("board_discover").dialogs;
    if (expected.shape !== "card") throw new Error("board_discover is a card");
    const withDone = {
      dialogs: [
        {
          ...expected,
          rows: expected.rows.map((row) => ({
            ...row,
            status: {
              text: "Done",
              tone: "success" as const,
              check: true as const,
            },
          })),
        },
      ],
    };
    const done = (icon: typeof LayoutGrid | null) => [
      {
        ...dialog,
        rows: dialog.rows.map((row) => ({
          ...row,
          status: "Done",
          statusTone: "success" as const,
          statusCheck: true,
          icon,
        })),
      },
    ];
    expect(
      checks("board_discover", done(LayoutGrid), {}, withDone),
    ).not.toThrow();
    expect(checks("board_discover", done(null), {}, withDone)).toThrow();
  });

  it("rejects a row icon that is not decorative or not muted", () => {
    const changes = [
      (icon: Element) => icon.removeAttribute("aria-hidden"),
      (icon: Element) => icon.setAttribute("aria-label", "Sent"),
      (icon: Element) =>
        icon.classList.replace(
          iconStyles["tone-muted"],
          iconStyles["tone-accent"],
        ),
    ];
    for (const change of changes) {
      const container = renderDialogs(
        "agent_mailbox",
        galleryCase("agent_mailbox").dialogs,
      );
      const icon = container.querySelector(`.${listRowStyles.leading} svg`);
      expect(icon).not.toBeNull();
      if (icon !== null) change(icon);
      expect(() =>
        expectCase(
          container,
          galleryCase("agent_mailbox"),
          expectationFor("agent_mailbox"),
        ),
      ).toThrow();
    }
  });

  it("rejects a row that draws an icon beside its avatar", () => {
    const container = renderDialogs(
      "agent_status",
      galleryCase("agent_status").dialogs,
    );
    const icons = renderDialogs(
      "agent_mailbox",
      galleryCase("agent_mailbox").dialogs,
    );
    const icon = icons.querySelector(`.${listRowStyles.leading} svg`);
    expect(icon).not.toBeNull();
    if (icon !== null) {
      only(container, `.${listRowStyles.leading}`).append(icon);
    }
    expect(() =>
      expectCase(
        container,
        galleryCase("agent_status"),
        expectationFor("agent_status"),
      ),
    ).toThrow();
  });
});
