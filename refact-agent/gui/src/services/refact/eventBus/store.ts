import {
  createAction,
  createSlice,
  type Middleware,
  type PayloadAction,
  type ThunkAction,
  type UnknownAction,
} from "@reduxjs/toolkit";
import { useCallback, useEffect, useMemo, useRef } from "react";
import { useDispatch, useSelector } from "react-redux";
import type { AppDispatch, RootState } from "../../../app/store";
import {
  resolveProjectRoot,
  setCurrentProjectInfo,
} from "../../../features/Chat/currentProject";
import {
  agentRosterAuthorityLost,
  agentRosterConsumerReleased,
} from "../../../features/AgentsPanel/agentsPanelSlice";
import { reducer as configReducer } from "../../../features/Config/configSlice";
import { isRecord } from "../../../utils/isRecord";
import { buildApiUrl, hasUsableEngineEndpoint } from "../apiUrl";
import {
  cacheBusProjection,
  EventBusClient,
  isReviewProjection,
  type BusError,
  type BusStatus,
} from "./client";
import {
  BusProtocolError,
  MAX_TOPICS,
  MAX_CONTROL_BYTES,
  isTopic,
  scopeMatchesTopic,
  topicKeyId,
  type Identity,
  type ProjectionFrame,
  type ScopeSelectors,
  type TopicKey,
} from "./protocol";
import { fetchBusTransport, ideBusTransport } from "./transport";
import {
  accountChanged,
  accountScopedTopics,
  canSubscribe,
  chatAccessDenied,
  getEventBusAccount,
  taskAccessDenied,
  watchEventBusAccount,
} from "./account";

export type { ProjectionFrame } from "./protocol";
export type ProjectInterest = {
  topic: string;
  project_id?: string;
} & ScopeSelectors;
type Projection = {
  frame?: ProjectionFrame;
  error?: BusError;
  ready?: boolean;
  refreshing?: boolean;
};
type BusState = {
  status: BusStatus;
  localDaemon?: boolean;
  identity?: Identity;
  error?: BusError;
  byKey: Record<string, Projection | undefined>;
};

export const startEventBus = createAction(
  "eventBus/start",
  (nativeProjectId?: string) => ({ payload: nativeProjectId }),
);
export const stopEventBus = createAction("eventBus/stop");
export const requestBusTopicReset = createAction<ProjectInterest>(
  "eventBus/requestReset",
);

export const eventBusSlice = createSlice({
  name: "eventBus",
  initialState: { status: "idle", byKey: {} } as BusState,
  reducers: {
    statusChanged(
      state,
      action: PayloadAction<{
        status: BusStatus;
        error?: BusError;
        localDaemon?: boolean;
        requireFreshChat?: boolean;
      }>,
    ) {
      state.status = action.payload.status;
      if (action.payload.localDaemon) state.localDaemon = true;
      else delete state.localDaemon;
      if (action.payload.status !== "reconnecting" || action.payload.error) {
        state.error = action.payload.error;
      }
    },
    helloReceived(state, action: PayloadAction<Identity>) {
      state.identity = action.payload;
    },
    projectionReceived(
      state,
      action: PayloadAction<{ id: string; projection: Projection }>,
    ) {
      state.byKey[action.payload.id] = action.payload.projection;
    },
    topicInvalidated(state, action: PayloadAction<string>) {
      Reflect.deleteProperty(state.byKey, action.payload);
    },
    projectionsCleared(state) {
      state.byKey = {};
      state.identity = undefined;
    },
    bindingReset(state) {
      state.byKey = {};
      state.identity = undefined;
      state.error = undefined;
      state.status = "idle";
      delete state.localDaemon;
    },
  },
});

const {
  statusChanged,
  helloReceived,
  projectionReceived,
  topicInvalidated,
  projectionsCleared,
  bindingReset,
} = eventBusSlice.actions;
export const busProjectionReceived = projectionReceived;
export const busBindingReset = bindingReset;

