import { StrictMode } from "react";
import { type Config, updateConfig } from "../../features/Config/configSlice";
import { App } from "../../features/App";
import { reportBuddyFrontendError } from "../../features/Buddy/reportBuddyFrontendError";
import { withBuddyErrorReport } from "../../features/Buddy/withBuddyErrorReport";
import ReactDOM from "react-dom/client";
import { store } from "../../app/store";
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

function startRenderEventBus(config: Partial<Config> | undefined) {
  const { pathname, search } = window.location;
  const projectId = /^\/p\/([A-Za-z0-9_-]+)\/$/.exec(pathname)?.[1];
  if (
    !projectId ||
    config?.host !== "web" ||
    config.surface !== "workspace" ||
    !config.engineServed
  ) {
    store.dispatch(startEventBus());
    return;
  }

  // Routing may scrub the query on a later reload. The marker can suppress
  // HTTP, but only native approval can select the relay for this document.
  const bootstrap = window.refactIntellijBusBootstrapV1;
  if (typeof bootstrap !== "function") {
    if (new URLSearchParams(search).get("refact_ide_bus") !== "1")
      store.dispatch(startEventBus());
    return;
  }
  if (window.top !== window) return;
  const origin = window.location.origin;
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
    )
      store.dispatch(startEventBus(projectId));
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

  startRenderEventBus(config);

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

  withBuddyErrorReport(
    () =>
      root.render(
        <StrictMode>
          <App />
        </StrictMode>,
      ),
    {
      source: "react_root_render",
      sourceFile: "frontend/react_root_render",
      toolName: "react_root_render",
    },
  );
}
