import { useCallback, useEffect, useRef, useState } from "react";
import { useStore } from "react-redux";
import type { AppStore } from "../../../app/store";
import { useAppDispatch } from "../../../hooks";
import {
  isPromptGone,
  type ShellRequest,
} from "../../../services/refact/browserShell/prompts";
import {
  beginChunkBytes,
  beginUploadId,
  expectedUploadOffset,
  sendBeginUpload,
  uploadsApi,
  type UploadFileMeta,
} from "../../../services/refact/browserShell/uploads";
import {
  browserShellError,
  isShellStalePrompt,
  isShellTabBusy,
} from "../../../services/refact/browserShellApi";

export const MAX_UPLOAD_FILES = 1000;
export const CHUNK_RETRY_DELAYS_MS: readonly number[] = [250, 1_000, 2_000];

const MAX_OFFSET_RESYNCS = 3;
const OCTET_STREAM = "application/octet-stream";

const useAppStore = useStore.withTypes<AppStore>();

export type FileUploadFailure =
  | "quota"
  | "request_too_large"
  | "too_many"
  | "target_gone"
  | "incomplete"
  | "busy"
  | "unconfirmed"
  | "unavailable"
  | "failed";

export type FileUploadState =
  | { phase: "idle" }
  | {
      phase: "uploading";
      sentBytes: number;
      totalBytes: number;
      fileCount: number;
    }
  | { phase: "committing" }
  | { phase: "done" }
  | { phase: "gone" }
  | { phase: "failed"; reason: FileUploadFailure };

export type FileUploadTarget = {
  runtimeId: string;
  tabId: string;
  chooserId: string;
};

export type FileUploadOptions = { retryDelaysMs?: readonly number[] };

type Cancelable<T> = { unwrap: () => Promise<T>; abort: () => void };

type UploadRun = {
  cancelled: boolean;
  // Once the commit has started the page reads the staged files lazily: they must not be released.
  sealed: boolean;
  released: boolean;
  // The last commit got no answer, so the engine may or may not have set the files.
  unconfirmed: boolean;
  uploadId: string | null;
  pending: { abort: () => void } | null;
};

class UploadCancelled extends Error {}

class UploadProtocolError extends Error {}

const isRecord = (value: unknown): value is Record<string, unknown> =>
  typeof value === "object" && value !== null && !Array.isArray(value);

function isTransient(error: unknown): boolean {
  if (!isRecord(error)) return false;
  const { status } = error;
  return (
    status === "FETCH_ERROR" ||
    status === "TIMEOUT_ERROR" ||
    (typeof status === "number" && status >= 500 && status !== 501)
  );
}

function failureState(error: unknown): FileUploadState {
  if (error instanceof UploadProtocolError)
    return { phase: "failed", reason: "failed" };
  if (isPromptGone(error)) return { phase: "gone" };
  const { status, code } = browserShellError(error);
  if (code === "quota_exceeded") return { phase: "failed", reason: "quota" };
  if (status === 413) return { phase: "failed", reason: "request_too_large" };
  if (code === "upload_target_gone")
    return { phase: "failed", reason: "target_gone" };
  if (code === "upload_incomplete")
    return { phase: "failed", reason: "incomplete" };
  if (status === 501 || code === "not_implemented")
    return { phase: "failed", reason: "unavailable" };
  return { phase: "failed", reason: "failed" };
}

// Engine details can name staging paths, so only fixed copy is ever shown.
export function fileUploadFailureMessage(reason: FileUploadFailure): string {
  switch (reason) {
    case "quota":
      return "Those files are too large to upload to the browser.";
    case "request_too_large":
      return "Too many files or file paths are too long for one upload";
    case "too_many":
      return `Choose at most ${MAX_UPLOAD_FILES} files at a time.`;
    case "target_gone":
      return "The page no longer has a file field waiting for these files.";
    case "incomplete":
      return "The upload did not finish. Try again.";
    case "busy":
      return "This tab is busy right now. Try again in a moment.";
    case "unconfirmed":
      return "We could not confirm that the page received the files. Try again.";
    case "unavailable":
      return "This browser feature is not available yet";
    case "failed":
      return "The upload failed. Try again.";
  }
}

