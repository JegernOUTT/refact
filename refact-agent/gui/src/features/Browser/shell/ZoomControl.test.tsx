import { afterEach, describe, expect, it } from "vitest";
import { browserEventBus } from "../../../__fixtures__/browserEventBus";
import { subscribeToBus } from "../../../services/refact/eventBus/store";
import { act } from "react-dom/test-utils";
import { screen, waitFor, within } from "../../../utils/test-utils";
import {
  browserStatusInterest,
  selectProjectBrowserStatus,
} from "../browserViews";
import { createShellCommandBus } from "./shellCommands";
import { renderWithShell } from "./testUtils";
import { ZoomControl } from "./ZoomControl";

const props = { runtimeId: "runtime-a", tabId: "tab-b" };

async function mount(toolViewportOverride = false, appliedZoom?: number) {
  const commands = createShellCommandBus();
  const bus = browserEventBus({
    project_id: "test-project",
    running: true,
    connected: true,
    runtime_id: props.runtimeId,
    active_tab: props.tabId,
    tabs: [
      {
        tab_id: props.tabId,
        url: "https://zoom.example/p",
        title: "Example",
        active: true,
        ...(appliedZoom === undefined ? {} : { zoom: appliedZoom }),
      },
    ],
  });
  const result = renderWithShell(
    <ZoomControl {...props} toolViewportOverride={toolViewportOverride} />,
    { commands },
  );
  result.store.dispatch(subscribeToBus(browserStatusInterest, () => undefined));
  bus.start(result.store);
  await waitFor(() =>
    expect(selectProjectBrowserStatus(result.store.getState())).toBeDefined(),
  );
  return result;
}

afterEach(() => localStorage.clear());

describe("browser zoom control", () => {
  it("hides the 100% chip and provides zoom actions in the popover", async () => {
    const { commands, user } = await mount();
    expect(
      screen.queryByRole("button", { name: "Zoom 100%" }),
    ).not.toBeInTheDocument();
    act(() => {
      commands.dispatch("zoomIn");
    });
    await user.click(screen.getByRole("button", { name: "Zoom 110%" }));
    const panel = within(screen.getByRole("dialog"));
    await user.click(panel.getByRole("button", { name: "Zoom in" }));
    expect(panel.getByText("125%")).toBeInTheDocument();
    await user.click(panel.getByRole("button", { name: "Zoom out" }));
    expect(panel.getByText("110%")).toBeInTheDocument();
    await user.click(panel.getByRole("button", { name: "Reset" }));
    expect(panel.getByText("100%")).toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Zoom 100%" }),
    ).not.toBeInTheDocument();
  });

  it("shows applied zoom, not a remembered setting the pane cannot match", async () => {
    const { commands } = await mount(false, 1.05);
    act(() => {
      commands.dispatch("zoomIn");
      commands.dispatch("openZoom");
    });
    expect(
      screen.getByRole("button", { name: "Zoom 105%" }),
    ).toBeInTheDocument();
    const panel = within(screen.getByRole("dialog"));
    expect(panel.getByText("105%")).toBeInTheDocument();
    expect(panel.getByText(/preferred zoom: 110%/i)).toBeInTheDocument();
  });

  it("opens from the shell command without a visible chip, and explains disabled zoom", async () => {
    const { commands } = await mount(true);
    act(() => {
      expect(commands.dispatch("openZoom")).toBe(true);
    });
    const panel = within(screen.getByRole("dialog"));
    expect(panel.getByRole("button", { name: "Zoom in" })).toBeDisabled();
    expect(panel.getByRole("button", { name: "Zoom out" })).toBeDisabled();
    expect(panel.getByRole("button", { name: "Reset" })).toBeDisabled();
    expect(panel.getByText(/agent.*viewport/i)).toBeInTheDocument();
  });
});
