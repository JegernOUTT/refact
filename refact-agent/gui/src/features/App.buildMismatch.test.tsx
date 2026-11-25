import { afterEach, describe, expect, it, vi } from "vitest";
import { render, screen } from "@testing-library/react";
import { App } from "./App";
import { store } from "../app/store";
import { updateConfig } from "./Config/configSlice";

vi.mock("./Workspace/WorkspaceSurfaceRoutes", () => ({
  WorkspaceSurfaceRoutes: () => null,
}));

vi.mock("./DaemonDashboard", async () => {
  const actual =
    await vi.importActual<typeof import("./DaemonDashboard")>(
      "./DaemonDashboard",
    );
  return { ...actual, DaemonDashboardShell: () => null };
});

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
  store.dispatch(updateConfig({ surface: "workspace" }));
  vi.unstubAllGlobals();
  for (const style of stylesheets.splice(0)) style.remove();
});

describe("App build mismatch guard", () => {
  it.each(["workspace", "dashboard"] as const)(
    "shows the reload banner once on the %s surface when the stylesheet is from another build",
    (surface) => {
      store.dispatch(updateConfig({ surface }));
      vi.stubGlobal("__REFACT_GUI_BUILD_ID__", "a1b2c3");
      loadStylesheet(':root{--rf-build-id:"ffffff"}');

      render(<App />);

      expect(screen.getAllByRole("alert")).toHaveLength(1);
      expect(screen.getByRole("alert")).toHaveTextContent(MESSAGE);
    },
  );

  it("shows no banner when the stylesheet matches the bundle", () => {
    vi.stubGlobal("__REFACT_GUI_BUILD_ID__", "a1b2c3");
    loadStylesheet(':root{--rf-build-id:"a1b2c3"}');

    render(<App />);

    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });
});
