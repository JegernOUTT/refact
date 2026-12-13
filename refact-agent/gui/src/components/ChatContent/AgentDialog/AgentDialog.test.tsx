import type { ReactElement } from "react";
import { describe, expect, it } from "vitest";
import { LayoutGrid, MessageSquare, Send, Users } from "lucide-react";
import { render, screen, within } from "../../../utils/test-utils";
import { Avatar } from "../../ui";
import avatarStyles from "../../ui/Avatar/Avatar.module.css";
import badgeStyles from "../../ui/Badge/Badge.module.css";
import iconStyles from "../../ui/Icon/Icon.module.css";
import listRowStyles from "../../ui/ListRow/ListRow.module.css";
import {
  AgentDialog,
  type AgentDialogCardProps,
  type AgentDialogCardRow,
  type AgentDialogNoteProps,
} from "./AgentDialog";
import {
  AgentDialogBubble,
  type AgentDialogBubbleProps,
} from "./AgentDialogBubble";

const bubble: AgentDialogBubbleProps = {
  ariaLabel: "Request from fern-27 to otter-41",
  direction: "incoming",
  sender: { id: "chat-1", name: "fern-27", kind: "agent" },
  recipient: { id: "chat-2", name: "otter-41", kind: "person" },
  label: "Request",
  body: "please **review** the plan",
  status: "replied",
  meta: [{ label: "Request", value: "req-1" }],
};

const agents: AgentDialogCardRow[] = [
  {
    id: "chat-1",
    name: "fern-27",
    secondary: "Reviewing the plan",
    status: "running",
    avatar: true,
  },
  {
    id: "chat-2",
    name: "otter-41",
    secondary: "Waiting on tests",
    status: "needs_input",
    avatar: true,
  },
];

const noteText = "Asked otter-41 to review the plan";

function renderNote(
  props: Partial<Omit<AgentDialogNoteProps, "variant">> = {},
): HTMLElement {
  render(
    <AgentDialog
      variant="note"
      icon={Send}
      text={noteText}
      via="agent_message"
      {...props}
    />,
  );
  return screen.getByRole("note");
}

function renderCard(
  props: Partial<Omit<AgentDialogCardProps, "variant">> = {},
): HTMLElement {
  render(
    <AgentDialog
      variant="card"
      heading="Agents"
      via="agent_list"
      rows={agents}
      {...props}
    />,
  );
  return screen.getByRole("list", { name: props.heading ?? "Agents" });
}

function cardOf(list: HTMLElement): HTMLElement {
  const card = list.parentElement;
  if (card === null) throw new Error("expected a card around the list");
  return card;
}

function markupOf(ui: ReactElement): string {
  const { container, unmount } = render(ui);
  const markup = container.innerHTML;
  unmount();
  return markup;
}

function agentArt(name: string): string {
  const { container, unmount } = render(
    <Avatar name={name} kind="agent" decorative />,
  );
  const art = container.querySelector(`.${avatarStyles.avatar} svg`);
  if (art === null) throw new Error("expected avatar art");
  const markup = art.outerHTML;
  unmount();
  return markup;
}

function avatarsIn(element: HTMLElement): HTMLElement[] {
  return Array.from(
    element.querySelectorAll<HTMLElement>(`.${avatarStyles.avatar}`),
  );
}

function artIn(element: HTMLElement): string[] {
  return avatarsIn(element).map((avatar) => {
    const art = avatar.querySelector("svg");
    if (art === null) throw new Error("expected avatar art");
    return art.outerHTML;
  });
}

function tonesOf(badge: Element): string[] {
  return [
    badgeStyles.default,
    badgeStyles.accent,
    badgeStyles.success,
    badgeStyles.warning,
    badgeStyles.danger,
    badgeStyles.muted,
  ].filter((tone) => badge.classList.contains(tone));
}

function statusBadgesIn(list: HTMLElement): HTMLElement[] {
  return within(list)
    .getAllByRole("listitem")
    .map((item) => {
      const badges = item.querySelectorAll<HTMLElement>(
        `.${badgeStyles.badge}`,
      );
      expect(badges).toHaveLength(1);
      return badges[0];
    });
}

