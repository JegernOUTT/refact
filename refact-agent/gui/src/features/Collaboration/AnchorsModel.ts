import type {
  Element as HastElement,
  ElementContent as HastContent,
} from "hast";
import type { Anchor, Thread } from "./types";

/**
 * Revision-bound artifact anchors (shared contract v1 `Anchor`).
 *
 * `resource` names what is discussed: a part of an immutable chat message
 * (`message:<message_id>/<part>:<hash>`) or a chat artifact file
 * (`artifact:<chat_id>/<rel_path>`). `revision` is the content hash of the
 * message part or the file digest. `selection` is a stable, deterministic
 * `key=value;...` string: equal selections on equal revisions always encode
 * to the same string, so the store's (message, anchor) identity opens the
 * same discussion. The trailing `t` excerpt lets earlier-revision threads
 * show what was originally selected; `h`/`f` hashes drive remapping.
 */

export const ANCHOR_KINDS = [
  "code",
  "diff",
  "diagram",
  "table",
  "passage",
  "image",
  "app",
  "chart",
] as const;
export type AnchorKind = (typeof ANCHOR_KINDS)[number];

export const ANCHOR_LIMITS = {
  kind: 32,
  resource: 1200,
  revision: 128,
  selection: 600,
} as const;

export const EXCERPT_LIMIT = 160;
export const MAX_LINE_RANGE = 400;
export const MIN_REGION = 0.01;
const APP_SELECTOR_LIMIT = 300;
const APP_LABEL_LIMIT = 120;
const APP_SERIES_LIMIT = 64;
const APP_INDEX_LIMIT = 1_000_000;

export type AnchorTarget = {
  kind: AnchorKind;
  resource: string;
  revision: string;
};

// cyrb53 variant producing 64 bits as 16 hex chars. Deterministic and sync so
// inline renderers and the artifacts view derive identical anchors.
export function contentHash(text: string): string {
  let h1 = 0xdeadbeef;
  let h2 = 0x41c6ce57;
  for (let i = 0; i < text.length; i++) {
    const ch = text.charCodeAt(i);
    h1 = Math.imul(h1 ^ ch, 2654435761);
    h2 = Math.imul(h2 ^ ch, 1597334677);
  }
  h1 = Math.imul(h1 ^ (h1 >>> 16), 2246822507);
  h1 ^= Math.imul(h2 ^ (h2 >>> 13), 3266489909);
  h2 = Math.imul(h2 ^ (h2 >>> 16), 2246822507);
  h2 ^= Math.imul(h1 ^ (h1 >>> 13), 3266489909);
  return (
    (h2 >>> 0).toString(16).padStart(8, "0") +
    (h1 >>> 0).toString(16).padStart(8, "0")
  );
}

export function excerptOf(text: string, limit = EXCERPT_LIMIT): string {
  const flat = text.replace(/\s+/gu, " ").trim();
  const chars = Array.from(flat);
  if (chars.length <= limit) return flat;
  return `${chars
    .slice(0, Math.max(1, limit - 1))
    .join("")
    .trimEnd()}…`;
}

// ---------------------------------------------------------------------------
// Selection strings

type SelectionEntry = readonly [string, string];
const SELECTION_KEY = /^[a-z]{1,12}$/u;

function renderSelection(entries: readonly SelectionEntry[]): string {
  return entries
    .map(([key, value]) => `${key}=${encodeURIComponent(value)}`)
    .join(";");
}

/**
 * Encodes ordered fields. The excerpt `t` must be last; it is shortened
 * deterministically (then dropped) to keep the selection within limits.
 */
export function encodeSelection(entries: readonly SelectionEntry[]): string {
  const valid = entries.filter(([key]) => SELECTION_KEY.test(key));
  const full = renderSelection(valid);
  if (full.length <= ANCHOR_LIMITS.selection) return full;
  const rest = valid.filter(([key]) => key !== "t");
  const excerpt = valid.find(([key]) => key === "t");
  if (excerpt) {
    let chars = Array.from(excerpt[1]);
    while (chars.length > 8) {
      chars = chars.slice(0, Math.floor(chars.length * 0.75));
      const candidate = renderSelection([
        ...rest,
        ["t", `${chars.join("").trimEnd()}…`],
      ]);
      if (candidate.length <= ANCHOR_LIMITS.selection) return candidate;
    }
  }
  return renderSelection(rest).slice(0, ANCHOR_LIMITS.selection);
}

export function decodeSelection(selection: string): Map<string, string> {
  const fields = new Map<string, string>();
  for (const part of selection.split(";")) {
    const separator = part.indexOf("=");
    if (separator <= 0) continue;
    const key = part.slice(0, separator);
    if (!SELECTION_KEY.test(key) || fields.has(key)) continue;
    try {
      fields.set(key, decodeURIComponent(part.slice(separator + 1)));
    } catch {
      // A malformed value is ignored rather than trusted.
    }
  }
  return fields;
}

// ---------------------------------------------------------------------------
// Resources

export type MessagePartType =
  | "text"
  | "code"
  | "diff"
  | "mermaid"
  | "table"
  | "image"
  | "html";

export type ResourceRef =
  | { type: "message"; messageId: string; part: string; hash: string }
  | { type: "artifact"; chatId: string; relPath: string };

export function messagePartResource(
  messageId: string,
  part: MessagePartType,
  source: string,
): string {
  return `message:${messageId}/${part}:${contentHash(source)}`;
}

export function artifactResource(chatId: string, relPath: string): string {
  return `artifact:${chatId}/${relPath}`;
}

const MESSAGE_RESOURCE = /^message:(.+)\/([a-z]+):([0-9a-f]{16})$/u;
const ARTIFACT_RESOURCE = /^artifact:([A-Za-z0-9_-]{1,128})\/(.+)$/u;

