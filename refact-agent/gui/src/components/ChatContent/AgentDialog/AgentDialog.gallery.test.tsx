import { describe, expect, it } from "vitest";
import { render, within } from "../../../utils/test-utils";
import avatarStyles from "../../ui/Avatar/Avatar.module.css";
import badgeStyles from "../../ui/Badge/Badge.module.css";
import listRowStyles from "../../ui/ListRow/ListRow.module.css";
import { AgentDialog, type AgentDialogProps } from "./AgentDialog";
import dialogStyles from "./AgentDialog.module.css";
import bubbleStyles from "./AgentDialogBubble.module.css";
import {
  agentDialogGalleryCases,
  type AgentDialogGalleryCase,
} from "./agentDialogGallery.fixtures";

type BubbleFacts = {
  from: string;
  to: string;
  label: string;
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
  via: string;
};

type RowExpectation = {
  name: string;
  secondary: string;
  status?: string;
  avatar?: true;
};

type CardExpectation = {
  shape: "card";
  heading: string;
  via: string;
  rows: RowExpectation[];
};

type DialogExpectation = BubbleExpectation | NoteExpectation | CardExpectation;

type CaseExpectation = {
  id: string;
  title: string;
  family: "agent" | "task-board" | "chat-mail";
  dialogs: DialogExpectation[];
  unrendered?: string[];
};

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

const note = (icon: string, text: string, via: string): NoteExpectation => ({
  shape: "note",
  icon,
  text,
  via,
});

