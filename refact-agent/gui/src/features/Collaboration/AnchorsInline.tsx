import React, { useEffect, useMemo, useState } from "react";
import { MessageSquare, X } from "lucide-react";
import type { Element as HastElement } from "hast";
import { Button, IconButton } from "../../components/ui";
import type { Anchor, Thread } from "./types";
import type { AnchorHost } from "./AnchorsHost";
import {
  closestMermaidNode,
  contentHash,
  decodeSelection,
  describeAnchor,
  mermaidNodeIdOf,
  messagePartResource,
  nodeAnchor,
  parseMermaidOutline,
  rowAnchor,
  tableFromHast,
  tableSignature,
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

function bodyRowsOf(table: HTMLTableElement): HTMLTableRowElement[] {
  return Array.from(
    table.querySelectorAll<HTMLTableRowElement>("tbody > tr"),
  ).filter((row) => row.closest("table") === table);
}

function rowOption(cells: readonly string[], index: number): string {
  const text = cells.join(" | ");
  const short = text.length > 60 ? `${text.slice(0, 59)}…` : text;
  return `Row ${String(index)}${short ? ` · ${short}` : ""}`;
}

function TableAnchorBar({
  host,
  node,
  scrollRef,
  onClose,
}: {
  host: AnchorHost;
  node: HastElement;
  scrollRef: React.RefObject<HTMLDivElement | null>;
  onClose: () => void;
}) {
  const data = useMemo(() => tableFromHast(node), [node]);
  const target = useMemo<AnchorTarget>(() => {
    const signature = tableSignature(data);
    return {
      kind: "table",
      resource: messagePartResource(host.messageId, "table", signature),
      revision: contentHash(signature),
    };
  }, [data, host.messageId]);
  const [selected, setSelected] = useState(data.rows.length > 0 ? 1 : 0);
  const discussions = useMemo(
    () => threadsOnResource(host.threads, host.messageId, target.resource),
    [host.threads, host.messageId, target.resource],
  );
  const discussed = useMemo(
    () => selectionKeys(discussions, "row"),
    [discussions],
  );

  useEffect(() => {
    const wrapper = scrollRef.current;
    const table = wrapper?.querySelector("table");
    if (!wrapper || !table) return;
    wrapper.classList.add(styles.tablePicking);
    const onClick = (event: MouseEvent) => {
      if (!(event.target instanceof Element)) return;
      const row = event.target.closest("tr");
      const index = row ? bodyRowsOf(table).indexOf(row) + 1 : 0;
      if (index > 0) setSelected(index);
    };
    wrapper.addEventListener("click", onClick);
    return () => {
      wrapper.removeEventListener("click", onClick);
      wrapper.classList.remove(styles.tablePicking);
    };
  }, [scrollRef]);

  useEffect(() => {
    const table = scrollRef.current?.querySelector("table");
    if (!table) return;
    const rows = bodyRowsOf(table);
    rows.forEach((row, position) => {
      const index = String(position + 1);
      row.setAttribute(
        "data-anchor-row",
        position + 1 === selected
          ? "selected"
          : discussed.has(index)
            ? "discussed"
            : "row",
      );
    });
    return () => {
      for (const row of rows) row.removeAttribute("data-anchor-row");
    };
  }, [scrollRef, selected, discussed]);

  const anchor = selected > 0 ? rowAnchor(target, data.rows, selected) : null;

  return (
    <div
      role="group"
      aria-label="Table row discussion"
      className={styles.inlineBar}
      onKeyDown={stopOnEscape(onClose)}
    >
      <div className={styles.inlineRow}>
        <label className={styles.inlineLabel}>
          <span>Click a row or choose</span>
          <select
            aria-label="Table row"
            className={styles.inlineSelect}
            value={String(selected)}
            disabled={data.rows.length === 0}
            onChange={(event) => setSelected(Number(event.target.value))}
          >
            {data.rows.map((cells, position) => (
              <option key={position} value={String(position + 1)}>
                {rowOption(cells, position + 1)}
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
          Discuss row
        </Button>
        <IconButton
          size="sm"
          variant="ghost"
          icon={X}
          aria-label="Close row picker"
          onClick={onClose}
        />
      </div>
      {discussions.length > 0 && (
        <DiscussionChips host={host} threads={discussions} />
      )}
    </div>
  );
}

/** "Discuss a table row" control plus its picker for one Markdown table. */
export function TableAnchors({
  host,
  node,
  scrollRef,
}: {
  host: AnchorHost;
  node: HastElement;
  scrollRef: React.RefObject<HTMLDivElement | null>;
}) {
  const [open, setOpen] = useState(false);
  const resource = useMemo(
    () =>
      messagePartResource(
        host.messageId,
        "table",
        tableSignature(tableFromHast(node)),
      ),
    [host.messageId, node],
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
        aria-label="Discuss a table row"
        aria-pressed={open}
        onClick={() => setOpen((value) => !value)}
      >
        Discuss row
        {count > 0 && (
          <span className={styles.chipCount}>· {String(count)}</span>
        )}
      </Button>
      {open && (
        <TableAnchorBar
          host={host}
          node={node}
          scrollRef={scrollRef}
          onClose={() => setOpen(false)}
        />
      )}
    </div>
  );
}
