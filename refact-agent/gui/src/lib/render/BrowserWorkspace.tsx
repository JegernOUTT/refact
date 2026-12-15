import {
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  type ReactNode,
} from "react";
import { store } from "../../app/store";
import { ScrollArea } from "../../components/ScrollArea";
import { Button, ErrorState, LoadingState } from "../../components/ui";
import { AuthGate } from "../../features/Auth/AuthGate";
import { PublicShareRoutes } from "../../features/Sharing/PublicShareRoutes";
import {
  provideUsersNavigation,
  type UsersNavigationContext,
} from "../../features/Users/AccountNavigation";
import { UsersWorkspace } from "../../features/Users/UsersWorkspace";
import { useAppSelector } from "../../hooks/useAppSelector";
import type { VerifiedWhoami } from "../../services/refact/authApi";
import { loadInvite, loadReset } from "../../services/refact/authLinkApi";
import {
  accountChanged,
  setEventBusAccount,
} from "../../services/refact/eventBus/account";
import {
  busBindingReset,
  startEventBus,
  stopEventBus,
} from "../../services/refact/eventBus/store";
import { setLocalOnlyWorkspaceIdentity } from "../../utils/chatUiPersistence";

function pauseBus() {
  if (store.getState().eventBus.status !== "idle") {
    store.dispatch(stopEventBus());
  }
}

const browserSession = {
  pauseBus,
  discardWorkspace: () => store.dispatch(accountChanged()),
  watchReconnect(recheck: () => void) {
    // Observe this synchronously: a reconnect can start delivering again
    // before a React effect sees the new status. Only intercept a previously
    // admitted stream, so ordinary cold-start backoff remains in the client.
    let admitted = store.getState().eventBus.status === "connected";
    return store.subscribe(() => {
      const { status } = store.getState().eventBus;
      if (status === "connected") admitted = true;
      else if (status === "idle" || status === "connecting") admitted = false;
      else if (status === "reconnecting" && admitted) {
        admitted = false;
        recheck();
      }
    });
  },
};

function usersNavigation(
  { project, session }: VerifiedWhoami,
  mount: string,
  onDisabled: () => void,
): UsersNavigationContext | null {
  if (!project?.projectId) return null;
  const { projectId, setupAllowed, resumeAllowed } = project;
  const setupIdentity = JSON.stringify([
    mount,
    projectId,
    session.mode,
    setupAllowed,
    resumeAllowed,
  ]);
  return {
    projectId,
    mount,
    setupIdentity,
    onDisabled,
    availability:
      setupAllowed || resumeAllowed
        ? {
            status: "available",
            setupIdentity,
            mount,
            ...(resumeAllowed && { resume: true }),
          }
        : { status: "unavailable" },
  };
}

function ReloadWorkspace() {
  const requested = useRef(false);
  useLayoutEffect(() => {
    if (requested.current) return;
    requested.current = true;
    store.dispatch(accountChanged());
    window.location.reload();
  }, []);
  return <LoadingState label="Reloading Refact…" variant="full" />;
}

