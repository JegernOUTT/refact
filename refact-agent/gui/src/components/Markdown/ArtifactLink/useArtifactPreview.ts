import { useEffect, useMemo, useState } from "react";
import { skipToken } from "@reduxjs/toolkit/query/react";

import { useIsIntersecting } from "../../ScrollArea/useIsIntersecting";
import {
  imageDataUrl,
  type ReadFileResponse,
} from "../../../services/refact/files";
import {
  useReadArtifactQuery,
  useResolveArtifactQuery,
  type ArtifactReadRequest,
  type ArtifactResolveResponse,
} from "../../../services/refact/artifacts";
import type { ArtifactLink } from "../../../utils/artifactLinks";
import {
  parseDelimitedPreview,
  previewByteLimit,
  previewLineCount,
  svgDataUrl,
  type ArtifactKind,
} from "./artifactKind";
import { buildHtmlPreviewDocument } from "./htmlPreviewDocument";

export type ArtifactPreviewData =
  | { type: "image"; src: string }
  | { type: "svg"; src: string }
  | { type: "html"; srcDoc: string }
  | { type: "markdown"; content: string }
  | { type: "table"; rows: string[][] }
  | { type: "text"; content: string };

export type ArtifactPreviewStatus =
  | "idle"
  | "skipped"
  | "loading"
  | "ready"
  | "failed";

const VISIBILITY_OPTIONS: IntersectionObserverInit = { rootMargin: "200px" };

export function useResolvedArtifact(link: ArtifactLink, visible: boolean) {
  const result = useResolveArtifactQuery(visible ? link : skipToken, {
    refetchOnMountOrArgChange: true,
  });
  return {
    ...result,
    currentData: result.isError ? undefined : result.currentData,
  };
}

export function useSeenOnce(element: HTMLElement | null): boolean {
  const intersecting = useIsIntersecting(element, VISIBILITY_OPTIONS);
  const [seen, setSeen] = useState(false);
  useEffect(() => {
    if (intersecting) setSeen(true);
  }, [intersecting]);
  return seen;
}

function headLines(content: string, count: number): string {
  return content.split("\n").slice(0, count).join("\n");
}

function previewFromFile(
  kind: ArtifactKind,
  file: ReadFileResponse,
): ArtifactPreviewData | null {
  if (kind === "image") {
    const src = imageDataUrl(file.image_mime, file.image_data);
    return src ? { type: "image", src } : null;
  }
  if (file.binary) return null;
  const lines = previewLineCount(kind);
  switch (kind) {
    case "svg":
      return file.truncated
        ? null
        : { type: "svg", src: svgDataUrl(file.content) };
    case "html":
      return file.truncated
        ? null
        : { type: "html", srcDoc: buildHtmlPreviewDocument(file.content) };
    case "markdown":
      return {
        type: "markdown",
        content: headLines(file.content, lines ?? 0),
      };
    case "csv":
    case "tsv": {
      const rows = parseDelimitedPreview(
        headLines(file.content, lines ?? 0),
        kind === "csv" ? "," : "\t",
      );
      return rows.length > 0 ? { type: "table", rows } : null;
    }
    case "text":
      return { type: "text", content: headLines(file.content, lines ?? 0) };
    default:
      return null;
  }
}

/**
 * Previews read the artifact through its chat-scoped route (`useReadArtifactQuery`),
 * never by filesystem path: every reader of the chat can preview its artifacts,
 * including ones kept under `.refact` and preserved copies of published thread
 * answers, and nobody else can.
 */
export function useArtifactPreview(
  resolved: ArtifactResolveResponse | undefined,
  kind: ArtifactKind,
  visible: boolean,
): { preview: ArtifactPreviewData | null; status: ArtifactPreviewStatus } {
  const eligible =
    resolved !== undefined &&
    resolved.exists &&
    kind !== "none" &&
    (resolved.bytes === null || resolved.bytes <= previewByteLimit(kind));

  const request = useMemo((): ArtifactReadRequest | null => {
    if (!resolved || !eligible) return null;
    const revision = `${String(resolved.modified_at_ms)}:${String(
      resolved.bytes,
    )}`;
    const base = {
      chatId: resolved.chat_id,
      relPath: resolved.rel_path,
      revision,
    };
    const lines = previewLineCount(kind);
    return lines === null ? base : { ...base, lineStart: 1, lineEnd: lines };
  }, [eligible, kind, resolved]);

  const { currentData: data, isError } = useReadArtifactQuery(
    request && visible ? request : skipToken,
  );

  const preview = useMemo(
    () => (data ? previewFromFile(kind, data) : null),
    [data, kind],
  );

  if (!request) return { preview: null, status: "skipped" };
  if (!visible) return { preview: null, status: "idle" };
  if (isError) return { preview: null, status: "failed" };
  if (!data) return { preview: null, status: "loading" };
  return preview
    ? { preview, status: "ready" }
    : { preview: null, status: "failed" };
}
