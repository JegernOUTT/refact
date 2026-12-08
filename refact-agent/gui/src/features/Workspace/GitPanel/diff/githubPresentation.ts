import {
  getChunks,
  getOriginalDoc,
  mergeViewSiblings,
  uncollapseUnchanged,
  type Chunk,
} from "@codemirror/merge";
import {
  RangeSetBuilder,
  StateField,
  type EditorState,
  type Extension,
  type RangeSet,
  type Text,
} from "@codemirror/state";
import {
  BlockType,
  Decoration,
  type DecorationSet,
  EditorView,
  gutter,
  GutterMarker,
  gutterLineClass,
  gutterWidgetClass,
  type BlockInfo,
  type ViewUpdate,
} from "@codemirror/view";

export type DiffPresentation = "default" | "github";

type Side = "a" | "b";
type Kind = "add" | "del";

const COLLAPSED_WIDGET = "collapsed-unchanged-code";

const LINE_DECORATION: Record<Kind, Decoration> = {
  add: Decoration.line({ class: "rf-gh-line-add" }),
  del: Decoration.line({ class: "rf-gh-line-del" }),
};

class ClassMarker extends GutterMarker {
  constructor(readonly elementClass: string) {
    super();
  }
  eq(other: GutterMarker) {
    return (
      other instanceof ClassMarker && other.elementClass === this.elementClass
    );
  }
}

const GUTTER_CLASS: Record<Kind | "hunk", ClassMarker> = {
  add: new ClassMarker("rf-gh-gutter-add"),
  del: new ClassMarker("rf-gh-gutter-del"),
  hunk: new ClassMarker("rf-gh-gutter-hunk"),
};

/** A gutter cell holding one entry per line, so a deleted block lines up. */
class StackMarker extends GutterMarker {
  constructor(
    readonly className: string,
    readonly labels: readonly string[],
  ) {
    super();
  }
  eq(other: GutterMarker) {
    return (
      other instanceof StackMarker &&
      other.className === this.className &&
      other.labels.length === this.labels.length &&
      other.labels.every((label, index) => label === this.labels[index])
    );
  }
  toDOM() {
    const stack = document.createElement("div");
    stack.className = "rf-gh-stack";
    for (const label of this.labels) {
      const item = stack.appendChild(document.createElement("div"));
      item.className = this.className;
      item.textContent = label;
    }
    return stack;
  }
}

const SIGN: Record<Kind, StackMarker> = {
  add: new StackMarker("rf-gh-sign rf-gh-sign-add", [""]),
  del: new StackMarker("rf-gh-sign rf-gh-sign-del", [""]),
};

/**
 * The first and last 1-based lines of `doc` in [from, to), leaving out the
 * empty line CodeMirror keeps after a final newline (or for an empty file),
 * which Git does not count as a line.
 */
export function chunkLines(
  doc: Text,
  from: number,
  to: number,
): [number, number] | null {
  if (from >= to) return null;
  const first = doc.lineAt(Math.min(from, doc.length)).number;
  let last = doc.lineAt(Math.min(to - 1, doc.length)).number;
  if (last === doc.lines && doc.line(last).length === 0) last--;
  return last >= first ? [first, last] : null;
}

const isPhantomLine = (doc: Text, from: number) =>
  from === doc.length && doc.lineAt(from).length === 0;

const sideOf = (state: EditorState): Side =>
  getChunks(state)?.side === "a" ? "a" : "b";

const kindOf = (side: Side): Kind => (side === "a" ? "del" : "add");

const chunksOf = (state: EditorState): readonly Chunk[] =>
  getChunks(state)?.chunks ?? [];

/** The chunk whose range on `side` covers the line starting at `pos`. */
function chunkCovering(
  chunks: readonly Chunk[],
  pos: number,
  side: Side,
): Chunk | null {
  let lo = 0;
  let hi = chunks.length;
  while (lo < hi) {
    const mid = (lo + hi) >> 1;
    const chunk = chunks[mid];
    const from = side === "a" ? chunk.fromA : chunk.fromB;
    const to = side === "a" ? chunk.toA : chunk.toB;
    if (pos < from) hi = mid;
    else if (pos >= to) lo = mid + 1;
    else return chunk;
  }
  return null;
}