function resolveKey(
  interest: ProjectInterest,
  identity: Identity | undefined,
): TopicKey | undefined {
  const { topic, project_id, chat_id, variant } = interest;
  if (!isTopic(topic) || !identity || !canSubscribe(topic)) return;
  let { resource_id } = interest;
  if (accountScopedTopics.has(topic)) {
    const account = getEventBusAccount();
    const ownId = account?.role === "user" ? account.id : undefined;
    if (resource_id !== undefined && resource_id !== ownId) return;
    resource_id = ownId;
  }
  const projectId = project_id ?? identity.project_id;
  const scope = topic.startsWith("daemon.")
    ? { kind: "daemon" as const }
    : {
        kind: "project" as const,
        project_id: projectId,
        ...(chat_id !== undefined && { chat_id }),
        ...(resource_id !== undefined && { resource_id }),
        ...(variant !== undefined && { variant }),
      };
  if (scopeMatchesTopic(topic, scope)) return { topic, scope };
}

type Callback = (frame: ProjectionFrame) => void;
type Subscriber = {
  interest: ProjectInterest;
  onFrame: Callback;
  id?: string;
  rootsFailureReported?: boolean;
};
type Dispatch = (action: UnknownAction) => unknown;
const coordinators = new WeakMap<() => RootState, BusCoordinator>();
const CACHE_LIMIT = 128;
const rootsInterest = { topic: "workspace.roots" } as const;

function hostReportsBackendReady({
  backendReady,
  connectionStatus,
}: RootState["config"]) {
  if (backendReady === false) return false;
  return connectionStatus === undefined
    ? backendReady === true
    : connectionStatus === "ready";
}

function normalizeRoot(root: string): string {
  const path = root.trim().replace(/\\/g, "/");
  if (/^\/+$/u.test(path)) return "/";
  if (/^[A-Za-z]:\/+$/u.test(path)) return `${path.slice(0, 2)}/`;
  return path.replace(/\/+$/u, "");
}

function reduxRoot({
  current_project: project,
}: Pick<RootState, "current_project">): string {
  return normalizeRoot(
    resolveProjectRoot(project.projectRoot, project.workspaceRoots),
  );
}

function readWorkspaceRoots(payload: unknown) {
  if (!isRecord(payload)) return;
  const { project_root, workspace_roots } = payload;
  if (
    (project_root !== null && typeof project_root !== "string") ||
    !Array.isArray(workspace_roots) ||
    !workspace_roots.every((root): root is string => typeof root === "string")
  )
    return;
  const workspaceRoots = [...new Set(workspace_roots.map(normalizeRoot))]
    .filter(Boolean)
    .sort();
  const projectRoot = project_root === null ? "" : normalizeRoot(project_root);
  const root = projectRoot === "" ? workspaceRoots[0] ?? "" : projectRoot;
  return {
    root,
    projectRoot: projectRoot === "" ? null : projectRoot,
    workspaceRoots,
  };
}

function isLoopbackDaemonRoute(config: RootState["config"], endpoint?: string) {
  if (
    config.engineServed !== true ||
    config.dev === true ||
    typeof window === "undefined"
  )
    return false;
  const { protocol, hostname, origin, pathname, search } = window.location;
  if (
    (protocol !== "http:" && protocol !== "https:") ||
    (hostname !== "localhost" &&
      hostname !== "[::1]" &&
      !/^127(?:\.\d{1,3}){3}$/.test(hostname)) ||
    new URL(document.baseURI).origin !== origin ||
    window.top !== window ||
    typeof window.acquireVsCodeApi === "function" ||
    typeof window.postIntellijMessage === "function" ||
    typeof window.refactIntellijBusBootstrapV1 === "function" ||
    new URLSearchParams(search).get("refact_ide_bus") === "1"
  )
    return false;

  if (config.surface === "dashboard") {
    const bootstrap: unknown = Reflect.get(
      window,
      "__REFACT_BOOTSTRAP_CONFIG__",
    );
    return (
      pathname === "/" &&
      endpoint === "/daemon/v1/event-bus" &&
      isRecord(bootstrap) &&
      bootstrap.surface === "dashboard"
    );
  }

  // This exact relative endpoint is scoped by the daemon's injected fetch shim.
  const projectId = /^\/p\/([A-Za-z0-9_-]+)\/$/.exec(pathname)?.[1];
  return (
    config.surface === "workspace" &&
    endpoint === "/v1/event-bus" &&
    projectId !== undefined &&
    `/p/${projectId}` ===
      Reflect.get(window, "__REFACT_DAEMON_PROJECT_API_PREFIX__")
  );
}