export function parseResource(resource: string): ResourceRef | null {
  const message = MESSAGE_RESOURCE.exec(resource);
  if (message) {
    return {
      type: "message",
      messageId: message[1],
      part: message[2],
      hash: message[3],
    };
  }
  const artifact = ARTIFACT_RESOURCE.exec(resource);
  if (artifact) {
    return { type: "artifact", chatId: artifact[1], relPath: artifact[2] };
  }
  return null;
}

export function isValidAnchor(anchor: Anchor): boolean {
  return (
    anchor.kind.length > 0 &&
    anchor.kind.length <= ANCHOR_LIMITS.kind &&
    anchor.resource.length > 0 &&
    anchor.resource.length <= ANCHOR_LIMITS.resource &&
    anchor.revision.length > 0 &&
    anchor.revision.length <= ANCHOR_LIMITS.revision &&
    anchor.selection.length > 0 &&
    anchor.selection.length <= ANCHOR_LIMITS.selection
  );
}

export function sameAnchor(
  left: Anchor | null | undefined,
  right: Anchor | null | undefined,
): boolean {
  if (!left || !right) return false;
  return (
    left.kind === right.kind &&
    left.resource === right.resource &&
    left.revision === right.revision &&
    left.selection === right.selection
  );
}

export function findAnchoredThread(
  threads: readonly Thread[],
  messageId: string,
  anchor: Anchor,
): Thread | undefined {
  return threads.find(
    (thread) =>
      thread.message_id === messageId && sameAnchor(thread.anchor, anchor),
  );
}

export function threadsOnResource(
  threads: readonly Thread[],
  messageId: string,
  resource: string,
): Thread[] {
  return threads.filter(
    (thread) =>
      thread.message_id === messageId && thread.anchor?.resource === resource,
  );
}

// ---------------------------------------------------------------------------
// Builders

function checkedAnchor(anchor: Anchor): Anchor | null {
  return isValidAnchor(anchor) ? anchor : null;
}

export function lineAnchor(
  target: AnchorTarget,
  lines: readonly string[],
  start: number,
  end: number,
): Anchor | null {
  if (
    !Number.isSafeInteger(start) ||
    !Number.isSafeInteger(end) ||
    start < 1 ||
    end < start ||
    end > lines.length ||
    end - start + 1 > MAX_LINE_RANGE
  )
    return null;
  const picked = lines.slice(start - 1, end);
  const range =
    start === end ? String(start) : `${String(start)}-${String(end)}`;
  return checkedAnchor({
    ...target,
    selection: encodeSelection([
      ["lines", range],
      ["f", contentHash(picked[0])],
      ["h", contentHash(picked.join("\n"))],
      ["t", excerptOf(picked.join("\n"))],
    ]),
  });
}

function itemAnchor(
  key: "row" | "p",
  target: AnchorTarget,
  items: readonly string[],
  index: number,
  text: string,
): Anchor | null {
  if (!Number.isSafeInteger(index) || index < 1 || index > items.length)
    return null;
  return checkedAnchor({
    ...target,
    selection: encodeSelection([
      [key, String(index)],
      ["h", contentHash(items[index - 1])],
      ["t", excerptOf(text)],
    ]),
  });
}

export function rowKey(cells: readonly string[]): string {
  return cells.join("\u241F");
}

export function rowAnchor(
  target: AnchorTarget,
  rows: readonly (readonly string[])[],
  index: number,
): Anchor | null {
  const row = index >= 1 ? rows.at(index - 1) : undefined;
  if (!row) return null;
  return itemAnchor("row", target, rows.map(rowKey), index, row.join(" | "));
}

/** Reserved `row` value selecting a whole table, like {@link WHOLE_DIAGRAM}. */
export const WHOLE_TABLE = "*";

/**
 * The whole table: the resource and revision of its rows with the reserved
 * `row=*` selection, so it never shares a discussion with one of its rows or
 * with another table (whose content hash names a different resource).
 */
export function tableAnchor(target: AnchorTarget): Anchor | null {
  return checkedAnchor({
    ...target,
    kind: "table",
    selection: encodeSelection([["row", WHOLE_TABLE]]),
  });
}

export function passageAnchor(
  target: AnchorTarget,
  paragraphs: readonly string[],
  index: number,
): Anchor | null {
  const paragraph = index >= 1 ? paragraphs.at(index - 1) : undefined;
  if (paragraph === undefined) return null;
  return itemAnchor("p", target, paragraphs, index, paragraph);
}

export type DiagramNode = { id: string; label: string };

export const WHOLE_DIAGRAM = "*";

export function nodeAnchor(
  target: AnchorTarget,
  node: DiagramNode | null,
): Anchor | null {
  return checkedAnchor({
    ...target,
    selection: node
      ? encodeSelection([
          ["node", node.id],
          ["t", excerptOf(node.label || node.id)],
        ])
      : encodeSelection([["node", WHOLE_DIAGRAM]]),
  });
}

export type Region = { x: number; y: number; w: number; h: number };

function unit(value: number): number {
  return Math.min(1, Math.max(0, value));
}

function fixed(value: number): string {
  return unit(value).toFixed(4);
}

export function normalizeRegion(region: Region): Region | null {
  if (![region.x, region.y, region.w, region.h].every(Number.isFinite))
    return null;
  const x = unit(Math.min(region.x, region.x + region.w));
  const y = unit(Math.min(region.y, region.y + region.h));
  const right = unit(Math.max(region.x, region.x + region.w));
  const bottom = unit(Math.max(region.y, region.y + region.h));
  const normalized = {
    x: Number(fixed(x)),
    y: Number(fixed(y)),
    w: Number(fixed(right - x)),
    h: Number(fixed(bottom - y)),
  };
  return normalized.w < MIN_REGION || normalized.h < MIN_REGION
    ? null
    : normalized;
}

