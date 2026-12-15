import { v4 as uuidv4 } from "uuid";
import type { AppDispatch, RootState } from "../../../app/store";
import { getEngineEndpointIdentity } from "../../../services/refact/apiUrl";
import {
  applyValidatedChatSettings,
  ChatCommandHttpError,
  ChatSettingsConflictError,
  isSettingsRevision,
  revisionPrecedes,
  updateVersionedChatSettings,
  type OrdinarySettingsPatch,
  type SettingsMutation,
} from "../../../services/refact/chatCommands";
import type { ProjectionFrame } from "../../../services/refact/eventBus/protocol";
import { captureChatOpenReset } from "../../../services/refact/eventBus/store";
import { isRecord } from "../../../utils/isRecord";
import {
  openChatForSubscription,
  replaceChatSettingsIntent,
  requestSseRefresh,
} from "./actions";
import { stageDraftSettings } from "./draftSettings";
import { selectRuntimeById } from "./selectors";
import { normalizeLegacyMode, type ChatThreadRuntime } from "./types";

export type SettingsIntent = {
  ordinary?: OrdinarySettingsPatch;
  validated?: Record<string, unknown>;
  active?: SettingsOperation;
  unresolved?: OrdinaryOperation;
  receipt?: {
    base?: string;
    revision: string;
    ordinary?: OrdinarySettingsPatch;
  };
  failure?: { detail: string; validated?: boolean };
};

type OrdinaryOperation = {
  id: string;
  kind: "ordinary";
  mutation: SettingsMutation;
};
type SettingsOperation =
  | OrdinaryOperation
  | {
      id: string;
      kind: "validated";
      patch: Record<string, unknown>;
      base?: string;
    };

const SETTINGS_CHANGED =
  "Chat settings changed. Review the current settings before editing again.";

type SettingsStore = { getState: () => RootState; dispatch: AppDispatch };

export function sameSettingsConnection(before: RootState, now: RootState) {
  if (
    before.config === now.config &&
    before.current_project === now.current_project
  )
    return true;
  return (
    getEngineEndpointIdentity(before.config) ===
      getEngineEndpointIdentity(now.config) &&
    before.config.apiKey === now.config.apiKey &&
    before.current_project.projectRoot === now.current_project.projectRoot &&
    before.current_project.name === now.current_project.name &&
    JSON.stringify(before.current_project.workspaceRoots) ===
      JSON.stringify(now.current_project.workspaceRoots) &&
    before.config.currentWorkspaceName === now.config.currentWorkspaceName
  );
}

export function ordinarySettingsPatch(
  patch: Record<string, unknown>,
): OrdinarySettingsPatch {
  return Object.fromEntries(
    Object.entries(patch).filter(
      ([field, value]) => value !== undefined && ORDINARY_FIELDS.has(field),
    ),
  );
}

const ORDINARY_FIELDS = new Set<string>([
  "model",
  "mode",
  "tool_use",
  "parallel_tool_calls",
  "context_tokens_cap",
  "auto_compression_cap",
  "include_project_info",
  "auto_enrichment_enabled",
  "auto_compact_enabled",
  "boost_reasoning",
  "reasoning_effort",
  "thinking_budget",
  "temperature",
  "frequency_penalty",
  "max_tokens",
]);

function put(
  store: SettingsStore,
  chatId: string,
  intent: SettingsIntent | undefined,
) {
  store.dispatch(replaceChatSettingsIntent({ chatId, intent }));
}

export function stageOrdinarySettings(
  store: SettingsStore,
  chatId: string,
  patch: OrdinarySettingsPatch,
) {
  const rt = selectRuntimeById(store.getState(), chatId);
  patch = ordinarySettingsPatch(patch);
  if (!rt || Boolean(rt.fresh_send_pending) || !Object.keys(patch).length)
    return;
  if (rt.draft_settings) {
    stageDraftSettings(store, chatId, patch);
    return;
  }
  const current = rt.settings_intent;
  if (current?.failure) return;
  put(store, chatId, {
    ...current,
    failure: undefined,
    unresolved: undefined,
    ordinary: {
      ...current?.ordinary,
      ...patch,
    },
    validated: current?.validated,
  });
  flushChatSettings(store, chatId);
}

export function stageValidatedSettings(
  store: SettingsStore,
  chatId: string,
  patch: Record<string, unknown>,
) {
  const rt = selectRuntimeById(store.getState(), chatId);
  if (
    !rt ||
    Boolean(rt.fresh_send_pending) ||
    Boolean(rt.draft_settings) ||
    Object.keys(patch).length === 0
  )
    return;
  const current = rt.settings_intent;
  if (current?.failure) return;
  put(store, chatId, {
    ...current,
    failure: undefined,
    unresolved: undefined,
    validated: {
      ...current?.validated,
      ...patch,
    },
    ordinary: current?.ordinary,
  });
  flushChatSettings(store, chatId);
}

