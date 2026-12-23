import { ReportMarkdown } from "./ToolCard/ReportToolCard";
import { ContextRebuildBanner } from "./ContextRebuildBanner";
import React, {
  useCallback,
  useMemo,
  useEffect,
  useLayoutEffect,
  useState,
  useRef,
} from "react";
import { useStore } from "react-redux";
import type { ListRange } from "react-virtuoso";
import type { AppStore } from "../../app/store";
import { getEventBusAccount } from "../../services/refact/eventBus/account";
import { setError } from "../../features/Errors/errorsSlice";
import { sameSettingsConnection } from "../../features/Chat/Thread/versionedSettings";
import { v4 as uuidv4 } from "uuid";
import { UserInput } from "./UserInput";
import { ScrollArea } from "../ScrollArea";
import { Flex, Container, Box, Text } from "@radix-ui/themes";
import { Button, ErrorState, Skeleton } from "../ui";
import styles from "./ChatContent.module.css";
import { BuddyPulseContent } from "./BuddyPulseContent";
import { ContextFiles } from "./ContextFiles";
import { SystemPrompt } from "./SystemPrompt";
import { AssistantInput } from "./AssistantInput";
import { Markdown } from "../Markdown";
import {
  isRichReviewContribution,
  ReviewChatContribution,
} from "../../features/Review/ReviewChatContribution";
import { PlainText } from "./PlainText";
import { useAppDispatch } from "../../hooks/useAppDispatch";
import { useAppSelector } from "../../hooks/useAppSelector";
import { useDiffFileReload } from "../../hooks/useDiffFileReload";
import { useSkillsStatus } from "../../hooks/useSkillsStatus";
import {
  selectIntegrationById,
  selectIsReplyPartialById,
  selectChatActivityById,
  selectPythonApprovals,
  selectMessagesById,
  selectChatHistoryById,
  selectSnapshotReceivedById,
  selectKeepsTranscriptById,
  selectSubscriptionFailureById,
  selectThreadModeById,
  selectThreadById,
  selectThreadTitleById,
  selectThreadWorktreeById,
  selectIsCompressingById,
  selectCompressionPhaseById,
  selectCompressionReasonById,
  selectCompressionPulseSeqById,
  selectIsCompanionChat,
} from "../../features/Chat/Thread/selectors";
import {
  createChatWithId,
  requestSseRefresh,
  switchToThread,
} from "../../features/Chat/Thread/actions";
import { GroupedDiffs } from "./DiffContent";
import { popBackTo } from "../../features/Pages/pagesSlice";
import { ChatLinks, UncommittedChangesWarning } from "../ChatLinks";
import { PlaceHolderText } from "./PlaceHolderText";
import { SkillActivatedCard } from "./SkillActivatedCard";
import { SkillPreloadedCard } from "./SkillPreloadedCard";
import { SkillReportCard } from "./SkillReportCard";
import type { DisplayItem } from "./ChatContentDisplayItems";
import { createTranscriptProjection } from "./transcriptProjection";
import { EventRow } from "./EventRow";
import { PeerMailBubble, peerMailOf } from "./PeerMailBubble";
import { AgentDialog } from "./AgentDialog";
import { childResultDialog } from "./AgentDialog/agentEventDialog";
import {
  isInterruptedAssistant,
  type TranscriptDisplayItem,
} from "./toolRunGroups";
import { ToolRunGroup } from "./ToolRunGroup";
import { ChatFeeds } from "../../features/Feeds/ChatFeeds";
import { useChatFeedPlacement } from "../../features/Feeds/useChatFeedPlacement";
import { LatestScript } from "./useDeferredChatMessages";
import { InlineActivityContext, useInlineActivity } from "./useInlineActivity";
import { revealProcessOutput } from "./revealProcessOutput";
import { selectSseStatusForChat } from "../../features/Connection";
import { describeActivity } from "./describeActivity";
import { TrajectoryActivity } from "./TrajectoryActivity";
import { ChatLoading } from "./ChatLoading";
import { useChatHistoryWindow, type ArchivedChatRow } from "./LoadChatHistory";
import { DeferredHistoryMessage } from "./DeferredHistoryMessage";
import {
  removeMessage,
  branchFromChat,
  createFreshChat,
} from "../../services/refact/chatCommands";
import { ChatThreadProvider, useThreadId } from "../../features/Chat/Thread";
import { selectConfig, selectApiKey } from "../../features/Config/configSlice";
import { ArchivedResults } from "./ArchivedResults";
import { ShowInTraceContext } from "./ShowInTraceContext";
import { TrajectoryBar } from "./TrajectoryBar";
import { PresentationScrollAnchor } from "./TranscriptPresentationMenu";
import type { PreserveScrollAnchor } from "./useChatScrollAnchor";
import {
  TranscriptPresentationContext,
  useTranscriptPresentationPreference,
  useTranscriptPresentationState,
  type TranscriptPresentation,
} from "./transcriptPresentation";
import { members, messageTime } from "./trajectoryIndex";
import { capture, useTrajectoryNavigation } from "./useTrajectoryNavigation";
import { useChatReadingPosition } from "./useChatReadingPosition";
import { VirtualizedChatList } from "./VirtualizedChatList";
import { usePrerenderDiagrams } from "./usePrerenderDiagrams";
import { RecoveryCard } from "./RecoveryCard";
import {
  collectErrorTexts,
  recoveryRecordFromError,
  recoveryStatusHosts,
} from "../../services/refact/recoveryPresentation";
import {
  isAssistantMessage,
  type ChatMessage,
  type ErrorMessage,
  type UserMessage,
} from "../../services/refact/types";
import {
  selectRuntimeById,
  selectRecoveryById,
  selectQueuedItemsById,
} from "../../features/Chat/Thread/selectors";
import { useCollapsibleState } from "./useCollapsibleState";
import { useCollapsibleStoreProvider } from "./useCollapsibleStoreProvider";
import { CollapsibleStoreProvider } from "./useStoredOpen";
import { SelectionToolbar } from "./SelectionToolbar";
import { ErrorMessageCard } from "./ErrorMessage";
import { SummarizationMessage as SummarizationMessageCard } from "./SummarizationMessage";
import { PlanBanner } from "./PlanBanner";
import { ToolJobCompletionCard } from "./ToolCard/ToolJobCard";
import { ToolJobResult } from "./ToolCard/ToolJobResult";
import {
  isTerminalToolJob,
  parseToolJobReceipt,
} from "../../services/refact/toolJobs";
import type {
  CompressionPhase,
  CompressionReason,
} from "../../services/refact/chatSubscription";
import {
  CommittedAnchor,
  MessageCollaborationBar,
  TeamEntry,
  useCollaborationContext,
  usePublishCommitted,
  useRegisterBranch,
} from "../../features/Collaboration/Collaboration";
import {
  createRewindGuard,
  isAnchorLockError,
} from "../../features/Collaboration/shared";

