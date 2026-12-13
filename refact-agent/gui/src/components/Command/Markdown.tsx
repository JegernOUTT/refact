import React from "react";
import ReactMarkdown, {
  defaultUrlTransform,
  type UrlTransform,
} from "react-markdown";
import styles from "./Command.module.css";
import markdownStyles from "../Markdown/Markdown.module.css";
import classNames from "classnames";
import { MarkdownPre, ShikiCodeBlock } from "../Markdown/ShikiCodeBlock";

const dataUrlPattern =
  /^data:image\/(png|jpeg|gif|bmp|webp);base64,[A-Za-z0-9+/]+={0,2}$/;

const urlTransform: UrlTransform = (value) => {
  if (dataUrlPattern.test(value)) {
    return value;
  }
  return defaultUrlTransform(value);
};

export type MarkdownProps = {
  children: string;
  className?: string;
  isInsideScrollArea?: boolean;
  variant?: "chat" | "tool" | "terminal";
};

export const Markdown: React.FC<MarkdownProps> = ({
  children,
  className,
  isInsideScrollArea,
  variant = "terminal",
}) => {
  return (
    <ReactMarkdown
      urlTransform={urlTransform}
      className={classNames(
        markdownStyles.markdown,
        markdownStyles[`variant_${variant}`],
        className,
        {
          [styles.isInsideScrollArea]: isInsideScrollArea,
        },
      )}
      components={{
        code({ color: _color, ref: _ref, node: _node, ...props }) {
          return <ShikiCodeBlock {...props} />;
        },
        pre: MarkdownPre,
        img({ color: _color, ref: _ref, node: _node, ...props }) {
          return <img {...props} className={markdownStyles.image} />;
        },
      }}
    >
      {children}
    </ReactMarkdown>
  );
};

export type CommandMarkdownProps = MarkdownProps;
export const CommandMarkdown: React.FC<CommandMarkdownProps> = (props) => (
  <Markdown {...props} />
);