export function flushChatSettings(store: SettingsStore, chatId: string) {
  const state = store.getState();
  const rt = selectRuntimeById(state, chatId);
  const intent = rt?.settings_intent;
  if (!rt || !intent || Boolean(intent.active) || Boolean(intent.failure))
    return;
  const { config } = state;
  const apiKey = config.apiKey ?? undefined;
  const base = intent.receipt?.revision ?? rt.settings_revision;
  if (!base) {
    if (rt.locally_created && !rt.snapshot_received) {
      const owner = store.dispatch(captureChatOpenReset(chatId));
      if (owner?.resuming) return;
      const opened = openChatForSubscription(store, chatId);
      void opened.catch((error: unknown) => {
        const current = selectRuntimeById(store.getState(), chatId)
          ?.settings_intent;
        if (
          current !== intent ||
          !sameSettingsConnection(state, store.getState())
        )
          return;
        put(store, chatId, {
          failure: {
            detail:
              error instanceof Error
                ? error.message
                : "Could not open the chat to update settings.",
          },
        });
      });
    }
    return;
  }
  if (intent.receipt && rt.settings_revision !== intent.receipt.revision)
    return;
  const id = uuidv4();
  const active: SettingsOperation | undefined = intent.validated
    ? { id, kind: "validated", patch: intent.validated, base }
    : intent.ordinary
      ? {
          id,
          kind: "ordinary",
          mutation: {
            expected_revision: base,
            mutation_id: id,
            patch: intent.ordinary,
          },
        }
      : undefined;
  if (!active) return;
  put(store, chatId, {
    ...intent,
    active,
    validated: undefined,
    ordinary: active.kind === "validated" ? intent.ordinary : undefined,
  });
  const findCurrent = () => {
    const now = store.getState();
    const current = selectRuntimeById(now, chatId)?.settings_intent;
    return sameSettingsConnection(state, now) && current?.active?.id === id
      ? current
      : undefined;
  };
  const finish = (revision: string | undefined) => {
    const current = findCurrent();
    if (!current) return;
    if (!revision) {
      fail(new Error("The engine did not confirm the settings revision."));
      return;
    }
    completeSettingsOperation(store, chatId, current, active, revision);
  };
  const fail = (error: unknown) => {
    const current = findCurrent();
    if (!current) return;
    const definiteRejection =
      error instanceof ChatCommandHttpError &&
      error.status >= 400 &&
      error.status < 500 &&
      error.status !== 408;
    const unresolved =
      active.kind === "ordinary" && !definiteRejection ? active : undefined;
    put(store, chatId, {
      unresolved,
      ordinary: unresolved ? current.ordinary : undefined,
      validated: unresolved ? current.validated : undefined,
      failure: {
        validated: active.kind === "validated" || Boolean(current.validated),
        detail:
          error instanceof ChatSettingsConflictError
            ? error.message
            : "Could not confirm the settings change. Refresh and review settings.",
      },
    });
    store.dispatch(requestSseRefresh({ chatId }));
  };
  const operation =
    active.kind === "ordinary"
      ? updateVersionedChatSettings(
          chatId,
          active.mutation,
          config,
          apiKey,
        ).then((result) => {
          if (result.result_revision !== result.current_revision)
            throw new ChatSettingsConflictError("");
          return result.result_revision;
        })
      : applyValidatedChatSettings(chatId, active.patch, config, apiKey);
  void operation.then(finish, fail);
}

function operationBase(operation: SettingsOperation): string | undefined {
  return operation.kind === "ordinary"
    ? operation.mutation.expected_revision
    : operation.base;
}

function completeSettingsOperation(
  store: SettingsStore,
  chatId: string,
  intent: SettingsIntent,
  operation: SettingsOperation,
  revision: string,
) {
  const rt = selectRuntimeById(store.getState(), chatId);
  if (!rt) return;
  const authoritative = rt.settings_last_observed_revision;
  const base = operationBase(operation);
  const previousReceipt = intent.receipt;
  const followsReceipt = previousReceipt?.revision === base;
  if (
    authoritative &&
    authoritative !== base &&
    authoritative !== revision &&
    !(
      followsReceipt &&
      previousReceipt &&
      (authoritative === previousReceipt.base ||
        revisionPrecedes(authoritative, previousReceipt.revision))
    )
  ) {
    put(store, chatId, {
      failure: {
        detail: SETTINGS_CHANGED,
        validated: operation.kind === "validated" || Boolean(intent.validated),
      },
    });
    store.dispatch(requestSseRefresh({ chatId }));
    return;
  }
  put(store, chatId, {
    ...intent,
    active: undefined,
    unresolved: undefined,
    failure: undefined,
    receipt:
      authoritative === revision
        ? undefined
        : {
            base: followsReceipt ? previousReceipt?.base : base,
            revision,
            ordinary:
              operation.kind === "ordinary"
                ? {
                    ...(followsReceipt ? previousReceipt?.ordinary : undefined),
                    ...operation.mutation.patch,
                  }
                : undefined,
          },
  });
  flushChatSettings(store, chatId);
}