const RawMessage = React.memo(function RawMessage({
  message,
}: {
  message: ChatMessage;
}) {
  return (
    <pre data-trace-message="" className={styles.rawMessage}>
      {JSON.stringify(message, null, 2)}
    </pre>
  );
});

function renderRaw(message: ChatMessage) {
  return <RawMessage message={message} />;
}

function estimateChatListRowHeight(
  row: TranscriptDisplayItem | ArchivedChatRow,
) {
  return row.type === "archived" ? row.height : estimateDisplayItemHeight(row);
}

const COMPRESSION_MIN_VISIBLE_MS = 500;
const RETURN_WAIT_MS = 3000;
const ESTIMATED_LINE_HEIGHT_PX = 22;
const ESTIMATED_CHARS_PER_LINE = 90;
const ESTIMATED_TEXT_CHROME_PX = 40;
const ESTIMATED_TOOL_ROW_PX = 70;
const ESTIMATED_USER_MESSAGE_PX = 100;
const ESTIMATED_COMPACT_ROW_PX = 48;
const ESTIMATED_TOOL_RUN_PX = 40;
const MAX_ESTIMATED_ITEM_HEIGHT_PX = 1200;

function estimateTextHeight(text: string): number {
  const lines = text
    .split("\n")
    .reduce(
      (total, line) =>
        total + Math.max(1, Math.ceil(line.length / ESTIMATED_CHARS_PER_LINE)),
      0,
    );
  return Math.min(
    MAX_ESTIMATED_ITEM_HEIGHT_PX,
    ESTIMATED_TEXT_CHROME_PX + lines * ESTIMATED_LINE_HEIGHT_PX,
  );
}

function estimateDisplayItemHeight(item: TranscriptDisplayItem): number {
  switch (item.type) {
    case "trace":
      return ESTIMATED_USER_MESSAGE_PX;
    case "tool_run":
      return ESTIMATED_TOOL_RUN_PX;
    case "assistant": {
      const text =
        item.view && !item.view.prose
          ? ""
          : typeof item.message.content === "string"
            ? item.message.content
            : "";
      const toolRows =
        (item.view?.toolCalls.length ?? item.message.tool_calls?.length ?? 0) *
        ESTIMATED_TOOL_ROW_PX;
      if (!text.trim()) return Math.max(toolRows, ESTIMATED_TOOL_ROW_PX);
      return Math.min(
        MAX_ESTIMATED_ITEM_HEIGHT_PX,
        estimateTextHeight(text) + toolRows,
      );
    }
    case "user":
      return typeof item.message.content === "string"
        ? Math.max(
            ESTIMATED_USER_MESSAGE_PX,
            estimateTextHeight(item.message.content),
          )
        : ESTIMATED_USER_MESSAGE_PX;
    case "plain_text":
      return estimateTextHeight(item.content);
    default:
      return ESTIMATED_COMPACT_ROW_PX;
  }
}

function compressionProgressText(
  phase: CompressionPhase | undefined,
  reason: CompressionReason | undefined,
): string {
  if (reason === "provider_length_stop" || reason === "context_length_stop") {
    return "Compacting context after provider limit…";
  }

  if (phase === "checking") return "Checking context size…";
  if (phase === "running") return "Compacting older context…";
  if (phase === "applied") return "Context compacted";
  if (phase === "failed") return "Context compaction failed";
  if (phase === "skipped") {
    if (reason === "pre_compact_denied") {
      return "Compaction blocked by a PreCompact hook";
    }
    if (reason === "no_eligible_segment") return "Nothing safe to compact";
    return "Context already compact enough";
  }

  return "Compacting older context…";
}

const startupSkills = {
  review: { id: "builtin:workflow:refact-workflow-review", name: "Review" },
  task_planner: {
    id: "builtin:workflow:refact-workflow-task-planner",
    name: "Task Planner",
  },
};

export type ChatContentProps = {
  terminalAvailable?: boolean;
  onEditMessage?: (messageId: string, content?: UserMessage["content"]) => void;
  editingMessageId?: string;
  onStopStreaming: () => void;
  onRetryGeneration?: () => void;
};

