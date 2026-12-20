import {
  useCallback,
  useContext,
  useEffect,
  useState,
  useSyncExternalStore,
} from "react";
import { useStore } from "react-redux";
import type { AppStore } from "../../app/store";
import { useAppSelector } from "../../hooks/useAppSelector";
import { useSessionPermissions } from "../Auth/AuthGate/authPermissions";
import { withFreshChat } from "../Chat/Thread/actions";
import {
  draftConnectionUsable,
  isLocalDraftChatId,
} from "../Chat/Thread/draftSettings";
import { selectRuntimeById } from "../Chat/Thread/selectors";
import { VoiceContext } from "../VoiceCall/voiceContext";
import { hasUsableEngineEndpoint } from "../../services/refact/apiUrl";
import { watchEventBusAccount } from "../../services/refact/eventBus/account";
import { fetchAutomationStatus, type AutomationDesktop } from "./automation";
import {
  automationConnection,
  automationScope,
  runAutomation,
} from "./automationStore";
import { useChatAutomation } from "./useChatAutomation";

const useAppStore = useStore.withTypes<AppStore>();

export type ComputerUse = {
  /** Show the control: the host may run it and the engine reports a desktop. */
  visible: boolean;
  enabled: boolean;
  /** Why it cannot start, when the engine says it is unavailable. */
  reason: string | null;
  busy: boolean;
  toggle: () => Promise<boolean>;
};

const UNAVAILABLE = "Computer use isn't available on this engine.";

/**
 * Counts the event bus connecting again after an outage while `active`: the
 * reconnect that follows an engine restart. A first connect is not one.
 */
function useBusReconnects(active: boolean): number {
  const store = useAppStore();
  const [reconnects, setReconnects] = useState(0);
  useEffect(() => {
    if (!active) return;
    const status = () => store.getState().eventBus.status;
    const down = () => status() === "reconnecting" || status() === "failed";
    let outage = down();
    return store.subscribe(() => {
      if (down()) outage = true;
      else if (outage && status() === "connected") {
        outage = false;
        setReconnects((count) => count + 1);
      }
    });
  }, [store, active]);
  return reconnects;
}

/**
 * Whether this engine can run a desktop, for a draft that has no engine chat
 * to ask yet. An answer counts only for the engine, key, project and account
 * it was asked with: a change asks again and drops the answer in flight.
 * Until this identity has an answer, a reconnect asks again, so a failed ask
 * recovers once the engine is back. Nothing polls or retries on a timer.
 */
function useDraftDesktop(active: boolean): AutomationDesktop | undefined {
  const store = useAppStore();
  const subscribe = useCallback(
    (listener: () => void) => {
      if (!active) return () => undefined;
      const unsubscribe = store.subscribe(listener);
      const unwatch = watchEventBusAccount(listener);
      return () => {
        unsubscribe();
        unwatch();
      };
    },
    [store, active],
  );
  const scope = useSyncExternalStore(subscribe, () =>
    active ? automationScope(store.getState()) : null,
  );
  const reconnects = useBusReconnects(active);
  const [answer, setAnswer] = useState<{
    scope: string;
    desktop: AutomationDesktop;
  }>();
  const confirmed = answer !== undefined && answer.scope === scope;
  const attempt = confirmed ? null : reconnects;
  useEffect(() => {
    if (scope === null) {
      // The next draft asks afresh.
      setAnswer(undefined);
      return;
    }
    if (attempt === null) return;
    const state = store.getState();
    if (
      !hasUsableEngineEndpoint(state.config) ||
      automationScope(state) !== scope
    )
      return;
    const controller = new AbortController();
    void fetchAutomationStatus(
      automationConnection(state),
      controller.signal,
    ).then(
      ({ desktop }) => {
        if (!controller.signal.aborted) setAnswer({ scope, desktop });
      },
      // Unconfirmed availability offers no control, like a chat that fails
      // to load, until a reconnect asks again.
      () => undefined,
    );
    return () => controller.abort();
  }, [store, scope, attempt]);
  return answer && answer.scope === scope ? answer.desktop : undefined;
}

/**
 * One user-started desktop session per chat. A draft has no engine chat yet:
 * the engine-wide status says whether it can run a desktop, and starting there
 * first creates the chat exactly like a first Send, then starts the desktop for
 * the real chat id.
 */
export function useComputerUse(chatId: string): ComputerUse {
  const store = useAppStore();
  const { manageHostRuntime } = useSessionPermissions();
  const automation = useChatAutomation(chatId);
  const [creating, setCreating] = useState(false);
  const draft = isLocalDraftChatId(chatId);
  // A draft can only become a chat over a usable connection, once at a time.
  const draftBlocked = useAppSelector(
    (state) =>
      draft &&
      (!draftConnectionUsable(state) ||
        Boolean(selectRuntimeById(state, chatId)?.draft_settings?.creating)),
  );
  const draftDesktop = useDraftDesktop(draft && manageHostRuntime);
  const desktop = draft ? draftDesktop : automation.snapshot?.desktop;
  // A draft has no desktop session yet, whatever the engine-wide status says.
  const enabled = !draft && desktop?.enabled === true;
  const reason =
    desktop && !desktop.available && !enabled
      ? desktop.reason ?? UNAVAILABLE
      : null;
  const visible =
    manageHostRuntime &&
    desktop !== undefined &&
    (draft || !automation.unavailable);
  // Creating the chat is only worth it for a desktop the engine can run.
  const startable = draft && desktop?.available === true;
  const { run } = automation;
  const toggle = useCallback(async () => {
    if (!draft) return run(enabled ? "desktop_stop" : "desktop_start");
    if (!startable) return false;
    setCreating(true);
    try {
      return await withFreshChat(store, chatId, (realId) =>
        runAutomation(store, realId, "desktop_start"),
      );
    } finally {
      setCreating(false);
    }
  }, [draft, startable, run, enabled, store, chatId]);
  return {
    visible,
    enabled,
    reason,
    busy: automation.busy || creating || draftBlocked,
    toggle,
  };
}

const noSubscription = () => () => undefined;

/** A voice call is live in this chat; its dock then owns automation controls. */
export function useVoiceOwnsAutomation(chatId: string): boolean {
  const voice = useContext(VoiceContext);
  return useSyncExternalStore(voice?.subscribe ?? noSubscription, () =>
    Boolean(
      voice &&
        voice.owner() === chatId &&
        voice.snapshot().phase !== "disconnected",
    ),
  );
}