function VerifiedWorkspace({
  children,
  verified,
  onInvalidated,
  dashboard,
  identity,
  onStarted,
  mount,
  busPaused,
}: {
  children: ReactNode;
  verified: VerifiedWhoami;
  onInvalidated: () => void;
  dashboard: boolean;
  identity: string;
  onStarted: (identity: string) => void;
  mount: string;
  busPaused: boolean;
}) {
  const [started, setStarted] = useState(false);
  const activated = useRef(false);
  const pendingStart = useRef<() => void>();
  const { caller } = verified.session;
  const accountId = caller.kind === "account" ? caller.account.id : undefined;
  const role = caller.kind === "account" ? caller.account.role : undefined;
  const unauthorized = useAppSelector(
    ({ eventBus }) =>
      eventBus.status === "failed" && eventBus.error?.code === "unauthorized",
  );
  useLayoutEffect(() => {
    if (unauthorized) onInvalidated();
  }, [unauthorized, onInvalidated]);

  useLayoutEffect(
    () => () => {
      if (!activated.current) return;
      activated.current = false;
      pauseBus();
      store.dispatch(busBindingReset());
      setEventBusAccount(null);
    },
    [identity, mount],
  );

  useLayoutEffect(() => {
    if (busPaused) return;
    pendingStart.current = () => {
      if (window.location.pathname !== mount) return;
      if (activated.current && store.getState().eventBus.status !== "idle")
        return;
      activated.current = true;
      setLocalOnlyWorkspaceIdentity(
        !dashboard && verified.session.workspaceSyncAllowed !== true
          ? identity
          : null,
      );
      setEventBusAccount(accountId && role ? { id: accountId, role } : null);
      store.dispatch(startEventBus());
      onStarted(identity);
      setStarted(true);
    };
    return () => {
      pendingStart.current = undefined;
    };
  }, [
    accountId,
    busPaused,
    dashboard,
    identity,
    mount,
    onStarted,
    role,
    verified,
  ]);

  // React can yield after layout, before StrictMode replays the mount. Queue
  // the open from the passive flush, but cancel synchronously in layout above.
  useEffect(() => {
    const start = pendingStart.current;
    if (!start) return;
    queueMicrotask(() => {
      if (pendingStart.current !== start) return;
      pendingStart.current = undefined;
      start();
    });
  });

  if (!started) return null;
  return provideUsersNavigation(
    dashboard ? null : usersNavigation(verified, mount, onInvalidated),
    children,
  );
}

export function BrowserWorkspace({
  children,
  mount,
  dashboard,
}: {
  children: ReactNode;
  mount: string;
  dashboard: boolean;
}) {
  const [bound, setBound] = useState<string>();
  const [invalidated, setInvalidated] = useState(false);
  // Keep the document scoped during sign-in, public views and reload teardown.
  useLayoutEffect(() => () => setLocalOnlyWorkspaceIdentity(null), []);
  return (
    <PublicShareRoutes>
      <AuthGate
        loadInvite={loadInvite}
        loadReset={loadReset}
        recheckAfterLink
        browserSession={browserSession}
      >
        {(verified, revalidate, busPaused) => {
          const { caller, mode } = verified.session;
          if (caller.kind === "unauthenticated") return null;
          const identity = JSON.stringify([
            verified.project?.projectId,
            verified.session.workspaceSyncAllowed === true,
            mode,
            caller.kind,
            caller.account?.id,
            caller.account?.role,
          ]);
          // The daemon prefix and the store's caches belong to one document.
          if (
            mount !== window.location.pathname ||
            (bound !== undefined && bound !== identity)
          )
            return <ReloadWorkspace />;
          if (
            dashboard &&
            caller.kind === "account" &&
            caller.account.role === "user"
          )
            return children;
          if (invalidated) {
            const setup =
              mode === "off" && !dashboard && mount !== "/"
                ? usersNavigation(verified, mount, revalidate)
                : null;
            if (setup?.availability.status === "available")
              return (
                <ScrollArea asChild scrollbars="vertical">
                  <main>
                    <Button
                      variant="soft"
                      onClick={() => window.location.reload()}
                    >
                      Reload workspace
                    </Button>
                    <UsersWorkspace {...setup} session={verified.session} />
                  </main>
                </ScrollArea>
              );
            return (
              <ErrorState
                title="Workspace access could not be verified"
                retry={
                  <Button onClick={() => window.location.reload()}>
                    Reload
                  </Button>
                }
                variant="full"
              />
            );
          }
          return (
            <VerifiedWorkspace
              verified={verified}
              dashboard={dashboard}
              mount={mount}
              identity={identity}
              busPaused={busPaused}
              onStarted={setBound}
              onInvalidated={() => {
                if (revalidate()) setInvalidated(true);
              }}
            >
              {children}
            </VerifiedWorkspace>
          );
        }}
      </AuthGate>
    </PublicShareRoutes>
  );
}
