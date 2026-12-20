import { describe, expect, onTestFinished, test, vi } from "vitest";
import { render, screen, within } from "../../utils/test-utils";
import * as collaborationModule from "../../features/Collaboration/Collaboration";
import type { MessageCollaboration } from "../../features/Collaboration/Collaboration";
import { UserInput } from "./UserInput";
import avatarStyles from "../ui/Avatar/Avatar.module.css";
import styles from "./ChatContent.module.css";
import type { UserMessage } from "../../services/refact";

/** Collaboration actions for the rendered message, restored after the test. */
function withCollaboration(): MessageCollaboration {
  const value: MessageCollaboration = {
    ready: true,
    locked: false,
    openThread: vi.fn(),
    ask: vi.fn(),
    react: vi.fn(() => Promise.resolve()),
    mine: new Set<string>(),
  };
  const spy = vi
    .spyOn(collaborationModule, "useMessageCollaboration")
    .mockReturnValue(value);
  onTestFinished(() => spy.mockRestore());
  return value;
}

function renderUserInput(children: UserMessage["content"]) {
  return render(
    <UserInput messageId="message-id" onEdit={vi.fn()}>
      {children}
    </UserInput>,
  );
}

describe("UserInput", () => {
  test("keeps the byline in the bubble and colors the edge by nickname, not ID or casing", () => {
    const { container } = render(
      <>
        {["Alice", "alice", "Bob"].map((name, index) => (
          <UserInput
            key={name}
            author={{ id: String(index), name, at_ms: 1234 }}
          >
            Hello
          </UserInput>
        ))}
        <UserInput>Legacy</UserInput>
      </>,
    );
    const [first, same, other, legacy] = container.querySelectorAll(
      `.${styles.userInput}`,
    );
    expect(first.querySelector("bdi")).toHaveTextContent("Alice");
    expect(first.querySelector("bdi")).toHaveAttribute("title", "Alice");
    expect(first.querySelector(`.${avatarStyles.person}`)).toHaveClass(
      avatarStyles.sm,
    );
    expect(first.querySelector("time")).toHaveAttribute(
      "datetime",
      new Date(1234).toISOString(),
    );
    const tone = (bubble: Element) => bubble.getAttribute("data-author-tone");
    expect(tone(first)).toMatch(/^[0-7]$/u);
    expect(tone(same)).toBe(tone(first));
    expect(tone(other)).toMatch(/^[0-7]$/u);
    expect(tone(other)).not.toBe(tone(first));
    expect(tone(legacy)).toBeNull();
    expect(legacy.querySelector("bdi, time")).toBeNull();
  });

  test("clamps long text and expands without entering edit mode", async () => {
    const longText = Array.from(
      { length: 13 },
      (_, index) => `Line ${index + 1}`,
    ).join("\n");
    const { container, user } = renderUserInput(longText);

    const showMore = screen.getByRole("button", { name: "Show more" });
    const textBlock = container.querySelector(`.${styles.userInputText}`);

    expect(textBlock).toHaveClass(styles.userInputTextCollapsed);
    expect(showMore).toHaveAttribute("aria-expanded", "false");

    await user.click(showMore);

    expect(screen.getByRole("button", { name: "Show less" })).toHaveAttribute(
      "aria-expanded",
      "true",
    );
    expect(textBlock).not.toHaveClass(styles.userInputTextCollapsed);
    expect(screen.queryByRole("textbox")).not.toBeInTheDocument();
  });

  test("opens the editor by stable ID only for editable messages", async () => {
    const onEdit = vi.fn();
    const { user, unmount } = render(
      <UserInput messageId="historical-id" onEdit={onEdit}>
        Editable message
      </UserInput>,
    );
    await user.click(screen.getByText("Editable message"));
    await user.click(screen.getByRole("button", { name: "Message actions" }));
    expect(onEdit).toHaveBeenCalledTimes(1);
    await user.click(screen.getByRole("button", { name: "Edit message" }));
    expect(onEdit.mock.calls).toEqual([["historical-id"], ["historical-id"]]);
    expect(screen.queryByRole("textbox")).not.toBeInTheDocument();
    unmount();

    const readOnly = render(
      <UserInput onEdit={onEdit}>Read-only message</UserInput>,
    );
    await readOnly.user.click(screen.getByText("Read-only message"));
    await readOnly.user.click(
      screen.getByRole("button", { name: "Message actions" }),
    );
    expect(onEdit).toHaveBeenCalledTimes(2);
    expect(
      screen.queryByRole("button", { name: "Edit message" }),
    ).not.toBeInTheDocument();
  });

  test("selecting the author's name or timestamp does not start editing", async () => {
    const onEdit = vi.fn();
    const { user, container } = render(
      <UserInput
        author={{ id: "a", name: "Mae", at_ms: 1234 }}
        messageId="m1"
        onEdit={onEdit}
      >
        Details
      </UserInput>,
    );
    const time = container.querySelector("time");
    if (!time) throw new Error("Missing message timestamp");
    await user.click(screen.getByText("Mae"));
    await user.click(time);
    await user.click(screen.getByRole("button", { name: "Message actions" }));
    await user.click(screen.getByRole("group", { name: "Message actions" }));
    await user.click(
      screen.getByRole("button", { name: "Close message actions" }),
    );
    expect(onEdit).not.toHaveBeenCalled();
    await user.click(screen.getByText("Details"));
    expect(onEdit).toHaveBeenCalledWith("m1");
  });

  test("keeps Reply and React after the time in the identity line without starting an edit", async () => {
    const collaboration = withCollaboration();
    const onEdit = vi.fn();
    const { user, container } = render(
      <UserInput
        author={{ id: "a", name: "Mae", at_ms: 1234 }}
        messageId="m1"
        onEdit={onEdit}
      >
        Details
      </UserInput>,
    );
    const time = container.querySelector("time");
    if (!time) throw new Error("Missing message timestamp");
    const footer = screen.getByTestId("message-footer");
    const identity = time.closest("[data-message-author]")?.parentElement;
    expect(footer.parentElement).toBe(identity);
    expect(
      within(footer)
        .getAllByRole("button")
        .map((button) => button.getAttribute("aria-label")),
    ).toEqual(["Reply in thread", "Add reaction", "Message actions"]);
    const reply = within(footer).getByRole("button", {
      name: "Reply in thread",
    });
    expect(reply.textContent).toBe("");
    expect(reply.querySelector("svg")).toBeInTheDocument();
    expect(
      time.compareDocumentPosition(reply) & Node.DOCUMENT_POSITION_FOLLOWING,
    ).toBeTruthy();

    await user.click(reply);
    expect(collaboration.openThread).toHaveBeenCalledTimes(1);
    await user.click(footer);
    await user.click(
      within(footer).getByRole("button", { name: "Add reaction" }),
    );
    const picker = await screen.findByRole("group", { name: "Reactions" });
    await user.click(within(picker).getByRole("button", { name: "🎉" }));
    expect(collaboration.react).toHaveBeenCalledExactlyOnceWith("🎉");
    expect(onEdit).not.toHaveBeenCalled();
    await user.click(screen.getByText("Details"));
    expect(onEdit).toHaveBeenCalledExactlyOnceWith("m1");
  });

  test("mounts a bounded inert preview, but copies and expands the entire request", async () => {
    const text = [
      "**Intro** [details](https://example.org) ![image](/preview.png)",
      ...Array.from(
        { length: 200 },
        (_, i) => `**${i}** ${"words ".repeat(20)}`,
      ),
      "**Last block**",
    ].join("\n\n");
    const { container, user } = renderUserInput(text);
    const body = container.querySelector(`.${styles.userInputText}`);
    const more = screen.getByRole("button", { name: "Show more" });
    expect(more).toHaveAttribute("data-message-preview", "bounded");
    expect(body?.querySelector("strong")).toHaveTextContent("Intro");
    expect(body?.querySelector("a, img")).toBeNull();
    expect(body?.textContent?.length).toBeLessThan(4096);
    expect(body).not.toHaveTextContent("Last block");

    const copy = vi
      .spyOn(navigator.clipboard, "writeText")
      .mockResolvedValue(undefined);
    try {
      await user.click(screen.getByRole("button", { name: "Message actions" }));
      await user.click(screen.getByRole("button", { name: "Copy message" }));
      expect(copy).toHaveBeenCalledExactlyOnceWith(text);
    } finally {
      copy.mockRestore();
    }

    await user.click(more);
    expect(body?.querySelectorAll("strong")).toHaveLength(202);
    expect(body).toHaveTextContent("Last block");
    expect(more).not.toHaveAttribute("data-message-preview");
    await user.click(screen.getByRole("button", { name: "Show less" }));
    expect(body).not.toHaveTextContent("Last block");
  });

  test.each([
    "```html\n<img src='/never-load'>",
    "[report](https://example.org/",
  ])(
    "keeps an unfinished %s prefix literal and avoids splitting a surrogate pair",
    (opening) => {
      const beforeEmoji = opening.padEnd(3071, "x");
      const { container } = renderUserInput(
        beforeEmoji + "😀" + "x".repeat(20000),
      );
      const body = container.querySelector(`.${styles.userInputText}`);
      expect(body?.textContent).toBe(beforeEmoji);
      expect(body?.querySelector("iframe, pre, a, img")).toBeNull();
    },
  );

  test("does not render an expand toggle for short text", () => {
    renderUserInput("A short user message.");

    expect(
      screen.queryByRole("button", { name: /show more/i }),
    ).not.toBeInTheDocument();
    expect(screen.getByText("A short user message.")).toBeInTheDocument();
  });

  test("keeps images outside the clamp behavior", () => {
    const imageUrl = "data:image/png;base64,abc123";
    const content: UserMessage["content"] = [
      { type: "text", text: "A short text with an image" },
      { type: "image_url", image_url: { url: imageUrl } },
    ];
    const { container } = renderUserInput(content);

    expect(
      screen.queryByRole("button", { name: /show more/i }),
    ).not.toBeInTheDocument();
    expect(
      container.querySelector(`img[src="${imageUrl}"]`),
    ).toBeInTheDocument();
  });

  test("keeps compressed messages on the Reveal path", () => {
    renderUserInput(`🗜️ ${"compressed ".repeat(120)}`);

    expect(screen.getByText("Click for more")).toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: /show more/i }),
    ).not.toBeInTheDocument();
  });
});
