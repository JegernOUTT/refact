import React, {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import classNames from "classnames";
import { MessageSquare, X } from "lucide-react";
import type { Element as HastElement } from "hast";
import { Button, Icon, IconButton } from "../../components/ui";
import type { Anchor, Thread } from "./types";
import type { AnchorHost } from "./AnchorsHost";
import {
  closestMermaidNode,
  contentHash,
  decodeSelection,
  describeAnchor,
  mermaidNodeIdOf,
  messagePartResource,
  messageTableTarget,
  nodeAnchor,
  parseMermaidOutline,
  rowAnchor,
  tableAnchor,
  tableBodyRowCount,
  tableFromHast,
  threadsOnResource,
  WHOLE_DIAGRAM,
  type AnchorTarget,
} from "./AnchorsModel";
import styles from "./Anchors.module.css";

/** Compact description of a thread's anchor, e.g. for the thread header. */
export function AnchorSummary({ anchor }: { anchor: Anchor }) {
  const description = describeAnchor(anchor);
  return (
    <div
      role="note"
      aria-label={`Anchored to ${description.kindLabel} · ${description.label}`}
      className={styles.summary}
    >
      <span className={styles.summaryKind}>{description.kindLabel}</span>
      <span className={styles.summaryLabel}>{description.label}</span>
      {description.excerpt && (
        <q className={styles.excerpt}>{description.excerpt}</q>
      )}
      <span className={styles.revision} title={`Revision ${anchor.revision}`}>
        rev {anchor.revision.slice(0, 8)}
      </span>
    </div>
  );
}

function replyCount(thread: Thread): string {
  const count = thread.replies.length;
  return `${String(count)} ${count === 1 ? "reply" : "replies"}`;
}

function DiscussionChips({
  host,
  threads,
}: {
  host: AnchorHost;
  threads: readonly Thread[];
}) {
  return (
    <ul className={styles.inlineChips} aria-label="Discussions here">
      {threads.map((thread) => {
        if (!thread.anchor) return null;
        const anchor = thread.anchor;
        const { label } = describeAnchor(anchor);
        return (
          <li key={thread.id}>
            <button
              type="button"
              className={styles.chip}
              aria-label={`Open discussion on ${label}`}
              onClick={() => host.openThread(thread.message_id, anchor)}
            >
              <span>{label}</span>
              <span className={styles.chipCount}>{replyCount(thread)}</span>
              {thread.unread > 0 && (
                <span className={styles.unread}>
                  {String(thread.unread)} new
                </span>
              )}
            </button>
          </li>
        );
      })}
    </ul>
  );
}

function selectionKeys(threads: readonly Thread[], key: string): Set<string> {
  return new Set(
    threads.flatMap((thread) => {
      const value = thread.anchor
        ? decodeSelection(thread.anchor.selection).get(key)
        : undefined;
      return value === undefined ? [] : [value];
    }),
  );
}

function stopOnEscape(onClose: () => void) {
  return (event: React.KeyboardEvent) => {
    if (event.key !== "Escape") return;
    event.stopPropagation();
    onClose();
  };
}

/**
 * Node picker for a rendered Mermaid diagram inside an anchoring scope.
 * Clicking a node in the SVG or choosing it from the list selects it; the
 * diagram's source hash is both resource and revision.
 */
function DiagramAnchorBar({
  host,
  code,
  canvasRef,
  renderKey,
  onClose,
}: {
  host: AnchorHost;
  code: string;
  canvasRef: React.RefObject<HTMLDivElement | null>;
  renderKey: string;
  onClose: () => void;
}) {
  const source = code.trim();
  const target = useMemo<AnchorTarget>(
    () => ({
      kind: "diagram",
      resource: messagePartResource(host.messageId, "mermaid", source),
      revision: contentHash(source),
    }),
    [host.messageId, source],
  );
  const outline = useMemo(() => parseMermaidOutline(source), [source]);
  const [selected, setSelected] = useState<string>(WHOLE_DIAGRAM);
  const [miss, setMiss] = useState(false);
  const discussions = useMemo(
    () => threadsOnResource(host.threads, host.messageId, target.resource),
    [host.threads, host.messageId, target.resource],
  );
  const discussed = useMemo(
    () => selectionKeys(discussions, "node"),
    [discussions],
  );

  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas) return;
    canvas.classList.add(styles.diagramPicking);
    const onClick = (event: MouseEvent) => {
      if (!(event.target instanceof Element)) return;
      const id = closestMermaidNode(event.target, canvas, outline.nodes);
      if (id === null) {
        setMiss(true);
        return;
      }
      setMiss(false);
      setSelected(id);
    };
    canvas.addEventListener("click", onClick);
    return () => {
      canvas.removeEventListener("click", onClick);
      canvas.classList.remove(styles.diagramPicking);
    };
  }, [canvasRef, outline, renderKey]);

  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas) return;
    const marked: Element[] = [];
    canvas.querySelectorAll("g, rect").forEach((element) => {
      const id = mermaidNodeIdOf(element, outline.nodes);
      if (id === null) return;
      const state =
        id === selected ? "selected" : discussed.has(id) ? "discussed" : "node";
      element.setAttribute("data-anchor-node", state);
      marked.push(element);
    });
    return () => {
      for (const element of marked) element.removeAttribute("data-anchor-node");
    };
  }, [canvasRef, outline, renderKey, selected, discussed]);

  const node =
    selected === WHOLE_DIAGRAM
      ? null
      : outline.nodes.find((candidate) => candidate.id === selected) ?? null;
  const anchor = nodeAnchor(target, node);

  return (
    <div
      role="group"
      aria-label="Diagram node discussion"
      className={styles.inlineBar}
      onKeyDown={stopOnEscape(onClose)}
    >
      <div className={styles.inlineRow}>
        <label className={styles.inlineLabel}>
          <span>
            {outline.nodes.length > 0
              ? "Click a node or choose"
              : "Discuss this diagram"}
          </span>
          <select
            aria-label="Diagram node"
            className={styles.inlineSelect}
            value={selected}
            onChange={(event) => {
              setMiss(false);
              setSelected(event.target.value);
            }}
          >
            <option value={WHOLE_DIAGRAM}>Whole diagram</option>
            {outline.nodes.map((candidate) => (
              <option key={candidate.id} value={candidate.id}>
                {candidate.label && candidate.label !== candidate.id
                  ? `${candidate.id} · ${candidate.label}`
                  : candidate.id}
              </option>
            ))}
          </select>
        </label>
        <Button
          size="sm"
          variant="soft"
          leftIcon={MessageSquare}
          disabled={!anchor}
          onClick={() => {
            if (anchor) host.openThread(host.messageId, anchor);
          }}
        >
          Discuss node
        </Button>
        <IconButton
          size="sm"
          variant="ghost"
          icon={X}
          aria-label="Close node picker"
          onClick={onClose}
        />
      </div>
      {miss && (
        <p role="status" className={styles.inlineHint}>
          That element is not a node. Choose one from the list.
        </p>
      )}
      {discussions.length > 0 && (
        <DiscussionChips host={host} threads={discussions} />
      )}
    </div>
  );
}

