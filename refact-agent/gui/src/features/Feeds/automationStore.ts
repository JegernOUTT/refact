import { addListener } from "@reduxjs/toolkit";
import type { AppDispatch, AppStore, RootState } from "../../app/store";
import { applyChatEvent } from "../Chat/Thread/actions";
import { isLocalDraftChatId } from "../Chat/Thread/draftSettings";
import {
  getEngineEndpointIdentity,
  hasUsableEngineEndpoint,
} from "../../services/refact/apiUrl";
import {
  getEventBusAccount,
  watchEventBusAccount,
} from "../../services/refact/eventBus/account";
import {
  AutomationRequestError,
  fetchAutomation,
  postAutomation,
  type AutomationConnection,
  type AutomationOp,
  type AutomationSnapshot,
} from "./automation";

export type ChatAutomationState = {
  /** The latest confirmed snapshot; `null` before the first load. */
  snapshot: AutomationSnapshot | null;
  /**
   * The latest failure. A control failure stays until a control succeeds or it
   * is dismissed; a load failure clears with the next successful load.
   */
  error: string | null;
  errorKind: "load" | "control" | null;
  /** The engine refused this chat or does not have it open (401/403/404). */
  unavailable: boolean;
  /** A control request is in flight. */
  busy: boolean;
  /** The control in flight, for per-button progress. */
  pendingOp: AutomationOp | null;
  loading: boolean;
  /** The snapshot predates a reconnect or a failed refresh. */
  stale: boolean;
};

export const IDLE_AUTOMATION: ChatAutomationState = Object.freeze({
  snapshot: null,
  error: null,
  errorKind: null,
  unavailable: false,
  busy: false,
  pendingOp: null,
  loading: false,
  stale: false,
});

type Entry = {
  chatId: string;
  state: ChatAutomationState;
  listeners: Set<() => void>;
  inFlight: AbortController | null;
  trailing: boolean;
  /** When the last load started, to pace refetches of busy feeds. */
  lastLoadAt: number;
  timer?: ReturnType<typeof setTimeout>;
  /** Bumped whenever a newer answer supersedes requests already sent. */
  generation: number;
  ops: number;
  /** A viewer has subscribed; a draft's first control runs before any does. */
  watched: boolean;
};

type Registry = {
  store: AppStore;
  scope: string;
  entries: Map<string, Entry>;
  /** Inputs of `scope`, to skip recomputing it on unrelated store updates. */
  inputs: readonly unknown[];
  stop?: () => void;
};

const registries = new WeakMap<AppStore, Registry>();
const addTypedListener = addListener.withTypes<RootState, AppDispatch>();

/** Everything that changes who is asking or which engine/project answers. */
export function automationScope(state: RootState): string {
  const account = getEventBusAccount();
  return JSON.stringify([
    hasUsableEngineEndpoint(state.config),
    getEngineEndpointIdentity(state.config),
    state.config.apiKey,
    state.current_project.projectRoot,
    state.current_project.name,
    state.current_project.workspaceRoots,
    state.config.currentWorkspaceName,
    account?.id ?? null,
    account?.role ?? null,
  ]);
}

export function automationConnection(state: RootState): AutomationConnection {
  return { ...state.config, apiKey: state.config.apiKey };
}

const scopeInputs = (state: RootState): readonly unknown[] => [
  state.config,
  state.current_project,
  getEventBusAccount(),
];

function registryFor(store: AppStore): Registry {
  let registry = registries.get(store);
  if (!registry) {
    const state = store.getState();
    registry = {
      store,
      scope: automationScope(state),
      entries: new Map(),
      inputs: scopeInputs(state),
    };
    registries.set(store, registry);
  }
  return registry;
}

function entryFor(registry: Registry, chatId: string): Entry {
  let entry = registry.entries.get(chatId);
  if (!entry) {
    entry = {
      chatId,
      state: IDLE_AUTOMATION,
      listeners: new Set(),
      inFlight: null,
      trailing: false,
      lastLoadAt: 0,
      generation: 0,
      ops: 0,
      watched: false,
    };
    registry.entries.set(chatId, entry);
  }
  return entry;
}

function update(entry: Entry, patch: Partial<ChatAutomationState>) {
  const next = { ...entry.state, ...patch };
  if (
    (Object.keys(next) as (keyof ChatAutomationState)[]).every(
      (key) => next[key] === entry.state[key],
    )
  )
    return;
  entry.state = next;
  for (const listener of [...entry.listeners]) listener();
}

