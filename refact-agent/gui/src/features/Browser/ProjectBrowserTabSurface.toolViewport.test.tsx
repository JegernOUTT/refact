import { http, HttpResponse } from "msw";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  browserEventBus,
  browserFrame,
  browserResourceKey,
  mockFrameDecoder,
} from "../../__fixtures__/browserEventBus";
import { server } from "../../utils/mockServer";
import { render, screen, waitFor } from "../../utils/test-utils";
import { PaneSurfaceActivityProvider } from "../Workspace/PaneHeaderContext";
import { ProjectBrowserTabSurface } from "./ProjectBrowserTabSurface";

const GENERIC =
  "Browser geometry is not yet verified. Clicking and scrolling are unavailable for this frame.";
const AGENT_VIEWPORT =
  "The agent set this tab's viewport; clicks are mapped to it once this frame is verified.";
const INDICATOR =
  "The agent set this tab's viewport; the pane follows it until the agent resets it";
const AGENT_VIEW = { width: 703, height: 517, device_scale_factor: 1 };

const tab = (tabId: string, override: boolean) => ({
  tab_id: tabId,
  url: `https://example.test/${tabId}`,
  title: tabId,
  active: false,
  name: null,
  opened_by_chat: null,
  last_chat: null,
  last_used_ms: null,
  tool_viewport_override: override,
});

function engine(override: boolean) {
  const bus = browserEventBus({
    project_id: "test-project",
    running: true,
    connected: true,
    runtime_id: "runtime-a",
    active_tab: "tab-a",
    tabs: [tab("tab-a", false), tab("tab-b", override)],
  });
  server.use(
    http.post("*/v1/browser/project/resize", () =>
      HttpResponse.json(
        override
          ? { applied: false, reason: "tool_viewport_override_active" }
          : { applied: true, reason: null },
      ),
    ),
  );
  return bus;
}

const sink = () => screen.getByRole("textbox", { name: "Browser page input" });

beforeEach(() => {
  mockFrameDecoder();
  Object.defineProperty(HTMLElement.prototype, "clientWidth", {
    configurable: true,
    get: () => 800,
  });
  Object.defineProperty(HTMLElement.prototype, "clientHeight", {
    configurable: true,
    get: () => 400,
  });
});

afterEach(() => {
  Reflect.deleteProperty(HTMLElement.prototype, "clientWidth");
  Reflect.deleteProperty(HTMLElement.prototype, "clientHeight");
  vi.restoreAllMocks();
});

describe("Project browser notice under an agent viewport", () => {
  it("names the agent viewport while its frame is not yet verified, and clears once it is", async () => {
    const bus = engine(true);
    const { store } = render(
      <PaneSurfaceActivityProvider active>
        <ProjectBrowserTabSurface tabId="tab-b" />
      </PaneSurfaceActivityProvider>,
    );
    bus.start(store);
    await screen.findByText(INDICATOR);
    await waitFor(() =>
      expect(bus.has(browserResourceKey("browser.frame", "tab-b"))).toBe(true),
    );
    bus.frame(
      browserFrame({
        spatial_input: false,
        spatial_revision: "",
        viewport: AGENT_VIEW,
      }),
    );
    expect(await screen.findByText(AGENT_VIEWPORT)).toBeVisible();
    expect(screen.queryByText(GENERIC)).not.toBeInTheDocument();
    expect(sink()).toHaveAccessibleDescription(AGENT_VIEWPORT);

    bus.frame(browserFrame({ spatial_revision: "8", viewport: AGENT_VIEW }));
    await waitFor(() =>
      expect(screen.queryByText(AGENT_VIEWPORT)).not.toBeInTheDocument(),
    );
    expect(screen.queryByText(GENERIC)).not.toBeInTheDocument();
    expect(screen.getByText(INDICATOR)).toBeVisible();
  });

  it("keeps the generic notice for an unverified frame without an agent viewport", async () => {
    const bus = engine(false);
    const { store } = render(
      <PaneSurfaceActivityProvider active>
        <ProjectBrowserTabSurface tabId="tab-b" />
      </PaneSurfaceActivityProvider>,
    );
    bus.start(store);
    await waitFor(() =>
      expect(bus.has(browserResourceKey("browser.frame", "tab-b"))).toBe(true),
    );
    bus.frame(
      browserFrame({
        spatial_input: false,
        spatial_revision: "",
        viewport: { width: 800, height: 400, device_scale_factor: 1 },
      }),
    );
    expect(await screen.findByText(GENERIC)).toBeVisible();
    expect(screen.queryByText(AGENT_VIEWPORT)).not.toBeInTheDocument();
    expect(screen.queryByText(INDICATOR)).not.toBeInTheDocument();
  });
});