export function regionAnchor(
  target: AnchorTarget,
  region: Region,
): Anchor | null {
  const normalized = normalizeRegion(region);
  if (!normalized) return null;
  return checkedAnchor({
    ...target,
    selection: encodeSelection([
      [
        "rect",
        [normalized.x, normalized.y, normalized.w, normalized.h]
          .map(fixed)
          .join(","),
      ],
    ]),
  });
}

export function readRegion(anchor: Anchor): Region | null {
  const rect = decodeSelection(anchor.selection).get("rect");
  if (!rect) return null;
  const parts = rect.split(",").map(Number);
  if (parts.length !== 4) return null;
  const [x, y, w, h] = parts;
  return normalizeRegion({ x, y, w, h });
}

// ---------------------------------------------------------------------------
// App / chart selections reported by a sandboxed preview

export type AppPick = {
  kind: "app" | "chart";
  el: string;
  label: string;
  pt?: readonly [number, number];
  series?: string;
  index?: number;
};

export const APP_PICK_EVENT = "refact-anchor-pick";
export const APP_MODE_EVENT = "refact-anchor-mode";
export const APP_MARK_EVENT = "refact-anchor-mark";
const CHANNEL_PATTERN = /^[A-Za-z0-9_-]{8,80}$/u;
// eslint-disable-next-line no-control-regex
const CONTROL_CHARS = /[\u0000-\u001f\u007f\u2028\u2029]/u;

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function boundedText(value: unknown, limit: number): string | null {
  if (typeof value !== "string") return null;
  if (CONTROL_CHARS.test(value)) return null;
  const trimmed = value.trim();
  if (trimmed.length === 0 || trimmed.length > limit) return null;
  return trimmed;
}

function readPoint(value: unknown): [number, number] | null {
  if (!Array.isArray(value) || value.length !== 2) return null;
  const [x, y] = value as unknown[];
  if (
    typeof x !== "number" ||
    typeof y !== "number" ||
    !Number.isFinite(x) ||
    !Number.isFinite(y) ||
    x < 0 ||
    x > 1 ||
    y < 0 ||
    y > 1
  )
    return null;
  return [Number(x.toFixed(4)), Number(y.toFixed(4))];
}

/**
 * Validates an untrusted selection message posted by a sandboxed preview.
 * The result is only ever displayed as text and stored as an opaque
 * selection after the member confirms it in host UI.
 */
export function readAppPick(data: unknown, channel: string): AppPick | null {
  if (!isRecord(data) || data.type !== APP_PICK_EVENT) return null;
  if (data.channel !== channel || !CHANNEL_PATTERN.test(channel)) return null;
  const selection = data.selection;
  if (!isRecord(selection)) return null;
  const kind = selection.kind;
  if (kind !== "app" && kind !== "chart") return null;
  const el = boundedText(selection.el, APP_SELECTOR_LIMIT);
  if (!el) return null;
  const label =
    selection.label === undefined || selection.label === ""
      ? ""
      : boundedText(selection.label, APP_LABEL_LIMIT);
  if (label === null) return null;
  const pick: AppPick = { kind, el, label };
  if (selection.pt !== undefined) {
    const pt = readPoint(selection.pt);
    if (!pt) return null;
    pick.pt = pt;
  }
  if (selection.series !== undefined) {
    const series = boundedText(selection.series, APP_SERIES_LIMIT);
    if (series === null) return null;
    pick.series = series;
  }
  if (selection.index !== undefined) {
    const index = selection.index;
    if (
      typeof index !== "number" ||
      !Number.isSafeInteger(index) ||
      index < 0 ||
      index > APP_INDEX_LIMIT
    )
      return null;
    pick.index = index;
  }
  if ((pick.series === undefined) !== (pick.index === undefined)) return null;
  if (kind === "app" && (pick.pt ?? pick.series) !== undefined) return null;
  return pick;
}

export function appAnchor(
  target: Omit<AnchorTarget, "kind">,
  pick: AppPick,
): Anchor | null {
  const entries: SelectionEntry[] = [["el", pick.el]];
  if (pick.pt)
    entries.push(["pt", pick.pt.map((value) => value.toFixed(4)).join(",")]);
  if (pick.series !== undefined && pick.index !== undefined) {
    entries.push(["series", pick.series]);
    entries.push(["index", String(pick.index)]);
  }
  if (pick.label) entries.push(["t", excerptOf(pick.label)]);
  return checkedAnchor({
    ...target,
    kind: pick.kind,
    selection: encodeSelection(entries),
  });
}

/**
 * Script appended inside the sandboxed (`allow-scripts`, opaque origin)
 * preview document. It only reports what the member clicked while picking
 * is on; the host validates every message and never evaluates or renders
 * the reported selector as markup. Apps may call
 * `window.refactAnchor.select({kind:'chart', series, index, label})`.
 */
