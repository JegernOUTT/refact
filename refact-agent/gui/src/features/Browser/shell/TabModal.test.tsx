import type { ReactNode } from "react";
import { describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor } from "../../../utils/test-utils";
import { TabModal } from "./TabModal";

function Surface({ open, children }: { open: boolean; children?: ReactNode }) {
  return (
    <div>
      <input aria-label="Chat composer" />
      <input aria-label="Other pane" />
      <div data-browser-shell="" data-testid="surface">
        <button type="button">Page input</button>
        <TabModal open={open} label="Page dialog">
          {children ?? (
            <>
              <button type="button">Cancel</button>
              <button type="button" data-autofocus="">
                OK
              </button>
            </>
          )}
        </TabModal>
      </div>
    </div>
  );
}

describe("TabModal", () => {
  it("renders nothing while closed, and a labelled modal inside its own surface when open", () => {
    const { rerender } = render(<Surface open={false} />);
    expect(screen.queryByRole("dialog")).toBeNull();

    rerender(<Surface open />);
    const dialog = screen.getByRole("dialog", { name: "Page dialog" });
    expect(dialog).toHaveAttribute("aria-modal", "true");
    expect(screen.getByTestId("surface")).toContainElement(dialog);
    expect(document.body.children).toHaveLength(1);
  });

  it("takes focus for the primary control while the user works in the surface, and hands it back", async () => {
    const { rerender } = render(<Surface open={false} />);
    const pageInput = screen.getByRole("button", { name: "Page input" });
    pageInput.focus();

    rerender(<Surface open />);
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "OK" })).toHaveFocus(),
    );

    rerender(<Surface open={false} />);
    await waitFor(() => expect(pageInput).toHaveFocus());
  });

  it("takes focus when nothing is focused", async () => {
    render(<Surface open />);
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "OK" })).toHaveFocus(),
    );
  });

  it("never takes focus from, or pulls it back to, a different part of the app", async () => {
    const { rerender } = render(<Surface open={false} />);
    const chat = screen.getByRole("textbox", { name: "Chat composer" });
    const other = screen.getByRole("textbox", { name: "Other pane" });
    chat.focus();

    rerender(<Surface open />);
    await screen.findByRole("dialog");
    expect(chat).toHaveFocus();

    other.focus();
    rerender(<Surface open={false} />);
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    await new Promise((resolve) => setTimeout(resolve, 10));
    expect(other).toHaveFocus();
  });

  it("does not pull focus back to a part of the app it never took focus from, even after the user worked inside the modal", async () => {
    const { rerender, user } = render(<Surface open={false} />);
    const chat = screen.getByRole("textbox", { name: "Chat composer" });
    chat.focus();

    rerender(<Surface open />);
    await screen.findByRole("dialog");
    expect(chat).toHaveFocus();

    const ok = screen.getByRole("button", { name: "OK" });
    await user.click(ok);
    expect(ok).toHaveFocus();

    rerender(<Surface open={false} />);
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    await new Promise((resolve) => setTimeout(resolve, 30));
    expect(chat).not.toHaveFocus();
  });

  it("still hands focus back to the page when the modal took it", async () => {
    const { rerender, user } = render(<Surface open={false} />);
    const pageInput = screen.getByRole("button", { name: "Page input" });
    pageInput.focus();

    rerender(<Surface open />);
    const ok = screen.getByRole("button", { name: "OK" });
    await waitFor(() => expect(ok).toHaveFocus());
    await user.click(screen.getByRole("button", { name: "Cancel" }));

    rerender(<Surface open={false} />);
    await waitFor(() => expect(pageInput).toHaveFocus());
  });

  it("keeps Tab cycling inside the modal in both directions", async () => {
    const { user } = render(<Surface open />);
    const ok = screen.getByRole("button", { name: "OK" });
    const cancel = screen.getByRole("button", { name: "Cancel" });
    await waitFor(() => expect(ok).toHaveFocus());

    await user.tab();
    expect(cancel).toHaveFocus();
    await user.tab({ shift: true });
    expect(ok).toHaveFocus();
    await user.tab({ shift: true });
    expect(cancel).toHaveFocus();
    await user.tab({ shift: true });
    expect(ok).toHaveFocus();
  });

  it("focuses the primary control without scrolling the modal's content", async () => {
    const spy = vi.spyOn(HTMLElement.prototype, "focus");
    render(<Surface open />);
    const ok = screen.getByRole("button", { name: "OK" });
    await waitFor(() => expect(ok).toHaveFocus());
    const calls = [...spy.mock.calls];
    const contexts: unknown[] = [...spy.mock.contexts];
    spy.mockRestore();

    const at = contexts.indexOf(ok);
    expect(at).toBeGreaterThanOrEqual(0);
    expect(calls[at]).toEqual([{ preventScroll: true }]);
  });

  it("selects the text of a primary text field", async () => {
    render(
      <Surface open>
        <input aria-label="Answer" defaultValue="draft" data-autofocus="" />
      </Surface>,
    );
    const field = screen.getByRole<HTMLInputElement>("textbox", {
      name: "Answer",
    });
    await waitFor(() => expect(field).toHaveFocus());
    expect([field.selectionStart, field.selectionEnd]).toEqual([0, 5]);
  });

  it("falls back to the first tabbable control when none is marked", async () => {
    render(
      <Surface open>
        <button type="button">First</button>
        <button type="button">Second</button>
      </Surface>,
    );
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "First" })).toHaveFocus(),
    );
  });

  it("swallows a press on the backdrop so focus never leaves the modal", async () => {
    render(<Surface open />);
    const ok = screen.getByRole("button", { name: "OK" });
    await waitFor(() => expect(ok).toHaveFocus());
    const backdrop = screen.getByRole("dialog").parentElement;
    expect(backdrop).not.toBeNull();
    if (!backdrop) return;

    expect(fireEvent.mouseDown(backdrop)).toBe(false);
    expect(ok).toHaveFocus();
    expect(screen.getByRole("dialog")).toBeInTheDocument();
  });
});
