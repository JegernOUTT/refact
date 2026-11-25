import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useSyncExternalStore,
} from "react";
import { useStore } from "react-redux";
import type { ThunkAction, UnknownAction } from "@reduxjs/toolkit";
import type { AppStore, RootState } from "../../app/store";
import { topicKeyId } from "../../services/refact/eventBus/protocol";
import { isReview, isStackManifest } from "../../services/refact/review";
import { selectRuntimeById } from "../Chat/Thread/selectors";
import { newRequestKey } from "./model";
import {
  hasReviewRestTarget,
  isStaleReviewRead,
  isReviewNativeTargetBlocked,
  reviewCutEpoch,
  reviewTargetEpoch,
  withReviewRead,
} from "./reviewAdmission";

/** True while the canvas shows stored data that could not be refreshed. */
export const ReviewReadOnlyContext = createContext(false);
type IsReviewCutCurrent = () => boolean;
type PinReviewCut = () => IsReviewCutCurrent | undefined;
export const ReviewAuthorityContext = createContext<PinReviewCut | null>(null);
export const ReviewCacheOwnerContext = createContext<string | undefined>(
  undefined,
);

type ReviewCacheScope = {
  resourceId: string;
  variant?: "chat" | "stack";
};

type ReviewStore = {
  getState: () => RootState;
  subscribe: (listener: () => void) => () => void;
  dispatch: AppStore["dispatch"];
};

function useReviewStore(): ReviewStore {
  return useStore.withTypes<AppStore>()();
}

export function useReviewNativeTargetBlocked() {
  const { getState, subscribe } = useReviewStore();
  const current = useCallback(
    () => isReviewNativeTargetBlocked(getState),
    [getState],
  );
  return useSyncExternalStore(subscribe, current);
}

export function useReviewCacheOwner(
  resourceId: string,
  variant: ReviewCacheScope["variant"],
  chatId: string,
  viewId: string | undefined,
  stackId?: string | null,
  memberId?: string,
  threadId?: string,
  contributionId?: string,
) {
  const store = useReviewStore();
  const owner = useMemo(() => {
    let token: string | undefined;
    let identityKey: string | undefined;
    let target: number | undefined;
    const scopes: ReviewCacheScope[] = [{ resourceId, variant }];
    if (stackId !== undefined)
      scopes.push({ resourceId: chatId, variant: "stack" });
    const binds = (scope: ReviewCacheScope, payload: unknown) => {
      if (scope.variant === "stack") {
        if (stackId === null) return payload === null;
        if (!isStackManifest(payload) || payload.owner_chat_id !== chatId)
          return false;
        if (memberId === undefined) {
          if (variant === "stack") return payload.id === viewId;
          return (
            payload.id === stackId &&
            payload.members.every((member) => member.review_id !== viewId)
          );
        }
        return (
          payload.id === (variant === "stack" ? viewId : stackId) &&
          (payload.scope_choice.scope === "whole" ||
            payload.scope_choice.selected_member_id === memberId) &&
          payload.members.some(
            (member) =>
              member.id === memberId &&
              (variant === "stack" || member.review_id === viewId) &&
              member.state === "ready",
          )
        );
      }
      return (
        isReview(payload) &&
        payload.owner_chat_id === chatId &&
        payload.id === viewId &&
        (threadId === undefined ||
          payload.threads.some(
            (thread) =>
              thread.id === threadId &&
              thread.contributions.some(
                (contribution) =>
                  contribution.id === contributionId &&
                  contribution.thread_id === threadId &&
                  Boolean(contribution.blocks?.length),
              ),
          ))
      );
    };
    const matches = new WeakMap<object, boolean>();
    const getSnapshot = () => {
      const { status, identity, byKey } = store.getState().eventBus;
      const projectId = identity?.project_id;
      const identityNow = JSON.stringify(identity);
      const targetNow = reviewTargetEpoch(store.getState);
      if (identityKey !== identityNow || target !== targetNow) {
        token = undefined;
        identityKey = identityNow;
        target = targetNow;
      }
      if (
        viewId === undefined ||
        target === undefined ||
        !projectId ||
        (status !== "connected" && status !== "reconnecting")
      ) {
        token = undefined;
        return;
      }
      let fresh = status === "connected";
      for (const scope of scopes) {
        const key = topicKeyId({
          topic: "review.status",
          scope: {
            kind: "project",
            project_id: projectId,
            resource_id: scope.resourceId,
            variant: scope.variant,
          },
        });
        const projection = byKey[key];
        if (
          !projection?.ready ||
          projection.error !== undefined ||
          projection.frame?.type !== "snapshot"
        ) {
          token = undefined;
          return;
        }
        const frame = projection.frame;
        const matchesOwner = matches.get(frame) ?? binds(scope, frame.payload);
        matches.set(frame, matchesOwner);
        if (!matchesOwner) {
          token = undefined;
          return;
        }
        if (projection.refreshing ?? false) fresh = false;
      }
      if (fresh) token ??= newRequestKey();
      return token;
    };
    const subscribe = (listener: () => void) =>
      store.subscribe(() => {
        const before = token;
        if (getSnapshot() !== before) listener();
      });
    return { getSnapshot, subscribe };
  }, [
    store,
    resourceId,
    variant,
    chatId,
    viewId,
    stackId,
    memberId,
    threadId,
    contributionId,
  ]);
  return useSyncExternalStore(owner.subscribe, owner.getSnapshot);
}