function errorText(error: unknown): string {
  if (error instanceof AutomationRequestError) return error.message;
  return "Could not reach the engine for automation status.";
}

function refused(error: unknown): boolean {
  return (
    error instanceof AutomationRequestError &&
    (error.status === 401 || error.status === 403 || error.status === 404)
  );
}

function abortLoad(entry: Entry) {
  entry.inFlight?.abort();
  entry.inFlight = null;
  entry.trailing = false;
  clearTimeout(entry.timer);
  entry.timer = undefined;
}

/**
 * Busy feeds can signal many updates a second; one load is in flight at a
 * time, followed by at most one more, started no sooner than this after it.
 */
export const MIN_LOAD_INTERVAL_MS = 200;

function load(registry: Registry, entry: Entry, immediate = false) {
  if (entry.listeners.size === 0) return;
  if (entry.inFlight) {
    entry.trailing = true;
    return;
  }
  if (entry.timer) {
    if (!immediate) return;
    clearTimeout(entry.timer);
    entry.timer = undefined;
  }
  const wait = immediate
    ? 0
    : entry.lastLoadAt + MIN_LOAD_INTERVAL_MS - Date.now();
  if (wait > 0) {
    entry.timer = setTimeout(() => {
      entry.timer = undefined;
      load(registry, entry, true);
    }, wait);
    return;
  }
  entry.lastLoadAt = Date.now();
  const state = registry.store.getState();
  if (
    !hasUsableEngineEndpoint(state.config) ||
    isLocalDraftChatId(entry.chatId)
  )
    return;
  const controller = new AbortController();
  const generation = ++entry.generation;
  const scope = registry.scope;
  entry.inFlight = controller;
  update(entry, { loading: true });
  const current = () =>
    registry.scope === scope &&
    entry.generation === generation &&
    registry.entries.get(entry.chatId) === entry;
  void fetchAutomation(
    automationConnection(state),
    entry.chatId,
    controller.signal,
  )
    .then(
      (snapshot) => {
        if (!current()) return;
        const loadError = entry.state.errorKind === "load";
        update(entry, {
          snapshot,
          error: loadError ? null : entry.state.error,
          errorKind: loadError ? null : entry.state.errorKind,
          unavailable: false,
          loading: false,
          stale: false,
        });
      },
      (error: unknown) => {
        if (controller.signal.aborted || !current()) return;
        const unavailable = refused(error);
        const keep = entry.state.errorKind === "control";
        update(entry, {
          snapshot: unavailable ? null : entry.state.snapshot,
          error: keep ? entry.state.error : errorText(error),
          errorKind: keep ? "control" : "load",
          unavailable,
          loading: false,
          stale: !unavailable && entry.state.snapshot !== null,
        });
      },
    )
    .finally(() => {
      if (entry.inFlight !== controller) return;
      entry.inFlight = null;
      if (registry.scope !== scope) return;
      if (entry.generation !== generation && !entry.trailing)
        update(entry, { loading: false });
      if (entry.trailing) {
        entry.trailing = false;
        load(registry, entry);
      }
    });
}

function rescope(registry: Registry) {
  const state = registry.store.getState();
  const inputs = scopeInputs(state);
  if (inputs.every((input, i) => input === registry.inputs[i])) return;
  registry.inputs = inputs;
  const scope = automationScope(state);
  if (scope === registry.scope) return;
  registry.scope = scope;
  // Never show one identity's feeds, frames or errors to another.
  for (const entry of registry.entries.values()) {
    abortLoad(entry);
    entry.generation += 1;
    entry.ops = 0;
    update(entry, IDLE_AUTOMATION);
    load(registry, entry, true);
  }
}

function hasListeners(registry: Registry) {
  for (const entry of registry.entries.values())
    if (entry.listeners.size > 0) return true;
  return false;
}

