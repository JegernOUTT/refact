import { createRoot } from "react-dom/client";
import { Provider } from "react-redux";
import { Flex } from "@radix-ui/themes";

import { setUpStore } from "../../src/app/store";
import { Theme } from "../../src/components/Theme";
import { Toolbar } from "../../src/components/Toolbar/Toolbar";
import { createChatWithId } from "../../src/features/Chat/Thread/actions";
import { GroupSplitView } from "../../src/features/Workspace/GroupSplitView";
import {
  openTab,
  resizeGroupSplit,
  showBrowserTabForChat,
} from "../../src/features/Workspace/workspaceSlice";
import { ProjectBrowserTabSurface } from "../../src/features/Browser/ProjectBrowserTabSurface";
import { PaneSurfaceActivityProvider } from "../../src/features/Workspace/PaneHeaderContext";
import surfacePaneStyles from "../../src/features/Workspace/SurfacePane.module.css";
import { fakeEventBus, frameData } from "./fakeEventBus";

/*
 * Browser fixture: the production project-browser tab surface in a dock pane
 * of ?width=320 or ?width=600 CSS px, against a live status with one tab, a
 * shell event stream with its snapshot and navigation that succeeds.
 * With ?frames=1 the bus sends a real JPEG frame for each pane size, sized like the
 * engine would (pane size times device scale factor, capped at 2560 px).
 */

const params = new URLSearchParams(window.location.search);
const width = params.get("width") ?? "600";
const streamFrames = params.get("frames") === "1";
const rich = params.get("rich") === "1";
const docked = params.get("docked") === "1";
const fixtureChat = "toolbar-chat";
const groupKey = `chat:${fixtureChat}`;
const chatWidth = 520;
const tab = {
  tab_id: "tab-fixture",
  url: "https://example.test/a/rather/long/path/that/fills/the/address/field?query=value",
  title: "Fixture page",
  active: true,
  zoom: rich ? 1.25 : 1,
  name: null,
  opened_by_chat: null,
  last_chat: null,
  last_used_ms: null,
};
const status = {
  project_id: "fixture",
  running: true,
  connected: true,
  runtime_id: "runtime-fixture",
  active_tab: tab.tab_id,
  tabs: [tab],
};
const shellTab = {
  tab_id: tab.tab_id,
  url: tab.url,
  title: tab.title,
  favicon_rev: null,
  loading: false,
  progress: 1,
  can_go_back: false,
  can_go_forward: true,
  security: {
    level: rich ? "insecure" : "secure",
    cert_checks: "on",
    mixed_content: false,
    source: "visible_state",
  },
  crashed: false,
  opener_tab_id: null,
  initiator: "user",
  owner: { name: null, opened_by_chat: null, last_chat: null },
  agent_access: "shared",
  zoom: tab.zoom,
  agent: null,
  dialog: null,
  chooser: null,
  auth: null,
};
const shellSnapshot = {
  v: 1,
  runtime_id: status.runtime_id,
  epoch: 1,
  seq: 0,
  type: "snapshot",
  tabs: [shellTab],
  downloads: rich
    ? [
        {
          download_id: "download-fixture",
          tab_id: tab.tab_id,
          url: "https://example.test/report",
          origin: "https://example.test",
          filename: "report.txt",
          mime: "text/plain",
          total_bytes: 5,
          received_bytes: 5,
          state: "completed",
          actor: "user",
          started_ms: 1,
          finished_ms: 2,
          error: null,
          available: true,
        },
      ]
    : [],
};

function json(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "Content-Type": "application/json" },
  });
}

type Pane = { width: number; height: number; device_scale_factor: number };

const resizes: Pane[] = [];
const subscribes: unknown[] = [];
const tabOperations: unknown[] = [];
Object.assign(window, {
  __browserToolbarResizes: resizes,
  __browserToolbarSubscribes: subscribes,
  __browserToolbarTabOperations: tabOperations,
});

async function jpeg(width: number, height: number) {
  const canvas = document.createElement("canvas");
  canvas.width = width;
  canvas.height = height;
  const context = canvas.getContext("2d");
  if (!context) throw new Error("Canvas 2D is unavailable");
  context.fillStyle = "#3b6ea5";
  context.fillRect(0, 0, width, height);
  const blob = await new Promise<Blob | null>((resolve) =>
    canvas.toBlob(resolve, "image/jpeg", 0.8),
  );
  if (!blob) throw new Error("JPEG encoding failed");
  return new Uint8Array(await blob.arrayBuffer());
}

