import remarkGfm from "remark-gfm";
import remarkMath from "remark-math";
import remarkParse from "remark-parse";
import { unified } from "unified";
import type { Nodes } from "mdast";

import type {
  ChatMessage,
  DiffChunk,
  ToolCall,
} from "../../services/refact/types";
import {
  imageDataUrl,
  type ReadFileResponse,
} from "../../services/refact/files";
import { parseArtifactLink } from "../../utils/artifactLinks";
import { trimIndent } from "../../utils/trimIndent";
import {
  artifactExtension,
  artifactKind,
  svgDataUrl,
} from "../../components/Markdown/ArtifactLink/artifactKind";
import { normalizeLatexDelimiters } from "../../components/Markdown/renderUtils";
import {
  artifactResource,
  contentHash,
  messagePartResource,
  normalizeCell,
  parseMermaidOutline,
  tableSignature,
  type AnchorContent,
  type AnchorTarget,
  type DiagramOutline,
  type MessagePartType,
} from "./AnchorsModel";

/** Anchorable content of one committed message, as shown in the artifacts view. */
type PartBase = { key: string; title: string; target: AnchorTarget };

export type LinesPart = PartBase & {
  type: "lines";
  language: string;
  lines: string[];
};
export type PassagesPart = PartBase & {
  type: "passages";
  paragraphs: string[];
};
export type DiagramPart = PartBase & {
  type: "diagram";
  source: string;
  outline: DiagramOutline;
};
export type TablePart = PartBase & {
  type: "table";
  header: string[];
  rows: string[][];
};
export type ImagePart = PartBase & { type: "image"; src: string; alt: string };
export type AppPart = PartBase & { type: "app"; html: string };
export type AnchorPart =
  | LinesPart
  | PassagesPart
  | DiagramPart
  | TablePart
  | ImagePart
  | AppPart;

/** A chat artifact linked from the message; its content loads on demand. */
export type ArtifactPart = {
  type: "artifact";
  key: string;
  title: string;
  chatId: string;
  relPath: string;
  resource: string;
};

export type MessagePart = AnchorPart | ArtifactPart;

export const MAX_TABLE_ROWS = 2000;
const SAFE_IMAGE_URL =
  /^(?:https?:\/\/|data:image\/(?:png|jpe?g|gif|webp|svg\+xml)[;,])/iu;

const parser = unified()
  .use(remarkParse)
  .use(remarkMath)
  .use(remarkGfm)
  .freeze();

export function partContent(part: AnchorPart): AnchorContent {
  switch (part.type) {
    case "lines":
      return { type: "lines", lines: part.lines };
    case "passages":
      return { type: "paragraphs", paragraphs: part.paragraphs };
    case "table":
      return { type: "rows", rows: part.rows };
    case "diagram":
      return { type: "nodes", nodes: part.outline.nodes };
    case "image":
    case "app":
      return { type: "opaque" };
  }
}

function messageTarget(
  kind: AnchorTarget["kind"],
  messageId: string,
  part: MessagePartType,
  source: string,
): AnchorTarget {
  return {
    kind,
    resource: messagePartResource(messageId, part, source),
    revision: contentHash(source),
  };
}

function mdText(node: Nodes): string {
  switch (node.type) {
    case "text":
    case "inlineCode":
      return node.value;
    case "html":
    case "image":
    case "imageReference":
    case "footnoteReference":
      return "";
    case "break":
      return " ";
    default:
      break;
  }
  if ((node.type as string) === "inlineMath" && "value" in node)
    return String(node.value);
  if ("children" in node)
    return (node.children as Nodes[]).map((child) => mdText(child)).join("");
  return "";
}

function walk(node: Nodes, visit: (node: Nodes) => void) {
  visit(node);
  if ("children" in node)
    for (const child of node.children as Nodes[]) walk(child, visit);
}

type Collector = {
  messageId: string;
  chatId: string;
  counters: Map<string, number>;
  paragraphs: string[];
  parts: MessagePart[];
  artifacts: Set<string>;
};

