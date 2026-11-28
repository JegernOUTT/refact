import { useEffect, useRef, useState } from "react";
import { Button, Flex, Text } from "@radix-ui/themes";
import { useStore } from "react-redux";
import type { AppStore } from "../../app/store";
import {
  prependChatHistory,
  requestSseRefresh,
} from "../../features/Chat/Thread/actions";
import { selectChatHistoryById } from "../../features/Chat/Thread/selectors";
import { sameSettingsConnection } from "../../features/Chat/Thread/versionedSettings";
import { selectApiKey } from "../../features/Config/configSlice";
import { useAppSelector } from "../../hooks/useAppSelector";
import { buildApiUrlFromState } from "../../services/refact/apiUrl";
import { isChatHistoryCursor } from "../../services/refact/chatSubscription";
import type { ChatMessages } from "../../services/refact/types";
import { useChatScrollAnchor } from "./useChatScrollAnchor";

const useAppStore = useStore.withTypes<AppStore>();

function isPage(
  value: unknown,
): value is { start: number; revision: string; messages: ChatMessages } {
  return (
    isChatHistoryCursor(value) &&
    "messages" in value &&
    Array.isArray(value.messages)
  );
}

export function LoadChatHistory({ chatId }: { chatId: string }) {
  const store = useAppStore();
  const cursor = useAppSelector((state) =>
    selectChatHistoryById(state, chatId),
  );
  const preserveScrollAnchor = useChatScrollAnchor();
  const request = useRef<AbortController>();
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string>();
  useEffect(() => () => request.current?.abort(), []);

  const load = async () => {
    if (!cursor?.start || request.current) return;
    const initialState = store.getState();
    const { start: before, revision } = cursor;
    const controller = new AbortController();
    request.current = controller;
    const current = () =>
      !controller.signal.aborted &&
      sameSettingsConnection(initialState, store.getState());
    setError(undefined);
    setLoading(true);
    try {
      const apiKey = selectApiKey(initialState);
      const response = await fetch(
        buildApiUrlFromState(
          initialState,
          `/v1/chats/${encodeURIComponent(chatId)}/history`,
          { before, revision },
        ),
        {
          signal: controller.signal,
          headers: apiKey ? { Authorization: `Bearer ${apiKey}` } : undefined,
        },
      );
      if (!current()) return;
      if (response.status === 409) {
        store.dispatch(requestSseRefresh({ chatId }));
        setError("The chat history changed. Try loading older messages again.");
        return;
      }
      if (!response.ok)
        throw new Error(`Could not load older messages (${response.status}).`);
      const page: unknown = await response.json();
      if (!current()) return;
      if (
        !isPage(page) ||
        page.revision !== revision ||
        page.start >= before ||
        page.start + page.messages.length !== before
      )
        throw new Error("The engine returned an invalid history page.");
      const latest = selectChatHistoryById(store.getState(), chatId);
      if (latest?.start !== before || latest.revision !== revision) {
        setError("The chat history changed. Try loading older messages again.");
        return;
      }
      preserveScrollAnchor(() =>
        store.dispatch(prependChatHistory({ chatId, before, ...page })),
      );
    } catch (cause) {
      if (current())
        setError(
          cause instanceof Error
            ? cause.message
            : "Could not load older messages.",
        );
    } finally {
      if (request.current === controller) {
        request.current = undefined;
        if (!controller.signal.aborted) setLoading(false);
      }
    }
  };

  if (!cursor?.start) return null;
  return (
    <Flex direction="column" align="center" gap="2">
      {error && (
        <Text role="alert" size="2">
          {error}
        </Text>
      )}
      <Button variant="soft" loading={loading} onClick={() => void load()}>
        Load older messages
      </Button>
    </Flex>
  );
}
