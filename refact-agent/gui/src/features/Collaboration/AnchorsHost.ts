import { createContext, useContext } from "react";
import type { Anchor, Thread } from "./types";

/**
 * Per-message anchoring scope provided by the chat transcript around a
 * committed message's rendered content (see `AnchorScope`). Markdown blocks
 * that can be anchored (Mermaid nodes, table rows) read it; without a scope
 * they render exactly as before, so public viewers, previews and tool output
 * never gain collaboration controls.
 */
export type AnchorHost = {
  chatId: string;
  /** Account that is viewing; inline selection state resets when it changes. */
  viewerId: string;
  messageId: string;
  threads: readonly Thread[];
  openThread: (messageId: string, anchor?: Anchor) => void;
};

export const AnchorHostContext = createContext<AnchorHost | null>(null);

export function useAnchorHost(): AnchorHost | null {
  return useContext(AnchorHostContext);
}

/** Changes whenever selection state must be discarded (chat/account/message). */
export function anchorHostIdentity(host: AnchorHost): string {
  return `${host.chatId}\u241F${host.viewerId}\u241F${host.messageId}`;
}