function nextNumber(collector: Collector, key: string): number {
  const next = (collector.counters.get(key) ?? 0) + 1;
  collector.counters.set(key, next);
  return next;
}

function splitLines(source: string): string[] {
  return source.replace(/\r\n?/gu, "\n").split("\n");
}

function addImage(collector: Collector, src: string, alt: string) {
  if (!SAFE_IMAGE_URL.test(src)) return;
  const number = nextNumber(collector, "image");
  collector.parts.push({
    type: "image",
    key: `image-${String(number)}`,
    title: `Image ${String(number)}`,
    target: messageTarget("image", collector.messageId, "image", src),
    src,
    alt,
  });
}

function addArtifact(collector: Collector, url: string) {
  const link = parseArtifactLink(url);
  if (!link || link.chatId !== collector.chatId) return;
  if (collector.artifacts.has(link.relPath)) return;
  collector.artifacts.add(link.relPath);
  collector.parts.push({
    type: "artifact",
    key: `artifact-${link.relPath}`,
    title: `Artifact ${link.relPath}`,
    chatId: link.chatId,
    relPath: link.relPath,
    resource: artifactResource(link.chatId, link.relPath),
  });
}

function addCode(collector: Collector, lang: string, value: string) {
  const source = trimIndent(value) ?? value;
  const { messageId } = collector;
  if (lang === "mermaid") {
    const code = source.trim();
    const number = nextNumber(collector, "mermaid");
    collector.parts.push({
      type: "diagram",
      key: `mermaid-${String(number)}`,
      title: `Mermaid diagram ${String(number)}`,
      target: messageTarget("diagram", messageId, "mermaid", code),
      source: code,
      outline: parseMermaidOutline(code),
    });
    return;
  }
  if (lang === "html") {
    const number = nextNumber(collector, "html");
    collector.parts.push({
      type: "app",
      key: `html-${String(number)}`,
      title: `HTML app ${String(number)}`,
      target: messageTarget("app", messageId, "html", source),
      html: source,
    });
    return;
  }
  if (lang === "svg") {
    addImage(collector, svgDataUrl(source), "SVG drawing");
    return;
  }
  const diff = lang === "diff" || lang === "patch";
  const number = nextNumber(collector, diff ? "diff" : "code");
  collector.parts.push({
    type: "lines",
    key: `${diff ? "diff" : "code"}-${String(number)}`,
    title: diff
      ? `Diff ${String(number)}`
      : `Code block ${String(number)}${lang ? ` (${lang})` : ""}`,
    target: messageTarget(
      diff ? "diff" : "code",
      messageId,
      diff ? "diff" : "code",
      source,
    ),
    language: lang,
    lines: splitLines(source),
  });
}

function addTable(collector: Collector, node: Nodes) {
  if (node.type !== "table") return;
  const cells = node.children.map((row) =>
    row.children.map((cell) => normalizeCell(mdText(cell))),
  );
  const [header = [], ...rows] = cells;
  const data = { header, rows: rows.slice(0, MAX_TABLE_ROWS) };
  const number = nextNumber(collector, "table");
  collector.parts.push({
    type: "table",
    key: `table-${String(number)}`,
    title: `Table ${String(number)}`,
    target: messageTarget(
      "table",
      collector.messageId,
      "table",
      tableSignature({ header, rows }),
    ),
    ...data,
  });
}

function collectMarkdown(collector: Collector, markdown: string) {
  const tree = parser.parse(normalizeLatexDelimiters(markdown));
  walk(tree, (node) => {
    switch (node.type) {
      case "paragraph":
      case "heading": {
        const text = normalizeCell(mdText(node));
        if (text) collector.paragraphs.push(text);
        return;
      }
      case "code":
        addCode(collector, (node.lang ?? "").toLowerCase(), node.value);
        return;
      case "table":
        addTable(collector, node);
        return;
      case "image":
        if (parseArtifactLink(node.url)) addArtifact(collector, node.url);
        else addImage(collector, node.url, node.alt ?? "");
        return;
      case "link":
        addArtifact(collector, node.url);
        return;
      default:
        return;
    }
  });
}

