import type { AttachmentFileRef } from "../../services/refact/types";

export const TEXT_PREVIEW_BYTES = 64 * 1024;
const MEDIA_PREVIEW_BYTES = 32 * 1024 * 1024;
const SHEET_PREVIEW_BYTES = 2 * 1024 * 1024;

export function previewFormat({
  mime,
  name,
  bytes,
}: Pick<AttachmentFileRef, "name" | "mime" | "bytes">) {
  const type = mime.toLowerCase().split(";")[0].trim();
  const ext = name.toLowerCase().split(".").pop() ?? "";
  // When browsers don't supply a MIME (notably for source files), use the extension.
  const fallback = !type || type === "application/octet-stream";
  const byExtension: Record<string, string> = {
    png: "image/png",
    jpg: "image/jpeg",
    jpeg: "image/jpeg",
    gif: "image/gif",
    webp: "image/webp",
    avif: "image/avif",
    bmp: "image/bmp",
    mp4: "video/mp4",
    webm: "video/webm",
    mov: "video/quicktime",
    mp3: "audio/mpeg",
    wav: "audio/wav",
    ogg: "audio/ogg",
    m4a: "audio/mp4",
    flac: "audio/flac",
    pdf: "application/pdf",
  };
  const media =
    fallback && Object.prototype.hasOwnProperty.call(byExtension, ext)
      ? byExtension[ext]
      : type;
  if (
    type.startsWith("text/") ||
    /^(application\/(json|.*\+json|xml|.*\+xml|javascript|yaml|toml)|image\/svg\+xml)$/u.test(
      type,
    ) ||
    (fallback &&
      /^(txt|md|jsonl?|ya?ml|toml|xml|csv|tsv|[cm]?jsx?|tsx?|py|rs|go|java|kt|c|cpp|h|hpp|cs|rb|php|swift|sh|bash|zsh|html?|css|scss|sass|less|sql|graphql|env|gitignore|dockerfile|dockerignore|log|ini|diff|patch)$/u.test(
        ext,
      ))
  )
    return { kind: "text" as const, mime: "text/plain" };
  if (
    bytes <= SHEET_PREVIEW_BYTES &&
    (type ===
      "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" ||
      (fallback && ext === "xlsx"))
  )
    return { kind: "sheet" as const, mime: type };
  if (bytes > MEDIA_PREVIEW_BYTES) return null;
  if (/^image\/(png|jpeg|gif|webp|avif|bmp)$/u.test(media))
    return { kind: "image" as const, mime: media };
  if (/^audio\/(mpeg|mp4|ogg|wav|x-wav|webm|flac|aac)$/u.test(media))
    return { kind: "audio" as const, mime: media };
  if (/^video\/(mp4|webm|ogg|quicktime)$/u.test(media))
    return { kind: "video" as const, mime: media };
  if (media === "application/pdf") return { kind: "pdf" as const, mime: media };
  return null;
}

/** Stop consuming the stream at the preview limit, even if length metadata was wrong. */
export async function readAttachmentBytes(
  response: Response,
  size: number,
  prefix = size,
): Promise<Blob> {
  const reported = response.headers.get("content-encoding")
    ? null
    : response.headers.get("content-length");
  if (reported !== null && Number(reported) !== size)
    throw new Error("Attachment size does not match the message.");
  if (reported !== null && prefix === size) {
    const blob = await response.blob();
    if (blob.size !== size) throw new Error("Incomplete attachment.");
    return blob;
  }
  const reader = response.body?.getReader();
  const chunks: BlobPart[] = [];
  let length = 0;
  if (reader)
    try {
      for (;;) {
        const { value, done } = await reader.read();
        if (done) break;
        if (length + value.length > size)
          throw new Error("Attachment exceeds its recorded size.");
        const next = value.slice(0, Math.min(value.length, prefix - length));
        chunks.push(next);
        length += next.length;
        if (length === prefix && prefix < size) break;
      }
    } finally {
      void reader.cancel().catch(() => undefined);
      reader.releaseLock();
    }
  if (length !== Math.min(size, prefix))
    throw new Error("Incomplete attachment.");
  return new Blob(chunks);
}
