import { useMemo, type ReactNode } from "react";
import { useBuddyNativeDecisions, useBuddyNativeWork } from "./bus/native";
import {
  BuddyPresencePreviewContext,
  buddyWorkStateFromFacts,
} from "./buddyPresenceMotion";
import { useBuddyTextPresence } from "./useBuddyTextPresence";

export function BuddyPresenceProvider({
  children,
  lowPower = false,
}: {
  children: ReactNode;
  lowPower?: boolean;
}) {
  const [textOnly] = useBuddyTextPresence();
  const native = useBuddyNativeWork();
  const questions = useBuddyNativeDecisions();
  const workSnapshot = native.currentData?.body;
  const decisionsSnapshot = questions.currentData?.body;
  const sessions = workSnapshot?.sessions;
  const pendingQuestion = decisionsSnapshot?.questions.some(
    (row) => row.question.status === "pending",
  );
  const sameProject =
    workSnapshot !== undefined &&
    decisionsSnapshot !== undefined &&
    workSnapshot.project_root === decisionsSnapshot.project_root;
  const live =
    sameProject && !native.error && !questions.error && sessions !== undefined;
  const workState = live
    ? buddyWorkStateFromFacts([], sessions, pendingQuestion)
    : "unavailable";
  const value = useMemo(
    () => ({
      enabled: true,
      lowPower,
      textOnly,
      reducedMotion: undefined,
      workState,
    }),
    [lowPower, textOnly, workState],
  );
  return (
    <BuddyPresencePreviewContext.Provider value={value}>
      {children}
    </BuddyPresencePreviewContext.Provider>
  );
}
