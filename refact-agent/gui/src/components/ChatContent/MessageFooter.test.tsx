import { render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import * as collaborationModule from "../../features/Collaboration/Collaboration";
import type { MessageCollaboration } from "../../features/Collaboration/Collaboration";
import { ThemePropsContext } from "../Theme/ThemePropsContext";
import { MessageFooter, MessageWrapper } from "./MessageFooter";

const footerCss = readFileSync(
  join(process.cwd(), "src/components/ChatContent/MessageFooter.module.css"),
  "utf8",
);
const authorCss = readFileSync(
  join(process.cwd(), "src/components/ChatContent/ChatAuthor.module.css"),
  "utf8",
);

const getButton = (name: string) => screen.getByRole("button", { name });

function renderFooter() {
  return render(
    <ThemePropsContext.Provider
      value={{ host: "web", themeProps: {}, appearance: "dark" }}
    >
      <MessageFooter
        usage={{
          prompt_tokens: 3,
          completion_tokens: 11,
          cache_read_input_tokens: 10_600,
          cache_creation_input_tokens: 5_400,
          total_tokens: 16_014,
        }}
      />
    </ThemePropsContext.Provider>,
  );
}

function renderFooterWithAliases() {
  return render(
    <ThemePropsContext.Provider
      value={{ host: "web", themeProps: {}, appearance: "dark" }}
    >
      <MessageFooter
        usage={{
          prompt_tokens: 3,
          completion_tokens: 11,
          cache_read_tokens: 10_600,
          cache_creation_tokens: 5_400,
          total_tokens: 16_014,
        }}
      />
    </ThemePropsContext.Provider>,
  );
}

describe("MessageFooter", () => {
  it("shows Anthropic cache usage token details", async () => {
    renderFooter();

    expect(screen.queryByText("16.00k")).toBeNull();
    await userEvent.click(getButton("Message actions"));
    expect(screen.getByText("16.00k")).toBeVisible();

    expect(await screen.findByText("Context size")).toBeInTheDocument();
    expect(screen.getByText("Cache read")).toBeInTheDocument();
    expect(screen.getByText("10.60k")).toBeInTheDocument();
    expect(screen.getByText("Cache creation")).toBeInTheDocument();
    expect(screen.getByText("5.40k")).toBeInTheDocument();

    const themeRoot = screen.getByText("This Message").closest(".radix-themes");
    expect(themeRoot?.getAttribute("data-appearance")).toBe("dark");
  });

  it("shows cache usage token details from legacy aliases", async () => {
    renderFooterWithAliases();

    expect(screen.queryByText("16.00k")).toBeNull();
    await userEvent.click(getButton("Message actions"));
    expect(screen.getByText("16.00k")).toBeVisible();

    expect(await screen.findByText("Context size")).toBeInTheDocument();
    expect(screen.getByText("Cache read")).toBeInTheDocument();
    expect(screen.getByText("10.60k")).toBeInTheDocument();
    expect(screen.getByText("Cache creation")).toBeInTheDocument();
    expect(screen.getByText("5.40k")).toBeInTheDocument();
  });

  it("reserves a stable slot only for the first transcript row of a tool message", () => {
    expect(footerCss).toContain(":has(> .footerLaneOverlay)");
    expect(footerCss).toMatch(
      /\[data-transcript-item\]:first-child\s*>\s*\[data-transcript-row\]/u,
    );
    expect(footerCss).toMatch(
      /--rf-message-action: calc\(\s*var\(--rf-trajectory-action\) \+ var\(--rf-trajectory-tick\)\s*\)/u,
    );
    expect(footerCss).toContain(
      "var(--rf-trajectory-action) + var(--rf-trajectory-time)",
    );
    expect(footerCss).not.toMatch(/visibility\s*:\s*hidden/u);
    expect(footerCss).toContain("(hover: hover) and (pointer: fine)");
    expect(footerCss).toContain(".messageWrapper:focus-within .trigger");
  });

  it("reserves the lane on whatever comes first, a nested wrapper too", () => {
    expect(footerCss).toMatch(
      /\.messageWrapper\[data-overlaid\] > :first-child:not\(\.footerLaneOverlay\) \{\s*margin-inline-end: var\(--footer-lane\);/u,
    );
    const lanes = [
      ...footerCss.matchAll(/([^{}/]+) \{\s*--footer-lane: (.*?);/gsu),
    ].map(([, selector, value]) => [selector.trim(), value]);
    expect(lanes).toEqual([
      [".messageWrapper[data-overlaid]", "0"],
      [
        ".messageWrapper:has(> .footerLaneOverlay)",
        "var(--rf-trajectory-action, var(--rf-control-h-sm))",
      ],
      [
        ".messageWrapper:has(> .footerLaneOverlay[data-collab-direct])",
        expect.stringMatching(/^calc\(\s*3 \* /u),
      ],
    ]);
  });

  it("lets Tab reach the first action after a pointer open without Copy", async () => {
    const user = userEvent.setup();
    render(<MessageFooter onEdit={vi.fn()} />);

    await user.click(getButton("Message actions"));
    expect(screen.getByRole("dialog")).toHaveFocus();
    expect(screen.queryByRole("tooltip")).toBeNull();
    await user.tab();
    expect(getButton("Edit message")).toHaveFocus();
  });

  it.each([false, true])(
    "exposes only the trigger until a keyboard user requests the actions (overlay %s)",
    async (overlay) => {
      const user = userEvent.setup();
      render(
        <MessageWrapper>
          <MessageFooter
            messageId="m1"
            onCopy={vi.fn()}
            onBranch={vi.fn()}
            onDelete={vi.fn()}
            overlay={overlay}
          />
        </MessageWrapper>,
      );
      const trigger = getButton("Message actions");
      expect(screen.getAllByRole("button")).toEqual([trigger]);
      expect(trigger).toHaveAttribute("aria-expanded", "false");
      await user.tab();
      expect(trigger).toHaveFocus();
      await user.keyboard("{Enter}");
      expect(trigger).toHaveAttribute("aria-expanded", "true");
      expect(getButton("Copy message")).toHaveFocus();
      await user.tab();
      expect(getButton("Branch from here")).toHaveFocus();
      await user.tab();
      expect(getButton("Delete message")).toHaveFocus();
      await user.tab();
      const close = getButton("Close message actions");
      expect(close).toHaveFocus();
      const hint = screen.getByRole("tooltip", {
        name: "Close message actions",
      });
      await user.keyboard("{Escape}");
      expect(hint).not.toBeInTheDocument();
      expect(close).toHaveFocus();
      expect(trigger).toHaveAttribute("aria-expanded", "true");
      await user.keyboard("{Escape}");
      await waitFor(() => expect(trigger).toHaveFocus());
      expect(
        screen.queryByRole("group", { name: "Message actions" }),
      ).toBeNull();
    },
  );

  it("hides the trigger if no action or usage is available and binds operations to the current id", async () => {
    const user = userEvent.setup();
    const onBranch = vi.fn();
    const onDelete = vi.fn();
    const view = render(
      <MessageFooter onBranch={onBranch} onDelete={onDelete} />,
    );
    expect(screen.queryByRole("button")).toBeNull();
    view.rerender(
      <MessageFooter messageId="m1" onBranch={onBranch} onDelete={onDelete} />,
    );
    await user.click(getButton("Message actions"));
    expect(screen.queryByRole("button", { name: "Copy message" })).toBeNull();
    await user.click(getButton("Branch from here"));
    expect(onBranch).toHaveBeenCalledExactlyOnceWith("m1");
    expect(onDelete).not.toHaveBeenCalled();
    view.rerender(<MessageFooter messageId="m2" onDelete={onDelete} />);
    await user.click(getButton("Message actions"));
    expect(
      screen.queryByRole("button", { name: "Branch from here" }),
    ).toBeNull();
    await user.click(getButton("Delete message"));
    expect(onDelete).toHaveBeenCalledExactlyOnceWith("m2");
  });
});

function collaboration(
  overrides: Partial<MessageCollaboration> = {},
): MessageCollaboration {
  return {
    ready: true,
    locked: false,
    openThread: vi.fn(),
    ask: vi.fn(),
    react: vi.fn(() => Promise.resolve()),
    mine: new Set<string>(),
    ...overrides,
  };
}

describe("MessageFooter direct collaboration actions", () => {
  const collab: { value: MessageCollaboration | null } = { value: null };
  beforeEach(() => {
    // The transcript hook is replaced on its module; the footer reads it live.
    vi.spyOn(collaborationModule, "useMessageCollaboration").mockImplementation(
      () => collab.value,
    );
  });
  afterEach(() => {
    collab.value = null;
    vi.restoreAllMocks();
  });

  it("offers Reply in thread and Add reaction beside the menu without opening it", async () => {
    const user = userEvent.setup();
    const value = collaboration();
    collab.value = value;
    render(
      <MessageWrapper>
        <MessageFooter messageId="m1" onCopy={vi.fn()} />
      </MessageWrapper>,
    );
    const footer = screen.getByTestId("message-footer");
    const reply = within(footer).getByRole("button", {
      name: "Reply in thread",
    });
    const react = within(footer).getByRole("button", { name: "Add reaction" });
    const menu = within(footer).getByRole("button", {
      name: "Message actions",
    });
    expect(footer).toHaveAttribute("data-collab-direct");
    expect(within(footer).getAllByRole("button")).toEqual([reply, react, menu]);
    expect(reply).toHaveAttribute("data-collab-trigger", "");
    expect(reply).toHaveAttribute("data-collab-reply", "m1");
    expect(reply.textContent).toBe("");
    expect(reply.querySelector("svg")).toBeInTheDocument();
    expect(react).toHaveAttribute("data-collab-react", "m1");
    expect(react).toHaveAttribute("aria-haspopup", "dialog");
    expect(react).toHaveAttribute("aria-expanded", "false");
    expect(react).toBeEnabled();
    expect(screen.queryByRole("group", { name: "Message actions" })).toBeNull();

    await user.tab();
    expect(reply).toHaveFocus();
    expect(await screen.findByRole("tooltip")).toHaveTextContent(
      "Reply in thread",
    );
    await user.keyboard("{Enter}");
    await user.click(reply);
    expect(value.openThread).toHaveBeenCalledTimes(2);
    expect(value.ask).not.toHaveBeenCalled();
    expect(value.react).not.toHaveBeenCalled();
    expect(screen.queryByRole("group", { name: "Message actions" })).toBeNull();
  });

  it("reacts from the direct picker by keyboard and returns focus to its trigger", async () => {
    const user = userEvent.setup();
    const value = collaboration({ mine: new Set(["🎉"]) });
    collab.value = value;
    render(<MessageFooter messageId="m1" />);
    const react = getButton("Add reaction");
    await user.tab();
    await user.tab();
    expect(react).toHaveFocus();
    await user.keyboard("{Enter}");
    const picker = await screen.findByRole("group", { name: "Reactions" });
    expect(react).toHaveAttribute("aria-expanded", "true");
    expect(within(picker).getByRole("button", { name: "🎉" })).toHaveAttribute(
      "aria-pressed",
      "true",
    );
    const focused = document.activeElement;
    expect(focused).toBeInstanceOf(HTMLButtonElement);
    expect(picker).toContainElement(focused as HTMLButtonElement);
    await user.keyboard("{Enter}");
    expect(value.react).toHaveBeenCalledExactlyOnceWith(
      (focused as HTMLButtonElement).getAttribute("aria-label"),
    );
    await waitFor(() =>
      expect(screen.queryByRole("group", { name: "Reactions" })).toBeNull(),
    );
    expect(react).toHaveFocus();
    expect(react).toHaveAttribute("aria-expanded", "false");
    expect(value.openThread).not.toHaveBeenCalled();
  });

  it("keeps the picker open with an alert when the reaction is refused", async () => {
    const user = userEvent.setup();
    const value = collaboration({
      react: vi.fn(() => Promise.reject(new Error("Reaction refused"))),
    });
    collab.value = value;
    render(<MessageFooter messageId="m1" />);
    const react = getButton("Add reaction");
    await user.click(react);
    const picker = await screen.findByRole("group", { name: "Reactions" });
    await user.click(within(picker).getByRole("button", { name: "🎉" }));
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Reaction refused",
    );
    expect(screen.getByRole("group", { name: "Reactions" })).toBe(picker);
    await user.keyboard("{Escape}");
    await waitFor(() =>
      expect(screen.queryByRole("group", { name: "Reactions" })).toBeNull(),
    );
    expect(react).toHaveFocus();
    await user.click(react);
    await screen.findByRole("group", { name: "Reactions" });
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("disables only the reaction triggers until the snapshot is ready", async () => {
    const user = userEvent.setup();
    const value = collaboration({ ready: false });
    collab.value = value;
    render(<MessageFooter messageId="m1" />);
    const footer = screen.getByTestId("message-footer");
    const reply = within(footer).getByRole("button", {
      name: "Reply in thread",
    });
    expect(reply).toBeEnabled();
    expect(
      within(footer).getByRole("button", { name: "Add reaction" }),
    ).toBeDisabled();
    await user.click(reply);
    expect(value.openThread).toHaveBeenCalledTimes(1);

    await user.click(getButton("Message actions"));
    const group = await screen.findByRole("group", { name: "Message actions" });
    expect(
      within(group).getByRole("button", { name: "Add reaction" }),
    ).toBeDisabled();
    expect(
      within(group).getByRole("button", { name: "Reply in thread" }),
    ).toBeEnabled();
    await user.click(within(group).getByRole("button", { name: "Ask agent" }));
    expect(value.ask).toHaveBeenCalledTimes(1);
    expect(screen.queryByRole("group", { name: "Reactions" })).toBeNull();
  });

  it("keeps each collaboration action once inside Message actions", async () => {
    const user = userEvent.setup();
    const value = collaboration();
    collab.value = value;
    render(<MessageFooter messageId="m1" onCopy={vi.fn()} />);
    await user.click(getButton("Message actions"));
    const group = await screen.findByRole("group", { name: "Message actions" });
    const names = within(group)
      .getAllByRole("button")
      .map((button) => button.getAttribute("aria-label"));
    for (const name of ["Reply in thread", "Ask agent", "Add reaction"])
      expect(names.filter((label) => label === name)).toHaveLength(1);
    expect(screen.getByTestId("message-footer").contains(group)).toBe(false);
    await user.click(
      within(group).getByRole("button", { name: "Reply in thread" }),
    );
    expect(value.openThread).toHaveBeenCalledTimes(1);
  });

  it.each([
    ["a new discussion", {}, false],
    ["an existing discussion", { locked: true }, false],
    ["the tool-row overlay", {}, true],
  ] as const)(
    "names the Reply icon without a visible label for %s",
    (_case, overrides, overlay) => {
      collab.value = collaboration(overrides);
      render(<MessageFooter messageId="m1" overlay={overlay} />);
      const reply = getButton("Reply in thread");
      expect(reply.textContent).toBe("");
      expect(reply.querySelector("svg")).toBeInTheDocument();
      expect(reply).toHaveAttribute("data-collab-reply", "m1");
      expect(getButton("Add reaction")).toBeEnabled();
    },
  );

  it("sizes the lane for direct actions in every host", () => {
    expect(footerCss).toContain(
      "--rf-control-h-icon-sm: var(--rf-trajectory-action, var(--rf-control-h-sm))",
    );
    expect(footerCss).toMatch(
      /\.messageWrapper:has\(> \.footerLaneOverlay\[data-collab-direct\]\)\s*\{\s*--footer-lane: calc\(\s*3 \*/u,
    );
    expect(footerCss).toMatch(
      /--rf-message-action: calc\(\s*3 \* var\(--rf-trajectory-action\) \+ 2 \* var\(--rf-space-2xs\) \+\s*var\(--rf-trajectory-tick\)\s*\)/u,
    );
    expect(footerCss).toContain(
      ".messageWrapper [data-collab-direct] > .trigger",
    );
    expect(authorCss).toContain(
      "grid-template-columns: minmax(0, 1fr) auto minmax(var(--slot), auto);",
    );
    expect(authorCss).toMatch(
      /@container trajectory \(max-width: 300px\)\s*\{\s*\.userByline:has\(> \[data-collab-direct\]\)/u,
    );
  });
});
