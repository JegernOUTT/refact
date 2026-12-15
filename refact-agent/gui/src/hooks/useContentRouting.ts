import { addListener } from "@reduxjs/toolkit";
import { useEffect, useRef, useState } from "react";
import { useStore } from "react-redux";
import type { AppStore } from "../app/store";
import { change, popBackTo, push } from "../features/Pages/pagesSlice";
import { selectWorkspaceSection } from "../features/Sidebar/sidebarSlice";
import {
  openFileInFilesPanel,
  validateAbsoluteFilePath,
} from "../features/Workspace/FilesPanel/filesPanelSlice";
import { setContentCard } from "../features/Workspace/workspaceSlice";
import { getEngineEndpointIdentity } from "../services/refact/apiUrl";
import {
  buildContentRoute,
  contentRouteHref,
  contentRoutePage,
  isReservedContentHash,
  parseContentRoute,
  selectContentRoute,
  selectWorkspaceRouteId,
  workspaceRouteSelected,
  type ContentRoute,
} from "../utils/contentRoutes";
import {
  DEFAULT_WORKSPACE_ID,
  selectActiveWorkspaceId,
  switchWorkspace,
} from "../features/Workspace/namedWorkspaces";
import { selectWorkspaceSyncEnabled } from "../features/Workspace/sharedWorkspaceStatus";
import { useAppSelector } from "./useAppSelector";
import { useConfig } from "./useConfig";
import { useInternalNavigation } from "./useInternalNavigation";

const useAppStore = useStore.withTypes<AppStore>();
const ID_DISPLAY_LENGTH = 8;
const NAVIGATION_ERROR_PREFIX = "Could not open link: ";
const DEFAULT_REASON =
  "it is unavailable or cannot be opened in this workspace";
const CAPABILITY_WAIT_MS = 10_000;
const workspaceAddress = /^#\/workspace(?:$|[^a-z0-9_-])/iu;

type LinkFailure = {
  subject: string | null;
  reason: string | null;
  fromNavigation: boolean;
};

function shortId(id: string) {
  return id.length > ID_DISPLAY_LENGTH + 1
    ? `${id.slice(0, ID_DISPLAY_LENGTH)}…`
    : id;
}

function describeFailure(
  route: ContentRoute | null,
  reason: string | null,
): LinkFailure {
  if (!route) return { subject: null, reason, fromNavigation: false };
  if (route.type === "file") {
    const name = route.path.split(/[\\/]/u).filter(Boolean).at(-1);
    return {
      subject: `File ${name ?? route.path}`,
      reason,
      fromNavigation: false,
    };
  }
  if (route.type === "page")
    return { subject: `Page ${route.path}`, reason, fromNavigation: false };
  const kind = {
    chat: "Chat",
    task: "Task",
    app: "App",
    workspace: "Workspace",
  }[route.type];
  const card =
    route.type === "task" && route.cardId
      ? ` card ${shortId(route.cardId)}`
      : "";
  return {
    subject: `${kind} ${shortId(route.id)}${card}`,
    reason,
    fromNavigation: route.type === "chat" || route.type === "task",
  };
}

function navigationReason(error: string | null) {
  if (!error) return null;
  const text = error.startsWith(NAVIGATION_ERROR_PREFIX)
    ? error.slice(NAVIGATION_ERROR_PREFIX.length)
    : error;
  return text.trim().replace(/\.$/u, "") || null;
}

function formatFailure(failure: LinkFailure, navigationError: string | null) {
  if (!failure.subject)
    return "The address was not recognised as a content link.";
  const reason = navigationError ?? failure.reason ?? DEFAULT_REASON;
  return `${failure.subject} could not be opened: ${reason}.`;
}

function queryKey(segment: string) {
  const raw = segment.split("=", 1)[0].replace(/\+/gu, " ");
  try {
    return decodeURIComponent(raw);
  } catch {
    return raw;
  }
}

function addressAfterFailure(dropChat: boolean, hash: string) {
  const search = window.location.search;
  const query = dropChat
    ? search
        .replace(/^\?/u, "")
        .split("&")
        .filter((segment) => queryKey(segment) !== "chat")
        .join("&")
    : search.replace(/^\?/u, "");
  return `${window.location.pathname}${query ? `?${query}` : ""}${hash}`;
}

function navigationSource(state: ReturnType<AppStore["getState"]>) {
  return [
    state.pages.at(-1),
    state.chat.current_thread_id,
    state.workspace.activeTabId,
    selectActiveWorkspaceId(state),
    getEngineEndpointIdentity(state.config),
    JSON.stringify(state.current_project),
  ] as const;
}

