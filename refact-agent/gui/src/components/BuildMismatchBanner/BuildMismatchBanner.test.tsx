import { afterEach, describe, expect, it, vi } from "vitest";
import { render, screen, waitFor } from "../../utils/test-utils";
import { BuildMismatchBanner } from "./BuildMismatchBanner";

const MESSAGE =
  "The Refact UI was updated while this page was open. Reload to finish updating.";
const stylesheets: HTMLStyleElement[] = [];

function loadStylesheet(css: string) {
  const style = document.createElement("style");
  style.textContent = css;
  document.head.appendChild(style);
  stylesheets.push(style);
}

afterEach(() => {
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  for (const style of stylesheets.splice(0)) style.remove();
});

describe("BuildMismatchBanner", () => {
  it("asks for a reload when the stylesheet comes from another build", () => {
    vi.stubGlobal("__REFACT_GUI_BUILD_ID__", "a1b2c3");
    loadStylesheet(':root{--rf-build-id:"ffffff"}');

    render(<BuildMismatchBanner />);

    expect(screen.getByRole("alert")).toHaveTextContent(MESSAGE);
    expect(screen.getByRole("button", { name: "Reload" })).toBeEnabled();
  });

  it("asks for a reload when the stylesheet carries no build id", () => {
    vi.stubGlobal("__REFACT_GUI_BUILD_ID__", "a1b2c3");

    render(<BuildMismatchBanner />);

    expect(screen.getByRole("alert")).toHaveTextContent(MESSAGE);
  });

  it("renders nothing when the stylesheet matches the bundle", () => {
    vi.stubGlobal("__REFACT_GUI_BUILD_ID__", "a1b2c3");
    loadStylesheet(':root{--rf-build-id:"a1b2c3"}');

    render(<BuildMismatchBanner />);

    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Reload" }),
    ).not.toBeInTheDocument();
  });

  it("renders nothing where the check cannot apply", () => {
    render(<BuildMismatchBanner />);

    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });

  it("reloads the page from the Reload button", async () => {
    const reload = vi
      .spyOn(window.location, "reload")
      .mockImplementation(() => undefined);
    vi.stubGlobal("__REFACT_GUI_BUILD_ID__", "a1b2c3");

    const { user } = render(<BuildMismatchBanner />);
    await user.click(screen.getByRole("button", { name: "Reload" }));

    expect(reload).toHaveBeenCalledTimes(1);
  });

  it("cannot be dismissed", async () => {
    const reload = vi
      .spyOn(window.location, "reload")
      .mockImplementation(() => undefined);
    vi.stubGlobal("__REFACT_GUI_BUILD_ID__", "a1b2c3");

    const { user } = render(<BuildMismatchBanner />);
    const alert = screen.getByRole("alert");
    const closedClassName = alert.className;
    await waitFor(() => {
      expect(alert.className).not.toBe(closedClassName);
    });
    const openedClassName = alert.className;

    await user.click(alert);
    await new Promise((resolve) => setTimeout(resolve, 400));

    expect(alert.className).toBe(openedClassName);
    expect(screen.getByRole("alert")).toHaveTextContent(MESSAGE);
    expect(screen.getAllByRole("button")).toHaveLength(1);
    expect(reload).not.toHaveBeenCalled();
  });
});
