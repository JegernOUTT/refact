import React, {
  useEffect,
  useState,
  useId,
  useCallback,
  useMemo,
  useRef,
  type CSSProperties,
} from "react";
import { Code, Copy, Eye, RotateCcw, ZoomIn, ZoomOut } from "lucide-react";
import { BlockAction, MarkdownBlock } from "./MarkdownBlock";
import { SourceCode } from "./Pre";
import diagramStyles from "./DiagramBlock.module.css";
import classNames from "classnames";
import { useAppearance } from "../../hooks/useAppearance";
import { reportBuddyFrontendError } from "../../features/Buddy/reportBuddyFrontendError";
import { scalesToFit, withoutLinks } from "./renderUtils";
import {
  mermaidRenderKey,
  rememberMermaidRender,
  renderMermaid,
  reservedMermaidSize,
  takeMermaidRender,
  type MermaidDiagram,
  type MermaidTheme,
} from "./mermaidRender";
import {
  anchorHostIdentity,
  useAnchorHost,
} from "../../features/Collaboration/AnchorsHost";
import { DiagramAnchors } from "../../features/Collaboration/AnchorsInline";
import anchorStyles from "../../features/Collaboration/Anchors.module.css";

const REPORTED_MERMAID_ERRORS = new Map<string, number>();
const MERMAID_ERROR_REPORT_INTERVAL_MS = 60_000;
const MAX_REPORTED_MERMAID_ERRORS = 50;

function shouldReportMermaidError(key: string): boolean {
  const now = Date.now();
  const previous = REPORTED_MERMAID_ERRORS.get(key) ?? 0;
  if (now - previous < MERMAID_ERROR_REPORT_INTERVAL_MS) return false;

  REPORTED_MERMAID_ERRORS.set(key, now);
  if (REPORTED_MERMAID_ERRORS.size > MAX_REPORTED_MERMAID_ERRORS) {
    const oldest = REPORTED_MERMAID_ERRORS.keys().next().value;
    if (oldest) REPORTED_MERMAID_ERRORS.delete(oldest);
  }
  return true;
}

const MIN_SCALE = 0.1;
const MAX_SCALE = 10;

function clampScale(s: number) {
  return Math.min(MAX_SCALE, Math.max(MIN_SCALE, s));
}

type DiagramStyle = CSSProperties & {
  "--diagram-ratio": number;
  "--diagram-scale"?: number;
};

function aspect({ width, height }: { width: number; height: number }) {
  return width > 0 && height > 0 ? width / height : 1;
}

export type MermaidBlockProps = {
  code: string;
  onCopyClick?: (str: string) => void;
  /** Send render failures with their source to Buddy diagnostics. */
  reportErrors?: boolean;
  /** Draw without links, for diagrams written from untrusted text. */
  inert?: boolean;
};

type ShownDiagram = MermaidDiagram & { key: string };

