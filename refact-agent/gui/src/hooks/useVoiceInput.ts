import { useState, useCallback, useEffect } from "react";
import { useStreamingVoiceRecording } from "./useStreamingVoiceRecording";
import {
  downloadVoiceModel,
  isVoiceStatus,
  type VoiceStatusResponse,
} from "../services/refact/voice";
import { useBusProjection } from "../services/refact/eventBus/store";
import { useConfig } from "./useConfig";

export interface UseVoiceInputResult {
  isRecording: boolean;
  isFinishing: boolean;
  isVoiceActive: boolean;
  isDownloading: boolean;
  downloadProgress: number;
  error: string | null;
  voiceEnabled: boolean;
  modelLoaded: boolean;
  liveTranscript: string;
  toggleRecording: () => Promise<string | null>;
  cancelRecording: () => void;
}

const voiceStatusInterest = { topic: "voice.status" };

const jetBrainsStatus: VoiceStatusResponse = {
  enabled: false,
  model_loaded: false,
  model_name: "",
  is_downloading: false,
  download_progress: 0,
};

export function useVoiceInput(
  onTranscript: (text: string) => void,
): UseVoiceInputResult {
  const config = useConfig();
  const isJetBrains = config.host === "jetbrains";
  const {
    isRecording,
    isFinishing,
    transcript,
    error: recordingError,
    startRecording,
    stopRecording,
    cancelRecording,
  } = useStreamingVoiceRecording(config);
  const [error, setError] = useState<string | null>(null);
  const { data } = useBusProjection<unknown>(
    isJetBrains ? undefined : voiceStatusInterest,
  );
  const status = isJetBrains
    ? jetBrainsStatus
    : isVoiceStatus(data)
      ? data
      : undefined;

  useEffect(() => {
    if (recordingError) {
      setError(recordingError);
    }
  }, [recordingError]);

  const toggleRecording = useCallback(async (): Promise<string | null> => {
    setError(null);

    if (isRecording) {
      try {
        const finalText = await stopRecording();
        const trimmed = finalText.trim();
        if (trimmed) {
          onTranscript(trimmed);
          return trimmed;
        }
        return null;
      } catch (err) {
        const message =
          err instanceof Error ? err.message : "Failed to get transcript";
        setError(message);
        return null;
      }
    } else {
      try {
        await startRecording();
      } catch (err) {
        const message =
          err instanceof Error ? err.message : "Failed to start recording";
        if (message.includes("Model not downloaded")) {
          downloadVoiceModel(config).catch(() => {
            // Silently ignore download errors
          });
        }
        setError(message);
      }
      return null;
    }
  }, [isRecording, startRecording, stopRecording, onTranscript, config]);

  return {
    isRecording,
    isFinishing,
    isVoiceActive: isRecording || isFinishing,
    isDownloading: status?.is_downloading ?? false,
    downloadProgress: status?.download_progress ?? 0,
    error,
    voiceEnabled: status?.enabled ?? false,
    modelLoaded: status?.model_loaded ?? false,
    liveTranscript: transcript,
    toggleRecording,
    cancelRecording,
  };
}
