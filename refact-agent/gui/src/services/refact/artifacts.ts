import type { RootState } from "../../app/store";
import { isRecord } from "../../utils/isRecord";
import { buildApiUrlFromState } from "./apiUrl";
import { filesApi, type ReadFileResponse } from "./files";

export type ArtifactResolveRequest = {
  chatId: string;
  relPath: string;
};

/**
 * A bounded, chat-scoped read of one artifact (`/v1/artifacts/resolve` with
 * `preview=true`). Authorized by access to the chat (or, for a thread fork,
 * to the chat its answer was published in), never by a filesystem path.
 */
export type ArtifactReadRequest = ArtifactResolveRequest & {
  lineStart?: number;
  lineEnd?: number;
  /** Cache key only: the resolved revision, so a rewritten file refetches. */
  revision?: string;
};

export type ArtifactPreviewContent = {
  content: string;
  language: string | null;
  size: number;
  truncated: boolean;
  line_start: number | null;
  line_end: number | null;
  mtime_ms: number;
  digest: string;
  binary: boolean;
  image_mime: string | null;
  image_data: string | null;
};

export type ArtifactResolveResponse = {
  chat_id: string;
  rel_path: string;
  path: string;
  artifacts_dir: string;
  exists: boolean;
  bytes: number | null;
  modified_at_ms: number | null;
  /** A preserved copy linked from a published thread answer. */
  published?: boolean;
  preview?: ArtifactPreviewContent;
};

const isCount = (value: unknown): value is number =>
  typeof value === "number" && Number.isSafeInteger(value) && value >= 0;

const isNullableCount = (value: unknown): value is number | null =>
  value === null || isCount(value);

const isNullableString = (value: unknown): value is string | null =>
  value === null || typeof value === "string";

export function isArtifactPreviewContent(
  value: unknown,
): value is ArtifactPreviewContent {
  return (
    isRecord(value) &&
    typeof value.content === "string" &&
    isNullableString(value.language) &&
    isCount(value.size) &&
    typeof value.truncated === "boolean" &&
    isNullableCount(value.line_start) &&
    isNullableCount(value.line_end) &&
    isCount(value.mtime_ms) &&
    typeof value.digest === "string" &&
    value.digest.length > 0 &&
    typeof value.binary === "boolean" &&
    isNullableString(value.image_mime) &&
    isNullableString(value.image_data)
  );
}

export function isArtifactResolveResponse(
  value: unknown,
): value is ArtifactResolveResponse {
  return (
    isRecord(value) &&
    typeof value.chat_id === "string" &&
    typeof value.rel_path === "string" &&
    typeof value.path === "string" &&
    value.path.length > 0 &&
    typeof value.artifacts_dir === "string" &&
    typeof value.exists === "boolean" &&
    isNullableCount(value.bytes) &&
    isNullableCount(value.modified_at_ms) &&
    (value.published === undefined || typeof value.published === "boolean") &&
    (value.preview === undefined || isArtifactPreviewContent(value.preview))
  );
}

const invalidResponse = (error: string) => ({
  error: { status: "CUSTOM_ERROR" as const, error },
});

export const artifactsApi = filesApi
  .enhanceEndpoints({ addTagTypes: ["Artifact"] })
  .injectEndpoints({
    endpoints: (builder) => ({
      resolveArtifact: builder.query<
        ArtifactResolveResponse,
        ArtifactResolveRequest
      >({
        queryFn: async ({ chatId, relPath }, api, _options, baseQuery) => {
          const result = await baseQuery({
            url: buildApiUrlFromState(
              api.getState() as RootState,
              "/v1/artifacts/resolve",
              { chat_id: chatId, path: relPath },
            ),
            credentials: "same-origin",
            redirect: "follow",
          });
          if (result.error) return { error: result.error };
          const data: unknown = result.data;
          if (
            !isArtifactResolveResponse(data) ||
            data.chat_id !== chatId ||
            data.rel_path !== relPath
          ) {
            return invalidResponse("Invalid artifact resolve response");
          }
          return { data };
        },
        providesTags: (_result, _error, { chatId }) => [
          { type: "Artifact", id: chatId },
        ],
      }),
      readArtifact: builder.query<ReadFileResponse, ArtifactReadRequest>({
        queryFn: async (
          { chatId, relPath, lineStart, lineEnd },
          api,
          _options,
          baseQuery,
        ) => {
          const result = await baseQuery({
            url: buildApiUrlFromState(
              api.getState() as RootState,
              "/v1/artifacts/resolve",
              {
                chat_id: chatId,
                path: relPath,
                preview: "true",
                line_start: lineStart,
                line_end: lineEnd,
              },
            ),
            credentials: "same-origin",
            redirect: "follow",
          });
          if (result.error) return { error: result.error };
          const data: unknown = result.data;
          if (
            !isArtifactResolveResponse(data) ||
            data.chat_id !== chatId ||
            data.rel_path !== relPath
          ) {
            return invalidResponse("Invalid artifact preview response");
          }
          if (!data.exists) return invalidResponse("Artifact not found");
          if (!data.preview) {
            return invalidResponse("Artifact preview unavailable");
          }
          const { preview } = data;
          return {
            data: {
              path: data.path,
              content: preview.content,
              language: preview.language,
              size: preview.size,
              truncated: preview.truncated,
              line_start: preview.line_start,
              line_end: preview.line_end,
              mtime_ms: preview.mtime_ms,
              binary: preview.binary,
              digest: preview.digest,
              can_edit: false,
              image_mime: preview.image_mime,
              image_data: preview.image_data,
            },
          };
        },
        providesTags: (_result, _error, { chatId }) => [
          { type: "Artifact", id: chatId },
        ],
      }),
    }),
  });

export const { useResolveArtifactQuery, useReadArtifactQuery } = artifactsApi;