export function appPickerScript(channel: string): string {
  if (!CHANNEL_PATTERN.test(channel)) throw new Error("invalid channel");
  return `<script data-refact-anchor>
(function () {
  var CH = ${JSON.stringify(channel)};
  var picking = false;
  var hover = null;
  var style = document.createElement('style');
  style.textContent = '[data-refact-anchor-hover]{outline:2px solid #3b82f6!important;outline-offset:1px!important;cursor:crosshair!important}[data-refact-anchor-mark]{outline:2px dashed #d97706!important;outline-offset:2px!important}';
  (document.head || document.documentElement).appendChild(style);
  function clean(value, limit) {
    var text = String(value == null ? '' : value).replace(/[\\u0000-\\u001f\\u007f\\u2028\\u2029]+/g, ' ').replace(/\\s+/g, ' ').trim();
    return text.length > limit ? text.slice(0, limit) : text;
  }
  function selectorOf(el) {
    var path = [];
    var node = el;
    while (node && node.nodeType === 1 && node !== document.documentElement && path.length < 12) {
      var anchorId = node.getAttribute('data-anchor-id');
      if (anchorId && /^[A-Za-z0-9_.:-]{1,64}$/.test(anchorId)) { path.unshift('[data-anchor-id="' + anchorId + '"]'); break; }
      if (node.id && /^[A-Za-z][A-Za-z0-9_-]{0,63}$/.test(node.id) && document.querySelectorAll('#' + node.id).length === 1) { path.unshift('#' + node.id); break; }
      var tag = node.tagName.toLowerCase();
      var parent = node.parentElement;
      if (!parent) { path.unshift(tag); break; }
      var index = 1;
      var sibling = node;
      while ((sibling = sibling.previousElementSibling)) { if (sibling.tagName === node.tagName) index++; }
      path.unshift(tag + ':nth-of-type(' + index + ')');
      node = parent;
    }
    return clean(path.join('>'), ${String(APP_SELECTOR_LIMIT)});
  }
  function send(selection) {
    window.parent.postMessage({ type: ${JSON.stringify(
      APP_PICK_EVENT,
    )}, channel: CH, selection: selection }, '*');
  }
  function setHover(el) {
    if (hover) hover.removeAttribute('data-refact-anchor-hover');
    hover = el;
    if (hover) hover.setAttribute('data-refact-anchor-hover', '');
  }
  document.addEventListener('mouseover', function (event) {
    if (!picking || !(event.target instanceof Element)) return;
    setHover(event.target);
  }, true);
  document.addEventListener('click', function (event) {
    if (!picking || !(event.target instanceof Element)) return;
    event.preventDefault();
    event.stopPropagation();
    var el = event.target;
    var chart = el.closest('svg, canvas');
    var label = clean(el.getAttribute('aria-label') || el.getAttribute('title') || el.textContent, ${String(
      APP_LABEL_LIMIT,
    )});
    var selection = { kind: chart ? 'chart' : 'app', el: selectorOf(chart || el), label: label };
    if (chart) {
      var rect = chart.getBoundingClientRect();
      if (rect.width > 0 && rect.height > 0) {
        selection.pt = [Math.min(1, Math.max(0, (event.clientX - rect.left) / rect.width)), Math.min(1, Math.max(0, (event.clientY - rect.top) / rect.height))];
      }
      var point = el.closest('[data-series][data-index]');
      if (point) {
        var series = clean(point.getAttribute('data-series'), ${String(
          APP_SERIES_LIMIT,
        )});
        var index = Number(point.getAttribute('data-index'));
        if (series && Number.isSafeInteger(index) && index >= 0) { selection.series = series; selection.index = index; }
      }
    }
    send(selection);
  }, true);
  window.addEventListener('message', function (event) {
    var data = event.data;
    if (event.source !== window.parent || !data || data.channel !== CH) return;
    if (data.type === ${JSON.stringify(APP_MODE_EVENT)}) {
      picking = data.on === true;
      if (!picking) setHover(null);
    }
    if (data.type === ${JSON.stringify(APP_MARK_EVENT)}) {
      document.querySelectorAll('[data-refact-anchor-mark]').forEach(function (node) { node.removeAttribute('data-refact-anchor-mark'); });
      if (typeof data.el !== 'string') return;
      try {
        var target = document.querySelector(data.el);
        if (target) { target.setAttribute('data-refact-anchor-mark', ''); target.scrollIntoView({ block: 'nearest' }); }
      } catch (error) {}
    }
  });
  window.refactAnchor = {
    select: function (selection) {
      if (!picking || !selection) return;
      var pick = { kind: selection.kind === 'chart' ? 'chart' : 'app', el: clean(selection.el || 'app', ${String(
        APP_SELECTOR_LIMIT,
      )}), label: clean(selection.label, ${String(APP_LABEL_LIMIT)}) };
      if (pick.kind === 'chart' && typeof selection.series === 'string' && Number.isSafeInteger(selection.index)) { pick.series = clean(selection.series, ${String(
        APP_SERIES_LIMIT,
      )}); pick.index = selection.index; }
      send(pick);
    }
  };
})();
</script>`;
}

// ---------------------------------------------------------------------------
// Descriptions

const KIND_LABELS: Partial<Record<string, string>> = {
  code: "Code",
  diff: "Diff",
  diagram: "Diagram",
  table: "Table",
  passage: "Text",
  image: "Image",
  app: "App",
  chart: "Chart",
};

export type AnchorDescription = {
  kindLabel: string;
  label: string;
  excerpt: string | null;
};

function percent(value: number): string {
  return `${String(Math.round(value * 1000) / 10)}%`;
}

function parseRange(value: string | undefined): [number, number] | null {
  if (!value) return null;
  const match = /^(\d{1,7})(?:-(\d{1,7}))?$/u.exec(value);
  if (!match) return null;
  const start = Number(match[1]);
  // An optional capture group is undefined at runtime when absent.
  const end = match[2] ? Number(match[2]) : start;
  return start >= 1 && end >= start ? [start, end] : null;
}

function parseIndex(value: string | undefined): number | null {
  if (!value || !/^\d{1,7}$/u.test(value)) return null;
  const index = Number(value);
  return index >= 1 ? index : null;
}

export function anchorKindLabel(kind: string): string {
  return KIND_LABELS[kind] ?? "Artifact";
}

