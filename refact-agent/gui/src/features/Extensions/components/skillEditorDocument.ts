import { isMap, isScalar, isSeq, parseDocument, stringify } from "yaml";
import type { SkillDetail } from "../../../services/refact/extensions";

const fields = {
  description: "description",
  user_invocable: "user-invocable",
  argument_hint: "argument-hint",
  allowed_tools: "allowed-tools",
  model: "model",
  context: "context",
  agent: "agent",
} as const;

function readDocument(raw: string) {
  const opening = /^(?:\uFEFF)?---\r?\n/.exec(raw);
  if (!opening) return null;
  const start = opening[0].length;
  const closing = /^---(?:\r?\n|$)/m.exec(raw.slice(start));
  if (!closing) return null;
  const header = raw.slice(start, start + closing.index);
  const footer = closing[0];
  const body = raw.slice(start + header.length + footer.length);
  const doc = parseDocument(header, { keepSourceTokens: true });
  if (
    doc.errors.length ||
    !isMap(doc.contents) ||
    doc.contents.flow === true ||
    doc.directives.docStart === true
  )
    return null;
  return { doc, header, footer, body, opening: opening[0] };
}

export function readSkillForm(
  raw: string,
  installed: SkillDetail,
): SkillDetail | null {
  const parsed = readDocument(raw);
  if (!parsed) return null;
  const text = (key: string) => {
    const node = parsed.doc.get(key);
    return typeof node === "string" ? node : null;
  };
  const tools = parsed.doc.get("allowed-tools", true);
  return {
    ...installed,
    description: text("description") ?? "",
    argument_hint: text("argument-hint") ?? "",
    user_invocable: parsed.doc.get("user-invocable") !== false,
    model: text("model"),
    context: text("context"),
    agent: text("agent"),
    allowed_tools: isSeq(tools)
      ? tools.items.flatMap((item) =>
          isScalar(item) && typeof item.value === "string" ? [item.value] : [],
        )
      : isScalar(tools) && typeof tools.value === "string"
        ? [tools.value]
        : [],
    body: parsed.body,
  };
}

// Patch the requested pair only. Do not dump the document, which rewrites unrelated
// compatibility fields and their comments, or trim/reformat the Markdown body.
export function editSkillForm(
  raw: string,
  patch: Partial<SkillDetail>,
): string {
  const parsed = readDocument(raw);
  if (!parsed) return raw;
  const { doc, opening, footer } = parsed;
  if (patch.body !== undefined)
    return `${opening}${parsed.header}${footer}${patch.body}`;
  let header = parsed.header;
  const newline = opening.endsWith("\r\n") ? "\r\n" : "\n";
  const field = (Object.keys(fields) as (keyof typeof fields)[]).find(
    (field) => field in patch,
  );
  if (!field || !isMap(doc.contents)) return raw;
  const key = fields[field];
  const pair = doc.contents.items.find(
    ({ key: node }) => isScalar(node) && node.value === key,
  );
  const from = isScalar(pair?.key) ? pair.key.range[0] : undefined;
  const range =
    isScalar(pair?.value) || isSeq(pair?.value) ? pair.value.range : undefined;
  const value = patch[field];
  if (
    pair &&
    (from === undefined ||
      !range ||
      !/^ *$/m.test(header.slice(header.lastIndexOf("\n", from - 1) + 1, from)))
  )
    return raw;
  const rendered =
    value == null
      ? ""
      : stringify({ [key]: value }, { lineWidth: 0 }).replace(/\n/g, newline);
  if (from === undefined || !range) {
    header += rendered;
  } else if (
    rendered &&
    !rendered.trimEnd().includes(newline) &&
    !header.slice(from, range[1]).includes(newline)
  ) {
    // Preserve a same-line trailing comment on a scalar field.
    header =
      header.slice(0, from) + rendered.trimEnd() + header.slice(range[1]);
  } else {
    const end =
      header[range[1] - 1] === "\n"
        ? range[1]
        : header.indexOf("\n", range[1]) + 1;
    header =
      header.slice(0, from) + rendered + header.slice(end || header.length);
  }
  return `${opening}${header}${footer}${parsed.body}`;
}
