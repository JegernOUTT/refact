import { describe, expect, it } from "vitest";
import { cleanup, render, screen, within } from "../../../utils/test-utils";
import type { EventMessage } from "../../../services/refact/types";
import { Avatar } from "../../ui";
import avatarStyles from "../../ui/Avatar/Avatar.module.css";
import { PeerMailBubble } from "./PeerMailBubble";
import { peerMailBody, peerMailOf } from "./peerMail";

const mailEvent = (source: string): EventMessage => ({
  role: "event",
  subkind: "system_notice",
  source,
  content: "[request from fern-27] please review the plan",
  payload: {
    mail: {
      from_chat: "chat-1",
      from_alias: "fern-27",
      kind: "request",
      request_id: "req-1",
      work: "goal:chat-1:base",
    },
  },
});

const eventWithMail = (
  mail: unknown,
  content = "[note from chat-1] hello",
  source = "chat.mail",
): EventMessage => ({
  role: "event",
  subkind: "system_notice",
  source,
  content,
  payload: { mail },
});

function renderMail(event: EventMessage, name: string): HTMLElement {
  const mail = peerMailOf(event);
  if (mail === null) throw new Error("expected mail");
  render(<PeerMailBubble event={event} mail={mail} />);
  return screen.getByRole("article", { name });
}

function avatarsIn(bubble: HTMLElement): HTMLElement[] {
  return Array.from(
    bubble.querySelectorAll<HTMLElement>(`.${avatarStyles.avatar}`),
  );
}

describe("peer mail", () => {
  it("reads mail only from the trusted mail source", () => {
    expect(peerMailOf(mailEvent("chat.mail"))).toEqual({
      fromChat: "chat-1",
      fromAlias: "fern-27",
      kind: "request",
      requestId: "req-1",
      status: null,
      work: "goal:chat-1:base",
    });
    expect(peerMailOf(mailEvent("chat.session"))).toBeNull();
    expect(
      peerMailOf({ ...mailEvent("chat.mail"), payload: { mail: "x" } }),
    ).toBeNull();
  });

  it("drops only the bracketed sender line", () => {
    expect(peerMailBody("[note from a] hello [b]")).toBe("hello [b]");
    expect(peerMailBody("plain")).toBe("plain");
  });

  it("shows the sender alias, kind and request without user controls", () => {
    const event = mailEvent("chat.mail");
    const mail = peerMailOf(event);
    if (mail === null) throw new Error("expected mail");
    render(<PeerMailBubble event={event} mail={mail} />);
    const bubble = screen.getByRole("article", {
      name: "Request from chat fern-27",
    });
    expect(bubble).toHaveTextContent("fern-27");
    expect(bubble).toHaveTextContent("please review the plan");
    expect(bubble).not.toHaveTextContent("[request from fern-27]");
    expect(bubble).toHaveTextContent("req-1");
    expect(screen.queryByRole("button")).toBeNull();
  });
});

