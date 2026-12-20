import { useCallback, useMemo, useSyncExternalStore } from "react";
import { useStore } from "react-redux";
import type { AppStore } from "../../app/store";
import { isLocalDraftChatId } from "../Chat/Thread/draftSettings";
import type { AutomationOp } from "./automation";
import {
  IDLE_AUTOMATION,
  automationState,
  dismissAutomationError,
  refreshAutomation,
  runAutomation,
  subscribeAutomation,
  type ChatAutomationState,
} from "./automationStore";

export type ChatAutomation = ChatAutomationState & {
  run: (op: AutomationOp, args?: Record<string, unknown>) => Promise<boolean>;
  refresh: () => void;
  dismissError: () => void;
};

const useAppStore = useStore.withTypes<AppStore>();
const noSubscription = () => () => undefined;
const idle = () => IDLE_AUTOMATION;

/**
 * One chat's desktop, feeds and workflow progress, shared by every caller.
 * Local drafts have no engine chat yet and stay idle.
 */
export function useChatAutomation(
  chatId: string | null | undefined,
  enabled = true,
): ChatAutomation {
  const store = useAppStore();
  const key = enabled && chatId && !isLocalDraftChatId(chatId) ? chatId : null;
  const subscribe = useMemo(
    () =>
      key === null
        ? noSubscription
        : (listener: () => void) => subscribeAutomation(store, key, listener),
    [store, key],
  );
  const read = useMemo(
    () => (key === null ? idle : () => automationState(store, key)),
    [store, key],
  );
  const state = useSyncExternalStore(subscribe, read, read);
  const run = useCallback(
    (op: AutomationOp, args?: Record<string, unknown>) =>
      key === null
        ? Promise.resolve(false)
        : runAutomation(store, key, op, args),
    [store, key],
  );
  const refresh = useCallback(() => {
    if (key !== null) refreshAutomation(store, key);
  }, [store, key]);
  const dismissError = useCallback(() => {
    if (key !== null) dismissAutomationError(store, key);
  }, [store, key]);
  return useMemo(
    () => ({ ...state, run, refresh, dismissError }),
    [state, run, refresh, dismissError],
  );
}
