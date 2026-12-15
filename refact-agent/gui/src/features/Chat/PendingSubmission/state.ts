import { v4 as uuidv4 } from "uuid";
import type { AppStore, RootState } from "../../../app/store";
import type { MessageAuthor } from "../../../services/refact/types";
import {
  getEngineEndpointIdentity,
  type EngineApiConfig,
} from "../../../services/refact/apiUrl";
import { selectApiKey, selectConfig } from "../../Config/configSlice";
import {
  selectCommandAckByThreadAndId,
  selectCommandCancelledByThreadAndId,
  selectMessagesById,
  selectQueuedItemsById,
  selectRuntimeById,
} from "../Thread/selectors";

export const CONFIRMATION_WAIT_MS = 15_000;

export type SubmissionContent = {
  text: string;
  attachmentCount: number;
  author?: MessageAuthor;
};

export type PendingSubmission = SubmissionContent & {
  id: string;
  requestId?: string;
  phase: "preparing" | "sending" | "failed" | "unknown";
  detail?: string;
};

type Entry = {
  item: PendingSubmission;
  timer?: ReturnType<typeof setTimeout>;
  retired?: boolean;
};

type Scope = ReturnType<typeof createScope>;
const storesByStateReader = new WeakMap<() => RootState, AppStore>();

export function registerPendingSubmissionStore(store: AppStore) {
  const reader: { getState: () => RootState } = store;
  storesByStateReader.set(reader.getState, store);
}

export function pendingSubmissionStore(getState: () => RootState): AppStore {
  const store = storesByStateReader.get(getState);
  if (!store) throw new Error("The submission store is not registered.");
  return store;
}

const registries = new WeakMap<AppStore, Map<string, Scope>>();
const MAX_TRACKED_CHATS = 24;
const MAX_DISMISSED_WARNINGS = 256;
const EMPTY_ACTIVE_CHATS: readonly string[] = [];
const activeChatStores = new WeakMap<
  AppStore,
  {
    ids: Set<string>;
    snapshot: readonly string[];
    listeners: Set<() => void>;
  }
>();

export function pendingChatInterests(store: AppStore) {
  let tracker = activeChatStores.get(store);
  if (!tracker) {
    tracker = {
      ids: new Set(),
      snapshot: EMPTY_ACTIVE_CHATS,
      listeners: new Set(),
    };
    activeChatStores.set(store, tracker);
  }
  return tracker;
}

function setChatInterest(store: AppStore, chatId: string, needed: boolean) {
  const { ids, listeners } = pendingChatInterests(store);
  if (ids.has(chatId) === needed) return;
  if (needed) ids.add(chatId);
  else ids.delete(chatId);
  pendingChatInterests(store).snapshot =
    Array.from(ids).slice(-MAX_TRACKED_CHATS);
  for (const listener of listeners) listener();
}

const EMPTY: readonly PendingSubmission[] = [];
const ENGINE_RESTARTED =
  "The engine restarted before this message was confirmed.";
const CHAT_ACCESS_LOST =
  "Chat access was lost before this message was confirmed.";

function connectionIdentity(
  config: EngineApiConfig,
  apiKey: string | null | undefined,
  project: RootState["current_project"],
  workspaceName: RootState["config"]["currentWorkspaceName"],
) {
  return JSON.stringify([
    getEngineEndpointIdentity(config),
    apiKey === "" ? null : apiKey ?? null,
    project.projectRoot ?? null,
    project.name,
    project.workspaceRoots ?? null,
    workspaceName ?? null,
  ]);
}

export function selectPendingSubmissionIdentity(
  state: RootState,
  chatId: string,
) {
  const runtime = selectRuntimeById(state, chatId);
  const revision = runtime?.settings_last_observed_revision;
  return {
    connection: connectionIdentity(
      selectConfig(state),
      selectApiKey(state),
      state.current_project,
      state.config.currentWorkspaceName,
    ),
    hasRuntime: runtime !== null,
    engineInstanceId: runtime?.engine_instance_id,
    busWorkerId:
      state.eventBus.identity?.kind === "worker"
        ? state.eventBus.identity.instance_id
        : undefined,
    incarnation:
      runtime?.submission_incarnation ??
      /^([0-9a-f]{32})\.[0-9a-f]{16}$/.exec(revision ?? "")?.[1],
  };
}