function follows(first: Node, second: Node): boolean {
  return Boolean(
    first.compareDocumentPosition(second) & Node.DOCUMENT_POSITION_FOLLOWING,
  );
}

describe("AgentDialog bubble", () => {
  it.each<[string, AgentDialogBubbleProps]>([
    ["an incoming bubble", bubble],
    [
      "a bubble without a recipient",
      { ...bubble, ariaLabel: "Request from fern-27", recipient: undefined },
    ],
    [
      "an outgoing bubble with blank names",
      {
        ...bubble,
        ariaLabel: "Note from chat-1 to chat-2",
        direction: "outgoing",
        sender: { id: "chat-1", name: "  ", kind: "person" },
        recipient: { id: "chat-2", name: null, kind: "agent" },
        label: "Note",
        status: null,
        meta: [],
      },
    ],
  ])("renders %s exactly as AgentDialogBubble does", (_case, props) => {
    const markup = markupOf(<AgentDialog variant="bubble" {...props} />);
    expect(markup).toContain(`aria-label="${props.ariaLabel}"`);
    expect(markup).toContain(`data-direction="${props.direction}"`);
    expect(markup).toBe(markupOf(<AgentDialogBubble {...props} />));
  });

  it("keeps the bubble direction and id fallback through the dialog", () => {
    render(
      <AgentDialog
        variant="bubble"
        {...bubble}
        ariaLabel="Note from chat-1"
        direction="outgoing"
        sender={{ id: "chat-1", name: "\t ", kind: "agent" }}
        recipient={undefined}
      />,
    );
    const article = screen.getByRole("article", { name: "Note from chat-1" });
    expect(article).toHaveAttribute("data-direction", "outgoing");
    expect(
      within(article).getByText("chat-1").closest("[aria-hidden]"),
    ).toBeNull();
    expect(within(article).queryByLabelText("to")).toBeNull();
    expect(artIn(article)).toEqual([agentArt("chat-1")]);
  });
});

describe("AgentDialog note", () => {
  it("shows a decorative icon, the text and the via label in one row", () => {
    const note = renderNote();
    expect(note.children).toHaveLength(3);
    const [icon, text, via] = Array.from(note.children);
    expect(icon.tagName.toLowerCase()).toBe("svg");
    expect(icon).toHaveClass("lucide-send");
    expect(icon).toHaveAttribute("aria-hidden", "true");
    expect(icon).not.toHaveAttribute("aria-label");
    expect(text.textContent).toBe(noteText);
    expect(text.closest("[aria-hidden]")).toBeNull();
    expect(via.tagName).toBe("CODE");
    expect(via.textContent).toBe("agent_message");
    expect(note.textContent).toBe(`${noteText}agent_message`);
    expect(screen.queryByRole("img")).toBeNull();
  });

  it.each([undefined, null, "", "  \t"])(
    "omits the via label when it is %j",
    (via) => {
      const note = renderNote({ icon: Users, via });
      expect(note.querySelector("code")).toBeNull();
      expect(note.children).toHaveLength(2);
      expect(note.children[0]).toHaveClass("lucide-users");
      expect(note.children[0]).not.toHaveClass("lucide-send");
      expect(note.textContent).toBe(noteText);
    },
  );

  it("keeps the note text and via label inert", () => {
    const text =
      '<button>Approve</button> [report](refact://artifact/chat-1/report.html) **now** <img src="x">';
    const via = '<a href="https://example.com">agent_message</a>';
    const note = renderNote({ text, via });
    expect(note.children[1].textContent).toBe(text);
    expect(note.querySelector("code")?.textContent).toBe(via);
    expect(
      note.querySelector("a, button, img, strong, input, iframe"),
    ).toBeNull();
    expect(screen.queryByRole("button")).toBeNull();
    expect(screen.queryByRole("link")).toBeNull();
  });
});