/** The unified-view chunk whose deleted lines are drawn above `pos`. */
function deletionAt(chunks: readonly Chunk[], pos: number): Chunk | null {
  let lo = 0;
  let hi = chunks.length;
  while (lo < hi) {
    const mid = (lo + hi) >> 1;
    const chunk = chunks[mid];
    if (chunk.fromB < pos) lo = mid + 1;
    else hi = mid;
  }
  for (let i = lo; i < chunks.length && chunks[i].fromB === pos; i++)
    if (chunks[i].fromA < chunks[i].toA) return chunks[i];
  return null;
}

function deletedLines(state: EditorState, chunk: Chunk): number[] {
  const lines = chunkLines(getOriginalDoc(state), chunk.fromA, chunk.toA);
  if (!lines) return [];
  return Array.from(
    { length: lines[1] - lines[0] + 1 },
    (_, i) => lines[0] + i,
  );
}

function isDeletionBlock(view: EditorView, block: BlockInfo): Chunk | null {
  if (block.type !== BlockType.WidgetBefore) return null;
  return deletionAt(chunksOf(view.state), block.from);
}

type Classes = {
  chunks: readonly Chunk[] | null;
  lines: DecorationSet;
  gutter: RangeSet<GutterMarker>;
};

function buildClasses(state: EditorState): Classes {
  const info = getChunks(state);
  const lines = new RangeSetBuilder<Decoration>();
  const marks = new RangeSetBuilder<GutterMarker>();
  if (info) {
    const side = sideOf(state);
    const kind = kindOf(side);
    const doc = state.doc;
    for (const chunk of info.chunks) {
      const range =
        side === "a"
          ? chunkLines(doc, chunk.fromA, chunk.toA)
          : chunkLines(doc, chunk.fromB, chunk.toB);
      if (!range) continue;
      for (let number = range[0]; number <= range[1]; number++) {
        const start = doc.line(number).from;
        lines.add(start, start, LINE_DECORATION[kind]);
        marks.add(start, start, GUTTER_CLASS[kind]);
      }
    }
  }
  return {
    chunks: info?.chunks ?? null,
    lines: lines.finish(),
    gutter: marks.finish(),
  };
}

const classesField = StateField.define<Classes>({
  create: buildClasses,
  update(value, transaction) {
    const chunks = getChunks(transaction.state)?.chunks ?? null;
    if (chunks === value.chunks && !transaction.docChanged) return value;
    return buildClasses(transaction.state);
  },
  provide: (field) => [
    EditorView.decorations.from(field, (value) => value.lines),
    gutterLineClass.from(field, (value) => value.gutter),
  ],
});

const chunksChanged = (update: ViewUpdate) =>
  getChunks(update.state)?.chunks !== getChunks(update.startState)?.chunks;

/**
 * GitHub-style line tints for one side: removed lines are red on the old
 * side, added lines green on the new side; gutter cells beside deleted
 * blocks and collapsed context are tinted to match.
 */
export function githubDiffClasses(unified: boolean): Extension {
  return [
    classesField,
    gutterWidgetClass.of((view, _widget, block) => {
      if (block.type === BlockType.WidgetRange) return GUTTER_CLASS.hunk;
      return unified && isDeletionBlock(view, block) ? GUTTER_CLASS.del : null;
    }),
  ];
}

/** The `+` / `-` column next to the code. */
export function githubDiffSigns(unified: boolean): Extension {
  return gutter({
    class: "rf-gh-signs",
    renderEmptyElements: true,
    lineMarker(view, line) {
      const side = sideOf(view.state);
      if (isPhantomLine(view.state.doc, line.from)) return null;
      return chunkCovering(chunksOf(view.state), line.from, side)
        ? SIGN[kindOf(side)]
        : null;
    },
    widgetMarker(view, _widget, block) {
      const chunk = unified ? isDeletionBlock(view, block) : null;
      if (!chunk) return null;
      return new StackMarker(
        "rf-gh-sign rf-gh-sign-del",
        deletedLines(view.state, chunk).map(() => ""),
      );
    },
    lineMarkerChange: chunksChanged,
    initialSpacer: () => SIGN.add,
  });
}