function diffLines(chunks: readonly DiffChunk[]): string[] {
  const lines: string[] = [];
  for (const chunk of chunks) {
    lines.push(
      `@@ ${chunk.file_name}:${String(chunk.line1)}-${String(chunk.line2)} @@`,
    );
    const removed = chunk.lines_remove.replace(/\n$/u, "");
    const added = chunk.lines_add.replace(/\n$/u, "");
    if (removed) lines.push(...splitLines(removed).map((line) => `-${line}`));
    if (added) lines.push(...splitLines(added).map((line) => `+${line}`));
  }
  return lines;
}

function collectDiffs(
  collector: Collector,
  message: ChatMessage,
  messages: readonly ChatMessage[],
) {
  if (message.role !== "assistant") return;
  const calls: readonly ToolCall[] = message.tool_calls ?? [];
  const ids = new Set(calls.flatMap((call) => (call.id ? [call.id] : [])));
  if (ids.size === 0) return;
  const byFile = new Map<string, DiffChunk[]>();
  for (const candidate of messages) {
    if (candidate.role !== "diff" || !ids.has(candidate.tool_call_id)) continue;
    for (const chunk of candidate.content) {
      const list = byFile.get(chunk.file_name) ?? [];
      list.push(chunk);
      byFile.set(chunk.file_name, list);
    }
  }
  for (const [file, chunks] of byFile) {
    const lines = diffLines(chunks);
    const source = lines.join("\n");
    const number = nextNumber(collector, "diff");
    collector.parts.push({
      type: "lines",
      key: `edit-${String(number)}`,
      title: `Diff ${String(number)} · ${file}`,
      target: messageTarget("diff", collector.messageId, "diff", source),
      language: "diff",
      lines,
    });
  }
}

function collectUserItems(
  collector: Collector,
  items: Extract<ChatMessage, { role: "user" }>["content"],
) {
  if (typeof items === "string") {
    collectMarkdown(collector, items);
    return;
  }
  for (const item of items) {
    if ("type" in item) {
      if (item.type === "text") collectMarkdown(collector, item.text);
      else addImage(collector, item.image_url.url, "Attached image");
      continue;
    }
    if (item.m_type === "text") {
      collectMarkdown(collector, item.m_content);
      continue;
    }
    const src = imageDataUrl(item.m_type, item.m_content);
    if (src) addImage(collector, src, "Attached image");
  }
}

function collectContent(collector: Collector, message: ChatMessage) {
  if (message.role === "user") {
    collectUserItems(collector, message.content);
    return;
  }
  if (typeof message.content === "string")
    collectMarkdown(collector, message.content);
}

/**
 * Splits a committed message into anchorable parts: text passages, code and
 * diff blocks (plus the diffs its tool calls produced), Mermaid diagrams,
 * tables, images, HTML apps and same-chat artifact links.
 */
export function extractMessageParts(
  messages: readonly ChatMessage[],
  messageId: string,
  chatId: string,
): { message: ChatMessage | null; parts: MessagePart[] } {
  const message = messages.find(
    (candidate) => candidate.message_id === messageId,
  );
  if (!message || !messageId) return { message: null, parts: [] };
  const collector: Collector = {
    messageId,
    chatId,
    counters: new Map(),
    paragraphs: [],
    parts: [],
    artifacts: new Set(),
  };
  collectContent(collector, message);
  collectDiffs(collector, message, messages);
  const parts: MessagePart[] = [];
  if (collector.paragraphs.length > 0) {
    const source = collector.paragraphs.join("\n\n");
    parts.push({
      type: "passages",
      key: "text",
      title: "Text",
      target: messageTarget("passage", messageId, "text", source),
      paragraphs: collector.paragraphs,
    });
  }
  return { message, parts: [...parts, ...collector.parts] };
}

