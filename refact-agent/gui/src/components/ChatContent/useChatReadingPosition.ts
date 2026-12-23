import {
  useCallback,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  useSyncExternalStore,
} from "react";
import { useStore } from "react-redux";
import type { AppStore } from "../../app/store";
import { surfaceSessionScope } from "../../features/Workspace/surfaceSessionState";
import { useAppSelector } from "../../hooks/useAppSelector";
import { browserShellGeneration } from "../../services/refact/browserShellGeneration";
import {
  getEventBusAccount,
  watchEventBusAccount,
} from "../../services/refact/eventBus/account";
import type { Position } from "./useTrajectoryNavigation";

const POSITIONS = 48;
type Bookmark = {
  position: Position;
  open: Map<string, boolean>;
  /** Rows to leave unfolded around the reader. */
  held?: ReadonlySet<string>;
};
type View = {
  sessionKey: string;
  start: number;
  bookmark?: Bookmark;
  trace: boolean;
  /** The bookmark is yet to be reached. */
  pending: boolean;
  /** The window moved under the reader, who is sent back to where they were. */
  moved?: "leaving" | "returning";
};
const positions = new WeakMap<AppStore, Map<string, Bookmark>>();

export function useChatSessionKey(chatId: string, enabled = true) {
  const account = useSyncExternalStore(
    watchEventBusAccount,
    getEventBusAccount,
  );
  return useAppSelector((state) => {
    if (!enabled) return "";
    return JSON.stringify([
      surfaceSessionScope(state),
      state.config.currentWorkspaceName,
      browserShellGeneration(state),
      account,
      chatId,
    ]);
  });
}

export function useChatReadingPosition(
  chatId: string,
  start: number,
  detached = false,
) {
  const store = useStore.withTypes<AppStore>()();
  const sessionKey = useChatSessionKey(chatId);
  const arrive = (): View => {
    const bookmark = positions.get(store)?.get(sessionKey);
    return {
      sessionKey,
      start,
      bookmark,
      trace: bookmark?.position.trace ?? false,
      pending: Boolean(bookmark?.position.location),
    };
  };
  const [stored, setView] = useState(arrive);
  let view = stored.sessionKey === sessionKey ? stored : arrive();
  // The engine cuts a new window when it reopens a chat that has grown, which
  // can drop the rows being read. Unmount the list, which saves the place, and
  // restore it as after a chat switch.
  if (view.start !== start)
    view = {
      ...view,
      start,
      moved: detached && !view.pending ? "leaving" : view.moved,
    };
  if (view !== stored) setView(view);
  const leaving = view.moved === "leaving";
  const saved = useRef<Bookmark>();
  useLayoutEffect(() => {
    if (!leaving) return;
    const bookmark = saved.current;
    setView((prev) =>
      bookmark?.position.location
        ? { ...prev, bookmark, pending: true, moved: "returning" }
        : { ...prev, moved: undefined },
    );
  }, [leaving, start]);
  // Only a place saved in the commit that moved the window counts.
  useLayoutEffect(() => {
    saved.current = undefined;
  });
  const { trace, bookmark } = view;
  const restore = view.pending ? bookmark?.position : undefined;
  const setTrace = useCallback(
    (next: boolean) =>
      setView((prev) => ({ ...prev, trace: next, pending: false })),
    [],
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
    (
      position: Position,
      open: Map<string, boolean>,
      unfolded?: ReadonlySet<string>,
    ) => {
      if (restore !== undefined || (!position.location && !position.latest))
        return;
      const kept = positions.get(store) ?? new Map<string, Bookmark>();
      const location = position.location;
      const absolute = location && {
        ...location,
        messageIndex: start + location.messageIndex,
      };
      const held = new Set(unfolded);
      if (location && !location.grouped) held.add(location.memberKey);
      kept.delete(sessionKey);
      if (kept.size >= POSITIONS) kept.delete(kept.keys().next().value ?? "");
      const next = {
        position: { ...position, location: absolute },
        open: new Map(open),
        held: location && held,
      };
      kept.set(sessionKey, next);
      positions.set(store, kept);
      saved.current = next;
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
    leaving,
    returning: restore !== undefined && view.moved === "returning",
    open: bookmark?.open,
    held: bookmark?.held,
  };
}
