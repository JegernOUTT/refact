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

const wide = new URLSearchParams(window.location.search).has("wide");
const runtimeId = "runtime-a";
const tabId = "tab-a";
const origin = "https://example.test";
const store = setUpStore({
  config: {
    host: "web",
    dev: true,
    lspPort: Number(window.location.port),
    themeProps: { appearance: "light" },
  },
});
store.dispatch(shellChannelOpened());
store.dispatch(
  applyShellEvents([
    {
      v: 1,
      runtime_id: runtimeId,
      epoch: 1,
      seq: 0,
      type: "snapshot",
      tabs: [],
      downloads: [
        {
          download_id: "download-a",
          tab_id: tabId,
          url: `${origin}/sample.pdf`,
          origin,
          filename: "sample.pdf",
          mime: "application/pdf",
          total_bytes: 100,
          received_bytes: 100,
          state: "completed",
          actor: "user",
          started_ms: 1000,
          finished_ms: 2000,
          error: null,
          available: true,
        },
      ],
    },
  ]),
);

const root = document.getElementById("root");
if (!root) throw new Error("Browser downloads fixture root is missing");
createRoot(root).render(
  <Provider store={store}>
    <Theme>
      <div
        className={wide ? "fixture-pane fixture-pane-wide" : "fixture-pane"}
        data-testid="fixture-pane"
      >
        <BrowserShell
          runtimeId={runtimeId}
          tabId={tabId}
          url={origin}
          live
          disabled={false}
          run={() => Promise.resolve(true)}
          onError={() => undefined}
          commands={createShellCommandBus()}
        >
          <div>Page content</div>
        </BrowserShell>
      </div>
    </Theme>
  </Provider>,
);
