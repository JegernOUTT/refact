import type { ReactNode } from "react";
import { Flex, Text } from "@radix-ui/themes";
import type { ChatMessage } from "../../services/refact/types";
import { SourceCode } from "../Markdown/Pre";
import { Button } from "../ui";
import { buildDisplayItems, type DisplayItem } from "./ChatContentDisplayItems";

import { useDeferredDetail } from "./useDeferredChatMessages";

export function DeferredHistoryMessage({
  chatId,
  message,
  messageIndex,
  render,
  renderRaw,
}: {
  chatId: string;
  message: ChatMessage;
  messageIndex: number;
  render: (item: DisplayItem) => ReactNode;
  renderRaw?: (message: ChatMessage) => ReactNode;
}) {
  const {
    value: loaded,
    error,
    retry,
  } = useDeferredDetail(chatId, message, message.role, messageIndex);
  if (!loaded && !error) {
    return (
      <Flex
        aria-busy="true"
        align="center"
        minHeight="calc(var(--rf-transcript-row-h) + 2 * var(--rf-row-pad))"
      >
        <Text size="1" color="gray">
          Loading message…
        </Text>
      </Flex>
    );
  }
  if (loaded && renderRaw) return renderRaw(loaded);
  const items = loaded ? buildDisplayItems([loaded], false) : [];
  return (
    <Flex direction="column" gap="2" align={loaded ? "stretch" : "start"}>
      {loaded ? (
        <>
          {items.length > 0 ? (
            items.map((item) => <div key={item.key}>{render(item)}</div>)
          ) : (
            <SourceCode
              code={
                typeof loaded.content === "string"
                  ? loaded.content
                  : JSON.stringify(loaded, null, 2)
              }
            />
          )}
        </>
      ) : error ? (
        <>
          <Text role="alert" size="2">
            {error}
          </Text>
          <Button variant="soft" onClick={retry}>
            Retry
          </Button>
        </>
      ) : null}
    </Flex>
  );
}