function describeApp(
  anchor: Anchor,
  fields: Map<string, string>,
  el: string,
): Omit<AnchorDescription, "kindLabel"> {
  const excerpt = fields.get("t") ?? null;
  const series = fields.get("series");
  const index = fields.get("index");
  if (anchor.kind === "chart" && series !== undefined && index !== undefined)
    return { label: `Point ${index} of ${series}`, excerpt };
  const pt = fields.get("pt")?.split(",").map(Number);
  if (anchor.kind === "chart" && pt?.length === 2 && pt.every(Number.isFinite))
    return {
      label: `Point ${percent(pt[0])}, ${percent(pt[1])}`,
      excerpt: excerpt ?? el,
    };
  return { label: "Element", excerpt: excerpt ?? el };
}

export function describeAnchor(anchor: Anchor): AnchorDescription {
  const fields = decodeSelection(anchor.selection);
  const kindLabel = anchorKindLabel(anchor.kind);
  const excerpt = fields.get("t") ?? null;
  const range = parseRange(fields.get("lines"));
  if (range) {
    const [start, end] = range;
    const label =
      start === end
        ? `Line ${String(start)}`
        : `Lines ${String(start)}–${String(end)}`;
    return { kindLabel, label, excerpt };
  }
  const node = fields.get("node");
  if (node !== undefined) {
    const label = node === WHOLE_DIAGRAM ? "Whole diagram" : `Node ${node}`;
    return { kindLabel, label, excerpt };
  }
  const rowField = fields.get("row");
  if (rowField === WHOLE_TABLE)
    return { kindLabel, label: "Whole table", excerpt };
  const row = parseIndex(rowField);
  if (row !== null) return { kindLabel, label: `Row ${String(row)}`, excerpt };
  const paragraph = parseIndex(fields.get("p"));
  if (paragraph !== null)
    return { kindLabel, label: `Paragraph ${String(paragraph)}`, excerpt };
  const region = readRegion(anchor);
  if (region) {
    const label = `Region ${percent(region.x)}, ${percent(
      region.y,
    )} · ${percent(region.w)} × ${percent(region.h)}`;
    return { kindLabel, label, excerpt };
  }
  const el = fields.get("el");
  if (el !== undefined)
    return { kindLabel, ...describeApp(anchor, fields, el) };
  return { kindLabel, label: "Selection", excerpt };
}

// ---------------------------------------------------------------------------
// Placement of an anchor on the current revision

export type AnchorContent =
  | { type: "lines"; lines: readonly string[] }
  | { type: "paragraphs"; paragraphs: readonly string[] }
  | { type: "rows"; rows: readonly (readonly string[])[] }
  | { type: "nodes"; nodes: readonly DiagramNode[] }
  | { type: "opaque" };

export type AnchorPlacement =
  | { status: "current"; anchor: Anchor }
  | { status: "moved"; anchor: Anchor }
  | { status: "unmapped"; reason: string };

function unmapped(reason: string): AnchorPlacement {
  return { status: "unmapped", reason };
}

const UNREADABLE = "The original selection cannot be read.";
const RESHAPED = "This content can no longer be shown the same way.";

function placeLines(
  anchor: Anchor,
  fields: Map<string, string>,
  revision: string,
  lines: readonly string[],
): AnchorPlacement {
  const range = parseRange(fields.get("lines"));
  const hash = fields.get("h");
  const first = fields.get("f");
  if (!range || !hash || !first) return unmapped(UNREADABLE);
  const [start, end] = range;
  const count = end - start + 1;
  if (anchor.revision === revision) {
    return end <= lines.length
      ? { status: "current", anchor }
      : unmapped("The selected lines are outside this content.");
  }
  const matches: number[] = [];
  for (let i = 0; i + count <= lines.length && matches.length < 2; i++) {
    if (contentHash(lines[i]) !== first) continue;
    if (contentHash(lines.slice(i, i + count).join("\n")) !== hash) continue;
    matches.push(i + 1);
  }
  if (matches.length === 0)
    return unmapped("The selected lines changed in this version.");
  if (matches.length > 1)
    return unmapped(
      "The selected lines appear more than once in this version.",
    );
  const target: AnchorTarget = {
    kind: anchor.kind === "diff" ? "diff" : "code",
    resource: anchor.resource,
    revision,
  };
  const moved = lineAnchor(target, lines, matches[0], matches[0] + count - 1);
  return moved
    ? { status: "moved", anchor: moved }
    : unmapped("The selected lines cannot be anchored in this version.");
}

function placeItem(
  anchor: Anchor,
  fields: Map<string, string>,
  revision: string,
  key: "row" | "p",
  keys: readonly string[],
  rebuild: (index: number) => Anchor | null,
): AnchorPlacement {
  const index = parseIndex(fields.get(key));
  const hash = fields.get("h");
  const noun = key === "row" ? "row" : "paragraph";
  if (index === null || !hash) return unmapped(UNREADABLE);
  if (anchor.revision === revision) {
    return index <= keys.length
      ? { status: "current", anchor }
      : unmapped(`The selected ${noun} is outside this content.`);
  }
  const matches = keys.flatMap((item, position) =>
    contentHash(item) === hash ? [position + 1] : [],
  );
  if (matches.length === 0)
    return unmapped(`The selected ${noun} changed in this version.`);
  if (matches.length > 1)
    return unmapped(
      `The selected ${noun} appears more than once in this version.`,
    );
  const moved = rebuild(matches[0]);
  return moved
    ? { status: "moved", anchor: moved }
    : unmapped(`The selected ${noun} cannot be anchored in this version.`);
}

/**
 * A whole table stays the same table on a new revision of its resource (an
 * artifact file); like a whole diagram it is offered there, never guessed.
 */
