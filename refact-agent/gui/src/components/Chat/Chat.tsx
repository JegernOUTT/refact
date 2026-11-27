import React, { useCallback, useEffect, useRef, useState } from "react";
import { ChatForm, ChatFormProps } from "../ChatForm";
import { ChatContent } from "../ChatContent";
import { Flex, Button, Card, Container } from "@radix-ui/themes";
import styles from "./Chat.module.css";
import { useAppSelector } from "../../hooks/useAppSelector";
import { useAppDispatch } from "../../hooks/useAppDispatch";
import { useChatActions } from "../../hooks/useChatActions";
import { PendingSubmissionList } from "../../features/Chat/PendingSubmission";
import { ChatPersistenceWarning } from "./ChatPersistenceWarning";
import { TurnProgressStatus } from "../../features/Chat/TurnProgress";
import { type Config } from "../../features/Config/configSlice";
import {
  enableSend,
  selectIsStreamingById,
  selectIsWaitingById,
  selectPreventSendById,
  selectQueuedItemsById,
  selectTurnProgressById,
  selectIsBuddyChat,
  selectIsCompanionChat,
  useThreadId,
} from "../../features/Chat/Thread";
import { DropzoneProvider } from "../Dropzone";
import { TaskProgressWidget } from "../TaskProgressWidget";
import { BrowserContextGuard } from "../../features/Browser/BrowserContextGuard";
import { selectBrowserContextOversize } from "../../features/Browser/browserSlice";
import { QueuePanel } from "../ChatContent/QueuePanel";
import {
  registerVisibleChatMount,
  unregisterVisibleChatMount,
} from "../../features/Connection";
import {
  selectCapabilities,
  selectHost,
} from "../../features/Config/configSlice";
import { TerminalPanel } from "../../features/Workspace/TerminalPanel";
import { resolveWorkspaceDockAvailability } from "../../features/Workspace/workspaceAvailability";
import { selectPanelsForced } from "../../features/Workspace/workspaceSlice";
import { useBottomDockClearance } from "./useBottomDockClearance";
import { useComposerActivity } from "../ChatForm/useComposerActivity";

export type ChatProps = {
  host: Config["host"];
  tabbed: Config["tabbed"];
  backFromChat: () => void;
  style?: React.CSSProperties;
  unCalledTools: boolean;
  maybeSendToSidebar: ChatFormProps["onClose"];
};

