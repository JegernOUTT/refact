import { createContext } from "react";

export const ShowInTraceContext = createContext<
  ((toolId: string) => void) | null
>(null);
