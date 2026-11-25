import { useAppSelector } from "../../../hooks";
import {
  selectUnreadOpportunities,
  selectOpportunities,
  selectBuddyStateProjection,
} from "../buddySlice";
import { useBuddyOperatorStatus } from "../bus/operatorStatus";
import { useBuddyStateLoad } from "../bus/useBuddyStateBridge";
import type { BuddyOpportunity } from "../types";

const noOpportunities: BuddyOpportunity[] = [];

export function useBuddyOpportunities() {
  const operator = useBuddyOperatorStatus();
  const authority = useAppSelector(
    (state) => selectBuddyStateProjection(state)?.body.opportunities.authority,
  );
  const compatibility =
    !operator.error &&
    operator.currentData?.mode === "disabled" &&
    authority === "legacy";
  const { isLoading } = useBuddyStateLoad();
  const opportunities = useAppSelector(selectOpportunities);
  const unread = useAppSelector(selectUnreadOpportunities);
  return {
    opportunities: compatibility ? opportunities : noOpportunities,
    unread: compatibility ? unread : noOpportunities,
    isLoading:
      operator.isFetching ||
      (operator.currentData?.mode === "disabled" && isLoading),
  };
}
