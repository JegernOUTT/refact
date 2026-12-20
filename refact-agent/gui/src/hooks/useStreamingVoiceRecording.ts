import { useState, useRef, useCallback, useEffect } from "react";
import { v4 as uuidv4 } from "uuid";
import {
  claimMicrophone,
  releaseMicrophone,
} from "../features/VoiceCall/microphone";
import { getEngineEndpointIdentity } from "../services/refact/apiUrl";
import {
  isVoiceTranscriptSnapshot,
  sendVoiceChunk,
  startVoiceSession,
  type VoiceConnection,
} from "../services/refact/voice";
import {
  useBusTopic,
  type ProjectionFrame,
} from "../services/refact/eventBus/store";
import { useAppSelector } from "./useAppSelector";

export interface UseStreamingVoiceRecordingResult {
  isRecording: boolean;
  isFinishing: boolean;
  transcript: string;
  error: string | null;
  startRecording: () => Promise<void>;
  stopRecording: () => Promise<string>;
  cancelRecording: () => void;
}

const SAMPLE_RATE = 16000;
const LIVE_WINDOW_SECONDS = 20;

type Deferred<T> = {
  promise: Promise<T>;
  resolve: (value: T) => void;
  reject: (reason: Error) => void;
};

function deferred<T>(): Deferred<T> {
  let resolve: (value: T) => void = () => undefined;
  let reject: (reason: Error) => void = () => undefined;
  const promise = new Promise<T>((onResolve, onReject) => {
    resolve = onResolve;
    reject = onReject;
  });
  promise.catch(() => undefined);
  return { promise, resolve, reject };
}

function errorMessage(error: unknown, fallback: string): string {
  return error instanceof Error ? error.message : fallback;
}

function unavailableCode(payload: unknown): string | undefined {
  return typeof payload === "object" &&
    payload !== null &&
    "code" in payload &&
    typeof payload.code === "string"
    ? payload.code
    : undefined;
}

function floatTo16BitPCM(samples: Float32Array): ArrayBuffer {
  const buffer = new ArrayBuffer(samples.length * 2);
  const view = new DataView(buffer);
  for (let i = 0; i < samples.length; i++) {
    const s = Math.max(-1, Math.min(1, samples[i]));
    view.setInt16(i * 2, s < 0 ? s * 0x8000 : s * 0x7fff, true);
  }
  return buffer;
}

function arrayBufferToBase64(buffer: ArrayBuffer): string {
  const bytes = new Uint8Array(buffer);
  let binary = "";
  for (let i = 0; i < bytes.byteLength; i++) {
    binary += String.fromCharCode(bytes[i]);
  }
  return btoa(binary);
}