/** Old-side line numbers for the unified view, beside the new ones. */
export const githubOldLineNumbers: Extension = gutter({
  class: "rf-gh-old-numbers",
  renderEmptyElements: true,
  lineMarker(view, line) {
    const chunks = chunksOf(view.state);
    if (chunkCovering(chunks, line.from, "b")) return null;
    const original = getOriginalDoc(view.state);
    if (isPhantomLine(view.state.doc, line.from))
      return original.line(original.lines).length === 0
        ? new StackMarker("rf-gh-number", [String(original.lines)])
        : null;
    let lo = 0;
    let hi = chunks.length;
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      if (chunks[mid].toB <= line.from) lo = mid + 1;
      else hi = mid;
    }
    const before = lo > 0 ? chunks[lo - 1] : null;
    const position = before ? before.toA + (line.from - before.toB) : line.from;
    return new StackMarker("rf-gh-number", [
      String(original.lineAt(Math.min(position, original.length)).number),
    ]);
  },
  widgetMarker(view, _widget, block) {
    const chunk = isDeletionBlock(view, block);
    if (!chunk) return null;
    return new StackMarker(
      "rf-gh-number",
      deletedLines(view.state, chunk).map(String),
    );
  },
  lineMarkerChange: chunksChanged,
  initialSpacer: (view) =>
    new StackMarker("rf-gh-number", [String(getOriginalDoc(view.state).lines)]),
});

type Range = { from: number; to: number };

/** Unchanged regions that @codemirror/merge currently shows collapsed. */
export function collapsedRanges(view: EditorView): Range[] {
  const ranges: Range[] = [];
  for (const source of view.state.facet(EditorView.decorations)) {
    if (typeof source === "function") continue;
    source.between(0, view.state.doc.length, (from, to, value) => {
      const spec = value.spec as { widget?: { type?: unknown } };
      if (spec.widget?.type === COLLAPSED_WIDGET) ranges.push({ from, to });
    });
  }
  return ranges;
}

function mapPosition(pos: number, chunks: readonly Chunk[], fromA: boolean) {
  let ours = 0;
  let theirs = 0;
  for (const chunk of chunks) {
    if ((fromA ? chunk.fromA : chunk.fromB) >= pos) break;
    ours = fromA ? chunk.toA : chunk.toB;
    theirs = fromA ? chunk.toB : chunk.toA;
  }
  return theirs + (pos - ours);
}

function uncollapse(view: EditorView, starts: number[]) {
  if (!starts.length) return;
  view.dispatch({
    effects: [...new Set(starts)].map((from) => uncollapseUnchanged.of(from)),
  });
}

/** An inclusive range of 1-based lines. */
export type LineSpan = { from: number; to: number };

/** Where a position of the original document appears in the unified view. */
function originalToCurrent(pos: number, chunks: readonly Chunk[]) {
  let mapped = pos;
  for (const chunk of chunks) {
    if (chunk.fromA > pos) break;
    mapped = pos < chunk.toA ? chunk.fromB : chunk.toB + (pos - chunk.toA);
  }
  return mapped;
}

/**
 * Expands collapsed context that overlaps any of the given line spans,
 * mirroring the expansion into the other editor of a side-by-side view.
 * With `original`, the spans count lines of the original document of a
 * unified view.
 */
export function expandLines(
  view: EditorView,
  spans: Iterable<LineSpan>,
  original = false,
) {
  const ranges = collapsedRanges(view);
  if (!ranges.length) return;
  const doc = original ? getOriginalDoc(view.state) : view.state.doc;
  const chunks = chunksOf(view.state);
  const length = view.state.doc.length;
  const starts: number[] = [];
  for (const span of spans) {
    const first = Math.max(1, Math.min(span.from, span.to));
    const last = Math.min(doc.lines, Math.max(span.from, span.to));
    if (!Number.isInteger(first) || !Number.isInteger(last) || first > last)
      continue;
    let from = doc.line(first).from;
    let to = doc.line(last).to;
    if (original) {
      from = Math.min(length, originalToCurrent(from, chunks));
      to = Math.min(length, originalToCurrent(to, chunks));
    }
    for (const range of ranges)
      if (range.from <= to && from <= range.to) starts.push(range.from);
  }
  if (!starts.length) return;
  const siblings = mergeViewSiblings(view);
  uncollapse(view, starts);
  if (!siblings) return;
  const fromA = siblings.a === view;
  const other = fromA ? siblings.b : siblings.a;
  const otherRanges = collapsedRanges(other);
  uncollapse(
    other,
    starts
      .map((from) => mapPosition(from, chunks, fromA))
      .flatMap((pos) =>
        otherRanges
          .filter((range) => range.from <= pos && pos <= range.to)
          .map((range) => range.from),
      ),
  );
}

export function expandAll(views: readonly (EditorView | null)[]) {
  for (const view of views)
    if (view)
      uncollapse(
        view,
        collapsedRanges(view).map((range) => range.from),
      );
}
