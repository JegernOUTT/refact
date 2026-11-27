import { v4 as uuidv4 } from "uuid";
import type { AppDispatch, RootState } from "../../../app/store";
import { getEngineEndpointIdentity } from "../../../services/refact/apiUrl";
import {
  applyValidatedChatSettings,
  ChatCommandHttpError,
  ChatSettingsConflictError,
  revisionPrecedes,
  updateVersionedChatSettings,
  type OrdinarySettingsPatch,
  type SendSettings,
  type SettingsMutation,
  type SettingsMutationResult,
} from "../../../services/refact/chatCommands";
import { replaceChatSettingsIntent, requestSseRefresh } from "./actions";
import { selectRuntimeById } from "./selectors";
import { normalizeLegacyMode, type ChatThreadRuntime } from "./types";

export type SettingsIntent = {
  ordinary?: OrdinarySettingsPatch;
  deferOrdinary?: boolean;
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
  "Chat settings changed. Review the current settings before sending again.";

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

export function settingsForSend(
  rt: ChatThreadRuntime | null | undefined,
  base = rt?.settings_revision,
  requested?: OrdinarySettingsPatch,
): SendSettings {
  if (!base) {
    throw new Error(
      "Chat settings are still loading. Try sending again when they are ready.",
    );
  }
  const intent = rt?.settings_intent;
  if (intent?.failure?.validated) throw new Error(intent.failure.detail);
  if (Boolean(intent?.validated) || intent?.active?.kind === "validated") {
    throw new Error(
      "The latest settings are not confirmed yet. Review them before sending again.",
    );
  }
  const revision =
    base === rt?.settings_revision ? intent?.receipt?.revision ?? base : base;
  if (intent?.failure) return { revision };
  if (intent?.active?.kind === "ordinary") {
    return !intent.ordinary &&
      !requested &&
      intent.active.mutation.expected_revision === revision
      ? { pending_patch: intent.active.mutation }
      : { revision };
  }
  const patch = { ...intent?.ordinary, ...requested };
  return Object.keys(patch).length > 0
    ? {
        pending_patch: {
          expected_revision: revision,
          mutation_id: uuidv4(),
          patch,
        },
      }
    : { revision };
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
  "code_mode_enabled",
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

export function stageInitialChatSettings(
  store: SettingsStore,
  chatId: string,
  patch: Record<string, unknown>,
) {
  stageOrdinarySettings(store, chatId, ordinarySettingsPatch(patch), true);
}

export function stageOrdinarySettings(
  store: SettingsStore,
  chatId: string,
  patch: OrdinarySettingsPatch,
  defer = false,
) {
  const rt = selectRuntimeById(store.getState(), chatId);
  patch = ordinarySettingsPatch(patch);
  if (!rt || !Object.keys(patch).length) return;
  const current = rt.settings_intent;
  if (current?.failure) return;
  put(store, chatId, {
    ...current,
    failure: undefined,
    unresolved: undefined,
    deferOrdinary:
      defer || current?.deferOrdinary === true || !rt.settings_revision,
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
  if (!rt || Object.keys(patch).length === 0) return;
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
  if (
    !base ||
    (intent.receipt && rt.settings_revision !== intent.receipt.revision)
  )
    return;
  const id = uuidv4();
  const active: SettingsOperation | undefined = intent.validated
    ? { id, kind: "validated", patch: intent.validated, base }
    : intent.ordinary && !intent.deferOrdinary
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
            : "Could not confirm the settings change. Refresh and review settings before sending.",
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

export function confirmSettingsFromSend(
  store: SettingsStore,
  chatId: string,
  result: SettingsMutationResult,
) {
  const intent = selectRuntimeById(store.getState(), chatId)?.settings_intent;
  const operation = intent?.active ?? intent?.unresolved;
  if (
    !intent ||
    operation?.kind !== "ordinary" ||
    operation.id !== result.mutation_id ||
    result.result_revision !== result.current_revision
  )
    return;
  completeSettingsOperation(
    store,
    chatId,
    intent,
    operation,
    result.result_revision,
  );
}

export function reserveSettingsForSend(
  store: SettingsStore,
  chatId: string,
  settings: SendSettings,
) {
  if (!settings.pending_patch) return;
  const intent = selectRuntimeById(store.getState(), chatId)?.settings_intent;
  if (intent?.active) return;
  put(store, chatId, {
    ...intent,
    ordinary: undefined,
    deferOrdinary: undefined,
    active: {
      id: settings.pending_patch.mutation_id,
      kind: "ordinary",
      mutation: settings.pending_patch,
    },
  });
}

export function rejectSettingsFromSend(
  store: SettingsStore,
  chatId: string,
  id: string,
  conflict: boolean,
) {
  const intent = selectRuntimeById(store.getState(), chatId)?.settings_intent;
  const operation = intent?.active;
  if (!intent || operation?.kind !== "ordinary" || operation.id !== id) return;
  put(
    store,
    chatId,
    conflict
      ? {
          failure: {
            detail: SETTINGS_CHANGED,
            validated: Boolean(intent.validated),
          },
        }
      : {
          ...intent,
          active: undefined,
          unresolved: operation,
          failure: {
            detail:
              "Could not confirm the settings change. Refresh and review settings before sending.",
          },
        },
  );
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