export function fileUploadPercent(
  state: Extract<FileUploadState, { phase: "uploading" }>,
): number {
  if (state.totalBytes === 0) return 100;
  return Math.min(100, Math.floor((state.sentBytes / state.totalBytes) * 100));
}

function describeFile(file: File): UploadFileMeta {
  return {
    name: file.name,
    size: file.size,
    ...(file.type ? { type: file.type } : {}),
    ...(file.webkitRelativePath
      ? { relative_path: file.webkitRelativePath }
      : {}),
  };
}

async function track<T>(
  run: UploadRun,
  request: Cancelable<T>,
  abortable: boolean,
): Promise<T> {
  if (abortable) run.pending = request;
  try {
    return await request.unwrap();
  } finally {
    run.pending = null;
  }
}

function plain<T>(sent: ShellRequest<T>): Cancelable<T> {
  return {
    abort: sent.abort,
    unwrap: async () => {
      const outcome = await sent.outcome;
      if (outcome.ok) return outcome.data;
      throw outcome.error;
    },
  };
}

function pause(run: UploadRun, ms: number): Promise<void> {
  return new Promise((resolve) => {
    const timer = setTimeout(() => {
      run.pending = null;
      resolve();
    }, ms);
    run.pending = {
      abort: () => {
        clearTimeout(timer);
        run.pending = null;
        resolve();
      },
    };
  });
}