/**
 * "Discuss a diagram node" control plus its picker for one Mermaid diagram.
 * It renders below the diagram rather than in the block's hover-only action
 * rail, so pointer, touch and keyboard users can always reach it.
 */
export function DiagramAnchors({
  host,
  code,
  canvasRef,
  renderKey,
}: {
  host: AnchorHost;
  code: string;
  canvasRef: React.RefObject<HTMLDivElement | null>;
  renderKey: string;
}) {
  const [open, setOpen] = useState(false);
  const resource = useMemo(
    () => messagePartResource(host.messageId, "mermaid", code.trim()),
    [host.messageId, code],
  );
  const count = threadsOnResource(
    host.threads,
    host.messageId,
    resource,
  ).length;
  return (
    <div className={styles.blockTools} data-open={open || count > 0}>
      <Button
        size="sm"
        variant="ghost"
        leftIcon={MessageSquare}
        aria-label="Discuss a diagram node"
        aria-pressed={open}
        onClick={() => setOpen((value) => !value)}
      >
        Discuss node
        {count > 0 && (
          <span className={styles.chipCount}>· {String(count)}</span>
        )}
      </Button>
      {open && (
        <DiagramAnchorBar
          host={host}
          code={code}
          canvasRef={canvasRef}
          renderKey={renderKey}
          onClose={() => setOpen(false)}
        />
      )}
    </div>
  );
}

