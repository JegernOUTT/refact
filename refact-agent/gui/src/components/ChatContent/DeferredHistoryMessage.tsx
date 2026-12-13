import { useEffect, useState, type ReactNode } from "react";
import { Flex, Text } from "@radix-ui/themes";
import { useStore } from "react-redux";
import type { AppStore } from "../../app/store";
import { normalizeMessage } from "../../features/Chat/Thread/reducer";
import { selectChatHistoryById } from "../../features/Chat/Thread/selectors";
import { sameSettingsConnection } from "../../features/Chat/Thread/versionedSettings";
import { useAppSelector } from "../../hooks/useAppSelector";
import { fetchChatMessageDetail } from "../../services/refact/chatMessageDetail";
import type { ChatMessage } from "../../services/refact/types";
import { SourceCode } from "../Markdown/Pre";
import { Button } from "../ui";
import { buildDisplayItems, type DisplayItem } from "./ChatContentDisplayItems";

const useAppStore = useStore.withTypes<AppStore>();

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
  const store = useAppStore();
  const history = useAppSelector((root) => selectChatHistoryById(root, chatId));
  const revision = history?.revision;
  const index = (history?.start ?? 0) + messageIndex;
  const positional = message.deferred_history_row === true;
  const [detail, setDetail] = useState<{
    row: ChatMessage;
    revision: string | undefined;
    value: ChatMessage;
  }>();
  const [error, setError] = useState<string>();
  const [attempt, setAttempt] = useState(0);
  const loaded =
    detail?.row === message && detail.revision === revision
      ? detail.value
      : undefined;
  useEffect(() => {
    setDetail(undefined);
    setError(undefined);
    const target = positional
      ? revision
        ? { index, revision }
        : undefined
      : message.message_id;
    if (!target) {
      setError("Message details are unavailable.");
      return;
    }
    const request = new AbortController();
    const initialState = store.getState();
    const current = () => {
      const latest = store.getState();
      return (
        !request.signal.aborted &&
        sameSettingsConnection(initialState, latest) &&
        selectChatHistoryById(latest, chatId)?.revision === revision
      );
    };
    void fetchChatMessageDetail(initialState, chatId, target, request.signal)
      .then((value) => {
        if (!current()) return;
        if (
          value.deferred_output === true ||
          value.deferred_history_row === true ||
          (!positional && value.role !== message.role)
        )
          throw new Error("The engine returned the wrong message details.");
        setDetail({
          row: message,
          revision,
          value: normalizeMessage(value),
        });
      })
      .catch((cause: unknown) => {
        if (current())
          setError(
            cause instanceof Error
              ? cause.message
              : "Could not load message details.",
          );
      });
    return () => request.abort();
  }, [attempt, chatId, index, message, positional, revision, store]);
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
          <Button
            variant="soft"
            onClick={() => setAttempt((count) => count + 1)}
          >
            Retry
          </Button>
        </>
      ) : null}
    </Flex>
  );
}
