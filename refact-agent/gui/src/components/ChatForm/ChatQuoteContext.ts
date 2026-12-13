import { createContext } from "react";

export type ChatQuoteTarget = {
  chatId: string;
  insert: (text: string) => boolean;
};

// Scoped to one Chat surface, even when two panes display the same thread.
export const ChatQuoteContext = createContext<ChatQuoteTarget | null>(null);
