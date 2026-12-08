import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { getChunks, getOriginalDoc } from "@codemirror/merge";
import { Button } from "../../../components/ui";
import { EditorView, ViewPlugin, type ViewUpdate } from "@codemirror/view";

import { DiffEditorsHost } from "../../Workspace/GitPanel/diff/DiffEditorsHost";
import {
  chunkLines,
  type LineSpan,
} from "../../Workspace/GitPanel/diff/githubPresentation";
import {
  type DiffEditorsController,
  type DiffMode,
} from "../../Workspace/GitPanel/diff/diffEditors";
import type { PaneId } from "../model";
import {
  applyHighlights,
  revealLine,
  reviewSideExtension,
  type LineHighlight,
  type LineRange,
} from "./reviewHighlights";
import styles from "../Review.module.css";
import {
  applyInlineHosts,
  inlineDiscussionExtension,
  type InlineHost,
} from "./inlineDiscussions";

export type RevealRequest = {
  pane: PaneId;
  line: number;
  token: number;
  path?: string;
  scope?: string;
};

export type DiffPosition = {
  a?: ReturnType<EditorView["scrollSnapshot"]>;
  b: ReturnType<EditorView["scrollSnapshot"]>;
  topB: number;
  chunk: number;
  revealToken?: number;
};

const MANUAL_SCROLL_EVENTS = ["wheel", "pointerdown", "touchstart"] as const;
const MANUAL_SCROLL_KEYS = new Set([
  "ArrowUp",
  "ArrowDown",
  "PageUp",
  "PageDown",
  "Home",
  "End",
  " ",
]);
const FULL_FILE_KEY = "\u0000full";

// cm-content follows the longest unwrapped line, not the visible pane. Keep
// discussion layout independent of that width without changing code scrolling.
const inlinePaneSize = ViewPlugin.fromClass(
  class {
    constructor(readonly view: EditorView) {
      this.measure();
    }

    update(update: ViewUpdate) {
      if (update.geometryChanged) this.measure();
    }

    measure() {
      this.view.requestMeasure({
        key: this,
        read: (view) => {
          const gutter =
            view.scrollDOM.querySelector<HTMLElement>(".cm-gutters")
              ?.offsetWidth ?? 0;
          return {
            gutter,
            width: Math.max(0, view.scrollDOM.clientWidth - gutter),
          };
        },
        write: ({ gutter, width }, view) => {
          for (const [name, value] of [
            ["--rf-review-inline-width", width],
            ["--rf-review-gutter-width", gutter],
          ] as const) {
            const size = `${value}px`;
            if (view.dom.style.getPropertyValue(name) !== size)
              view.dom.style.setProperty(name, size);
          }
        },
      });
    }
  },
);

type HunkState = {
  index: number;
  count: number;
  added: number;
  removed: number;
  collapsible: boolean;
};

const sameHunkState = (a: HunkState, b: HunkState) =>
  a.index === b.index &&
  a.count === b.count &&
  a.added === b.added &&
  a.removed === b.removed &&
  a.collapsible === b.collapsible;

function changedLines(controller: DiffEditorsController, baseOnly: boolean) {
  const { a, b } = controller.views();
  const docA = a ? a.state.doc : getOriginalDoc(b.state);
  const docB = b.state.doc;
  const count = (range: [number, number] | null) =>
    range ? range[1] - range[0] + 1 : 0;
  let added = 0;
  let removed = 0;
  for (const chunk of getChunks(b.state)?.chunks ?? []) {
    added += count(chunkLines(docB, chunk.fromB, chunk.toB));
    removed += count(chunkLines(docA, chunk.fromA, chunk.toA));
  }
  return baseOnly ? { added: removed, removed: added } : { added, removed };
}

type ReadingAnchor = {
  path: string;
  line: number;
  offset: number;
  chunk: number;
};

/** The new-side line block at the top of the viewport, and how far into it. */
function readingAnchor(
  controller: DiffEditorsController,
  path: string,
  chunk: number,
): ReadingAnchor {
  const { b } = controller.views();
  const top = Math.max(
    0,
    controller.scrollElement().getBoundingClientRect().top - b.documentTop,
  );
  const block = b.lineBlockAtHeight(top);
  return {
    path,
    line: b.state.doc.lineAt(block.from).number,
    offset: Math.min(Math.max(0, top - block.top), block.height),
    chunk,
  };
}