let seq = 0;
async function publishFrame() {
  const pane = resizes.at(-1);
  if (!pane || !bus.watching(tab.tab_id)) return;
  const longest = Math.max(pane.width, pane.height) * pane.device_scale_factor;
  const scale = Math.min(1, 2560 / longest);
  const width = Math.round(pane.width * pane.device_scale_factor * scale);
  const height = Math.round(pane.height * pane.device_scale_factor * scale);
  seq += 1;
  bus.frame(tab.tab_id, {
    runtime_id: status.runtime_id,
    tab_id: tab.tab_id,
    mime: "image/jpeg",
    data: frameData(await jpeg(width, height)),
    url: tab.url,
    title: tab.title,
    width,
    height,
    spatial_input: true,
    spatial_revision: `fixture-${seq}`,
    viewport: pane,
  });
  performance.mark("fixture-browser-frame-published");
}

const bus = fakeEventBus(status.project_id, {
  onFrameInterest: (tabId) => {
    subscribes.push({ tab_id: tabId });
    if (streamFrames) void publishFrame();
  },
});

function shellEvents() {
  const snapshot = `id: 0\ndata: ${JSON.stringify(shellSnapshot)}\n\n`;
  return new Response(
    new ReadableStream<Uint8Array>({
      start(controller) {
        controller.enqueue(new TextEncoder().encode(snapshot));
      },
    }),
    { headers: { "Content-Type": "text/event-stream" } },
  );
}

const realFetch = window.fetch.bind(window);
window.fetch = async (input, init) => {
  const request = input instanceof Request ? input : new Request(input, init);
  const path = new URL(request.url).pathname;
  const busReply = bus.handle(request);
  if (busReply) return busReply;
  if (path === "/v1/browser/project/resize") {
    resizes.push((await request.json()) as Pane);
    if (streamFrames) void publishFrame();
    return json({ applied: true, reason: null });
  }
  if (path === "/v1/browser/project/viewer/release")
    return new Response(null, { status: 204 });
  if (path === "/v1/browser/project/events/subscribe") return shellEvents();
  if (path === "/v1/browser/project/navigate") return json(status);
  if (path === "/v1/browser/project/tab") {
    const operation = (await request.json()) as { op?: string };
    tabOperations.push(operation);
    if (operation.op === "new") {
      const blankTab = {
        ...tab,
        tab_id: `blank-${tabOperations.length}`,
        title: "about:blank",
        url: "about:blank",
      };
      const nextStatus = {
        ...status,
        active_tab: blankTab.tab_id,
        new_tab_id: blankTab.tab_id,
        tabs: [{ ...tab, active: false }, blankTab],
      };
      bus.status(nextStatus);
      return json(nextStatus);
    }
  }
  if (path.startsWith("/v1/")) return json({ detail: "fixture" }, 404);
  return realFetch(input, init);
};

const store = setUpStore({
  ...(docked ? { pages: [{ name: "chat" }] } : {}),
  config: {
    host: "web",
    dev: true,
    lspUrl: window.location.origin,
    lspPort: Number(window.location.port),
    apiKey: null,
    themeProps: { appearance: "light" },
  },
});
bus.status(status);
bus.start(store);
if (rich || docked) {
  store.dispatch(
    createChatWithId({ id: fixtureChat, openTab: true, activate: true }),
  );
  store.dispatch(openTab(groupKey));
  store.dispatch(
    showBrowserTabForChat({ chatId: fixtureChat, tabId: tab.tab_id }),
  );
}
if (docked) {
  const split = store.getState().workspace.groups[groupKey]?.root;
  if (split?.kind !== "split") throw new Error("Missing docked browser split");
  const paneWidth = Number(width);
  const totalWidth = chatWidth + paneWidth;
  store.dispatch(
    resizeGroupSplit({
      tabId: groupKey,
      splitId: split.id,
      sizes: [chatWidth / totalWidth, paneWidth / totalWidth],
    }),
  );
}
const root = document.getElementById("root");
if (!root) throw new Error("Browser toolbar fixture root is missing");
createRoot(root).render(
  <Provider store={store}>
    <Theme>
      <div
        className={`fixture-pane fixture-pane-${width}`}
        data-testid="fixture-pane"
        style={docked ? { width: chatWidth + Number(width) } : undefined}
      >
        {docked ? (
          <Flex direction="column" width="100%" minWidth="0" minHeight="0">
            <Toolbar activeTab={{ type: "chat", id: fixtureChat }} />
            <GroupSplitView tabId={groupKey} />
          </Flex>
        ) : (
          <div className={surfacePaneStyles.surfacePane}>
            <PaneSurfaceActivityProvider active>
              <ProjectBrowserTabSurface tabId={tab.tab_id} />
            </PaneSurfaceActivityProvider>
          </div>
        )}
      </div>
    </Theme>
  </Provider>,
);