const _MermaidBlock: React.FC<MermaidBlockProps> = ({
  code,
  onCopyClick,
  reportErrors = true,
  inert = false,
}) => {
  const uniqueId = useId().replace(/:/g, "_");
  const { appearance } = useAppearance();
  // Node discussions exist only inside a committed message's anchoring scope.
  const anchorHost = useAnchorHost();
  const theme: MermaidTheme = appearance === "dark" ? "dark" : "light";
  const source = code.trim();
  const key = mermaidRenderKey(theme, inert, source);

  // A diagram rendered before draws at its final size on mount.
  const [diagram, setDiagram] = useState<ShownDiagram | null>(() => {
    const id = `mermaid_${uniqueId}_0`;
    const cached = takeMermaidRender(theme, key, source, id);
    return cached && { ...cached, key };
  });
  const [error, setError] = useState<string | null>(null);
  const [showSource, setShowSource] = useState(false);
  const [scale, setScale] = useState(1);

  const canvasRef = useRef<HTMLDivElement | null>(null);
  const renderSeqRef = useRef(0);
  const shownKeyRef = useRef(diagram?.key);

  useEffect(() => {
    if (shownKeyRef.current === key) return;
    let cancelled = false;
    const renderId = `mermaid_${uniqueId}_${++renderSeqRef.current}`;
    const show = (next: MermaidDiagram) => {
      shownKeyRef.current = key;
      const canvas = canvasRef.current;
      if (canvas) {
        canvas.scrollLeft = 0;
        canvas.scrollTop = 0;
      }
      setDiagram({ ...next, key });
      setError(null);
      setScale(1);
    };
    const cached = takeMermaidRender(theme, key, source, renderId);
    if (cached) {
      show(cached);
      return;
    }

    const renderDiagram = async () => {
      try {
        const { svg, palette } = await renderMermaid(theme, renderId, source);
        // Kept even if this block has gone: its next mount draws at once.
        const next = rememberMermaidRender(key, source, renderId, {
          svg: inert ? withoutLinks(svg) : svg,
          palette,
        });
        if (!cancelled) show(next);
      } catch (err) {
        if (!cancelled) {
          const msg = err instanceof Error ? err.message : String(err);
          setError(msg);
          const reportKey = `${msg}\n${code}`.slice(0, 2000);
          if (reportErrors && shouldReportMermaidError(reportKey)) {
            void reportBuddyFrontendError({
              source: "mermaid_render",
              error: `${msg}\n\n${code}`,
              sourceFile: "frontend/mermaid_render",
              toolName: "mermaid_render",
            });
          }
          shownKeyRef.current = undefined;
          setDiagram(null);
        }
      }
    };

    const timer = setTimeout(() => {
      void renderDiagram();
    }, 100);
    return () => {
      cancelled = true;
      clearTimeout(timer);
    };
  }, [key, source, code, uniqueId, theme, reportErrors, inert]);

  const handleToggleSource = useCallback(() => {
    setShowSource((v) => !v);
  }, []);

  const handleCopy = useCallback(() => {
    onCopyClick?.(code);
  }, [onCopyClick, code]);

  const setZoom = useCallback(
    (nextScale: number) => {
      const canvas = canvasRef.current;
      const previousScale = scale;
      if (canvas && previousScale > 0) {
        const ratio = nextScale / previousScale;
        requestAnimationFrame(() => {
          canvas.scrollLeft =
            (canvas.scrollLeft + canvas.clientWidth / 2) * ratio -
            canvas.clientWidth / 2;
          canvas.scrollTop =
            (canvas.scrollTop + canvas.clientHeight / 2) * ratio -
            canvas.clientHeight / 2;
        });
      }
      setScale(nextScale);
    },
    [scale],
  );

  const handleResetZoom = useCallback(() => setZoom(1), [setZoom]);

  const zoomBy = useCallback(
    (factor: number) => {
      setZoom(clampScale(scale * factor));
    },
    [scale, setZoom],
  );

  const handleZoomIn = useCallback(() => zoomBy(1.4), [zoomBy]);
  const handleZoomOut = useCallback(() => zoomBy(1 / 1.4), [zoomBy]);

  const zoomPercent = Math.round(scale * 100);

  const svgMeta = diagram?.meta ?? null;
  const crispSvg = diagram?.crisp ?? null;
  const rawSvg = diagram?.svg ?? null;
  const reserved = useMemo(
    () => reservedMermaidSize(key, source),
    [key, source],
  );
  const box = svgMeta ?? reserved;
  const displayW = svgMeta ? svgMeta.width * scale : 0;
  const displayH = svgMeta ? svgMeta.height * scale : 0;
  const renderStyle: DiagramStyle = {
    width: displayW,
    aspectRatio: `${displayW} / ${displayH}`,
    "--diagram-ratio": aspect(box),
    "--diagram-scale": scale,
  };
  const placeholderStyle: DiagramStyle = {
    width: box.width,
    aspectRatio: `${box.width} / ${box.height}`,
    "--diagram-ratio": aspect(box),
  };

  // Takes the box the drawing will fill, so the row keeps its height. Only a
  // zoomed-in drawing scrolls inside it.
  const canvas = crispSvg ? (
    <div
      data-testid="mermaid-canvas"
      ref={canvasRef}
      tabIndex={0}
      aria-label="Mermaid diagram"
      className={classNames(
        "scrollX",
        diagramStyles.diagram_canvas,
        zoomPercent <= 100 && diagramStyles.diagram_fit,
      )}
    >
      <div
        className={diagramStyles.diagram_render}
        style={renderStyle}
        dangerouslySetInnerHTML={{ __html: crispSvg }}
      />
    </div>
  ) : (
    <div
      data-testid="mermaid-placeholder"
      role="status"
      aria-label="Rendering diagram"
      className={classNames(
        "scrollX",
        diagramStyles.diagram_canvas,
        diagramStyles.diagram_fit,
      )}
    >
      <div
        className={classNames("rf-shimmer", diagramStyles.diagram_placeholder)}
        style={placeholderStyle}
      >
        <span className={diagramStyles.diagram_placeholder_label}>
          Rendering…
        </span>
      </div>
    </div>
  );

  return (
    <MarkdownBlock
      previewHeight={showSource ? undefined : box.height}
      previewWidth={box.width}
      actions={
        <>
          {!showSource && crispSvg && (
            <>
              <BlockAction
                icon={ZoomIn}
                onClick={handleZoomIn}
                aria-label="Zoom in"
              />
              <span className={diagramStyles.diagram_zoom_info}>
                {zoomPercent}%
              </span>
              <BlockAction
                icon={ZoomOut}
                onClick={handleZoomOut}
                aria-label="Zoom out"
              />
              <BlockAction
                icon={RotateCcw}
                onClick={handleResetZoom}
                aria-label="Reset zoom to 100%"
              />
            </>
          )}
          {!error && (
            <BlockAction
              onClick={handleToggleSource}
              aria-label={showSource ? "Show diagram" : "Show source"}
              icon={showSource ? Eye : Code}
            />
          )}
          {onCopyClick && (
            <BlockAction
              icon={Copy}
              onClick={handleCopy}
              aria-label="Copy mermaid source"
              tooltip="Copy source"
            />
          )}
        </>
      }
    >
      {showSource || error ? (
        <SourceCode code={code} />
      ) : rawSvg && !crispSvg ? (
        <div
          className={classNames(
            diagramStyles.diagram_fallback,
            scalesToFit(rawSvg) && diagramStyles.diagram_fit,
          )}
          dangerouslySetInnerHTML={{ __html: rawSvg }}
        />
      ) : anchorHost ? (
        // The discussion control sits under the diagram, outside the
        // block's hover-gated action rail, so it is always hit-testable.
        <div data-anchor-host="diagram" className={anchorStyles.diagramHost}>
          {canvas}
          <DiagramAnchors
            key={anchorHostIdentity(anchorHost)}
            host={anchorHost}
            code={code}
            canvasRef={canvasRef}
            renderKey={crispSvg ?? ""}
          />
        </div>
      ) : (
        canvas
      )}
    </MarkdownBlock>
  );
};

export const MermaidBlock = React.memo(_MermaidBlock);
