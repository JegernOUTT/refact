import { createRoot } from "react-dom/client";
import { Provider } from "react-redux";

import { setUpStore } from "../../src/app/store";
import { Theme } from "../../src/components/Theme";
import { createChatWithId } from "../../src/features/Chat/Thread/actions";
import {
  applyShellEvents,
  followAgentPaused,
  followAgentSet,
  shellChannelOpened,
} from "../../src/features/Browser/shell/browserShellSlice";
import { ProjectBrowserTabSurface } from "../../src/features/Browser/ProjectBrowserTabSurface";
import { PaneSurfaceActivityProvider } from "../../src/features/Workspace/PaneHeaderContext";
import surfacePaneStyles from "../../src/features/Workspace/SurfacePane.module.css";
import {
  insertBrowserTab,
  openTab,
  selectBrowserWindows,
  showBrowserTabForChat,
} from "../../src/features/Workspace/workspaceSlice";
import type {
  ShellEnvelope,
  ShellTabState,
} from "../../src/services/refact/browserShellEvents";
import { fakeEventBus } from "./fakeEventBus";

/*
 * Follow-the-agent fixture: the production project-browser tab surface in a
 * pane of ?width=N CSS px whose tab sits in a browser window of one chat.
 * ?state=acting      the agent acts on the shown tab, following is on
 * ?state=taken       the user took the shown tab over
 * ?state=jump        the agent moved to another tab while following is paused
 */

const params = new URLSearchParams(window.location.search);
const width = params.get("width") ?? "600";
const scenario = params.get("state") ?? "acting";
const CHAT = "fixture-chat";
const RUNTIME = "runtime-fixture";

const tabs = [
  {
    tab_id: "tab-fixture",
    url: "https://example.test/a/rather/long/path/that/fills/the/address/field?query=value",
    title: "Fixture page",
  },
  {
    tab_id: "tab-other",
    url: "https://example.test/other",
    title:
      "An unreasonably long page title that has to be cut to fit a narrow pane",
  },
];
const status = {
  project_id: "fixture",
  running: true,
  connected: true,
  runtime_id: RUNTIME,
  active_tab: tabs[0].tab_id,
  tabs: tabs.map((tab) => ({
    ...tab,
    active: tab.tab_id === tabs[0].tab_id,
    name: null,
    opened_by_chat: CHAT,
    last_chat: CHAT,
    last_used_ms: null,
  })),
};

function json(body: unknown, code = 200): Response {
  return new Response(JSON.stringify(body), {
    status: code,
    headers: { "Content-Type": "application/json" },
  });
}

const bus = fakeEventBus(status.project_id);
const realFetch = window.fetch.bind(window);
window.fetch = async (input, init) => {
  const request = input instanceof Request ? input : new Request(input, init);
  const path = new URL(request.url).pathname;
  const busReply = bus.handle(request);
  if (busReply) return busReply;
  if (path === "/v1/browser/project/resize")
    return json({ applied: true, reason: null });
  if (path === "/v1/browser/project/viewer/release")
    return new Response(null, { status: 204 });
  if (path.startsWith("/v1/")) return json({ detail: "fixture" }, 404);
  return realFetch(input, init);
};

const store = setUpStore({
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

const shellTab = (
  tab: (typeof tabs)[number],
  overrides: Partial<ShellTabState> = {},
): ShellTabState => ({
  ...tab,
  favicon_rev: null,
  loading: false,
  progress: 1,
  can_go_back: false,
  can_go_forward: false,
  security: {
    level: "secure",
    cert_checks: "on",
    mixed_content: false,
    source: "visible_state",
  },
  crashed: false,
  opener_tab_id: null,
  initiator: "agent",
  owner: { name: null, opened_by_chat: CHAT, last_chat: CHAT },
  agent_access: "shared",
  zoom: 1,
  agent: null,
  dialog: null,
  chooser: null,
  auth: null,
  ...overrides,
});

const header = (seq: number) => ({
  v: 1 as const,
  runtime_id: RUNTIME,
  epoch: 1,
  seq,
});

const activity = (
  seq: number,
  tabId: string,
  summary: string,
): ShellEnvelope => ({
  ...header(seq),
  type: "agent_activity",
  tab_id: tabId,
  chat_id: CHAT,
  root_chat_id: null,
  batch_id: "batch-fixture",
  phase: "step",
  step: { index: 1, action: "click", summary },
});

store.dispatch(createChatWithId({ id: CHAT, openTab: true, activate: true }));
store.dispatch(openTab(`chat:${CHAT}`));
store.dispatch(
  showBrowserTabForChat({
    chatId: CHAT,
    tabId: tabs[0].tab_id,
    automatic: true,
  }),
);
store.dispatch(
  insertBrowserTab({ chatId: CHAT, tabId: tabs[1].tab_id, activate: false }),
);
store.dispatch(shellChannelOpened());
store.dispatch(
  applyShellEvents([
    {
      ...header(0),
      type: "snapshot",
      tabs: [
        shellTab(tabs[0], {
          agent_access: scenario === "taken" ? "user_only" : "shared",
        }),
        shellTab(tabs[1]),
      ],
      downloads: [],
    },
    ...(scenario === "acting"
      ? [
          activity(
            1,
            tabs[0].tab_id,
            "clicking the 'Submit order' button in the checkout form",
          ),
        ]
      : []),
    ...(scenario === "jump"
      ? [activity(1, tabs[1].tab_id, "reading the pricing table")]
      : []),
  ]),
);
const leafId = selectBrowserWindows(store.getState())[0]?.leafId;
if (leafId) {
  store.dispatch(followAgentSet({ leafId, enabled: scenario !== "taken" }));
  if (scenario === "jump")
    store.dispatch(
      followAgentPaused({ leafId, until_ms: Date.now() + 60 * 60 * 1000 }),
    );
}

const root = document.getElementById("root");
if (!root) throw new Error("Browser follow fixture root is missing");
createRoot(root).render(
  <Provider store={store}>
    <Theme>
      <div
        className={`fixture-pane fixture-pane-${width}`}
        data-testid="fixture-pane"
      >
        <div className={surfacePaneStyles.surfacePane}>
          <PaneSurfaceActivityProvider active>
            <ProjectBrowserTabSurface tabId={tabs[0].tab_id} />
          </PaneSurfaceActivityProvider>
        </div>
      </div>
    </Theme>
  </Provider>,
);
