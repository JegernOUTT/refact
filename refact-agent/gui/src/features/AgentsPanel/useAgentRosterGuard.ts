import { useCallback, useEffect, useRef } from "react";
import { useStore } from "react-redux";

import type { AppStore } from "../../app/store";
import { useInternalLinkHandler } from "../../contexts/internalLinkUtils";
import {
  isCurrentAgentRosterSource,
  selectAgentRoster,
  type AgentRosterSource,
} from "./agentsPanelSlice";

const useAppStore = useStore.withTypes<AppStore>();

/**
 * Fences agent controls to the roster they were rendered from: after an
 * endpoint, account, project or disclosure change, or an unmount, stale
 * buttons do nothing.
 */
export function useAgentRosterGuard(chatId: string, source: AgentRosterSource) {
  const store = useAppStore();
  const mounted = useRef(true);
  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);
  const isSourceCurrent = useCallback(
    () =>
      mounted.current && isCurrentAgentRosterSource(store.getState(), source),
    [store, source],
  );
  const isCurrent = useCallback(() => {
    const state = store.getState();
    return (
      mounted.current &&
      isCurrentAgentRosterSource(state, source) &&
      selectAgentRoster(state, chatId) !== undefined
    );
  }, [store, source, chatId]);
  return { store, isCurrent, isSourceCurrent };
}

/** Opens an agent's own chat, fenced to the current roster. */
export function useAgentChatNavigation(
  chatId: string,
  source: AgentRosterSource,
  onNavigate?: (chatId: string) => void,
) {
  const { isCurrent } = useAgentRosterGuard(chatId, source);
  const internalLinks = useInternalLinkHandler();
  return useCallback(
    (childChatId: string | null) => {
      if (!childChatId || !isCurrent()) return;
      if (onNavigate) {
        onNavigate(childChatId);
        return;
      }
      void internalLinks?.handleInternalLink(`refact://chat/${childChatId}`);
    },
    [internalLinks, isCurrent, onNavigate],
  );
}