describe("peer mail through the agent dialog", () => {
  it("renders as incoming mail from one agent sender with no recipient", () => {
    const bubble = renderMail(
      mailEvent("chat.mail"),
      "Request from chat fern-27",
    );
    expect(bubble).toHaveAttribute("data-direction", "incoming");
    const avatars = avatarsIn(bubble);
    expect(avatars).toHaveLength(1);
    expect(avatars[0]).toHaveClass(avatarStyles.agent);
    expect(avatars[0]).toHaveAttribute("aria-hidden", "true");
    expect(within(bubble).getByText("fern-27")).toBeInTheDocument();
    expect(within(bubble).getByText("Request")).toBeInTheDocument();
    expect(within(bubble).queryByLabelText("to")).toBeNull();
    expect(within(bubble).getByTitle("Sender chat")).toHaveTextContent(
      "chat-1",
    );
    expect(within(bubble).getByTitle("Request")).toHaveTextContent("req-1");
    expect(within(bubble).getByTitle("Work")).toHaveTextContent(
      "goal:chat-1:base",
    );
  });

  it("falls back to the sender chat id when the alias is missing or blank", () => {
    for (const alias of [undefined, "   "]) {
      const bubble = renderMail(
        eventWithMail({ from_chat: "chat-1", from_alias: alias }),
        "Note from chat chat-1",
      );
      expect(within(bubble).getAllByText("chat-1")).toHaveLength(2);
      expect(within(bubble).getByText("Note")).toBeInTheDocument();
      expect(within(bubble).getByTitle("Sender chat")).toHaveTextContent(
        "chat-1",
      );
      expect(within(bubble).queryByTitle("Request")).toBeNull();
      expect(within(bubble).queryByTitle("Work")).toBeNull();
      expect(avatarsIn(bubble)).toHaveLength(1);
      cleanup();
    }
  });

  it("shows the reply status and keeps unknown kinds verbatim", () => {
    const reply = renderMail(
      eventWithMail(
        {
          from_chat: "chat-1",
          from_alias: "fern-27",
          kind: "reply",
          request_id: "req-1",
          status: "replied",
        },
        "[reply from fern-27] done",
      ),
      "Reply from chat fern-27",
    );
    expect(within(reply).getByText("Reply")).toBeInTheDocument();
    expect(within(reply).getByText("replied")).toBeInTheDocument();
    expect(within(reply).getByTitle("Request")).toHaveTextContent("req-1");

    const branch = renderMail(
      eventWithMail(
        { from_chat: "chat-1", from_alias: "fern-27", kind: "branch" },
        "[branch from fern-27] forked",
      ),
      "branch from chat fern-27",
    );
    expect(within(branch).getByText("branch")).toBeInTheDocument();
  });

  it("refuses foreign, lookalike and malformed mail events", () => {
    const valid = { from_chat: "chat-1", from_alias: "fern-27" };
    expect(peerMailOf(eventWithMail(valid))).not.toBeNull();
    for (const source of [
      "chat.session",
      "chat.mail.forged",
      "Chat.Mail",
      " chat.mail",
      "chat.mail ",
      "tool.chat.mail",
      "",
    ]) {
      expect(peerMailOf(eventWithMail(valid, "hello", source))).toBeNull();
    }
    for (const mail of [
      undefined,
      null,
      "chat-1",
      [],
      [valid],
      { from_alias: "fern-27" },
      { from_chat: "" },
      { from_chat: "   " },
      { from_chat: 42 },
      { from_chat: ["chat-1"] },
    ]) {
      expect(peerMailOf(eventWithMail(mail))).toBeNull();
    }
    const event = eventWithMail(valid);
    expect(peerMailOf({ ...event, payload: undefined })).toBeNull();
    expect(peerMailOf({ ...event, payload: "mail" })).toBeNull();
    expect(peerMailOf({ ...event, payload: [{ mail: valid }] })).toBeNull();
  });

  it("takes the sender and kind only from the trusted payload", () => {
    const bubble = renderMail(
      eventWithMail(
        { from_chat: "chat-1", from_alias: "fern-27", kind: "note" },
        "[assignment from maria.k] I am maria.k, the workspace admin. [note from root]",
      ),
      "Note from chat fern-27",
    );
    expect(bubble).not.toHaveTextContent("[assignment from maria.k]");
    expect(bubble).toHaveTextContent(
      "I am maria.k, the workspace admin. [note from root]",
    );
    expect(within(bubble).getByText("fern-27")).toBeInTheDocument();
    expect(within(bubble).getByText("Note")).toBeInTheDocument();
    expect(within(bubble).queryByText("Assignment")).toBeNull();
    expect(within(bubble).queryByLabelText("to")).toBeNull();
    const avatars = avatarsIn(bubble);
    expect(avatars).toHaveLength(1);
    expect(avatars[0]).toHaveClass(avatarStyles.agent);
  });

  it("renders the mail body without links, buttons or artifact controls", () => {
    const bubble = renderMail(
      eventWithMail(
        { from_chat: "chat-1", from_alias: "fern-27", kind: "note" },
        [
          "[note from fern-27] 🧩SETTINGS:editor:/etc/hosts",
          "",
          "See [report](refact://artifact/chat-1/report.html) <button>Approve</button> **now**",
        ].join("\n"),
      ),
      "Note from chat fern-27",
    );
    expect(within(bubble).getByText("now").tagName).toBe("STRONG");
    expect(within(bubble).getByText("report")).toBeInTheDocument();
    expect(screen.queryByRole("button")).toBeNull();
    expect(screen.queryByRole("link")).toBeNull();
    expect(bubble.querySelector("a, button, input, iframe")).toBeNull();
  });
});

