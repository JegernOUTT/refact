import { useCallback, useRef, useState, useSyncExternalStore } from "react";
import {
  canSubscribe,
  getEventBusAccount,
  watchEventBusAccount,
} from "../../services/refact/eventBus/account";
import { usePanelScope } from "../Workspace/usePanelScope";
import { AppBridgeError } from "./appSdk";
import { RecipeReview } from "./RecipeReview";

type Request = {
  id: string;
  scope: string;
  hasArguments: boolean;
  isCurrent: () => boolean;
};

export function useAppRecipe(appId: string, revision?: string | null) {
  const panel = usePanelScope();
  const account = useSyncExternalStore(
    watchEventBusAccount,
    getEventBusAccount,
  );
  const scope = JSON.stringify([panel, account, appId, revision]);
  const [pending, setPending] = useState<Request>();
  const reviewing = useRef<Request>();
  const requestRecipe = useCallback(
    (id: string, hasArguments: boolean, isCurrent: () => boolean) => {
      if (!revision || !canSubscribe("scheduler.automation"))
        throw new Error("Recipes unavailable for this viewer");
      if (reviewing.current?.scope === scope)
        throw new AppBridgeError(
          "busy",
          "Review or dismiss the pending recipe first",
        );
      reviewing.current = { id, scope, hasArguments, isCurrent };
      setPending(reviewing.current);
    },
    [scope, revision],
  );
  const recipePrompt =
    pending?.scope === scope &&
    revision &&
    canSubscribe("scheduler.automation") ? (
      <RecipeReview
        key={scope}
        id={pending.id}
        hasArguments={pending.hasArguments}
        isCurrent={pending.isCurrent}
        appId={appId}
        revision={revision}
        onClose={() => {
          if (reviewing.current !== pending) return;
          reviewing.current = undefined;
          setPending(undefined);
        }}
      />
    ) : null;
  return { requestRecipe, recipePrompt };
}