const lineCount = (count: number) =>
  `${count} ${count === 1 ? "line" : "lines"}`;

const pinnedSpans = (
  highlights: LineHighlight[],
  hosts: InlineHost[],
): LineSpan[] => [
  ...hosts.map((host) => ({ from: host.endLine, to: host.endLine })),
  ...highlights.map((highlight) => ({
    from: highlight.startLine,
    to: highlight.endLine,
  })),
];

export type ReviewDiffEditorsProps = {
  navigationKey?: string;
  positions?: Map<string, DiffPosition>;
  autoRevealFirstChange?: boolean;
  mode: DiffMode;
  left: string;
  right: string;
  path: string;
  leftLabel: string;
  rightLabel: string;
  highlights: { left: LineHighlight[]; right: LineHighlight[] };
  reveal: RevealRequest | null;
  inlineHosts?: { left: InlineHost[]; right: InlineHost[] };
  onCommentLine?: (pane: PaneId, line: number) => void;
  contentSide?: "base";
  collapseUnchanged?: boolean;
  onSelection: (pane: PaneId, range: LineRange | null) => void;
};

export function ReviewDiffEditors({
  navigationKey,
  positions,
  autoRevealFirstChange = true,
  mode,
  left,
  right,
  path,
  leftLabel,
  rightLabel,
  highlights,
  reveal,
  inlineHosts,
  onCommentLine,
  contentSide,
  collapseUnchanged = true,
  onSelection,
}: ReviewDiffEditorsProps) {
  const [fullFile, setFullFile] = useState(false);
  const collapse = collapseUnchanged && !fullFile && left !== right;
  const [hunks, setHunks] = useState<HunkState>({
    index: -1,
    count: 0,
    added: 0,
    removed: 0,
    collapsible: false,
  });
  const hunksRef = useRef(hunks);
  const publish = useCallback((next: Partial<HunkState>) => {
    const merged = { ...hunksRef.current, ...next };
    if (sameHunkState(merged, hunksRef.current)) return;
    hunksRef.current = merged;
    setHunks(merged);
  }, []);
  const chunkIndex = useRef(-1);
  const pendingAnchor = useRef<ReadingAnchor | null>(null);
  const restoredAnchor = useRef<ReadingAnchor | null>(null);
  const binding = useRef<{
    key: string;
    positions?: Map<string, DiffPosition>;
    revealToken?: number;
  }>();
  const controllerRef = useRef<DiffEditorsController | null>(null);
  const cancelRestore = useRef<(() => void) | null>(null);
  const detachScroller = useRef<(() => void) | null>(null);
  const restoreEcho = useRef<number | null>(null);
  const manualScroll = useRef(false);
  const latest = useRef({
    path,
    navigationKey,
    positions,
    onSelection,
    highlights,
    reveal,
    inlineHosts,
    onCommentLine,
    contentSide,
    fullFile,
  });
  latest.current = {
    path,
    navigationKey,
    positions,
    onSelection,
    highlights,
    reveal,
    inlineHosts,
    onCommentLine,
    contentSide,
    fullFile,
  };
  const savePosition = () => {
    const controller = controllerRef.current;
    const current = binding.current;
    if (!controller || !current || cancelRestore.current) return;
    const views = controller.views();
    current.positions?.delete(current.key);
    current.positions?.set(current.key, {
      a: views.a?.scrollSnapshot(),
      b: views.b.scrollSnapshot(),
      topB: controller.scrollElement().scrollTop,
      chunk: chunkIndex.current,
      revealToken: current.revealToken,
    });
    if (current.positions && current.positions.size > 100) {
      const oldest = current.positions.keys().next().value;
      if (oldest !== undefined) current.positions.delete(oldest);
    }
  };
  const saveLatest = useRef(savePosition);
  saveLatest.current = savePosition;
  const startManualScroll = () => {
    cancelRestore.current?.();
    restoreEcho.current = null;
    manualScroll.current = true;
    restoredAnchor.current = null;
  };
  const trackScroll = () => {
    const controller = controllerRef.current;
    if (cancelRestore.current !== null || !controller) return;
    if (restoreEcho.current !== null) {
      const echo = restoreEcho.current === controller.scrollElement().scrollTop;
      restoreEcho.current = null;
      if (echo) return;
    }
    if (manualScroll.current) {
      const { b } = controller.views();
      const chunks = getChunks(b.state)?.chunks ?? [];
      if (chunks.length) {
        const scroller = controller.scrollElement();
        const middle = b.lineBlockAtHeight(
          scroller.scrollTop + scroller.clientHeight / 2,
        ).from;
        let index = 0;
        while (index + 1 < chunks.length && chunks[index + 1].fromB <= middle)
          index++;
        chunkIndex.current = index;
        publish({ index, count: chunks.length });
      }
    }
    saveLatest.current();
  };
  const trackLatest = useRef(trackScroll);
  trackLatest.current = trackScroll;
  const manualLatest = useRef(startManualScroll);
  manualLatest.current = startManualScroll;

  const extensions = useMemo(
    () => ({
      a: [
        inlinePaneSize,
        inlineDiscussionExtension(
          (line) => latest.current.onCommentLine?.("left", line),
        ),
        reviewSideExtension((range) =>
          latest.current.onSelection("left", range),
        ),
      ],
      b: [
        inlinePaneSize,
        inlineDiscussionExtension(
          (line) => latest.current.onCommentLine?.("right", line),
        ),
        reviewSideExtension((range) =>
          latest.current.onSelection("right", range),
        ),
      ],
    }),
    [],
  );

  const expandPinned = useCallback((controller: DiffEditorsController) => {
    const { highlights: lines, inlineHosts: hosts } = latest.current;
    controller.expandLines("a", pinnedSpans(lines.left, hosts?.left ?? []));
    controller.expandLines("b", pinnedSpans(lines.right, hosts?.right ?? []));
  }, []);

  const revealChunk = useCallback(
    (controller: DiffEditorsController, index: number) => {
      const views = controller.views();
      const chunks = getChunks(views.b.state)?.chunks ?? [];
      if (!chunks.length) return;
      const bounded = Math.max(0, Math.min(chunks.length - 1, index));
      chunkIndex.current = bounded;
      publish({ index: bounded, count: chunks.length });
      const chunk = chunks[bounded];
      for (const [view, offset] of [
        [views.a, chunk.fromA],
        [views.b, chunk.fromB],
      ] as const) {
        if (view)
          revealLine(
            view,
            view.state.doc.lineAt(Math.min(offset, view.state.doc.length))
              .number,
          );
      }
    },
    [publish],
  );

  const applyReveal = useCallback(
    (request: RevealRequest) => {
      cancelRestore.current?.();
      manualScroll.current = false;
      restoredAnchor.current = null;
      const controller = controllerRef.current;
      if (!controller) return;
      const views = controller.views();
      if (binding.current) binding.current.revealToken = request.token;
      const side = request.pane === "left" ? "a" : "b";
      const view = side === "a" ? views.a : views.b;
      if (!view) return;
      controller.expandLines(side, [{ from: request.line, to: request.line }]);
      const chunks = getChunks(view.state)?.chunks ?? [];
      const position = view.state.doc.line(
        Math.max(1, Math.min(request.line, view.state.doc.lines)),
      ).from;
      let index = 0;
      chunks.forEach((chunk, i) => {
        if ((side === "a" ? chunk.fromA : chunk.fromB) <= position) index = i;
      });
      chunkIndex.current = chunks.length ? index : -1;
      publish({ index: chunkIndex.current, count: chunks.length });
      revealLine(view, request.line);
    },
    [publish],
  );

  const onController = useCallback(
    (controller: DiffEditorsController | null) => {
      const previous = controllerRef.current;
      if (previous && binding.current && previous.views().b.dom.isConnected)
        saveLatest.current();
      cancelRestore.current?.();
      detachScroller.current?.();
      detachScroller.current = null;
      restoreEcho.current = null;
      controllerRef.current = controller;
      if (!controller) return;
      const key =
        (latest.current.navigationKey ?? "") +
        (latest.current.fullFile ? FULL_FILE_KEY : "");
      const consumed = binding.current?.revealToken;
      binding.current = {
        key,
        positions: latest.current.positions,
        revealToken: latest.current.reveal?.token,
      };
      const cached = latest.current.positions?.get(key);
      const views = controller.views();
      const scroller = controller.scrollElement();
      const onScroll = () => trackLatest.current();
      const onManual = () => manualLatest.current();
      const onKey = (event: KeyboardEvent) => {
        if (MANUAL_SCROLL_KEYS.has(event.key)) manualLatest.current();
      };
      scroller.addEventListener("scroll", onScroll, { passive: true });
      scroller.addEventListener("keydown", onKey, true);
      for (const type of MANUAL_SCROLL_EVENTS)
        scroller.addEventListener(type, onManual, {
          capture: true,
          passive: true,
        });
      detachScroller.current = () => {
        scroller.removeEventListener("scroll", onScroll);
        scroller.removeEventListener("keydown", onKey, true);
        for (const type of MANUAL_SCROLL_EVENTS)
          scroller.removeEventListener(type, onManual, true);
      };
      const chunks = getChunks(views.b.state)?.chunks ?? [];
      const anchor =
        pendingAnchor.current?.path === latest.current.path
          ? pendingAnchor.current
          : null;
      pendingAnchor.current = null;
      restoredAnchor.current = null;
      chunkIndex.current =
        anchor?.chunk ?? cached?.chunk ?? (chunks.length ? 0 : -1);
      if (views.a) applyHighlights(views.a, latest.current.highlights.left);
      applyHighlights(views.b, latest.current.highlights.right);
      if (views.a)
        applyInlineHosts(views.a, latest.current.inlineHosts?.left ?? []);
      applyInlineHosts(views.b, latest.current.inlineHosts?.right ?? []);
      expandPinned(controller);
      publish({
        index: chunkIndex.current,
        count: chunks.length,
        collapsible: latest.current.fullFile
          ? hunksRef.current.collapsible
          : controller.collapsedCount() > 0,
        ...changedLines(controller, latest.current.contentSide === "base"),
      });
      const request = latest.current.reveal;
      const panes = [views.a, views.b].filter(
        (view): view is EditorView => !!view,
      );
      // Re-applies a scroll target every frame until layout settles (heights
      // get measured, split spacers appear) or the reader takes over.
      const settle = (target: () => number) => {
        let frame = 0;
        let remaining = 12;
        let stable = 0;
        let geometry = "";
        const interrupt = () => {
          cancel();
          restoreEcho.current = null;
          manualScroll.current = true;
        };
        const cancel = () => {
          cancelAnimationFrame(frame);
          for (const type of MANUAL_SCROLL_EVENTS)
            scroller.removeEventListener(type, interrupt, true);
          cancelRestore.current = null;
        };
        for (const type of MANUAL_SCROLL_EVENTS)
          scroller.addEventListener(type, interrupt, true);
        cancelRestore.current = cancel;
        const restore = () => {
          if (cancelRestore.current !== cancel) return;
          const top = target();
          const measured = [
            ...panes.map((view) => view.contentHeight),
            scroller.clientHeight,
            scroller.clientWidth,
          ].join(":");
          const aligned = scroller.scrollTop === top;
          stable = aligned && measured === geometry ? stable + 1 : 0;
          geometry = measured;
          const before = scroller.scrollTop;
          scroller.scrollTop = top;
          if (scroller.scrollTop !== before)
            restoreEcho.current = scroller.scrollTop;
          if (stable >= 2 || --remaining === 0) {
            cancel();
            if (stable >= 2) saveLatest.current();
            return;
          }
          for (const view of panes) view.requestMeasure();
          frame = requestAnimationFrame(restore);
        };
        frame = requestAnimationFrame(restore);
      };
      if (anchor && (!request || request.token === consumed)) {
        restoredAnchor.current = anchor;
        if (anchor.line > 1 || anchor.offset > 0) {
          const { b } = views;
          const pos = b.state.doc.line(
            Math.min(anchor.line, b.state.doc.lines),
          ).from;
          b.dispatch({
            effects: EditorView.scrollIntoView(pos, {
              y: "start",
              yMargin: 0,
            }),
          });
          let base: number | null = null;
          settle(() => {
            base ??=
              b.documentTop -
              scroller.getBoundingClientRect().top +
              scroller.scrollTop;
            return Math.max(
              0,
              Math.round(base + b.lineBlockAt(pos).top + anchor.offset),
            );
          });
        }
      } else if (request && request.token !== cached?.revealToken) {
        applyReveal(request);
      } else if (cached) {
        if (views.a && cached.a) views.a.dispatch({ effects: cached.a });
        views.b.dispatch({ effects: cached.b });
        settle(() => {
          for (const view of panes) view.lineBlockAtHeight(cached.topB);
          return cached.topB;
        });
      } else if (chunks.length && autoRevealFirstChange) {
        const chunk = chunks[0];
        for (const [view, offset] of [
          [views.a, chunk.fromA],
          [views.b, chunk.fromB],
        ] as const) {
          if (view)
            revealLine(
              view,
              view.state.doc.lineAt(Math.min(offset, view.state.doc.length))
                .number,
            );
        }
      }
    },
    [applyReveal, autoRevealFirstChange, expandPinned, publish],
  );

  useEffect(() => {
    const controller = controllerRef.current;
    if (!controller) return;
    const views = controller.views();
    if (views.a) applyHighlights(views.a, highlights.left);
    applyHighlights(views.b, highlights.right);
    expandPinned(controller);
  }, [highlights, expandPinned]);

  useEffect(() => {
    const controller = controllerRef.current;
    if (!controller) return;
    const views = controller.views();
    if (views.a) applyInlineHosts(views.a, inlineHosts?.left ?? []);
    applyInlineHosts(views.b, inlineHosts?.right ?? []);
    expandPinned(controller);
  }, [inlineHosts, expandPinned]);

  useEffect(() => {
    manualScroll.current = false;
    const views = controllerRef.current?.views();
    if (!views || !reveal || reveal.token === binding.current?.revealToken)
      return;
    applyReveal(reveal);
  }, [reveal, applyReveal]);

  const navigateChunk = (direction: number) => {
    cancelRestore.current?.();
    manualScroll.current = false;
    restoredAnchor.current = null;
    const controller = controllerRef.current;
    if (!controller) return;
    const count = getChunks(controller.views().b.state)?.chunks.length ?? 0;
    if (!count) return;
    revealChunk(controller, chunkIndex.current + direction);
    saveLatest.current();
  };

  const toggleFullFile = () => {
    const controller = controllerRef.current;
    if (controller)
      pendingAnchor.current = restoredAnchor.current
        ? { ...restoredAnchor.current, chunk: chunkIndex.current }
        : readingAnchor(controller, path, chunkIndex.current);
    setFullFile((value) => !value);
  };

  return (
    <>
      <div className={styles.fileHeader} role="group" aria-label="Diff hunks">
        <Button
          size="sm"
          variant="ghost"
          disabled={hunks.index <= 0}
          onClick={() => navigateChunk(-1)}
        >
          Previous<span className={styles.hunkNoun}> change</span>
        </Button>
        <span role="status">
          {hunks.count ? hunks.index + 1 : 0} / {hunks.count} changes
        </span>
        <Button
          size="sm"
          variant="ghost"
          disabled={hunks.index >= hunks.count - 1}
          onClick={() => navigateChunk(1)}
        >
          Next<span className={styles.hunkNoun}> change</span>
        </Button>
        {hunks.added + hunks.removed > 0 && (
          <span
            className={styles.diffStats}
            aria-label={`${lineCount(hunks.added)} added, ${lineCount(
              hunks.removed,
            )} removed`}
          >
            <span className={styles.diffAdded} aria-hidden="true">
              +{hunks.added}
            </span>
            <span className={styles.diffRemoved} aria-hidden="true">
              −{hunks.removed}
            </span>
          </span>
        )}
        {collapseUnchanged &&
          left !== right &&
          (fullFile || hunks.collapsible) && (
            <Button
              size="sm"
              variant="ghost"
              className={styles.diffExpand}
              aria-pressed={fullFile}
              onClick={toggleFullFile}
            >
              {fullFile ? "Collapse unchanged" : "Expand all"}
            </Button>
          )}
      </div>
      <DiffEditorsHost
        mode={mode}
        left={left}
        right={right}
        languagePath={path}
        leftLabel={leftLabel}
        rightLabel={rightLabel}
        collapseUnchanged={collapse}
        presentation="github"
        extensions={extensions}
        onController={onController}
        className={
          contentSide === "base"
            ? `${styles.diffHost} ${styles.deletedOnly}`
            : styles.diffHost
        }
        testId="review-diff-editors"
      />
    </>
  );
}
