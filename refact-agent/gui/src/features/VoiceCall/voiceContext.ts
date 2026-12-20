import { createContext } from "react";
import type { VoiceSession } from "./voiceSession";

export const VoiceContext = createContext<VoiceSession | null>(null);