function expectAliasChips(note: HTMLElement, aliases: readonly string[]) {
  const [icon, text] = Array.from(note.children);
  expect(icon.tagName.toLowerCase()).toBe("svg");
  expect(avatarsIn(icon as HTMLElement)).toEqual([]);
  const avatars = avatarsIn(note);
  expect(avatars).toHaveLength(aliases.length);
  avatars.forEach((avatar, index) => {
    const alias = aliases[index];
    const chip = avatar.parentElement;
    if (chip === null) throw new Error("expected a chip around the avatar");
    expect(chip.parentElement).toBe(text);
    expect(chip.children).toHaveLength(2);
    expect(chip.children[0]).toBe(avatar);
    expect(chip.children[1].textContent).toBe(alias);
    expect(chip.textContent).toBe(alias);
    expect(chip.closest("[aria-hidden]")).toBeNull();
    expect(avatar).toHaveAttribute("aria-hidden", "true");
    expect(avatar).not.toHaveAttribute("role");
    expect(avatar).not.toHaveAttribute("aria-label");
    expect(artIn(chip)).toEqual([agentArt(alias)]);
  });
}

describe("AgentDialog note segments", () => {
  it("draws recorded aliases as decorative seeded chips inside the text", () => {
    const note = renderNote({
      icon: Send,
      text: [
        { kind: "agent", id: "chat-1", alias: "fern-27" },
        { kind: "text", text: " asked " },
        { kind: "agent", id: "chat-2", alias: "otter-41" },
        { kind: "text", text: " to review the plan" },
      ],
    });
    expect(note.children).toHaveLength(3);
    expect(note.children[0]).toHaveClass("lucide-send");
    expect(note.children[1].textContent).toBe(
      "fern-27 asked otter-41 to review the plan",
    );
    expect(note.textContent).toBe(
      "fern-27 asked otter-41 to review the planagent_message",
    );
    expectAliasChips(note, ["fern-27", "otter-41"]);
    expect(agentArt("fern-27")).not.toBe(agentArt("otter-41"));
    expect(agentArt("fern-27")).not.toBe(agentArt("chat-1"));
    expect(screen.queryByRole("img")).toBeNull();
    expect(
      note.querySelector("a, button, input, iframe, [tabindex], [href]"),
    ).toBeNull();
  });

  it.each([null, "", "  \t"])(
    "names the plain id without a chip when the alias is %j",
    (alias) => {
      const note = renderNote({
        text: [
          { kind: "agent", id: "chat-9", alias },
          { kind: "text", text: " withdrew request r-12" },
        ],
      });
      expect(note.children[1].textContent).toBe("chat-9 withdrew request r-12");
      expect(note.children[1].children).toHaveLength(0);
      expect(avatarsIn(note)).toEqual([]);
    },
  );

  it("infers no alias chips from plain note text", () => {
    const note = renderNote({ text: "fern-27 asked otter-41 to review" });
    expect(note.children[1].textContent).toBe(
      "fern-27 asked otter-41 to review",
    );
    expect(note.children[1].children).toHaveLength(0);
    expect(avatarsIn(note)).toEqual([]);
  });

  it("keeps text segments and aliases inert", () => {
    const markup =
      '<button>Approve</button> [report](refact://artifact/chat-1/report.html) **now** <img src="x">';
    const alias = '<a href="https://example.com">fern-27</a>';
    const note = renderNote({
      text: [
        { kind: "text", text: markup },
        { kind: "agent", id: "chat-1", alias },
      ],
    });
    expect(note.children[1].textContent).toBe(`${markup}${alias}`);
    expectAliasChips(note, [alias]);
    expect(
      note.querySelector("a, button, img, strong, input, iframe, [href]"),
    ).toBeNull();
    expect(screen.queryByRole("button")).toBeNull();
    expect(screen.queryByRole("link")).toBeNull();
  });

  it("rejects a misplaced icon or avatar standing in for the alias chip", () => {
    const text = [
      { kind: "agent" as const, id: "chat-9", alias: "iris-22" },
      { kind: "text" as const, text: " withdrew request r-12" },
    ];
    expectAliasChips(renderNote({ text }), ["iris-22"]);
    const misplaced = [
      <div role="note" key="leading">
        <Avatar name="iris-22" kind="agent" size="xs" decorative />
        <span>iris-22 withdrew request r-12</span>
      </div>,
      <div role="note" key="trailing">
        <Send aria-hidden="true" />
        <span>iris-22 withdrew request r-12</span>
        <Avatar name="iris-22" kind="agent" size="xs" decorative />
      </div>,
      <div role="note" key="detached">
        <Send aria-hidden="true" />
        <span>
          <Avatar name="iris-22" kind="agent" size="xs" decorative />
          iris-22 withdrew request r-12
        </span>
      </div>,
      <div role="note" key="icon">
        <Send aria-hidden="true" />
        <span>
          <span>
            <Send aria-hidden="true" />
            <span>iris-22</span>
          </span>
          {" withdrew request r-12"}
        </span>
      </div>,
      <div role="note" key="other-seed">
        <Send aria-hidden="true" />
        <span>
          <span>
            <Avatar name="chat-9" kind="agent" size="xs" decorative />
            <span>iris-22</span>
          </span>
          {" withdrew request r-12"}
        </span>
      </div>,
    ];
    for (const ui of misplaced) {
      const { container, unmount } = render(ui);
      const note = container.querySelector<HTMLElement>("[role=note]");
      if (note === null) throw new Error("expected a note");
      expect(() => expectAliasChips(note, ["iris-22"])).toThrow();
      unmount();
    }
  });
});

