import { fireEvent, render, screen } from "@testing-library/react";
import { Provider } from "react-redux";
import { afterEach, describe, expect, it, vi } from "vitest";
import { setUpStore } from "../../../app/store";
import { createShellCommandBus, type ShellCommandBus } from "./shellCommands";
import { useShellShortcuts } from "./useShellShortcuts";

function Toolbar({ commands }: { commands: ShellCommandBus }) {
  const onKeyDown = useShellShortcuts(commands);
  return (
    <div onKeyDown={onKeyDown}>
      <button type="button">Reload</button>
      <textarea data-browser-page-input aria-label="Page" />
    </div>
  );
}

function renderToolbar() {
  vi.spyOn(navigator, "userAgent", "get").mockReturnValue(
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/126.0",
  );
  const commands = createShellCommandBus();
  render(
    <Provider store={setUpStore()}>
      <Toolbar commands={commands} />
    </Provider>,
  );
  return { commands, control: screen.getByRole("button", { name: "Reload" }) };
}

afterEach(() => {
  vi.restoreAllMocks();
});

describe("useShellShortcuts", () => {
  it("swallows reserved shell keys pressed in the toolbar", () => {
    const { control } = renderToolbar();
    expect(fireEvent.keyDown(control, { key: "F12", code: "F12" })).toBe(false);
    const devtools = new KeyboardEvent("keydown", {
      key: "I",
      code: "KeyI",
      ctrlKey: true,
      altKey: true,
      bubbles: true,
      cancelable: true,
    });
    Object.defineProperty(devtools, "getModifierState", {
      value: (name: string) => name === "Control" || name === "Alt",
    });
    fireEvent(control, devtools);
    expect(devtools.defaultPrevented).toBe(true);
    expect(
      fireEvent.keyDown(control, {
        key: "B",
        code: "KeyB",
        ctrlKey: true,
        shiftKey: true,
      }),
    ).toBe(false);
    expect(fireEvent.keyDown(control, { key: "F7", code: "F7" })).toBe(true);
  });

  it("leaves keys of the page input to the frame", () => {
    renderToolbar();
    expect(
      fireEvent.keyDown(screen.getByLabelText("Page"), {
        key: "F12",
        code: "F12",
      }),
    ).toBe(true);
  });
});
