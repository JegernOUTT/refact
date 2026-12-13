// Read only the first worksheet and its strings; never expand an entire untrusted workbook.
// ZIP64, encryption and oversized XML parts are deliberately download-only.
const XML_LIMIT = 1024 * 1024;
const MAX_ROWS = 30;
const MAX_COLS = 12;

type Part = { offset: number; size: number; method: number };
function workbookParts(buffer: ArrayBuffer) {
  const data = new DataView(buffer);
  const u16 = (offset: number) => data.getUint16(offset, true);
  const u32 = (offset: number) => data.getUint32(offset, true);
  const invalid = () =>
    new Error("Unsupported workbook layout. Download the original to open it.");
  let end = buffer.byteLength - 22;
  for (; end >= Math.max(0, buffer.byteLength - 65557); end--) {
    if (
      u32(end) === 0x06054b50 &&
      end + 22 + u16(end + 20) === buffer.byteLength
    )
      break;
  }
  if (
    end < 0 ||
    u32(end) !== 0x06054b50 ||
    u16(end + 4) ||
    u16(end + 6) ||
    u16(end + 10) > 512
  )
    throw invalid();
  let offset = u32(end + 16);
  const parts = new Map<string, Part>();
  const decoder = new TextDecoder();
  for (let i = 0; i < u16(end + 10); i++) {
    if (offset + 46 > end || u32(offset) !== 0x02014b50) throw invalid();
    const nameSize = u16(offset + 28);
    const name = decoder.decode(
      buffer.slice(offset + 46, offset + 46 + nameSize),
    );
    if (/^xl\/(worksheets\/sheet[0-9]+|sharedStrings)\.xml$/u.test(name)) {
      const start = u32(offset + 42);
      if (u32(start) !== 0x04034b50 || u16(offset + 8) & 1) throw invalid();
      const body = start + 30 + u16(start + 26) + u16(start + 28);
      const size = u32(offset + 20);
      if (body + size > end) throw invalid();
      parts.set(name, { offset: body, size, method: u16(offset + 10) });
    }
    offset += 46 + nameSize + u16(offset + 30) + u16(offset + 32);
  }
  return parts;
}

async function readXml(buffer: ArrayBuffer, part: Part) {
  if (part.method !== 0 && part.method !== 8)
    throw new Error("Unsupported workbook compression.");
  const blob = new Blob([buffer.slice(part.offset, part.offset + part.size)]);
  const source = blob.stream();
  const reader = (
    part.method === 0
      ? source
      : source.pipeThrough(new DecompressionStream("deflate-raw"))
  ).getReader();
  const decoder = new TextDecoder();
  let length = 0,
    xml = "";
  try {
    for (;;) {
      const { value, done } = await reader.read();
      if (done) break;
      length += value.byteLength;
      if (length > XML_LIMIT)
        throw new Error(
          "Worksheet is too large to preview. Download the original to open it.",
        );
      xml += decoder.decode(value, { stream: true });
    }
    xml += decoder.decode();
  } finally {
    void reader.cancel().catch(() => undefined);
  }
  if (/<!DOCTYPE/iu.test(xml)) throw new Error("Unsupported workbook XML.");
  const doc = new DOMParser().parseFromString(xml, "application/xml");
  if (doc.getElementsByTagName("parsererror").length)
    throw new Error("Invalid workbook XML.");
  return doc;
}

export async function workbookExcerpt(blob: Blob) {
  const buffer = await blob.arrayBuffer();
  const parts = workbookParts(buffer);
  const sheet =
    parts.get("xl/worksheets/sheet1.xml") ??
    [...parts].find(([name]) => name.startsWith("xl/worksheets/"))?.[1];
  if (!sheet) throw new Error("No worksheet found.");
  const doc = await readXml(buffer, sheet);
  const strings = parts.get("xl/sharedStrings.xml");
  const shared = strings
    ? (await readXml(buffer, strings)).getElementsByTagName("si")
    : null;
  const rows = [...doc.getElementsByTagName("row")].slice(0, MAX_ROWS);
  return rows.map((row) => {
    const values: string[] = [];
    for (const cell of row.getElementsByTagName("c")) {
      const column = cell
        .getAttribute("r")
        ?.match(/^([A-L])[1-9][0-9]*$/u)?.[1];
      if (!column) continue;
      const index = column.charCodeAt(0) - 65;
      const raw = cell.getElementsByTagName("v").item(0)?.textContent ?? "";
      const value =
        cell.getAttribute("t") === "s"
          ? shared?.item(Number(raw))?.textContent
          : cell.getAttribute("t") === "inlineStr"
            ? cell.getElementsByTagName("is").item(0)?.textContent
            : raw;
      while (values.length < index && values.length < MAX_COLS) values.push("");
      values[index] = (value ?? "").slice(0, 256);
    }
    return values;
  });
}