// ---------------------------------------------------------------------------
// Tables

type DecoratableProps = {
  children?: React.ReactNode;
  className?: string;
  [data: `data-${string}`]: string | undefined;
};
type Decoratable = React.ReactElement<DecoratableProps>;

function elementOf(node: React.ReactNode): Decoratable | null {
  return React.isValidElement<DecoratableProps>(node) ? node : null;
}

function isNodeList(
  nodes: React.ReactNode,
): nodes is readonly React.ReactNode[] {
  return Array.isArray(nodes);
}

/** Maps rendered children, keeping react-markdown's own keys. */
function mapNodes(
  nodes: React.ReactNode,
  map: (node: React.ReactNode) => React.ReactNode,
): React.ReactNode {
  return isNodeList(nodes) ? nodes.map(map) : map(nodes);
}

/** Replaces the first cell (`td`/`th`) of a rendered row. */
function withFirstCell(
  row: Decoratable,
  decorate: (cell: Decoratable) => React.ReactNode,
  props?: Partial<DecoratableProps>,
): Decoratable {
  let found = false;
  return React.cloneElement(
    row,
    props,
    mapNodes(row.props.children, (node) => {
      const cell = elementOf(node);
      if (found || !cell || (cell.type !== "td" && cell.type !== "th"))
        return node;
      found = true;
      return decorate(cell);
    }),
  );
}

/** Icon-only button opening the discussion of one body row. */
const RowDiscussButton = React.memo(function RowDiscussButton({
  index,
  onOpen,
}: {
  index: number;
  onOpen: (index: number) => void;
}) {
  return (
    <button
      type="button"
      className={styles.rowDiscuss}
      aria-label={`Discuss row ${String(index)}`}
      onClick={() => onOpen(index)}
    >
      <Icon icon={MessageSquare} size="sm" />
    </button>
  );
});

type TableDecoration = {
  children: React.ReactNode;
  header: boolean;
  rows: number;
};

/**
 * Adds the discussion gutter to a table as react-markdown rendered it: the
 * header row's first cell keeps room for the table button and each body row
 * gets its number and a row button in its first cell. Rows are numbered like
 * `tableFromHast` (the first `thead` row is the header, every other row is a
 * body row in document order), so a button names the row its anchor selects.
 */
function decorateTable(
  children: React.ReactNode,
  onOpenRow: (index: number) => void,
): TableDecoration {
  let header = false;
  let rows = 0;
  let theadSeen = false;
  const bodyRow = (row: Decoratable) => {
    rows += 1;
    const index = rows;
    return withFirstCell(
      row,
      (cell) =>
        React.cloneElement(
          cell,
          { className: classNames(cell.props.className, styles.gutterCell) },
          <RowDiscussButton index={index} onOpen={onOpenRow} />,
          cell.props.children,
        ),
      { "data-anchor-row": String(index) },
    );
  };
  const headerRow = (row: Decoratable) => {
    header = true;
    return withFirstCell(row, (cell) =>
      React.cloneElement(cell, {
        className: classNames(cell.props.className, styles.gutterHead),
      }),
    );
  };
  const section = (node: React.ReactNode) => {
    const element = elementOf(node);
    if (!element) return node;
    if (element.type === "tr") return bodyRow(element);
    if (
      element.type !== "thead" &&
      element.type !== "tbody" &&
      element.type !== "tfoot"
    )
      return node;
    let first = element.type === "thead" && !theadSeen;
    if (element.type === "thead") theadSeen = true;
    return React.cloneElement(
      element,
      undefined,
      mapNodes(element.props.children, (child) => {
        const row = elementOf(child);
        if (!row || row.type !== "tr") return child;
        if (!first) return bodyRow(row);
        first = false;
        return headerRow(row);
      }),
    );
  };
  const decorated = mapNodes(children, section);
  return { children: decorated, header, rows };
}

