import { useEffect, useRef, useState } from "react";
import { useStore } from "react-redux";
import type { AppStore, RootState } from "../../app/store";
import { useAppSelector } from "../../hooks/useAppSelector";
import { getEventBusAccount } from "../../services/refact/eventBus/account";
import { useVerifiedSession } from "../Auth/AuthGate/authPermissions";
import { resolveProjectRoot } from "../Chat/currentProject";
import { sharedWorkspaceApi } from "./sharedWorkspaceApi";
import { workspaceSyncChanged } from "./sharedWorkspaceStatus";
import { createWorkspaceSync } from "./sharedWorkspaceSync";

const REFRESH_MS = 5000;
const useAppStore = useStore.withTypes<AppStore>();

function projectRoot(state: RootState) {
  const project = state.current_project;
  return resolveProjectRoot(project.projectRoot, project.workspaceRoots);
}

export function useSharedWorkspaces(ready: boolean) {
  const store = useAppStore();
  const session = useVerifiedSession();
  const web = useAppSelector(
    ({ config }) =>
      config.host === "web" &&
      config.engineServed === true &&
      config.surface !== "dashboard",
  );
  const project = useAppSelector(projectRoot);
  const mount = window.location.pathname;
  const caller =
    session?.workspaceSyncAllowed !== true ||
    session.caller.kind === "unauthenticated"
      ? null
      : session.mode === "off"
        ? "off:owner"
        : `on:${
            session.caller.kind === "owner"
              ? "owner"
              : session.caller.account.role
          }:${session.caller.account.id}`;
  const scope =
    ready && web && project && caller
      ? JSON.stringify([mount, project, caller])
      : null;
  const [loaded, setLoaded] = useState<string>();
  const sync = useRef<ReturnType<typeof createWorkspaceSync>>();
  const status = useAppSelector((state) => state.workspaceSync);
  useEffect(() => {
    if (!scope || !caller) return;
    const controller = new AbortController();
    const account = getEventBusAccount();
    const current = () =>
      !controller.signal.aborted &&
      window.location.pathname === mount &&
      getEventBusAccount() === account &&
      projectRoot(store.getState()) === project;
    const instance = createWorkspaceSync(
      store,
      sharedWorkspaceApi(mount, controller.signal, caller),
      current,
      scope,
    );
    sync.current = instance;
    void instance.refresh().then(() => {
      if (current()) setLoaded(scope);
    });
    const refresh = () => {
      if (document.visibilityState !== "hidden") void instance.refresh();
    };
    const save = () => void instance.save();
    const interval = window.setInterval(refresh, REFRESH_MS);
    window.addEventListener("focus", refresh);
    window.addEventListener("pagehide", save);
    document.addEventListener("visibilitychange", refresh);
    return () => {
      window.clearInterval(interval);
      window.removeEventListener("focus", refresh);
      window.removeEventListener("pagehide", save);
      document.removeEventListener("visibilitychange", refresh);
      instance.stop();
      controller.abort();
      sync.current = undefined;
      setLoaded(undefined);
      store.dispatch(workspaceSyncChanged({ enabled: false, savedIds: [] }));
    };
  }, [scope, store, project, mount, caller]);
  return {
    pending:
      !!scope &&
      (loaded !== scope ||
        (!status.ready &&
          (status.issue === "load" || status.issue === "denied"))),
    issue: scope && loaded === scope ? status.issue : undefined,
    volatile: status.volatile,
    canSaveCopy: status.canSaveCopy,
    saveCopy: () => void sync.current?.saveCopy(),
    recover: (discard: boolean) => void sync.current?.recover(discard),
    open: async (id: string, cancelled: () => boolean) =>
      sync.current?.open(id, cancelled) ?? false,
  };
}