class BusCoordinator {
  private client?: EventBusClient;
  private endpoint?: string;
  private configuredKey?: string | null;
  private configuredMode?: "web" | "ide";
  private localDaemon = false;
  private rootSource?: { identity: Identity; root: string; epoch?: number };
  private directWorkspace = false;
  private ownsRosterRoots = false;
  private expectedRosterRoot?: string;
  private rosterRootFailed = false;
  private enabled = false;
  private unwatchAccount?: () => void;
  private hostBackendReady = false;
  private nativeProjectId?: string;
  private identity?: Identity;
  private chatOpenIdentity?: Identity;
  private openedChats = new Set<string>();
  private receivers = new Set<Subscriber>();
  private byKey = new Map<string, Set<Subscriber>>();
  private desiredRootsId?: string;
  private retained = new Map<string, Projection>();
  private scheduled = false;
  private overflow = new Set<string>();
  private epoch = 0;

  constructor(
    private readonly dispatch: Dispatch,
    private readonly getState: () => Omit<RootState, "agentsPanel"> &
      Partial<Pick<RootState, "agentsPanel">>,
  ) {}

  private get rosterRootBlocked() {
    const source = this.rootSource;
    return (
      this.directWorkspace &&
      (this.rosterRootFailed ||
        !source ||
        source.epoch !== this.epoch ||
        source.root !== reduxRoot(this.getState()))
    );
  }

