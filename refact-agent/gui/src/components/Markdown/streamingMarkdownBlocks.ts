import { useLayoutEffect, useMemo, useRef } from "react";
import remarkGfm from "remark-gfm";
import remarkMath from "remark-math";
import remarkParse from "remark-parse";
import { unified } from "unified";

const parser = unified()
  .use(remarkParse)
  .use(remarkMath)
  .use(remarkGfm)
  .freeze();
const MIN_BLOCK_CHARS = 768;
const BLANK_SEPARATOR = /\r?\n[ \t]*\r?\n/;

export type MarkdownBlocks = {
  source: string;
  completed: readonly string[];
  offset: number;
  checkedLength: number;
};

const EMPTY: MarkdownBlocks = {
  source: "",
  completed: [],
  offset: 0,
  checkedLength: 0,
};

export function advanceMarkdownBlocks(
  source: string,
  previous: MarkdownBlocks,
): MarkdownBlocks {
  // Definitions (including GFM footnotes) can change earlier blocks. A false
  // positive here only disables the optimization, e.g. for a code sample.
  if (source.includes("]:")) return { ...EMPTY, source };
  // Text that only grew, or lost blank space at its end, keeps its blocks.
  // After any other change it could continue the last of them, e.g. a list.
  if (
    !source.startsWith(previous.source) &&
    !(
      source.length >= previous.offset &&
      previous.source.startsWith(source) &&
      !previous.source.slice(source.length).trim()
    )
  )
    previous = EMPTY;
  const state = { ...previous, source };
  const tail = source.slice(state.offset);
  if (
    tail.length < MIN_BLOCK_CHARS ||
    source.length - state.checkedLength < MIN_BLOCK_CHARS
  )
    return state;

  state.checkedLength = source.length;
  if (!BLANK_SEPARATOR.test(tail)) return state;
  const { children } = parser.parse(tail);
  // Keep two top-level nodes as lookahead. An EOF-only node (a partial
  // paragraph, list continuation, fence, etc.) is not evidence of a boundary.
  for (let i = children.length - 2; i > 0; i--) {
    const start = children[i].position?.start.offset;
    const end = children[i - 1].position?.end.offset;
    if (start === undefined || end === undefined || end < MIN_BLOCK_CHARS)
      continue;
    const lineStart = tail.lastIndexOf("\n", start - 1) + 1;
    if (lineStart <= end || !BLANK_SEPARATOR.test(tail.slice(end, lineStart)))
      continue;
    return {
      ...state,
      completed: [...state.completed, tail.slice(0, lineStart)],
      offset: state.offset + lineStart,
    };
  }
  return state;
}

export function useStreamingMarkdownBlocks(source: string, streaming: boolean) {
  const committed = useRef(EMPTY);
  // A reply that streamed keeps its blocks when it ends, so nothing remounts
  // under a reader; one that arrived finished renders as one document.
  const blocks = useMemo(
    () =>
      streaming || committed.current.offset > 0
        ? advanceMarkdownBlocks(source, committed.current)
        : EMPTY,
    [source, streaming],
  );
  // Aborted React renders must not advance the cache used by later renders.
  useLayoutEffect(() => {
    committed.current = blocks;
  }, [blocks]);
  return blocks;
}