function placeWholeTable(anchor: Anchor, revision: string): AnchorPlacement {
  if (anchor.revision === revision) return { status: "current", anchor };
  const moved = tableAnchor({
    kind: "table",
    resource: anchor.resource,
    revision,
  });
  return moved
    ? { status: "moved", anchor: moved }
    : unmapped("The table cannot be anchored in this version.");
}

function placeNode(
  anchor: Anchor,
  fields: Map<string, string>,
  target: AnchorTarget,
  nodes: readonly DiagramNode[],
): AnchorPlacement {
  const node = fields.get("node");
  if (node === undefined) return unmapped(RESHAPED);
  const found =
    node === WHOLE_DIAGRAM
      ? null
      : nodes.find((candidate) => candidate.id === node);
  if (found === undefined)
    return unmapped(`Node ${node} is not in this version.`);
  if (anchor.revision === target.revision) return { status: "current", anchor };
  const moved = nodeAnchor({ ...target, kind: "diagram" }, found);
  return moved
    ? { status: "moved", anchor: moved }
    : unmapped("The node cannot be anchored in this version.");
}

/**
 * Places a stored anchor on the current revision of its resource. Identical
 * revisions are `current`. A changed revision is remapped only when the
 * selected content is found exactly once; anything else is `unmapped` so the
 * UI shows the original selection instead of a guess.
 */
export function placeAnchor(
  anchor: Anchor,
  revision: string,
  content: AnchorContent,
): AnchorPlacement {
  const fields = decodeSelection(anchor.selection);
  const target: AnchorTarget = {
    kind: "code",
    resource: anchor.resource,
    revision,
  };
  switch (content.type) {
    case "lines":
      if (!fields.has("lines")) return unmapped(RESHAPED);
      return placeLines(anchor, fields, revision, content.lines);
    case "paragraphs":
      if (!fields.has("p")) return unmapped(RESHAPED);
      return placeItem(anchor, fields, revision, "p", content.paragraphs, (i) =>
        passageAnchor({ ...target, kind: "passage" }, content.paragraphs, i),
      );
    case "rows":
      if (fields.get("row") === WHOLE_TABLE)
        return placeWholeTable(anchor, revision);
      if (!fields.has("row")) return unmapped(RESHAPED);
      return placeItem(
        anchor,
        fields,
        revision,
        "row",
        content.rows.map(rowKey),
        (i) => rowAnchor({ ...target, kind: "table" }, content.rows, i),
      );
    case "nodes":
      return placeNode(anchor, fields, target, content.nodes);
    case "opaque":
      return anchor.revision === revision
        ? { status: "current", anchor }
        : unmapped(
            "Regions and app selections cannot be mapped to a new version reliably.",
          );
  }
}

// ---------------------------------------------------------------------------
// Mermaid outline

export type DiagramOutline = { type: string; nodes: DiagramNode[] };

const FLOW_SKIP =
  /^(?:end|direction|classDef|class|style|linkStyle|click|accTitle|accDescr)\b/u;
const ID_PATTERN = /^[\p{L}\p{N}_]+/u;
const NODE_SHAPES: readonly (readonly [string, string])[] = [
  ["(((", ")))"],
  ["((", "))"],
  ["([", "])"],
  ["[[", "]]"],
  ["[(", ")]"],
  ["{{", "}}"],
  ["[/", "/]"],
  ["[/", "\\]"],
  ["[\\", "\\]"],
  ["[\\", "/]"],
  ["[", "]"],
  ["(", ")"],
  ["{", "}"],
  [">", "]"],
];
const LINK_TOKEN =
  /^(?:<?(?:-{2,}|={2,}|-\.+-)[>ox]?|<?-\.+->|~~~|&|:::[\w-]+)/u;
const TEXT_LINK_START = /^(?:--|==|-\.)\s+/u;
const TEXT_LINK_END = /(?:-{2,}>|={2,}>|\.->|-{3,}|={3,}|-\.-|--[ox]|==[ox])/u;

function cleanLabel(raw: string): string {
  let label = raw.trim();
  if (label.length >= 2 && label.startsWith('"') && label.endsWith('"'))
    label = label.slice(1, -1);
  if (label.length >= 2 && label.startsWith("`") && label.endsWith("`"))
    label = label.slice(1, -1);
  return label
    .replace(/<br\s*\/?>/giu, " ")
    .replace(/\s+/gu, " ")
    .trim();
}

function addNode(nodes: Map<string, string>, id: string, label?: string) {
  if (!id || id === "end") return;
  const known = nodes.get(id);
  if (known === undefined) {
    nodes.set(id, label ?? id);
  } else if (label && known === id) {
    nodes.set(id, label);
  }
}

function readShape(after: string): { label?: string; length: number } {
  if (after.startsWith("@{")) {
    const close = after.indexOf("}");
    const body = close > 0 ? after.slice(2, close) : "";
    const match = /label\s*:\s*"([^"]*)"/u.exec(body);
    return {
      label: match ? cleanLabel(match[1]) : undefined,
      length: close > 0 ? close + 1 : after.length,
    };
  }
  for (const [open, closeToken] of NODE_SHAPES) {
    if (!after.startsWith(open)) continue;
    const close = after.indexOf(closeToken, open.length);
    if (close < 0) continue;
    return {
      label: cleanLabel(after.slice(open.length, close)),
      length: close + closeToken.length,
    };
  }
  return { length: 0 };
}

function parseSubgraph(rest: string, nodes: Map<string, string>) {
  const withTitle = /^([\p{L}\p{N}_-]+)\s*\[(.*)\]\s*$/u.exec(rest);
  if (withTitle) {
    addNode(nodes, withTitle[1], cleanLabel(withTitle[2]));
    return;
  }
  const title = cleanLabel(rest);
  addNode(nodes, title, title);
}