  start(nativeProjectId?: string) {
    if (!this.enabled) {
      this.nativeProjectId = nativeProjectId;
      this.unwatchAccount = watchEventBusAccount(() => {
        this.stop();
        this.dispatch(bindingReset());
        this.dispatch(accountChanged());
      });
    }
    this.enabled = true;
    this.configure();
  }
  stop() {
    this.unwatchAccount?.();
    this.unwatchAccount = undefined;
    this.enabled = false;
    this.hostBackendReady = false;
    this.nativeProjectId = undefined;
    this.configuredMode = undefined;
    this.rootSource = undefined;
    this.directWorkspace = false;
    this.ownsRosterRoots = false;
    this.expectedRosterRoot = undefined;
    this.rosterRootFailed = false;
    this.chatOpenIdentity = undefined;
    this.openedChats.clear();
    const epoch = this.disconnect();
    if (epoch === this.epoch) this.dispatch(statusChanged({ status: "idle" }));
  }
  private binding(config: RootState["config"]) {
    const mode: "web" | "ide" =
      this.nativeProjectId !== undefined || config.host !== "web"
        ? "ide"
        : "web";
    const apiKey =
      mode === "web" && config.surface !== "dashboard"
        ? config.apiKey
        : undefined;
    const endpoint =
      mode === "ide"
        ? undefined
        : config.surface === "dashboard"
          ? "/daemon/v1/event-bus"
          : hasUsableEngineEndpoint(config)
            ? buildApiUrl(config, "/v1/event-bus")
            : undefined;
    const localDaemon =
      mode === "web" && isLoopbackDaemonRoute(config, endpoint);
    return { mode, apiKey, endpoint, localDaemon };
  }
  rebinds(config: RootState["config"]) {
    if (!this.enabled) return false;
    const { mode, apiKey, endpoint, localDaemon } = this.binding(config);
    return (
      mode !== this.configuredMode ||
      endpoint !== this.endpoint ||
      apiKey !== this.configuredKey ||
      localDaemon !== this.localDaemon
    );
  }
  configure(change?: { root: string; from: "redux" | "snapshot" }) {
    if (!this.enabled) return;
    const { config } = this.getState();
    const { mode, apiKey, endpoint, localDaemon } = this.binding(config);
    const hostBackendReady = mode === "ide" && hostReportsBackendReady(config);
    const hostBecameReady = hostBackendReady && !this.hostBackendReady;
    this.hostBackendReady = hostBackendReady;
    const path =
      endpoint?.startsWith("/") ?? false
        ? window.location.pathname
        : new URL(endpoint ?? window.location.href).pathname;
    const projectRoute =
      this.nativeProjectId ??
      (mode === "web"
        ? /^\/p\/([A-Za-z0-9_-]+)(?:\/|$)/.exec(path)?.[1]
        : undefined);
    const directWorkspace =
      mode === "web" &&
      endpoint !== undefined &&
      config.surface !== "dashboard" &&
      projectRoute === undefined;
    if (
      mode === this.configuredMode &&
      endpoint === this.endpoint &&
      apiKey === this.configuredKey &&
      localDaemon === this.localDaemon
    ) {
      if (!directWorkspace || !this.rootSource || !change) {
        if (hostBecameReady) this.client?.notifyReady();
        return;
      }
      if (change.root === (this.expectedRosterRoot ?? this.rootSource.root))
        return;
      this.expectedRosterRoot =
        change.from === "redux" ? change.root : undefined;
    } else {
      this.rootSource = undefined;
      this.expectedRosterRoot = undefined;
      this.chatOpenIdentity = undefined;
      this.openedChats.clear();
    }
    this.directWorkspace = directWorkspace;
    this.ownsRosterRoots = false;
    this.rosterRootFailed = false;
    this.configuredMode = mode;
    this.endpoint = endpoint;
    this.configuredKey = apiKey;
    this.localDaemon = localDaemon;
    const epoch = this.disconnect();
    if (epoch !== this.epoch) return;
    const transport =
      mode === "ide"
        ? ideBusTransport()
        : endpoint && fetchBusTransport(endpoint, apiKey, localDaemon);
    if (!transport) {
      this.dispatch(statusChanged({ status: "idle" }));
      return;
    }
    this.client = new EventBusClient(transport, {
      status: (status, error) => {
        if (epoch !== this.epoch) return;
        if (
          directWorkspace &&
          status === "reconnecting" &&
          this.ownsRosterRoots
        )
          this.dispatch(agentRosterAuthorityLost("reconnect"));
        if (
          status === "failed" &&
          error?.code === "unauthorized" &&
          mode === "web" &&
          (config.engineServed === true || getEventBusAccount() !== null)
        )
          this.dispatch(accountChanged());
        if (epoch === this.epoch)
          this.dispatch(
            statusChanged({
              status,
              error,
              localDaemon,
              requireFreshChat: getEventBusAccount()?.role === "user",
            }),
          );
      },
      hello: (identity) => {
        if (epoch !== this.epoch) return;
        if (
          projectRoute &&
          identity.project_id !== undefined &&
          identity.project_id !== projectRoute
        )
          throw new BusProtocolError(
            "Event bus project does not match route",
            true,
          );
        this.identity =
          identity.kind === "daemon" && projectRoute && !identity.project_id
            ? { ...identity, project_id: projectRoute }
            : identity;
        if (
          this.chatOpenIdentity &&
          (this.chatOpenIdentity.kind !== this.identity.kind ||
            this.chatOpenIdentity.instance_id !== this.identity.instance_id ||
            this.chatOpenIdentity.project_id !== this.identity.project_id)
        )
          this.openedChats.clear();
        this.chatOpenIdentity = this.identity;
        if (
          this.rootSource &&
          (this.rootSource.identity.kind !== identity.kind ||
            this.rootSource.identity.instance_id !== identity.instance_id ||
            this.rootSource.identity.project_id !== identity.project_id)
        ) {
          this.rootSource = undefined;
          this.rosterRootFailed = false;
        } else if (directWorkspace && this.rootSource?.epoch === epoch) {
          this.rootSource = { ...this.rootSource, epoch: undefined };
          const roots = resolveKey(rootsInterest, this.identity);
          if (roots) this.client?.forget(topicKeyId(roots));
        }
        this.syncInterests();
        if (epoch === this.epoch) this.dispatch(helloReceived(this.identity));
      },
      frame: (id, frame) => {
        if (epoch !== this.epoch) return;
        if (frame.topic === "agents.status" && this.rosterRootBlocked) return;
        const identity = this.identity;
        const rootsKey =
          directWorkspace && frame.topic === rootsInterest.topic
            ? resolveKey(rootsInterest, identity)
            : undefined;
        let admittedRoots: ReturnType<typeof readWorkspaceRoots> = undefined;
        if (identity && rootsKey && id === topicKeyId(rootsKey)) {
          if (frame.type === "snapshot") {
            admittedRoots = readWorkspaceRoots(frame.payload);
            if (admittedRoots === undefined) {
              this.failRosterRoots(epoch);
              if (epoch !== this.epoch) return;
            } else {
              const { root } = admittedRoots;
              if (
                this.expectedRosterRoot !== undefined &&
                root !== this.expectedRosterRoot &&
                root === this.rootSource?.root
              ) {
                this.failRosterRoots(epoch);
                return;
              }
              if (
                this.rootSource &&
                root !== this.rootSource.root &&
                this.rootSource.epoch === epoch &&
                this.hasOtherRootAuthority(id)
              ) {
                this.configure({ root, from: "snapshot" });
                return;
              }
              this.rootSource = { identity, root, epoch };
              this.expectedRosterRoot = undefined;
            }
          } else if (frame.type === "unavailable") {
            this.failRosterRoots(epoch);
            if (epoch !== this.epoch) return;
          }
        }
        for (const sub of this.byKey.get(id) ?? []) {
          sub.onFrame(frame);
          if (epoch !== this.epoch) return;
        }
        if (
          getEventBusAccount()?.role === "user" &&
          this.byKey.get(id)?.size === 0 &&
          !admittedRoots
        )
          return;
        if (cacheBusProjection(frame)) {
          const error =
            frame.type === "unavailable"
              ? {
                  message: `Event bus topic unavailable`,
                  code: "unavailable",
                }
              : undefined;
          this.retain(id, { frame, error, ready: !error });
        } else if (
          !this.retained.get(id)?.ready ||
          frame.type === "unavailable" ||
          this.retained.get(id)?.refreshing
        ) {
          this.retain(
            id,
            frame.type === "unavailable"
              ? {
                  error: {
                    code: "unavailable",
                    message: "Event bus topic unavailable",
                  },
                }
              : { ready: true },
          );
        }
        if (epoch === this.epoch && admittedRoots) {
          const { root, projectRoot, workspaceRoots } = admittedRoots;
          if (this.ownsRosterRoots && reduxRoot(this.getState()) !== root) {
            this.dispatch(
              setCurrentProjectInfo({
                name: root.split("/").filter(Boolean).at(-1) ?? root,
                projectRoot,
                workspaceRoots,
              }),
            );
          }
          if (epoch !== this.epoch) return;
          if (this.ownsRosterRoots && reduxRoot(this.getState()) !== root) {
            this.failRosterRoots(epoch);
            return;
          }
          this.rosterRootFailed = false;
          this.schedule();
        }
      },
      refreshing: (id) => {
        if (epoch === this.epoch)
          this.retain(id, { ...this.retained.get(id), refreshing: true });
      },
      topicError: (id, error) => {
        if (epoch !== this.epoch) return;
        this.retain(id, { error });
        if (getEventBusAccount()?.role === "user" && error.status === 403) {
          const interest = this.byKey.get(id)?.values().next().value?.interest;
          if (interest?.topic === "chat.thread" && interest.chat_id)
            this.dispatch(chatAccessDenied({ id: interest.chat_id }));
          if (interest?.topic === "task.detail" && interest.resource_id)
            this.dispatch(taskAccessDenied({ id: interest.resource_id }));
          if (epoch !== this.epoch) return;
        }
        const roots = resolveKey(rootsInterest, this.identity);
        if (roots && id === topicKeyId(roots)) this.failRosterRoots(epoch);
        for (const sub of this.byKey.get(id) ?? []) {
          if (epoch !== this.epoch) return;
          const key = resolveKey(sub.interest, this.identity);
          if (key)
            sub.onFrame({
              ...key,
              v: 1,
              epoch: "topic-error",
              seq: "0",
              subscription_revision: 1,
              type: "unavailable",
              payload: { code: error.code },
            });
        }
      },
      invalidate: (id) => {
        if (epoch !== this.epoch) return;
        if (id !== undefined) {
          this.retained.delete(id);
          this.dispatch(topicInvalidated(id));
        } else {
          this.identity = undefined;
          this.byKey.clear();
          this.overflow.clear();
          for (const subscriber of this.receivers) subscriber.id = undefined;
          this.retained.clear();
          this.dispatch(projectionsCleared());
        }
      },
    });
    this.client.start();
  }
  private hasOtherRootAuthority(rootsId: string) {
    if (this.ownsRosterRoots) return true;
    for (const id of this.byKey.keys()) if (id !== rootsId) return true;
    for (const id of this.retained.keys()) if (id !== rootsId) return true;
    return false;
  }
  private failRosterRoots(epoch: number) {
    if (epoch !== this.epoch || !this.directWorkspace || this.rosterRootFailed)
      return;
    this.rosterRootFailed = true;
    const source = this.rootSource;
    if (source) {
      this.rootSource = { ...source, epoch: undefined };
      if (this.ownsRosterRoots && source.root === reduxRoot(this.getState()))
        this.dispatch(agentRosterAuthorityLost("roots"));
    }
    this.schedule();
  }
  private reportRosterRootFailure(sub: Subscriber) {
    const key = resolveKey(sub.interest, this.identity);
    if (key)
      sub.onFrame({
        ...key,
        v: 1,
        epoch: "roots-unavailable",
        seq: "0",
        subscription_revision: 1,
        type: "unavailable",
        payload: { code: "unavailable" },
      });
  }
  private disconnect() {
    const epoch = ++this.epoch;
    const client = this.client;
    this.client = undefined;
    this.identity = undefined;
    this.byKey.clear();
    this.desiredRootsId = undefined;
    this.overflow.clear();
    this.retained.clear();
    client?.stop();
    if (epoch !== this.epoch) return epoch;
    this.dispatch(projectionsCleared());
    return epoch;
  }
  private retain(id: string, projection: Projection) {
    const epoch = this.epoch;
    this.retained.delete(id);
    this.retained.set(id, projection);
    this.dispatch(projectionReceived({ id, projection }));
    if (epoch !== this.epoch) return;
    if (this.retained.size > CACHE_LIMIT) {
      for (const oldId of this.retained.keys()) {
        if (
          (this.byKey.get(oldId)?.size ?? 0) > 0 ||
          (this.ownsRosterRoots && oldId === this.desiredRootsId)
        )
          continue;
        this.retained.delete(oldId);
        this.client?.forget(oldId);
        this.dispatch(topicInvalidated(oldId));
        break;
      }
    }
  }
  subscribe(interest: ProjectInterest, onFrame: Callback): () => void {
    const key = resolveKey(interest, this.identity);
    const id =
      key && !this.waitingForChatOpen(key) ? topicKeyId(key) : undefined;
    const entry: Subscriber = { interest, onFrame, id };
    this.receivers.add(entry);
    if (id !== undefined) {
      let listeners = this.byKey.get(id);
      if (!listeners) this.byKey.set(id, (listeners = new Set()));
      listeners.add(entry);
      const frame = this.retained.get(id)?.frame;
      if (frame) onFrame(frame);
    }
    this.schedule();
    return () => {
      this.receivers.delete(entry);
      if (entry.id !== undefined) {
        const listeners = this.byKey.get(entry.id);
        listeners?.delete(entry);
        if (
          listeners?.size === 0 &&
          (isReviewProjection(interest.topic) ||
            getEventBusAccount()?.role === "user")
        ) {
          this.client?.retire(entry.id);
          this.retained.delete(entry.id);
          this.dispatch(topicInvalidated(entry.id));
        }
      }
      this.schedule();
    };
  }
  reset(interest: ProjectInterest) {
    const key = resolveKey(interest, this.identity);
    if (!key) return;
    if (interest.topic === "agents.status" && this.rosterRootBlocked) {
      const roots = resolveKey(rootsInterest, this.identity);
      if (
        roots &&
        this.ownsRosterRoots &&
        this.rosterRootFailed &&
        [...this.receivers].some((sub) => {
          const requested = resolveKey(sub.interest, this.identity);
          return requested && topicKeyId(requested) === topicKeyId(key);
        })
      ) {
        this.expectedRosterRoot = undefined;
        this.client?.reset(roots);
      }
      return;
    }
    this.client?.reset(key);
  }
  captureOpenReset(chatId: string) {
    const client = this.client;
    if (!client) return;
    const identity = this.identity;
    const currentConnection = client.pinConnection();
    const isCurrent = () => {
      const current = this.identity;
      return (
        client === this.client &&
        currentConnection() &&
        (!identity ||
          (identity.kind === current?.kind &&
            identity.instance_id === current.instance_id &&
            identity.project_id === current.project_id))
      );
    };
    const reset = () => {
      const current = this.identity;
      if (!isCurrent()) return;
      if (this.getState().chat.threads[chatId]?.locally_created) {
        this.openedChats.add(chatId);
        this.schedule();
      }
      if (!current) return;
      const desired = new Map<string, TopicKey>();
      for (const { interest } of this.receivers) {
        const key = resolveKey(interest, current);
        if (
          key?.scope.kind === "project" &&
          key.scope.project_id === current.project_id &&
          key.scope.chat_id === chatId
        )
          desired.set(topicKeyId(key), key);
      }
      for (const key of desired.values()) client.reset(key, true);
    };
    return { isCurrent, reset };
  }
  private waitingForChatOpen(key: TopicKey) {
    if (key.scope.kind !== "project" || !key.scope.chat_id) return false;
    const { chat_id, project_id } = key.scope;
    const runtime = this.getState().chat.threads[chat_id];
    return (
      project_id === this.identity?.project_id &&
      runtime?.locally_created === true &&
      !runtime.snapshot_received &&
      !this.openedChats.has(chat_id)
    );
  }
  private schedule() {
    if (this.scheduled) return;
    this.scheduled = true;
    queueMicrotask(() => {
      this.scheduled = false;
      this.syncInterests();
    });
  }
  private syncInterests() {
    const desired = new Map<string, TopicKey>();
    const failedRosters: Subscriber[] = [];
    const epoch = this.epoch;
    const subscribers = [...this.receivers].map((sub) => ({
      sub,
      key: resolveKey(sub.interest, this.identity),
    }));
    this.byKey.clear();
    const roots = resolveKey(rootsInterest, this.identity);
    this.ownsRosterRoots =
      this.directWorkspace &&
      Boolean(roots) &&
      subscribers.some(({ key }) => key?.topic === "agents.status");
    if (roots && this.ownsRosterRoots) desired.set(topicKeyId(roots), roots);
    const rootsId = roots && topicKeyId(roots);
    if (
      this.directWorkspace &&
      rootsId !== undefined &&
      this.desiredRootsId === rootsId &&
      !this.ownsRosterRoots &&
      !subscribers.some(({ key }) => key && topicKeyId(key) === rootsId)
    ) {
      if (this.rootSource)
        this.rootSource = { ...this.rootSource, epoch: undefined };
      this.rosterRootFailed = false;
      this.client?.forget(rootsId);
      if (this.retained.delete(rootsId))
        this.dispatch(topicInvalidated(rootsId));
      if (epoch !== this.epoch) return;
    }
    const denied =
      this.ownsRosterRoots && this.getState().agentsPanel?.denied === true;
    const blockRosters = this.rosterRootBlocked || denied;
    for (const { sub, key } of subscribers) {
      sub.id = undefined;
      if (key?.topic === "agents.status" && blockRosters) {
        if (!denied && this.rosterRootFailed && !sub.rootsFailureReported) {
          sub.rootsFailureReported = true;
          failedRosters.push(sub);
        }
        continue;
      }
      sub.rootsFailureReported = false;
      if (!key || this.waitingForChatOpen(key)) continue;
      const id = topicKeyId(key);
      sub.id = id;
      desired.set(id, key);
      let set = this.byKey.get(id);
      if (!set) this.byKey.set(id, (set = new Set()));
      set.add(sub);
    }
    this.desiredRootsId = rootsId && desired.has(rootsId) ? rootsId : undefined;
    const accepted: TopicKey[] = [];
    const overflow = new Set<string>();
    let bytes = 512;
    const encoder = new TextEncoder();
    for (const [id, key] of desired) {
      const next = encoder.encode(JSON.stringify(key)).byteLength + 190;
      if (accepted.length >= MAX_TOPICS || bytes + next > MAX_CONTROL_BYTES) {
        overflow.add(id);
        if (!this.overflow.has(id))
          this.retain(id, {
            error: {
              code: "capacity",
              message: "Event bus topic limit reached",
            },
          });
      } else {
        bytes += next;
        accepted.push(key);
        if (this.overflow.has(id)) {
          this.retained.delete(id);
          this.dispatch(topicInvalidated(id));
          this.client?.forget(id);
        }
      }
    }
    this.overflow = overflow;
    this.client?.replace(accepted);
    if (
      epoch === this.epoch &&
      this.directWorkspace &&
      !this.ownsRosterRoots &&
      this.getState().agentsPanel?.rosterSnapshotHold === "reconnect"
    )
      this.dispatch(agentRosterConsumerReleased());
    for (const sub of failedRosters) {
      if (epoch !== this.epoch) return;
      if (this.receivers.has(sub)) this.reportRosterRootFailure(sub);
    }
  }
}

