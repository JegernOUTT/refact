import { createContext } from "react";
import type { ToolCall } from "../../../services/refact/types";

export const TranscriptToolCall = createContext<ToolCall | null>(null);
