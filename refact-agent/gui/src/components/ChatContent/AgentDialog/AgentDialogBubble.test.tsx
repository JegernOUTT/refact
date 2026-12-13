import { describe, expect, it } from "vitest";
import { render, screen, waitFor, within } from "../../../utils/test-utils";
import { Markdown } from "../../Markdown";
import { Avatar, type AvatarKind } from "../../ui";
import avatarStyles from "../../ui/Avatar/Avatar.module.css";
import chatStyles from "../ChatContent.module.css";
import {
  AgentDialogBubble,
  type AgentDialogBubbleProps,
} from "./AgentDialogBubble";
import styles from "./AgentDialogBubble.module.css";

const base: AgentDialogBubbleProps = {
  ariaLabel: "Request from fern-27 to otter-41",
  direction: "incoming",
  sender: { id: "chat-1", name: "fern-27", kind: "agent" },
  recipient: { id: "chat-2", name: "otter-41", kind: "agent" },
  label: "Request",
  body: "please **review** the plan",
  status: "replied",
  meta: [
    { label: "Request", value: "req-1" },
    { label: "Work", value: "goal:chat-1:base" },
  ],
};

const linkBody = [
  "[Open otter-41 ›](https://example.com/chat) or [docs](https://example.com/docs)",
  "Ask [fern](mailto:fern@example.com) or open [thread](refact://chat/chat-2)",
  "See [report](refact://artifact/chat-1/report.html), https://example.com/auto and <https://example.com/angle>",
  "Run `npm test` _carefully_ **now**",
  "![chart](https://host.example/c.png)",
  '<a href="https://example.com/raw">raw</a> <button>Approve once</button>',
  "",
  "```html",
  "<p>hello</p>",
  "```",
].join("\n");

const CONTROLS =
  'a, button, input, select, textarea, iframe, img, form, [href], [role="button"], [role="link"], [contenteditable]';

function settle(): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, 50));
}

function renderBubble(props: Partial<AgentDialogBubbleProps> = {}) {
  const merged = { ...base, ...props };
  render(<AgentDialogBubble {...merged} />);
  return screen.getByRole("article", { name: merged.ariaLabel });
}

function avatarsIn(bubble: HTMLElement): HTMLElement[] {
  return Array.from(
    bubble.querySelectorAll<HTMLElement>(`.${avatarStyles.avatar}`),
  );
}

function avatarMarkup(name: string, kind: AvatarKind): string {
  const { container, unmount } = render(
    <Avatar name={name} kind={kind} decorative />,
  );
  const markup = container.querySelector(`.${avatarStyles.avatar}`)?.outerHTML;
  unmount();
  if (markup === undefined) throw new Error("expected an avatar");
  return markup;
}

function follows(first: Node, second: Node): boolean {
  return Boolean(
    first.compareDocumentPosition(second) & Node.DOCUMENT_POSITION_FOLLOWING,
  );
}