export const eventBusMiddleware: Middleware<object, RootState> = ({
  dispatch,
  getState,
}) => {
  const coordinator = new BusCoordinator(dispatch, getState);
  coordinators.set(getState, coordinator);
  return (next) => (action) => {
    const before = getState();
    const config = configReducer(before.config, action as UnknownAction);
    if (config !== before.config && coordinator.rebinds(config))
      dispatch(bindingReset());
    const result = next(action);
    if (startEventBus.match(action)) coordinator.start(action.payload);
    else if (stopEventBus.match(action)) coordinator.stop();
    else if (requestBusTopicReset.match(action)) {
      if (!action.payload.chat_id?.startsWith("draft:"))
        coordinator.reset(action.payload);
    } else {
      const after = getState();
      let rootUpdate: string | undefined;
      if (before.current_project !== after.current_project) {
        const current = reduxRoot(after);
        if (reduxRoot(before) !== current) rootUpdate = current;
      }
      if (before.config !== after.config || rootUpdate !== undefined)
        coordinator.configure(
          rootUpdate === undefined
            ? undefined
            : { root: rootUpdate, from: "redux" },
        );
    }
    return result;
  };
};

export function subscribeToBus(
  interest: ProjectInterest,
  onFrame: Callback,
): ThunkAction<() => void, RootState, unknown, UnknownAction> {
  return (_dispatch, getState) =>
    interest.chat_id?.startsWith("draft:")
      ? () => undefined
      : coordinators.get(getState)?.subscribe(interest, onFrame) ??
        (() => undefined);
}

