import React, { createContext, useContext, useMemo, useState } from "react";
import ReactMarkdown, {
  type Components,
  defaultUrlTransform,
  type UrlTransform,
} from "react-markdown";
import {
  ArrowUpRight,
  FileText,
  ListChecks,
  MessageSquare,
} from "lucide-react";
import { Icon } from "../ui";
import remarkBreaks from "remark-breaks";
import classNames from "classnames";
import styles from "./Markdown.module.css";
import {
  MarkdownPre,
  ShikiCodeBlock,
  type ShikiCodeBlockProps,
  type MarkdownControls,
} from "./ShikiCodeBlock";
import { Link } from "../Link";
import { MarkdownTable } from "./MarkdownTable";
import rehypeKatex from "rehype-katex";
import remarkMath from "remark-math";
import remarkGfm from "remark-gfm";
import "katex/dist/katex.min.css";
import type { PluggableList } from "unified";
import { useLinksFromLsp } from "../../hooks/useLinksFromLsp";
import {
  maskIncompleteSpecialCodeFences,
  normalizeLatexDelimiters,
  plainMarkdownParagraph,
} from "./renderUtils";
import { DialogImage } from "../DialogImage";
import { useStreamingMarkdownBlocks } from "./streamingMarkdownBlocks";
import { parseArtifactLink } from "../../utils/artifactLinks";
import { ArtifactLinkCard, ArtifactLinkChip } from "./ArtifactLink";
import {
  artifactCardFromNode,
  rehypeArtifactCards,
} from "./rehypeArtifactCards";

import { routeFromContentLink } from "../../utils/contentRoutes";
import { useConfig } from "../../hooks/useConfig";
import { ChatLinkButton } from "../ChatLinks";
import { extractLinkFromPuzzle } from "../../utils/extractLinkFromPuzzle";
import { useInternalLinkHandler } from "../../contexts/internalLinkUtils";

const InsideLink = createContext(false);
// Read by code blocks, so a reply that stops streaming keeps its rendered nodes.
const StreamingMarkdown = createContext(false);

function StreamingCodeBlock(props: ShikiCodeBlockProps) {
  const isStreaming = useContext(StreamingMarkdown);
  return <ShikiCodeBlock isStreaming={isStreaming} {...props} />;
}
const HTTP_LINK = /^https?:\/\//i;
const MAIL_LINK = /^mailto:/i;

const REMARK_PLUGINS: PluggableList = [remarkBreaks, remarkMath, remarkGfm];
const REHYPE_PLUGINS: PluggableList = [rehypeKatex, rehypeArtifactCards];
const SAFE_URL_PREFIXES = [
  "refact://",
  "http://",
  "https://",
  "mailto:",
  "data:image/",
];

function toolUrlTransform(url: string): string {
  return parseArtifactLink(url) ? url : defaultUrlTransform(url);
}

function transformMarkdownUrl(url: string): string {
  if (routeFromContentLink(url)) return url;
  const lowerUrl = url.toLowerCase();
  return SAFE_URL_PREFIXES.some((prefix) => lowerUrl.startsWith(prefix))
    ? url
    : "";
}

export type MarkdownProps = Pick<
  React.ComponentProps<typeof ReactMarkdown>,
  "children" | "allowedElements" | "unwrapDisallowed"
> &
  Pick<ShikiCodeBlockProps, "showLineNumbers" | "color" | "isStreaming"> & {
    canHaveInteractiveElements?: boolean;
    /**
     * Render validated artifact cards and chips even when other interactive
     * elements (puzzle links) are off, e.g. for collaboration replies.
     * Ignored for `inert` content.
     */
    artifacts?: boolean;
    /**
     * Untrusted text (script output): no puzzle links, images as plain
     * "alt (url)" text, artifact and diagram fences as plain code.
     */
    inert?: boolean;
    linkPolicy?: "navigate" | "display";
    wrap?: boolean;
    variant?: "chat" | "tool" | "terminal";
  } & Partial<MarkdownControls>;

const PuzzleLink: React.FC<{
  children: string;
}> = ({ children }) => {
  const { handleLinkAction } = useLinksFromLsp();
  const link = extractLinkFromPuzzle(children);

  if (!link) return children;

  return (
    <span className={styles.puzzle_link}>
      <ChatLinkButton link={link} onClick={handleLinkAction} />
    </span>
  );
};

const MaybeInteractiveElement: React.FC<{
  children?: React.ReactNode;
}> = ({ children }) => {
  const processed = React.Children.map(children, (child, index) => {
    if (typeof child === "string" && child.startsWith("🧩")) {
      const key = `puzzle-link-${index}`;
      return <PuzzleLink key={key}>{child}</PuzzleLink>;
    }
    return child;
  });

  return <p>{processed}</p>;
};

