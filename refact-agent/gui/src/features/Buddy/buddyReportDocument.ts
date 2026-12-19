import { closesFence, openingFence } from "./BuddyArtifactBodyText";
import { sameText } from "./buddyUtils";

const COVERAGE = "Coverage and limitations";
const SIGNAL = "Retained source signal";
const NO_SIGNAL = "No source signal retained.";
const LEGACY_ASSESSMENT = "Assessment / local proposal";
const LEGACY_NEXT = "Next decision";
const LEGACY_FOOTER =
  "Read this report in Buddy Desk. Missing or malformed evidence does not support a conclusion.";
const LEGACY_TRUNCATED = "...[truncated]";
const PLACEHOLDER_CONCLUSIONS = ["Assessment ready."];

const SECTION_HEADING = /^ {0,3}### +(.+?)(?: +#+)? *$/;
const TITLE_HEADING = /^ {0,3}## +\S/;
const SIGNAL_FENCE = /^(`{3,})text$/;

export type ReportProvenance = {
  coverage: string | null;
  signal: string | null;
  deliverable: string | null;
};

export type ReportDocument = {
  main: string;
  provenance: ReportProvenance | null;
};

type SectionHeading = { line: number; title: string };

export function isPlaceholderConclusion(conclusion: string): boolean {
  return PLACEHOLDER_CONCLUSIONS.some((value) => sameText(value, conclusion));
}

function sectionTitle(line: string): string | null {
  return SECTION_HEADING.exec(line)?.[1].trim() ?? null;
}

function headingsOutsideFences(lines: string[]): SectionHeading[] {
  const headings: SectionHeading[] = [];
  let fence: string | null = null;
  for (let index = 0; index < lines.length; index += 1) {
    const line = lines[index];
    if (fence !== null) {
      if (closesFence(line, fence)) fence = null;
      continue;
    }
    fence = openingFence(line);
    if (fence !== null) continue;
    const title = sectionTitle(line);
    if (title) headings.push({ line: index, title });
  }
  return headings;
}

function text(lines: string[]): string | null {
  const value = lines.join("\n").trim();
  return value === "" ? null : value;
}

function contentLines(lines: string[]): string[] {
  let start = 0;
  let end = lines.length;
  while (start < end && lines[start].trim() === "") start += 1;
  while (end > start && lines[end - 1].trim() === "") end -= 1;
  return lines.slice(start, end);
}

function nextContentLine(lines: string[], from: number): number {
  for (let index = from; index < lines.length; index += 1) {
    if (lines[index].trim() !== "") return index;
  }
  return -1;
}

function sectionLines(
  lines: string[],
  title: string,
  after: number,
  before: number,
): number[] {
  const found: number[] = [];
  for (let index = after + 1; index < before; index += 1) {
    if (sectionTitle(lines[index]) === title) found.push(index);
  }
  return found;
}

function lastSection(
  lines: string[],
  title: string,
  after: number,
  before: number,
): number {
  return sectionLines(lines, title, after, before).at(-1) ?? -1;
}

/**
 * Whether the fences in `lines[start, end)` pair up when read from outside a block. Read
 * from inside one, its closer opens a block instead, so the pairing ends open or meets an
 * info-string fence line where only a closer could stand.
 */
function fencesSettle(lines: string[], start: number, end: number): boolean {
  let fence: string | null = null;
  for (let index = start; index < end; index += 1) {
    const marker = openingFence(lines[index]);
    if (fence === null) fence = marker;
    else if (closesFence(lines[index], fence)) fence = null;
    else if (
      marker !== null &&
      marker.startsWith(fence[0]) &&
      marker.length >= fence.length
    )
      return false;
  }
  return fence === null;
}

/**
 * The assessment heading of a complete legacy body: the last one after which the report's
 * fences settle, so a heading the report quotes inside a code block is skipped. When no
 * candidate settles (an unclosed fence), the last one.
 */
function completeAssessment(
  lines: string[],
  signal: number,
  next: number,
): number {
  const candidates = sectionLines(lines, LEGACY_ASSESSMENT, signal, next);
  const settled = candidates.filter((index) =>
    fencesSettle(lines, index + 1, next),
  );
  return settled.at(-1) ?? candidates.at(-1) ?? -1;
}

/**
 * The assessment heading of a legacy body the store cut short, which has lost its tail:
 * the only one after the signal, with no next-decision heading before it, in a body with
 * one coverage heading, so a cut current report that opens with legacy headings stays
 * whole. Anything else may be quoted or forged.
 */
function cutAssessment(lines: string[], signal: number, end: number): number {
  const candidates = sectionLines(lines, LEGACY_ASSESSMENT, signal, end);
  const coverage = sectionLines(lines, COVERAGE, -1, lines.length);
  if (candidates.length !== 1 || coverage.length !== 1) return -1;
  const assessment = candidates[0];
  return lastSection(lines, LEGACY_NEXT, signal, assessment) < 0
    ? assessment
    : -1;
}

function legacyDocument(lines: string[]): ReportDocument | null {
  let end = lines.length - 1;
  while (end >= 0 && lines[end].trim() === "") end -= 1;
  const last = end < 0 ? "" : lines[end].trim();
  const truncated = last === LEGACY_TRUNCATED;
  if (!truncated && last !== LEGACY_FOOTER) return null;
  let coverage = nextContentLine(lines, 0);
  if (coverage >= 0 && TITLE_HEADING.test(lines[coverage]))
    coverage = nextContentLine(lines, coverage + 1);
  if (coverage < 0 || sectionTitle(lines[coverage]) !== COVERAGE) return null;
  const signal = lines.findIndex(
    (line, index) => index > coverage && sectionTitle(line) === SIGNAL,
  );
  if (signal < 0) return null;
  let assessment: number;
  let next: number;
  if (truncated) {
    assessment = cutAssessment(lines, signal, end);
    next = lastSection(lines, LEGACY_NEXT, assessment, end);
  } else {
    next = lastSection(lines, LEGACY_NEXT, signal, end);
    assessment = next < 0 ? -1 : completeAssessment(lines, signal, next);
  }
  if (assessment < 0) return null;
  const deliverable = next < 0 ? [] : lines.slice(next + 1, end);
  const fragment = deliverable.at(-1)?.trim() ?? "";
  if (truncated && fragment !== "" && LEGACY_FOOTER.startsWith(fragment))
    deliverable.pop();
  return {
    main:
      text([
        ...lines.slice(0, coverage),
        ...lines.slice(assessment + 1, next < 0 ? end + 1 : next),
      ]) ?? "",
    provenance: {
      coverage: text(lines.slice(coverage + 1, signal)),
      signal: text(lines.slice(signal + 1, assessment)),
      deliverable: next < 0 ? null : text(deliverable),
    },
  };
}

function fencedSignalText(lines: string[]): string | null {
  if (lines.length < 2) return null;
  const opener = SIGNAL_FENCE.exec(lines[0])?.[1];
  if (opener === undefined) return null;
  const close = lines.findIndex(
    (line, index) => index > 0 && closesFence(line, opener),
  );
  return close === lines.length - 1 ? lines.slice(1, -1).join("\n") : null;
}

function trailingProvenance(lines: string[]): ReportDocument | null {
  const headings = headingsOutsideFences(lines);
  const signal = headings.at(-1);
  const coverage = headings.at(-2);
  if (signal?.title !== SIGNAL || coverage?.title !== COVERAGE) return null;
  const retained = contentLines(lines.slice(signal.line + 1));
  const empty = retained.length === 1 && retained[0].trim() === NO_SIGNAL;
  const literal = empty ? null : fencedSignalText(retained);
  if (!empty && literal === null) return null;
  return {
    main: text(lines.slice(0, coverage.line)) ?? "",
    provenance: {
      coverage: text(lines.slice(coverage.line + 1, signal.line)),
      signal: literal,
      deliverable: null,
    },
  };
}

/**
 * Splits a saved workflow report into what Buddy concluded and how it got there.
 *
 * Current engines append the coverage notes and one fenced source signal after the
 * report. Earlier revisions put both first and ended with a fixed deliverable and footer,
 * or with the store's truncation marker when the body outgrew its cap. Only those exact
 * shapes are split, so every saved revision leads with its assessment and anything
 * ambiguous renders whole. The returned signal is literal text.
 */
export function parseReportDocument(body: string): ReportDocument {
  const lines = body.split(/\r?\n/);
  return (
    legacyDocument(lines) ??
    trailingProvenance(lines) ?? { main: body.trim(), provenance: null }
  );
}