export function parseDelimited(
  content: string,
  delimiter: "," | "\t",
  maxRows = MAX_TABLE_ROWS + 1,
): string[][] {
  const rows: string[][] = [];
  let row: string[] = [];
  let cell = "";
  let quoted = false;
  const pushRow = () => {
    row.push(cell);
    cell = "";
    if (row.some((value) => value !== "")) rows.push(row.map(normalizeCell));
    row = [];
  };
  for (
    let index = 0;
    index < content.length && rows.length < maxRows;
    index++
  ) {
    const char = content[index];
    if (quoted) {
      if (char === '"' && content[index + 1] === '"') {
        cell += '"';
        index += 1;
      } else if (char === '"') quoted = false;
      else cell += char;
      continue;
    }
    if (char === '"' && cell === "") quoted = true;
    else if (char === delimiter) {
      row.push(cell);
      cell = "";
    } else if (char === "\n") pushRow();
    else if (char !== "\r") cell += char;
  }
  if (rows.length < maxRows && (cell !== "" || row.length > 0)) pushRow();
  return rows;
}

/** The fields of a read artifact (`useReadArtifactQuery`) that anchors use. */
export type ArtifactFile = Pick<
  ReadFileResponse,
  | "content"
  | "size"
  | "truncated"
  | "mtime_ms"
  | "binary"
  | "digest"
  | "image_mime"
  | "image_data"
>;

export function artifactRevision(file: ArtifactFile): string {
  return file.digest ?? `${String(file.mtime_ms)}:${String(file.size)}`;
}

function markdownParagraphs(markdown: string): string[] {
  const collector: Collector = {
    messageId: "",
    chatId: "",
    counters: new Map(),
    paragraphs: [],
    parts: [],
    artifacts: new Set(),
  };
  collectMarkdown(collector, markdown);
  return collector.paragraphs;
}

/** Turns a loaded chat artifact into an anchorable part at its real revision. */
export function partFromArtifact(
  part: ArtifactPart,
  file: ArtifactFile,
): AnchorPart | { error: string } {
  const kind = artifactKind(part.relPath);
  const extension = artifactExtension(part.relPath);
  const base = { key: part.key, title: part.title };
  const revision = artifactRevision(file);
  const target = (anchorKind: AnchorTarget["kind"]): AnchorTarget => ({
    kind: anchorKind,
    resource: part.resource,
    revision,
  });
  if (kind === "image") {
    const src = imageDataUrl(file.image_mime, file.image_data);
    return src
      ? {
          ...base,
          type: "image",
          target: target("image"),
          src,
          alt: part.relPath,
        }
      : { error: "This image cannot be previewed." };
  }
  if (file.binary) return { error: "Binary files cannot be anchored." };
  if (file.truncated)
    return { error: "This file is too large to anchor reliably." };
  switch (kind) {
    case "svg":
      return {
        ...base,
        type: "image",
        target: target("image"),
        src: svgDataUrl(file.content),
        alt: part.relPath,
      };
    case "html":
      return {
        ...base,
        type: "app",
        target: target("app"),
        html: file.content,
      };
    case "markdown":
      return {
        ...base,
        type: "passages",
        target: target("passage"),
        paragraphs: markdownParagraphs(file.content),
      };
    case "csv":
    case "tsv": {
      const [header = [], ...rows] = parseDelimited(
        file.content,
        kind === "csv" ? "," : "\t",
      );
      return { ...base, type: "table", target: target("table"), header, rows };
    }
    default:
      break;
  }
  const diff = extension === "diff" || extension === "patch";
  if (kind !== "text" && !diff)
    return { error: "This file type cannot be anchored." };
  return {
    ...base,
    type: "lines",
    target: target(diff ? "diff" : "code"),
    language: extension,
    lines: splitLines(file.content),
  };
}