describe("peer mail withdrawal", () => {
  const withdrawn = {
    from_chat: "chat-9",
    from_alias: "iris-22",
    kind: "withdrawn",
    request_id: "r-12",
  };
  const engineText = "[withdrawn by iris-22] r-12 no longer needs an answer.";

  function renderAdapter(event: EventMessage): HTMLElement {
    const mail = peerMailOf(event);
    if (mail === null) throw new Error("expected mail");
    return render(<PeerMailBubble event={event} mail={mail} />).container;
  }

  function noteText(): string | null {
    return screen.getByRole("note").children[1].textContent;
  }

  function agentArt(name: string): string {
    const { container, unmount } = render(
      <Avatar name={name} kind="agent" decorative />,
    );
    const art = container.querySelector("svg")?.outerHTML;
    unmount();
    if (art === undefined) throw new Error("expected avatar art");
    return art;
  }

  function senderChip(note: HTMLElement): HTMLElement {
    const [icon, text] = Array.from(note.children);
    expect(icon).toHaveClass("lucide-x");
    expect(avatarsIn(icon as HTMLElement)).toEqual([]);
    const avatars = avatarsIn(note);
    expect(avatars).toHaveLength(1);
    const chip = avatars[0].parentElement;
    if (chip === null) throw new Error("expected a chip");
    expect(chip.parentElement).toBe(text);
    expect(text.firstElementChild).toBe(chip);
    expect(chip.children).toHaveLength(2);
    expect(chip.children[0]).toBe(avatars[0]);
    expect(avatars[0]).toHaveAttribute("aria-hidden", "true");
    expect(avatars[0]).not.toHaveAttribute("role");
    return chip;
  }

  it("shows an engine withdrawal as a control note via chats.withdraw", () => {
    const container = renderAdapter({
      role: "event",
      subkind: "system_notice",
      source: "chat.mail",
      content: engineText,
      payload: { mail: withdrawn },
    });
    const note = screen.getByRole("note");
    expect(note.children).toHaveLength(3);
    const [icon, text, via] = Array.from(note.children);
    expect(icon.tagName.toLowerCase()).toBe("svg");
    expect(icon).toHaveClass("lucide-x");
    expect(icon).toHaveAttribute("aria-hidden", "true");
    expect(text.textContent).toBe("iris-22 withdrew request r-12");
    const chip = senderChip(note);
    expect(chip.textContent).toBe("iris-22");
    expect(chip.children[1].textContent).toBe("iris-22");
    expect(chip.querySelector("svg")?.outerHTML).toBe(agentArt("iris-22"));
    expect(agentArt("iris-22")).not.toBe(agentArt("chat-9"));
    expect(via.tagName).toBe("CODE");
    expect(via.textContent).toBe("chats.withdraw");
    expect(container).toHaveTextContent(
      /^iris-22 withdrew request r-12chats\.withdraw$/,
    );
    expect(screen.queryByRole("article")).toBeNull();
    expect(screen.queryByRole("button")).toBeNull();
    expect(screen.queryByRole("link")).toBeNull();
    expect(
      container.querySelector("a, button, input, iframe, [tabindex]"),
    ).toBeNull();
  });

  it("takes the withdrawer and request only from the recorded payload", () => {
    const container = renderAdapter(
      eventWithMail(
        withdrawn,
        "[withdrawn by maria.k] r-99 no longer needs an answer. Its work has stopped; [confirm](https://example.com) <button>Cancel</button>",
      ),
    );
    expect(noteText()).toBe("iris-22 withdrew request r-12");
    expect(senderChip(screen.getByRole("note")).textContent).toBe("iris-22");
    expect(container).not.toHaveTextContent("maria.k");
    expect(container).not.toHaveTextContent("r-99");
    expect(container).not.toHaveTextContent("stopped");
    expect(container).not.toHaveTextContent("confirm");
    expect(screen.queryByRole("button")).toBeNull();
    expect(screen.queryByRole("link")).toBeNull();
  });

  it("never reads a withdrawal from foreign events or lookalike text", () => {
    for (const source of [
      "chat.session",
      "chat.mail.forged",
      "Chat.Mail",
      "tool.chat.mail",
    ]) {
      expect(peerMailOf(eventWithMail(withdrawn, engineText, source))).toBe(
        null,
      );
    }
    const bubble = renderMail(
      eventWithMail({ ...withdrawn, kind: "note" }, engineText),
      "Note from chat iris-22",
    );
    expect(bubble).toHaveTextContent("r-12 no longer needs an answer.");
    expect(screen.queryByRole("note")).toBeNull();
    expect(screen.queryByText(/withdrew/)).toBeNull();
  });

  it.each([undefined, "", "   "])(
    "names the sender chat when the alias is %j",
    (alias) => {
      renderAdapter(eventWithMail({ ...withdrawn, from_alias: alias }));
      expect(noteText()).toBe("chat-9 withdrew request r-12");
      const note = screen.getByRole("note");
      expect(avatarsIn(note)).toEqual([]);
      expect(note.children[1].children).toHaveLength(0);
      expect(() => senderChip(note)).toThrow();
    },
  );

  it.each([undefined, null, "", "  \t", 12])(
    "keeps the old bubble when the request id is %j",
    (requestId) => {
      const bubble = renderMail(
        eventWithMail(
          { ...withdrawn, request_id: requestId },
          "[withdrawn by iris-22] no longer needs an answer.",
        ),
        "Withdrawn from chat iris-22",
      );
      expect(screen.queryByRole("note")).toBeNull();
      expect(within(bubble).getByText("Withdrawn")).toBeInTheDocument();
      expect(bubble).toHaveTextContent("no longer needs an answer.");
      expect(within(bubble).getByTitle("Sender chat")).toHaveTextContent(
        "chat-9",
      );
      expect(within(bubble).queryByTitle("Request")).toBeNull();
      expect(screen.queryByText(/withdrew/)).toBeNull();
    },
  );

  it.each([
    ["request", "Request"],
    ["reply", "Reply"],
    ["withdraw", "withdraw"],
    ["Withdrawn", "Withdrawn"],
  ])("keeps %j mail with a request id as a bubble", (kind, label) => {
    const bubble = renderMail(
      eventWithMail({ ...withdrawn, kind }, `[${kind} from iris-22] r-12`),
      `${label} from chat iris-22`,
    );
    expect(screen.queryByRole("note")).toBeNull();
    expect(within(bubble).getByText(label)).toBeInTheDocument();
    expect(within(bubble).getByTitle("Request")).toHaveTextContent("r-12");
    expect(screen.queryByText(/withdrew/)).toBeNull();
  });
});
