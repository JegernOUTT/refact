import { Flex } from "@radix-ui/themes";
import { useCopyToClipboard } from "../../hooks/useCopyToClipboard";
import React, { useCallback, useMemo } from "react";
import type { UserMessage } from "../../services/refact";
import {
  decodeChatAttachment,
  isMessageAuthor,
} from "../../services/refact/types";
import { ChatAttachmentCard } from "./ChatAttachmentCard";
import { DialogImage } from "../DialogImage";
import { buildImageDataUrl } from "../../utils/imageDataUrl";
import { Markdown } from "../Markdown";
import { useStreamingMarkdownBlocks } from "../Markdown/streamingMarkdownBlocks";
import { Reveal } from "../Reveal";
import { MessageFooter } from "./MessageFooter";
import { ExpandableMessageText, UserMessageLayout } from "./MessageLayout";

const DEFER_MARKDOWN_AFTER = 16 * 1024;
const PREVIEW_CHARS = 3072;

function LargeUserPreview({ text }: { text: string }) {
  // Parse only a short prefix. Reuse the streaming parser's block boundaries
  // so a cut through a link or fence never becomes interactive Markdown.
  const prefix = text.slice(0, PREVIEW_CHARS).replace(/[\uD800-\uDBFF]$/u, "");
  const { offset } = useStreamingMarkdownBlocks(prefix, true);
  if (!offset) return <span>{prefix}</span>;
  return (
    <Markdown inert linkPolicy="display">
      {prefix.slice(0, offset)}
    </Markdown>
  );
}

export type UserInputProps = {
  children: UserMessage["content"];
  chatId?: string;
  author?: UserMessage["author"];
  bodyContent?: React.ReactNode;
  messageId?: string;
  onEdit?: (messageId: string) => void;
  editing?: boolean;
  onBranch?: (messageId: string) => void;
  onDelete?: (messageId: string) => void;
};

const _UserInput: React.FC<UserInputProps> = ({
  messageId,
  chatId,
  author,
  children,
  bodyContent,
  onEdit,
  editing,
  onBranch,
  onDelete,
}) => {
  const copyToClipboard = useCopyToClipboard();

  const editMessage = useCallback(() => {
    if (messageId) onEdit?.(messageId);
  }, [messageId, onEdit]);
  const editable = !!onEdit && !!messageId;

  const handleEditClick = (event: React.MouseEvent) => {
    if (
      !(event.target instanceof Element) ||
      !event.currentTarget.contains(event.target)
    )
      return;
    if (
      event.target.closest(
        'a, code, pre, button, input, [role="button"], [data-message-author], [data-message-footer]',
      )
    )
      return;
    if (window.getSelection()?.toString()) return;
    editMessage();
  };

  // Extract text content for rendering
  const textContent = useMemo(() => {
    if (typeof children === "string") return children;
    return children
      .filter((c) => {
        if ("type" in c && c.type === "text") return true;
        if ("m_type" in c && c.m_type === "text") return true;
        return false;
      })
      .map((c) => {
        if ("text" in c) return c.text;
        if ("m_content" in c) return String(c.m_content);
        return "";
      })
      .filter(Boolean)
      .join("\n");
  }, [children]);

  const handleCopy = useCallback(() => {
    copyToClipboard(textContent);
  }, [copyToClipboard, textContent]);

  // Extract images for rendering
  const images = useMemo(() => {
    if (typeof children === "string") return [];
    return children.filter((c) => {
      if ("type" in c && c.type === "image_url") return true;
      if ("m_type" in c)
        return buildImageDataUrl(c.m_type, c.m_content) !== null;
      return false;
    });
  }, [children]);

  const attachments = useMemo(
    () =>
      typeof children === "string"
        ? []
        : children
            .filter((part) => "m_type" in part && part.m_type === "attachment")
            .map(decodeChatAttachment),
    [children],
  );

  const isCompressed = useMemo(() => {
    if (typeof children !== "string") return false;
    return children.startsWith("🗜️ ");
  }, [children]);

  return (
    <UserMessageLayout
      author={
        isMessageAuthor(author)
          ? { name: author.name, atMs: author.at_ms }
          : undefined
      }
      editing={editing}
      onEdit={editable ? handleEditClick : undefined}
      footer={
        <MessageFooter
          messageId={messageId}
          onCopy={textContent.trim() ? handleCopy : undefined}
          onEdit={editable ? editMessage : undefined}
          onBranch={onBranch}
          onDelete={onDelete}
        />
      }
    >
      {bodyContent !== undefined ? (
        bodyContent
      ) : isCompressed ? (
        <Reveal defaultOpen={false}>
          <Markdown canHaveInteractiveElements={false}>{textContent}</Markdown>
        </Reveal>
      ) : (
        <>
          {textContent && (
            <ExpandableMessageText
              text={textContent}
              preview={
                textContent.length > DEFER_MARKDOWN_AFTER ? (
                  <LargeUserPreview text={textContent} />
                ) : undefined
              }
            >
              <Markdown canHaveInteractiveElements={true}>
                {textContent}
              </Markdown>
            </ExpandableMessageText>
          )}
          {attachments.length > 0 && (
            <Flex
              gap="1"
              wrap="wrap"
              mt={textContent ? "2" : "0"}
              maxWidth="100%"
            >
              {attachments.map((file, i) =>
                file && chatId ? (
                  <ChatAttachmentCard
                    key={`${chatId}:${file.path}:${i}`}
                    chatId={chatId}
                    attachment={file}
                    transcript
                  />
                ) : (
                  <span key={i}>Attachment unavailable</span>
                ),
              )}
            </Flex>
          )}
          {images.length > 0 && (
            <Flex
              gap="2"
              wrap="wrap"
              mt={textContent ? "2" : "0"}
              onClick={(e) => e.stopPropagation()}
            >
              {images.map((image, index) => {
                if ("type" in image && image.type === "image_url") {
                  return (
                    <DialogImage
                      key={`img-${index}`}
                      src={image.image_url.url}
                    />
                  );
                }
                if (!("m_type" in image)) return null;
                const content = buildImageDataUrl(
                  image.m_type,
                  image.m_content,
                );
                return content ? (
                  <DialogImage key={`img-${index}`} src={content} />
                ) : null;
              })}
            </Flex>
          )}
        </>
      )}
    </UserMessageLayout>
  );
};

export const UserInput = React.memo(_UserInput);
