import React, {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import { skipToken } from "@reduxjs/toolkit/query/react";
import { MessageSquare, MousePointerClick } from "lucide-react";
import { v4 as uuidv4 } from "uuid";

import { Button } from "../../components/ui";
import { useAppSelector } from "../../hooks/useAppSelector";
import { useAppearance } from "../../hooks/useAppearance";
import {
  selectIsStreamingById,
  selectMessagesById,
} from "../Chat/Thread/selectors";
import {
  useReadArtifactQuery,
  useResolveArtifactQuery,
} from "../../services/refact/artifacts";
import { buildHtmlPreviewDocument } from "../../components/Markdown/ArtifactLink/htmlPreviewDocument";
import {
  artifactExtension,
  artifactKind,
  previewByteLimit,
} from "../../components/Markdown/ArtifactLink/artifactKind";
import { MAX_IFRAME_HEIGHT } from "../../components/Markdown/renderUtils";
import type { CollaborationProps } from "./shared";
import type { Anchor, Snapshot, Thread } from "./types";
import { AnchorHostContext, type AnchorHost } from "./AnchorsHost";
import {
  APP_MARK_EVENT,
  APP_MODE_EVENT,
  MAX_LINE_RANGE,
  appAnchor,
  appPickerScript,
  decodeSelection,
  describeAnchor,
  findAnchoredThread,
  lineAnchor,
  nodeAnchor,
  normalizeRegion,
  passageAnchor,
  placeAnchor,
  readAppPick,
  readRegion,
  regionAnchor,
  rowAnchor,
  tableAnchor,
  WHOLE_TABLE,
  type AnchorPlacement,
  type Region,
} from "./AnchorsModel";
import {
  extractMessageParts,
  partContent,
  partFromArtifact,
  type AnchorPart,
  type AppPart,
  type ArtifactPart,
  type DiagramPart,
  type ImagePart,
  type LinesPart,
  type PassagesPart,
  type TablePart,
} from "./AnchorsParts";
import styles from "./Anchors.module.css";

export { AnchorSummary } from "./AnchorsInline";

const LINES_PREVIEW = 300;
const LIST_LIMIT = 100;

/**
 * Wraps a committed message's rendered content so Mermaid diagrams and
 * tables inside it offer anchored discussions. Always renders the same
 * provider; it provides nothing (no controls, no listeners) when inactive.
 */
export function AnchorScope({
  messageId,
  snapshot,
  openThread,
  active = true,
  children,
}: {
  messageId: string;
  snapshot: Snapshot | null | undefined;
  openThread: (messageId: string, anchor?: Anchor) => void;
  active?: boolean;
  children?: React.ReactNode;
}) {
  const value = useMemo<AnchorHost | null>(() => {
    if (!active || !messageId || !snapshot || snapshot.revision < 0)
      return null;
    return {
      chatId: snapshot.chat_id,
      viewerId: snapshot.me.id,
      messageId,
      threads: snapshot.threads,
      openThread,
    };
  }, [active, messageId, snapshot, openThread]);
  return (
    <AnchorHostContext.Provider value={value}>
      {children}
    </AnchorHostContext.Provider>
  );
}

type PartViewProps<P> = {
  part: P;
  selection: Anchor | null;
  marks: readonly Anchor[];
  onSelect: (anchor: Anchor) => void;
  onNotice: (text: string) => void;
};

function lineRange(anchor: Anchor | null): [number, number] | null {
  const value = anchor ? decodeSelection(anchor.selection).get("lines") : null;
  const match = value ? /^(\d+)(?:-(\d+))?$/u.exec(value) : null;
  if (!match) return null;
  const start = Number(match[1]);
  // An optional capture group is undefined at runtime when absent.
  return [start, match[2] ? Number(match[2]) : start];
}

function indexOf(anchor: Anchor | null, key: string): number | null {
  const value = anchor ? decodeSelection(anchor.selection).get(key) : null;
  return value && /^\d+$/u.test(value) ? Number(value) : null;
}

function countMarks(
  marks: readonly Anchor[],
  expand: (anchor: Anchor) => readonly (string | number)[],
): Map<string, number> {
  const counts = new Map<string, number>();
  for (const mark of marks)
    for (const key of expand(mark))
      counts.set(String(key), (counts.get(String(key)) ?? 0) + 1);
  return counts;
}

function LinesView({
  part,
  selection,
  marks,
  onSelect,
  onNotice,
}: PartViewProps<LinesPart>) {
  const [origin, setOrigin] = useState<number | null>(null);
  const [expanded, setExpanded] = useState(false);
  const range = lineRange(selection);
  const counts = useMemo(
    () =>
      countMarks(marks, (mark) => {
        const marked = lineRange(mark);
        if (!marked) return [];
        const lines: number[] = [];
        for (let n = marked[0]; n <= marked[1]; n++) lines.push(n);
        return lines;
      }),
    [marks],
  );
  const visible = expanded ? part.lines : part.lines.slice(0, LINES_PREVIEW);
  const diff = part.target.kind === "diff";
  const choose = (line: number, extend: boolean) => {
    const from = extend && origin !== null ? origin : line;
    if (!extend) setOrigin(line);
    const anchor = lineAnchor(
      part.target,
      part.lines,
      Math.min(from, line),
      Math.max(from, line),
    );
    if (anchor) onSelect(anchor);
    else onNotice(`Select at most ${String(MAX_LINE_RANGE)} lines.`);
  };
  return (
    <>
      <ol className={styles.lines}>
        {visible.map((text, position) => {
          const line = position + 1;
          const selected = !!range && line >= range[0] && line <= range[1];
          const count = counts.get(String(line)) ?? 0;
          const className = [
            styles.line,
            selected ? styles.selected : count > 0 ? styles.discussed : "",
            diff && text.startsWith("+") ? styles.added : "",
            diff && text.startsWith("-") ? styles.removed : "",
          ]
            .filter(Boolean)
            .join(" ");
          return (
            <li key={line} className={className}>
              <button
                type="button"
                aria-label={`Line ${String(line)}`}
                aria-pressed={selected}
                onClick={(event) => choose(line, event.shiftKey)}
              >
                <span className={styles.lineNo}>{line}</span>
                <span className={styles.lineText}>{text || " "}</span>
                {count > 0 && <span className={styles.markCount}>{count}</span>}
              </button>
            </li>
          );
        })}
      </ol>
      {!expanded && part.lines.length > LINES_PREVIEW && (
        <Button size="sm" variant="ghost" onClick={() => setExpanded(true)}>
          Show all {part.lines.length} lines
        </Button>
      )}
    </>
  );
}

function pickClass(selected: boolean, count: number): string {
  return [
    styles.pick,
    selected ? styles.selected : count > 0 ? styles.discussed : "",
  ]
    .filter(Boolean)
    .join(" ");
}

function PassagesView({
  part,
  selection,
  marks,
  onSelect,
}: PartViewProps<PassagesPart>) {
  const selected = indexOf(selection, "p");
  const counts = useMemo(
    () =>
      countMarks(marks, (mark) => {
        const index = indexOf(mark, "p");
        return index === null ? [] : [index];
      }),
    [marks],
  );
  return (
    <ol className={styles.pickList}>
      {part.paragraphs.map((text, position) => {
        const index = position + 1;
        const count = counts.get(String(index)) ?? 0;
        return (
          <li key={index}>
            <button
              type="button"
              className={pickClass(selected === index, count)}
              aria-label={`Paragraph ${String(index)}`}
              aria-pressed={selected === index}
              onClick={() => {
                const anchor = passageAnchor(
                  part.target,
                  part.paragraphs,
                  index,
                );
                if (anchor) onSelect(anchor);
              }}
            >
              <span className={styles.pickIndex}>¶{index}</span>
              <span className={styles.pickText}>{text}</span>
              {count > 0 && <span className={styles.markCount}>{count}</span>}
            </button>
          </li>
        );
      })}
    </ol>
  );
}

function isWholeTable(anchor: Anchor | null): boolean {
  return (
    !!anchor && decodeSelection(anchor.selection).get("row") === WHOLE_TABLE
  );
}

function TableView({
  part,
  selection,
  marks,
  onSelect,
}: PartViewProps<TablePart>) {
  const selected = indexOf(selection, "row");
  const wholeSelected = isWholeTable(selection);
  const counts = useMemo(
    () =>
      countMarks(marks, (mark) => {
        if (isWholeTable(mark)) return [WHOLE_TABLE];
        const index = indexOf(mark, "row");
        return index === null ? [] : [index];
      }),
    [marks],
  );
  const wholeCount = counts.get(WHOLE_TABLE) ?? 0;
  return (
    <>
      <div className={styles.pickRow}>
        <button
          type="button"
          className={pickClass(wholeSelected, wholeCount)}
          aria-label="Whole table"
          aria-pressed={wholeSelected}
          onClick={() => {
            const anchor = tableAnchor(part.target);
            if (anchor) onSelect(anchor);
          }}
        >
          Whole table
          {wholeCount > 0 && (
            <span className={styles.markCount}>{wholeCount}</span>
          )}
        </button>
      </div>
      <TableRows
        part={part}
        selected={selected}
        counts={counts}
        onSelect={onSelect}
      />
    </>
  );
}

function TableRows({
  part,
  selected,
  counts,
  onSelect,
}: {
  part: TablePart;
  selected: number | null;
  counts: ReadonlyMap<string, number>;
  onSelect: (anchor: Anchor) => void;
}) {
  return (
    <table className={styles.table}>
      {part.header.length > 0 && (
        <thead>
          <tr>
            <th scope="col">#</th>
            {part.header.map((cell, index) => (
              <th key={index} scope="col">
                {cell}
              </th>
            ))}
          </tr>
        </thead>
      )}
      <tbody>
        {part.rows.map((cells, position) => {
          const index = position + 1;
          const count = counts.get(String(index)) ?? 0;
          const className =
            selected === index
              ? styles.selected
              : count > 0
                ? styles.discussed
                : undefined;
          return (
            <tr key={index} className={className}>
              <td>
                <button
                  type="button"
                  className={pickClass(selected === index, count)}
                  aria-label={`Row ${String(index)}`}
                  aria-pressed={selected === index}
                  onClick={() => {
                    const anchor = rowAnchor(part.target, part.rows, index);
                    if (anchor) onSelect(anchor);
                  }}
                >
                  {index}
                  {count > 0 && (
                    <span className={styles.markCount}>{count}</span>
                  )}
                </button>
              </td>
              {cells.map((cell, cellIndex) => (
                <td key={cellIndex}>{cell}</td>
              ))}
            </tr>
          );
        })}
      </tbody>
    </table>
  );
}

function DiagramView({
  part,
  selection,
  marks,
  onSelect,
}: PartViewProps<DiagramPart>) {
  const selectedNode = selection
    ? decodeSelection(selection.selection).get("node")
    : undefined;
  const counts = useMemo(
    () =>
      countMarks(marks, (mark) => {
        const node = decodeSelection(mark.selection).get("node");
        return node === undefined ? [] : [node];
      }),
    [marks],
  );
  const choose = (id: string | null) => {
    const node = id
      ? part.outline.nodes.find((candidate) => candidate.id === id) ?? null
      : null;
    const anchor = nodeAnchor(part.target, node);
    if (anchor) onSelect(anchor);
  };
  const wholeCount = counts.get("*") ?? 0;
  return (
    <div className={styles.pickRow}>
      <button
        type="button"
        className={pickClass(selectedNode === "*", wholeCount)}
        aria-label="Whole diagram"
        aria-pressed={selectedNode === "*"}
        onClick={() => choose(null)}
      >
        Whole diagram
        {wholeCount > 0 && (
          <span className={styles.markCount}>{wholeCount}</span>
        )}
      </button>
      {part.outline.nodes.map((node) => {
        const count = counts.get(node.id) ?? 0;
        return (
          <button
            key={node.id}
            type="button"
            className={pickClass(selectedNode === node.id, count)}
            aria-label={`Node ${node.id}`}
            aria-pressed={selectedNode === node.id}
            onClick={() => choose(node.id)}
          >
            <span className={styles.pickIndex}>{node.id}</span>
            {node.label !== node.id && (
              <span className={styles.pickText}>{node.label}</span>
            )}
            {count > 0 && <span className={styles.markCount}>{count}</span>}
          </button>
        );
      })}
      {part.outline.nodes.length === 0 && (
        <p className={styles.muted}>
          Individual nodes of this {part.outline.type} diagram cannot be
          identified; discuss the whole diagram instead.
        </p>
      )}
    </div>
  );
}

function regionStyle(region: Region): React.CSSProperties {
  return {
    left: `${String(region.x * 100)}%`,
    top: `${String(region.y * 100)}%`,
    width: `${String(region.w * 100)}%`,
    height: `${String(region.h * 100)}%`,
  };
}

function percentInput(value: string): number {
  const parsed = Number(value);
  return Number.isFinite(parsed) ? parsed / 100 : Number.NaN;
}

type RegionForm = { x: string; y: string; w: string; h: string };
const REGION_FIELDS: readonly (readonly [keyof RegionForm, string])[] = [
  ["x", "left"],
  ["y", "top"],
  ["w", "width"],
  ["h", "height"],
];

function unitPoint(
  frame: HTMLElement | null,
  event: React.PointerEvent,
): { x: number; y: number } | null {
  const rect = frame?.getBoundingClientRect();
  if (!rect || rect.width <= 0 || rect.height <= 0) return null;
  const clamp = (value: number) => Math.min(1, Math.max(0, value));
  return {
    x: clamp((event.clientX - rect.left) / rect.width),
    y: clamp((event.clientY - rect.top) / rect.height),
  };
}

function ImageView({
  part,
  selection,
  marks,
  onSelect,
  onNotice,
}: PartViewProps<ImagePart>) {
  const frameRef = useRef<HTMLDivElement>(null);
  const origin = useRef<{ x: number; y: number } | null>(null);
  const [draft, setDraft] = useState<Region | null>(null);
  const [form, setForm] = useState<RegionForm>({
    x: "0",
    y: "0",
    w: "100",
    h: "100",
  });
  const selected = selection ? readRegion(selection) : null;
  const drafted = draft ? normalizeRegion(draft) : null;
  const finish = (region: Region) => {
    const anchor = regionAnchor(part.target, region);
    if (anchor) onSelect(anchor);
    else onNotice("Select a larger region (at least 1% in each direction).");
  };
  const applyForm = () =>
    finish({
      x: percentInput(form.x),
      y: percentInput(form.y),
      w: percentInput(form.w),
      h: percentInput(form.h),
    });
  const release = (event: React.PointerEvent) => {
    const start = origin.current;
    origin.current = null;
    setDraft(null);
    const end = unitPoint(frameRef.current, event);
    if (!start || !end) return;
    finish({ x: start.x, y: start.y, w: end.x - start.x, h: end.y - start.y });
  };
  return (
    <>
      <div
        ref={frameRef}
        className={styles.imageFrame}
        data-testid="anchor-image-frame"
        onPointerDown={(event) => {
          const start = unitPoint(frameRef.current, event);
          if (!start) return;
          origin.current = start;
          setDraft({ ...start, w: 0, h: 0 });
        }}
        onPointerMove={(event) => {
          const start = origin.current;
          const point = unitPoint(frameRef.current, event);
          if (!start || !point) return;
          setDraft({
            x: start.x,
            y: start.y,
            w: point.x - start.x,
            h: point.y - start.y,
          });
        }}
        onPointerUp={release}
        onPointerCancel={() => {
          origin.current = null;
          setDraft(null);
        }}
      >
        <img
          className={styles.image}
          src={part.src}
          alt={part.alt}
          draggable={false}
          referrerPolicy="no-referrer"
        />
        {marks.map((mark, index) => {
          const region = readRegion(mark);
          return region ? (
            <span
              key={`${mark.selection}-${String(index)}`}
              aria-hidden
              className={`${styles.region} ${styles.regionDiscussed}`}
              style={regionStyle(region)}
            />
          ) : null;
        })}
        {selected && (
          <span
            aria-hidden
            data-testid="anchor-selected-region"
            className={styles.region}
            style={regionStyle(selected)}
          />
        )}
        {drafted && (
          <span
            aria-hidden
            className={styles.region}
            style={regionStyle(drafted)}
          />
        )}
      </div>
      <form
        className={styles.regionForm}
        aria-label="Image region"
        onSubmit={(event) => {
          event.preventDefault();
          applyForm();
        }}
      >
        {REGION_FIELDS.map(([key, name]) => (
          <label key={key}>
            {name} %
            <input
              type="number"
              min={0}
              max={100}
              step={0.1}
              aria-label={`Region ${name} %`}
              value={form[key]}
              onChange={(event) =>
                setForm((current) => ({
                  ...current,
                  [key]: event.target.value,
                }))
              }
            />
          </label>
        ))}
        <Button size="sm" variant="soft" onClick={applyForm}>
          Use region
        </Button>
        <Button
          size="sm"
          variant="ghost"
          onClick={() => finish({ x: 0, y: 0, w: 1, h: 1 })}
        >
          Select whole image
        </Button>
      </form>
    </>
  );
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

function AppView({ part, selection, marks, onSelect }: PartViewProps<AppPart>) {
  const frameRef = useRef<HTMLIFrameElement>(null);
  const [channel] = useState(() => `anchor_${uuidv4().replace(/-/gu, "")}`);
  const [picking, setPicking] = useState(false);
  const [height, setHeight] = useState(320);
  const pickingRef = useRef(picking);
  pickingRef.current = picking;
  const selectRef = useRef(onSelect);
  selectRef.current = onSelect;
  const { appearance } = useAppearance();
  const srcDoc = useMemo(
    () => buildHtmlPreviewDocument(part.html + appPickerScript(channel)),
    [part.html, channel],
  );
  const post = useCallback((message: Record<string, unknown>) => {
    frameRef.current?.contentWindow?.postMessage(message, "*");
  }, []);
  const sync = useCallback(() => {
    post({ type: "refact-artifact-theme", theme: appearance });
    post({ type: APP_MODE_EVENT, channel, on: pickingRef.current });
  }, [appearance, channel, post]);

  useEffect(() => {
    const onMessage = (event: MessageEvent) => {
      const source = frameRef.current?.contentWindow;
      if (!source || event.source !== source) return;
      const data: unknown = event.data;
      if (isRecord(data) && data.type === "refact-artifact-resize") {
        const next = Number(data.height);
        if (Number.isFinite(next) && next > 0)
          setHeight(
            Math.min(MAX_IFRAME_HEIGHT, Math.max(160, Math.ceil(next))),
          );
        return;
      }
      if (!pickingRef.current) return;
      const pick = readAppPick(data, channel);
      if (!pick) return;
      const anchor = appAnchor(part.target, pick);
      if (anchor) selectRef.current(anchor);
    };
    window.addEventListener("message", onMessage);
    return () => window.removeEventListener("message", onMessage);
  }, [channel, part.target]);

  useEffect(() => {
    post({ type: APP_MODE_EVENT, channel, on: picking });
  }, [channel, picking, post]);

  useEffect(sync, [sync]);

  const selectedHere =
    selection && decodeSelection(selection.selection).get("el");
  return (
    <>
      <div className={styles.appToolbar}>
        <Button
          size="sm"
          variant={picking ? "primary" : "soft"}
          leftIcon={MousePointerClick}
          aria-pressed={picking}
          onClick={() => setPicking((value) => !value)}
        >
          Pick an element
        </Button>
        <span className={styles.muted}>
          {picking
            ? "Click an element or chart point in the preview. Nothing is shared until you choose Discuss."
            : "The preview runs sandboxed; it can only suggest a selection."}
        </span>
        {marks.map((mark, index) => {
          const el = decodeSelection(mark.selection).get("el");
          if (!el) return null;
          const { label, excerpt } = describeAnchor(mark);
          return (
            <Button
              key={`${mark.selection}-${String(index)}`}
              size="sm"
              variant="ghost"
              onClick={() => post({ type: APP_MARK_EVENT, channel, el })}
            >
              Show in preview: {excerpt ?? label}
            </Button>
          );
        })}
        {selectedHere && (
          <Button
            size="sm"
            variant="ghost"
            onClick={() =>
              post({ type: APP_MARK_EVENT, channel, el: selectedHere })
            }
          >
            Show selection in preview
          </Button>
        )}
      </div>
      <iframe
        ref={frameRef}
        className={styles.appFrame}
        title={`Interactive preview of ${part.title}`}
        sandbox="allow-scripts"
        referrerPolicy="no-referrer"
        srcDoc={srcDoc}
        style={{ height }}
        onLoad={sync}
      />
    </>
  );
}

function PartBody(props: PartViewProps<AnchorPart>) {
  const { part } = props;
  switch (part.type) {
    case "lines":
      return <LinesView {...props} part={part} />;
    case "passages":
      return <PassagesView {...props} part={part} />;
    case "table":
      return <TableView {...props} part={part} />;
    case "diagram":
      return <DiagramView {...props} part={part} />;
    case "image":
      return <ImageView {...props} part={part} />;
    case "app":
      return <AppView {...props} part={part} />;
  }
}

function artifactLimitKind(relPath: string) {
  const kind = artifactKind(relPath);
  const extension = artifactExtension(relPath);
  return kind === "none" && (extension === "diff" || extension === "patch")
    ? "text"
    : kind;
}

function useArtifactPart(part: ArtifactPart): {
  loaded: AnchorPart | null;
  status: "loading" | "ready" | "failed";
  error?: string;
} {
  const kind = artifactLimitKind(part.relPath);
  const resolved = useResolveArtifactQuery(
    { chatId: part.chatId, relPath: part.relPath },
    { refetchOnMountOrArgChange: true },
  );
  const info = resolved.isError ? undefined : resolved.currentData;
  const tooLarge =
    !!info && info.bytes !== null && info.bytes > previewByteLimit(kind);
  // Content is read through the chat-scoped artifact route (never a raw
  // filesystem path), keyed by the resolved revision so a rewrite refetches.
  const request =
    info?.exists && !tooLarge && kind !== "none"
      ? {
          chatId: part.chatId,
          relPath: part.relPath,
          revision: `${String(info.modified_at_ms)}:${String(info.bytes)}`,
        }
      : null;
  const file = useReadArtifactQuery(request ?? skipToken);
  const converted = useMemo(
    () =>
      file.currentData && !file.isError
        ? partFromArtifact(part, file.currentData)
        : null,
    [file.currentData, file.isError, part],
  );
  if (kind === "none")
    return {
      loaded: null,
      status: "failed",
      error: "This file type cannot be anchored.",
    };
  if (resolved.isError || file.isError)
    return {
      loaded: null,
      status: "failed",
      error: "This artifact could not be loaded.",
    };
  if (info && !info.exists)
    return {
      loaded: null,
      status: "failed",
      error: "This artifact no longer exists.",
    };
  if (tooLarge)
    return {
      loaded: null,
      status: "failed",
      error: "This artifact is too large to anchor.",
    };
  if (!converted) return { loaded: null, status: "loading" };
  if ("error" in converted)
    return { loaded: null, status: "failed", error: converted.error };
  return { loaded: converted, status: "ready" };
}

function ArtifactPartView({
  part,
  onLoaded,
  render,
}: {
  part: ArtifactPart;
  onLoaded: (resource: string, loaded: AnchorPart | null) => void;
  render: (loaded: AnchorPart) => React.ReactNode;
}) {
  const { loaded, status, error } = useArtifactPart(part);
  useEffect(() => {
    onLoaded(part.resource, loaded);
  }, [loaded, onLoaded, part.resource]);
  if (status === "loading")
    return <p className={styles.muted}>Loading artifact…</p>;
  if (status === "failed" || !loaded)
    return (
      <p role="alert" className={styles.alert}>
        {error ?? "This artifact could not be loaded."}
      </p>
    );
  return <>{render(loaded)}</>;
}

type Placed = {
  thread: Thread;
  anchor: Anchor;
  part: AnchorPart | null;
  pending: boolean;
  placement: AnchorPlacement | null;
};

function statusOf(placed: Placed): { text: string; className: string } {
  const { placement } = placed;
  if (!placement)
    return placed.pending
      ? { text: "Checking current version…", className: styles.statusMissing }
      : { text: "Source not available", className: styles.statusMissing };
  if (placement.status === "current")
    return { text: "Current version", className: styles.statusCurrent };
  if (placement.status === "moved")
    return {
      text: `Earlier version · moved to ${
        describeAnchor(placement.anchor).label
      }`,
      className: styles.statusMoved,
    };
  return {
    text: "Earlier version · could not map",
    className: styles.statusUnmapped,
  };
}

function lastReply(thread: Thread): string {
  const count = thread.replies.length;
  const last = thread.replies.at(-1);
  const replies = `${String(count)} ${count === 1 ? "reply" : "replies"}`;
  return last ? `${replies} · last from ${last.author.name}` : replies;
}

function DiscussionItem({
  placed,
  where,
  busy,
  onOpen,
  onContinue,
  onReattach,
  hideStatus = false,
}: {
  placed: Placed;
  where: string | null;
  hideStatus?: boolean;
  busy: boolean;
  onOpen: () => void;
  onContinue?: (anchor: Anchor) => void;
  onReattach?: () => void;
}) {
  const { thread, anchor, placement } = placed;
  const description = describeAnchor(anchor);
  const status = statusOf(placed);
  return (
    <li className={styles.discussion}>
      <div className={styles.discussionHead}>
        <span className={styles.kind}>{description.kindLabel}</span>
        <span>{description.label}</span>
        {where && <span className={styles.where}>in {where}</span>}
        {thread.unread > 0 && (
          <span className={styles.unread}>{String(thread.unread)} new</span>
        )}
      </div>
      {description.excerpt && (
        <q className={styles.excerpt}>{description.excerpt}</q>
      )}
      {!hideStatus && (
        <p className={`${styles.status} ${status.className}`}>{status.text}</p>
      )}
      {placement?.status === "unmapped" && (
        <p className={styles.reason}>
          {placement.reason} The discussion stays attached to revision{" "}
          {anchor.revision.slice(0, 8)}; the original selection is shown above.
        </p>
      )}
      <span className={styles.meta}>{lastReply(thread)}</span>
      <div className={styles.actions}>
        <Button
          size="sm"
          variant="soft"
          leftIcon={MessageSquare}
          aria-label={`Open discussion on ${description.label}`}
          onClick={onOpen}
        >
          Open
        </Button>
        {placement?.status === "moved" && onContinue && (
          <Button
            size="sm"
            variant="ghost"
            disabled={busy}
            onClick={() => onContinue(placement.anchor)}
          >
            Continue on current version
          </Button>
        )}
        {placement?.status === "unmapped" && onReattach && (
          <Button
            size="sm"
            variant="ghost"
            disabled={busy}
            onClick={onReattach}
          >
            Reattach discussion
          </Button>
        )}
      </div>
    </li>
  );
}

function reattachNote(thread: Thread): string {
  if (!thread.anchor) return "Reattached from an earlier version.";
  const { label, excerpt } = describeAnchor(thread.anchor);
  const quoted = excerpt ? `: “${excerpt}”` : "";
  return `Reattached from an earlier version (${label}${quoted}, revision ${thread.anchor.revision.slice(
    0,
    8,
  )}).`;
}

function partResource(part: ArtifactPart | AnchorPart): string {
  return part.type === "artifact" ? part.resource : part.target.resource;
}

function PartCard({
  part,
  selection,
  count,
  marksFor,
  onSelect,
  onNotice,
  onLoaded,
}: {
  part: ArtifactPart | AnchorPart;
  selection: Anchor | null;
  count: number;
  marksFor: (resource: string) => Anchor[];
  onSelect: (anchor: Anchor) => void;
  onNotice: (text: string) => void;
  onLoaded: (resource: string, loaded: AnchorPart | null) => void;
}) {
  const body = (anchorPart: AnchorPart) => (
    <PartBody
      part={anchorPart}
      selection={
        selection?.resource === anchorPart.target.resource &&
        selection.revision === anchorPart.target.revision
          ? selection
          : null
      }
      marks={marksFor(anchorPart.target.resource)}
      onSelect={onSelect}
      onNotice={onNotice}
    />
  );
  return (
    <section role="group" aria-label={part.title} className={styles.part}>
      <div className={styles.partHeader}>
        <h3 className={styles.partTitle}>{part.title}</h3>
        {count > 0 && (
          <span className={styles.meta}>
            {count} {count === 1 ? "discussion" : "discussions"}
          </span>
        )}
      </div>
      <div className={styles.partBody}>
        {part.type === "artifact" ? (
          <ArtifactPartView part={part} onLoaded={onLoaded} render={body} />
        ) : (
          body(part)
        )}
      </div>
    </section>
  );
}

/**
 * Team "artifacts" view: select a revision-bound part of the chosen message
 * (or of a same-chat artifact it links) and open its anchored discussion;
 * review existing anchored discussions with earlier-version warnings.
 */
export function Anchors(props: CollaborationProps) {
  const identity = [
    props.snapshot.chat_id,
    props.snapshot.me.id,
    props.messageId,
  ].join("\u241F");
  return <AnchorsView key={identity} {...props} />;
}

function AnchorsView({
  snapshot,
  send,
  openThread,
  messageId,
}: CollaborationProps) {
  const chatId = snapshot.chat_id;
  const messages = useAppSelector((state) => selectMessagesById(state, chatId));
  const streaming = useAppSelector((state) =>
    selectIsStreamingById(state, chatId),
  );
  const { message, parts } = useMemo(
    () => extractMessageParts(messages, messageId, chatId),
    [messages, messageId, chatId],
  );
  const incomplete =
    streaming && message !== null && messages.at(-1) === message;
  const [loadedArtifacts, setLoadedArtifacts] = useState<
    ReadonlyMap<string, AnchorPart>
  >(() => new Map());
  const [selection, setSelection] = useState<Anchor | null>(null);
  const [reattach, setReattach] = useState<Thread | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  const onLoaded = useCallback(
    (resource: string, loaded: AnchorPart | null) => {
      setLoadedArtifacts((current) => {
        if (loaded ? current.get(resource) === loaded : !current.has(resource))
          return current;
        const next = new Map(current);
        if (loaded) next.set(resource, loaded);
        else next.delete(resource);
        return next;
      });
    },
    [],
  );
  const select = useCallback((anchor: Anchor) => {
    setSelection(anchor);
    setNotice(null);
    setError(null);
  }, []);

  const partByResource = useMemo(() => {
    const map = new Map<string, AnchorPart>();
    for (const part of parts)
      if (part.type !== "artifact") map.set(part.target.resource, part);
    for (const [resource, part] of loadedArtifacts) map.set(resource, part);
    return map;
  }, [parts, loadedArtifacts]);
  const titles = useMemo(
    () => new Map(parts.map((part) => [partResource(part), part.title])),
    [parts],
  );

  const placed = useMemo<Placed[]>(
    () =>
      snapshot.threads.flatMap((thread) => {
        const anchor = thread.anchor;
        if (!anchor || thread.message_id !== messageId) return [];
        const part = partByResource.get(anchor.resource) ?? null;
        return [
          {
            thread,
            anchor,
            part,
            pending: !part && titles.has(anchor.resource),
            placement: part
              ? placeAnchor(anchor, part.target.revision, partContent(part))
              : null,
          },
        ];
      }),
    [snapshot.threads, messageId, partByResource, titles],
  );
  const elsewhere = useMemo(
    () =>
      snapshot.threads
        .flatMap((thread) =>
          thread.anchor && thread.message_id !== messageId
            ? [{ thread, anchor: thread.anchor }]
            : [],
        )
        .slice(0, LIST_LIMIT),
    [snapshot.threads, messageId],
  );
  const marksFor = useCallback(
    (resource: string) =>
      placed.flatMap((item) =>
        item.anchor.resource === resource &&
        item.placement &&
        item.placement.status !== "unmapped"
          ? [item.placement.anchor]
          : [],
      ),
    [placed],
  );

  const moveTo = async (thread: Thread, anchor: Anchor) => {
    const existing = findAnchoredThread(
      snapshot.threads,
      thread.message_id,
      anchor,
    );
    if (existing) {
      setReattach(null);
      openThread(thread.message_id, anchor);
      return;
    }
    setBusy(true);
    setError(null);
    try {
      await send({
        type: "reply",
        message_id: thread.message_id,
        body: reattachNote(thread),
        anchor,
      });
      setReattach(null);
      setSelection(null);
      openThread(thread.message_id, anchor);
    } catch (cause) {
      setError(
        cause instanceof Error
          ? cause.message
          : "The discussion could not be reattached.",
      );
    } finally {
      setBusy(false);
    }
  };

  const selected = selection ? describeAnchor(selection) : null;
  const selectionThread = selection
    ? findAnchoredThread(snapshot.threads, messageId, selection)
    : undefined;

  const selectionBar = messageId ? (
    <div
      role="region"
      aria-label="Current selection"
      className={styles.selectionBar}
    >
      {selection && selected ? (
        <>
          <p className={styles.selectionText}>
            <span className={styles.selectionLabel}>
              {selected.kindLabel} · {selected.label}
            </span>
            {selected.excerpt && (
              <q className={styles.excerpt}>{selected.excerpt}</q>
            )}
          </p>
          <div className={styles.actions}>
            {reattach ? (
              <>
                <Button
                  size="sm"
                  variant="primary"
                  disabled={busy}
                  onClick={() => void moveTo(reattach, selection)}
                >
                  Reattach discussion here
                </Button>
                <Button
                  size="sm"
                  variant="ghost"
                  onClick={() => setReattach(null)}
                >
                  Cancel reattach
                </Button>
              </>
            ) : (
              <Button
                size="sm"
                variant="primary"
                leftIcon={MessageSquare}
                onClick={() => openThread(messageId, selection)}
              >
                {selectionThread ? "Open discussion" : "Discuss selection"}
              </Button>
            )}
            <Button
              size="sm"
              variant="ghost"
              onClick={() => setSelection(null)}
            >
              Clear selection
            </Button>
          </div>
        </>
      ) : (
        <>
          <p className={styles.muted}>
            {reattach?.anchor
              ? `Select where “${
                  describeAnchor(reattach.anchor).label
                }” continues in the current version.`
              : "Nothing selected yet."}
          </p>
          {reattach && (
            <Button size="sm" variant="ghost" onClick={() => setReattach(null)}>
              Cancel reattach
            </Button>
          )}
        </>
      )}
      {notice && (
        <p role="status" className={styles.inlineHint}>
          {notice}
        </p>
      )}
    </div>
  ) : null;

  let body: React.ReactNode;
  if (!messageId)
    body = (
      <p className={styles.muted}>
        Choose a message to anchor a discussion to part of its content.
      </p>
    );
  else if (!message)
    body = (
      <p className={styles.muted}>
        This message is not loaded in this view. Scroll to it in the chat to
        select its content.
      </p>
    );
  else if (incomplete)
    body = (
      <p className={styles.muted}>
        This message is still being written. Its content can be anchored once it
        is complete.
      </p>
    );
  else if (parts.length === 0)
    body = (
      <p className={styles.muted}>
        This message has no content that can be anchored.
      </p>
    );
  else
    body = (
      <div className={styles.parts}>
        {parts.map((part) => {
          const resource = partResource(part);
          return (
            <PartCard
              key={part.key}
              part={part}
              selection={selection}
              count={
                placed.filter((item) => item.anchor.resource === resource)
                  .length
              }
              marksFor={marksFor}
              onSelect={select}
              onNotice={setNotice}
              onLoaded={onLoaded}
            />
          );
        })}
      </div>
    );

  return (
    <section className={styles.root} aria-label="Artifact discussions">
      <header className={styles.header}>
        <h2 className={styles.title}>Artifact discussions</h2>
        <p className={styles.muted}>
          Discuss a specific line, passage, table or table row, diagram node,
          image region or app element. Each discussion stays pinned to the
          version it started on.
        </p>
      </header>
      {error && (
        <p role="alert" className={styles.alert}>
          {error}
        </p>
      )}
      {selectionBar}
      {body}
      {placed.length > 0 && (
        <>
          <h3 className={styles.sectionTitle}>On this message</h3>
          <ul className={styles.discussions} aria-label="Anchored discussions">
            {placed.slice(0, LIST_LIMIT).map((item) => (
              <DiscussionItem
                key={item.thread.id}
                placed={item}
                where={titles.get(item.anchor.resource) ?? null}
                busy={busy}
                onOpen={() => openThread(item.thread.message_id, item.anchor)}
                onContinue={(anchor) => void moveTo(item.thread, anchor)}
                onReattach={() => {
                  setReattach(item.thread);
                  setSelection(null);
                }}
              />
            ))}
          </ul>
        </>
      )}
      {elsewhere.length > 0 && (
        <>
          <h3 className={styles.sectionTitle}>Elsewhere in this chat</h3>
          <ul
            className={styles.discussions}
            aria-label="Anchored discussions elsewhere in this chat"
          >
            {elsewhere.map(({ thread, anchor }) => (
              <DiscussionItem
                key={thread.id}
                placed={{
                  thread,
                  anchor,
                  part: null,
                  pending: false,
                  placement: null,
                }}
                where="another message"
                busy={busy}
                hideStatus
                onOpen={() => openThread(thread.message_id, anchor)}
              />
            ))}
          </ul>
        </>
      )}
    </section>
  );
}
