import { useCallback, useEffect, useRef } from "react";
import type { AppDispatch } from "../../../app/store";
import { useAppDispatch, useAppSelector } from "../../../hooks";
import { topicKeyId } from "../../../services/refact/eventBus/protocol";
import {
  requestBusTopicReset,
  useBusTopic,
} from "../../../services/refact/eventBus/store";
import {
  addBuddyActivity,
  addBuddyDiagnostic,
  addBuddySuggestion,
  addDraft,
  addOpportunity,
  consumeDraft,
  dismissBuddySuggestion,
  enqueueRuntimeEvent,
  removeDraft,
  resolveOpportunity,
  selectBuddyLoaded,
  selectBuddyStateError,
  setActiveSpeech,
  setBuddyStateError,
  setBuddySpeechDecisions,
  setBuddyStateProjection,
  setBuddyStateRevision,
  setPulse,
  updateBuddySettings,
  updateBuddyState,
} from "../buddySlice";
import { executeBuddyNavigation } from "../executeBuddyAction";
import type { BuddyStateEvent } from "../types";
import { parseBuddyStateDelta, parseBuddyStateSnapshot } from "./statePayload";
import { useBuddyOperatorInvalidation } from "./useBuddyOperatorInvalidation";

const interest = { topic: "buddy.state" } as const;
const ignoreFrame = () => undefined;

function applyEvent(dispatch: AppDispatch, event: BuddyStateEvent): void {
  switch (event.event_type) {
    case "StateUpdated":
      dispatch(updateBuddyState(event.state));
      break;
    case "ActivityAdded":
      dispatch(addBuddyActivity(event.activity));
      break;
    case "SuggestionAdded":
      dispatch(addBuddySuggestion(event.suggestion));
      break;
    case "SuggestionDismissed":
      dispatch(dismissBuddySuggestion(event.suggestion_id));
      break;
    case "SettingsChanged":
      dispatch(updateBuddySettings(event.settings));
      break;
    case "DiagnosticAdded":
      dispatch(addBuddyDiagnostic(event.diagnostic));
      break;
    case "RuntimeEvent":
      dispatch(enqueueRuntimeEvent(event.event));
      break;
    case "SpeechUpdated":
      dispatch(setActiveSpeech(event.speech));
      break;
    case "SpeechDecisionsUpdated":
      dispatch(setBuddySpeechDecisions(event.decisions));
      break;
    case "NavigationRequest":
      executeBuddyNavigation(event.page, dispatch);
      break;
    case "OpportunityProduced":
      dispatch(addOpportunity(event.opportunity));
      break;
    case "OpportunityResolved":
      dispatch(
        resolveOpportunity({ id: event.opportunity_id, status: event.status }),
      );
      break;
    case "PulseUpdated":
      dispatch(setPulse(event.pulse));
      break;
    case "DraftCreated":
      dispatch(addDraft(event.draft));
      break;
    case "DraftConsumed":
      dispatch(consumeDraft(event.draft_id));
      break;
    case "DraftRemoved":
      dispatch(removeDraft(event.draft_id));
      break;
  }
}

export function useBuddyStateLoad() {
  const dispatch = useAppDispatch();
  const loaded = useAppSelector(selectBuddyLoaded);
  const stateError = useAppSelector(selectBuddyStateError);
  const projection = useAppSelector(({ eventBus }) => {
    const project_id = eventBus.identity?.project_id;
    if (!project_id) return undefined;
    return eventBus.byKey[
      topicKeyId({ ...interest, scope: { kind: "project", project_id } })
    ];
  });
  const busError = useAppSelector(({ eventBus }) => eventBus.error);
  const error = stateError ?? projection?.error?.message ?? busError?.message;
  const isLoading = !loaded && !error;
  const refetch = useCallback(
    () => dispatch(requestBusTopicReset(interest)),
    [dispatch],
  );
  return {
    isLoading,
    isFetching: isLoading || (projection?.refreshing ?? false),
    error,
    refetch,
  };
}

export function useBuddyStateBridge(ready: boolean): void {
  const dispatch = useAppDispatch();
  const anchor = useRef<{ key: string; revision: number }>();
  useEffect(() => {
    if (!ready) anchor.current = undefined;
  }, [ready]);
  useBusTopic(ready ? interest : undefined, (frame) => {
    if (!ready || frame.scope.kind !== "project") return;
    if (frame.type === "unavailable") {
      anchor.current = undefined;
      dispatch(setBuddyStateError("Buddy state is unavailable."));
      return;
    }
    const key = JSON.stringify([frame.scope.project_id, frame.epoch]);
    try {
      if (frame.type === "snapshot") {
        const projection = parseBuddyStateSnapshot(frame.payload);
        if (
          anchor.current?.key === key &&
          projection.revision < anchor.current.revision
        )
          return;
        anchor.current = { key, revision: projection.revision };
        dispatch(setBuddyStateProjection(projection));
        return;
      }
      if (anchor.current?.key !== key) return;
      const { revision, event } = parseBuddyStateDelta(frame.payload);
      if (revision <= anchor.current.revision) return;
      anchor.current = { key, revision };
      for (const update of event) applyEvent(dispatch, update);
      dispatch(setBuddyStateRevision(revision));
    } catch (error) {
      anchor.current = undefined;
      dispatch(
        setBuddyStateError(
          error instanceof Error ? error.message : "Invalid Buddy state",
        ),
      );
    }
  });
  useBusTopic(ready ? { topic: "buddy.operator" } : undefined, ignoreFrame);
  useBuddyOperatorInvalidation(ready);
}
