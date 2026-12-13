import { useEffect, useRef, useState } from "react";
import { CircleStop, Download, Eye, EyeOff } from "lucide-react";
import {
  draftAttachmentFiles,
  type DraftAttachment,
} from "../../utils/attachmentFiles";
import { useAppSelector } from "../../hooks/useAppSelector";
import { useEffectOnce } from "../../hooks/useEffectOnce";
import { useVerifiedSession } from "../../features/Auth/AuthGate/authPermissions";
import { useIsIntersecting } from "../ScrollArea/useIsIntersecting";
import { MAX_IMAGE_PREVIEW_BYTES } from "../Markdown/ArtifactLink/artifactKind";
import { AttachmentTile } from "../ChatForm/AttachmentTile";
import { selectApiKey } from "../../features/Config/configSlice";
import { formatBytes } from "../../features/Performance/performanceFormatters";
import {
  buildApiUrlFromState,
  hasUsableEngineEndpoint,
} from "../../services/refact/apiUrl";
import type {
  AttachmentFileRef,
  ChatAttachment,
} from "../../services/refact/types";
import { BlockAction } from "../Markdown/MarkdownBlock";
import {
  previewFormat,
  readAttachmentBytes,
  TEXT_PREVIEW_BYTES,
} from "./attachmentPreview";
import { workbookExcerpt } from "./attachmentWorkbook";
import styles from "./ChatAttachmentCard.module.css";

type Preview =
  | { text: string }
  | { rows: string[][] }
  | { url: string; kind: "image" | "video" | "audio" | "pdf" };

type RemoteSource = { url: string; apiKey?: string | null };

async function loadAttachment(
  source: RemoteSource,
  signal: AbortSignal,
  bytes: number,
  limit = bytes,
) {
  const response = await fetch(source.url, {
    signal,
    redirect: "error",
    cache: "no-store",
    headers: source.apiKey
      ? { Authorization: `Bearer ${source.apiKey}` }
      : undefined,
  });
  if (!response.ok)
    throw new Error(`Could not load attachment (${response.status}).`);
  return readAttachmentBytes(response, bytes, limit);
}

type InlineFormat = { kind: "text" | "image"; mime: string };
const visibility = { rootMargin: "200px" };

function InlinePreview({
  file,
  source,
  format,
}: {
  file: AttachmentFileRef;
  source: RemoteSource;
  format: InlineFormat;
}) {
  const [element, setElement] = useState<HTMLSpanElement | null>(null);
  const visible = useIsIntersecting(element, visibility);
  const [preview, setPreview] = useState<
    { url: string } | { text: string } | null
  >();
  const { apiKey, url } = source;
  const { bytes } = file;
  const { kind, mime } = format;
  useEffect(() => {
    if (!visible) return;
    const controller = new AbortController();
    const { signal } = controller;
    let src: string | undefined;
    async function load() {
      try {
        const blob = await loadAttachment({ url, apiKey }, signal, bytes);
        signal.throwIfAborted();
        if (kind === "image") {
          src = URL.createObjectURL(blob.slice(0, bytes, mime));
          setPreview({ url: src });
        } else {
          const text = await blob.text();
          if (!signal.aborted) setPreview({ text: text.slice(0, 512) });
        }
      } catch {
        if (!signal.aborted) {
          controller.abort();
          setPreview(null);
        }
      }
    }
    void load();
    return () => {
      controller.abort();
      if (src) URL.revokeObjectURL(src);
      setPreview(undefined);
    };
  }, [visible, apiKey, url, bytes, kind, mime]);

  return (
    <span ref={setElement} className={styles.inline} data-kind={kind}>
      {preview === undefined ? (
        "Loading preview…"
      ) : preview === null ? (
        "Preview unavailable"
      ) : "url" in preview ? (
        <img
          src={preview.url}
          alt={file.name}
          decoding="async"
          onError={() => setPreview(null)}
        />
      ) : (
        <span className={styles.snippet}>{preview.text || "(Empty file)"}</span>
      )}
    </span>
  );
}

type FileProps = {
  file: Pick<AttachmentFileRef, "name" | "mime" | "bytes">;
  label?: string;
  initialPreview?: boolean;
  source: RemoteSource | { file: File };
};

