import React, { Key, useMemo, useState } from "react";
import ReactMarkdown, { Components } from "react-markdown";
import remarkBreaks from "remark-breaks";
import classNames from "classnames";
import styles from "./Markdown.module.css";
import {
  ShikiCodeBlock,
  type ShikiCodeBlockProps,
  type MarkdownControls,
} from "./ShikiCodeBlock";
import { Link } from "../Link";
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

const REMARK_PLUGINS: PluggableList = [remarkBreaks, remarkMath, remarkGfm];
const REHYPE_PLUGINS: PluggableList = [rehypeKatex, rehypeArtifactCards];
const SAFE_URL_PREFIXES = [
  "refact://",
  "http://",
  "https://",
  "mailto:",
  "data:image/",
];

function transformMarkdownUrl(url: string): string {
  if (routeFromContentLink(url)) return url;
  const lowerUrl = url.toLowerCase();
  return SAFE_URL_PREFIXES.some((prefix) => lowerUrl.startsWith(prefix))
    ? url
    : "";
}

import { routeFromContentLink } from "../../utils/contentRoutes";
import { useConfig } from "../../hooks/useConfig";
import { ChatLinkButton } from "../ChatLinks";
import { extractLinkFromPuzzle } from "../../utils/extractLinkFromPuzzle";
import { useInternalLinkHandler } from "../../contexts/internalLinkUtils";

export type MarkdownProps = Pick<
  React.ComponentProps<typeof ReactMarkdown>,
  "children" | "allowedElements" | "unwrapDisallowed"
> &
  Pick<ShikiCodeBlockProps, "showLineNumbers" | "color" | "isStreaming"> & {
    canHaveInteractiveElements?: boolean;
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
    <div className={styles.puzzle_link}>
      <ChatLinkButton link={link} onClick={handleLinkAction} />
    </div>
  );
};

const MaybeInteractiveElement: React.FC<{
  key?: Key | null;
  children?: React.ReactNode;
}> = ({ children }) => {
  const processed = React.Children.map(children, (child, index) => {
    if (typeof child === "string" && child.startsWith("🧩")) {
      const key = `puzzle-link-${index}`;
      return <PuzzleLink key={key}>{child}</PuzzleLink>;
    }
    return child;
  });

  return <div className={styles.maybe_pin}>{processed}</div>;
};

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
  const isHttpLink = href.startsWith("http://") || href.startsWith("https://");
  const isMailtoLink = href.startsWith("mailto:");
  if (!isInternalLink && !isHttpLink && !isMailtoLink && href.includes(":"))
    return <span>{props.children}</span>;

  if (isInternalLink) {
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
      />
    );
  }
  return (
    <Link
      {...props}
      href={href}
      target={isHttpLink ? "_blank" : undefined}
      rel={isHttpLink ? "noopener noreferrer" : undefined}
    />
  );
};

const MarkdownChunk = React.memo(function MarkdownChunk({
  children,
  components,
  streamingTail,
  interactiveParagraphs,
}: Pick<
  React.ComponentProps<typeof ReactMarkdown>,
  "children" | "components"
> & {
  streamingTail: boolean;
  interactiveParagraphs: boolean;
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
      urlTransform={transformMarkdownUrl}
      components={components}
    >
      {children}
    </ReactMarkdown>
  );
});

function TaskMark({ checked }: { checked?: boolean }) {
  return <span>{checked ? "☑" : "☐"}</span>;
}