function skipLink(text: string, pos: number): number {
  const rest = text.slice(pos);
  if (TEXT_LINK_START.test(rest)) {
    const end = TEXT_LINK_END.exec(rest.slice(2));
    if (end) return pos + 2 + end.index + end[0].length;
  }
  const link = LINK_TOKEN.exec(rest);
  if (!link) return pos;
  let next = pos + link[0].length;
  const label = /^\s*\|[^|]*\|/u.exec(text.slice(next));
  if (label) next += label[0].length;
  return next;
}

function parseFlowStatement(statement: string, nodes: Map<string, string>) {
  const text = statement.trim();
  if (!text || FLOW_SKIP.test(text)) return;
  const subgraph = /^subgraph\s+(.+)$/u.exec(text);
  if (subgraph) {
    parseSubgraph(subgraph[1].trim(), nodes);
    return;
  }
  let pos = 0;
  while (pos < text.length) {
    const space = /^\s+/u.exec(text.slice(pos));
    if (space) {
      pos += space[0].length;
      continue;
    }
    const afterLink = skipLink(text, pos);
    if (afterLink !== pos) {
      pos = afterLink;
      continue;
    }
    const id = ID_PATTERN.exec(text.slice(pos));
    if (!id) {
      pos += 1;
      continue;
    }
    pos += id[0].length;
    const shape = readShape(text.slice(pos));
    pos += shape.length;
    addNode(nodes, id[0], shape.label);
  }
}

const SEQUENCE_SKIP =
  /^(?:loop|alt|else|opt|par|and|critical|break|rect|end|note|activate|deactivate|autonumber|box|title|links?|properties|details)\b/iu;
const SEQUENCE_MESSAGE =
  /^([^\s:+\-<>][^:]*?)\s*(?:-{1,2}>>|-{1,2}>|-{1,2}x|-{1,2}\)|<<-{1,2}>>)\s*[+-]?\s*([^:]+?)\s*:/u;

function parseSequence(lines: readonly string[], nodes: Map<string, string>) {
  for (const line of lines) {
    const participant =
      /^(?:create\s+)?(?:participant|actor)\s+(.+?)(?:\s+as\s+(.+))?$/u.exec(
        line,
      );
    if (participant) {
      const alias = participant[2] ? participant[2].trim() : undefined;
      addNode(nodes, participant[1].trim(), alias);
      continue;
    }
    if (SEQUENCE_SKIP.test(line)) continue;
    const message = SEQUENCE_MESSAGE.exec(line);
    if (message) {
      addNode(nodes, message[1].trim());
      addNode(nodes, message[2].trim());
    }
  }
}

const CLASS_RELATION =
  /^([\p{L}\p{N}_]+)(?:~[^~]*~)?\s*(?:"[^"]*"\s*)?(?:<\|--|\*--|o--|-->|<--|--\*|--o|--\|>|--|\.\.>|\.\.\|>|<\.\.|\.\.)\s*(?:"[^"]*"\s*)?([\p{L}\p{N}_]+)/u;

function parseClass(lines: readonly string[], nodes: Map<string, string>) {
  for (const line of lines) {
    const declared =
      /^class\s+([\p{L}\p{N}_]+)(?:~[^~]*~)?(?:\s*\["([^"]*)"\])?/u.exec(line);
    if (declared) {
      addNode(nodes, declared[1], declared[2]);
      continue;
    }
    const related = CLASS_RELATION.exec(line);
    if (related) {
      addNode(nodes, related[1]);
      addNode(nodes, related[2]);
      continue;
    }
    const member = /^([\p{L}\p{N}_]+)\s*:/u.exec(line);
    if (member) addNode(nodes, member[1]);
  }
}

function parseState(lines: readonly string[], nodes: Map<string, string>) {
  for (const line of lines) {
    const aliased = /^state\s+"([^"]*)"\s+as\s+([\p{L}\p{N}_]+)/u.exec(line);
    if (aliased) {
      addNode(nodes, aliased[2], cleanLabel(aliased[1]));
      continue;
    }
    const declared = /^state\s+([\p{L}\p{N}_]+)/u.exec(line);
    if (declared) {
      addNode(nodes, declared[1]);
      continue;
    }
    const transition =
      /^(\[\*\]|[\p{L}\p{N}_]+)\s*-->\s*(\[\*\]|[\p{L}\p{N}_]+)/u.exec(line);
    if (transition) {
      for (const id of [transition[1], transition[2]])
        if (id !== "[*]") addNode(nodes, id);
      continue;
    }
    const described = /^([\p{L}\p{N}_]+)\s*:\s*(.+)$/u.exec(line);
    if (described) addNode(nodes, described[1], cleanLabel(described[2]));
  }
}

function parseEntities(lines: readonly string[], nodes: Map<string, string>) {
  for (const line of lines) {
    const relation =
      /^([\p{L}\p{N}_-]+)\s+[|o}{]{1,2}(?:--|\.\.)[|o}{]{1,2}\s+([\p{L}\p{N}_-]+)/u.exec(
        line,
      );
    if (relation) {
      addNode(nodes, relation[1]);
      addNode(nodes, relation[2]);
      continue;
    }
    const block = /^([\p{L}\p{N}_-]+)(?:\["([^"]*)"\])?\s*\{/u.exec(line);
    if (block) addNode(nodes, block[1], block[2]);
  }
}

function stripPreamble(code: string): string[] {
  let source = code.replace(/\r\n?/gu, "\n");
  const frontmatter = /^\s*---\n[\s\S]*?\n---\s*(?:\n|$)/u.exec(source);
  if (frontmatter) source = source.slice(frontmatter[0].length);
  return source
    .split("\n")
    .map((line) => line.trim())
    .filter((line) => line.length > 0 && !line.startsWith("%%"));
}