function MarkdownImage({ src, alt }: { src: string; alt: string }) {
  const linked = useContext(InsideLink);
  return linked ? (
    <img src={src} alt={alt} className={styles.image} />
  ) : (
    <DialogImage src={src} alt={alt} size="auto" />
  );
}

const MarkdownLink: React.FC<
  React.ComponentPropsWithoutRef<"a"> & {
    href?: string;
    onLinkError: (error: string | null) => void;
  }
> = ({ onLinkError, href = "", ...props }) => {
  const internalLinkContext = useInternalLinkHandler();
  const config = useConfig();
  const contentRoute = routeFromContentLink(href);
  const isInternalLink = href.startsWith("refact://") || Boolean(contentRoute);
  const isHttpLink = HTTP_LINK.test(href);
  const isMailtoLink = MAIL_LINK.test(href);
  if (!isInternalLink && !isHttpLink && !isMailtoLink && href.includes(":"))
    return <span>{props.children}</span>;

  if (isInternalLink) {
    const icon =
      contentRoute?.type === "chat"
        ? MessageSquare
        : contentRoute?.type === "task"
          ? ListChecks
          : contentRoute?.type === "file"
            ? FileText
            : null;
    return (
      <Link
        {...props}
        href={href}
        onClick={(event) => {
          if (
            config.host === "web" &&
            contentRoute &&
            (!internalLinkContext ||
              (contentRoute.type !== "chat" && contentRoute.type !== "task"))
          )
            return;
          event.preventDefault();
          onLinkError(null);
          if (!internalLinkContext) {
            onLinkError("Internal link navigation is unavailable here.");
            return;
          }
          void (async () => {
            try {
              const opened = await internalLinkContext.handleInternalLink(
                contentRoute &&
                  (contentRoute.type === "chat" || contentRoute.type === "task")
                  ? `refact://${contentRoute.type}/${contentRoute.id}${
                      contentRoute.type === "task" && contentRoute.cardId
                        ? `/card/${contentRoute.cardId}`
                        : ""
                    }`
                  : href,
              );
              if (!opened)
                onLinkError(
                  "This internal link could not be opened. The current view has been kept.",
                );
            } catch {
              onLinkError(
                "This internal link could not be opened. The current view has been kept.",
              );
            }
          })();
        }}
      >
        {icon && <Icon className={styles.linkIcon} icon={icon} size="sm" />}
        {props.children}
      </Link>
    );
  }
  return (
    <Link
      {...props}
      href={href}
      target={isHttpLink ? "_blank" : undefined}
      rel={isHttpLink ? "noopener noreferrer" : undefined}
    >
      {props.children}
      {isHttpLink && (
        <Icon icon={ArrowUpRight} size="sm" className={styles.externalIcon} />
      )}
    </Link>
  );
};

const MarkdownChunk = React.memo(function MarkdownChunk({
  children,
  components,
  streamingTail,
  interactiveParagraphs,
  urlTransform,
}: Pick<
  React.ComponentProps<typeof ReactMarkdown>,
  "children" | "components"
> & {
  streamingTail: boolean;
  interactiveParagraphs: boolean;
  urlTransform: UrlTransform;
}) {
  const plain =
    streamingTail && children ? plainMarkdownParagraph(children) : null;
  if (plain !== null) {
    return interactiveParagraphs ? (
      <MaybeInteractiveElement>{plain}</MaybeInteractiveElement>
    ) : (
      <p>{plain}</p>
    );
  }
  return (
    <ReactMarkdown
      remarkPlugins={REMARK_PLUGINS}
      rehypePlugins={REHYPE_PLUGINS}
      urlTransform={urlTransform}
      components={components}
    >
      {children}
    </ReactMarkdown>
  );
});

function TaskMark({ checked }: { checked?: boolean }) {
  return <span>{checked ? "☑" : "☐"}</span>;
}

export const MarkdownRenderer: React.FC<
  MarkdownProps & { toolOutput?: boolean }
