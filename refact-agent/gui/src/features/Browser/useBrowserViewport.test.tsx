import { act as testingAct } from "@testing-library/react";
import type { act as reactDomAct } from "react-dom/test-utils";
import { http, HttpResponse } from "msw";
import { afterEach, expect, it, vi } from "vitest";
import type { ProjectBrowserFrame } from "../../services/refact/browser";
import { server } from "../../utils/mockServer";
import { screen, waitFor } from "../../utils/test-utils";
import {
  browserEventBus,
  browserFrame,
  browserResourceKey,
  mockFrameDecoder,
} from "../../__fixtures__/browserEventBus";
import { useProjectBrowserProjection } from "./useProjectBrowserStatus";
import { createShellCommandBus } from "./shell/shellCommands";
import { renderWithShell } from "./shell/testUtils";
import { ZoomControl } from "./shell/ZoomControl";
import { useBrowserTabFrame } from "./useBrowserTabFrame";

const act = testingAct as typeof reactDomAct;

function BrowserViewportHarness() {
  const { status: data } = useProjectBrowserProjection();
  const view = useBrowserTabFrame("tab-b", data);
  return (
    <>
      <ZoomControl runtimeId={data?.runtime_id ?? null} tabId="tab-b" />
      <div ref={view.slot} />
      <output aria-label="Viewport input">
        {view.frameInputEnabled && view.spatialInputEnabled
          ? view.frame?.spatial_revision
          : "disabled"}
      </output>
    </>
  );
}

afterEach(() => {
  localStorage.clear();
  vi.restoreAllMocks();
});

it.each([1.1, 1.05])(
  "sends raw pane size and zoom, then accepts the transformed frame at applied zoom %s",
  async (appliedZoom) => {
    const resizes: unknown[] = [];
    let applied = 1;
    const bus = browserEventBus({
      project_id: "test-project",
      running: true,
      connected: true,
      runtime_id: "runtime-a",
      active_tab: "tab-b",
      tabs: [
        {
          tab_id: "tab-b",
          url: "https://zoom.example/",
          title: "Example",
          active: true,
        },
      ],
    });
    const publish = (
      viewport: ProjectBrowserFrame["viewport"],
      revision: string,
    ) => {
      bus.frame(
        browserFrame({ owner_epoch: 1, spatial_revision: revision, viewport }),
      );
    };
    vi.spyOn(HTMLElement.prototype, "clientWidth", "get").mockReturnValue(800);
    vi.spyOn(HTMLElement.prototype, "clientHeight", "get").mockReturnValue(400);
    mockFrameDecoder();
    server.use(
      http.post("*/v1/browser/project/resize", async ({ request }) => {
        const body: unknown = await request.json();
        resizes.push(body);
        if (
          typeof body === "object" &&
          body &&
          "zoom" in body &&
          body.zoom === 1.1
        )
          applied = appliedZoom;
        return HttpResponse.json({
          applied: true,
          zoom: applied,
          owner_epoch: 1,
        });
      }),
    );
    const commands = createShellCommandBus();
    const { store } = renderWithShell(<BrowserViewportHarness />, { commands });
    bus.start(store);
    const input = screen.getByLabelText("Viewport input");
    await waitFor(() =>
      expect(bus.has(browserResourceKey("browser.frame", "tab-b"))).toBe(true),
    );
    publish({ width: 800, height: 400, device_scale_factor: 1 }, "initial");
    await waitFor(() => expect(input).toHaveTextContent(/^initial$/));
    act(() => {
      commands.dispatch("zoomIn");
    });
    await waitFor(() => expect(resizes).toHaveLength(2));
    expect(resizes[1]).toMatchObject({
      width: 800,
      height: 400,
      device_scale_factor: 1,
      zoom: 1.1,
    });
    publish(
      {
        width: Math.round(800 / applied),
        height: Math.round(400 / applied),
        device_scale_factor: applied,
      },
      "zoomed",
    );
    await waitFor(() => expect(input).toHaveTextContent(/^zoomed$/));
    expect(resizes).toHaveLength(2);
  },
);