function contentHistoryState(personal: boolean) {
  const state: unknown = window.history.state;
  return {
    ...(state && typeof state === "object" ? state : {}),
    refactDefault: personal,
  };
}

function readLocation() {
  const route = parseContentRoute(window.location.hash);
  if (window.location.hash) return route;
  const id = new URLSearchParams(window.location.search).get("chat");
  return id
    ? parseContentRoute(`#/chat/${encodeURIComponent(id.trim())}`)
    : null;
}

type OpenWorkspace = (id: string, cancelled: () => boolean) => Promise<boolean>;

export function useContentRouting(
  ready: boolean,
  restored: boolean,
  openWorkspace?: OpenWorkspace,
) {
  const store = useAppStore();
  const config = useConfig();
  const enabled = config.host === "web";
  const [request, setRequest] = useState(() => ({
    route: readLocation(),
    revision: 0,
    personal: false,
  }));
  const [initialTarget] = useState(
    () =>
      !isReservedContentHash(window.location.hash) &&
      Boolean(window.location.hash || readLocation()),
  );
  const [applying, setApplying] = useState(initialTarget);
  const [failure, setFailure] = useState<LinkFailure | null>(null);
  const appliedScope = useRef<string>();
  const failedRevision = useRef<number | null>(null);
  const awaitingCapability = useRef<number | null>(null);
  const stopWaiting = useRef<(() => void) | null>(null);
  const endCapabilityWait = (failed: boolean) => {
    stopWaiting.current?.();
    stopWaiting.current = null;
    if (failed && awaitingCapability.current !== null)
      failedRevision.current = awaitingCapability.current;
    awaitingCapability.current = null;
  };
  const endWait = useRef(endCapabilityWait);
  endWait.current = endCapabilityWait;
  useEffect(() => () => endWait.current(false), []);
  const [workspaceWaitExpired, setWorkspaceWaitExpired] = useState(false);
  const workspaceLoaded =
    useAppSelector(selectWorkspaceSection).status !== "loading";
  useEffect(() => {
    if (!enabled || !ready || workspaceLoaded) return;
    const timer = setTimeout(() => setWorkspaceWaitExpired(true), 8000);
    return () => clearTimeout(timer);
  }, [enabled, ready, workspaceLoaded]);
  const contentHash = useAppSelector((state) => {
    const route = selectContentRoute(state);
    return route ? buildContentRoute(route) : "";
  });
  const workspaceLoadFailed = useAppSelector(
    (state) => state.workspaceSync.issue === "load",
  );
  const activeWorkspaceId = useAppSelector(selectActiveWorkspaceId);
  const savedWorkspaceId = useAppSelector(selectWorkspaceRouteId);
  const canSaveWorkspace = useAppSelector(
    (state) => selectWorkspaceSyncEnabled(state) && !state.workspaceSync.issue,
  );
  const inWorkspace = useAppSelector(
    (state) => state.pages.at(-1)?.name === "chat",
  );
  const [workspaceIntent, setWorkspaceIntent] = useState<string | null>(null);
  const latestWorkspaceIntent = useRef<string | null>(null);
  const projectScope = useAppSelector((state) =>
    JSON.stringify(state.current_project),
  );
  const scope = `${getEngineEndpointIdentity(config)}:${projectScope}:${
    request.revision
  }`;
  const navigation = useInternalNavigation({ scope });
  const navigate = useRef(navigation.navigateWithOutcome);
  navigate.current = navigation.navigateWithOutcome;
  const openWorkspaceRef = useRef(openWorkspace);
  openWorkspaceRef.current = openWorkspace;
  const serial = useRef(Promise.resolve());
  const revision = useRef(0);
  const lastWritten = useRef("");
  const stopWorkspaceOpen = useRef<(() => void) | null>(null);
  const initialized = useRef(false);
  const suppress = useRef(initialTarget);
  const lastLocation = useRef(window.location.href);

  useEffect(() => {
    if (!enabled) return;
    return store.dispatch(
      addListener({
        actionCreator: workspaceRouteSelected,
        effect: (action, api) => {
          if (api.getState() !== store.getState()) return;
          stopWorkspaceOpen.current?.();
          latestWorkspaceIntent.current = action.payload;
          setWorkspaceIntent(action.payload);
        },
      }),
    );
  }, [enabled, store]);

  useEffect(() => {
    if (!enabled) return;
    lastLocation.current = window.location.href;
    const onLocation = (event: Event) => {
      if (lastLocation.current === window.location.href) return;
      lastLocation.current = window.location.href;
      revision.current += 1;
      endWait.current(true);
      suppress.current = true;
      setApplying(!isReservedContentHash(window.location.hash));
      const state: unknown =
        event instanceof PopStateEvent ? event.state : null;
      const personal =
        state !== null &&
        typeof state === "object" &&
        "refactDefault" in state &&
        state.refactDefault === true;
      setRequest({
        route: readLocation(),
        revision: revision.current,
        personal,
      });
    };
    window.addEventListener("popstate", onLocation);
    window.addEventListener("hashchange", onLocation);
    return () => {
      window.removeEventListener("popstate", onLocation);
      window.removeEventListener("hashchange", onLocation);
    };
  }, [enabled]);

  const canApply =
    enabled &&
    ready &&
    (request.route?.type !== "workspace" || !workspaceLoadFailed) &&
    (workspaceLoaded || workspaceWaitExpired) &&
    (initialTarget || restored);
  useEffect(() => {
    if (
      !canApply ||
      appliedScope.current === scope ||
      isReservedContentHash(window.location.hash)
    )
      return;
    appliedScope.current = undefined;
    let disposed = false;
    const targetLocation = window.location.href;
    const isCancelled = () =>
      disposed ||
      revision.current !== request.revision ||
      window.location.href !== targetLocation;
    const interrupt = new AbortController();
    suppress.current = true;
    setApplying(true);
    serial.current = serial.current.then(async () => {
      if (isCancelled()) return;
      const finish = () => {
        lastLocation.current = window.location.href;
        initialized.current = true;
        suppress.current = false;
        setApplying(false);
      };
      const filesAvailable =
        config.capabilities?.filesPanel === true ||
        store.getState().workspace.panelsForced;
      if (
        failedRevision.current === request.revision ||
        (awaitingCapability.current === request.revision && !filesAvailable)
      ) {
        finish();
        return;
      }
      const route =
        awaitingCapability.current === request.revision
          ? request.route
          : readLocation();
      const fromChatQuery =
        !window.location.hash &&
        new URLSearchParams(window.location.search).has("chat");
      endWait.current(false);
      let opened = false;
      let superseded = false;
      let reason: string | null = null;
      setFailure(null);
      const personal =
        request.personal &&
        (route ? route.type !== "workspace" : !window.location.hash);
      if (personal) {
        store.dispatch(switchWorkspace(DEFAULT_WORKSPACE_ID));
        if (store.getState().pages.at(-1)?.name !== "chat")
          store.dispatch(push({ name: "chat" }));
      }
      const focused = selectContentRoute(store.getState());
      if (route?.type === "workspace") {
        const sourcePage = store.getState().pages;
        const cancel = () => interrupt.abort();
        stopWorkspaceOpen.current = cancel;
        try {
          const open = openWorkspaceRef.current;
          if (open && contentRouteHref(route)) {
            const cancelled = () =>
              isCancelled() ||
              interrupt.signal.aborted ||
              store.getState().pages !== sourcePage;
            const interrupted = new Promise<false>((resolve) =>
              interrupt.signal.addEventListener("abort", () => resolve(false), {
                once: true,
              }),
            );
            opened = await Promise.race([
              open(route.id, cancelled),
              interrupted,
            ]);
            opened &&= selectWorkspaceRouteId(store.getState()) === route.id;
          }
        } catch {
          reason = "it could not be loaded";
        } finally {
          if (stopWorkspaceOpen.current === cancel)
            stopWorkspaceOpen.current = null;
        }
        if (isCancelled()) return;
        if (!opened && store.getState().workspaceSync.issue === "load") {
          setApplying(false);
          return;
        }
        superseded =
          !opened &&
          (interrupt.signal.aborted || store.getState().pages !== sourcePage);
        reason ??= "it is not saved or you do not have access to it";
      } else if (
        route &&
        focused &&
        buildContentRoute(route) === buildContentRoute(focused)
      )
        opened = true;
      else if (route?.type === "chat" || route?.type === "task") {
        const outcome = await navigate.current(
          `refact://${route.type}/${route.id}${
            route.type === "task" && route.cardId ? `/card/${route.cardId}` : ""
          }`,
        );
        opened = outcome === "opened";
        superseded = outcome === "superseded" || outcome === "busy";
        if (opened && route.type === "task")
          store.dispatch(
            setContentCard({ taskId: route.id, cardId: route.cardId ?? null }),
          );
      } else if (route?.type === "page") {
        const page = contentRoutePage(route.path);
        if (page) {
          store.dispatch(popBackTo({ name: "history" }));
          if (page.name !== "history") store.dispatch(push(page));
          opened = true;
        }
      } else if (route?.type === "file") {
        const path = validateAbsoluteFilePath(route.path);
        if (!path.ok) reason = "the path is not a valid absolute path";
        else if (filesAvailable) {
          store.dispatch(
            openFileInFilesPanel({ path: path.path, manual: true }),
          );
          store.dispatch(change({ name: "chat" }));
          opened = true;
        } else {
          reason = "files cannot be opened in this workspace";
          const waiting = request.revision;
          awaitingCapability.current = waiting;
          const source = navigationSource(store.getState());
          const expire = () => {
            if (awaitingCapability.current === waiting) endWait.current(true);
          };
          const unsubscribe = store.subscribe(() => {
            const latest = navigationSource(store.getState());
            if (source.some((value, index) => value !== latest[index]))
              expire();
          });
          const timer = setTimeout(expire, CAPABILITY_WAIT_MS);
          stopWaiting.current = () => {
            unsubscribe();
            clearTimeout(timer);
          };
        }
      } else if (!window.location.hash) {
        if (request.revision !== 0 && !fromChatQuery && !personal)
          store.dispatch(popBackTo({ name: "history" }));
        opened = true;
      }
      if (isCancelled()) return;
      if (!opened && awaitingCapability.current === null)
        failedRevision.current = request.revision;
      if (!opened && !superseded) {
        setFailure(describeFailure(route, reason));
      }
      const state = store.getState();
      const current = selectContentRoute(state);
      const hash = current ? buildContentRoute(current) : "";
      const savedId = selectWorkspaceRouteId(state);
      const savedHash = savedId
        ? buildContentRoute({ type: "workspace", id: savedId })
        : "";
      const canonical =
        opened && route
          ? buildContentRoute(route)
          : !opened && savedHash && lastWritten.current === savedHash
            ? savedHash
            : hash;
      if (opened) {
        const intent = route?.type === "workspace" ? route.id : null;
        latestWorkspaceIntent.current = intent;
        setWorkspaceIntent(intent);
      }
      if (!opened)
        window.history.replaceState(
          window.history.state,
          "",
          workspaceAddress.test(window.location.hash)
            ? `${window.location.pathname}${canonical}`
            : addressAfterFailure(fromChatQuery, canonical),
        );
      else if (canonical)
        window.history.replaceState(
          contentHistoryState(
            state.pages.at(-1)?.name === "chat" &&
              selectActiveWorkspaceId(state) === DEFAULT_WORKSPACE_ID,
          ),
          "",
          `${window.location.pathname}${canonical}`,
        );
      if (opened) appliedScope.current = scope;
      lastWritten.current = canonical;
      finish();
    });
    return () => {
      disposed = true;
      interrupt.abort();
    };
  }, [
    canApply,
    initialTarget,
    request,
    store,
    config.capabilities?.filesPanel,
    scope,
  ]);

  useEffect(() => {
    if (
      !enabled ||
      !ready ||
      !restored ||
      applying ||
      suppress.current ||
      !initialized.current ||
      isReservedContentHash(window.location.hash)
    )
      return;
    // The latest selection can precede its React render when Redux delivers a layout change.
    const intent = latestWorkspaceIntent.current;
    if (intent && (!inWorkspace || intent !== activeWorkspaceId))
      latestWorkspaceIntent.current = null;
    const intendedHref = latestWorkspaceIntent.current
      ? contentRouteHref({
          type: "workspace",
          id: latestWorkspaceIntent.current,
        })
      : "";
    const workspaceHref = intent === savedWorkspaceId ? intendedHref : "";
    if (intendedHref && !workspaceHref && canSaveWorkspace) return;
    const href = workspaceHref || `${window.location.pathname}${contentHash}`;
    const routeHash = workspaceHref
      ? workspaceHref.slice(window.location.pathname.length)
      : contentHash;
    if (
      !routeHash &&
      !inWorkspace &&
      !workspaceAddress.test(window.location.hash)
    )
      return;
    if (lastWritten.current === routeHash) return;
    const historyState = contentHistoryState(
      inWorkspace && activeWorkspaceId === DEFAULT_WORKSPACE_ID,
    );
    if (window.location.hash || workspaceHref)
      window.history.pushState(historyState, "", href);
    else window.history.replaceState(historyState, "", href);
    lastLocation.current = window.location.href;
    lastWritten.current = routeHash;
  }, [
    enabled,
    ready,
    restored,
    applying,
    contentHash,
    workspaceIntent,
    activeWorkspaceId,
    savedWorkspaceId,
    canSaveWorkspace,
    inWorkspace,
  ]);

  const error = failure
    ? formatFailure(
        failure,
        failure.fromNavigation ? navigationReason(navigation.error) : null,
      )
    : null;
  return {
    hasInitialTarget: enabled && initialTarget,
    pending: enabled && applying,
    error,
    dismissError: () => {
      endWait.current(true);
      setFailure(null);
    },
  };
}
