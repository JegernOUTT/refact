import {
  createAction,
  createSelector,
  type Middleware,
} from "@reduxjs/toolkit";
import {
  accountChanged,
  canSubscribe,
} from "../../services/refact/eventBus/account";
import type { RootState, AppDispatch } from "../../app/store";
import {
  buildApiUrl,
  getEngineEndpointIdentity,
  hasUsableEngineEndpoint,
} from "../../services/refact/apiUrl";
import { applyChatEvent, switchToThread } from "../Chat/Thread/actions";
import { selectAllThreads, selectRuntimeById } from "../Chat/Thread/selectors";
import { collectTabIds, type PaneNode } from "../ChatPanes/panesTree";
import { change } from "../Pages/pagesSlice";
import {
  selectActiveWorkspaceId,
  workspaceHasSurface,
} from "../Workspace/namedWorkspaces";
import { sharedWorkspacesReceived } from "../Workspace/sharedWorkspaceStatus";
import { isChatSurface } from "../Workspace/surfaceKey";
import {
  closeTab,
  hydrateWorkspace,
  openTab,
  pinAppToChat,
  restoreAppWorkspace,
  selectWorkspaceFocusedChatId,
  selectFocusedWorkspaceSurfaceKey,
} from "../Workspace/workspaceSlice";
import {
  appLayoutToPane,
  canonicalAppLayout,
  paneToAppLayout,
} from "./appLayout";
import {
  appBindingPending,
  appBindingRemoved,
  appViewOpened,
  openRailApp,
  retryAppWorkspaceSave,
} from "./appsSlice";
import { isAppWorkspace, type AppWorkspace } from "./appWorkspace";
import { v4 as uuidv4 } from "uuid";

export type WorkspaceSaveStatus = "saving" | "saved" | "error" | "readonly";
export const openRequestedApp = createAction<{
  appId: string;
  name: string;
  chatId?: string;
  bindingId?: string;
}>("apps/openRequestedApp");
export const workspaceSaveStatus = (
  chatId: string,
  status: WorkspaceSaveStatus,
) => ({ type: "apps/workspaceSaveStatus", payload: { chatId, status } });
type Entry = {
  desired: AppWorkspace;
  acknowledged: AppWorkspace;
  inFlight: boolean;
  localGeneration: number;
  sentGeneration?: number;
  sentWorkspace?: AppWorkspace;
  dirty: boolean;
  needsRefresh?: boolean;
  restoreLayout: boolean;
  restoredIn?: string;
  observedLayout?: string;
  timer?: ReturnType<typeof setTimeout>;
};
const stableJson = (data: unknown) =>
  JSON.stringify(data, (_key, value: unknown) =>
    typeof value === "object" && value !== null && !Array.isArray(value)
      ? Object.fromEntries(
          Object.entries(value).sort(([left], [right]) =>
            left.localeCompare(right),
          ),
        )
      : value,
  );
const layoutKey = (layout: AppWorkspace["layout"]) =>
  stableJson(canonicalAppLayout(layout));
const fingerprint = (workspace: AppWorkspace) =>
  stableJson({
    ...workspace,
    revision: 0,
    layout: canonicalAppLayout(workspace.layout),
  });

const selectChatRoots = createSelector(
  [
    (state: RootState) => state.workspace.groups,
    (state: RootState) => state.workspace.tabs,
  ],
  (groups, tabs) => {
    const roots = new Map<string, PaneNode | undefined>();
    for (const tab of tabs) {
      const root = groups[tab]?.root;
      for (const key of root ? collectTabIds(root) : [tab])
        if (isChatSurface(key)) roots.set(key.slice(5), root);
    }
    return roots;
  },
);

const focusedOwner = (state: RootState) => {
  const surface = selectFocusedWorkspaceSurfaceKey(state);
  return (
    selectWorkspaceFocusedChatId(state) ??
    (surface ? state.apps.views[surface]?.chatId : undefined)
  );
};

