import { useEffect } from "react";
import type { DecisionScope } from "../../../events/hostDecisions";
import { observeHostQuestionStatuses } from "../../../events/hostDecisionTracker";
import { ideDecisionResolved } from "../../../hooks/useEventBusForIDE";
import type { usePostMessage } from "../../../hooks/usePostMessage";
import { useBuddyNativeDecisions } from "./native";

export function useHostDecisionResolution({
  enabled,
  decisionScope,
  postMessage,
}: {
  enabled: boolean;
  decisionScope: () => DecisionScope;
  postMessage: ReturnType<typeof usePostMessage>;
}): void {
  const decisions = useBuddyNativeDecisions(!enabled);
  const snapshot = decisions.currentData?.body;
  useEffect(() => {
    if (
      !enabled ||
      decisions.isError ||
      decisions.isFetching ||
      !snapshot ||
      snapshot.truncated
    )
      return;
    const scope = decisionScope();
    if (scope.projectRoot !== snapshot.project_root) return;
    for (const { chat_id, status, ...question } of snapshot.recent) {
      if (
        !question.durable ||
        !status ||
        question.project_root !== scope.projectRoot
      )
        continue;
      for (const payload of observeHostQuestionStatuses(scope, chat_id, [
        { ...question, status },
      ])) {
        postMessage(ideDecisionResolved(payload));
      }
    }
  }, [
    enabled,
    decisions.isError,
    decisions.isFetching,
    snapshot,
    decisionScope,
    postMessage,
  ]);
}