export function useFileUpload(
  { runtimeId, tabId, chooserId }: FileUploadTarget,
  { retryDelaysMs = CHUNK_RETRY_DELAYS_MS }: FileUploadOptions = {},
) {
  const dispatch = useAppDispatch();
  const store = useAppStore();
  const [state, setState] = useState<FileUploadState>({ phase: "idle" });
  const active = useRef<UploadRun | null>(null);
  const staged = useRef<UploadRun | null>(null);

  const release = useCallback(
    async (run: UploadRun) => {
      if (run.uploadId === null || run.sealed || run.released) return;
      run.released = true;
      try {
        await dispatch(
          uploadsApi.endpoints.abortUpload.initiate(
            { upload_id: run.uploadId },
            { track: false },
          ),
        ).unwrap();
      } catch {
        return;
      }
    },
    [dispatch],
  );

  const abort = useCallback(async () => {
    const run = active.current ?? staged.current;
    if (!run) return;
    active.current = null;
    staged.current = null;
    run.cancelled = true;
    run.pending?.abort();
    setState({ phase: "idle" });
    await release(run);
  }, [release]);

  useEffect(
    () => () => {
      void abort();
    },
    [abort],
  );

  const commit = useCallback(
    async (run: UploadRun, uploadId: string) => {
      const retried = run.unconfirmed;
      run.unconfirmed = false;
      run.sealed = true;
      setState({ phase: "committing" });
      try {
        await track(
          run,
          dispatch(
            uploadsApi.endpoints.commitUpload.initiate(
              { upload_id: uploadId },
              { track: false },
            ),
          ),
          false,
        );
        if (!run.cancelled) setState({ phase: "done" });
      } catch (cause) {
        run.sealed = false;
        if (run.cancelled) {
          await release(run);
        } else if (retried && isShellStalePrompt(cause)) {
          run.sealed = true;
          setState({ phase: "done" });
        } else if (isShellTabBusy(cause)) {
          staged.current = run;
          setState({ phase: "failed", reason: "busy" });
        } else if (isTransient(cause)) {
          run.unconfirmed = true;
          staged.current = run;
          setState({ phase: "failed", reason: "unconfirmed" });
        } else {
          setState(failureState(cause));
          await release(run);
        }
      }
    },
    [dispatch, release],
  );

  const start = useCallback(
    async (files: readonly File[]) => {
      if (active.current !== null || files.length === 0) return;
      if (files.length > MAX_UPLOAD_FILES) {
        setState({ phase: "failed", reason: "too_many" });
        return;
      }
      const previous = staged.current;
      staged.current = null;
      if (previous) {
        previous.cancelled = true;
        void release(previous);
      }
      const run: UploadRun = {
        cancelled: false,
        sealed: false,
        released: false,
        unconfirmed: false,
        uploadId: null,
        pending: null,
      };
      active.current = run;
      const totalBytes = files.reduce((sum, file) => sum + file.size, 0);
      const cancelled = () => run.cancelled;

      const report = (sentBytes: number) => {
        if (!cancelled())
          setState({
            phase: "uploading",
            sentBytes,
            totalBytes,
            fileCount: files.length,
          });
      };

      const sendFile = async (
        uploadId: string,
        index: number,
        file: File,
        chunkBytes: number,
        sentBefore: number,
      ) => {
        let offset = 0;
        let attempts = 0;
        let resyncs = 0;
        let complete = false;
        while (!complete) {
          if (cancelled()) throw new UploadCancelled();
          const end = Math.min(offset + chunkBytes, file.size);
          try {
            const { received_bytes: received } = await track(
              run,
              dispatch(
                uploadsApi.endpoints.uploadChunk.initiate(
                  {
                    upload_id: uploadId,
                    index,
                    offset,
                    body: file.slice(offset, end, OCTET_STREAM),
                  },
                  { track: false },
                ),
              ),
              true,
            );
            if (
              !Number.isSafeInteger(received) ||
              received > file.size ||
              (end > offset && received <= offset)
            )
              throw new UploadProtocolError();
            attempts = 0;
            resyncs = 0;
            offset = received;
            complete = offset >= file.size;
            report(sentBefore + offset);
          } catch (cause) {
            if (cancelled()) throw new UploadCancelled();
            const expected = expectedUploadOffset(cause);
            if (expected !== null) {
              if (
                expected === offset ||
                expected > file.size ||
                ++resyncs > MAX_OFFSET_RESYNCS
              )
                throw new UploadProtocolError();
              offset = expected;
              complete = offset >= file.size;
              report(sentBefore + offset);
            } else if (
              !isTransient(cause) ||
              attempts >= retryDelaysMs.length
            ) {
              throw cause;
            } else {
              await pause(run, retryDelaysMs[attempts]);
              attempts += 1;
            }
          }
        }
      };

      try {
        report(0);
        const reply = await track(
          run,
          plain(
            sendBeginUpload(store, {
              runtime_id: runtimeId,
              tab_id: tabId,
              chooser_id: chooserId,
              files: files.map(describeFile),
            }),
          ),
          false,
        );
        const uploadId = beginUploadId(reply);
        if (uploadId === null) throw new UploadProtocolError();
        run.uploadId = uploadId;
        if (cancelled()) throw new UploadCancelled();
        const chunkBytes = beginChunkBytes(reply);
        if (chunkBytes === null) throw new UploadProtocolError();
        let sent = 0;
        for (const [index, file] of files.entries()) {
          await sendFile(uploadId, index, file, chunkBytes, sent);
          sent += file.size;
        }
        if (cancelled()) throw new UploadCancelled();
        await commit(run, uploadId);
      } catch (cause) {
        if (!cancelled()) setState(failureState(cause));
        await release(run);
      } finally {
        if (active.current === run) active.current = null;
      }
    },
    [
      chooserId,
      commit,
      dispatch,
      release,
      retryDelaysMs,
      runtimeId,
      store,
      tabId,
    ],
  );

  const retry = useCallback(async () => {
    const run = staged.current;
    const uploadId = run?.uploadId;
    if (!run || !uploadId || active.current !== null) return;
    staged.current = null;
    active.current = run;
    try {
      await commit(run, uploadId);
    } finally {
      if (active.current === run) active.current = null;
    }
  }, [commit]);

  return { state, start, retry, abort };
}
