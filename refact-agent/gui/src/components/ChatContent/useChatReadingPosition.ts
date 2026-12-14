import { useCallback, useMemo, useState, useSyncExternalStore } from "react";
import { useStore } from "react-redux";
import type { AppStore } from "../../app/store";
import { selectRuntimeById } from "../../features/Chat/Thread/selectors";
import { surfaceSessionScope } from "../../features/Workspace/surfaceSessionState";
import { useAppSelector } from "../../hooks/useAppSelector";
import { browserShellGeneration } from "../../services/refact/browserShellGeneration";
import {
  getEventBusAccount,
  watchEventBusAccount,
} from "../../services/refact/eventBus/account";
import type { Position } from "./useTrajectoryNavigation";

const POSITIONS = 48;
type Bookmark = { position: Position; open: Map<string, boolean> };
const positions = new WeakMap<AppStore, Map<string, Bookmark>>();

export function useChatSessionKey(chatId: string, enabled = true) {
  const account = useSyncExternalStore(
    watchEventBusAccount,
    getEventBusAccount,
  );
  return useAppSelector((state) => {
    if (!enabled) return "";
    const runtime = selectRuntimeById(state, chatId);
    return JSON.stringify([
      surfaceSessionScope(state),
      state.config.currentWorkspaceName,
      browserShellGeneration(state),
      account,
      chatId,
      runtime?.engine_instance_id,
      runtime?.submission_incarnation,
    ]);
  });
}

export function useChatReadingPosition(chatId: string, start: number) {
  const store = useStore.withTypes<AppStore>()();
  const sessionKey = useChatSessionKey(chatId);
  const initial = useMemo(
    () => positions.get(store)?.get(sessionKey),
    [store, sessionKey],
  );
  const initialView = () => ({
    sessionKey,
    trace: initial?.position.trace ?? false,
    pending: Boolean(initial?.position.location),
  });
  const [stored, setView] = useState(initialView);
  const view = stored.sessionKey === sessionKey ? stored : initialView();
  if (view !== stored) setView(view);
  const trace = view.trace;
  const restore = view.pending ? initial?.position : undefined;
  const setTrace = useCallback(
    (next: boolean) => setView({ sessionKey, trace: next, pending: false }),
    [sessionKey],
  );
  const finish = useCallback(
    () =>
      setView((prev) =>
        prev.sessionKey === sessionKey && prev.pending
          ? { ...prev, pending: false }
          : prev,
      ),
    [sessionKey],
  );
  const save = useCallback(
    (position: Position, open: Map<string, boolean>) => {
      if (restore !== undefined || (!position.location && !position.latest))
        return;
      const saved = positions.get(store) ?? new Map<string, Bookmark>();
      const location = position.location;
      const absolute = location && {
        ...location,
        messageIndex: start + location.messageIndex,
      };
      saved.delete(sessionKey);
      if (saved.size >= POSITIONS)
        saved.delete(saved.keys().next().value ?? "");
      saved.set(sessionKey, {
        position: { ...position, location: absolute },
        open: new Map(open),
      });
      positions.set(store, saved);
    },
    [restore, sessionKey, start, store],
  );
  const position = useMemo(
    () =>
      restore?.location && {
        ...restore,
        location: {
          ...restore.location,
          messageIndex: restore.location.messageIndex - start,
        },
      },
    [restore, start],
  );
  return {
    sessionKey,
    trace,
    setTrace,
    save,
    finish,
    position,
    restoreIndex: restore?.location?.messageIndex,
    open: initial?.open,
  };
}
