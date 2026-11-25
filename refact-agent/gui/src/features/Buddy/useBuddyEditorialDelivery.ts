import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { useAppSelector } from "../../hooks";
import { useIsDocumentVisible } from "../../hooks/useIsDocumentVisible";
import { buddyOperatorIdentity } from "../../services/refact/buddyOperator";
import {
  useClaimBuddyEditorial,
  useFeedbackBuddyEditorialMutation,
  type EditorialFeedback,
} from "../../services/refact/buddyEditorial";

import { useBuddySupervisionProjection } from "../../services/refact/buddySupervision";

export function requiresEditorialClaim(value: unknown): boolean {
  return (
    !!value &&
    typeof value === "object" &&
    "editorial_delivery_required" in value &&
    value.editorial_delivery_required === true
  );
}

/** Avatar delivery stays closed. Only the mounted, visible text surface may claim. */
export function useBuddyEditorialDelivery<T extends { id: string }>(
  candidate: T | null | undefined,
  surface: "panel" | "avatar",
  enabled = true,
) {
  const identity = useAppSelector(buddyOperatorIdentity);
  const visible = useIsDocumentVisible();
  const gated = requiresEditorialClaim(candidate);
  const contextQuery = useBuddySupervisionProjection(
    !gated || surface === "avatar" || !enabled,
  );
  const observation = contextQuery.currentData?.body;
  const context = observation?.privileged ? observation.context : undefined;
  const project = context?.project;
  const worker = context?.worker;
  const claim = useClaimBuddyEditorial();
  const [feedback] = useFeedbackBuddyEditorialMutation();
  const key = gated
    ? JSON.stringify([identity, candidate, surface, project, worker])
    : null;
  const activation = useMemo(() => ({ key }), [key]);
  const current = useRef<typeof activation | null>(null);
  const eligible =
    gated &&
    visible &&
    enabled &&
    surface === "panel" &&
    !contextQuery.isError &&
    !contextQuery.isFetching &&
    context?.features.editorial === true;
  useLayoutEffect(() => {
    current.current = eligible ? activation : null;
    return () => {
      current.current = null;
    };
  }, [activation, eligible]);
  // Never evict uncertain claims: eviction would silently enable replay. At the
  // session cap, withhold new deliveries until this surface is remounted.
  const attempted = useRef(new Set<string>());
  const candidateId = candidate?.id;
  const claimKey = JSON.stringify([identity, candidateId, project, worker]);
  const [delivered, setDelivered] = useState<{
    activation: typeof activation;
    speech: { id: string; text: string };
  } | null>(null);
  const [feedbackState, setFeedbackState] = useState<{
    activation: typeof activation;
    text: string;
  } | null>(null);
  const feedbackLock = useRef(false);
  useEffect(() => {
    if (!eligible || !candidateId || !project || !worker) return;
    if (attempted.current.has(claimKey) || attempted.current.size >= 128)
      return;
    attempted.current.add(claimKey);
    void claim({
      endpoint_identity: identity,
      project,
      worker,
      speech_id: candidateId,
      surface: "panel",
    })
      .unwrap()
      .then((result) => {
        if (
          current.current === activation &&
          typeof result !== "boolean" &&
          result.claimed
        )
          setDelivered({
            activation,
            speech: { id: candidateId, text: result.text },
          });
      })
      .catch(() => {
        /* Fail closed; never retry an uncertain delivery automatically. */
      });
  }, [
    activation,
    candidateId,
    claim,
    claimKey,
    eligible,
    identity,
    project,
    worker,
  ]);
  const claimedSpeech =
    eligible && delivered?.activation === activation ? delivered.speech : null;
  const speech =
    !enabled || !visible ? null : gated ? claimedSpeech : candidate;
  const sendFeedback = async (choice: EditorialFeedback) => {
    if (
      !claimedSpeech ||
      current.current !== activation ||
      feedbackLock.current ||
      !project ||
      !worker
    )
      return;
    feedbackLock.current = true;
    setFeedbackState({ activation, text: "Sending feedback…" });
    try {
      const recorded = await feedback({
        endpoint_identity: identity,
        project,
        worker,
        speech_id: claimedSpeech.id,
        feedback: choice,
      }).unwrap();
      if (current.current === activation)
        setFeedbackState({
          activation,
          text: recorded
            ? "Feedback recorded. Permissions unchanged."
            : "Feedback not recorded.",
        });
    } catch {
      if (current.current === activation)
        setFeedbackState({
          activation,
          text: "Feedback unconfirmed. Permissions unchanged.",
        });
    } finally {
      feedbackLock.current = false;
    }
  };
  return {
    speech,
    claimedSpeech,
    canFeedback: claimedSpeech !== null,
    sendFeedback,
    feedbackStatus:
      feedbackState?.activation === activation ? feedbackState.text : null,
  };
}