export const Chat: React.FC<ChatProps> = ({
  style,
  unCalledTools,
  maybeSendToSidebar,
}) => {
  const dispatch = useAppDispatch();

  const [isViewingRawJSON, setIsViewingRawJSON] = useState(false);
  const chatId = useThreadId();
  const composerActivity = useComposerActivity(chatId);
  const isStreaming = useAppSelector((state) =>
    selectIsStreamingById(state, chatId),
  );
  const isWaiting = useAppSelector((state) =>
    selectIsWaitingById(state, chatId),
  );
  const queuedItems = useAppSelector((state) =>
    selectQueuedItemsById(state, chatId),
  );
  const turnProgress = useAppSelector((state) =>
    selectTurnProgressById(state, chatId),
  );
  const isBuddyChat = useAppSelector((state) =>
    selectIsBuddyChat(state, chatId),
  );
  const isCompanionChat = useAppSelector((state) =>
    selectIsCompanionChat(state, chatId),
  );
  const browserOversizeInfo = useAppSelector((state) =>
    selectBrowserContextOversize(state, chatId),
  );
  const host = useAppSelector(selectHost);
  const capabilities = useAppSelector(selectCapabilities);
  const panelsForced = useAppSelector(selectPanelsForced);
  const workspaceAvailability = resolveWorkspaceDockAvailability(
    host,
    capabilities,
    panelsForced,
  );
  const showTerminalWorkbench = !isBuddyChat && workspaceAvailability.terminal;

  const { submit, submitWithPending, abort, retryFromIndex, regenerate } =
    useChatActions(chatId);

  useEffect(() => {
    dispatch(registerVisibleChatMount({ chatId }));
    return () => {
      dispatch(unregisterVisibleChatMount({ chatId }));
    };
  }, [dispatch, chatId]);

  const preventSend = useAppSelector((state) =>
    selectPreventSendById(state, chatId),
  );
  const onEnableSend = () => dispatch(enableSend({ id: chatId }));

  const bottomDockRef = useRef<HTMLDivElement>(null);
  useBottomDockClearance(bottomDockRef);

  const handleSubmit = useCallback(
    (value: string, sendPolicy?: "immediate" | "after_flow") => {
      const priority = sendPolicy === "immediate";
      if (isCompanionChat) {
        void submit(value, priority);
      } else {
        void submitWithPending(value, priority).catch(() => undefined);
      }
      if (isViewingRawJSON) {
        setIsViewingRawJSON(false);
      }
    },
    [isCompanionChat, submit, submitWithPending, isViewingRawJSON],
  );

  const handleAbort = useCallback(() => {
    void abort();
  }, [abort]);

  const handleRetry = useCallback(
    (index: number, content: Parameters<typeof retryFromIndex>[1]) => {
      void retryFromIndex(index, content);
    },
    [retryFromIndex],
  );

  const handleRetryGeneration = useCallback(() => {
    void regenerate();
  }, [regenerate]);

  return (
    <DropzoneProvider asChild>
      <Flex
        className={styles.chatShell}
        style={{
          ...style,
          minHeight: 0,
          minWidth: 0,
          maxWidth: "100%",
          height: "100%",
          overflow: "hidden",
        }}
      >
        <Flex
          className={styles.chatRoot}
          direction="column"
          flexGrow="1"
          width="100%"
        >
          <Flex
            direction="column"
            className={styles.transcriptArea}
            style={{
              flex: "1 1 auto",
              minHeight: 0,
              minWidth: 0,
              maxWidth: "100%",
              overflow: "hidden",
            }}
          >
            <ChatContent
              onRetry={handleRetry}
              onStopStreaming={handleAbort}
              onRetryGeneration={
                isCompanionChat ? undefined : handleRetryGeneration
              }
            />
          </Flex>

          <Flex
            ref={bottomDockRef}
            direction="column"
            className={styles.bottomDock}
          >
            {browserOversizeInfo && (
              <Container>
                <BrowserContextGuard chatId={chatId} />
              </Container>
            )}

            {!isStreaming && preventSend && unCalledTools && (
              <Flex py="4">
                <Card className={styles.dockPanel} style={{ width: "100%" }}>
                  <Flex direction="column" align="center" gap="2" width="100%">
                    Chat was interrupted with uncalled tools calls.
                    <Button onClick={onEnableSend}>Resume</Button>
                  </Flex>
                </Card>
              </Flex>
            )}

            <Container>
              <div className={styles.dockColumn}>
                <div
                  className={styles.dockGroup}
                  data-composer-surface=""
                  data-activity={composerActivity ?? undefined}
                >
                  {showTerminalWorkbench ? (
                    <div className={styles.dockTerminal}>
                      <TerminalPanel chatId={chatId} />
                    </div>
                  ) : null}
                  {queuedItems.length > 0 && (
                    <div className={styles.dockRow}>
                      <QueuePanel
                        queuedItems={queuedItems}
                        isBusy={isStreaming || isWaiting}
                      />
                    </div>
                  )}
                  <ChatPersistenceWarning
                    key={`persistence:${chatId}`}
                    chatId={chatId}
                  />
                  {!isCompanionChat && (
                    <>
                      <PendingSubmissionList chatId={chatId} />
                      <TurnProgressStatus progress={turnProgress} />
                    </>
                  )}
                  {!isCompanionChat && <TaskProgressWidget />}
                  <ChatForm
                    key={chatId}
                    embedded
                    onSubmit={handleSubmit}
                    onClose={maybeSendToSidebar}
                  />
                </div>
              </div>
            </Container>
          </Flex>
        </Flex>
      </Flex>
    </DropzoneProvider>
  );
};