const _Markdown: React.FC<MarkdownProps> = ({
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
}) => {
  const [linkError, setLinkError] = useState<string | null>(null);
  const artifactsEnabled = !inert && canHaveInteractiveElements !== false;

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
      ol(props) {
        return (
          <ol {...props} className={classNames(styles.list, props.className)} />
        );
      },
      ul(props) {
        return (
          <ul {...props} className={classNames(styles.list, props.className)} />
        );
      },
      li({ color: _color, ref: _ref, node: _node, ...props }) {
        return (
          <li
            {...props}
            className={classNames(styles.list_item, props.className)}
          />
        );
      },
      code({ style: _style, color: _color, ...props }) {
        return (
          <ShikiCodeBlock
            color={color}
            showLineNumbers={showLineNumbers}
            wrap={wrap}
            onCopyClick={onCopyClick}
            isStreaming={isStreaming}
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
        return <DialogImage src={src} alt={alt ?? ""} size="auto" />;
      },
      p({ color: _color, ref: _ref, node: _node, ...props }) {
        if (canHaveInteractiveElements && !inert) {
          return <MaybeInteractiveElement {...props} />;
        }
        return <p {...props} />;
      },
      h1({ color: _color, ref: _ref, node: _node, ...props }) {
        return <h1 {...props} />;
      },
      h2({ color: _color, ref: _ref, node: _node, ...props }) {
        return <h2 {...props} />;
      },
      h3({ color: _color, ref: _ref, node: _node, ...props }) {
        return <h3 {...props} />;
      },
      h4({ color: _color, ref: _ref, node: _node, ...props }) {
        return <h4 {...props} />;
      },
      h5({ color: _color, ref: _ref, node: _node, ...props }) {
        return <h5 {...props} />;
      },
      h6({ color: _color, ref: _ref, node: _node, ...props }) {
        return <h6 {...props} />;
      },
      blockquote({ color: _color, ref: _ref, node: _node, ...props }) {
        return <blockquote {...props} />;
      },
      em({ color: _color, ref: _ref, node: _node, ...props }) {
        return <em {...props} />;
      },
      kbd({ color: _color, ref: _ref, node: _node, ...props }) {
        return <kbd {...props} />;
      },
      a({ color: _color, ref: _ref, node: _node, ...props }) {
        if (linkPolicy === "display") return <span>{props.children}</span>;
        const artifact = parseArtifactLink(props.href);
        if (artifact) {
          if (!artifactsEnabled) return <span>{props.children}</span>;
          return (
            <ArtifactLinkChip link={artifact}>
              {props.children}
            </ArtifactLinkChip>
          );
        }
        if (inert) {
          const href = props.href ?? "";
          const external =
            /^(https?:|mailto:)/i.test(href) && !routeFromContentLink(href);
          if (!external) return <span>{props.children}</span>;
        }
        return <MarkdownLink {...props} onLinkError={setLinkError} />;
      },
      q({ color: _color, ref: _ref, node: _node, ...props }) {
        return <q {...props} />;
      },
      strong({ color: _color, ref: _ref, node: _node, ...props }) {
        return <strong {...props} />;
      },
      b({ color: _color, ref: _ref, node: _node, ...props }) {
        return (
          <span
            {...props}
            className={classNames(styles.bold, props.className)}
          />
        );
      },
      i({ color: _color, ref: _ref, node: _node, ...props }) {
        return <em {...props} />;
      },
      table({ color: _color, ref: _ref, node: _node, ...props }) {
        return (
          <div className={styles.tableScroll}>
            <table
              {...props}
              className={classNames(styles.table, props.className)}
            />
          </div>
        );
      },
      tbody({ color: _color, ref: _ref, node: _node, ...props }) {
        return <tbody {...props} />;
      },
      thead({ color: _color, ref: _ref, node: _node, ...props }) {
        return <thead {...props} />;
      },
      tr({ color: _color, ref: _ref, node: _node, ...props }) {
        return <tr {...props} />;
      },
      th({ color: _color, ref: _ref, node: _node, ...props }) {
        return <th {...props} />;
      },
      td({ color: _color, ref: _ref, node: _node, width: _width, ...props }) {
        return <td {...props} />;
      },
    };
  }, [
    artifactsEnabled,
    canHaveInteractiveElements,
    color,
    showLineNumbers,
    wrap,
    onCopyClick,
    isStreaming,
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
  // The allowlist can filter the ReactMarkdown class wrapper itself. Keep
  // that API on the original rendering path rather than moving its wrapper.
  const { completed, offset } = useStreamingMarkdownBlocks(
    source,
    !!isStreaming && !allowedElements,
  );

  if (allowedElements) {
    return (
      <>
        {linkError && <span role="alert">{linkError}</span>}
        <ReactMarkdown
          className={classNames(styles.markdown, styles[`variant_${variant}`])}
          remarkPlugins={REMARK_PLUGINS}
          rehypePlugins={REHYPE_PLUGINS}
          urlTransform={transformMarkdownUrl}
          allowedElements={allowedElements}
          unwrapDisallowed={unwrapDisallowed}
          components={components}
        >
          {source}
        </ReactMarkdown>
      </>
    );
  }

  return (
    <>
      {linkError && <span role="alert">{linkError}</span>}
      <div
        className={classNames(styles.markdown, styles[`variant_${variant}`])}
      >
        {[...completed, source.slice(offset)].map((chunk, index) => (
          <React.Fragment key={index}>
            {index > 0 && "\n"}
            <MarkdownChunk
              components={components}
              streamingTail={!!isStreaming && index === completed.length}
              interactiveParagraphs={!!canHaveInteractiveElements && !inert}
            >
              {chunk}
            </MarkdownChunk>
          </React.Fragment>
        ))}
      </div>
    </>
  );
};

export const Markdown = React.memo(_Markdown);

function renderArtifactExcerpt(content: string): React.ReactNode {
  return (
    <Markdown canHaveInteractiveElements={false} inert variant="tool">
      {content}
    </Markdown>
  );
}