export function useReviewAuthority() {
  const authority = useContext(ReviewAuthorityContext);
  const readOnly = useContext(ReviewReadOnlyContext);
  return useCallback(
    () => (readOnly ? undefined : authority?.()),
    [authority, readOnly],
  );
}

export function usePinReviewCut(
  chatId: string,
  variant: "stack" | "chat" | undefined,
  resourceId: string,
  rendered: object | null | undefined,
  requireTranscript: boolean,
  parent?: PinReviewCut,
): PinReviewCut {
  const store = useReviewStore();
  const activeCut = useRef<PinReviewCut>();
  const pin: PinReviewCut = useCallback(() => {
    if (activeCut.current !== pin || rendered === undefined) return;
    const target = reviewTargetEpoch(store.getState);
    const cut = reviewCutEpoch(store.getState);
    if (target === undefined || !hasReviewRestTarget(store.getState)) return;
    const parentCurrent = parent?.();
    if (parent && !parentCurrent) return;
    const current = () => {
      const state = store.getState();
      const { identity, status, byKey } = state.eventBus;
      if (
        reviewTargetEpoch(store.getState) !== target ||
        reviewCutEpoch(store.getState) !== cut ||
        !hasReviewRestTarget(store.getState) ||
        status !== "connected" ||
        !identity?.project_id ||
        (requireTranscript &&
          !selectRuntimeById(state, chatId)?.snapshot_received)
      )
        return;
      const id = topicKeyId({
        topic: "review.status",
        scope: {
          kind: "project",
          project_id: identity.project_id,
          resource_id: resourceId,
          variant,
        },
      });
      const projection = byKey[id];
      const frame = projection?.frame;
      if (
        !projection?.ready ||
        (projection.refreshing ?? false) ||
        projection.error !== undefined ||
        frame?.type !== "snapshot" ||
        frame.payload !== rendered
      )
        return;
      return frame;
    };
    const frame = current();
    if (!frame) return;
    return (): boolean =>
      activeCut.current === pin &&
      (!parentCurrent || parentCurrent()) &&
      current() === frame;
  }, [store, chatId, variant, resourceId, rendered, requireTranscript, parent]);
  useLayoutEffect(() => {
    activeCut.current = pin;
    return () => {
      activeCut.current = undefined;
    };
  }, [pin]);
  return pin;
}

type ReadSubscription = { unsubscribe: () => void };

export function useReviewCacheArgs<Arg extends object>(args: Arg) {
  const cacheOwner = useContext(ReviewCacheOwnerContext);
  return useMemo(() => ({ ...args, cacheOwner }), [args, cacheOwner]);
}

type ReviewReadEndpoint<Arg> = {
  initiate: (
    arg: Arg,
    options?: { forceRefetch: boolean },
  ) => ThunkAction<ReadSubscription, RootState, unknown, UnknownAction>;
  select: (arg: Arg) => (state: RootState) => {
    isError: boolean;
    error?: unknown;
  };
};

export function useReviewReadSubscription<Arg>(
  endpoint: ReviewReadEndpoint<Arg>,
  args: Arg,
  enabled: boolean,
  error: unknown,
) {
  const pin = useReviewAuthority();
  const cacheOwner = useContext(ReviewCacheOwnerContext);
  const { dispatch, getState } = useReviewStore();
  const subscription = useRef<ReadSubscription>();
  useEffect(
    () => () => {
      subscription.current?.unsubscribe();
      subscription.current = undefined;
    },
    [endpoint, args, enabled, dispatch],
  );
  useEffect(() => {
    if (!enabled || cacheOwner === undefined) return;
    const current = pin();
    if (!current) return;
    if (subscription.current && !isStaleReviewRead(error)) return;
    const live = endpoint.select(args)(getState());
    const retry = live.isError && isStaleReviewRead(live.error);
    if (subscription.current && !retry) return;
    if (retry) subscription.current?.unsubscribe();
    subscription.current = withReviewRead(getState, cacheOwner, current, () =>
      dispatch(endpoint.initiate(args, { forceRefetch: retry })),
    );
  }, [endpoint, args, enabled, dispatch, getState, pin, cacheOwner, error]);
}

export function useReviewReadOnly(): boolean {
  const readOnly = useContext(ReviewReadOnlyContext);
  const authority = useContext(ReviewAuthorityContext);
  return readOnly || authority === null;
}