function FileCard({ source, file, label, initialPreview }: FileProps) {
  const format = previewFormat(file);
  const [preview, setPreview] = useState<Preview>();
  const [error, setError] = useState<string>();
  const [busy, setBusy] = useState(false);
  const request = useRef<AbortController>();
  const previewUrl = useRef<string>();
  const clear = () => {
    request.current?.abort();
    request.current = undefined;
    if (previewUrl.current) URL.revokeObjectURL(previewUrl.current);
    previewUrl.current = undefined;
  };
  useEffectOnce(() => {
    if (initialPreview && format) void open(false);
    return clear;
  });
  async function open(download: boolean) {
    clear();
    setError(undefined);
    setPreview(undefined);
    setBusy(true);
    const controller = new AbortController();
    request.current = controller;
    try {
      const limit =
        !download && format?.kind === "text"
          ? Math.min(file.bytes, TEXT_PREVIEW_BYTES)
          : file.bytes;
      let blob: Blob;
      if ("file" in source) {
        blob = source.file.slice(0, limit);
      } else {
        blob = await loadAttachment(
          source,
          controller.signal,
          file.bytes,
          limit,
        );
      }
      controller.signal.throwIfAborted();
      if (download) {
        const src = URL.createObjectURL(
          blob.slice(0, blob.size, "application/octet-stream"),
        );
        const link = document.createElement("a");
        link.href = src;
        link.download = file.name;
        link.click();
        setTimeout(() => URL.revokeObjectURL(src), 1000);
      } else if (format?.kind === "text") {
        const text = await blob.text();
        if (!controller.signal.aborted) setPreview({ text });
      } else if (format?.kind === "sheet") {
        const rows = await workbookExcerpt(blob);
        if (!controller.signal.aborted) setPreview({ rows });
      } else if (format) {
        const src = URL.createObjectURL(blob.slice(0, blob.size, format.mime));
        previewUrl.current = src;
        setPreview({ url: src, kind: format.kind });
      }
    } catch (cause) {
      if (!controller.signal.aborted)
        setError(
          cause instanceof Error ? cause.message : "Could not load attachment.",
        );
    } finally {
      if (!controller.signal.aborted) setBusy(false);
      controller.abort();
    }
  }
  return (
    <section
      className={styles.card}
      aria-label={`${label ?? "Attachment"}: ${file.name}`}
      onClick={(e) => e.stopPropagation()}
    >
      <div className={styles.summary}>
        <span>
          {label ? (
            <>
              {label}: <strong>{file.name}</strong>
            </>
          ) : (
            file.mime
          )}
        </span>
        <div className={styles.actions}>
          <span title={`${file.bytes.toLocaleString()} bytes`}>
            {formatBytes(file.bytes)}
          </span>
          {format && (
            <BlockAction
              aria-label={preview ? "Close preview" : "Preview"}
              icon={preview ? EyeOff : Eye}
              aria-expanded={!!preview}
              disabled={busy}
              onClick={() => {
                if (!preview) void open(false);
                else {
                  clear();
                  setPreview(undefined);
                }
              }}
            />
          )}
          <BlockAction
            aria-label="Download"
            icon={Download}
            disabled={busy}
            onClick={() => void open(true)}
          />
          {busy && (
            <BlockAction
              aria-label="Cancel loading"
              icon={CircleStop}
              onClick={() => {
                clear();
                setBusy(false);
              }}
            />
          )}
        </div>
      </div>
      {error && <span role="alert">{error}</span>}
      {preview && (
        <div className={styles.preview}>
          {"text" in preview ? (
            <>
              {file.bytes > TEXT_PREVIEW_BYTES && (
                <small>Showing the first 64 KiB</small>
              )}
              <pre>{preview.text || "(Empty file)"}</pre>
            </>
          ) : "rows" in preview ? (
            <table>
              <caption>Worksheet excerpt (up to 30 rows × 12 columns)</caption>
              <tbody>
                {preview.rows.map((row, i) => (
                  <tr key={i}>
                    {row.map((cell, j) => (
                      <td key={j}>{cell}</td>
                    ))}
                  </tr>
                ))}
              </tbody>
            </table>
          ) : preview.kind === "image" ? (
            <img src={preview.url} alt={file.name} />
          ) : preview.kind === "video" ? (
            <video controls src={preview.url} />
          ) : preview.kind === "audio" ? (
            <audio controls src={preview.url} />
          ) : (
            <>
              <iframe
                title={`PDF preview: ${file.name}`}
                src={preview.url}
                sandbox=""
                referrerPolicy="no-referrer"
              />
              <small>
                If the PDF viewer is unavailable, download the original.
              </small>
            </>
          )}
        </div>
      )}
    </section>
  );
}