export function useStreamingVoiceRecording(
  connection: VoiceConnection,
): UseStreamingVoiceRecordingResult {
  const [isRecording, setIsRecording] = useState(false);
  const [isFinishing, setIsFinishing] = useState(false);
  const [transcript, setTranscript] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [sessionId, setSessionId] = useState<string | undefined>(undefined);

  const sessionIdRef = useRef("");
  const sessionConnectionRef = useRef<VoiceConnection | null>(null);
  const streamRef = useRef<MediaStream | null>(null);
  const audioContextRef = useRef<AudioContext | null>(null);
  const processorRef = useRef<ScriptProcessorNode | null>(null);
  const bufferRef = useRef<Float32Array[]>([]);
  const bufferedSamplesRef = useRef(0);
  const sendQueueRef = useRef<Promise<void>>(Promise.resolve());
  const subscribedRef = useRef<Deferred<undefined> | null>(null);
  const finalRef = useRef<Deferred<string> | null>(null);
  const recordingStartTimeRef = useRef(0);

  const releaseCapture = useCallback(() => {
    if (processorRef.current) {
      processorRef.current.onaudioprocess = null;
      processorRef.current.disconnect();
      processorRef.current = null;
    }
    if (audioContextRef.current) {
      void audioContextRef.current.close();
      audioContextRef.current = null;
    }
    if (streamRef.current) {
      streamRef.current.getTracks().forEach((track) => track.stop());
      streamRef.current = null;
    }
  }, []);

  const endSession = useCallback(() => {
    subscribedRef.current?.resolve(undefined);
    finalRef.current?.resolve("");
    releaseMicrophone(sessionIdRef.current);
    sessionIdRef.current = "";
    sessionConnectionRef.current = null;
    subscribedRef.current = null;
    finalRef.current = null;
    bufferRef.current = [];
    bufferedSamplesRef.current = 0;
    setSessionId(undefined);
    releaseCapture();
  }, [releaseCapture]);

  const failRecording = useCallback(
    (message: string) => {
      subscribedRef.current?.reject(new Error(message));
      finalRef.current?.reject(new Error(message));
      setError(message);
      setIsRecording(false);
      setIsFinishing(false);
      endSession();
    },
    [endSession],
  );

  const handleFrame = useCallback(
    (frame: ProjectionFrame) => {
      if (frame.type === "unavailable") {
        const code = unavailableCode(frame.payload);
        if (code !== "unavailable") {
          failRecording(
            `Voice transcript stream is unavailable${code ? ` (${code})` : ""}`,
          );
        }
        return;
      }
      const payload: unknown = frame.payload;
      if (
        frame.type !== "snapshot" ||
        !isVoiceTranscriptSnapshot(payload) ||
        payload.session_id !== sessionIdRef.current
      ) {
        return;
      }
      subscribedRef.current?.resolve(undefined);
      if (payload.state === "active") {
        const elapsedSeconds =
          (Date.now() - recordingStartTimeRef.current) / 1000;
        const wasCut =
          !payload.is_final && elapsedSeconds > LIVE_WINDOW_SECONDS;
        setTranscript(wasCut ? "... " + payload.text : payload.text);
      } else if (payload.state === "ended") {
        setTranscript(payload.text);
        setIsRecording(false);
        setIsFinishing(false);
        finalRef.current?.resolve(payload.text);
        endSession();
      } else {
        failRecording(payload.error ?? "Voice transcription failed");
      }
    },
    [endSession, failRecording],
  );

  useBusTopic(
    sessionId
      ? { topic: "voice.transcript", resource_id: sessionId }
      : undefined,
    handleFrame,
  );

  const busStatus = useAppSelector((state) => state.eventBus.status);

  useEffect(() => {
    if (busStatus === "failed" && sessionId) {
      failRecording("Event bus connection failed");
    }
  }, [busStatus, sessionId, failRecording]);

  useEffect(() => {
    const activeConnection = sessionConnectionRef.current;
    if (
      activeConnection &&
      (activeConnection.apiKey !== connection.apiKey ||
        getEngineEndpointIdentity(activeConnection) !==
          getEngineEndpointIdentity(connection))
    ) {
      failRecording("Voice authorization or endpoint changed");
    }
  }, [connection, failRecording]);

  const sendBufferedAudio = useCallback(async (id: string, final: boolean) => {
    const sessionConnection = sessionConnectionRef.current;
    if (id !== sessionIdRef.current || !sessionConnection) return;
    const hasAudio = bufferRef.current.length > 0;

    if (!hasAudio && !final) return;

    let base64 = "";

    if (hasAudio) {
      const totalLength = bufferRef.current.reduce(
        (acc, arr) => acc + arr.length,
        0,
      );
      const combined = new Float32Array(totalLength);
      let offset = 0;
      for (const arr of bufferRef.current) {
        combined.set(arr, offset);
        offset += arr.length;
      }

      if (!final) {
        bufferRef.current = [];
        bufferedSamplesRef.current = 0;
      }

      const pcmBuffer = floatTo16BitPCM(combined);
      base64 = arrayBufferToBase64(pcmBuffer);
    }

    const send = sendQueueRef.current.then(() =>
      id === sessionIdRef.current
        ? sendVoiceChunk(sessionConnection, id, base64, final)
        : undefined,
    );
    sendQueueRef.current = send.catch(() => undefined);
    await send;
  }, []);

  const flushAudio = useCallback(() => {
    const id = sessionIdRef.current;
    void sendBufferedAudio(id, false).catch((err: unknown) => {
      if (sessionIdRef.current === id) {
        failRecording(errorMessage(err, "Failed to send audio"));
      }
    });
  }, [sendBufferedAudio, failRecording]);

  const startRecording = useCallback(async () => {
    if (sessionIdRef.current) return;
    setError(null);
    setTranscript("");
    setIsFinishing(false);
    finalRef.current = null;
    bufferRef.current = [];
    bufferedSamplesRef.current = 0;

    // eslint-disable-next-line @typescript-eslint/no-unnecessary-condition
    if (!navigator.mediaDevices?.getUserMedia) {
      setError("Microphone not supported in this browser or context");
      return;
    }

    const id = uuidv4();
    if (!claimMicrophone(id)) {
      setError("End the active voice call or dictation first.");
      return;
    }
    sessionIdRef.current = id;
    sessionConnectionRef.current = connection;
    recordingStartTimeRef.current = Date.now();
    subscribedRef.current = deferred<undefined>();
    sendQueueRef.current = Promise.resolve();

    try {
      await startVoiceSession(connection, id);
      if (sessionIdRef.current !== id) return;
      setSessionId(id);

      const stream = await navigator.mediaDevices.getUserMedia({ audio: true });
      if (sessionIdRef.current !== id) {
        stream.getTracks().forEach((track) => track.stop());
        return;
      }
      streamRef.current = stream;

      const audioContext = new AudioContext({ sampleRate: SAMPLE_RATE });
      audioContextRef.current = audioContext;

      const source = audioContext.createMediaStreamSource(stream);
      const processor = audioContext.createScriptProcessor(4096, 1, 1);
      processorRef.current = processor;

      processor.onaudioprocess = (e) => {
        const inputData = e.inputBuffer.getChannelData(0);
        bufferRef.current.push(new Float32Array(inputData));
        bufferedSamplesRef.current += inputData.length;
        if (bufferedSamplesRef.current >= SAMPLE_RATE) flushAudio();
      };

      source.connect(processor);
      processor.connect(audioContext.destination);

      setIsRecording(true);
    } catch (err) {
      if (sessionIdRef.current === id) endSession();
      throw err;
    }
  }, [connection, endSession, flushAudio]);

  const stopRecording = useCallback(async (): Promise<string> => {
    if (!isRecording) throw new Error("Not recording");

    const id = sessionIdRef.current;
    setIsRecording(false);
    setIsFinishing(true);

    const final = deferred<string>();
    finalRef.current = final;

    const processor = processorRef.current;
    const audioContext = audioContextRef.current;
    const stream = streamRef.current;
    processorRef.current = null;
    audioContextRef.current = null;
    streamRef.current = null;
    const subscribed = subscribedRef.current;

    try {
      if (processor) {
        processor.onaudioprocess = null;
        processor.disconnect();
      }

      if (audioContext) {
        await audioContext.close();
      }

      stream?.getTracks().forEach((track) => track.stop());

      await subscribed?.promise;
      if (sessionIdRef.current !== id) return await final.promise;
      await sendBufferedAudio(id, true);
    } catch (err) {
      const message = errorMessage(err, "Failed to finish recording");
      if (sessionIdRef.current === id) failRecording(message);
      throw new Error(message);
    }
    bufferRef.current = [];
    bufferedSamplesRef.current = 0;

    return final.promise;
  }, [isRecording, sendBufferedAudio, failRecording]);

  const cancelRecording = useCallback(() => {
    if (!isRecording && !isFinishing) return;

    setIsRecording(false);
    setIsFinishing(false);
    setTranscript("");
    endSession();
  }, [isRecording, isFinishing, endSession]);

  useEffect(() => {
    return () => {
      subscribedRef.current?.resolve(undefined);
      finalRef.current?.resolve("");
      releaseMicrophone(sessionIdRef.current);
      sessionIdRef.current = "";
      sessionConnectionRef.current = null;
      releaseCapture();
    };
  }, [releaseCapture]);

  useEffect(() => {
    if (!isRecording) return;

    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.repeat) return;

      const el = event.target as HTMLElement;
      if (
        el.tagName === "INPUT" ||
        el.tagName === "TEXTAREA" ||
        el.isContentEditable
      ) {
        return;
      }

      if (event.key === "Enter") {
        event.preventDefault();
        void stopRecording();
      } else if (event.key === "Escape") {
        event.preventDefault();
        cancelRecording();
      }
    };

    window.addEventListener("keydown", handleKeyDown);
    return () => window.removeEventListener("keydown", handleKeyDown);
  }, [isRecording, stopRecording, cancelRecording]);

  return {
    isRecording,
    isFinishing,
    transcript,
    error,
    startRecording,
    stopRecording,
    cancelRecording,
  };
}
