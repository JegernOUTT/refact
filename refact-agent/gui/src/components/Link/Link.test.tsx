import { PropertySymbol } from "happy-dom";
import { describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen } from "../../utils/test-utils";
import { setUpStore } from "../../app/store";
import { updateConfig } from "../../features/Config/configSlice";
import { Link } from "./Link";

describe("content anchor target", () => {
  it("leaves a primary target blank click native without invoking in-place navigation", () => {
    const store = setUpStore();
    store.dispatch(updateConfig({ host: "web" }));
    const navigate = vi.fn((event: React.MouseEvent) => event.preventDefault());
    render(
      <Link href="refact://chat/linked" target="_blank" onClick={navigate}>
        Chat
      </Link>,
      { store },
    );
    const link = screen.getByRole("link", { name: "Chat" });
    expect(link).toHaveAttribute("href", "/#/chat/linked");
    expect(link).toHaveAttribute("target", "_blank");
    expect(link).toHaveAttribute("rel", "noopener noreferrer");
    const browserWindow = (
      link as HTMLElement & { [PropertySymbol.window]: Window }
    )[PropertySymbol.window];
    const open = vi.spyOn(browserWindow, "open").mockReturnValue(null);
    try {
      expect(fireEvent.click(link)).toBe(true);
      expect(navigate).not.toHaveBeenCalled();
      expect(open).toHaveBeenCalledExactlyOnceWith(
        new URL("/#/chat/linked", window.location.href).href,
        "_blank",
        "noreferrer,noopener",
      );
    } finally {
      open.mockRestore();
    }
  });
});
