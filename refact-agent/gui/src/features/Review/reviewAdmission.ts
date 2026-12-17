import {
  isFulfilled,
  isPending,
  isRejected,
  type Middleware,
} from "@reduxjs/toolkit";
import type { RootState } from "../../app/store";
import {
  getEngineEndpointIdentity,
  hasUsableEngineEndpoint,
} from "../../services/refact/apiUrl";
import { isObjectLike } from "../../utils/isObjectLike";
import {
  reducer as configReducer,
  setApiKey,
  updateConfig,
} from "../Config/configSlice";

const STALE_READ = {
  status: "CUSTOM_ERROR",
  error: "Review read lost its authorization cut",
} as const;
const QUERY_PENDING = "reviewApi/executeQuery/pending";
const QUERY_FULFILLED = "reviewApi/executeQuery/fulfilled";
const QUERY_REJECTED = "reviewApi/executeQuery/rejected";

export const isStaleReviewRead = (error: unknown) =>
  isObjectLike(error) &&
  error.status === STALE_READ.status &&
  error.error === STALE_READ.error;

type ReviewAdmission = {
  targetEpoch: number;
  cutEpoch: number;
  nativeStarted: boolean;
  nativeBlocked: boolean;
  nativeTarget?: string;
  awaitingWebReset: boolean;
  startingRead?: { owner: string; current: () => boolean };
  reads: Map<string, () => boolean>;
};
const admissions = new WeakMap<() => RootState, ReviewAdmission>();

const isNative = (config: RootState["config"]) => config.host !== "web";

function targetChanged(
  before: RootState["config"],
  after: RootState["config"],
) {
  return (
    isNative(before) !== isNative(after) ||
    (before.surface === "dashboard") !== (after.surface === "dashboard") ||
    getEngineEndpointIdentity(before) !== getEngineEndpointIdentity(after) ||
    (before.apiKey ?? "") !== (after.apiKey ?? "")
  );
}

const nativeTargetKey = (config: RootState["config"]) =>
  JSON.stringify([
    config.surface === "dashboard",
    getEngineEndpointIdentity(config),
    config.apiKey ?? "",
  ]);

export const reviewAdmissionMiddleware: Middleware<object, RootState> = ({
  getState,
}) => {
  const admission: ReviewAdmission = {
    targetEpoch: 0,
    cutEpoch: 0,
    nativeStarted: false,
    nativeBlocked: false,
    awaitingWebReset: false,
    reads: new Map(),
  };
  admissions.set(getState, admission);
  return (next) => (action) => {
    if (updateConfig.match(action) || setApiKey.match(action)) {
      const before = getState();
      const after = configReducer(before.config, action);
      if (targetChanged(before.config, after)) {
        ++admission.targetEpoch;
        if (
          isNative(after) &&
          admission.nativeStarted &&
          admission.nativeTarget !== undefined &&
          hasUsableEngineEndpoint(after) &&
          nativeTargetKey(after) !== admission.nativeTarget
        )
          admission.nativeBlocked = true;
        if (!isNative(after) && before.eventBus.identity !== undefined)
          admission.awaitingWebReset = true;
      }
    }
    if (
      isObjectLike(action) &&
      ((action.type === "eventBus/statusChanged" &&
        isObjectLike(action.payload) &&
        action.payload.status !== "connected") ||
        action.type === "eventBus/projectionsCleared")
    )
      ++admission.cutEpoch;
    if (
      admission.startingRead &&
      isPending(action) &&
      action.type === QUERY_PENDING
    ) {
      const arg: unknown = action.meta.arg;
      if (
        isObjectLike(arg) &&
        isObjectLike(arg.originalArgs) &&
        arg.originalArgs.cacheOwner === admission.startingRead.owner
      )
        admission.reads.set(
          action.meta.requestId,
          admission.startingRead.current,
        );
    }
    if (isFulfilled(action) && action.type === QUERY_FULFILLED) {
      const current = admission.reads.get(action.meta.requestId);
      admission.reads.delete(action.meta.requestId);
      if (current && !current())
        return next({
          ...action,
          type: QUERY_REJECTED,
          error: { message: "Rejected" },
          payload: { ...STALE_READ },
          meta: {
            ...action.meta,
            requestStatus: "rejected",
            rejectedWithValue: true,
            aborted: false,
            condition: false,
          },
        });
    } else if (isRejected(action) && action.type === QUERY_REJECTED) {
      admission.reads.delete(action.meta.requestId);
    }
    if (
      isObjectLike(action) &&
      action.type === "eventBus/start" &&
      isNative(getState().config)
    )
      admission.nativeStarted = true;
    const result = next(action);
    const state = getState();
    if (state.eventBus.identity === undefined)
      admission.awaitingWebReset = false;
    if (isNative(state.config) && state.eventBus.status !== "idle")
      admission.nativeStarted = true;
    if (
      admission.nativeStarted &&
      admission.nativeTarget === undefined &&
      isNative(state.config) &&
      hasUsableEngineEndpoint(state.config)
    )
      admission.nativeTarget = nativeTargetKey(state.config);
    return result;
  };
};

export function reviewTargetEpoch(getState: () => RootState) {
  const admission = admissions.get(getState);
  const { config } = getState();
  if (
    !admission ||
    config.surface === "dashboard" ||
    (isNative(config) ? admission.nativeBlocked : admission.awaitingWebReset)
  )
    return;
  return admission.targetEpoch;
}

export function hasReviewRestTarget(getState: () => RootState) {
  return (
    reviewTargetEpoch(getState) !== undefined &&
    hasUsableEngineEndpoint(getState().config)
  );
}

export function reviewCutEpoch(getState: () => RootState) {
  return admissions.get(getState)?.cutEpoch;
}

export function isReviewNativeTargetBlocked(getState: () => RootState) {
  return (
    isNative(getState().config) &&
    (admissions.get(getState)?.nativeBlocked ?? false)
  );
}

export function withReviewRead<T>(
  getState: () => RootState,
  owner: string,
  current: () => boolean,
  start: () => T,
): T {
  const admission = admissions.get(getState);
  if (!admission) return start();
  const previous = admission.startingRead;
  admission.startingRead = { owner, current };
  try {
    return start();
  } finally {
    admission.startingRead = previous;
  }
}
