import React, { CSSProperties, useEffect, useState } from "react";
import classNames from "classnames";
import { Copy } from "lucide-react";
import { PreTag } from "./Pre";
import { BlockAction, MarkdownBlock } from "./MarkdownBlock";
import styles from "./Markdown.module.css";
import type { Element } from "hast";
import { trimIndent } from "../../utils";
import { useShiki } from "../../hooks/useShiki";
import { useAppearance } from "../../hooks/useAppearance";
import { MermaidBlock } from "./MermaidBlock";
import { SvgBlock } from "./SvgBlock";
import { ArtifactBlock } from "./ArtifactBlock";
import { ARTIFACT_LANGUAGES, DIAGRAM_LANGUAGES } from "./renderUtils";

export type MarkdownControls = {
  onCopyClick: (str: string) => void;
};

export type ShikiCodeBlockProps = React.JSX.IntrinsicElements["code"] & {
  node?: Element | undefined;
  style?: CSSProperties;
  wrap?: boolean;
  preOptions?: {
    noMargin?: boolean;
    widthMaxContent?: boolean;
  };
  color?: string;
  showLineNumbers?: boolean;
  isStreaming?: boolean;
  /** Untrusted text: artifact and diagram languages render as plain code. */
  inert?: boolean;
} & Partial<MarkdownControls>;

const MAX_HIGHLIGHT_CHARS = 50000;
const InPre = React.createContext(false);

export function MarkdownPre({ children }: React.PropsWithChildren) {
  if (typeof children === "string" || children === undefined)
    return <PreTag>{children}</PreTag>;
  return <InPre.Provider value>{children}</InPre.Provider>;
}

const _ShikiCodeBlock: React.FC<ShikiCodeBlockProps> = ({
  children,
  className,
  onCopyClick,
  wrap = false,
  preOptions = { widthMaxContent: false, noMargin: false },
  color = undefined,
  showLineNumbers = false,
  isStreaming,
  inert = false,
}) => {
  const { highlight, isReady } = useShiki();
  const { appearance } = useAppearance();
  const [highlighted, setHighlighted] = useState<{
    code: string;
    language: string;
    isDark: boolean;
    html: string;
  } | null>(null);

  const match = /language-([^\s]+)/.exec(className ?? "");
  const textWithOutTrailingNewLine =
    children === undefined ? undefined : String(children).replace(/\n$/, "");
  const textWithOutIndent = trimIndent(textWithOutTrailingNewLine);

  const inPre = React.useContext(InPre);
  const isBlock = inPre || match !== null || String(children).includes("\n");
  const language: string = (match?.[1] ?? "text").toLowerCase();
  const isDark = appearance === "dark";

  const isSpecialBlock =
    isBlock &&
    !inert &&
    (DIAGRAM_LANGUAGES.has(language) || ARTIFACT_LANGUAGES.has(language));

  const shouldHighlight =
    isBlock &&
    !isSpecialBlock &&
    !isStreaming &&
    isReady &&
    textWithOutIndent &&
    textWithOutIndent.length <= MAX_HIGHLIGHT_CHARS;

  const highlightedHtml =
    shouldHighlight &&
    highlighted?.code === textWithOutIndent &&
    highlighted.language === language &&
    highlighted.isDark === isDark
      ? highlighted.html
      : null;

  useEffect(() => {
    if (!shouldHighlight || !textWithOutIndent) {
      setHighlighted(null);
      return;
    }

    const controller = new AbortController();
    const timer = setTimeout(() => {
      highlight(textWithOutIndent, language, isDark, controller.signal)
        .then((result) => {
          if (!controller.signal.aborted) {
            setHighlighted({
              code: textWithOutIndent,
              language,
              isDark,
              html: result.html,
            });
          }
        })
        .catch(() => {
          if (!controller.signal.aborted) {
            setHighlighted(null);
          }
        });
    }, 300);

    return () => {
      controller.abort();
      clearTimeout(timer);
    };
  }, [shouldHighlight, textWithOutIndent, language, isDark, highlight]);

  if (isBlock && !inert && DIAGRAM_LANGUAGES.has(language) && !isStreaming) {
    const diagramCode = textWithOutIndent ?? String(children);
    if (language === "mermaid") {
      return <MermaidBlock code={diagramCode} onCopyClick={onCopyClick} />;
    }
    if (language === "svg") {
      return <SvgBlock code={diagramCode} onCopyClick={onCopyClick} />;
    }
  }

  if (isBlock && !inert && ARTIFACT_LANGUAGES.has(language) && !isStreaming) {
    const artifactCode = textWithOutIndent ?? String(children);
    return <ArtifactBlock code={artifactCode} onCopyClick={onCopyClick} />;
  }

  if (!isBlock) {
    return (
      <code
        className={classNames(styles.code_inline, className)}
        data-color={color}
      >
        {children}
      </code>
    );
  }

  return (
    <MarkdownBlock
      className={classNames(
        "rf-enter",
        preOptions.noMargin && styles.code_no_margin,
      )}
      actions={
        onCopyClick && textWithOutIndent ? (
          <BlockAction
            aria-label="Copy code"
            icon={Copy}
            tooltip="Copy"
            onClick={() => onCopyClick(textWithOutIndent)}
          />
        ) : null
      }
    >
      <PreTag
        className={classNames(
          styles.shiki_code,
          preOptions.widthMaxContent && styles.pre_width_max_content,
          wrap && styles.code_wrap,
        )}
      >
        {showLineNumbers && highlightedHtml && (
          <span className={styles.line_numbers} aria-hidden="true">
            {textWithOutIndent
              ?.split("\n")
              .map((_, i) => <span key={i}>{i + 1}</span>)}
          </span>
        )}
        {highlightedHtml ? (
          <code
            className={styles.code_block}
            dangerouslySetInnerHTML={{
              __html: stripShikiBackground(extractCodeContent(highlightedHtml)),
            }}
          />
        ) : (
          <code className={styles.code_block}>{textWithOutIndent}</code>
        )}
      </PreTag>
    </MarkdownBlock>
  );
};

function extractCodeContent(html: string): string {
  const codeMatch = /<code[^>]*>([\s\S]*?)<\/code>/i.exec(html);
  if (codeMatch) {
    return codeMatch[1];
  }
  return html.replace(/<\/?pre[^>]*>/gi, "").replace(/<\/?code[^>]*>/gi, "");
}

function stripShikiBackground(html: string): string {
  return html
    .replace(/style="[^"]*background-color:[^;"]*;?/gi, 'style="')
    .replace(/style="[^"]*background:[^;"]*;?/gi, 'style="')
    .replace(/style="\s*"/g, "");
}

export const ShikiCodeBlock = React.memo(_ShikiCodeBlock);
