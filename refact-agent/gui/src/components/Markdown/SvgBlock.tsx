import React, { useMemo, useState } from "react";
import classNames from "classnames";
import { Code, Copy, Eye } from "lucide-react";
import { BlockAction, MarkdownBlock } from "./MarkdownBlock";
import { SourceCode } from "./Pre";
import diagramStyles from "./DiagramBlock.module.css";
import DOMPurify from "dompurify";
import { scalesToFit, stripExternalRefs } from "./renderUtils";

export type SvgBlockProps = {
  code: string;
  onCopyClick?: (str: string) => void;
};

const _SvgBlock: React.FC<SvgBlockProps> = ({ code, onCopyClick }) => {
  const [showSource, setShowSource] = useState(false);

  const sanitizedSvg = useMemo(() => {
    const trimmed = code.trim();
    if (!trimmed.includes("<svg")) return null;

    const sanitized = DOMPurify.sanitize(trimmed, {
      USE_PROFILES: { svg: true, svgFilters: true },
      ADD_TAGS: [
        "svg",
        "path",
        "circle",
        "rect",
        "line",
        "polyline",
        "polygon",
        "ellipse",
        "g",
        "defs",
        "use",
        "text",
        "tspan",
        "marker",
        "clipPath",
        "mask",
        "pattern",
        "image",
        "linearGradient",
        "radialGradient",
        "stop",
        "filter",
        "feGaussianBlur",
        "feOffset",
        "feMerge",
        "feMergeNode",
        "feFlood",
        "feComposite",
        "feBlend",
        "animate",
        "animateTransform",
        "animateMotion",
        "title",
        "desc",
        "symbol",
      ],
      ADD_ATTR: [
        "viewBox",
        "xmlns",
        "fill",
        "stroke",
        "stroke-width",
        "stroke-linecap",
        "stroke-linejoin",
        "stroke-dasharray",
        "stroke-dashoffset",
        "opacity",
        "transform",
        "d",
        "cx",
        "cy",
        "r",
        "rx",
        "ry",
        "x",
        "x1",
        "x2",
        "y",
        "y1",
        "y2",
        "width",
        "height",
        "points",
        "text-anchor",
        "dominant-baseline",
        "font-size",
        "font-family",
        "font-weight",
        "letter-spacing",
        "clip-path",
        "mask",
        "marker-start",
        "marker-mid",
        "marker-end",
        "gradientUnits",
        "gradientTransform",
        "offset",
        "stop-color",
        "stop-opacity",
        "patternUnits",
        "patternTransform",
        "preserveAspectRatio",
        "href",
        "xlink:href",
        "filter",
        "flood-color",
        "flood-opacity",
        "stdDeviation",
        "dx",
        "dy",
        "result",
        "in",
        "in2",
        "mode",
        "type",
        "values",
        "dur",
        "repeatCount",
        "from",
        "to",
        "begin",
        "fill-rule",
        "clip-rule",
        "color",
      ],
    });
    if (!sanitized.includes("<svg")) return null;
    return stripExternalRefs(sanitized);
  }, [code]);
  const fits = useMemo(
    () => !!sanitizedSvg && scalesToFit(sanitizedSvg),
    [sanitizedSvg],
  );

  return (
    <MarkdownBlock
      actions={
        <>
          {sanitizedSvg && (
            <BlockAction
              onClick={() => setShowSource((v) => !v)}
              aria-label={showSource ? "Show rendered" : "Show source"}
              icon={showSource ? Eye : Code}
            />
          )}
          {onCopyClick && (
            <BlockAction
              onClick={() => onCopyClick(code)}
              aria-label="Copy SVG source"
              tooltip="Copy SVG"
              icon={Copy}
            />
          )}
        </>
      }
    >
      {showSource || !sanitizedSvg ? (
        <SourceCode code={code} />
      ) : (
        <div
          data-testid="svg-render"
          className={classNames(
            diagramStyles.svg_render,
            fits && diagramStyles.diagram_fit,
          )}
          dangerouslySetInnerHTML={{ __html: sanitizedSvg }}
        />
      )}
    </MarkdownBlock>
  );
};

export const SvgBlock = React.memo(_SvgBlock);
