/**
 * Pure helpers for typed references inserted into collaboration drafts.
 *
 * A reference is inert Markdown: it never starts work, sends mail or
 * mentions anyone. Links reuse the existing Refact internal link forms
 * (`refact://chat/<id>` and `refact://artifact/<owner>/<path>`), whose
 * navigation and artifact resolution are access-checked by the engine for
 * whoever clicks them. Labels are neutral (kind, author, status, alias or
 * file name); they never copy message, decision, goal or chat text, so a
 * reference cannot leak source content to readers without access.
 */
import {
  isRefactTargetId,
  parseRefactLink,
} from "../../contexts/internalLinkUtils";
import { parseArtifactLink } from "../../utils/artifactLinks";

export type ReferenceKind =
  | "member"
  | "agent"
  | "goal"
  | "message"
  | "chat"
  | "artifact"
  | "decision";

/**
 * `id` is the account id (member), agent id (agent), message id (message),
 * decision id (decision), chat id (chat, goal) or artifact relative path
 * (artifact). `chatId` is the chat that holds a message, decision or goal, or
 * the artifact owner; other kinds omit it.
 */
export type Reference = {
  kind: ReferenceKind;
  id: string;
  label: string;
  chatId?: string;
};

export const REFERENCE_KIND_LABELS: Record<ReferenceKind, string> = {
  member: "Member",
  agent: "Agent",
  goal: "Goal",
  message: "Message",
  chat: "Chat",
  artifact: "Artifact",
  decision: "Decision",
};

const MAX_LABEL = 80;
/** Identifiers carried in a link title; anything else is dropped. */
const TITLE_ID = /^[A-Za-z0-9_.:-]{1,200}$/u;
type TitleKind = "message" | "decision" | "goal" | "chat";
const TITLE_PATTERN =
  /^(message|decision|goal|chat) ([A-Za-z0-9_.:-]{1,200})$/u;

/** One line, no control characters, no `@` (never a mention), bounded. */
export function plainReferenceLabel(label: string): string {
  const flat = Array.from(label)
    .map((char) => {
      const code = char.charCodeAt(0);
      return code < 0x20 ||
        code === 0x7f ||
        char === "@" ||
        char === "\u2028" ||
        char === "\u2029"
        ? " "
        : char;
    })
    .join("")
    .replace(/\s+/gu, " ")
    .trim();
  const chars = Array.from(flat);
  return chars.length > MAX_LABEL
    ? `${chars
        .slice(0, MAX_LABEL - 1)
        .join("")
        .trimEnd()}…`
    : flat;
}

/**
 * Backslash-escape the inline Markdown syntax a label could trigger: links,
 * code, emphasis, HTML/autolinks, images, tables, strikethrough, math and
 * entities. A leading block marker is escaped too, so plain fallback text
 * cannot become a heading, list or quote.
 */