function watch(registry: Registry) {
  if (registry.stop) return;
  const { store } = registry;
  const unlisten = store.dispatch(
    addTypedListener({
      actionCreator: applyChatEvent,
      effect: ({ payload }) => {
        if (payload.type !== "feed_updated" && payload.type !== "snapshot")
          return;
        const entry = registry.entries.get(payload.chat_id);
        if (!entry || entry.listeners.size === 0) return;
        // A snapshot follows every (re)connect: the projection may be older.
        if (payload.type === "snapshot" && entry.state.snapshot)
          update(entry, { stale: true });
        load(registry, entry);
      },
    }),
  );
  const unsubscribe = store.subscribe(() => rescope(registry));
  const unwatchAccount = watchEventBusAccount(() => rescope(registry));
  registry.stop = () => {
    unlisten();
    unsubscribe();
    unwatchAccount();
    registry.stop = undefined;
  };
}

/** Subscribes to one chat's shared automation state; loads it when first watched. */
export function subscribeAutomation(
  store: AppStore,
  chatId: string,
  listener: () => void,
): () => void {
  const registry = registryFor(store);
  rescope(registry);
  const entry = entryFor(registry, chatId);
  const first = entry.listeners.size === 0;
  entry.listeners.add(listener);
  entry.watched = true;
  watch(registry);
  if (first) {
    if (entry.state.snapshot) update(entry, { stale: true });
    load(registry, entry, true);
  }
  return () => {
    entry.listeners.delete(listener);
    if (entry.listeners.size === 0) {
      abortLoad(entry);
      entry.generation += 1;
      if (entry.state.loading) update(entry, { loading: false });
      // Snapshots can carry inline media: keep none for chats nobody shows.
      if (entry.ops === 0 && registry.entries.get(chatId) === entry)
        registry.entries.delete(chatId);
    }
    if (!hasListeners(registry)) registry.stop?.();
  };
}

export function automationState(
  store: AppStore,
  chatId: string,
): ChatAutomationState {
  return registries.get(store)?.entries.get(chatId)?.state ?? IDLE_AUTOMATION;
}

export function refreshAutomation(store: AppStore, chatId: string) {
  const registry = registryFor(store);
  const entry = registry.entries.get(chatId);
  if (entry) load(registry, entry, true);
}

/**
 * Sends one control and shares its resulting snapshot with every subscriber.
 * Resolves `false` after recording the failure on the shared state.
 */
export async function runAutomation(
  store: AppStore,
  chatId: string,
  op: AutomationOp,
  args: Record<string, unknown> = {},
): Promise<boolean> {
  const registry = registryFor(store);
  rescope(registry);
  const state = store.getState();
  if (isLocalDraftChatId(chatId) || !hasUsableEngineEndpoint(state.config))
    return false;
  const entry = entryFor(registry, chatId);
  const scope = registry.scope;
  const current = () =>
    registry.scope === scope && registry.entries.get(chatId) === entry;
  entry.ops += 1;
  update(entry, { busy: true, pendingOp: op });
  try {
    const snapshot = await postAutomation(
      automationConnection(state),
      chatId,
      op,
      args,
    );
    if (!current()) return false;
    // Loads sent before this answer may describe the state before the control.
    entry.generation += 1;
    update(entry, {
      snapshot,
      error: null,
      errorKind: null,
      unavailable: false,
      stale: false,
    });
    return true;
  } catch (error) {
    if (!current()) return false;
    update(entry, { error: errorText(error), errorKind: "control" });
    // A refused control usually means the state moved on: show where it is.
    load(registry, entry);
    return false;
  } finally {
    if (current()) {
      entry.ops = Math.max(0, entry.ops - 1);
      update(entry, {
        busy: entry.ops > 0,
        pendingOp: entry.ops > 0 ? entry.state.pendingOp : null,
      });
      // The last viewer left while this was pending: keep nothing for a chat
      // nobody shows. A chat not watched yet keeps the result for its viewer,
      // as a draft's first start runs before the created chat is shown.
      if (entry.ops === 0 && entry.watched && entry.listeners.size === 0) {
        abortLoad(entry);
        registry.entries.delete(chatId);
      }
    }
  }
}

export function dismissAutomationError(store: AppStore, chatId: string) {
  const entry = registries.get(store)?.entries.get(chatId);
  if (entry) update(entry, { error: null, errorKind: null });
}

/** Test hook: forget every cached projection for a store. */
export function resetAutomationStore(store: AppStore) {
  const registry = registries.get(store);
  if (!registry) return;
  registry.stop?.();
  for (const entry of registry.entries.values()) abortLoad(entry);
  registries.delete(store);
}