/**
 * Discussions for one Markdown table in an anchoring scope: an icon-only
 * "Discuss table" over the header row's leading gutter and a "Discuss row N"
 * in each body row's gutter. Both stay focusable and hit-testable; CSS only
 * fades them in on table or row hover/focus (or a tap on the row), and the
 * gutter is reserved, so nothing moves or is covered. Anchors are built when
 * a button is used, so rendering does no per-row work beyond the buttons.
 */
export function TableAnchors({
  host,
  node,
  region,
  table,
}: {
  host: AnchorHost;
  node: HastElement;
  /** Props of the plain table's scroll region (class, role, name, tab stop). */
  region: React.ComponentPropsWithoutRef<"div">;
  /** The plain table's props as react-markdown rendered them, with children. */
  table: React.ComponentPropsWithoutRef<"table">;
}) {
  const tableRef = useRef<HTMLTableElement>(null);
  const touched = useRef<Element | null>(null);
  const latest = useRef({ host, node });
  latest.current = { host, node };

  const openRow = useCallback((index: number) => {
    const current = latest.current;
    const data = tableFromHast(current.node);
    const anchor = rowAnchor(
      messageTableTarget(current.host.messageId, data),
      data.rows,
      index,
    );
    if (anchor) current.host.openThread(current.host.messageId, anchor);
  }, []);
  const openTable = useCallback(() => {
    const current = latest.current;
    const anchor = tableAnchor(
      messageTableTarget(current.host.messageId, tableFromHast(current.node)),
    );
    if (anchor) current.host.openThread(current.host.messageId, anchor);
  }, []);

  const { children } = table;
  const decoration = useMemo(() => {
    const decorated = decorateTable(children, openRow);
    // Never offer a row button whose number could differ from its anchor.
    return decorated.header && decorated.rows === tableBodyRowCount(node)
      ? decorated
      : null;
  }, [children, node, openRow]);

  // Touch has no hover: a tap on a row reveals its button (see CSS) without
  // a re-render; tapping the revealed button opens the discussion.
  const onPointerDown = useCallback(
    (event: React.PointerEvent<HTMLDivElement>) => {
      if (event.pointerType === "mouse") return;
      const row =
        event.target instanceof Element
          ? event.target.closest("tr[data-anchor-row]")
          : null;
      const own = row?.closest("table") === tableRef.current ? row : null;
      if (own === touched.current) return;
      touched.current?.removeAttribute("data-anchor-touched");
      own?.setAttribute("data-anchor-touched", "");
      touched.current = own;
    },
    [],
  );

  if (!decoration)
    return (
      <div {...region}>
        <table {...table} />
      </div>
    );
  return (
    <div
      {...region}
      className={classNames(region.className, styles.tableRegion)}
      data-anchor-host="table"
      onPointerDown={onPointerDown}
    >
      <button
        type="button"
        className={styles.tableDiscuss}
        aria-label="Discuss table"
        onClick={openTable}
      >
        <Icon icon={MessageSquare} size="sm" />
      </button>
      <table {...table} ref={tableRef}>
        {decoration.children}
      </table>
    </div>
  );
}
