import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { describe, expect, it, vi } from "vitest";
import { ThemePropsContext } from "../Theme/ThemePropsContext";
import { MessageFooter, MessageWrapper } from "./MessageFooter";

const footerCss = readFileSync(
  join(process.cwd(), "src/components/ChatContent/MessageFooter.module.css"),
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
