import { Box, Container, Flex } from "@radix-ui/themes";
import { useCopyToClipboard } from "../../hooks/useCopyToClipboard";
import React, { useCallback, useEffect, useMemo, useState } from "react";
import type { UserMessage } from "../../services/refact";
import { DialogImage } from "../DialogImage";
import { buildImageDataUrl } from "../../utils/imageDataUrl";
import { Markdown } from "../Markdown";
import { Button } from "../ui";
import styles from "./ChatContent.module.css";
import { Reveal } from "../Reveal";
import { MessageFooter, MessageWrapper } from "./MessageFooter";

export type UserInputProps = {
  children: UserMessage["content"];
  bodyContent?: React.ReactNode;
  messageId?: string;
  onEdit?: (messageId: string) => void;
  editing?: boolean;
  onBranch?: (messageId: string) => void;
  onDelete?: (messageId: string) => void;
};

const LONG_USER_MESSAGE_MIN_CHARS = 1100;
const LONG_USER_MESSAGE_MIN_LINES = 12;

const _UserInput: React.FC<UserInputProps> = ({
  messageId,
  children,
  bodyContent,
  onEdit,
  editing,
  onBranch,
  onDelete,
}) => {
  const copyToClipboard = useCopyToClipboard();

  const [expanded, setExpanded] = useState(false);

  const handleCopy = useCallback(() => {
    const text =
      typeof children === "string"
        ? children
        : children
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
    copyToClipboard(text);
  }, [children, copyToClipboard]);

  const editMessage = useCallback(() => {
    if (messageId) onEdit?.(messageId);
  }, [messageId, onEdit]);
  const editable = !!onEdit && !!messageId;

  const handleEditClick = (event: React.MouseEvent) => {
    if (!(event.target instanceof Element)) return;
    if (event.target.closest('a, code, pre, button, input, [role="button"]'))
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

  const isCompressed = useMemo(() => {
    if (typeof children !== "string") return false;
    return children.startsWith("🗜️ ");
  }, [children]);

  const shouldClamp = useMemo(() => {
    if (isCompressed) return false;
    const lineCount = textContent.split(/\r\n|\r|\n/u).length;
    return (
      textContent.length > LONG_USER_MESSAGE_MIN_CHARS ||
      lineCount > LONG_USER_MESSAGE_MIN_LINES
    );
  }, [isCompressed, textContent]);

  useEffect(() => {
    if (!shouldClamp) setExpanded(false);
  }, [shouldClamp, textContent]);

  const handleExpandClick = useCallback(
    (event: React.MouseEvent<HTMLButtonElement>) => {
      event.stopPropagation();
      setExpanded((value) => !value);
    },
    [],
  );

  return (
    <MessageWrapper>
      <Container pt="1">
        <Flex justify="end">
          <Box
            className={styles.userInput}
            data-editable={editable || undefined}
            data-editing={editing ? true : undefined}
            onClick={editable ? handleEditClick : undefined}
          >
            {bodyContent !== undefined ? (
              bodyContent
            ) : isCompressed ? (
              <Reveal defaultOpen={false}>
                <Markdown canHaveInteractiveElements={false}>
                  {textContent}
                </Markdown>
              </Reveal>
            ) : (
              <>
                {textContent && (
                  <div
                    className={[
                      styles.userInputText,
                      shouldClamp && !expanded
                        ? styles.userInputTextCollapsed
                        : "",
                    ]
                      .filter(Boolean)
                      .join(" ")}
                  >
                    <Markdown canHaveInteractiveElements={true}>
                      {textContent}
                    </Markdown>
                  </div>
                )}
                {shouldClamp && (
                  <Button
                    aria-expanded={expanded}
                    className={styles.userInputExpandButton}
                    size="sm"
                    type="button"
                    variant="ghost"
                    onClick={handleExpandClick}
                  >
                    {expanded ? "Show less" : "Show more"}
                  </Button>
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
          </Box>
        </Flex>
        <Flex justify="end">
          <MessageFooter
            messageId={messageId}
            onCopy={handleCopy}
            onEdit={editable ? editMessage : undefined}
            onBranch={onBranch}
            onDelete={onDelete}
          />
        </Flex>
      </Container>
    </MessageWrapper>
  );
};

export const UserInput = React.memo(_UserInput);