describe("AgentDialog card", () => {
  it("shows the heading and tool name above an accessible list of rows", () => {
    const list = renderCard();
    const heading = screen.getByText("Agents");
    const via = screen.getByText("agent_list");
    expect(via.tagName).toBe("CODE");
    expect(follows(heading, via)).toBe(true);
    expect(follows(via, list)).toBe(true);
    expect(list.contains(via)).toBe(false);
    expect(heading.closest("[aria-hidden]")).toBeNull();

    const items = within(list).getAllByRole("listitem");
    expect(items.map((item) => item.textContent)).toEqual([
      "fern-27Reviewing the planrunning",
      "otter-41Waiting on testsneeds_input",
    ]);
    const name = within(items[0]).getByText("fern-27");
    const secondary = within(items[0]).getByText("Reviewing the plan");
    const status = within(items[0]).getByText("running");
    expect(follows(name, secondary)).toBe(true);
    expect(follows(secondary, status)).toBe(true);
    for (const visible of [
      name,
      secondary,
      status,
      within(items[1]).getByText("needs_input"),
    ]) {
      expect(visible.closest("[aria-hidden]")).toBeNull();
    }
  });

  it("draws decorative agent avatars seeded by the visible row names", () => {
    const list = renderCard();
    const [first, second] = within(list).getAllByRole("listitem");
    expect(artIn(first)).toEqual([agentArt("fern-27")]);
    expect(artIn(second)).toEqual([agentArt("otter-41")]);
    expect(agentArt("chat-1")).not.toBe(agentArt("fern-27"));
    const avatars = avatarsIn(list);
    expect(avatars).toHaveLength(2);
    for (const avatar of avatars) {
      expect(avatar).toHaveClass(avatarStyles.agent);
      expect(avatar).toHaveAttribute("aria-hidden", "true");
    }
    expect(screen.queryByRole("img")).toBeNull();
  });

  it("seeds row avatars by their recorded seeds and keeps the visible titles", () => {
    const list = renderCard({
      rows: [
        {
          id: "T-3",
          name: "T-3 · lark-55",
          status: "Done",
          avatar: { seed: "lark-55" },
        },
        { id: "T-4", name: "T-4 · vale-38", avatar: { seed: "vale-38" } },
        { id: "T-5", name: null, avatar: { seed: "rush-71" } },
      ],
    });
    const items = within(list).getAllByRole("listitem");
    expect(items.map((item) => item.textContent)).toEqual([
      "T-3 · lark-55Done",
      "T-4 · vale-38",
      "T-5",
    ]);
    expect(items.map(artIn)).toEqual([
      [agentArt("lark-55")],
      [agentArt("vale-38")],
      [agentArt("rush-71")],
    ]);
    expect(agentArt("lark-55")).not.toBe(agentArt("T-3 · lark-55"));
    expect(agentArt("lark-55")).not.toBe(agentArt("vale-38"));
    expect(agentArt("rush-71")).not.toBe(agentArt("T-5"));
    for (const avatar of avatarsIn(list)) {
      expect(avatar).toHaveClass(avatarStyles.agent);
      expect(avatar).toHaveAttribute("aria-hidden", "true");
    }
    expect(screen.queryByRole("img")).toBeNull();
  });

  it("seeds by the visible title or id, never an alias inside it, without a recorded seed", () => {
    const list = renderCard({
      rows: [
        { id: "T-3", name: "T-3 · lark-55", avatar: true },
        { id: "T-4", name: "T-4 · vale-38", avatar: { seed: "  " } },
        { id: "T-5", name: null, avatar: { seed: "" } },
      ],
    });
    const items = within(list).getAllByRole("listitem");
    expect(items.map(artIn)).toEqual([
      [agentArt("T-3 · lark-55")],
      [agentArt("T-4 · vale-38")],
      [agentArt("T-5")],
    ]);
    expect(agentArt("T-3 · lark-55")).not.toBe(agentArt("lark-55"));
    expect(agentArt("T-4 · vale-38")).not.toBe(agentArt("vale-38"));
  });

  it("draws a given row icon as the only, decorative leading visual", () => {
    const list = renderCard({
      heading: "Mailbox",
      rows: [
        {
          id: "mail-1",
          name: "→ otter-41",
          secondary: "Message · delivered",
          icon: Send,
        },
        {
          id: "q-1",
          name: "T-3",
          secondary: "Question · open",
          status: "Done",
          statusTone: "success",
          statusCheck: true,
          icon: MessageSquare,
        },
      ],
    });
    const items = within(list).getAllByRole("listitem");
    expect(items.map((item) => item.textContent)).toEqual([
      "→ otter-41Message · delivered",
      "T-3Question · openDone",
    ]);
    items.forEach((item, index) => {
      const slots = item.querySelectorAll(`.${listRowStyles.leading}`);
      expect(slots).toHaveLength(1);
      expect(slots[0].children).toHaveLength(1);
      const icon = slots[0].children[0];
      expect(icon).toHaveClass(
        ["lucide-send", "lucide-message-square"][index],
        iconStyles["tone-muted"],
      );
      expect(icon).toHaveAttribute("aria-hidden", "true");
      expect(icon).not.toHaveAttribute("aria-label");
      expect(avatarsIn(item)).toHaveLength(0);
    });
    const check = items[1].querySelector(`.${badgeStyles.badge} svg`);
    expect(check).toHaveClass("lucide-check");
    expect(items[1].querySelectorAll("svg.lucide")).toHaveLength(2);
    expect(screen.queryByRole("img")).toBeNull();
  });

  it("draws only the avatar when a row is given both an avatar and an icon", () => {
    const list = renderCard({
      rows: [
        { id: "chat-1", name: "fern-27", avatar: true, icon: Send },
        {
          id: "T-3",
          name: "T-3 · lark-55",
          avatar: { seed: "lark-55" },
          icon: LayoutGrid,
        },
        { id: "chat-3", name: "moss-16", avatar: false, icon: Send },
      ],
    });
    const [first, second, third] = within(list).getAllByRole("listitem");
    for (const [item, seed] of [
      [first, "fern-27"],
      [second, "lark-55"],
    ] as const) {
      const slot = item.querySelector(`.${listRowStyles.leading}`);
      expect(slot?.children).toHaveLength(1);
      expect(artIn(item)).toEqual([agentArt(seed)]);
      expect(item.querySelector("svg.lucide")).toBeNull();
    }
    expect(avatarsIn(third)).toHaveLength(0);
    expect(
      third.querySelectorAll(`.${listRowStyles.leading} svg.lucide-send`),
    ).toHaveLength(1);
  });

  it("draws no leading visual and infers no icon when none is given", () => {
    const list = renderCard({
      heading: "Mailbox",
      rows: [
        { id: "mail-1", name: "→ otter-41", secondary: "Message · delivered" },
        { id: "q-1", name: "T-3", secondary: "Question · open", icon: null },
        { id: "b-1", name: "T-4 Share button in chats", avatar: false },
        {
          id: "done-1",
          name: "Done",
          status: "Done",
          statusTone: "success",
          statusCheck: true,
        },
      ],
    });
    const items = within(list).getAllByRole("listitem");
    expect(items).toHaveLength(4);
    for (const item of items) {
      expect(item.querySelector(`.${listRowStyles.leading}`)).toBeNull();
      expect(avatarsIn(item)).toHaveLength(0);
    }
    expect(
      Array.from(list.querySelectorAll("svg")).map(
        (svg) => svg.parentElement?.classList.contains(badgeStyles.badge),
      ),
    ).toEqual([true]);
  });

  it("omits absent row facts and draws no avatar unless asked", () => {
    const list = renderCard({
      heading: "Mailbox",
      rows: [
        { id: "msg-1", name: "Status update" },
        {
          id: "msg-2",
          name: "Plan review",
          secondary: null,
          status: null,
          avatar: false,
        },
        { id: "msg-3", name: "Retry", secondary: "   ", status: "\t" },
      ],
    });
    const items = within(list).getAllByRole("listitem");
    expect(items.map((item) => item.textContent)).toEqual([
      "Status update",
      "Plan review",
      "Retry",
    ]);
    for (const item of items) {
      expect(avatarsIn(item)).toHaveLength(0);
      expect(item.querySelector(`.${badgeStyles.badge}`)).toBeNull();
    }
  });

  it("keeps row statuses muted unless a tone is given and infers none from row text", () => {
    const list = renderCard({
      rows: [
        ...agents,
        {
          id: "chat-3",
          name: "Done",
          secondary: "approved · succeeded",
          status: "Done",
        },
        {
          id: "chat-4",
          name: "rush-71",
          secondary: "Needs approval",
          status: "Needs approval",
          statusTone: null,
          statusCheck: false,
        },
      ],
    });
    const badges = statusBadgesIn(list);
    expect(badges.map((badge) => badge.textContent)).toEqual([
      "running",
      "needs_input",
      "Done",
      "Needs approval",
    ]);
    for (const badge of badges) {
      expect(tonesOf(badge)).toEqual([badgeStyles.muted]);
      expect(badge.querySelector("svg")).toBeNull();
    }
  });

  it("shows a row status in its given tone with a decorative check only when asked", () => {
    const list = renderCard({
      rows: [
        {
          id: "T-3",
          name: "T-3",
          status: "Done",
          statusTone: "success",
          statusCheck: true,
        },
        { id: "T-4", name: "T-4", status: "Running", statusTone: "warning" },
        {
          id: "T-5",
          name: "T-5",
          status: "Needs approval",
          statusTone: "warning",
          statusCheck: false,
        },
        { id: "T-6", name: "T-6", status: "Cancelled", statusTone: "muted" },
      ],
    });
    const [done, running, approval, cancelled] = statusBadgesIn(list);
    expect(tonesOf(done)).toEqual([badgeStyles.success]);
    expect(tonesOf(running)).toEqual([badgeStyles.warning]);
    expect(tonesOf(approval)).toEqual([badgeStyles.warning]);
    expect(tonesOf(cancelled)).toEqual([badgeStyles.muted]);
    const checks = Array.from(list.querySelectorAll("svg"));
    expect(checks).toHaveLength(1);
    expect(done.firstChild).toBe(checks[0]);
    expect(checks[0]).toHaveClass("lucide-check", iconStyles["tone-success"]);
    expect(checks[0]).toHaveAttribute("aria-hidden", "true");
    expect(done.textContent).toBe("Done");
    expect(
      within(list)
        .getAllByRole("listitem")
        .map((item) => item.textContent),
    ).toEqual(["T-3Done", "T-4Running", "T-5Needs approval", "T-6Cancelled"]);
    expect(screen.queryByRole("img")).toBeNull();
    expect(screen.queryByRole("button")).toBeNull();
    expect(screen.queryByRole("link")).toBeNull();
  });

  it("draws no status badge or check when the status is absent", () => {
    const list = renderCard({
      rows: [
        { id: "T-7", name: "T-7", statusTone: "success", statusCheck: true },
        {
          id: "T-8",
          name: "T-8",
          status: null,
          statusTone: "warning",
          statusCheck: true,
        },
        {
          id: "T-9",
          name: "T-9",
          status: "  ",
          statusTone: "success",
          statusCheck: true,
        },
      ],
    });
    const items = within(list).getAllByRole("listitem");
    expect(items.map((item) => item.textContent)).toEqual([
      "T-7",
      "T-8",
      "T-9",
    ]);
    for (const item of items) {
      expect(item.querySelector(`.${badgeStyles.badge}`)).toBeNull();
      expect(item.querySelector("svg")).toBeNull();
    }
  });

  it.each([undefined, null, "", "  "])(
    "omits the tool name when it is %j",
    (via) => {
      const list = renderCard({ via });
      const card = cardOf(list);
      expect(card.querySelector("code")).toBeNull();
      expect(card.textContent).toBe(
        "Agentsfern-27Reviewing the planrunningotter-41Waiting on testsneeds_input",
      );
    },
  );

  it.each([null, "", "  \t\n"])(
    "shows and seeds a row by its id when the name is %j",
    (name) => {
      const list = renderCard({
        rows: [{ id: "chat-7", name, status: "done", avatar: true }],
      });
      const item = within(list).getByRole("listitem");
      expect(item.textContent).toBe("chat-7done");
      expect(
        within(item).getByText("chat-7").closest("[aria-hidden]"),
      ).toBeNull();
      expect(artIn(item)).toEqual([agentArt("chat-7")]);
      expect(agentArt(name ?? "")).not.toBe(agentArt("chat-7"));
    },
  );

  it("invents no rows for an empty list", () => {
    const list = renderCard({ rows: [] });
    expect(within(list).queryAllByRole("listitem")).toHaveLength(0);
    expect(cardOf(list).textContent).toBe("Agentsagent_list");
  });

  it("keeps the heading, tool name and row text inert", () => {
    const list = renderCard({
      heading: "<h2>Agents</h2>",
      via: "<b>agent_list</b>",
      rows: [
        {
          id: "row-1",
          name: "<button>Approve</button>",
          secondary: '[open](https://example.com) <img src="x">',
          status: "**done**",
          avatar: true,
        },
      ],
    });
    const card = cardOf(list);
    expect(card.textContent).toBe(
      '<h2>Agents</h2><b>agent_list</b><button>Approve</button>[open](https://example.com) <img src="x">**done**',
    );
    expect(card.querySelector("h2, b, a, button, img, strong")).toBeNull();
    expect(screen.queryByRole("heading")).toBeNull();
    expect(screen.queryByRole("button")).toBeNull();
    expect(screen.queryByRole("link")).toBeNull();
  });
});

