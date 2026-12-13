import { Box, Container, Flex } from "@radix-ui/themes";
import classNames from "classnames";
import {
  useRef,
  useState,
  type MouseEventHandler,
  type ReactNode,
} from "react";
import { Button } from "../ui";
import { avatarArt } from "../ui/Avatar/avatarArt";
import { ChatAuthorByline } from "./ChatAuthor";
import { MessageWrapper } from "./MessageFooter";
import { useChatScrollAnchor } from "./useChatScrollAnchor";
import styles from "./ChatContent.module.css";
import authorStyles from "./ChatAuthor.module.css";

const MAX_PREVIEW_CHARS = 1100;
const MAX_PREVIEW_LINES = 12;

export function ExpandableMessageText({
  text,
  children,
  preview,
  className,
  dir,
}: {
  text: string;
  children: ReactNode;
  preview?: ReactNode;
  className?: string;
  dir?: "auto";
}) {
  const [expandedText, setExpandedText] = useState<string | null>(null);
  const expanded = expandedText === text;
  const body = useRef<HTMLDivElement>(null);
  const preserveScrollAnchor = useChatScrollAnchor();
  const long =
    text.length > MAX_PREVIEW_CHARS ||
    text.split(/\r\n|\r|\n/u).length > MAX_PREVIEW_LINES;
  const bounded = long && !expanded && preview != null;
  return (
    <>
      <div
        ref={body}
        data-user-message-text=""
        dir={dir}
        className={classNames(
          styles.userInputText,
          className,
          long && !expanded && styles.userInputTextCollapsed,
        )}
      >
        {bounded ? preview : children}
      </div>
      {long && (
        <Button
          aria-expanded={expanded}
          data-message-preview={
            expanded ? undefined : bounded ? "bounded" : "clipped"
          }
          className={styles.userInputExpandButton}
          size="sm"
          type="button"
          variant="ghost"
          onClick={(event) => {
            event.stopPropagation();
            // Expanding moves the button to the end of a potentially huge row.
            // Hold the start of the preview instead, then the button on collapse.
            preserveScrollAnchor(
              () => setExpandedText(expanded ? null : text),
              {
                trigger: expanded ? event.currentTarget : body.current,
              },
            );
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
            data-user-message=""
            data-author-tone={
              author ? avatarArt(author.name, "person").background : undefined
            }
            data-editable={onEdit ? true : undefined}
            data-editing={editing ? true : undefined}
            onClick={onEdit}
          >
            {author ? (
              <>
                <div
                  className={classNames(
                    styles.userAuthor,
                    authorStyles.userByline,
                  )}
                >
                  <ChatAuthorByline {...author} kind="person" />
                  {footer}
                </div>
                {children}
              </>
            ) : (
              <div className={authorStyles.legacyUser}>
                <div className={authorStyles.legacyBody}>{children}</div>
                {footer}
              </div>
            )}
          </Box>
        </Flex>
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