export function DraftAttachmentCard({
  attachment,
  onRemove,
}: {
  attachment: DraftAttachment;
  onRemove?: () => void;
}) {
  const pair = draftAttachmentFiles(attachment);
  const format = previewFormat(attachment.edited ?? attachment);
  const image =
    format?.kind === "image" ? pair?.edited ?? pair?.original : undefined;
  const [thumbnail, setThumbnail] = useState<string>();
  useEffect(() => {
    if (!image) return;
    const url = URL.createObjectURL(image);
    setThumbnail(url);
    return () => URL.revokeObjectURL(url);
  }, [image]);
  return (
    <AttachmentTile
      kind="attachment"
      id={attachment.id}
      name={attachment.name}
      src={image && thumbnail}
      canPreview={!!pair && !!format}
      onRemove={onRemove}
      details={
        pair ? (
          <>
            {pair.edited && attachment.edited && (
              <FileCard
                file={attachment.edited}
                source={{ file: pair.edited }}
                label="Edited version"
                initialPreview
              />
            )}
            <FileCard
              file={attachment}
              source={{ file: pair.original }}
              label={pair.edited ? "Original" : undefined}
              initialPreview={!pair.edited}
            />
          </>
        ) : (
          <span>Reselect file to preview</span>
        )
      }
    />
  );
}

export function ChatAttachmentCard({
  chatId,
  attachment,
  onRemove,
  transcript,
}: {
  chatId: string;
  attachment: ChatAttachment;
  transcript?: boolean;
  onRemove?: () => void;
}) {
  const url = useAppSelector((state) =>
    buildApiUrlFromState(
      state,
      `/v1/chats/${encodeURIComponent(chatId)}/attachments`,
    ),
  );
  const apiKey = useAppSelector(selectApiKey);
  const auth = useRef({ apiKey, version: 0 });
  if (auth.current.apiKey !== apiKey)
    auth.current = { apiKey, version: auth.current.version + 1 };
  const caller = useVerifiedSession()?.caller;
  const connected = useAppSelector((state) =>
    hasUsableEngineEndpoint(state.config),
  );
  if (caller?.kind === "unauthenticated")
    return <span>Attachment unavailable</span>;
  const file = attachment.edited ?? attachment;
  const format = previewFormat(file);
  const source = (file: AttachmentFileRef) => ({
    url: `${url}/${encodeURIComponent(file.path)}`,
    apiKey,
  });
  return (
    <AttachmentTile
      key={JSON.stringify([
        url,
        auth.current.version,
        caller?.kind,
        caller?.account?.id,
        caller?.account?.role,
        attachment,
      ])}
      kind="attachment"
      id={attachment.path}
      name={attachment.name}
      canPreview={!!format}
      inlinePreview={
        transcript &&
        connected &&
        typeof IntersectionObserver !== "undefined" &&
        ((format?.kind === "image" && file.bytes <= MAX_IMAGE_PREVIEW_BYTES) ||
          (format?.kind === "text" && file.bytes <= TEXT_PREVIEW_BYTES)) ? (
          <InlinePreview file={file} format={format} source={source(file)} />
        ) : undefined
      }
      onRemove={onRemove}
      details={
        <>
          {attachment.edited && (
            <FileCard
              file={attachment.edited}
              source={source(attachment.edited)}
              label="Edited version"
              initialPreview
            />
          )}
          <FileCard
            file={attachment}
            source={source(attachment)}
            label={
              attachment.as_message
                ? "Original message"
                : attachment.edited
                  ? "Original"
                  : undefined
            }
            initialPreview={!attachment.edited}
          />
        </>
      }
    />
  );
}
