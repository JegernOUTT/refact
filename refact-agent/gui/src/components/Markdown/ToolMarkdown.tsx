import { MarkdownRenderer, type MarkdownProps } from "./Markdown";

export type ToolMarkdownProps = Pick<
  MarkdownProps,
  "children" | "allowedElements" | "unwrapDisallowed" | "variant" | "color"
>;

export function ToolMarkdown({
  variant = "tool",
  ...props
}: ToolMarkdownProps) {
  return <MarkdownRenderer {...props} variant={variant} toolOutput />;
}
