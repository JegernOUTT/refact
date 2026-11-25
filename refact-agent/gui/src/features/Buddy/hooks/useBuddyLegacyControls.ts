import { useBuddyOperatorStatus } from "../bus/operatorStatus";
import type { BuddyControl } from "../types";

/** Exact migrated controls emitted by jobs/proactive_suggestions.rs.
 * Cosmetic dismissals, pet care and native warning navigation are not work resolution.
 */
export function isLegacyWorkControl(control: BuddyControl): boolean {
  return (
    control.action === "create_worktrees_pulse" ||
    control.action === "dismiss_suggestion"
  );
}

export function useBuddyLegacyControls() {
  const authority = useBuddyOperatorStatus();
  return !authority.error && authority.currentData?.mode === "disabled";
}
