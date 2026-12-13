import { Box, Container, Flex } from "@radix-ui/themes";
import classNames from "classnames";
import { useState, type MouseEventHandler, type ReactNode } from "react";
import { Button } from "../ui";
import { avatarArt } from "../ui/Avatar/avatarArt";
import { ChatAuthorByline } from "./ChatAuthor";
import { MessageWrapper } from "./MessageFooter";
import styles from "./ChatContent.module.css";

const MAX_PREVIEW_CHARS = 1100;
const MAX_PREVIEW_LINES = 12;

export function ExpandableMessageText({
  text,
  children,
  className,
  dir,
}: {
  text: string;
  children: ReactNode;
  className?: string;
  dir?: "auto";
}) {
  const [expandedText, setExpandedText] = useState<string | null>(null);
  const expanded = expandedText === text;
  const long =
    text.length > MAX_PREVIEW_CHARS ||
    text.split(/\r\n|\r|\n/u).length > MAX_PREVIEW_LINES;
  return (
    <>
      <div
        dir={dir}
        className={classNames(
          styles.userInputText,
          className,
          long && !expanded && styles.userInputTextCollapsed,
        )}
      >
        {children}
      </div>
      {long && (
        <Button
          aria-expanded={expanded}
          className={styles.userInputExpandButton}
          size="sm"
          type="button"
          variant="ghost"
          onClick={(event) => {
            event.stopPropagation();
            setExpandedText(expanded ? null : text);
          }}
        >
          {expanded ? "Show less" : "Show more"}
        </Button>
      )}
    </>
  );
}

export function UserMessageLayout({
  author,
  children,
  onEdit,
  editing,
  footer,
}: {
  author?: { name: string; atMs?: number };
  children: ReactNode;
  onEdit?: MouseEventHandler;
  editing?: boolean;
  footer?: ReactNode;
}) {
  return (
    <MessageWrapper>
      <Container pt="1" className={styles.readingWidth}>
        <Flex justify="end">
          <Box
            className={styles.userInput}
            data-author-tone={
              author ? avatarArt(author.name, "person").background : undefined
            }
            data-editable={onEdit ? true : undefined}
            data-editing={editing ? true : undefined}
            onClick={onEdit}
          >
            {author && (
              <ChatAuthorByline
                {...author}
                kind="person"
                className={styles.userAuthor}
              />
            )}
            {children}
          </Box>
        </Flex>
        {footer && <Flex justify="end">{footer}</Flex>}
      </Container>
    </MessageWrapper>
  );
}

export function AssistantProse({ children }: { children: ReactNode }) {
  return (
    <Box py="2" className={styles.readingWidth}>
      {children}
    </Box>
  );
}