export function captureChatOpenReset(
  chatId: string,
): ThunkAction<
  ReturnType<BusCoordinator["captureOpenReset"]>,
  RootState,
  unknown,
  UnknownAction
> {
  return (_dispatch, getState) =>
    coordinators.get(getState)?.captureOpenReset(chatId);
}

function useStableInterest(interest: ProjectInterest | undefined) {
  const { topic, project_id, chat_id, resource_id, variant } = interest ?? {};
  return useMemo(
    () =>
      topic === undefined
        ? undefined
        : chat_id?.startsWith("draft:")
          ? undefined
          : { topic, project_id, chat_id, resource_id, variant },
    [topic, project_id, chat_id, resource_id, variant],
  );
}

export function useBusConnection() {
  const select = useSelector.withTypes<RootState>();
  const status = select((state) => state.eventBus.status);
  const error = select((state) => state.eventBus.error);
  return useMemo(() => ({ status, error }), [status, error]);
}

export function useBusTopic(
  interest: ProjectInterest | undefined,
  onFrame: Callback,
): void {
  const dispatch = useDispatch.withTypes<AppDispatch>()();
  const stable = useStableInterest(interest);
  const callback = useRef(onFrame);
  callback.current = onFrame;
  useEffect(
    () =>
      stable
        ? dispatch(subscribeToBus(stable, (frame) => callback.current(frame)))
        : undefined,
    [dispatch, stable],
  );
}

