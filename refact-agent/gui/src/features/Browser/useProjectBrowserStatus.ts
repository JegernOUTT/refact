import { useAppSelector } from "../../hooks";
import {
  browserApi,
  projectBrowserErrorMessage,
} from "../../services/refact/browser";
import { useBusProjection } from "../../services/refact/eventBus/store";
import {
  browserStatusInterest,
  selectProjectBrowserStatus,
} from "./browserViews";

export function useProjectBrowserProjection() {
  const { isLoading, error } = useBusProjection<unknown>(browserStatusInterest);
  const status = useAppSelector(selectProjectBrowserStatus);
  return { status, loading: isLoading, error: error?.message };
}

export function useProjectBrowserStatus() {
  const projection = useProjectBrowserProjection();
  const [start, startState] = browserApi.useProjectBrowserStartMutation();
  return {
    ...projection,
    start: () => start(undefined),
    starting: startState.isLoading,
    startError: startState.error
      ? projectBrowserErrorMessage(startState.error)
      : undefined,
  };
}