> = ({
  children,
  allowedElements,
  unwrapDisallowed,
  canHaveInteractiveElements,
  color,
  showLineNumbers,
  wrap,
  variant = "chat",
  onCopyClick,
  isStreaming,
  inert = false,
  linkPolicy = "navigate",
  toolOutput = false,
  artifacts,
}) => {
  const urlTransform = toolOutput ? toolUrlTransform : transformMarkdownUrl;
  const [linkError, setLinkError] = useState<string | null>(null);
  const artifactsEnabled =
    !inert && (artifacts ?? canHaveInteractiveElements !== false);

  const components: Partial<Components> = useMemo(() => {
    return {
      input: inert && linkPolicy === "display" ? TaskMark : "input",
      div({ color: _color, ref: _ref, node, ...props }) {
        const card = artifactCardFromNode(node);
        if (!card) return <div {...props} />;
        const link = parseArtifactLink(card.href);
        if (!artifactsEnabled || !link) return <p>{props.children}</p>;
        return (
          <ArtifactLinkCard
            link={link}
            renderMarkdown={renderArtifactExcerpt}
            title={card.title}
          />
        );
      },
      pre: MarkdownPre,
      table: MarkdownTable,
      code({ style: _style, color: _color, ...props }) {
        return (
          <StreamingCodeBlock
            color={color}
            showLineNumbers={showLineNumbers}
            wrap={wrap}
            onCopyClick={onCopyClick}
            {...props}
            inert={inert}
          />
        );
      },
      img({ ref: _ref, node: _node, src, alt }) {
        if (inert) {
          const text = [alt, src && `(${src})`].filter(Boolean).join(" ");
          return text ? <span>{text}</span> : null;
        }
        if (!src) return alt ? <span>{alt}</span> : null;
        return toolOutput ? (
          <img className={styles.image} src={src} alt={alt ?? ""} />
        ) : (
          <MarkdownImage src={src} alt={alt ?? ""} />
        );
      },
      p({ color: _color, ref: _ref, node: _node, ...props }) {
        if (canHaveInteractiveElements && !inert) {
          return <MaybeInteractiveElement {...props} />;
        }
        return <p {...props} />;
      },
      a({ color: _color, ref: _ref, node: _node, ...props }) {
        if (linkPolicy === "display" || !props.href)
          return <span>{props.children}</span>;
        const artifact = parseArtifactLink(props.href);
        if (artifact) {
          if (!artifactsEnabled) return <span>{props.children}</span>;
          return (
            <InsideLink.Provider value>
              <ArtifactLinkChip link={artifact}>
                {props.children}
              </ArtifactLinkChip>
            </InsideLink.Provider>
          );
        }
        if (toolOutput) {
          const http = HTTP_LINK.test(props.href);
          if (!http && !MAIL_LINK.test(props.href) && props.href.includes(":"))
            return <span>{props.children}</span>;
          return (
            <a
              {...props}
              target={http ? "_blank" : undefined}
              rel={http ? "noopener noreferrer" : undefined}
            >
              {props.children}
              {http && (
                <Icon
                  icon={ArrowUpRight}
                  size="sm"
                  className={styles.externalIcon}
                />
              )}
            </a>
          );
        }
        if (inert) {
          const href = props.href;
          const external =
            /^(https?:|mailto:)/i.test(href) && !routeFromContentLink(href);
          if (!external) return <span>{props.children}</span>;
        }
        return (
          <InsideLink.Provider value>
            <MarkdownLink {...props} onLinkError={setLinkError} />
          </InsideLink.Provider>
        );
      },
    };
  }, [
    artifactsEnabled,
    toolOutput,
    canHaveInteractiveElements,
    color,
    showLineNumbers,
    wrap,
    onCopyClick,
    inert,
    linkPolicy,
  ]);
  const normalizedChildren =
    typeof children === "string"
      ? normalizeLatexDelimiters(children)
      : children;
  const renderedChildren =
    isStreaming && typeof normalizedChildren === "string"
      ? maskIncompleteSpecialCodeFences(normalizedChildren)
      : normalizedChildren;

  const source = renderedChildren ?? "";
  const className = classNames(styles.markdown, styles[`variant_${variant}`]);
  // The allowlist can filter the ReactMarkdown class wrapper itself. Keep
  // that API on the original rendering path rather than moving its wrapper.
  const { completed, offset } = useStreamingMarkdownBlocks(
    source,
    !!isStreaming && !allowedElements,
  );

  if (allowedElements) {
    return (
      <StreamingMarkdown.Provider value={!!isStreaming}>
        {linkError && <span role="alert">{linkError}</span>}
        <ReactMarkdown
          className={className}
          remarkPlugins={REMARK_PLUGINS}
          rehypePlugins={REHYPE_PLUGINS}
          urlTransform={urlTransform}
          allowedElements={allowedElements}
          unwrapDisallowed={unwrapDisallowed}
          components={components}
        >
          {source}
        </ReactMarkdown>
      </StreamingMarkdown.Provider>
    );
  }

  return (
    <StreamingMarkdown.Provider value={!!isStreaming}>
      {linkError && <span role="alert">{linkError}</span>}
      <div className={className}>
        {[...completed, source.slice(offset)].map((chunk, index) => (
          <React.Fragment key={index}>
            {index > 0 && "\n"}
            <MarkdownChunk
              components={components}
              urlTransform={urlTransform}
              streamingTail={!!isStreaming && index === completed.length}
              interactiveParagraphs={!!canHaveInteractiveElements && !inert}
            >
              {chunk}
            </MarkdownChunk>
          </React.Fragment>
        ))}
      </div>
    </StreamingMarkdown.Provider>
  );
};

export const Markdown = React.memo<MarkdownProps>(MarkdownRenderer);

function renderArtifactExcerpt(content: string): React.ReactNode {
  return (
    <Markdown canHaveInteractiveElements={false} inert variant="tool">
      {content}
    </Markdown>
  );
}
