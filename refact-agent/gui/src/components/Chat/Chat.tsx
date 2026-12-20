import type {
  DraftAttachment,
  UploadChoice,
} from "../../utils/attachmentFiles";
import React, {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import { ChatForm, ChatFormProps } from "../ChatForm";
import { ChatContent } from "../ChatContent";
import {
  ChatQuoteContext,
  type ChatQuoteTarget,
} from "../ChatForm/ChatQuoteContext";
import { ErrorState, LoadingState } from "../ui";
import {
  accountKey,
  getEventBusAccount,
} from "../../services/refact/eventBus/account";
import { LockedResource } from "../../features/Sharing/NamedAccess/LockedResource";
import { selectBusAccessDenied } from "../../services/refact/eventBus/store";
import { Flex, Button, Card, Container } from "@radix-ui/themes";
import styles from "./Chat.module.css";
import { useAppSelector } from "../../hooks/useAppSelector";
import { useAppDispatch } from "../../hooks/useAppDispatch";
import { useChatActions } from "../../hooks/useChatActions";
import {
  type HistoryEditDraftState,
  useHistoryEditDraft,
  useHistoryEditDraftState,
} from "./useHistoryEditDraft";
import { chatActivityIdentity } from "../../services/refact/trajectories";
import { type Config } from "../../features/Config/configSlice";
import {
  enableSend,
  requestSseRefresh,
  selectRuntimeById,
  selectIsStreamingById,
  selectIsWaitingById,
  selectPreventSendById,
  selectQueuedItemsById,
  selectIsBuddyChat,
  selectIsCompanionChat,
  selectHasMessagesById,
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
import { usePaneSurfaceActive } from "../../features/Workspace/PaneHeaderContext";
import { TerminalPanel } from "../../features/Workspace/TerminalPanel";
import { resolveWorkspaceDockAvailability } from "../../features/Workspace/workspaceAvailability";
import { selectPanelsForced } from "../../features/Workspace/workspaceSlice";
import { useBottomDockClearance } from "./useBottomDockClearance";
import { useComposerActivity } from "../ChatForm/useComposerActivity";
import {
  CollaborationPanel,
  CollaborationProvider,
} from "../../features/Collaboration/Collaboration";

export type ChatProps = {
  host: Config["host"];
  tabbed: Config["tabbed"];
  backFromChat: () => void;
  style?: React.CSSProperties;
  unCalledTools: boolean;
  maybeSendToSidebar: ChatFormProps["onClose"];
};

export const Chat: React.FC<ChatProps> = (props) => {
  const chatId = useThreadId();
  const identity = useAppSelector((state) =>
    accountKey(chatActivityIdentity(state)),
  );
  const dispatch = useAppDispatch();
  const denied = useAppSelector((state) =>
    selectBusAccessDenied(state, { topic: "chat.thread", chat_id: chatId }),
  );
  const active = usePaneSurfaceActive();
  useEffect(() => {
    if (!active) return;
    dispatch(registerVisibleChatMount({ chatId }));
    return () => {
      dispatch(unregisterVisibleChatMount({ chatId }));
    };
  }, [dispatch, chatId, active]);
  const composerId =
    useAppSelector(
      (state) => selectRuntimeById(state, chatId)?.client_draft_id,
    ) ?? chatId;
  if (denied) return <LockedResource kind="chat" />;
  return (
    <ChatAdmission
      key={JSON.stringify([identity, composerId])}
      chatId={chatId}
      {...props}
    />
  );
};

const ChatAdmission: React.FC<ChatProps & { chatId: string }> = ({
  chatId,
  ...props
}) => {
  const dispatch = useAppDispatch();
  // Retain the draft, not the surface or its subscriptions, during readmission.
  const historyEditDraft = useHistoryEditDraftState();
  const admission = useAppSelector((state) => {
    if (getEventBusAccount()?.role !== "user") return "ready";
    const runtime = selectRuntimeById(state, chatId);
    if (
      runtime?.draft_settings !== undefined ||
      (runtime?.client_draft_id && !runtime.snapshot_received)
    )
      return "ready";
    if (
      runtime?.sse_status_authoritative &&
      state.eventBus.status === "connected"
    )
      return "ready";
    return runtime?.subscription_failure ? "failed" : "waiting";
  });
  if (admission === "waiting")
    return <LoadingState variant="full" label="Opening chat…" />;
  if (admission === "failed")
    return (
      <ErrorState
        variant="full"
        title="This chat could not be opened"
        retry={
          <Button onClick={() => dispatch(requestSseRefresh({ chatId }))}>
            Retry
          </Button>
        }
      />
    );
  return <ChatSurface {...props} historyEditDraft={historyEditDraft} />;
};

const ChatSurface: React.FC<
  ChatProps & { historyEditDraft: HistoryEditDraftState }
> = ({ style, unCalledTools, maybeSendToSidebar, historyEditDraft }) => {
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

  const { submit, abort, regenerate } = useChatActions(chatId, {
    composerOwnsDraftImages: !isCompanionChat,
  });
  const historyEdit = useHistoryEditDraft(chatId, historyEditDraft);
  const [quoteTarget, setQuoteTarget] = useState<ChatQuoteTarget | null>(null);
  const hasMessages = useAppSelector((state) =>
    selectHasMessagesById(state, chatId),
  );
  // Discussions need a persisted chat with committed history; companion and
  // buddy chats never carry them.
  const collaborative = hasMessages && !isCompanionChat && !isBuddyChat;
  const quoteToDraft = useCallback(
    (text: string) => quoteTarget?.insert(text) ?? false,
    [quoteTarget],
  );
  const composerHistoryEdit = useMemo(
    () =>
      historyEdit.composer && {
        ...historyEdit.composer,
        messageId: historyEdit.messageId,
      },
    [historyEdit.composer, historyEdit.messageId],
  );

  const preventSend = useAppSelector((state) =>
    selectPreventSendById(state, chatId),
  );
  const onEnableSend = () => dispatch(enableSend({ id: chatId }));

  const chatRoot = useRef<HTMLDivElement>(null);
  const bottomDockRef = useRef<HTMLDivElement>(null);
  useBottomDockClearance(bottomDockRef);

  const handleSubmit = useCallback(
    (
      value: string,
      sendPolicy?: "immediate" | "after_flow",
      files?: DraftAttachment[],
      choice?: UploadChoice,
    ) => {
      const priority = sendPolicy === "immediate";
      if (isViewingRawJSON) setIsViewingRawJSON(false);
      if (isCompanionChat)
        return submit(value, priority).catch(() => undefined);
      return submit(value, priority, files, choice).catch(() => undefined);
    },
    [isCompanionChat, submit, isViewingRawJSON],
  );

  const handleAbort = useCallback(() => {
    void abort();
  }, [abort]);

  const handleRetryGeneration = useCallback(() => {
    void regenerate();
  }, [regenerate]);

  return (
    <CollaborationProvider
      chatId={chatId}
      enabled={collaborative}
      quote={quoteToDraft}
      canQuote={quoteTarget !== null}
    >
      <DropzoneProvider asChild attachments={historyEdit.attachments}>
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
            ref={chatRoot}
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
              <ChatQuoteContext.Provider value={quoteTarget}>
                <ChatContent
                  terminalAvailable={showTerminalWorkbench}
                  onEditMessage={historyEdit.onEditMessage}
                  editingMessageId={historyEdit.messageId}
                  onStopStreaming={handleAbort}
                  onRetryGeneration={
                    isCompanionChat ? undefined : handleRetryGeneration
                  }
                />
              </ChatQuoteContext.Provider>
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
                    <Flex
                      direction="column"
                      align="center"
                      gap="2"
                      width="100%"
                    >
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
                    {!isCompanionChat && <TaskProgressWidget />}
                    <ChatForm
                      embedded
                      historyEdit={composerHistoryEdit}
                      quoteRef={setQuoteTarget}
                      onSubmit={handleSubmit}
                      onClose={maybeSendToSidebar}
                    />
                  </div>
                </div>
              </Container>
            </Flex>
          </Flex>
          <CollaborationPanel chatRoot={chatRoot} />
        </Flex>
      </DropzoneProvider>
    </CollaborationProvider>
  );
};
