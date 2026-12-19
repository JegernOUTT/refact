const FENCE = /^ {0,3}(`{3,}(?=[^`]*$)|~{3,})/;
const KEY_VALUE = /\b[a-z][a-z0-9_]*=\S/gi;
const UUID = /[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/i;
const LONG_HEX = /\b[0-9a-f]{16,}\b/i;
const MACHINE_HEAD = /^[a-z][a-z0-9]*(?:_[a-z0-9]+)+(?:\s|$)/;
const LEADING_HEADING = /^\s*#{1,6}\s+(.+?)\s*#*\s*(?:\r?\n|$)/;

const REPORT_DIAGRAM_KINDS = new Set([
  "pie",
  "xychart",
  "xychart-beta",
  "flowchart",
  "graph",
]);
const REPORT_DIAGRAM_MAX_CHARS = 5000;
export const REPORT_DIAGRAM_LIMIT = 4;
export const REPORT_DIAGRAM_PROPERTY = "dataReportDiagram";
const UNSAFE_DIAGRAM_TEXT =
  /%%\{|@\{|@import|url\s*\(|\/\/|\bdata:|\bjavascript:|\\|<(?!br\s*\/?>)[a-z!/?]|[&#]#?[a-z0-9]+;/i;
const UNSAFE_DIAGRAM_STATEMENT =
  /(?:^|;|\bend\b|\})\s*(?:click|href|call|links?|style|classDef|linkStyle|class)\b/im;
const REPORT_DIAGRAM_MAX_ITEMS = 200;
const REPORT_DIAGRAM_MAX_GROUPS = 20;
const DIAGRAM_ITEM = /\r\n?|[\n;,]|[-=.~]{2,}/g;

/**
 * A report diagram is drawn only when its source cannot reach the network or the page:
 * no config directives or front matter, styling, links, interaction, URLs, escapes, HTML
 * other than line breaks, or entities. Its size is bounded by characters, by items (lines,
 * statements, list entries and links) and by `&` node groups, which multiply links, since
 * layout work grows with all of them. Anything else stays code.
 */
export function isInertReportDiagram(source: string): boolean {
  if (source.length > REPORT_DIAGRAM_MAX_CHARS) return false;
  const kind = source.trimStart().split(/\s/, 1)[0].toLowerCase();
  const items = source.match(DIAGRAM_ITEM)?.length ?? 0;
  const groups = source.match(/&/g)?.length ?? 0;
  return (
    items <= REPORT_DIAGRAM_MAX_ITEMS &&
    groups <= REPORT_DIAGRAM_MAX_GROUPS &&
    REPORT_DIAGRAM_KINDS.has(kind) &&
    !UNSAFE_DIAGRAM_TEXT.test(source) &&
    !UNSAFE_DIAGRAM_STATEMENT.test(source)
  );
}

type MarkdownNode = {
  type: string;
  lang?: string | null;
  value?: string;
  data?: { hProperties?: Record<string, unknown> };
  children?: MarkdownNode[];
};

function mermaidBlocks(node: MarkdownNode, found: MarkdownNode[]) {
  if (node.type === "code" && node.lang?.toLowerCase() === "mermaid")
    found.push(node);
  for (const child of node.children ?? []) mermaidBlocks(child, found);
  return found;
}

/**
 * Remark plugin marking the Mermaid blocks a report may draw: each must be inert, and a
 * report with more than `REPORT_DIAGRAM_LIMIT` of them draws none, wherever they are nested.
 */
export function remarkReportDiagrams() {
  return (tree: MarkdownNode) => {
    const blocks = mermaidBlocks(tree, []);
    if (blocks.length > REPORT_DIAGRAM_LIMIT) return;
    for (const block of blocks) {
      if (!isInertReportDiagram(block.value ?? "")) continue;
      block.data = {
        ...block.data,
        hProperties: {
          ...block.data?.hProperties,
          [REPORT_DIAGRAM_PROPERTY]: "draw",
        },
      };
    }
  };
}

/** Whether `line` closes a fence opened with the marker run `fence`. */
export function closesFence(line: string, fence: string): boolean {
  const marker = FENCE.exec(line)?.[1];
  return (
    marker !== undefined &&
    marker.startsWith(fence[0]) &&
    marker.length >= fence.length &&
    line.trim() === marker
  );
}

export function openingFence(line: string): string | null {
  return FENCE.exec(line)?.[1] ?? null;
}

function isMachinePayloadLine(line: string): boolean {
  const text = line.trim();
  if (text === "" || /^[#>*\-+|]/.test(text) || /^\d+\./.test(text))
    return false;
  const pairs = text.match(KEY_VALUE)?.length ?? 0;
  const tokens = text.split(/\s+/);
  let plainRun = 0;
  let machine = 0;
  for (const token of tokens) {
    if (
      /^[a-z][a-z0-9_]*=\S+/i.test(token) ||
      MACHINE_HEAD.test(token) ||
      UUID.test(token) ||
      LONG_HEX.test(token)
    ) {
      machine += 1;
      plainRun = 0;
    } else if (++plainRun >= 3) return false;
  }
  return pairs >= 1 && machine / tokens.length >= 0.75;
}

export function fenceMachinePayloads(body: string): string {
  const lines = body.split(/\r?\n/);
  const output: string[] = [];
  let fence: string | null = null;
  let block: string[] = [];
  const flush = () => {
    if (block.length === 0) return;
    output.push("```text", ...block, "```");
    block = [];
  };
  for (const line of lines) {
    if (fence !== null) {
      if (closesFence(line, fence)) fence = null;
      output.push(line);
      continue;
    }
    const opener = openingFence(line);
    if (opener !== null) {
      flush();
      fence = opener;
      output.push(line);
      continue;
    }
    if (isMachinePayloadLine(line)) {
      block.push(line);
      continue;
    }
    flush();
    output.push(line);
  }
  flush();
  return output.join("\n");
}

function normalize(value: string): string {
  return value.trim().replace(/\s+/g, " ").toLowerCase();
}

export function stripLeadingTitleHeading(body: string, title: string): string {
  const match = LEADING_HEADING.exec(body);
  if (!match || normalize(match[1]) !== normalize(title)) return body;
  return body.slice(match[0].length).trim();
}