export const ChatContent: React.FC<ChatContentProps> = ({
  onStopStreaming,
  terminalAvailable = false,
  onEditMessage,
  editingMessageId,
  onRetryGeneration,
}) => {
  const dispatch = useAppDispatch();
  const renderChatId = useThreadId();
  const recovery = useAppSelector((state) =>
    selectRecoveryById(state, renderChatId),
  );
  const messages = useAppSelector((s) => selectMessagesById(s, renderChatId));
  const historyStart = useAppSelector(
    (state) => selectChatHistoryById(state, renderChatId)?.start ?? 0,
  );
  const hasOlderHistory = historyStart > 0;
  const queuedItems = useAppSelector((s) =>
    selectQueuedItemsById(s, renderChatId),
  );
  const isStreaming = useAppSelector((s) =>
    selectIsReplyPartialById(s, renderChatId),
  );
  // The reply being written. A chat already streams before its next reply is
  // there, and the last one is finished then: drawn as partial, it would lose
  // its diagrams for a moment.
  const draftIndex = useMemo(() => {
    if (!isStreaming) return -1;
    const index = messages.map(({ role }) => role).lastIndexOf("assistant");
    const reply = messages.at(index);
    return reply && isAssistantMessage(reply) && reply.finish_reason
      ? -1
      : index;
  }, [messages, isStreaming]);
  const [following, setFollowing] = useState(true);
  // A message can be rendered before the scroll that came ahead of it.
  const detached = useRef(false);
  const onFollowingChange = useCallback((value: boolean) => {
    detached.current = !value;
    setFollowing(value);
  }, []);
  const reading = useChatReadingPosition(
    renderChatId,
    historyStart,
    !following,
  );
  const { trace, setTrace, sessionKey } = reading;
  const [presentationMode, setPresentationMode] =
    useTranscriptPresentationPreference();
  const presentationState = useTranscriptPresentationState(
    presentationMode,
    sessionKey,
  );
  const presentationAnchor = useRef<PreserveScrollAnchor | null>(null);
  const presentation = useMemo(
    () => ({
      value: presentationMode,
      onChange: (mode: TranscriptPresentation) => {
        const apply = () => setPresentationMode(mode);
        const preserve = presentationAnchor.current;
        if (preserve) preserve(apply);
        else apply();
      },
    }),
    [presentationMode, setPresentationMode],
  );
  const shown = useRef<{
    sessionKey: string;
    project: ReturnType<typeof createTranscriptProjection>;
  }>();
  const project = useMemo(() => {
    // Renumbering the window must not fold what the reader sees unfolded.
    const last =
      shown.current?.sessionKey === sessionKey
        ? shown.current.project.boundaries()
        : [];
    return createTranscriptProjection(
      trace,
      historyStart,
      new Set([...last, ...(reading.held ?? [])]),
    );
  }, [trace, historyStart, reading.held, sessionKey]);
  useLayoutEffect(() => {
    shown.current = { sessionKey, project };
  }, [sessionKey, project]);
  // The list reports that it follows until it has reached the saved place.
  const atLiveEnd = following && !detached.current && !reading.position;
  const { rows: transcriptItems, structure } = useMemo(
    () => project(sessionKey, messages, draftIndex >= 0, atLiveEnd, recovery),
    [project, sessionKey, messages, draftIndex, atLiveEnd, recovery],
  );
  const {
    messages: structuralMessages,
    display: displayItems,
    liveHost,
    liveRecovery,
    episodeErrors,
    retryErrorIndex,
  } = structure;
  const userSubmissions = useMemo(
    () => [
      ...structuralMessages.flatMap((message, index) =>
        message.role === "user"
          ? [`message:${message.message_id ?? index}`]
          : [],
      ),
      ...queuedItems.flatMap((item) =>
        item.command_type === "user_message"
          ? [`queue:${item.client_request_id}`]
          : [],
      ),
    ],
    [structuralMessages, queuedItems],
  );
  const seenSubmissions = useRef<Set<string> | null>(null);
  if (!seenSubmissions.current)
    seenSubmissions.current = new Set(userSubmissions);
  const [submissionVersion, setSubmissionVersion] = useState(0);
  useEffect(() => {
    const seen = seenSubmissions.current;
    if (!seen || !userSubmissions.some((id) => !seen.has(id))) return;
    userSubmissions.forEach((id) => seen.add(id));
    setSubmissionVersion((version) => version + 1);
  }, [userSubmissions]);
  const submissionKey = `${renderChatId}:${submissionVersion}`;
  const isCompressing = useAppSelector((s) =>
    selectIsCompressingById(s, renderChatId),
  );
  const compressionPhase = useAppSelector((s) =>
    selectCompressionPhaseById(s, renderChatId),
  );
  const compressionReason = useAppSelector((s) =>
    selectCompressionReasonById(s, renderChatId),
  );
  const compressionPulseSeq = useAppSelector((s) =>
    selectCompressionPulseSeqById(s, renderChatId),
  );
  const compressionActive = isCompressing;
  const snapshotReceived = useAppSelector((s) =>
    selectSnapshotReceivedById(s, renderChatId),
  );
  const isLocalDraft = useAppSelector(
    (s) => selectRuntimeById(s, renderChatId)?.locally_created === true,
  );
  const subscriptionFailure = useAppSelector((s) =>
    selectSubscriptionFailureById(s, renderChatId),
  );
  const keepsTranscript = useAppSelector((s) =>
    selectKeepsTranscriptById(s, renderChatId),
  );
  const threadMode = useAppSelector((s) =>
    selectThreadModeById(s, renderChatId),
  );
  const linkType = useAppSelector(
    (s) => selectThreadById(s, renderChatId)?.link_type,
  );
  // Admission already persists the startup pin. Read its server metadata, not
  // a message or preamble that can be copied into a branch or continuation.
  const startupSkill =
    !linkType && (threadMode === "review" || threadMode === "task_planner")
      ? startupSkills[threadMode]
      : undefined;
  const { activeSkills } = useSkillsStatus(startupSkill ? renderChatId : "");
  const preload =
    startupSkill &&
    activeSkills.some(
      (skill) =>
        skill.origin === "builtin_startup" && skill.id === startupSkill.id,
    ) ? (
      <SkillPreloadedCard name={startupSkill.name} />
    ) : null;
  const isCompanionChat = useAppSelector((s) =>
    selectIsCompanionChat(s, renderChatId),
  );
  const threadTitle = useAppSelector((s) =>
    selectThreadTitleById(s, renderChatId),
  );
  const threadWorktree = useAppSelector((s) =>
    selectThreadWorktreeById(s, renderChatId),
  );
  const sseStatus = useAppSelector((s) =>
    selectSseStatusForChat(s, renderChatId),
  );

  const isConfig = threadMode === "configurator";
  const activity = useAppSelector((s) =>
    selectPythonApprovals(s, renderChatId).length
      ? "needs_approval"
      : selectChatActivityById(s, renderChatId),
  );
  const integrationMeta = useAppSelector((s) =>
    selectIntegrationById(s, renderChatId),
  );
  const config = useAppSelector(selectConfig);
  const apiKey = useAppSelector(selectApiKey);

  const collapsibleState = useCollapsibleState(false);
  const disclosures = useCollapsibleStoreProvider(sessionKey, reading.open);
  const prevChatIdRef = useRef(renderChatId);
  const [visibleCompression, setVisibleCompression] =
    useState(compressionActive);
  const compressionVisibleSinceRef = useRef<number | null>(
    compressionActive ? Date.now() : null,
  );
  const handledCompressionPulseSeqRef = useRef<string | undefined>(undefined);
  const compressionPulseActive =
    compressionPulseSeq !== undefined &&
    compressionPulseSeq !== handledCompressionPulseSeqRef.current;
  const compressionStatusText = compressionProgressText(
    compressionPhase,
    compressionReason,
  );

  useEffect(() => {
    if (compressionActive) {
      compressionVisibleSinceRef.current = Date.now();
      setVisibleCompression(true);
      return;
    }

    if (compressionPulseActive) {
      handledCompressionPulseSeqRef.current = compressionPulseSeq;
      if (compressionVisibleSinceRef.current === null) {
        compressionVisibleSinceRef.current = Date.now();
        setVisibleCompression(true);
      }
    }

    const visibleSince = compressionVisibleSinceRef.current;
    if (visibleSince === null) {
      setVisibleCompression(false);
      return;
    }

    const elapsed = Date.now() - visibleSince;
    const remaining = COMPRESSION_MIN_VISIBLE_MS - elapsed;
    if (remaining <= 0) {
      compressionVisibleSinceRef.current = null;
      setVisibleCompression(false);
      return;
    }

    const timeoutId = window.setTimeout(() => {
      compressionVisibleSinceRef.current = null;
      setVisibleCompression(false);
    }, remaining);

    return () => window.clearTimeout(timeoutId);
  }, [compressionActive, compressionPulseActive, compressionPulseSeq]);

  useEffect(() => {
    if (prevChatIdRef.current !== renderChatId) {
      collapsibleState.reset();
      compressionVisibleSinceRef.current = compressionActive
        ? Date.now()
        : null;
      setVisibleCompression(compressionActive);
      handledCompressionPulseSeqRef.current = compressionPulseSeq;
      prevChatIdRef.current = renderChatId;
    }
  }, [renderChatId, collapsibleState, compressionActive, compressionPulseSeq]);

  const store = useStore.withTypes<AppStore>()();
  const handleBranch = useCallback(
    (messageId: string) => {
      const title = `[branched] ${threadTitle ?? "Chat"}`;
      const account = getEventBusAccount();
      const source = store.getState();
      const current = () =>
        account === getEventBusAccount() &&
        sameSettingsConnection(source, store.getState());
      const branch = async () => {
        const id =
          account?.role === "user"
            ? (
                await createFreshChat(config, apiKey ?? undefined, uuidv4(), {
                  title,
                })
              ).chat_id
            : uuidv4();
        if (!current()) return;
        const openTab = () => {
          dispatch(
            createChatWithId({
              id,
              title,
              parentId: renderChatId,
              linkType: "branch",
              worktree: threadWorktree ?? undefined,
            }),
          );
          dispatch(switchToThread({ id }));
        };
        if (account?.role !== "user") openTab();
        await branchFromChat(
          id,
          renderChatId,
          messageId,
          config,
          apiKey ?? undefined,
        );
        if (account?.role === "user" && current()) openTab();
      };
      void branch().catch(() => {
        if (current())
          dispatch(setError("Could not create a branch from this chat."));
      });
    },
    [
      dispatch,
      threadTitle,
      threadWorktree,
      renderChatId,
      config,
      apiKey,
      store,
    ],
  );

  const handleDelete = useCallback(
    (messageId: string) => {
      void removeMessage(
        renderChatId,
        messageId,
        config,
        apiKey ?? undefined,
      ).catch((err: unknown) => {
        // eslint-disable-next-line no-console
        console.error("Failed to delete message:", err);
        const text = err instanceof Error ? err.message : String(err);
        if (isAnchorLockError(text))
          dispatch(
            setError(
              "This message anchors a discussion, so it can’t be deleted. Use Branch from here to continue from an earlier point in a new chat.",
            ),
          );
      });
    },
    [renderChatId, config, apiKey, dispatch],
  );

  // Collaboration: publish committed rows (never the message being written) and
  // refuse rewrites that would change or erase a discussion anchor.
  const collaboration = useCollaborationContext();
  const lockedAnchors = collaboration?.locked;
  const committedIds = useMemo(
    () =>
      messages.flatMap((message, index) =>
        index !== draftIndex &&
        (message.role === "user" || message.role === "assistant") &&
        message.extra?._ui_only !== true &&
        message.message_id
          ? [message.message_id]
          : [],
      ),
    [messages, draftIndex],
  );
  useRegisterBranch(handleBranch);
  // Keyed by ids, not content, so streaming deltas keep rows memoized.
  let lastUserIndex = -1;
  messages.forEach((message, index) => {
    if (message.role === "user") lastUserIndex = index;
  });
  const orderedIdsKey = messages
    .map((message) => message.message_id ?? "")
    .join("\n");
  const rewindGuard = useMemo(
    () =>
      lockedAnchors && lockedAnchors.size > 0
        ? createRewindGuard(
            orderedIdsKey.split("\n"),
            lockedAnchors,
            lastUserIndex,
          )
        : null,
    [orderedIdsKey, lockedAnchors, lastUserIndex],
  );

  const handleReturnToConfigurationClick = useCallback(() => {
    onStopStreaming();
    dispatch(
      popBackTo({
        name: "integrations page",
        projectPath: integrationMeta?.project,
        integrationName: integrationMeta?.name,
        integrationPath: integrationMeta?.path,
        wasOpenedThroughChat: true,
      }),
    );
  }, [
    onStopStreaming,
    dispatch,
    integrationMeta?.project,
    integrationMeta?.name,
    integrationMeta?.path,
  ]);

  const shouldConfigButtonBeVisible = useMemo(() => {
    return (
      isConfig &&
      !integrationMeta?.path?.includes("project_summary") &&
      !integrationMeta?.path?.includes("setup")
    );
  }, [isConfig, integrationMeta?.path]);

  useDiffFileReload();

  const showLoading =
    !isLocalDraft &&
    !visibleCompression &&
    !compressionActive &&
    messages.length === 0 &&
    (!snapshotReceived || sseStatus === "connecting");

  const historyWindow = useChatHistoryWindow(
    renderChatId,
    messages,
    estimateDisplayItemHeight,
    trace,
    following,
    transcriptItems[0]?.type === "tool_run" ? transcriptItems[0] : undefined,
    reading.restoreIndex,
    sessionKey,
    reading.held,
    reading.returning,
    reading.leaving,
  );
  const { archivedRows, joined, onRangeChanged } = historyWindow;
  const archivedMessages = useMemo(() => {
    const loaded = new Map<string, ChatMessage>();
    for (const row of archivedRows) {
      for (const item of members(row)) {
        if (item.type !== "user" && item.type !== "assistant") continue;
        const message = item.message;
        if (message.message_id && message.extra?._ui_only !== true)
          loaded.set(message.message_id, message);
      }
    }
    return loaded;
  }, [archivedRows]);
  usePublishCommitted(committedIds, archivedMessages);
  const chatListItems = useMemo(
    () =>
      joined
        ? [...archivedRows, joined, ...transcriptItems.slice(1)]
        : archivedRows.length > 0
          ? [...archivedRows, ...transcriptItems]
          : transcriptItems,
    [archivedRows, joined, transcriptItems],
  );
  const liveStart = historyWindow.firstItemIndex + archivedRows.length;
  const trackRange = useCallback(
    (range: ListRange) => {
      project.reach(range.endIndex - liveStart);
      onRangeChanged(range);
    },
    [project, liveStart, onRangeChanged],
  );
  const handleRangeChanged = usePrerenderDiagrams(
    chatListItems,
    historyWindow.firstItemIndex,
    trackRange,
  );
  const feedPlacement = useChatFeedPlacement(renderChatId, chatListItems);
  const navigation = useTrajectoryNavigation(
    sessionKey,
    chatListItems,
    trace,
    setTrace,
    reading.position,
    reading.finish,
    showLoading || historyWindow.loadingRestore,
  );
  const reveal = navigation.destination;
  const windowHead = messages.at(0);
  const shownHead = useRef(windowHead);
  useLayoutEffect(() => {
    shownHead.current = windowHead;
  }, [windowHead]);
  // Removing an older message moves the window, which still begins with the
  // same row. The list holds a reader of these rows in place itself.
  const place =
    reading.leaving && windowHead === shownHead.current
      ? navigation.current()
      : undefined;
  const leaving = reading.leaving && !place?.location && !place?.latest;
  const returnStarted = useRef(0);
  useLayoutEffect(() => {
    if (reading.returning) returnStarted.current = performance.now();
  }, [reading.returning]);
  const cancelRestore = () => {
    // A scroll already under way when the window moved must not lose the place.
    const waited = performance.now() - returnStarted.current;
    if (!reading.returning || waited > RETURN_WAIT_MS) reading.finish();
  };
  const agentName = useMemo(() => {
    for (const item of displayItems) {
      const dialog =
        item.type === "event"
          ? item.dialog
          : item.type === "assistant"
            ? childResultDialog(item.message, renderChatId)
            : null;
      if (dialog?.variant !== "bubble") continue;
      const lead = [dialog.sender, dialog.recipient].find(
        (party) => party?.id === renderChatId && party.kind === "agent",
      );
      if (lead?.name) return lead.name;
    }
    return undefined;
  }, [displayItems, renderChatId]);
  const initialScrollIndex =
    chatListItems.length > 0 ? chatListItems.length - 1 : undefined;

  const statusHosts = useMemo(
    () => recoveryStatusHosts(structuralMessages),
    [structuralMessages],
  );
  const archivedEpisodeRecords = useMemo(
    () =>
      episodeErrors.flatMap((error) => {
        const record = recoveryRecordFromError(error);
        return record && record.state !== "succeeded" ? [record] : [];
      }),
    [episodeErrors],
  );
  const liveHostIndex = liveHost?.messageIndex ?? -1;
  const transcriptErrors = useMemo(
    () =>
      displayItems.flatMap((item) =>
        item.type === "error" ? item.errors : [],
      ),
    [displayItems],
  );
  const liveCardErrors = useMemo(
    () =>
      episodeErrors.filter((error) =>
        liveHost
          ? liveHost.errors.includes(error)
          : !transcriptErrors.includes(error),
      ),
    [episodeErrors, liveHost, transcriptErrors],
  );
  const earlierEpisodeErrors = useMemo(
    () => episodeErrors.filter((error) => !liveCardErrors.includes(error)),
    [episodeErrors, liveCardErrors],
  );
  const representedErrorTexts = useMemo(
    () =>
      new Set(
        collectErrorTexts(
          transcriptErrors.filter((error) => !liveCardErrors.includes(error)),
        ),
      ),
    [transcriptErrors, liveCardErrors],
  );

  const handleProcessCompletedClick = useCallback((processId: string) => {
    revealProcessOutput(processId);
  }, []);

  const virtuosoHeader = useMemo(
    () => (
      <Flex direction="column" gap="2">
        <PresentationScrollAnchor target={presentationAnchor} />
        <ContextRebuildBanner chatId={renderChatId} />
        <PlanBanner threadId={renderChatId} />
      </Flex>
    ),
    [renderChatId],
  );

  const lastRow = transcriptItems.at(-1);
  const lastCall =
    lastRow?.type === "assistant"
      ? (lastRow.view?.toolCalls ?? lastRow.message.tool_calls)?.at(-1)
      : undefined;
  const latestScript =
    lastCall?.id &&
    lastRow?.type === "assistant" &&
    messages
      .slice(lastRow.index + 1)
      .every(
        (message) =>
          (message.role === "tool" || message.role === "diff") &&
          lastRow.message.tool_calls?.some(
            (call) => call.id === message.tool_call_id,
          ),
      )
      ? lastCall.id
      : null;
  const { label: description, phase } = useMemo(
    () => describeActivity(messages, activity),
    [messages, activity],
  );
  const { inline, report } = useInlineActivity(messages, activity, phase);
  const activityProps = useMemo(
    () => ({
      activity,
      description,
      agentName,
      inline: !visibleCompression && inline,
      compression: visibleCompression ? compressionStatusText : undefined,
    }),
    [
      activity,
      description,
      agentName,
      inline,
      visibleCompression,
      compressionStatusText,
    ],
  );
  const renderFollow = useCallback(
    (onFollow: () => void) => (
      <TrajectoryActivity {...activityProps} onFollow={onFollow} />
    ),
    [activityProps],
  );
  const virtuosoFooter = useMemo(
    () => (
      <>
        <Container className={styles.transcriptFooter}>
          <ChatFeeds chatId={renderChatId} feedIds={feedPlacement.tail} tail />
          <UncommittedChangesWarning />
          {liveRecovery && liveHostIndex === -1 && (
            <RecoveryCard
              chatId={renderChatId}
              recovery={liveRecovery}
              errors={liveCardErrors}
              earlier={earlierEpisodeErrors}
              represented={representedErrorTexts}
              archived={archivedEpisodeRecords}
              submissionKey={submissionKey}
            />
          )}
        </Container>
        <div className={styles.composerClearance}>
          <TrajectoryActivity {...activityProps} />
        </div>
      </>
    ),
    [
      liveRecovery,
      liveHostIndex,
      liveCardErrors,
      earlierEpisodeErrors,
      representedErrorTexts,
      archivedEpisodeRecords,
      submissionKey,
      renderChatId,
      activityProps,
      feedPlacement.tail,
    ],
  );

  const renderDisplayItem = useCallback(
    (item: DisplayItem, historyOffset?: number): React.ReactNode => {
      switch (item.type) {
        case "trace":
        case "deferred":
          if (
            item.type === "trace" &&
            !item.message.deferred_output &&
            !item.message.deferred_history_row
          )
            return renderRaw(item.message);
          return (
            <DeferredHistoryMessage
              key={item.key}
              chatId={renderChatId}
              message={item.message}
              messageIndex={item.messageIndex + (historyOffset ?? 0)}
              render={(detail) =>
                renderDisplayItem(
                  detail,
                  item.messageIndex + (historyOffset ?? 0),
                )
              }
              renderRaw={item.type === "trace" ? renderRaw : undefined}
            />
          );

        case "plain_text":
          return item.goalCompletion ? (
            <ReportMarkdown key={item.key} markdown={item.content} />
          ) : (
            <PlainText
              key={item.key}
              id={item.messageId}
              voiceSpeaker={item.voiceSpeaker}
              voiceAuthor={item.voiceAuthor}
            >
              {item.content}
            </PlainText>
          );

        case "error": {
          const staticCard = (errors: ErrorMessage[]) =>
            errors.length > 0 ? (
              <ErrorMessageCard
                errors={errors}
                statusHosts={statusHosts}
                liveRunId={liveRecovery?.run_id}
                onRetryGeneration={
                  historyOffset === undefined &&
                  item.messageIndex >= 0 &&
                  item.messageIndex === retryErrorIndex &&
                  !rewindGuard?.retryBlocked
                    ? onRetryGeneration
                    : undefined
                }
              />
            ) : null;
          if (
            historyOffset !== undefined ||
            item.messageIndex < 0 ||
            !liveRecovery ||
            item.messageIndex !== liveHostIndex
          )
            return staticCard(item.errors);
          const position = item.errors.indexOf(
            episodeErrors[episodeErrors.length - 1],
          );
          const others = (errors: ErrorMessage[]) =>
            errors.filter((error) => !episodeErrors.includes(error));
          return (
            <>
              {staticCard(others(item.errors.slice(0, position)))}
              <RecoveryCard
                chatId={renderChatId}
                recovery={liveRecovery}
                errors={liveCardErrors}
                earlier={earlierEpisodeErrors}
                represented={representedErrorTexts}
                archived={archivedEpisodeRecords}
                submissionKey={submissionKey}
              />
              {staticCard(others(item.errors.slice(position + 1)))}
            </>
          );
        }

        case "assistant": {
          const result = childResultDialog(item.message, renderChatId);
          const assistantId = item.message.message_id;
          const archived = historyOffset !== undefined;
          return (
            <>
              {isInterruptedAssistant(item.message) && (
                <Text size="1">
                  Interrupted output — not included in the next request
                </Text>
              )}
              <CommittedAnchor messageId={assistantId} archived={archived}>
                <AssistantInput
                  message={item.message.content}
                  agentName={agentName}
                  atMs={messageTime(item.message)}
                  resultDialog={result ?? undefined}
                  bodyContent={
                    isRichReviewContribution(item.message.extra) ? (
                      <ReviewChatContribution
                        extra={item.message.extra}
                        chatId={renderChatId}
                        fallback={<Markdown>{item.message.content}</Markdown>}
                      />
                    ) : undefined
                  }
                  reasoningContent={item.message.reasoning_content}
                  thinkingBlocks={item.message.thinking_blocks}
                  view={item.view}
                  toolCalls={item.message.tool_calls}
                  serverExecutedTools={item.message.server_executed_tools}
                  serverContentBlocks={item.message.server_content_blocks}
                  citations={item.message.citations}
                  messageId={item.message.message_id}
                  onBranch={isCompanionChat ? undefined : handleBranch}
                  onDelete={
                    isCompanionChat ||
                    (assistantId !== undefined &&
                      rewindGuard?.anchored(assistantId))
                      ? undefined
                      : handleDelete
                  }
                  contextFilesByToolId={item.contextFilesByToolId}
                  diffsByToolId={item.diffsByToolId}
                  jobResultsByToolId={item.jobResultsByToolId}
                  usage={item.message.usage}
                  isStreaming={item.isStreaming}
                  threadId={renderChatId}
                />
              </CommittedAnchor>
              {!item.isStreaming && (
                <MessageCollaborationBar
                  messageId={assistantId}
                  archived={archived}
                />
              )}
            </>
          );
        }

        case "user": {
          const job = parseToolJobReceipt(item.message.extra?.tool_job);
          const completion =
            job?.chat_id === renderChatId && isTerminalToolJob(job.status)
              ? job
              : null;
          const userId = item.message.message_id;
          const archived = historyOffset !== undefined;
          // Editing rewrites this row and everything after it: refuse when
          // that would change or erase a discussion anchor; Branch instead.
          const rewindLocked =
            userId !== undefined && rewindGuard?.rewindBlocked(userId) === true;
          return (
            <>
              <CommittedAnchor messageId={userId} archived={archived}>
                <UserInput
                  chatId={renderChatId}
                  author={item.message.author}
                  onEdit={
                    isCompanionChat ||
                    completion !== null ||
                    !onEditMessage ||
                    rewindLocked
                      ? undefined
                      : (messageId) =>
                          onEditMessage(messageId, item.message.content)
                  }
                  editing={
                    editingMessageId === item.message.message_id &&
                    editingMessageId !== undefined
                  }
                  bodyContent={
                    completion && typeof item.message.content === "string" ? (
                      <>
                        {isRichReviewContribution(item.message.extra) ? (
                          <ReviewChatContribution
                            extra={item.message.extra}
                            chatId={renderChatId}
                            fallback={
                              <Markdown>{item.message.content}</Markdown>
                            }
                          />
                        ) : (
                          <Markdown>{item.message.content}</Markdown>
                        )}
                        <ToolJobCompletionCard receipt={completion} />
                      </>
                    ) : typeof item.message.content === "string" &&
                      isRichReviewContribution(item.message.extra) ? (
                      <ReviewChatContribution
                        extra={item.message.extra}
                        chatId={renderChatId}
                        fallback={<Markdown>{item.message.content}</Markdown>}
                      />
                    ) : undefined
                  }
                  messageId={item.message.message_id}
                  onBranch={isCompanionChat ? undefined : handleBranch}
                  onDelete={
                    isCompanionChat ||
                    (userId !== undefined && rewindGuard?.anchored(userId))
                      ? undefined
                      : handleDelete
                  }
                >
                  {item.message.content}
                </UserInput>
              </CommittedAnchor>
              <MessageCollaborationBar
                messageId={userId}
                align="end"
                archived={archived}
              />
            </>
          );
        }

        case "context_files": {
          if (item.toolCallId === "buddy_project_memory_pulse") {
            return (
              <BuddyPulseContent key={item.key} rawExtra={item.rawExtra} />
            );
          }

          const stateKey = `context_files:${item.toolCallId ?? item.key}`;
          return (
            <ContextFiles
              files={item.files}
              toolCallId={item.toolCallId}
              open={collapsibleState.isOpen(stateKey)}
              onOpenChange={(open) => collapsibleState.setOpen(stateKey, open)}
            />
          );
        }

        case "diff_group": {
          const stateKey = `diff_group:${item.key}`;
          return (
            <GroupedDiffs
              diffs={item.diffs}
              open={collapsibleState.isOpen(stateKey)}
              onOpenChange={(open) => collapsibleState.setOpen(stateKey, open)}
            />
          );
        }

        case "system":
          return <SystemPrompt content={item.content} />;

        case "skill_activated":
          return (
            <SkillActivatedCard
              key={item.key}
              name={item.name}
              body={item.body}
              allowedTools={item.allowedTools}
              modelOverride={item.modelOverride}
              origin={item.origin}
            />
          );

        case "skill_report":
          return (
            <SkillReportCard
              key={item.key}
              skillName={item.skillName}
              report={item.report}
              storeKey={`sr:${item.key}`}
            />
          );

        case "summarization":
          return (
            <SummarizationMessageCard key={item.key} message={item.message} />
          );

        case "tool_job_result":
          return <ToolJobResult key={item.key} result={item.result} />;

        case "event": {
          if (item.dialog)
            return <AgentDialog key={item.key} {...item.dialog} />;
          const mail = peerMailOf(item.event);
          if (mail !== null) {
            return (
              <PeerMailBubble key={item.key} event={item.event} mail={mail} />
            );
          }
          return (
            <EventRow
              key={item.key}
              event={item.event}
              run={item.run}
              onOpenProcessOutput={handleProcessCompletedClick}
            />
          );
        }

        default:
          return null;
      }
    },
    [
      handleBranch,
      handleDelete,
      handleProcessCompletedClick,
      agentName,
      onEditMessage,
      editingMessageId,
      collapsibleState,
      renderChatId,
      onRetryGeneration,
      episodeErrors,
      retryErrorIndex,
      statusHosts,
      liveRecovery,
      liveHostIndex,
      liveCardErrors,
      earlierEpisodeErrors,
      representedErrorTexts,
      archivedEpisodeRecords,
      submissionKey,
      isCompanionChat,
      rewindGuard,
    ],
  );

  const previousTail = useRef<{ session: string; key: string }>();
  const fold = useMemo(() => {
    const prior = previousTail.current;
    if (
      !isStreaming ||
      !following ||
      trace ||
      prior?.session !== sessionKey ||
      lastRow?.key === prior.key
    )
      return;
    for (let i = transcriptItems.length - 1; i >= 0; i--) {
      const row = transcriptItems[i];
      if (row.type === "user") break;
      if (
        row.type === "tool_run" &&
        row.owners.some(({ owner }) => owner.key === prior.key)
      )
        return row.key;
    }
  }, [transcriptItems, isStreaming, following, trace, sessionKey, lastRow]);
  React.useLayoutEffect(() => {
    previousTail.current =
      lastRow?.type === "assistant" && lastRow.isStreaming
        ? { session: sessionKey, key: lastRow.key }
        : undefined;
  }, [lastRow, sessionKey]);

  const renderTranscriptItem = useCallback(
    (row: TranscriptDisplayItem | ArchivedChatRow): React.ReactNode => {
      const item = row.type === "archived" ? row.item : row;
      if (!item && row.type === "archived") {
        return (
          <Skeleton
            data-history-placeholder=""
            className={styles.historyPlaceholder}
            height={`${row.height}px`}
          />
        );
      }
      if (!item) return null;
      const render =
        row.type === "archived"
          ? (member: DisplayItem) =>
              renderDisplayItem(member, row.messageOffset)
          : renderDisplayItem;
      const content =
        item.type === "tool_run" ? (
          <ToolRunGroup
            group={item}
            folding={row.type !== "archived" && item.key === fold}
            threadId={renderChatId}
            renderMember={render}
            revealKey={reveal?.rowKey === row.key ? reveal.key : undefined}
            revealNonce={
              reveal?.rowKey === row.key ? reveal.jump.nonce : undefined
            }
          />
        ) : (
          render(item)
        );
      const feedIds = feedPlacement.byRow.get(row.key);
      const anchored = feedIds ? (
        <>
          {content}
          <ChatFeeds chatId={renderChatId} feedIds={feedIds} />
        </>
      ) : (
        content
      );
      return row.type === "archived" ? (
        <ArchivedResults.Provider value={row.results}>
          {anchored}
        </ArchivedResults.Provider>
      ) : (
        anchored
      );
    },
    [renderChatId, renderDisplayItem, reveal, fold, feedPlacement.byRow],
  );

  if (subscriptionFailure && !keepsTranscript) {
    return (
      <Flex
        direction="column"
        className={`${styles.content} ${styles.chatColumn}`}
        data-element="ChatContent"
        p="2"
        gap="1"
      >
        <ErrorState
          variant="full"
          title="This chat could not be opened"
          description={subscriptionFailure}
          data-testid="chat-subscription-failure"
          retry={
            <Button
              variant="soft"
              onClick={() =>
                dispatch(requestSseRefresh({ chatId: renderChatId }))
              }
            >
              Retry
            </Button>
          }
        />
      </Flex>
    );
  }

  if (showLoading || leaving || historyWindow.loadingRestore) {
    const onScroll = historyWindow.loadingRestore ? cancelRestore : undefined;
    return (
      <Flex
        direction="column"
        className={`${styles.content} ${styles.chatColumn}`}
        data-element="ChatContent"
        p="2"
        gap="1"
      >
        <div
          onWheel={onScroll}
          onTouchMove={onScroll}
          className={styles.chatColumn}
        >
          <ChatLoading />
        </div>
      </Flex>
    );
  }

  const bar = (
    <TrajectoryBar
      key={renderChatId}
      chatId={renderChatId}
      rows={chatListItems}
      nav={navigation}
      terminalAvailable={terminalAvailable}
      partial={historyWindow.partial}
      presentation={presentation}
      actions={collaboration ? <TeamEntry /> : undefined}
    />
  );
  if (
    messages.length === 0 &&
    !hasOlderHistory &&
    !visibleCompression &&
    (!recovery || recovery.state === "succeeded")
  ) {
    return (
      <Flex
        direction="column"
        ref={navigation.root}
        className={styles.chatRoot}
        data-element="ChatContent"
      >
        {bar}
        {!trace && preload}
        {!trace && (
          <Container flexGrow="1" minHeight="0">
            <PlaceHolderText />
          </Container>
        )}
      </Flex>
    );
  }

  return (
    <ChatThreadProvider chatId={renderChatId}>
      <CollapsibleStoreProvider value={disclosures.store}>
        <SelectionToolbar key={renderChatId} root={navigation.root} />
        <Flex
          direction="column"
          ref={navigation.root}
          data-stream-phase={
            isStreaming && !visibleCompression ? phase : undefined
          }
          data-presentation={trace ? undefined : presentationMode}
          className={styles.chatRoot}
          data-element="ChatContent"
        >
          {bar}
          {/* Keep the startup row visible even when only the history tail is mounted. */}
          {!trace && preload && (
            <Box px="2" pt="2" pb="1" flexShrink="0">
              {preload}
            </Box>
          )}
          <Box className={styles.transcriptScrollRegion}>
            <ShowInTraceContext.Provider
              value={trace ? null : navigation.showInTrace}
            >
              <InlineActivityContext.Provider value={report}>
                <LatestScript.Provider value={latestScript}>
                  <TranscriptPresentationContext.Provider
                    value={presentationState}
                  >
                    <VirtualizedChatList
                      key={`${disclosures.sessionKey}:${
                        trace ? "trace" : "conversation"
                      }`}
                      onLeave={(wrapper) =>
                        reading.save(
                          capture(wrapper, chatListItems, trace),
                          disclosures.values,
                          project.boundaries(),
                        )
                      }
                      onUserInput={
                        reading.position ? reading.finish : undefined
                      }
                      jump={reveal?.jump}
                      keepRestore={reading.returning}
                      items={chatListItems}
                      hasOlderHistory={hasOlderHistory}
                      alignToBottom={historyWindow.hasUnloadedOlder}
                      firstItemIndex={historyWindow.firstItemIndex}
                      onRangeChanged={handleRangeChanged}
                      onStartReached={historyWindow.onStartReached}
                      onHistoryEdge={historyWindow.onHistoryEdge}
                      onItemMeasured={historyWindow.onItemMeasured}
                      renderItem={renderTranscriptItem}
                      estimateItemHeight={estimateChatListRowHeight}
                      initialScrollIndex={initialScrollIndex}
                      onFollowingChange={onFollowingChange}
                      renderFollow={trace ? undefined : renderFollow}
                      footer={trace ? undefined : virtuosoFooter}
                      header={trace ? undefined : virtuosoHeader}
                      isStreaming={isStreaming}
                    />
                  </TranscriptPresentationContext.Provider>
                </LatestScript.Provider>
              </InlineActivityContext.Provider>
            </ShowInTraceContext.Provider>

            {historyWindow.loadingOlder && (
              <div
                className={styles.historyProgress}
                role="status"
                aria-label="Loading earlier messages"
                aria-busy="true"
              >
                <Skeleton height="var(--rf-space-1)" radius="pill" />
              </div>
            )}
            <Box className={styles.floatingLinks}>
              <ScrollArea scrollbars="horizontal">
                <Flex align="start" gap="3" pb="2">
                  {shouldConfigButtonBeVisible && (
                    <Button
                      title="Return to configuration page"
                      onClick={handleReturnToConfigurationClick}
                      size="sm"
                      variant="soft"
                    >
                      Return
                    </Button>
                  )}
                  <ChatLinks />
                </Flex>
              </ScrollArea>
            </Box>
          </Box>
          {/* Below the transcript, so the text being read does not move. */}
          {historyWindow.retryHistory && (
            <Flex
              role="alert"
              align="center"
              justify="center"
              gap="2"
              px="2"
              py="1"
              flexShrink="0"
            >
              <Text size="2" className="rf-min-w-0 rf-wrap-anywhere">
                Could not load earlier messages.
              </Text>
              <Button
                size="sm"
                variant="soft"
                aria-label="Retry loading history"
                onClick={historyWindow.retryHistory}
              >
                Retry
              </Button>
            </Flex>
          )}
          {subscriptionFailure && (
            <Flex
              role="alert"
              align="center"
              justify="center"
              gap="2"
              px="2"
              py="1"
              flexShrink="0"
            >
              <Text size="2" className="rf-min-w-0 rf-wrap-anywhere">
                Live updates stopped. {subscriptionFailure}
              </Text>
              <Button
                size="sm"
                variant="soft"
                onClick={() =>
                  dispatch(requestSseRefresh({ chatId: renderChatId }))
                }
              >
                Retry
              </Button>
            </Flex>
          )}
        </Flex>
      </CollapsibleStoreProvider>
    </ChatThreadProvider>
  );
};

ChatContent.displayName = "ChatContent";
