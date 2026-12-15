import { confirmSettingsReceipt } from "../Thread/versionedSettings";
import { selectCurrentRuntime } from "../Thread/selectors";
import { subscribeToBus } from "../../../services/refact/eventBus/store";
import {
  decodeSubmissionReceipt,
  observeSubmissionReceipt,
  observeSubmissionSnapshot,
} from "../Thread/actions";
import { useEffect, useMemo, useRef, useSyncExternalStore } from "react";
import { shallowEqual, useStore } from "react-redux";
import type { AppStore } from "../../../app/store";
import { useAppSelector } from "../../../hooks/useAppSelector";
import {
  pendingChatInterests,
  pendingSubmissionScope,
  revokePendingSubmissionAuthority,
  selectPendingSubmissionIdentity,
} from "./state";

const useAppStore = useStore.withTypes<AppStore>();

export function usePendingSubmissions(chatId: string) {
  const store = useAppStore();
  const identity = useAppSelector(
    (state) => selectPendingSubmissionIdentity(state, chatId),
    shallowEqual,
  );
  const scope = pendingSubmissionScope(store, chatId, identity);
  const submissions = useSyncExternalStore(scope.subscribe, scope.getSnapshot);
  const dismissed = useSyncExternalStore(scope.subscribe, scope.getDismissed);
  return {
    submissions,
    dismiss: scope.dismiss,
    dismissed,
    dismissWarning: scope.dismissWarning,
  };
}

export function useSubmissionReceiptSubscriptions() {
  const store = useAppStore();
  const currentChatId = useAppSelector((state) => {
    const runtime = selectCurrentRuntime(state);
    if (!runtime) return undefined;
    const admitted =
      runtime.snapshot_received ||
      Boolean(runtime.fresh_settings_revision) ||
      Boolean(runtime.settings_revision);
    return admitted ? runtime.thread.id : undefined;
  });
  const tracker = useMemo(() => {
    const { listeners } = pendingChatInterests(store);
    return {
      subscribe: (listener: () => void) => {
        listeners.add(listener);
        return () => {
          listeners.delete(listener);
        };
      },
      getSnapshot: () => pendingChatInterests(store).snapshot,
    };
  }, [store]);
  const pendingChats = useSyncExternalStore(
    tracker.subscribe,
    tracker.getSnapshot,
  );
  const subscriptions = useRef(new Map<string, () => void>());
  useEffect(
    () => () => {
      for (const unsubscribe of subscriptions.current.values()) unsubscribe();
      subscriptions.current.clear();
    },
    [store],
  );
  useEffect(() => {
    const wanted = new Set(pendingChats);
    if (currentChatId) wanted.add(currentChatId);
    for (const [chatId, unsubscribe] of subscriptions.current) {
      if (wanted.has(chatId)) continue;
      unsubscribe();
      subscriptions.current.delete(chatId);
    }
    for (const chatId of wanted) {
      if (subscriptions.current.has(chatId)) continue;
      const revoke = (payload: unknown) => {
        if (
          payload &&
          typeof payload === "object" &&
          "code" in payload &&
          (payload.code === "revoked" || payload.code === "unauthorized")
        )
          revokePendingSubmissionAuthority(store, chatId);
      };
      const stopSubmission = store.dispatch(
        subscribeToBus(
          { topic: "chat.submission", chat_id: chatId },
          (frame) => {
            if (frame.type === "unavailable") {
              revoke(frame.payload);
              return;
            }
            const payload = frame.payload;
            if (
              frame.type === "snapshot" &&
              payload &&
              typeof payload === "object" &&
              "chat_id" in payload &&
              payload.chat_id === chatId &&
              "submissions" in payload &&
              Array.isArray(payload.submissions)
            ) {
              const receipts = (payload.submissions as unknown[]).flatMap(
                (item) => {
                  const receipt = decodeSubmissionReceipt(item);
                  return receipt ? [receipt] : [];
                },
              );
              store.dispatch(observeSubmissionSnapshot({ chatId, receipts }));
              return;
            }
            if (
              !payload ||
              typeof payload !== "object" ||
              !("incarnation" in payload) ||
              typeof payload.incarnation !== "string" ||
              !/^[0-9a-f]{32}$/.test(payload.incarnation) ||
              !("chat_id" in payload) ||
              payload.chat_id !== chatId ||
              !("send_seq" in payload) ||
              !Number.isSafeInteger(payload.send_seq) ||
              typeof payload.send_seq !== "number" ||
              !("event" in payload)
            )
              return;
            const receipt = decodeSubmissionReceipt(payload.event);
            if (receipt)
              store.dispatch(
                observeSubmissionReceipt({
                  chatId,
                  incarnation: payload.incarnation,
                  sequence: payload.send_seq,
                  receipt,
                }),
              );
          },
        ),
      );
      const stopSettings = store.dispatch(
        subscribeToBus({ topic: "chat.settings", chat_id: chatId }, (frame) => {
          if (frame.type === "unavailable") revoke(frame.payload);
          else confirmSettingsReceipt(store, chatId, frame);
        }),
      );
      subscriptions.current.set(chatId, () => {
        stopSubmission();
        stopSettings();
      });
    }
  }, [currentChatId, pendingChats, store]);
}
