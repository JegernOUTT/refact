import { StrictMode, type ReactNode } from "react";
import { LoadingState } from "../../components/ui";
import { BrowserWorkspace } from "./BrowserWorkspace";
import { type Config, updateConfig } from "../../features/Config/configSlice";
import { App } from "../../features/App";
import { reportBuddyFrontendError } from "../../features/Buddy/reportBuddyFrontendError";
import { withBuddyErrorReport } from "../../features/Buddy/withBuddyErrorReport";
import ReactDOM from "react-dom/client";
import { store } from "../../app/store";
import { setEventBusAccount } from "../../services/refact/eventBus/account";
import { startEventBus } from "../../services/refact/eventBus/store";
import "./web.css";

declare global {
  interface Window {
    refactIntellijBusBootstrapV1?: (options: {
      request: string;
      onSuccess: (projectId: string) => void;
      onFailure: () => void;
    }) => void;
    __REFACT_MESSAGE_LISTENER__?: boolean;
  }
}

function startNativeEventBus(projectId: string, onReady: () => void) {
  const bootstrap = window.refactIntellijBusBootstrapV1;
  if (typeof bootstrap !== "function" || window.top !== window) return;
  const { origin, pathname } = window.location;
  const startWhenBridgeReady = () => {
    if (
      !window.__REFACT_MESSAGE_LISTENER__ ||
      typeof window.postIntellijMessage !== "function"
    )
      return;
    window.removeEventListener(
      "refact:intellij-bridge-ready",
      startWhenBridgeReady,
    );
    if (
      window.location.origin === origin &&
      window.location.pathname === pathname
    ) {
      store.dispatch(startEventBus(projectId));
      onReady();
    }
  };
  bootstrap({
    request: "project",
    onSuccess(attachedProjectId) {
      if (attachedProjectId !== projectId) return;
      window.addEventListener(
        "refact:intellij-bridge-ready",
        startWhenBridgeReady,
      );
      startWhenBridgeReady();
    },
    onFailure: () => undefined,
  });
}

export function renderApp(element: HTMLElement, config?: Partial<Config>) {
  if (config) {
    store.dispatch(updateConfig(config));
  }

  setEventBusAccount(null);

  const root = withBuddyErrorReport(
    () =>
      ReactDOM.createRoot(element, {
        onRecoverableError(error) {
          void reportBuddyFrontendError({
            source: "react_recoverable",
            error,
            sourceFile: "frontend/react_recoverable",
            toolName: "react_recoverable",
          });
        },
      }),
    {
      source: "react_root_render",
      sourceFile: "frontend/react_root_create",
      toolName: "react_root_create",
    },
  );

  const render = (content: ReactNode) =>
    withBuddyErrorReport(
      () => root.render(<StrictMode>{content}</StrictMode>),
      {
        source: "react_root_render",
        sourceFile: "frontend/react_root_render",
        toolName: "react_root_render",
      },
    );
  const { pathname, search } = window.location;
  const projectId = /^\/p\/([A-Za-z0-9_-]+)\/$/.exec(pathname)?.[1];
  if (!config?.engineServed || (config.host ?? "web") !== "web") {
    store.dispatch(startEventBus());
    render(<App />);
  } else if (
    config.surface !== "dashboard" &&
    projectId &&
    (typeof window.refactIntellijBusBootstrapV1 === "function" ||
      new URLSearchParams(search).get("refact_ide_bus") === "1")
  ) {
    // The marker may suppress HTTP but only native approval can open the workspace.
    render(<LoadingState label="Waiting for the IDE…" variant="full" />);
    startNativeEventBus(projectId, () => render(<App />));
  } else {
    render(
      <App
        wrapWorkspace={(children) => (
          <BrowserWorkspace
            mount={pathname}
            dashboard={config.surface === "dashboard"}
          >
            {children}
          </BrowserWorkspace>
        )}
      />,
    );
  }
  return root;
}