export function selectBusProjection<T>(
  state: { eventBus: BusState },
  interest: ProjectInterest,
): T | undefined {
  const key = resolveKey(interest, state.eventBus.identity);
  const frame = key ? state.eventBus.byKey[topicKeyId(key)]?.frame : undefined;
  return frame?.type === "unavailable"
    ? undefined
    : (frame?.payload as T | undefined);
}

export function selectBusAccessDenied(
  state: { eventBus: BusState },
  interest: ProjectInterest,
) {
  const key = resolveKey(interest, state.eventBus.identity);
  return (
    key !== undefined &&
    state.eventBus.byKey[topicKeyId(key)]?.error?.status === 403
  );
}

const forbidden: Projection = {
  error: {
    code: "forbidden",
    message: "Your account cannot access this topic.",
  },
};
const ignoreFrame = () => undefined;
export function useBusProjection<T>(interest: ProjectInterest | undefined) {
  const dispatch = useDispatch.withTypes<AppDispatch>()();
  const select = useSelector.withTypes<RootState>();
  const stable = useStableInterest(interest);
  useBusTopic(stable, ignoreFrame);
  const projection = select((state) => {
    if (stable && isTopic(stable.topic) && !canSubscribe(stable.topic))
      return forbidden;
    const key = stable && resolveKey(stable, state.eventBus.identity);
    return key ? state.eventBus.byKey[topicKeyId(key)] : undefined;
  });
  const error = projection?.error;
  const data =
    projection?.frame?.type === "unavailable"
      ? undefined
      : (projection?.frame?.payload as T | undefined);
  const isLoading =
    Boolean(stable) &&
    data === undefined &&
    !projection?.ready &&
    error === undefined;
  const refetch = useCallback(() => {
    if (stable) dispatch(requestBusTopicReset(stable));
  }, [dispatch, stable]);
  return {
    data,
    isLoading,
    isFetching: isLoading || (projection?.refreshing ?? false),
    isSuccess: data !== undefined,
    isError: error !== undefined,
    error,
    refetch,
  };
}