describe("AgentDialogBubble", () => {
  it.each([
    ["incoming", "Review\r\n".repeat(12) + "**Done**"],
    ["outgoing", "x".repeat(1101)],
  ] as const)(
    "folds only the body of a long %s message",
    async (direction, body) => {
      const { user } = render(
        <AgentDialogBubble {...base} direction={direction} body={body} />,
      );
      const bubble = screen.getByRole("article", { name: base.ariaLabel });
      const content = bubble.querySelector(`.${styles.body}`);
      const more = within(bubble).getByRole("button", { name: "Show more" });
      expect(more).toHaveAttribute("aria-expanded", "false");
      expect(content).toHaveClass(chatStyles.userInputTextCollapsed);
      expect(content).not.toContainElement(more);
      expect(content).not.toContainElement(within(bubble).getByText("fern-27"));
      expect(content).not.toContainElement(within(bubble).getByText("replied"));
      await user.click(more);
      const less = within(bubble).getByRole("button", { name: "Show less" });
      expect(less).toHaveAttribute("aria-expanded", "true");
      expect(content).not.toHaveClass(chatStyles.userInputTextCollapsed);
      if (direction === "incoming")
        expect(content?.querySelector("strong")).toHaveTextContent("Done");
      else expect(content).toHaveTextContent(body);
      await user.click(less);
      expect(content).toHaveClass(chatStyles.userInputTextCollapsed);
    },
  );

  it("leaves exactly twelve lines and 1100 characters expanded", () => {
    const bubble = renderBubble({ body: "a\n".repeat(11) + "x".repeat(1078) });
    expect(within(bubble).queryByRole("button")).toBeNull();
  });

  it("shows sender, recipient, label, message, status and meta in mockup order", () => {
    const bubble = renderBubble();
    expect(bubble).toHaveAttribute("data-direction", "incoming");

    const sender = within(bubble).getByText("fern-27");
    const arrow = within(bubble).getByLabelText("to");
    const recipient = within(bubble).getByText("otter-41");
    const label = within(bubble).getByText("Request");
    const message = within(bubble).getByText("review");
    const status = within(bubble).getByText("replied");
    const request = within(bubble).getByTitle("Request");
    expect(follows(sender, arrow)).toBe(true);
    expect(follows(arrow, recipient)).toBe(true);
    expect(follows(recipient, label)).toBe(true);
    expect(follows(label, message)).toBe(true);
    expect(follows(message, status)).toBe(true);
    expect(follows(status, request)).toBe(true);

    expect(message.tagName).toBe("STRONG");
    expect(request).toHaveTextContent("req-1");
    expect(within(bubble).getByTitle("Work")).toHaveTextContent(
      "goal:chat-1:base",
    );
    expect(within(bubble).queryByText("chat-1")).toBeNull();
    expect(within(bubble).queryByText("chat-2")).toBeNull();
  });

  it("shows the clock once in the byline and exposes the receipt separately from the inert body", async () => {
    const { user } = render(<AgentDialogBubble {...base} atMs={1234} />);
    const article = screen.getByRole("article", { name: base.ariaLabel });
    const header = article.querySelector(`.${styles.header}`);
    expect(header?.querySelector("time")).toHaveAttribute(
      "datetime",
      new Date(1234).toISOString(),
    );
    expect(article.querySelectorAll("time")).toHaveLength(1);
    const receipt = within(article).getByLabelText(
      `Receipt: ${base.ariaLabel}`,
    );
    expect(receipt.closest("details")).not.toHaveAttribute("open");
    await user.click(receipt);
    expect(receipt.closest("details")).toHaveAttribute("open");
    expect(within(article).getByTitle("Request")).toBeVisible();
    expect(within(article).getByTitle("Work")).toBeVisible();
  });

  it("draws only the sender's decorative avatar seeded by the visible name", () => {
    const bubble = renderBubble();
    const avatars = avatarsIn(bubble);
    expect(avatars).toHaveLength(1);
    expect(avatars[0].outerHTML).toBe(avatarMarkup("fern-27", "agent"));
    expect(avatarMarkup("chat-1", "agent")).not.toBe(
      avatarMarkup("fern-27", "agent"),
    );
    for (const avatar of avatars) {
      expect(avatar).toHaveAttribute("aria-hidden", "true");
    }
    expect(
      within(bubble).getByText("fern-27").closest("[aria-hidden]"),
    ).toBeNull();
    expect(screen.queryByRole("img")).toBeNull();
  });

  it("marks outgoing messages and keeps the sender's explicit avatar kind", () => {
    const bubble = renderBubble({
      ariaLabel: "Note from fern-27 to maria.k",
      direction: "outgoing",
      sender: { id: "user-7", name: "fern-27", kind: "person" },
      recipient: { id: "chat-9", name: "maria.k", kind: "agent" },
      label: "Note",
    });
    expect(bubble).toHaveAttribute("data-direction", "outgoing");
    expect(avatarsIn(bubble)).toHaveLength(1);
    const [sender] = avatarsIn(bubble);
    expect(sender).toHaveClass(avatarStyles.person);
    expect(sender).not.toHaveClass(avatarStyles.agent);
    expect(within(bubble).getByLabelText("to")).toBeVisible();
    expect(within(bubble).getByText("fern-27")).toBeInTheDocument();
    expect(within(bubble).getByText("maria.k")).toBeInTheDocument();
  });

  it("renders no recipient when none is supplied", () => {
    const bubble = renderBubble({
      ariaLabel: "Request from fern-27",
      recipient: undefined,
    });
    expect(within(bubble).queryByLabelText("to")).toBeNull();
    expect(avatarsIn(bubble)).toHaveLength(1);
    expect(within(bubble).queryByText("otter-41")).toBeNull();
    expect(within(bubble).queryByText("chat-2")).toBeNull();
    expect(within(bubble).getByText("fern-27")).toBeInTheDocument();
  });

  it("falls back to the full id when a party has no small name", () => {
    const bubble = renderBubble({
      ariaLabel: "Request from chat-1 to chat-2",
      sender: { id: "chat-1", name: null, kind: "agent" },
      recipient: { id: "chat-2", name: null, kind: "agent" },
    });
    expect(within(bubble).getByText("chat-1")).toBeInTheDocument();
    expect(within(bubble).getByText("chat-2")).toBeInTheDocument();
    expect(within(bubble).queryByText("fern-27")).toBeNull();
    expect(avatarsIn(bubble)[0].outerHTML).toBe(
      avatarMarkup("chat-1", "agent"),
    );
  });

  it.each(["", "   ", "\t\n "])(
    "shows each party by id and seeds the sender by id when the small name is %j",
    (blank) => {
      const bubble = renderBubble({
        ariaLabel: "Request from chat-1 to chat-2",
        sender: { id: "chat-1", name: blank, kind: "agent" },
        recipient: { id: "chat-2", name: blank, kind: "person" },
      });
      const sender = within(bubble).getByText("chat-1");
      const arrow = within(bubble).getByLabelText("to");
      const recipient = within(bubble).getByText("chat-2");
      expect(follows(sender, arrow)).toBe(true);
      expect(follows(arrow, recipient)).toBe(true);
      expect(sender.closest("[aria-hidden]")).toBeNull();
      expect(recipient.closest("[aria-hidden]")).toBeNull();

      const avatars = avatarsIn(bubble);
      expect(avatars).toHaveLength(1);
      expect(avatars[0].outerHTML).toBe(avatarMarkup("chat-1", "agent"));
      expect(avatarMarkup(blank, "agent")).not.toBe(
        avatarMarkup("chat-1", "agent"),
      );
      expect(avatars[0]).not.toHaveClass(avatarStyles.person);
    },
  );

  it("keeps a nonblank small name and falls back only for the blank party", () => {
    const named = renderBubble({
      ariaLabel: "Request from chat-1 to otter-41",
      sender: { id: "chat-1", name: "  ", kind: "agent" },
      recipient: { id: "chat-2", name: "otter-41", kind: "agent" },
    });
    expect(within(named).getByText("chat-1")).toBeInTheDocument();
    expect(within(named).getByText("otter-41")).toBeInTheDocument();
    expect(within(named).queryByText("chat-2")).toBeNull();
    expect(avatarsIn(named)).toHaveLength(1);
    expect(avatarsIn(named)[0].outerHTML).toBe(avatarMarkup("chat-1", "agent"));

    const reversed = renderBubble({
      ariaLabel: "Request from fern-27 to chat-2",
      sender: { id: "chat-1", name: "fern-27", kind: "agent" },
      recipient: { id: "chat-2", name: "", kind: "agent" },
    });
    expect(within(reversed).getByText("fern-27")).toBeInTheDocument();
    expect(within(reversed).queryByText("chat-1")).toBeNull();
    expect(within(reversed).getByText("chat-2")).toBeInTheDocument();
    expect(avatarsIn(reversed)[0].outerHTML).toBe(
      avatarMarkup("fern-27", "agent"),
    );
  });

  it("shows a status without metadata and omits the row when both are absent", () => {
    const withStatus = renderBubble({ meta: [] });
    expect(within(withStatus).getByText("replied")).toBeInTheDocument();
    expect(withStatus.querySelector("[title]")).toBeNull();

    const bare = renderBubble({
      ariaLabel: "Note from fern-27",
      status: null,
      meta: [],
    });
    expect(bare.querySelector(`.${styles.meta}`)).toBeNull();
    expect(within(bare).queryByText("replied")).toBeNull();
  });

  it("renders the message without links, buttons or artifact controls", () => {
    renderBubble({
      body: [
        "🧩SETTINGS:editor:/etc/hosts",
        "",
        "See [report](refact://artifact/chat-1/report.html) <button>Approve</button> **now**",
      ].join("\n"),
    });
    const bubble = screen.getByRole("article", { name: base.ariaLabel });
    expect(within(bubble).getByText("now").tagName).toBe("STRONG");
    expect(within(bubble).getByText("report")).toBeInTheDocument();
    expect(screen.queryByRole("button")).toBeNull();
    expect(screen.queryByRole("link")).toBeNull();
    expect(bubble.querySelector("a, button, input, iframe")).toBeNull();
  });

  it("shows link labels and formatting in the message without links, controls, images or embeds", async () => {
    const bubble = renderBubble({ body: linkBody });
    await settle();

    for (const label of [
      "Open otter-41 ›",
      "docs",
      "fern",
      "thread",
      "report",
      "https://example.com/auto",
      "https://example.com/angle",
    ]) {
      const text = within(bubble).getByText(label);
      expect(text.tagName).toBe("SPAN");
      expect(text.closest("a, [href]")).toBeNull();
    }
    expect(within(bubble).getByText("npm test").tagName).toBe("CODE");
    expect(within(bubble).getByText("carefully").tagName).toBe("EM");
    expect(within(bubble).getByText("now").tagName).toBe("STRONG");
    expect(
      within(bubble).getByText("chart (https://host.example/c.png)"),
    ).toBeInTheDocument();
    expect(bubble.textContent).toContain(
      '<a href="https://example.com/raw">raw</a> <button>Approve once</button>',
    );
    expect(bubble.textContent).toContain("<p>hello</p>");

    expect(bubble.querySelector(CONTROLS)).toBeNull();
    expect(screen.queryByRole("link")).toBeNull();
    expect(screen.queryByRole("button")).toBeNull();
    expect(screen.queryByRole("img")).toBeNull();
  });

  it("leaves links, images and embeds active in Markdown outside the message", async () => {
    const { container: plain } = render(<Markdown>{linkBody}</Markdown>);
    const { container: inert } = render(<Markdown inert>{linkBody}</Markdown>);

    for (const [label, href] of [
      ["Open otter-41 ›", "https://example.com/chat"],
      ["docs", "https://example.com/docs"],
      ["fern", "mailto:fern@example.com"],
      ["https://example.com/auto", "https://example.com/auto"],
      ["https://example.com/angle", "https://example.com/angle"],
    ]) {
      expect(within(plain).getByText(label).closest("a")).toHaveAttribute(
        "href",
        href,
      );
      expect(within(inert).getByText(label).closest("a")).toHaveAttribute(
        "href",
        href,
      );
    }
    expect(within(plain).getByText("thread").closest("a")).toHaveAttribute(
      "href",
    );
    expect(within(inert).getByText("thread").closest("a")).toBeNull();
    expect(plain.querySelector("img")).toHaveAttribute(
      "src",
      "https://host.example/c.png",
    );
    await waitFor(() => expect(plain.querySelector("iframe")).not.toBeNull());
  });
});