function rejectionDetail(result: unknown): string {
  if (result && typeof result === "object" && "error" in result) {
    if (typeof result.error === "string") return result.error;
  }
  return "The engine rejected this message.";
}

function createScope(
  store: AppStore,
  chatId: string,
  identity: ReturnType<typeof selectPendingSubmissionIdentity>,
  archived: readonly PendingSubmission[] = EMPTY,
) {
  const entries = new Map<string, Entry>(
    archived.map((item) => [item.id, { item, retired: true }]),
  );
  const listeners = new Set<() => void>();
  let snapshot = archived;
  let dismissed: readonly string[] = [];
  let unsubscribe: (() => void) | undefined;
  let lastMessages: ReturnType<typeof selectMessagesById> | undefined;
  let visibleClientMessageIds = new Set<string>();
  let engineInstanceId = identity.engineInstanceId;
  let busWorkerId = identity.busWorkerId;
  let incarnation = identity.incarnation;
  let retired = false;
  let inFlight = 0;
  const isCurrentConnection = () => {
    if (retired) return false;
    const current = selectPendingSubmissionIdentity(store.getState(), chatId);
    if (
      current.connection !== identity.connection ||
      current.hasRuntime !== identity.hasRuntime ||
      (engineInstanceId !== undefined &&
        current.engineInstanceId !== undefined &&
        engineInstanceId !== current.engineInstanceId) ||
      (busWorkerId !== undefined &&
        current.busWorkerId !== undefined &&
        busWorkerId !== current.busWorkerId) ||
      (incarnation &&
        current.incarnation &&
        incarnation !== current.incarnation)
    )
      return false;
    engineInstanceId ??= current.engineInstanceId;
    busWorkerId ??= current.busWorkerId;
    incarnation ??= current.incarnation;
    return true;
  };

  const publish = () => {
    snapshot = Array.from(entries.values(), (entry) => entry.item);
    setChatInterest(
      store,
      chatId,
      [...entries.values()].some(
        ({ item, retired }) => retired !== true && item.phase !== "failed",
      ),
    );
    for (const listener of listeners) listener();
  };
  const clearTimer = (entry: Entry) => {
    clearTimeout(entry.timer);
    entry.timer = undefined;
  };
  const setPhase = (
    entry: Entry,
    phase: PendingSubmission["phase"],
    detail?: string,
  ) => {
    if (!entries.has(entry.item.id)) return;
    const item = entry.item;
    if (item.phase === phase && item.detail === detail) return;
    entry.item = { ...item, phase, detail };
    publish();
  };

  const stopIfSettled = () => {
    if (inFlight || [...entries.values()].some((entry) => !entry.retired))
      return;
    unsubscribe?.();
    unsubscribe = undefined;
    lastMessages = undefined;
    visibleClientMessageIds.clear();
  };

  const dismiss = (id: string) => {
    const entry = entries.get(id);
    if (!entry) return;
    clearTimer(entry);
    entries.delete(id);
    stopIfSettled();
    publish();
  };

  function retire(detail?: string) {
    if (retired) return;
    retired = true;
    for (const entry of entries.values()) {
      clearTimer(entry);
      entry.retired = true;
      if (detail && entry.item.phase !== "failed")
        entry.item = { ...entry.item, phase: "unknown", detail };
    }
    if (!detail) entries.clear();
    unsubscribe?.();
    unsubscribe = undefined;
    lastMessages = undefined;
    publish();
  }

  function reconcile() {
    if (!isCurrentConnection()) {
      const identityNow = selectPendingSubmissionIdentity(
        store.getState(),
        chatId,
      );
      const sameChat =
        identityNow.connection === identity.connection &&
        identityNow.hasRuntime === identity.hasRuntime;
      retire(sameChat ? ENGINE_RESTARTED : undefined);
      return;
    }
    const state = store.getState();
    const messages = selectMessagesById(state, chatId);
    if (entries.size && messages !== lastMessages) {
      lastMessages = messages;
      visibleClientMessageIds = new Set();
      for (const message of messages) {
        if (message.role !== "user") continue;
        const id =
          message.extra?.client_message_id ??
          ("client_message_id" in message
            ? message.client_message_id
            : undefined);
        if (typeof id === "string") visibleClientMessageIds.add(id);
      }
    }
    const receipts = selectRuntimeById(state, chatId)?.submission_receipts;
    const queue = selectQueuedItemsById(state, chatId);

    for (const [id, entry] of entries) {
      if (
        entry.retired === true ||
        entry.item.phase === "preparing" ||
        entry.item.phase === "failed"
      )
        continue;
      const requestId = entry.item.requestId ?? id;
      const receipt =
        receipts && Object.prototype.hasOwnProperty.call(receipts, requestId)
          ? receipts[requestId]
          : undefined;
      const ack = selectCommandAckByThreadAndId(state, chatId, requestId);
      const cancelled = selectCommandCancelledByThreadAndId(
        state,
        chatId,
        requestId,
      );
      if (receipt?.state === "rejected") {
        // An admitted submission was rejected by the worker, not by POST.
        dismiss(id);
      } else if (
        receipt?.state === "cancelled" ||
        ack?.accepted === false ||
        cancelled
      ) {
        clearTimer(entry);
        setPhase(
          entry,
          "failed",
          receipt?.reason ??
            (ack?.accepted === false
              ? rejectionDetail(ack.result)
              : "The queued message was cancelled."),
        );
      } else if (
        receipt != null ||
        (ack?.accepted ?? false) ||
        queue.some((item) => item.client_request_id === requestId) ||
        visibleClientMessageIds.has(id)
      ) {
        dismiss(id);
      }
    }
    stopIfSettled();
  }

  return {
    isCurrentConnection,
    revokeAuthority: () => retire(CHAT_ACCESS_LOST),
    takeArchived: (next: typeof identity) => {
      if (
        next.connection !== identity.connection ||
        next.hasRuntime !== identity.hasRuntime
      )
        return EMPTY;
      if (!retired) reconcile();
      return snapshot;
    },
    getSnapshot: () => snapshot,
    getDismissed: () => dismissed,
    dismissWarning: (requestId: string) => {
      if (!isCurrentConnection() || dismissed.includes(requestId)) return;
      dismissed = [...dismissed, requestId].slice(-MAX_DISMISSED_WARNINGS);
      for (const listener of listeners) listener();
    },
    subscribe: (listener: () => void) => {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
    dismiss,
    begin(content: SubmissionContent, id = uuidv4()) {
      const entry: Entry = { item: { ...content, phase: "preparing", id } };
      entries.set(id, entry);
      inFlight += 1;
      let released = false;
      unsubscribe ??= store.subscribe(reconcile);
      publish();
      return {
        id,
        isCurrentConnection,
        bindIncarnation(expected: string) {
          if (
            !isCurrentConnection() ||
            (incarnation && expected !== incarnation)
          )
            return false;
          incarnation = expected;
          return true;
        },
        release() {
          if (released) return;
          released = true;
          inFlight -= 1;
          stopIfSettled();
        },
        sending(requestId?: string) {
          if (!isCurrentConnection()) return;
          entry.item = { ...entry.item, requestId };
          setPhase(entry, "sending");
          entry.timer = setTimeout(() => {
            entry.timer = undefined;
            setPhase(entry, "unknown");
          }, CONFIRMATION_WAIT_MS);
          reconcile();
        },
        accepted() {
          if (!isCurrentConnection()) return;
          if (entry.item.phase !== "failed") dismiss(id);
        },
        fail(detail: string, outcomeUnknown: boolean) {
          if (!isCurrentConnection()) return;
          if (entry.item.phase === "failed") return;
          if (!entries.has(id)) return;
          clearTimer(entry);
          setPhase(entry, outcomeUnknown ? "unknown" : "failed", detail);
          stopIfSettled();
        },
      };
    },
  };
}

export function pendingSubmissionScope(
  store: AppStore,
  chatId: string,
  identity = selectPendingSubmissionIdentity(store.getState(), chatId),
): Scope {
  let scopes = registries.get(store);
  if (!scopes) registries.set(store, (scopes = new Map<string, Scope>()));
  let scope = scopes.get(chatId);
  if (!scope?.isCurrentConnection()) {
    scope = createScope(store, chatId, identity, scope?.takeArchived(identity));
    scopes.set(chatId, scope);
  }
  return scope;
}

export function beginPendingSubmission(
  store: AppStore,
  chatId: string,
  content: SubmissionContent,
  requestId?: string,
) {
  return pendingSubmissionScope(store, chatId).begin(content, requestId);
}

export function revokePendingSubmissionAuthority(
  store: AppStore,
  chatId: string,
) {
  registries.get(store)?.get(chatId)?.revokeAuthority();
}