export function escapeMarkdownText(text: string): string {
  const inline = text.replace(/[\\`*_[\]<>!|~$&#]/gu, "\\$&");
  return inline
    .replace(/^([-+=>])/u, "\\$1")
    .replace(/^(\d+)([.)])/u, "$1\\$2");
}

function safeLabel(ref: Reference): string {
  return plainReferenceLabel(ref.label) || REFERENCE_KIND_LABELS[ref.kind];
}

/** `refact://chat/<id>` when `id` is a valid internal chat target. */
export function chatHref(chatId: string | null | undefined): string | null {
  if (!chatId || !isRefactTargetId(chatId)) return null;
  const href = `refact://chat/${chatId}`;
  const parsed = parseRefactLink(href);
  return parsed?.type === "chat" && parsed.id === chatId ? href : null;
}

/** `refact://artifact/<owner>/<path>` when it parses back to the same file. */
export function artifactHref(
  owner: string | null | undefined,
  relPath: string,
): string | null {
  if (!owner || !relPath) return null;
  const segments = relPath.split("/");
  if (segments.some((segment) => !segment)) return null;
  const href = `refact://artifact/${owner}/${segments
    .map((segment) => encodeURIComponent(segment))
    .join("/")}`;
  const parsed = parseArtifactLink(href);
  return parsed && parsed.chatId === owner && parsed.relPath === relPath
    ? href
    : null;
}

/** Where a reference link points, or `null` when it has no safe target. */
export function referenceHref(ref: Reference): string | null {
  switch (ref.kind) {
    case "chat":
      return chatHref(ref.id);
    case "goal":
      return chatHref(ref.chatId ?? ref.id);
    case "message":
    case "decision":
      return chatHref(ref.chatId);
    case "artifact":
      return artifactHref(ref.chatId, ref.id);
    default:
      return null;
  }
}

/**
 * Markdown inserted for a picked reference. Members and agents become the
 * same `@name` token a roster pick inserts (the owner records the typed
 * mention). Every other kind becomes an inert link with a neutral, escaped
 * label, or escaped plain text when no safe internal target exists.
 */
export function referenceMarkdown(ref: Reference): string {
  if (ref.kind === "member" || ref.kind === "agent") {
    const name = ref.label.replace(/\s+/gu, " ").trim();
    return name ? `@${name}` : "";
  }
  const label = escapeMarkdownText(safeLabel(ref));
  const href = referenceHref(ref);
  if (!href) return label;
  if (ref.kind === "artifact") return `[${label}](${href})`;
  const kind: TitleKind = ref.kind;
  const id = kind === "goal" ? ref.chatId ?? ref.id : ref.id;
  const title = TITLE_ID.test(id) ? ` "${kind} ${id}"` : "";
  return `[${label}](${href}${title})`;
}

/**
 * Insert `snippet` over the `start..end` selection of `text`, separated
 * from neighbouring words by single spaces. Returns the new text and caret.
 */
export function insertReference(
  text: string,
  start: number,
  end: number,
  snippet: string,
): { text: string; caret: number } {
  const from = Math.max(0, Math.min(start, text.length));
  const to = Math.max(from, Math.min(end, text.length));
  if (!snippet) return { text, caret: to };
  const before = text.slice(0, from);
  const after = text.slice(to);
  const lead = before && !/\s$/u.test(before) ? " " : "";
  const trail = /^\s/u.test(after) ? "" : " ";
  const inserted = `${lead}${snippet}${trail}`;
  return {
    text: `${before}${inserted}${after}`,
    caret: before.length + inserted.length,
  };
}

export type ReferenceTarget = {
  kind: "message" | "decision" | "goal" | "chat" | "artifact";
  /** Message, decision or chat id, or the artifact relative path. */
  id: string;
  /** Chat the target lives in (the artifact owner for artifacts). */
  chatId: string;
};

/**
 * Recognise a link produced by {@link referenceMarkdown}. Message and
 * decision links open their chat; a surface already showing that chat may
 * instead jump to the referenced row (for example with `openThread`).
 * Unknown or tampered links return `null` and keep ordinary link behaviour.
 */
export function parseReferenceLink(
  href: string | null | undefined,
  title?: string | null,
): ReferenceTarget | null {
  if (!href) return null;
  const artifact = parseArtifactLink(href);
  if (artifact)
    return { kind: "artifact", id: artifact.relPath, chatId: artifact.chatId };
  const link = parseRefactLink(href);
  if (link?.type !== "chat") return null;
  const match = title ? TITLE_PATTERN.exec(title) : null;
  if (!match) return { kind: "chat", id: link.id, chatId: link.id };
  const kind = match[1] as TitleKind;
  const id = match[2];
  if ((kind === "chat" || kind === "goal") && id !== link.id) return null;
  return { kind, id, chatId: link.id };
}

/** The reference behind a click inside rendered Markdown, if any. */
export function referenceFromEventTarget(
  target: EventTarget | null,
): ReferenceTarget | null {
  if (!(target instanceof Element)) return null;
  const anchor = target.closest("a[href]");
  if (!anchor) return null;
  return parseReferenceLink(
    anchor.getAttribute("href"),
    anchor.getAttribute("title"),
  );
}

// ---------------------------------------------------------------------------
// Candidate sources (pure, so they can be tested without a store).

type MessageLike = {
  role: string;
  message_id?: string | null;
  content?: unknown;
  deferred_output?: boolean;
  deferred_history_row?: boolean;
};

/** Visible text of a chat message, for the picker's private preview only. */
export function messagePreview(content: unknown, limit = 90): string {
  let text = "";
  if (typeof content === "string") text = content;
  else if (Array.isArray(content)) {
    text = content
      .map((part: unknown) => {
        if (typeof part !== "object" || part === null) return "";
        const record = part as Record<string, unknown>;
        if (typeof record.text === "string") return record.text;
        if (record.m_type === "text" && typeof record.m_content === "string")
          return record.m_content;
        return "";
      })
      .filter(Boolean)
      .join(" ");
  }
  const flat = text.replace(/\s+/gu, " ").trim();
  const chars = Array.from(flat);
  return chars.length > limit
    ? `${chars
        .slice(0, limit - 1)
        .join("")
        .trimEnd()}…`
    : flat;
}

export type CommittedMessage = {
  id: string;
  role: "user" | "assistant";
  /** 1-based position among committed user and assistant rows. */
  position: number;
  preview: string;
};

/**
 * Committed user and assistant rows with a server message id, in transcript
 * order. Deferred rows and the assistant row still streaming are excluded:
 * only persisted history can be referenced.
 */
export function committedMessages(
  messages: readonly MessageLike[],
  streaming: boolean,
): CommittedMessage[] {
  const rows = messages.filter(
    (
      message,
    ): message is MessageLike & {
      role: "user" | "assistant";
      message_id: string;
    } =>
      (message.role === "user" || message.role === "assistant") &&
      typeof message.message_id === "string" &&
      message.message_id.length > 0 &&
      !message.deferred_output &&
      !message.deferred_history_row,
  );
  const last = messages.at(-1);
  if (streaming && last?.role === "assistant" && rows.at(-1) === last)
    rows.pop();
  return rows.map((message, index) => ({
    id: message.message_id,
    role: message.role,
    position: index + 1,
    preview: messagePreview(message.content),
  }));
}

const ARTIFACT_LINK_IN_TEXT = /refact:\/\/artifact\/[^\s)\]"'<>`]+/gu;

/** Artifact links already shown in committed messages, de-duplicated. */
export function artifactLinksInMessages(
  messages: readonly MessageLike[],
  committed: ReadonlySet<string>,
): { owner: string; relPath: string }[] {
  const seen = new Set<string>();
  const out: { owner: string; relPath: string }[] = [];
  for (const message of messages) {
    if (!message.message_id || !committed.has(message.message_id)) continue;
    if (typeof message.content !== "string") continue;
    for (const match of message.content.matchAll(ARTIFACT_LINK_IN_TEXT)) {
      const link = parseArtifactLink(match[0].replace(/[.,;:!?]+$/u, ""));
      if (!link) continue;
      const key = `${link.chatId}\u0000${link.relPath}`;
      if (seen.has(key)) continue;
      seen.add(key);
      out.push({ owner: link.chatId, relPath: link.relPath });
    }
  }
  return out;
}
