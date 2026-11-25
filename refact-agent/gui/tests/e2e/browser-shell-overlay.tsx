import { createRoot } from "react-dom/client";
import { Provider } from "react-redux";

import { setUpStore } from "../../src/app/store";
import { Theme } from "../../src/components/Theme";
import { BrowserShell } from "../../src/features/Browser/shell/BrowserShell";
import {
  applyShellEvents,
  shellChannelOpened,
} from "../../src/features/Browser/shell/browserShellSlice";
import { createShellCommandBus } from "../../src/features/Browser/shell/shellCommands";
import surfaceStyles from "../../src/features/Browser/ProjectBrowserTabSurface.module.css";
import surfacePaneStyles from "../../src/features/Workspace/SurfacePane.module.css";
import type { ShellTabState } from "../../src/services/refact/browserShellEvents";

/*
 * Browser fixture: the browser shell of one live tab in a ?width=240 (or 600)
 * x 260 CSS px pane with the agent banner and a file chooser prompt showing;
 * ?notices=N adds N surface notices below them.
 */

const params = new URLSearchParams(window.location.search);
const noticeCount = Number(params.get("notices") ?? "0");
const width = params.get("width") ?? "240";

const tab: ShellTabState = {
  tab_id: "tab-1",
  url: "https://example.test/upload",
  title: "Upload",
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
  owner: { name: null, opened_by_chat: null, last_chat: null },
  agent_access: "shared",
  zoom: 1,
  agent: {
    chat_id: "chat-1",
    root_chat_id: null,
    batch_id: "batch-1",
    since_ms: 1,
    step: { index: 1, action: "click", summary: "Upload the report" },
  },
  dialog: null,
  chooser: {
    chooser_id: "chooser-1",
    mode: "single",
    accept: [],
    directory: false,
    frame_origin: "https://example.test",
    opened_ms: 1,
  },
  auth: null,
};

const requests: { path: string; body: unknown }[] = [];
Object.assign(window, { __overlayRequests: requests });

const realFetch = window.fetch.bind(window);
window.fetch = async (input, init) => {
  const request = input instanceof Request ? input : new Request(input, init);
  const path = new URL(request.url).pathname;
  if (path.startsWith("/v1/")) {
    requests.push({
      path,
      body: request.method === "POST" ? await request.json() : null,
    });
    return new Response(JSON.stringify({ ok: true }), {
      headers: { "Content-Type": "application/json" },
    });
  }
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
store.dispatch(shellChannelOpened());
store.dispatch(
  applyShellEvents([
    {
      v: 1,
      runtime_id: "runtime-a",
      epoch: 1,
      seq: 0,
      type: "snapshot",
      tabs: [tab],
      downloads: [],
    },
  ]),
);

const commands = createShellCommandBus();
Object.assign(window, { __overlayCommands: commands });

const root = document.getElementById("root");
if (!root) throw new Error("Browser shell overlay fixture root is missing");
createRoot(root).render(
  <Provider store={store}>
    <Theme>
      <div
        className={`fixture-pane fixture-pane-${width}`}
        data-testid="fixture-pane"
      >
        <div className={surfacePaneStyles.surfacePane}>
          <section className={surfaceStyles.surface} aria-label="Browser tab">
            <BrowserShell
              tabId={tab.tab_id}
              runtimeId="runtime-a"
              url={tab.url}
              live
              disabled={false}
              run={() => Promise.resolve(true)}
              onError={() => undefined}
              commands={commands}
              notices={
                <div className={surfaceStyles.feedback}>
                  {Array.from({ length: noticeCount }, (_, index) => (
                    <div
                      key={index}
                      role="status"
                      className={surfaceStyles.notice}
                    >
                      {`Fixture notice ${index + 1}`}
                    </div>
                  ))}
                </div>
              }
            >
              <div className={surfaceStyles.content}>
                <div className="fixture-page" data-testid="page" />
              </div>
            </BrowserShell>
          </section>
        </div>
      </div>
    </Theme>
  </Provider>,
);
