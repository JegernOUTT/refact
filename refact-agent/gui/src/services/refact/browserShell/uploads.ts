import { browserShellApi, browserShellError } from "../browserShellApi";
import {
  sendShellRequest,
  type ShellOk,
  type ShellRequestStore,
} from "./prompts";

export type UploadFileMeta = {
  name: string;
  size: number;
  type?: string;
  relative_path?: string;
};

export type UploadBeginRequest = {
  runtime_id: string;
  tab_id: string;
  chooser_id: string;
  files: UploadFileMeta[];
};

export type UploadChunkRequest = {
  upload_id: string;
  index: number;
  offset: number;
  body: Blob;
};

export type UploadChunkResponse = { received_bytes: number };

export type UploadCommitResponse = ShellOk & { files: number };

export type UploadIdRequest = { upload_id: string };

export const uploadsApi = browserShellApi.injectEndpoints({
  endpoints: (build) => ({
    uploadChunk: build.mutation<UploadChunkResponse, UploadChunkRequest>({
      query: ({ upload_id, index, offset, body }) => ({
        path: "uploads/chunk",
        params: { upload_id, index, offset },
        body,
      }),
    }),
    commitUpload: build.mutation<UploadCommitResponse, UploadIdRequest>({
      query: (body) => ({ path: "uploads/commit", body }),
    }),
    abortUpload: build.mutation<ShellOk, UploadIdRequest>({
      query: (body) => ({ path: "uploads/abort", body }),
    }),
  }),
});

// Sent without Redux actions: the file names and folder paths in it must not reach action history.
export const sendBeginUpload = (
  store: ShellRequestStore,
  request: UploadBeginRequest,
) => sendShellRequest<unknown>(store, "uploads/begin", request);

const isRecord = (value: unknown): value is Record<string, unknown> =>
  typeof value === "object" && value !== null && !Array.isArray(value);

export function beginUploadId(reply: unknown): string | null {
  return isRecord(reply) &&
    typeof reply.upload_id === "string" &&
    reply.upload_id !== ""
    ? reply.upload_id
    : null;
}

export function beginChunkBytes(reply: unknown): number | null {
  return isRecord(reply) &&
    typeof reply.chunk_bytes === "number" &&
    Number.isSafeInteger(reply.chunk_bytes) &&
    reply.chunk_bytes > 0
    ? reply.chunk_bytes
    : null;
}

export function expectedUploadOffset(error: unknown): number | null {
  if (browserShellError(error).code !== "bad_offset") return null;
  if (!isRecord(error) || !isRecord(error.data)) return null;
  const offset = error.data.expected_offset;
  return typeof offset === "number" &&
    Number.isSafeInteger(offset) &&
    offset >= 0
    ? offset
    : null;
}
