import "./shell-fixture";
import { createRoot } from "react-dom/client";
import { Provider } from "react-redux";
import { setUpStore } from "../../../src/app/store";
import { Theme } from "../../../src/components/Theme";
import { useAppSelector } from "../../../src/hooks";
import {
  applyChatEvent,
  createChatWithId,
} from "../../../src/features/Chat/Thread/actions";
import { ProjectBrowserTabSurface } from "../../../src/features/Browser/ProjectBrowserTabSurface";
import { makeBrowserTabSurfaceKey } from "../../../src/features/Workspace/surfaceKey";
import { PaneTabStrip } from "../../../src/features/Workspace/PaneTabStrip";
import {
  PaneHeaderActions,
  PaneHeaderProvider,
  PaneSurfaceActivityProvider,
} from "../../../src/features/Workspace/PaneHeaderContext";
import { useProjectBrowserAutoOpen } from "../../../src/features/Workspace/useProjectBrowserAutoOpen";
import styles from "../../../src/features/Workspace/SurfacePane.module.css";
import {
  openTab,
  selectBrowserWindows,
  showBrowserTabForChat,
} from "../../../src/features/Workspace/workspaceSlice";
import { chat, firstTab, startShellFixtureBus } from "./shell-fixture";

const store = setUpStore({
  config: {
    host: "web",
    dev: !new URLSearchParams(window.location.search).has("blob-download"),
    lspUrl: new URLSearchParams(window.location.search).has("blob-download")
      ? `http://localhost:${window.location.port}`
      : window.location.origin,
    lspPort: Number(window.location.port),
    apiKey: null,
    themeProps: { appearance: "light" },
  },
});
store.dispatch(createChatWithId({ id: chat, openTab: true, activate: true }));
store.dispatch(openTab(`chat:${chat}`));
store.dispatch(
  applyChatEvent({
    chat_id: chat,
    seq: "1",
    type: "snapshot",
    thread: {
      id: chat,
      title: "Shell fixture chat",
      model: "fixture-model",
      mode: "AGENT",
      tool_use: "agent",
      boost_reasoning: false,
      context_tokens_cap: null,
      include_project_info: true,
      is_title_generated: false,
    },
    runtime: {
      state: "idle",
      paused: false,
      error: null,
      queue_size: 0,
      pause_reasons: [],
      queued_items: [],
    },
    messages: [],
    background_agents: [],
  }),
);
store.dispatch(showBrowserTabForChat({ chatId: chat, tabId: firstTab }));
startShellFixtureBus(store);

function ShellFixture() {
  useProjectBrowserAutoOpen();
  const browserWindow = useAppSelector(selectBrowserWindows).find(
    (entry) => entry.chatId === chat,
  );
  if (!browserWindow?.activeTabId) return null;
  const leaf = {
    kind: "leaf" as const,
    id: browserWindow.leafId,
    tabIds: browserWindow.tabIds.map(makeBrowserTabSurfaceKey),
    activeTabId: makeBrowserTabSurfaceKey(browserWindow.activeTabId),
  };
  return (
    <div data-testid="fixture-pane" className="fixture-pane">
      <PaneHeaderProvider>
        <div className="fixture-header">
          <PaneTabStrip leaf={leaf} tabId={browserWindow.groupKey} />
          <PaneHeaderActions />
        </div>
        <div className={styles.surfacePane}>
          <PaneSurfaceActivityProvider active>
            <ProjectBrowserTabSurface tabId={browserWindow.activeTabId} />
          </PaneSurfaceActivityProvider>
        </div>
      </PaneHeaderProvider>
    </div>
  );
}

const root = document.getElementById("root");
if (!root) throw new Error("Missing project browser shell fixture root");
createRoot(root).render(
  <Provider store={store}>
    <Theme>
      <ShellFixture />
    </Theme>
  </Provider>,
);