export function confirmSettingsReceipt(
  store: SettingsStore,
  chatId: string,
  frame: ProjectionFrame,
) {
  const { payload } = frame;
  if (
    frame.type !== "delta" ||
    (frame.topic !== "chat.thread" && frame.topic !== "chat.settings") ||
    frame.scope.kind !== "project" ||
    frame.scope.chat_id !== chatId ||
    !isRecord(payload) ||
    payload.chat_id !== chatId ||
    !isRecord(payload.event)
  )
    return;
  const event = payload.event;
  if (
    event.kind !== "settings_applied" ||
    (event.status !== "applied" && event.status !== "replayed") ||
    !isSettingsRevision(event.result_revision) ||
    event.result_revision !== event.current_revision
  )
    return;
  const rt = selectRuntimeById(store.getState(), chatId);
  const intent = rt?.settings_intent;
  const operation = intent?.active ?? intent?.unresolved;
  if (
    !intent ||
    operation?.kind !== "ordinary" ||
    operation.id !== event.mutation_id
  )
    return;
  const base = operation.mutation.expected_revision;
  const revision = event.result_revision;
  // The settings CAS preserves the base for a no-op or advances exactly once.
  // revisionPrecedes also checks both token formats and the incarnation.
  if (
    revision !== base &&
    (!revisionPrecedes(base, revision) ||
      BigInt(`0x${revision.split(".")[1]}`) !==
        BigInt(`0x${base.split(".")[1]}`) + 1n)
  )
    return;

  // Only the dedicated lane can deliver a bare receipt or beat thread_updated.
  // On the sequenced thread the applied revision must already be authoritative.
  if (frame.topic === "chat.thread" && rt.settings_revision !== revision)
    return;
  const bareReceipt =
    frame.topic === "chat.settings" &&
    !(
      "type" in payload ||
      "topic" in payload ||
      "incarnation" in payload ||
      "send_seq" in payload
    );
  if (!bareReceipt) {
    const incarnation = /^([0-9a-f]{32})\.[0-9a-f]{16}$/.exec(base)?.[1];
    if (
      !incarnation ||
      payload.type !== "send_event" ||
      payload.topic !== "chat.settings" ||
      payload.incarnation !== incarnation ||
      typeof payload.send_seq !== "number" ||
      !Number.isSafeInteger(payload.send_seq) ||
      payload.send_seq <= 0 ||
      event.changed !== (event.status === "applied" && revision !== base)
    )
      return;
  }
  completeSettingsOperation(store, chatId, intent, operation, revision);
}

export function preserveVisibleOrdinaryIntent(rt: ChatThreadRuntime) {
  const intent = rt.settings_intent;
  if (!intent || intent.failure) return;
  const active = intent.active;
  const activePatch =
    active?.kind === "ordinary" &&
    (!rt.settings_last_observed_revision ||
      rt.settings_last_observed_revision === operationBase(active))
      ? active.mutation.patch
      : undefined;
  const { mode, ...patch } = ordinarySettingsPatch({
    ...intent.receipt?.ordinary,
    ...activePatch,
    ...intent.ordinary,
  });
  Object.assign(
    rt.thread,
    Object.fromEntries(
      Object.entries(patch).map(([key, value]) => [key, value ?? undefined]),
    ),
  );
  if (mode !== undefined) rt.thread.mode = normalizeLegacyMode(mode);
}

export function reconcileSettingsObservation(
  rt: ChatThreadRuntime,
  freshSnapshot: boolean,
) {
  const intent = rt.settings_intent;
  if (!intent) return;
  const observed = rt.settings_revision;
  if (!observed) return;
  const receipt = intent.receipt;
  if (receipt?.revision === observed) {
    intent.receipt = undefined;
  } else if (
    receipt &&
    observed !== receipt.base &&
    !revisionPrecedes(observed, receipt.revision)
  ) {
    rt.settings_intent = undefined;
    return;
  }
  if (freshSnapshot && intent.failure) {
    intent.failure = undefined;
    intent.unresolved = undefined;
    if (
      !intent.ordinary &&
      !intent.validated &&
      !intent.receipt &&
      !intent.active
    )
      rt.settings_intent = undefined;
  }
}