const card = (
  heading: string,
  via: string,
  rows: RowExpectation[],
): CardExpectation => ({ shape: "card", heading, via, rows });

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
        body: "Write unit tests for RateLimiter. Expected result: a short summary with the test names.",
        code: ["RateLimiter"],
        status: "running",
        via: "subagent",
        time: "10:47",
      }),
    ],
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
        body: "Also cover the 429 response body.",
        status: "delivered · append",
        via: "agent_message",
        time: "10:48",
      }),
    ],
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
        body: "Tests compile; running them now.",
        status: "delivered",
        via: "agent_message",
        time: "10:48",
      }),
    ],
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
        body: "Should unauthenticated health checks count toward the limit?",
        status: "waiting for an answer",
        via: "agent_message",
        time: "10:49",
      }),
    ],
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
        body: "No. Exempt /health and limit everything else.",
        code: ["/health"],
        status: "answers q-1",
        via: "agent_message",
        time: "10:49",
      }),
    ],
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
        body: "Added 5 tests in rate_limit.rs: allows_burst, rejects_when_empty, refills_over_time, returns_429_body and exempts_health. All pass.",
        code: [
          "rate_limit.rs",
          "allows_burst",
          "rejects_when_empty",
          "refills_over_time",
          "returns_429_body",
          "exempts_health",
        ],
        status: "completed",
        via: "background result",
        time: "10:52",
      }),
    ],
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
        body: "Bisected to 9e7006e: the daemon test races the port release.",
        status: "fetched on request",
        via: "agent_result",
        time: "yesterday",
      }),
    ],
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
        body: "Approved once: cargo clean.",
        code: ["cargo clean"],
        status: "approve",
        via: "agent_approval",
        time: "11:02",
      }),
    ],
    unrendered: ["Approve once action (primary)", "Reject action"],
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
        body: "The 429 toast reads Retry-After; please keep it.",
        code: ["Retry-After"],
        status: "informational",
        via: "agent_message",
        time: "10:50",
      }),
    ],
  },
  {
    id: "wait",
    title: "Waiting on a child",
    family: "agent",
    dialogs: [note("hourglass", "Waiting on otter-41 · 0:42", "wait")],
  },
  {
    id: "agent_cancel",
    title: "Cancel a child",
    family: "agent",
    dialogs: [
      note(
        "x",
        "quill-90 cancelled moss-16: superseded by the fix in ash-71",
        "agent_cancel",
      ),
    ],
  },
  {
    id: "agent_lifecycle · inspect / recover / close",
    title: "Lifecycle changes",
    family: "agent",
    dialogs: [
      note("eye", "fern-27 inspected otter-41 (revision 12)", "inspect"),
      note(
        "refresh-cw",
        "quill-90 recovered moss-16 on its saved history",
        "recover",
      ),
      note("lock", "quill-90 closed moss-16", "close"),
    ],
  },
  {
    id: "agent_peer_grant",
    title: "Let another chat send mail",
    family: "agent",
    dialogs: [
      note(
        "shield",
        "iris-22 let heron-14 mail otter-41 for 1 h",
        "agent_peer_grant · mail",
      ),
    ],
  },
  {
    id: "team_seat",
    title: "Take a seat in a team",
    family: "agent",
    dialogs: [
      note(
        "users",
        "otter-41 took the tester seat in team ratelimit",
        "team_seat · claim",
      ),
    ],
    unrendered: ["bold seat and team names"],
  },
  {
    id: "team_role_grant",
    title: "Role-based access",
    family: "agent",
    dialogs: [
      note(
        "shield",
        "fern-27 let the tester seat (otter-41) mail heron-14",
        "team_role_grant",
      ),
    ],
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
          status: "Running",
          avatar: true,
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
          status: "Done",
          avatar: true,
        },
        {
          name: "lark-55",
          secondary: "Draft the docs page",
          status: "Cancelled",
          avatar: true,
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
          status: "Question",
          avatar: true,
        },
        {
          name: "heron-14",
          secondary: "Peer of iris-22 · may mail otter-41 for 1 h",
          status: "Peer",
          avatar: true,
        },
      ]),
    ],
    unrendered: ["warn tone on the Question badge"],
  },
  {
    id: "agent_mailbox",
    title: "What this chat sent",
    family: "agent",
    dialogs: [
      card("Mailbox of fern-27", "agent_mailbox", [
        { name: "→ otter-41", secondary: "Answer to q-1 · delivered" },
        { name: "→ otter-41", secondary: "Message · delivered" },
        {
          name: "→ moss-16",
          secondary: "Message · expired, no boundary within 10 min",
        },
      ]),
    ],
    unrendered: ["send icon on each row"],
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
        body: "Should invite links expire by default?",
        status: "urgency: block",
        via: "agent_ask_planner",
        time: "09:41",
      }),
    ],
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
        body: "Yes, after 7 days.",
        status: "delivered",
        via: "planner_reply",
        time: "09:42",
      }),
    ],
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
        body: "T-3 done: Users page with roles, invite links and chat access.",
        status: "completed · T-3",
        via: "agent_finish",
        time: "10:15",
      }),
    ],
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
          status: "Done",
          avatar: true,
        },
        {
          name: "T-4 · vale-38",
          secondary: "Share button in chats",
          status: "Running",
          avatar: true,
        },
        {
          name: "T-5 · rush-71",
          secondary: "Password storage",
          status: "Needs approval",
          avatar: true,
        },
      ]),
    ],
    unrendered: [
      "warn tone on the Needs approval badge",
      "avatars seeded by lark-55, vale-38 and rush-71 instead of the row labels",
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
        },
        { name: "T-5", secondary: "Use argon2 for password hashes? · open" },
      ]),
    ],
    unrendered: ["msg icon on each row"],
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
        },
      ]),
    ],
    unrendered: ["grid icon on the row"],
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
        body: "Heads-up: the 429 toast reads Retry-After.",
        code: ["Retry-After"],
        status: "note",
        via: "chat mail",
        time: "10:50",
      }),
    ],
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
        body: "Added X-RateLimit-Remaining.",
        code: ["X-RateLimit-Remaining"],
        status: "done · r-12",
        via: "chat mail",
        time: "11:20",
      }),
    ],
  },
  {
    id: "chats.withdraw",
    title: "Withdraw a request",
    family: "chat-mail",
    dialogs: [note("x", "iris-22 withdrew request r-12", "chats.withdraw")],
  },
  {
    id: "chats.branch",
    title: "Branch a chat",
    family: "chat-mail",
    dialogs: [
      note(
        "git-branch",
        "fern-27 branched sage-60 to try a sliding window",
        "chats.branch",
      ),
    ],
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

function expectBubble(part: Element, expected: BubbleExpectation) {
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
  const arrow = within(header as HTMLElement).getByLabelText("to");
  expect(follows(names[0], arrow)).toBe(true);
  expect(follows(arrow, names[1])).toBe(true);
  expect(only(header, `.${badgeStyles.badge}`).textContent).toBe(
    expected.label,
  );
  const body = only(part, `.${bubbleStyles.body}`);
  expect(flat(body)).toBe(expected.body);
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

function expectNote(part: Element, expected: NoteExpectation) {
  const [icon, text, via] = Array.from(part.children);
  expect(part.children).toHaveLength(3);
  expect(icon).toHaveClass(`lucide-${expected.icon}`);
  expect(icon).toHaveAttribute("aria-hidden", "true");
  expect(text.textContent).toBe(expected.text);
  expect(via.tagName).toBe("CODE");
  expect(via.textContent).toBe(expected.via);
}

function expectRow(item: HTMLElement, expected: RowExpectation) {
  expect(only(item, `.${listRowStyles.title}`).textContent).toBe(expected.name);
  expect(only(item, `.${listRowStyles.subtitle}`).textContent).toBe(
    expected.secondary,
  );
  const badges = Array.from(item.querySelectorAll(`.${badgeStyles.badge}`));
  expect(badges.map((badge) => badge.textContent)).toEqual(
    expected.status === undefined ? [] : [expected.status],
  );
  expect(item.querySelectorAll(`.${avatarStyles.avatar}`)).toHaveLength(
    expected.avatar === true ? 1 : 0,
  );
  expect(item.textContent).toBe(
    `${expected.name}${expected.secondary}${expected.status ?? ""}`,
  );
}

function expectCard(part: Element, expected: CardExpectation) {
  const list = within(part as HTMLElement).getByRole("list", {
    name: expected.heading,
  });
  expect(
    Array.from(part.querySelectorAll("code")).map((code) => code.textContent),
  ).toEqual([expected.via]);
  const items = within(list).getAllByRole("listitem");
  expect(items).toHaveLength(expected.rows.length);
  items.forEach((item, index) => expectRow(item, expected.rows[index]));
}

function expectGallery(container: HTMLElement, expected: CaseExpectation) {
  const parts = Array.from(
    container.querySelectorAll(`article, [role="note"], .${dialogStyles.card}`),
  );
  expect(parts.map(shapeOf)).toEqual(
    expected.dialogs.map((dialog) => dialog.shape),
  );
  parts.forEach((part, index) => {
    const dialog = expected.dialogs[index];
    if (dialog.shape === "bubble") expectBubble(part, dialog);
    else if (dialog.shape === "note") expectNote(part, dialog);
    else expectCard(part, dialog);
  });
  expect(container.querySelector("a, button, input, iframe")).toBeNull();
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
});

describe("AgentDialog gallery rendering", () => {
  it.each(gallery.map((expected) => [expected.id, expected] as const))(
    "renders %s through the shared dialog",
    (id, expected) => {
      const entry = galleryCase(id);
      expectGallery(renderDialogs(id, entry.dialogs), expected);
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

  it("shows the approval decision as a reply and draws no approval actions", () => {
    const container = renderDialogs(
      "agent_approval",
      galleryCase("agent_approval").dialogs,
    );
    const [request, decision] = within(container).getAllByRole("article");
    expect(request).toHaveAttribute("data-direction", "incoming");
    expect(decision).toHaveAttribute("data-direction", "outgoing");
    expect(follows(request, decision)).toBe(true);
    expect(within(container).queryByRole("button")).toBeNull();
    expect(within(container).queryByText("Approve once")).toBeNull();
    expect(within(container).queryByText("Reject")).toBeNull();
  });
});

describe("AgentDialog gallery checks", () => {
  function bubbleOf(id: string, index = 0) {
    const dialog = galleryCase(id).dialogs[index];
    if (dialog.variant !== "bubble") throw new Error(`${id} is not a bubble`);
    return dialog;
  }

  function cardOf(id: string) {
    const dialog = galleryCase(id).dialogs[0];
    if (dialog.variant !== "card") throw new Error(`${id} is not a card`);
    return dialog;
  }

  it("rejects a bubble whose direction is reversed", () => {
    const dialog = bubbleOf("subagent");
    const container = renderDialogs("subagent", [
      { ...dialog, direction: "incoming" },
    ]);
    expect(() =>
      expectGallery(container, expectationFor("subagent")),
    ).toThrow();
  });

  it("rejects a bubble whose sender and recipient are swapped", () => {
    const dialog = bubbleOf("agent_message · to parent");
    const container = renderDialogs("agent_message · to parent", [
      {
        ...dialog,
        sender: dialog.recipient ?? dialog.sender,
        recipient: dialog.sender,
      },
    ]);
    expect(() =>
      expectGallery(container, expectationFor("agent_message · to parent")),
    ).toThrow();
  });

  it("rejects a pending question shown as delivered", () => {
    const dialog = bubbleOf("agent_message · expects_reply");
    const container = renderDialogs("agent_message · expects_reply", [
      { ...dialog, status: "delivered" },
    ]);
    expect(() =>
      expectGallery(container, expectationFor("agent_message · expects_reply")),
    ).toThrow();
  });

  it("rejects list rows merged into one", () => {
    const dialog = cardOf("agent_list");
    const [first, second] = dialog.rows;
    const container = renderDialogs("agent_list", [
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
    ]);
    expect(() =>
      expectGallery(container, expectationFor("agent_list")),
    ).toThrow();
  });

  it("rejects an expired mailbox row shown as delivered", () => {
    const dialog = cardOf("agent_mailbox");
    const container = renderDialogs("agent_mailbox", [
      {
        ...dialog,
        rows: dialog.rows.map((row) =>
          row.id === "mail-3"
            ? { ...row, secondary: "Message · delivered" }
            : row,
        ),
      },
    ]);
    expect(() =>
      expectGallery(container, expectationFor("agent_mailbox")),
    ).toThrow();
  });

  it("rejects card rows whose statuses are dropped", () => {
    const container = renderDialogs("agent_list", [
      {
        ...cardOf("agent_list"),
        rows: cardOf("agent_list").rows.map((row) => ({
          ...row,
          status: null,
        })),
      },
    ]);
    expect(() =>
      expectGallery(container, expectationFor("agent_list")),
    ).toThrow();
  });
});
