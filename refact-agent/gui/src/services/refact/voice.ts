import { buildApiUrl } from "./apiUrl";
import {
  normalizeConnection,
  type EngineApiConnection,
  type PortOrConnection,
} from "./chatCommands";

export type VoiceConnection = EngineApiConnection & { apiKey?: string | null };

function voiceUrl(connection: PortOrConnection, path: string): string {
  return buildApiUrl(normalizeConnection(connection), path);
}

function postVoiceStreamCommand(
  connection: number | VoiceConnection,
  sessionId: string,
  action: "start" | "chunk",
  body: object,
): Promise<Response> {
  const apiKey = typeof connection === "number" ? undefined : connection.apiKey;
  return fetch(
    voiceUrl(
      connection,
      `/v1/voice/stream/${encodeURIComponent(sessionId)}/${action}`,
    ),
    {
      method: "POST",
      credentials: "same-origin",
      redirect: "error",
      headers: {
        "Content-Type": "application/json",
        ...(apiKey ? { Authorization: `Bearer ${apiKey}` } : {}),
      },
      body: JSON.stringify(body),
    },
  );
}

export interface TranscribeRequest {
  audio_data: string;
  mime_type?: string;
  language?: string;
}

export interface TranscribeResponse {
  text: string;
  language: string;
  duration_ms: number;
}

export interface VoiceStatusResponse {
  enabled: boolean;
  model_loaded: boolean;
  model_name: string;
  is_downloading: boolean;
  download_progress: number;
}

export interface DownloadModelRequest {
  model?: string;
}

export interface DownloadModelResponse {
  success: boolean;
  message: string;
}

export type VoiceTranscriptState = "active" | "ended" | "error";

export interface VoiceTranscriptSnapshot {
  session_id: string;
  state: VoiceTranscriptState;
  text: string;
  is_final: boolean;
  duration_ms: number;
  error: string | null;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

export function isVoiceStatus(value: unknown): value is VoiceStatusResponse {
  return (
    isRecord(value) &&
    typeof value.enabled === "boolean" &&
    typeof value.model_loaded === "boolean" &&
    typeof value.model_name === "string" &&
    typeof value.is_downloading === "boolean" &&
    typeof value.download_progress === "number"
  );
}

export function isVoiceTranscriptSnapshot(
  value: unknown,
): value is VoiceTranscriptSnapshot {
  return (
    isRecord(value) &&
    typeof value.session_id === "string" &&
    (value.state === "active" ||
      value.state === "ended" ||
      value.state === "error") &&
    typeof value.text === "string" &&
    typeof value.is_final === "boolean" &&
    typeof value.duration_ms === "number" &&
    (value.error === null || typeof value.error === "string")
  );
}

export async function transcribeAudio(
  connection: PortOrConnection,
  request: TranscribeRequest,
): Promise<TranscribeResponse> {
  const response = await fetch(voiceUrl(connection, "/v1/voice/transcribe"), {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(request),
  });

  if (!response.ok) {
    const error = await response.text();
    throw new Error(error || "Transcription failed");
  }

  return response.json() as Promise<TranscribeResponse>;
}

export async function downloadVoiceModel(
  connection: PortOrConnection,
  model?: string,
): Promise<DownloadModelResponse> {
  const response = await fetch(voiceUrl(connection, "/v1/voice/download"), {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ model: model ?? "base.en" }),
  });

  if (!response.ok) {
    const error = await response.text();
    throw new Error(error || "Download failed");
  }

  return response.json() as Promise<DownloadModelResponse>;
}

export async function startVoiceSession(
  connection: number | VoiceConnection,
  sessionId: string,
  language?: string,
): Promise<void> {
  const response = await postVoiceStreamCommand(
    connection,
    sessionId,
    "start",
    language ? { language } : {},
  );

  if (!response.ok) {
    const error = await response.text();
    throw new Error(error || "Failed to start voice session");
  }
}

export async function sendVoiceChunk(
  connection: number | VoiceConnection,
  sessionId: string,
  audioData: string,
  isFinal: boolean,
): Promise<void> {
  const response = await postVoiceStreamCommand(
    connection,
    sessionId,
    "chunk",
    {
      audio_data: audioData,
      is_final: isFinal,
    },
  );

  if (!response.ok) {
    const error = await response.text();
    throw new Error(error || "Failed to send chunk");
  }
}