const projectLayout = (root: PaneNode, chatId: string, entry: Entry) =>
  paneToAppLayout(
    root,
    chatId,
    new Set(entry.desired.bindings.map((binding) => binding.binding_id)),
  );

type StoreReader = { getState: () => RootState };
const restoring = new WeakSet<StoreReader["getState"]>();
export const isRestoringAppWorkspace = (store: StoreReader) =>
  restoring.has(store.getState);

/** One latest-desired queue per store, endpoint and trajectory. Acks never restore UI. */
export const appWorkspacePersistenceMiddleware: Middleware = (api) => {
  const dispatch = api.dispatch as AppDispatch;
  const reader: StoreReader = api;
  const getState = reader.getState;
  let scope = "";
  let entries = new Map<string, Entry>();
  const catalogApps = new Map<string, Set<string>>();
  const pendingOpens = new Map<
    string,
    {
      workspaceId: string;
      chatId: string;
      intent:
        | ReturnType<typeof openRailApp>
        | ReturnType<typeof openRequestedApp>;
    }
  >();
  const reset = (force = false) => {
    const nextScope = getEngineEndpointIdentity(getState().config);
    if (!force && nextScope === scope) return;
    for (const entry of entries.values())
      if (entry.timer) clearTimeout(entry.timer);
    scope = nextScope;
    entries = new Map();
    catalogApps.clear();
    pendingOpens.clear();
  };
  const reconcile = (
    chatId: string,
    entry: Entry,
    remote: AppWorkspace,
    hasLocalEdits: boolean,
  ) => {
    const previous = entry.desired;
    const base = entry.sentWorkspace ?? entry.acknowledged;
    entry.acknowledged = remote;
    if (!hasLocalEdits) {
      if (layoutKey(previous.layout) !== layoutKey(remote.layout))
        entry.restoreLayout = true;
      entry.desired = remote;
    } else {
      // Remote records own updates and deletions; only genuinely new local
      // bindings absent from the save/base may be carried forward.
      const bindings = [
        ...remote.bindings,
        ...entry.desired.bindings.filter(
          (binding) =>
            !base.bindings.some(
              (other) => other.binding_id === binding.binding_id,
            ) &&
            !remote.bindings.some(
              (other) => other.binding_id === binding.binding_id,
            ),
        ),
      ];
      const layout =
        paneToAppLayout(
          appLayoutToPane(entry.desired.layout, chatId),
          chatId,
          new Set(bindings.map((binding) => binding.binding_id)),
        ) ?? remote.layout;
      entry.desired = { ...entry.desired, bindings, layout };
    }
    if (fingerprint(previous) !== fingerprint(entry.desired))
      entry.restoredIn = undefined;
    entry.dirty =
      hasLocalEdits && fingerprint(entry.desired) !== fingerprint(remote);
    for (const { binding_id: bindingId } of previous.bindings)
      if (!entry.desired.bindings.some((b) => b.binding_id === bindingId))
        dispatch(appBindingRemoved({ chatId, bindingId }));
    if (!entry.dirty) {
      entry.needsRefresh = false;
      if (!entry.inFlight && getState().apps.saveStatus?.[chatId] === "error")
        dispatch(workspaceSaveStatus(chatId, "saved"));
    }
    for (const binding of remote.bindings)
      if (getState().apps.pendingBindings?.[binding.binding_id])
        dispatch(
          appBindingPending({ bindingId: binding.binding_id, pending: false }),
        );
  };
  const entryFor = (chatId: string): Entry | undefined => {
    const thread = selectRuntimeById(getState(), chatId)?.thread;
    if (
      thread?.app_workspace_raw != null &&
      !isAppWorkspace(thread.app_workspace_raw)
    )
      return undefined;
    let entry = entries.get(chatId);
    const remote = thread?.app_workspace;
    if (!entry && remote) {
      entry = {
        desired: remote,
        acknowledged: remote,
        restoreLayout: true,
        dirty: false,
        inFlight: false,
        localGeneration: 0,
      };
      entries.set(chatId, entry);
    }
    if (entry && remote && remote.revision > entry.acknowledged.revision)
      reconcile(
        chatId,
        entry,
        remote,
        entry.inFlight
          ? entry.localGeneration !== entry.sentGeneration
          : entry.dirty,
      );
    return entry;
  };
  const clearTimer = (entry: Entry) => {
    if (entry.timer) clearTimeout(entry.timer);
    entry.timer = undefined;
  };
  const save = async (chatId: string, entry: Entry) => {
    clearTimer(entry);
    if (
      entry.inFlight ||
      (entry.needsRefresh ?? false) ||
      !entry.dirty ||
      !hasUsableEngineEndpoint(getState().config)
    )
      return;
    entry.inFlight = true;
    const endpoint = scope;
    const config = getState().config;
    dispatch(workspaceSaveStatus(chatId, "saving"));
    let failed = false;
    try {
      const sent = {
        ...entry.desired,
        revision: entry.acknowledged.revision,
      };
      entry.sentGeneration = entry.localGeneration;
      entry.sentWorkspace = sent;
      const response = await fetch(
        buildApiUrl(
          config,
          `/v1/chats/${encodeURIComponent(chatId)}/app-workspace`,
        ),
        {
          method: "POST",
          headers: {
            "Content-Type": "application/json",
            ...(config.apiKey
              ? { Authorization: `Bearer ${config.apiKey}` }
              : {}),
          },
          body: JSON.stringify({
            type: "set_app_workspace",
            expected_revision: sent.revision,
            workspace: sent,
            client_request_id: uuidv4(),
          }),
        },
      );
      if (scope !== endpoint || entries.get(chatId) !== entry) return;
      const result: unknown = await response.json();
      if (scope !== endpoint || entries.get(chatId) !== entry) return;
      const workspace =
        typeof result === "object" &&
        result !== null &&
        "app_workspace" in result
          ? result.app_workspace
          : undefined;
      if (!response.ok || !isAppWorkspace(workspace))
        throw new Error("Workspace save failed");
      if (workspace.revision >= entry.acknowledged.revision)
        entry.acknowledged = workspace;
      entry.dirty =
        entry.localGeneration !== entry.sentGeneration &&
        fingerprint(entry.desired) !== fingerprint(entry.acknowledged);
      if (!entry.dirty) entry.desired = entry.acknowledged;
      for (const binding of workspace.bindings)
        dispatch(
          appBindingPending({
            bindingId: binding.binding_id,
            pending: false,
          }),
        );
    } catch {
      failed = entry.dirty;
      entry.needsRefresh = failed;
    } finally {
      clearTimer(entry);
      entry.inFlight = false;
      entry.sentWorkspace = undefined;
      entry.sentGeneration = undefined;
      if (scope === endpoint && entries.get(chatId) === entry) {
        dispatch(workspaceSaveStatus(chatId, failed ? "error" : "saved"));
        if (entry.dirty && !failed) void save(chatId, entry);
      }
    }
  };
  const retry = async (chatId: string, entry: Entry) => {
    if (entry.inFlight || !hasUsableEngineEndpoint(getState().config)) return;
    clearTimer(entry);
    if (!entry.dirty) {
      entry.needsRefresh = false;
      dispatch(workspaceSaveStatus(chatId, "saved"));
      return;
    }
    entry.inFlight = true;
    const endpoint = scope;
    const config = getState().config;
    dispatch(workspaceSaveStatus(chatId, "saving"));
    let refreshed = false;
    try {
      const response = await fetch(
        buildApiUrl(config, `/v1/trajectories/${encodeURIComponent(chatId)}`),
        {
          method: "GET",
          cache: "no-store",
          headers: config.apiKey
            ? { Authorization: `Bearer ${config.apiKey}` }
            : {},
        },
      );
      const result: unknown = await response.json();
      if (scope !== endpoint || entries.get(chatId) !== entry) return;
      const rawWorkspace =
        typeof result === "object" &&
        result !== null &&
        "app_workspace" in result
          ? result.app_workspace
          : undefined;
      const workspace =
        rawWorkspace == null &&
        typeof result === "object" &&
        result !== null &&
        "id" in result &&
        result.id === chatId &&
        entry.acknowledged.revision === 0
          ? entry.acknowledged
          : rawWorkspace;
      if (!response.ok || !isAppWorkspace(workspace))
        throw new Error("Workspace refresh failed");
      if (workspace.revision >= entry.acknowledged.revision)
        reconcile(chatId, entry, workspace, entry.dirty);
      entry.dirty =
        fingerprint(entry.desired) !== fingerprint(entry.acknowledged);
      entry.needsRefresh = false;
      refreshed = true;
      if (getState().chat.open_thread_ids.includes(chatId))
        restore(chatId, entry);
    } catch {
      entry.needsRefresh = entry.dirty;
    } finally {
      entry.inFlight = false;
      if (scope === endpoint && entries.get(chatId) === entry) {
        if (refreshed && entry.dirty) void save(chatId, entry);
        else
          dispatch(
            workspaceSaveStatus(chatId, entry.dirty ? "error" : "saved"),
          );
      }
    }
  };
  const capture = (state: RootState) => {
    if (!canSubscribe("apps.views")) return;
    const workspaceId = selectActiveWorkspaceId(state);
    const roots = selectChatRoots(state);
    for (const chatId of state.chat.open_thread_ids) {
      const root = roots.get(chatId);
      if (!root) continue;
      const entry = entryFor(chatId);
      if (entry?.restoredIn !== workspaceId) continue;
      const layout = projectLayout(root, chatId, entry);
      if (!layout) continue;
      const observed = layoutKey(layout);
      if (entry.observedLayout === observed) continue;
      entry.observedLayout = observed;
      const desired = { ...entry.desired, layout };
      if (
        !isAppWorkspace(desired) ||
        fingerprint(desired) === fingerprint(entry.desired)
      )
        continue;
      entry.desired = desired;
      entry.localGeneration++;
      entry.dirty = true;
      if (entry.timer) clearTimeout(entry.timer);
      entry.timer = setTimeout(() => void save(chatId, entry), 100);
    }
  };
  const restore = (chatId: string, entry: Entry) => {
    const state = getState();
    const workspaceId = selectActiveWorkspaceId(state);
    if (entry.restoredIn === workspaceId || !selectChatRoots(state).has(chatId))
      return;
    restoring.add(getState);
    try {
      for (const binding of entry.desired.bindings)
        dispatch(
          appViewOpened({
            key: `app:${binding.binding_id}`,
            view: {
              appId: binding.app_id,
              bindingId: binding.binding_id,
              chatId,
              name: binding.app_id,
            },
          }),
        );
      const shared = state.workspace.catalog?.inactive.some(({ layout }) =>
        workspaceHasSurface(layout, `chat:${chatId}`),
      );
      // A portable layout is a one-time restore, not a template for every copy.
      const managed = catalogApps.get(workspaceId);
      const missingOnly =
        "workspaceSync" in state &&
        state.workspaceSync.enabled &&
        (!state.workspaceSync.ready ||
          managed !== undefined ||
          state.workspaceSync.savedIds.includes(workspaceId));
      if (
        !shared &&
        entry.restoreLayout &&
        (!missingOnly || canSubscribe("apps.views"))
      ) {
        const root = appLayoutToPane(entry.desired.layout, chatId);
        let leaf = root;
        while (leaf.kind === "split") leaf = leaf.children[0];
        if (
          !missingOnly ||
          !collectTabIds(root).some((key) => managed?.has(key))
        )
          dispatch(
            restoreAppWorkspace({
              chatId,
              root,
              focusedLeafId: leaf.id,
              missingOnly,
            }),
          );
      }
      const local = selectChatRoots(getState()).get(chatId);
      const layout = local && projectLayout(local, chatId, entry);
      entry.observedLayout = layout ? layoutKey(layout) : undefined;
      entry.restoreLayout = false;
      entry.restoredIn = workspaceId;
    } finally {
      restoring.delete(getState);
    }
  };
  return (next) => (action) => {
    if (accountChanged.match(action)) {
      reset(true);
      return next(action);
    }
    reset();
    const before = getState();
    if (
      sharedWorkspacesReceived.match(action) &&
      action.payload.catalogAppKeys
    ) {
      // Once the catalog has placed an app, a missing pane means it was unpinned.
      if (!before.workspaceSync.ready) catalogApps.clear();
      const live = new Set(action.payload.catalogAppKeys.map(({ id }) => id));
      for (const id of catalogApps.keys())
        if (!live.has(id)) catalogApps.delete(id);
      for (const { id, keys } of action.payload.catalogAppKeys) {
        const seen = catalogApps.get(id) ?? new Set<string>();
        for (const key of keys) seen.add(key);
        catalogApps.set(id, seen);
      }
    }
    if (switchToThread.match(action)) {
      for (const [chatId, entry] of entries) void save(chatId, entry);
    }
    const result = next(action);
    reset();
    if (restoring.has(getState)) return result;
    const state = getState();
    const workspaceId = selectActiveWorkspaceId(state);
    const switched =
      workspaceId !== selectActiveWorkspaceId(before) ||
      hydrateWorkspace.match(action) ||
      sharedWorkspacesReceived.match(action);
    const changedOpen =
      before.chat.open_thread_ids !== state.chat.open_thread_ids;
    const changedLayout =
      before.workspace.groups !== state.workspace.groups ||
      before.workspace.tabs !== state.workspace.tabs;
    if (changedOpen) {
      const open = new Set(state.chat.open_thread_ids);
      const closed = new Set(
        before.chat.open_thread_ids.filter((id) => !open.has(id)),
      );
      for (const chatId of closed) {
        const entry = entries.get(chatId);
        if (entry) {
          entry.restoredIn = undefined;
          entry.restoreLayout = true;
          void save(chatId, entry);
        }
      }
      if (closed.size)
        for (const [key, view] of Object.entries(state.apps.views))
          if (view?.chatId && closed.has(view.chatId)) dispatch(closeTab(key));
    }
    const streamDelta =
      applyChatEvent.match(action) && action.payload.type === "stream_delta";
    if (
      switched ||
      changedOpen ||
      changedLayout ||
      (!streamDelta && selectAllThreads(before) !== selectAllThreads(state)) ||
      before.config !== state.config
    ) {
      const roots = selectChatRoots(state);
      const loadingCatalog = sharedWorkspacesReceived.match(action);
      for (const chatId of state.chat.open_thread_ids) {
        if (!roots.has(chatId) && !entries.has(chatId)) continue;
        const entry = entryFor(chatId);
        if (!entry) continue;
        if (!roots.has(chatId) || switched) entry.restoredIn = undefined;
        if (loadingCatalog) entry.restoreLayout = true;
        if (
          roots.has(chatId) &&
          selectRuntimeById(state, chatId)?.snapshot_received
        )
          restore(chatId, entry);
      }
    }
    if (openRailApp.match(action) || openRequestedApp.match(action)) {
      const requested = openRequestedApp.match(action)
        ? action.payload
        : undefined;
      const focused = focusedOwner(state);
      const owner = canSubscribe("apps.views")
        ? requested
          ? requested.chatId
          : focused
        : null;
      const chatId =
        owner &&
        state.chat.open_thread_ids.includes(owner) &&
        selectChatRoots(state).has(owner)
          ? owner
          : null;
      if (requested?.chatId && (!chatId || focused !== chatId)) return result;
      let key = `app:standalone:${action.payload.appId}`;
      if (chatId) {
        const runtime = selectRuntimeById(state, chatId);
        if (!runtime?.snapshot_received) {
          pendingOpens.set(`${chatId}:${action.payload.appId}`, {
            workspaceId,
            chatId,
            intent: action,
          });
          return result;
        }
        const { thread } = runtime;
        if (
          thread.app_workspace_raw != null &&
          !isAppWorkspace(thread.app_workspace_raw)
        ) {
          dispatch(workspaceSaveStatus(chatId, "readonly"));
          return result;
        }
        let entry = entryFor(chatId);
        if (!entry) {
          const workspace: AppWorkspace = {
            schema_version: 1,
            revision: 0,
            bindings: [],
            layout: { kind: "leaf", tabs: [{ kind: "chat", ref: "self" }] },
          };
          entry = {
            desired: workspace,
            acknowledged: workspace,
            restoreLayout: false,
            inFlight: false,
            localGeneration: 0,
            dirty: false,
          };
          entries.set(chatId, entry);
        }
        entry.restoredIn = workspaceId;
        let binding = entry.desired.bindings.find(
          (binding) =>
            binding.app_id === action.payload.appId &&
            (!requested?.bindingId ||
              binding.binding_id === requested.bindingId),
        );
        if (requested?.bindingId && !binding) {
          pendingOpens.set(`${chatId}:${action.payload.appId}`, {
            workspaceId,
            chatId,
            intent: action,
          });
          return result;
        }
        if (!binding) {
          binding = {
            binding_id: uuidv4(),
            app_id: action.payload.appId,
            params: {},
            state: {},
          };
          entry.desired = {
            ...entry.desired,
            bindings: [...entry.desired.bindings, binding],
          };
          entry.localGeneration++;
          entry.dirty = true;
          dispatch(
            appBindingPending({ bindingId: binding.binding_id, pending: true }),
          );
        }
        key = `app:${binding.binding_id}`;
        dispatch(
          appViewOpened({
            key,
            view: { ...action.payload, bindingId: binding.binding_id, chatId },
          }),
        );
        dispatch(pinAppToChat({ chatId, surfaceKey: key }));
        void save(chatId, entry);
      } else {
        dispatch(appViewOpened({ key, view: action.payload }));
        dispatch(openTab(key));
      }
      dispatch(change({ name: "chat" }));
    } else if (retryAppWorkspaceSave.match(action)) {
      const entry = entries.get(action.payload);
      if (entry) void retry(action.payload, entry);
    } else if (
      changedLayout &&
      !switched &&
      typeof action === "object" &&
      action !== null &&
      "type" in action &&
      typeof action.type === "string" &&
      action.type.startsWith("workspace/") &&
      action.type !== "workspace/restoreAppWorkspace" &&
      action.type !== "workspace/reconcileWorkspace"
    )
      capture(getState());
    for (const [intentKey, { intent, chatId, workspaceId }] of pendingOpens) {
      const current = getState();
      if (
        workspaceId !== selectActiveWorkspaceId(current) ||
        !current.chat.open_thread_ids.includes(chatId) ||
        !selectChatRoots(current).has(chatId) ||
        focusedOwner(current) !== chatId
      ) {
        pendingOpens.delete(intentKey);
      } else if (
        selectRuntimeById(current, chatId)?.snapshot_received &&
        (!openRequestedApp.match(intent) ||
          !intent.payload.bindingId ||
          entryFor(chatId)?.desired.bindings.some(
            (binding) => binding.binding_id === intent.payload.bindingId,
          ))
      ) {
        pendingOpens.delete(intentKey);
        dispatch(intent);
      }
    }
    return result;
  };
};
