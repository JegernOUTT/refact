import { fireEvent, render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { expect, it, vi } from "vitest";
import { Tooltip } from "./Tooltip";

it("lets a focused child handle Escape before the wrapper's hint", async () => {
  const user = userEvent.setup();
  const escapes: boolean[] = [];
  render(
    <div
      onKeyDown={(event) => {
        if (event.key === "Escape") {
          escapes.push(event.defaultPrevented);
          event.preventDefault();
        }
      }}
    >
      <Tooltip content="Wrapper hint">
        <span>
          <button>Child</button>
        </span>
      </Tooltip>
    </div>,
  );
  await user.tab();
  expect(screen.getByRole("button")).toHaveFocus();
  expect(screen.getByRole("tooltip")).toHaveTextContent("Wrapper hint");
  await user.keyboard("{Escape}");
  expect(escapes).toEqual([false]);
  expect(screen.getByRole("tooltip")).toHaveTextContent("Wrapper hint");
});

it("respects the trigger's veto and requests a controlled close only once", async () => {
  const user = userEvent.setup();
  const change = vi.fn();
  let veto = true;
  render(
    <Tooltip open onOpenChange={change}>
      <Tooltip.Trigger
        onKeyDown={(event) => {
          if (veto) event.preventDefault();
        }}
      >
        Details
      </Tooltip.Trigger>
      <Tooltip.Content>Hint</Tooltip.Content>
    </Tooltip>,
  );
  await user.tab();
  const button = screen.getByRole("button");
  expect(button).toHaveFocus();
  expect(screen.getByRole("tooltip")).toHaveTextContent("Hint");
  await user.keyboard("{Escape}");
  expect(change).not.toHaveBeenCalled();
  veto = false;
  expect(fireEvent.keyDown(button, { key: "Escape" })).toBe(false);
  expect(change).toHaveBeenCalledExactlyOnceWith(false);
  expect(button).toHaveFocus();
  expect(screen.getByRole("tooltip")).toHaveTextContent("Hint");
});