/** Extracts selectable node ids/labels from Mermaid source. */
export function parseMermaidOutline(code: string): DiagramOutline {
  const lines = stripPreamble(code);
  const header = lines.at(0) ?? "";
  const type = /^([A-Za-z][\w-]*)/u.exec(header)?.[1] ?? "unknown";
  const body = lines.slice(1);
  const nodes = new Map<string, string>();
  if (type === "flowchart" || type === "graph") {
    const inline = header.replace(/^(?:flowchart|graph)(?:\s+\w+)?/u, "");
    for (const line of [inline, ...body])
      for (const statement of line.split(";"))
        parseFlowStatement(statement, nodes);
  } else if (type === "sequenceDiagram") parseSequence(body, nodes);
  else if (type.startsWith("classDiagram")) parseClass(body, nodes);
  else if (type.startsWith("stateDiagram")) parseState(body, nodes);
  else if (type === "erDiagram") parseEntities(body, nodes);
  return {
    type,
    nodes: Array.from(nodes, ([id, label]) => ({ id, label })),
  };
}

function escapeRegExp(value: string): string {
  return value.replace(/[.*+?^${}()|[\]\\]/gu, "\\$&");
}

const NODE_CLASS = /(?:^|\s)(?:node|cluster|actor|entity)(?:\s|$)/u;

/** Maps one rendered Mermaid element to a parsed node id (no guessing). */
export function mermaidNodeIdOf(
  element: Element,
  nodes: readonly DiagramNode[],
): string | null {
  const className = element.getAttribute("class") ?? "";
  if (!NODE_CLASS.test(className)) return null;
  const name = element.getAttribute("name");
  if (name) {
    const named = nodes.find((node) => node.id === name);
    if (named) return named.id;
  }
  if (element.tagName.toLowerCase() !== "g") return null;
  const dataId = element.getAttribute("data-id");
  const exact = dataId ? nodes.find((node) => node.id === dataId) : undefined;
  if (exact) return exact.id;
  let best: string | null = null;
  for (const raw of [dataId, element.getAttribute("id")]) {
    if (!raw) continue;
    for (const node of nodes) {
      const pattern = new RegExp(
        `(?:^|[-_])${escapeRegExp(node.id)}-\\d+$`,
        "u",
      );
      if (pattern.test(raw) && (best === null || node.id.length > best.length))
        best = node.id;
    }
  }
  return best;
}

export function closestMermaidNode(
  target: Element,
  root: Element,
  nodes: readonly DiagramNode[],
): string | null {
  let current: Element | null = target;
  for (let depth = 0; current && current !== root && depth < 16; depth++) {
    const id = mermaidNodeIdOf(current, nodes);
    if (id !== null) return id;
    current = current.parentElement;
  }
  return null;
}

// ---------------------------------------------------------------------------
// Tables (hast, as rendered by react-markdown)

export type TableData = { header: string[]; rows: string[][] };

function classList(element: HastElement): string[] {
  const value = element.properties.className;
  if (Array.isArray(value)) return value.map(String);
  return typeof value === "string" ? value.split(/\s+/u) : [];
}

function findElement(
  node: HastContent,
  tagName: string,
): HastElement | undefined {
  if (node.type !== "element") return undefined;
  if (node.tagName === tagName) return node;
  for (const child of node.children) {
    const found = findElement(child, tagName);
    if (found) return found;
  }
  return undefined;
}

export function hastText(node: HastContent): string {
  if (node.type === "text") return node.value;
  if (node.type !== "element") return "";
  if (classList(node).includes("katex")) {
    const annotation = findElement(node, "annotation");
    return annotation ? annotation.children.map(hastText).join("") : "";
  }
  if (node.tagName === "br") return " ";
  if (node.tagName === "img") return "";
  return node.children.map(hastText).join("");
}

export function normalizeCell(text: string): string {
  return text.replace(/\s+/gu, " ").trim();
}

function hastRows(element: HastElement): HastElement[] {
  return element.children.flatMap((child) => {
    if (child.type !== "element") return [];
    if (child.tagName === "tr") return [child];
    if (["thead", "tbody", "tfoot"].includes(child.tagName))
      return hastRows(child);
    return [];
  });
}

function hastCells(row: HastElement): HastElement[] {
  return row.children.filter(
    (cell): cell is HastElement =>
      cell.type === "element" &&
      (cell.tagName === "td" || cell.tagName === "th"),
  );
}

function headerRowOf(table: HastElement): HastElement | undefined {
  const thead = table.children.find(
    (child): child is HastElement =>
      child.type === "element" && child.tagName === "thead",
  );
  return thead ? hastRows(thead).at(0) : undefined;
}

export function tableFromHast(table: HastElement): TableData {
  const headerRow = headerRowOf(table);
  const header = headerRow
    ? hastCells(headerRow).map((cell) => normalizeCell(hastText(cell)))
    : [];
  const rows = hastRows(table)
    .filter((row) => row !== headerRow)
    .map((row) => hastCells(row).map((cell) => normalizeCell(hastText(cell))));
  return { header, rows };
}

/** How many rows `tableFromHast` numbers as body rows, without reading text. */
export function tableBodyRowCount(table: HastElement): number {
  const headerRow = headerRowOf(table);
  return hastRows(table).filter((row) => row !== headerRow).length;
}

export function tableSignature(data: TableData): string {
  return [data.header, ...data.rows].map(rowKey).join("\u241E");
}

/**
 * Target of a Markdown table inside a chat message: the same resource and
 * revision the artifacts view derives for that table.
 */
export function messageTableTarget(
  messageId: string,
  data: TableData,
): AnchorTarget {
  const signature = tableSignature(data);
  return {
    kind: "table",
    resource: messagePartResource(messageId, "table", signature),
    revision: contentHash(signature),
  };
}
