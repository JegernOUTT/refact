import { v4 as uuidv4 } from "uuid";
import {
  buildApiUrl,
  hasUsableEngineEndpoint,
  type EngineApiConfig,
} from "../services/refact/apiUrl";
import type { MessageContent } from "../services/refact/chatCommands";
import type { ChatAttachment } from "../services/refact/types";

export const MAX_ATTACHED_IMAGES = 50;
const CHUNK_SIZE = 4 * 1024 * 1024;
export const MAX_ATTACHMENT_FILE_SIZE = 512 * 1024 * 1024;

export const SUPPORTED_IMAGE_MIME_TYPES = [
  "image/png",
  "image/jpeg",
  "image/webp",
  "image/gif",
  "image/avif",
  "image/bmp",
] as const;

const SUPPORTED_IMAGE_MIME_TYPE_SET = new Set<string>(
  SUPPORTED_IMAGE_MIME_TYPES,
);

export function isSupportedImageFile(file: File): boolean {
  return SUPPORTED_IMAGE_MIME_TYPE_SET.has(file.type.toLowerCase());
}

export function attachmentFileError(file: File): string | null {
  if (file.size > MAX_ATTACHMENT_FILE_SIZE) {
    return `Could not attach ${file.name}: file exceeds the 512 MiB limit`;
  }
  return null;
}

export type DraftAttachment = {
  id: string;
  name: string;
  mime: string;
  bytes: number;
  as_context?: true;
  edited?: { name: string; mime: string; bytes: number };
};
export type UploadChoice = { upload_model: string } | { link_only: true };
const uploadImageTypes = new Set([
  "image/png",
  "image/jpeg",
  "image/webp",
  "image/gif",
]);
export function attachmentSupportsUpload(file: {
  mime: string;
  edited?: { mime: string };
}) {
  return uploadImageTypes.has((file.edited?.mime ?? file.mime).toLowerCase());
}
const originals = new WeakMap<
  DraftAttachment,
  { original: File; edited?: File }
>();

export function createDraftAttachment(
  original: File,
  edited?: File,
): DraftAttachment {
  const item = {
    id: uuidv4(),
    name: original.name,
    mime: original.type || "application/octet-stream",
    bytes: original.size,
    ...(edited && edited !== original
      ? { edited: { name: edited.name, mime: edited.type, bytes: edited.size } }
      : {}),
  };
  originals.set(item, {
    original,
    edited: edited === original ? undefined : edited,
  });
  return item;
}

export function createComposerContext(content: string): DraftAttachment {
  const context = createDraftAttachment(
    new File([content], "composer-context.md", { type: "text/markdown" }),
  );
  context.as_context = true;
  return context;
}

export function selectedFileCount(files: ChatAttachment[]) {
  return files.filter((file) => !file.as_message && !file.as_context).length;
}

export function draftAttachmentFiles(item: DraftAttachment) {
  return originals.get(item);
}

export function exceedsChatCommandTextLimit(text: string) {
  const limit = 2 * 1024 * 1024;
  return (
    text.length > limit ||
    (text.length * 3 > limit && new Blob([text]).size > limit)
  );
}

export function messageNeedsFile(text: string) {
  if (text.length <= 64_000) return false;
  // Count Unicode scalars just at the boundary; long strings need no allocation.
  return text.length > 128_000 || Array.from(text).length > 64_000;
}

type AttachmentRef = Pick<ChatAttachment, "name" | "mime" | "bytes" | "path">;

export async function stageMessageAttachments(
  chatId: string,
  content: MessageContent,
  files: DraftAttachment[],
  choice: UploadChoice | undefined,
  config: EngineApiConfig,
  apiKey: string | undefined,
  isCurrent: () => boolean,
): Promise<{ content: MessageContent; attachments: ChatAttachment[] }> {
  const contexts = files.filter((file) => file.as_context).length;
  if (contexts > 1 || files.length - contexts > MAX_ATTACHED_IMAGES)
    throw new Error("Attach at most 50 files per message.");
  const checkConnection = () => {
    if (!isCurrent() || !hasUsableEngineEndpoint(config))
      throw new Error(
        "The engine connection changed before sending attachments.",
      );
  };
  async function upload(file: File): Promise<AttachmentRef> {
    const error = attachmentFileError(file);
    if (error) throw new Error(error);
    const upload_id = uuidv4();
    const mime = file.type || "application/octet-stream";
    let offset = 0;
    do {
      checkConnection();
      const end = Math.min(file.size, offset + CHUNK_SIZE);
      const url = buildApiUrl(
        config,
        `/v1/chats/${encodeURIComponent(chatId)}/attachments`,
        { upload_id, offset, total: file.size, name: file.name, mime },
      );
      const res = await fetch(url, {
        method: "POST",
        redirect: "error",
        credentials: "same-origin",
        headers: {
          "Content-Type": "application/octet-stream",
          ...(apiKey ? { Authorization: `Bearer ${apiKey}` } : {}),
        },
        body: file.slice(offset, end),
      });
      if (!res.ok)
        throw new Error(
          `Could not attach ${file.name}: ${res.status} ${res.statusText}`,
        );
      const data: unknown = await res.json();
      checkConnection();
      if (end === file.size) {
        if (
          data &&
          typeof data === "object" &&
          "name" in data &&
          typeof data.name === "string" &&
          "mime" in data &&
          typeof data.mime === "string" &&
          "bytes" in data &&
          data.bytes === file.size &&
          "path" in data &&
          typeof data.path === "string" &&
          /^attachment-[a-f0-9]{64}\.[a-z0-9]{1,12}$/.test(data.path)
        ) {
          return {
            name: data.name,
            mime: data.mime,
            bytes: data.bytes,
            path: data.path,
          };
        }
        throw new Error(`Invalid attachment receipt for ${file.name}`);
      }
      if (
        !data ||
        typeof data !== "object" ||
        !("offset" in data) ||
        data.offset !== end
      )
        throw new Error(`Invalid attachment offset for ${file.name}`);
      offset = end;
    } while (offset < file.size);
    throw new Error(`Incomplete attachment: ${file.name}`);
  }

  const attachments: ChatAttachment[] = [];
  for (const item of files) {
    const data = originals.get(item);
    if (!data) throw new Error(`Reselect ${item.name} before sending.`);
    const original = await upload(data.original);
    attachments.push({
      type: "attachment",
      ...original,
      ...(item.as_context && { as_context: true }),
      ...(data.edited ? { edited: await upload(data.edited) } : {}),
      ...(attachmentSupportsUpload(item) ? choice : {}),
    });
  }
  const text =
    typeof content === "string"
      ? content
      : content.flatMap((p) => (p.type === "text" ? [p.text] : [])).join("\n");
  if (messageNeedsFile(text)) {
    const message = await upload(
      new File([text], "message.txt", { type: "text/plain" }),
    );
    attachments.push({ type: "attachment", ...message, as_message: true });
    content =
      typeof content === "string"
        ? ""
        : content.filter((p) => p.type !== "text");
  }
  return { content, attachments };
}
