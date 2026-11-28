import { useEffect, useRef, useState, type ReactNode } from "react";
import { Flex, Text } from "@radix-ui/themes";
import { useStore } from "react-redux";
import type { AppStore } from "../../app/store";
import { normalizeMessage } from "../../features/Chat/Thread/reducer";
import { selectChatHistoryById } from "../../features/Chat/Thread/selectors";
import { sameSettingsConnection } from "../../features/Chat/Thread/versionedSettings";
import { useAppSelector } from "../../hooks/useAppSelector";
import { fetchChatMessageDetail } from "../../services/refact/chatMessageDetail";
import type { ChatMessage } from "../../services/refact/types";
import { Button } from "../ui";
import { buildDisplayItems, type DisplayItem } from "./ChatContentDisplayItems";

const useAppStore = useStore.withTypes<AppStore>();

export function DeferredHistoryMessage({
  chatId,
  message,
  messageIndex,
  render,
}: {
  chatId: string;
  message: ChatMessage;
  messageIndex: number;
  render: (item: DisplayItem) => ReactNode;
}) {
  const store = useAppStore();
  const history = useAppSelector((root) => selectChatHistoryById(root, chatId));
  const revision = history?.revision;
  const index = (history?.start ?? 0) + messageIndex;
  const positional = message.deferred_history_row === true;
  const target = positional
    ? revision
      ? { index, revision }
      : undefined
    : message.message_id;
  const controller = useRef<AbortController>();
  const [detail, setDetail] = useState<{
    row: ChatMessage;
    revision: string | undefined;
    value: ChatMessage;
  }>();
  const [error, setError] = useState<string>();
  const [loading, setLoading] = useState(false);
  const loaded =
    detail?.row === message && detail.revision === revision
      ? detail.value
      : undefined;
  useEffect(() => {
    setDetail(undefined);
    setError(undefined);
    setLoading(false);
    return () => {
      controller.current?.abort();
      controller.current = undefined;
    };
  }, [chatId, message, revision, index]);

  const load = async () => {
    if (!target || controller.current) return;
    setError(undefined);
    setLoading(true);
    const request = new AbortController();
    controller.current = request;
    const initialState = store.getState();
    const current = () => {
      const latest = store.getState();
      return (
        !request.signal.aborted &&
        sameSettingsConnection(initialState, latest) &&
        selectChatHistoryById(latest, chatId)?.revision === revision
      );
    };
    try {
      const value = await fetchChatMessageDetail(
        initialState,
        chatId,
        target,
        request.signal,
      );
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
    } catch (cause) {
      if (current())
        setError(
          cause instanceof Error
            ? cause.message
            : "Could not load message details.",
        );
    } finally {
      if (controller.current === request) {
        controller.current = undefined;
        setLoading(false);
      }
    }
  };
  const items = loaded ? buildDisplayItems([loaded], false) : [];
  return (
    <Flex direction="column" gap="2" align="start">
      {error && (
        <Text role="alert" size="2">
          {error}
        </Text>
      )}
      {loaded ? (
        <>
          <Button variant="soft" onClick={() => setDetail(undefined)}>
            Unload message details
          </Button>
          {items.length > 0 ? (
            items.map((item) => <div key={item.key}>{render(item)}</div>)
          ) : (
            <pre>
              {typeof loaded.content === "string"
                ? loaded.content
                : JSON.stringify(loaded, null, 2)}
            </pre>
          )}
        </>
      ) : (
        <Button
          variant="soft"
          loading={loading}
          disabled={!target}
          onClick={() => void load()}
        >
          {positional
            ? "Load original message"
            : `Load large ${message.role.replace(/_/g, " ")} message`}
        </Button>
      )}
    </Flex>
  );
}
