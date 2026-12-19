import type { ReactNode } from "react";
import ReactMarkdown, {
  type Components,
  type ExtraProps,
} from "react-markdown";
import remarkBreaks from "remark-breaks";
import remarkGfm from "remark-gfm";
import classNames from "classnames";
import { MarkdownTable } from "../../components/Markdown/MarkdownTable";
import { MermaidBlock } from "../../components/Markdown/MermaidBlock";
import {
  MarkdownPre,
  ShikiCodeBlock,
} from "../../components/Markdown/ShikiCodeBlock";
import markdownStyles from "../../components/Markdown/Markdown.module.css";
import {
  fenceMachinePayloads,
  remarkReportDiagrams,
  REPORT_DIAGRAM_PROPERTY,
} from "./BuddyArtifactBodyText";
import { humanizeBuddyKey } from "./ui";
import styles from "./BuddyArtifactBody.module.css";

const plugins = [remarkGfm, remarkBreaks, remarkReportDiagrams];

const MACHINE_HEADING = /^[a-z0-9]+(?:_[a-z0-9]+)+$/;

function reportHeading(className: string) {
  return function ReportHeading({ children }: { children?: ReactNode }) {
    return (
      <h4 className={classNames(styles.heading, className)}>
        {typeof children === "string" && MACHINE_HEADING.test(children.trim())
          ? humanizeBuddyKey(children)
          : children}
      </h4>
    );
  };
}

const sectionHeading = reportHeading(styles.section);
const subsectionHeading = reportHeading(styles.subsection);
const minorHeading = reportHeading(styles.minor);

type CodeProps = ExtraProps & { className?: string; children?: ReactNode };

function ReportCodeOrDiagram({ node, className, children }: CodeProps) {
  if (node?.properties[REPORT_DIAGRAM_PROPERTY] === "draw")
    return (
      <MermaidBlock
        code={String(children ?? "").replace(/\n$/, "")}
        reportErrors={false}
        inert
      />
    );
  return (
    <ShikiCodeBlock className={className} wrap inert>
      {children}
    </ShikiCodeBlock>
  );
}

const components: Components = {
  a: ({ children }) => <span className={styles.inertLink}>{children}</span>,
  h1: sectionHeading,
  h2: sectionHeading,
  h3: subsectionHeading,
  h4: minorHeading,
  h5: minorHeading,
  h6: minorHeading,
  pre: MarkdownPre,
  code: ReportCodeOrDiagram,
  img: ({ alt }) => (
    <span>{alt ? `Image omitted: ${alt}` : "Image omitted"}</span>
  ),
  input: ({ checked }) => (
    <span className={styles.taskMark}>{checked ? "☑" : "☐"}</span>
  ),
  table: MarkdownTable,
};

/**
 * Renders a saved report like an assistant answer in chat. Reports can quote untrusted
 * project text, so links stay inert, images are omitted, HTML and SVG stay code, and only
 * Mermaid diagrams that cannot reach the network are drawn, with their links removed.
 */
export function BuddyArtifactBody({ body }: { body: string }) {
  return (
    <div
      className={classNames(
        markdownStyles.markdown,
        markdownStyles.variant_chat,
        styles.body,
      )}
    >
      <ReactMarkdown remarkPlugins={plugins} skipHtml components={components}>
        {fenceMachinePayloads(body)}
      </ReactMarkdown>
    </div>
  );
}