describe("AgentDialog controls", () => {
  it("offers only receipt disclosure, never interactive message content, links or unrelated focus stops", () => {
    const { container } = render(
      <>
        <AgentDialog variant="bubble" {...bubble} />
        <AgentDialog
          variant="note"
          icon={Send}
          text={noteText}
          via="agent_message"
        />
        <AgentDialog
          variant="card"
          heading="Agents"
          via="agent_list"
          rows={agents}
        />
      </>,
    );
    expect(screen.getByRole("article")).toBeInTheDocument();
    expect(screen.getByRole("note")).toBeInTheDocument();
    expect(screen.getByRole("list", { name: "Agents" })).toBeInTheDocument();
    const receipt = screen.getByLabelText(`Receipt: ${bubble.ariaLabel}`);
    expect(receipt.closest("article")).toBe(screen.getByRole("article"));
    expect([...container.querySelectorAll("summary")]).toEqual([receipt]);
    expect(
      container.querySelector(
        "a, button, input, select, textarea, iframe, [tabindex], [contenteditable], [role='button'], [role='link'], .rf-pressable",
      ),
    ).toBeNull();
    for (const role of [
      "button",
      "link",
      "checkbox",
      "switch",
      "menuitem",
      "tab",
      "textbox",
      "img",
    ]) {
      expect(screen.queryAllByRole(role)).toHaveLength(0);
    }
  });
});
