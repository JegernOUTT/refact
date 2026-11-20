import {
  setContentTaskView,
  setContentCard,
} from "../Workspace/workspaceSlice";
import React, { useCallback, useState, useEffect, useMemo } from "react";
import { useStore } from "react-redux";
import type { AppStore } from "../../app/store";
import { Flex, Box, Text } from "@radix-ui/themes";
import {
  Badge,
  Button,
  Dialog,
  Icon,
  IconButton,
  Popover,
  StatusDot,
  Tabs,
  Tooltip,
} from "../../components/ui";
import { Checkbox } from "../../components/Checkbox";
import {
  ChevronDown,
  FileText,
  GitBranch,
  ListChecks,
  Plus,
  Target,
  X,
} from "lucide-react";
import { AgentStatusDot } from "./AgentStatusDot";
import { ScrollArea } from "../../components/ScrollArea";
import { ChatLoading } from "../../components/ChatContent/ChatLoading";
import { useAppDispatch, useAppSelector } from "../../hooks";
import { pop } from "../Pages/pagesSlice";
import { usePaneSurfaceActive } from "../Workspace/PaneHeaderContext";
import { KanbanBoard } from "./KanbanBoard";
import { BoardOwnerPanel } from "./BoardOwnerPanel";
import {
  useGetTaskQuery,
  useGetBoardQuery,
  useListTaskTrajectoriesQuery,
  useCreatePlannerChatMutation,
  useDeletePlannerChatMutation,
  BoardCard,
  tasksApi,
  taskErrorMessage,
  type TaskBoard,
  type TrajectoryInfo,
} from "../../services/refact/tasks";
import { getEngineEndpointIdentity } from "../../services/refact/apiUrl";
import { Markdown } from "../../components/Markdown";
import { ModeMenuItem } from "../../components/ChatForm/ModeSelect";
import modeSelectStyles from "../../components/ChatForm/ModeSelect.module.css";
import styles from "./Tasks.module.css";
import cardManagementStyles from "./CardManagement.module.css";
import { Chat } from "../Chat";
import { selectConfig } from "../Config/configSlice";
import {
  ChatThreadProvider,
  createChatWithId,
  setThreadWorktree,
  switchToThread,
} from "../Chat/Thread";
import {
  openTask,
  addPlannerChat,
  removePlannerChat,
  restorePlannerChat,
  selectOpenTasksFromRoot,
  setTaskActiveChat,
  selectTaskActiveChat,
  updatePlannerChat,
  PlannerInfo,
} from "./tasksSlice";
import {
  selectCurrentThreadId,
  selectRuntimeById,
  selectThreadById,
} from "../Chat/Thread";
import { getStatusFromSessionState } from "../../utils/sessionStatus";
import { useGetChatModesQuery } from "../../services/refact/chatModes";
import { InternalLinkProvider } from "../../contexts/InternalLinkContext";
import type { InternalLinkOrigin } from "../../contexts/InternalLinkContext";
import { parseRefactLink } from "../../contexts/internalLinkUtils";
import { useInternalNavigation } from "../../hooks/useInternalNavigation";
import {
  useDeleteWorktreeMutation,
  useListWorktreesQuery,
  useOpenWorktreeMutation,
  type MergeWorktreeResponse,
  type WorktreeRecordView,
} from "../../services/refact";
import {
  sendUserMessage,
  updateChatParams,
} from "../../services/refact/chatCommands";
import { useCopyToClipboard } from "../../hooks/useCopyToClipboard";
import { useEventsBusForIDE } from "../../hooks/useEventBusForIDE";
import {
  BranchIcon,
  WorktreeDiffPanel,
  MergeWorktreeModal,
  WorktreeStatusBadge,
  buildWorktreeConflictPrompt,
  worktreeErrorText,
  type WorktreeConflictHandoff,
} from "../Worktrees";
import {
  loadTaskWorkspaceTab,
  saveTaskWorkspaceTab,
  type TaskWorkspaceTab,
} from "../../utils/chatUiPersistence";
import { MemoryInboxPanel } from "./TaskMemories/MemoryInboxPanel";
import { DocumentsPanel } from "./TaskDocuments/DocumentsPanel";
import { TaskGoalPanel } from "./TaskGoalPanel";
import { CardCommentsSection } from "./CardComments";
import { CardEditorDialog } from "./CardEditorDialog";
import { CardEvidencePanel } from "./CardEvidencePanel";
import { CardWorkflowRequests } from "./CardWorkflowRequests";
import type { CardEditTarget } from "./cardForm";
import { isLinkedTaskChat, taskChatKindLabel } from "./linkedChat";
import {
  isActionableWorktree,
  resolveCardWorktree,
  worktreeLabel,
  type CardWorktreeTarget,
} from "./TaskWorkspaceWorktree";

type ActiveChat =
  | { type: "planner"; chatId: string }
  | { type: "agent"; cardId: string; chatId: string }
  | null;

const useAppStore = useStore.withTypes<AppStore>();

function isListedLinkedChat(traj: TrajectoryInfo, ownerId?: string): boolean {
  const role = traj.task_role ?? (traj.id === ownerId ? "planner" : undefined);
  return isLinkedTaskChat(traj.mode, role);
}

const LEGACY_WORKTREE_TOOLTIP =
  "This worktree was created before the registry; recreate it via `restart_agent(mode=fresh)` to enable actions.";
const EMPTY_LINKED_CARDS: string[] = [];

interface PlannerPanelProps {
  plannerChats: PlannerInfo[];
  activeChat: ActiveChat;
  linkedCardsByPlanner: Map<string, string[]>;
  onSelectPlanner: (chatId: string) => void;
  onRemovePlanner: (chatId: string) => void;
  removeDisabled?: boolean;
}

interface PlannerItemProps {
  planner: PlannerInfo;
  isSelected: boolean;
  linkedCardIds?: string[];
  onSelect: () => void;
  onRemove: () => void;
  removeDisabled?: boolean;
}

function formatPlannerDate(dateStr: string): string {
  if (!dateStr) return "";
  try {
    const date = new Date(dateStr);
    return date.toLocaleDateString(undefined, {
      month: "short",
      day: "numeric",
      hour: "2-digit",
      minute: "2-digit",
    });
  } catch {
    return "";
  }
}

function formatAgentChatTitle(
  cardId: string | undefined,
  cardTitle: string,
): string {
  return cardId ? `Agent: ${cardId} ${cardTitle}` : `Agent: ${cardTitle}`;
}

function parsePlannerDeleteError(err: unknown): string {
  if (
    typeof err === "object" &&
    err &&
    "status" in err &&
    err.status === 409 &&
    "data" in err &&
    typeof err.data === "object" &&
    err.data &&
    "agent_refs" in err.data &&
    Array.isArray(err.data.agent_refs)
  ) {
    const references = err.data.agent_refs
      .flatMap((ref: unknown) =>
        typeof ref === "object" &&
        ref &&
        "chat_id" in ref &&
        typeof ref.chat_id === "string"
          ? [ref.chat_id]
          : [],
      )
      .join(", ");
    return `${taskErrorMessage(err)}${
      references ? `: ${references}` : ""
    }. Keep this planner while agents reference it. Review the linked agent chats before deleting it.`;
  }
  return taskErrorMessage(err);
}

function sameWaitingCards(a?: string[], b?: string[]): boolean {
  if (a === b) return true;
  const left = a ?? [];
  const right = b ?? [];
  if (left.length !== right.length) return false;
  for (let i = 0; i < left.length; i += 1) {
    if (left[i] !== right[i]) return false;
  }
  return true;
}

const cardStatusTone = (
  column: string,
): React.ComponentProps<typeof Badge>["tone"] => {
  if (column === "done") return "success";
  if (column === "failed") return "danger";
  if (column === "doing") return "accent";
  return "muted";
};

const workspaceTabIndex = (tab: TaskWorkspaceTab): number => {
  if (tab === "chat") return 1;
  if (tab === "memories") return 2;
  if (tab === "documents") return 3;
  return 0;
};

const isTaskWorkspaceTab = (value: string): value is TaskWorkspaceTab =>
  value === "board" ||
  value === "chat" ||
  value === "memories" ||
  value === "documents";

export const PlannerItem: React.FC<PlannerItemProps> = ({
  planner,
  isSelected,
  linkedCardIds = EMPTY_LINKED_CARDS,
  onSelect,
  onRemove,
  removeDisabled,
}) => {
  const thread = useAppSelector((state) => selectThreadById(state, planner.id));
  const runtime = useAppSelector((state) =>
    selectRuntimeById(state, planner.id),
  );
  const title = thread?.title ?? planner.title;
  const hasGeneratedTitle =
    title && title !== "New Chat" && title.trim() !== "";
  const displayTitle = hasGeneratedTitle
    ? title
    : formatPlannerDate(planner.createdAt);

  const sessionState = runtime?.session_state ?? planner.sessionState;
  const statusDot = getStatusFromSessionState(sessionState);
  const mode = planner.mode ?? thread?.mode;
  const isLinked = isLinkedTaskChat(mode, thread?.task_meta?.role);
  const showModeBadge = Boolean(mode) && (isLinked || isLinkedTaskChat(mode));
  const isWaiting = sessionState === "waiting_user_input";
  const waitingCards = planner.waitingForCardIds ?? [];
  const showWaitingChips = isWaiting && waitingCards.length > 0;
  const visibleCards = waitingCards.slice(0, 5);
  const hiddenCount = Math.max(0, waitingCards.length - 5);
  const visibleLinkedCards = linkedCardIds.slice(0, 4);
  const hiddenLinkedCount = Math.max(0, linkedCardIds.length - 4);

  return (
    <Box
      className={`${styles.panelItem} rf-pressable ${
        isSelected ? styles.panelItemSelected : ""
      }`}
      role="button"
      tabIndex={0}
      aria-label={`Open chat ${displayTitle}`}
      onClick={onSelect}
      onKeyDown={(e) => {
        if (e.key === "Enter" || e.key === " ") {
          e.preventDefault();
          onSelect();
        }
      }}
    >
      <div className={styles.panelItemLead}>
        <StatusDot
          status={statusDot}
          size="medium"
          pulse={statusDot === "in_progress"}
        />
      </div>
      <Box className={styles.panelItemContent}>
        <div className={styles.panelItemTitleRow}>
          {isLinked && (
            <Badge
              tone="accent"
              className={styles.agentItemBadge}
              title="Chat linked to this task; it is not the task planner"
            >
              Linked chat
            </Badge>
          )}
          {showModeBadge && (
            <Badge tone="muted" className={styles.agentItemBadge}>
              {mode}
            </Badge>
          )}
          <Text size="1" className={styles.panelItemTitle}>
            {displayTitle}
          </Text>
        </div>
        {linkedCardIds.length > 0 && (
          <Flex
            gap="1"
            wrap="wrap"
            align="center"
            className={styles.plannerLinkedCards}
            data-testid={`planner-linked-cards-${planner.id}`}
          >
            {visibleLinkedCards.map((cardId) => (
              <Badge
                key={cardId}
                tone="muted"
                className={styles.agentItemBadge}
                title={`Spawned agent for ${cardId}`}
              >
                {cardId}
              </Badge>
            ))}
            {hiddenLinkedCount > 0 && (
              <Text size="1" color="gray" className={styles.plannerWaitingMore}>
                +{hiddenLinkedCount}
              </Text>
            )}
          </Flex>
        )}
        {showWaitingChips && (
          <Flex
            gap="1"
            wrap="nowrap"
            align="center"
            className={styles.plannerWaitingChips}
            data-testid={`planner-waiting-chips-${planner.id}`}
          >
            {visibleCards.map((cardId) => (
              <Badge
                key={cardId}
                tone="warning"
                title={`Waiting for ${cardId}`}
              >
                {cardId}
              </Badge>
            ))}
            {hiddenCount > 0 && (
              <Text size="1" color="gray" className={styles.plannerWaitingMore}>
                … and {hiddenCount} more
              </Text>
            )}
          </Flex>
        )}
      </Box>
      <Tooltip content="Delete chat">
        <span>
          <IconButton
            size="sm"
            variant="ghost"
            aria-label="Delete chat"
            icon={X}
            disabled={removeDisabled}
            onKeyDown={(e) => e.stopPropagation()}
            onClick={(e) => {
              e.stopPropagation();
              onRemove();
            }}
          />
        </span>
      </Tooltip>
    </Box>
  );
};

const PlannerPanel: React.FC<PlannerPanelProps> = ({
  plannerChats,
  activeChat,
  linkedCardsByPlanner,
  onSelectPlanner,
  onRemovePlanner,
  removeDisabled,
}) => {
  return (
    <Box className={styles.panelList}>
      <Box className={styles.panelContent}>
        {plannerChats.length === 0 ? (
          <Flex align="center" justify="center" className={styles.emptyState}>
            <Text size="1" color="gray">
              No chats yet
            </Text>
          </Flex>
        ) : (
          <ScrollArea
            className={styles.panelScrollArea}
            data-testid="planner-panel-scroll-owner"
            scrollbars="vertical"
          >
            <Flex direction="column" gap="1" className="rf-stagger">
              {plannerChats.map((planner) => (
                <PlannerItem
                  key={planner.id}
                  planner={planner}
                  isSelected={
                    activeChat?.type === "planner" &&
                    activeChat.chatId === planner.id
                  }
                  linkedCardIds={
                    linkedCardsByPlanner.get(planner.id) ?? EMPTY_LINKED_CARDS
                  }
                  onSelect={() => onSelectPlanner(planner.id)}
                  onRemove={() => onRemovePlanner(planner.id)}
                  removeDisabled={removeDisabled}
                />
              ))}
            </Flex>
          </ScrollArea>
        )}
      </Box>
    </Box>
  );
};

type AgentChatStatus = "doing" | "done" | "failed" | "regressed" | "paused";

interface AgentChatEntry {
  card: BoardCard;
  status: AgentChatStatus;
}

function agentChatEntries(cards: BoardCard[]): AgentChatEntry[] {
  const byColumn = (
    column: Exclude<AgentChatStatus, "paused">,
  ): AgentChatEntry[] =>
    cards
      .filter((card) => card.column === column && card.agent_chat_id)
      .map((card) => ({
        card,
        status: card.column === "doing" && card.paused_at ? "paused" : column,
      }));
  return [
    ...byColumn("doing"),
    ...byColumn("done"),
    ...byColumn("failed"),
    ...byColumn("regressed"),
  ];
}

interface AgentItemProps {
  card: BoardCard;
  status: AgentChatStatus;
  isSelected: boolean;
  onSelect: () => void;
}

const AgentItem: React.FC<AgentItemProps> = ({
  card,
  status,
  isSelected,
  onSelect,
}) => {
  return (
    <Box
      className={`${styles.panelItem} rf-pressable ${
        isSelected ? styles.panelItemSelected : ""
      }`}
      role="button"
      tabIndex={0}
      aria-label={`Open agent chat ${card.id} ${card.title}`}
      onClick={onSelect}
      onKeyDown={(e) => {
        if (e.key === "Enter" || e.key === " ") {
          e.preventDefault();
          onSelect();
        }
      }}
    >
      <div className={styles.panelItemLead}>
        {status === "paused" || status === "regressed" ? (
          <StatusDot
            status={status === "paused" ? "paused" : "error"}
            size="medium"
            aria-label={
              status === "paused" ? "Paused agent" : "Regressed agent"
            }
          />
        ) : (
          <AgentStatusDot status={status} size="medium" />
        )}
      </div>
      <Flex align="center" gap="1" className={styles.panelItemContent}>
        <Badge tone="muted" className={styles.agentItemBadge}>
          {card.id}
        </Badge>
        <Text size="1" className={styles.panelItemTitle}>
          {card.title}
        </Text>
        {(status === "paused" || status === "regressed") && (
          <Badge tone={status === "paused" ? "warning" : "danger"}>
            {status === "paused" ? "Paused" : "Regressed"}
          </Badge>
        )}
      </Flex>
    </Box>
  );
};

interface AgentsPanelProps {
  cards: BoardCard[];
  activeChat: ActiveChat;
  onSelectAgent: (cardId: string, chatId: string) => void;
}

const AgentsPanel: React.FC<AgentsPanelProps> = ({
  cards,
  activeChat,
  onSelectAgent,
}) => {
  const agents = agentChatEntries(cards);

  return (
    <Box className={styles.panelList}>
      <Box className={styles.panelContent}>
        {agents.length === 0 ? (
          <Flex align="center" justify="center" className={styles.emptyState}>
            <Text size="1" color="gray">
              No task agents yet
            </Text>
          </Flex>
        ) : (
          <ScrollArea
            className={styles.panelScrollArea}
            data-testid="agents-panel-scroll-owner"
            scrollbars="vertical"
          >
            <Flex direction="column" gap="1" className="rf-stagger">
              {agents.map(({ card, status }) => (
                <AgentItem
                  key={card.id}
                  card={card}
                  status={status}
                  isSelected={
                    activeChat?.type === "agent" &&
                    activeChat.cardId === card.id
                  }
                  onSelect={() =>
                    card.agent_chat_id &&
                    onSelectAgent(card.id, card.agent_chat_id)
                  }
                />
              ))}
            </Flex>
          </ScrollArea>
        )}
      </Box>
    </Box>
  );
};

interface BoardRailProps {
  plannerChats: PlannerInfo[];
  cards: BoardCard[];
  activeChat: ActiveChat;
  linkedCardsByPlanner: Map<string, string[]>;
  onSelectPlanner: (chatId: string) => void;
  onRemovePlanner: (chatId: string) => void;
  removeDisabled?: boolean;
  onSelectAgent: (cardId: string, chatId: string) => void;
}

const BoardRail: React.FC<BoardRailProps> = ({
  plannerChats,
  cards,
  activeChat,
  linkedCardsByPlanner,
  onSelectPlanner,
  onRemovePlanner,
  removeDisabled,
  onSelectAgent,
}) => {
  const agentChats = cards.filter((card) => card.agent_chat_id);
  const doneAgentChats = agentChats.filter((card) => card.column === "done");

  return (
    <aside className={styles.boardRail} aria-label="Chats and task agents">
      <div className={styles.railGroupHeader}>
        <Text
          size="1"
          weight="bold"
          color="gray"
          className={styles.sectionHeaderLabel}
        >
          Chats
        </Text>
        <Flex align="center" gap="2" className={styles.sectionHeaderMeta}>
          <Badge tone="muted">{plannerChats.length}</Badge>
        </Flex>
      </div>
      <PlannerPanel
        plannerChats={plannerChats}
        activeChat={activeChat}
        linkedCardsByPlanner={linkedCardsByPlanner}
        onSelectPlanner={onSelectPlanner}
        onRemovePlanner={onRemovePlanner}
        removeDisabled={removeDisabled}
      />
      <div className={styles.railGroupHeader}>
        <Text
          size="1"
          weight="bold"
          color="gray"
          className={styles.sectionHeaderLabel}
        >
          Task Agents
        </Text>
        <Flex align="center" gap="2" className={styles.sectionHeaderMeta}>
          <Badge tone="muted">
            {doneAgentChats.length}/{agentChats.length}
          </Badge>
        </Flex>
      </div>
      <AgentsPanel
        cards={cards}
        activeChat={activeChat}
        onSelectAgent={onSelectAgent}
      />
    </aside>
  );
};

interface ChatSwitcherProps {
  label: string;
  plannerChats: PlannerInfo[];
  cards: BoardCard[];
  activeChat: ActiveChat;
  linkedCardsByPlanner: Map<string, string[]>;
  onSelectPlanner: (chatId: string) => void;
  onRemovePlanner: (chatId: string) => void;
  removeDisabled?: boolean;
  onSelectAgent: (cardId: string, chatId: string) => void;
}

const ChatSwitcher: React.FC<ChatSwitcherProps> = ({
  label,
  plannerChats,
  cards,
  activeChat,
  linkedCardsByPlanner,
  onSelectPlanner,
  onRemovePlanner,
  removeDisabled,
  onSelectAgent,
}) => {
  const [open, setOpen] = useState(false);
  const agents = agentChatEntries(cards);
  const activeAgent =
    activeChat?.type === "agent"
      ? agents.find(({ card }) => card.id === activeChat.cardId)
      : undefined;

  return (
    <Popover open={open} onOpenChange={setOpen}>
      <Popover.Trigger asChild>
        <button
          type="button"
          className={styles.chatSwitcherTrigger}
          aria-label="Switch chat"
          title="Switch chat"
        >
          {activeAgent &&
            (activeAgent.status === "paused" ||
            activeAgent.status === "regressed" ? (
              <StatusDot
                status={activeAgent.status === "paused" ? "paused" : "error"}
                size="small"
                aria-label={
                  activeAgent.status === "paused"
                    ? "Paused agent"
                    : "Regressed agent"
                }
              />
            ) : (
              <AgentStatusDot status={activeAgent.status} size="small" />
            ))}
          <Text size="1" className={styles.chatSwitcherLabel}>
            {label}
          </Text>
          <ChevronDown size={15} className={styles.chatSwitcherChevron} />
        </button>
      </Popover.Trigger>
      <Popover.Content
        align="end"
        sideOffset={6}
        maxWidth="340px"
        className={styles.chatSwitcherContent}
      >
        <Text
          size="1"
          weight="bold"
          color="gray"
          className={styles.sectionHeaderLabel}
        >
          Chats
        </Text>
        {plannerChats.length === 0 ? (
          <Text size="1" color="gray">
            No chats yet
          </Text>
        ) : (
          <Flex direction="column" gap="1">
            {plannerChats.map((planner) => (
              <PlannerItem
                key={planner.id}
                planner={planner}
                isSelected={
                  activeChat?.type === "planner" &&
                  activeChat.chatId === planner.id
                }
                linkedCardIds={
                  linkedCardsByPlanner.get(planner.id) ?? EMPTY_LINKED_CARDS
                }
                onSelect={() => {
                  setOpen(false);
                  onSelectPlanner(planner.id);
                }}
                onRemove={() => {
                  setOpen(false);
                  onRemovePlanner(planner.id);
                }}
                removeDisabled={removeDisabled}
              />
            ))}
          </Flex>
        )}
        {agents.length > 0 && (
          <>
            <Text
              size="1"
              weight="bold"
              color="gray"
              className={styles.sectionHeaderLabel}
            >
              Task Agents
            </Text>
            <Flex direction="column" gap="1">
              {agents.map(({ card, status }) => (
                <AgentItem
                  key={card.id}
                  card={card}
                  status={status}
                  isSelected={
                    activeChat?.type === "agent" &&
                    activeChat.cardId === card.id
                  }
                  onSelect={() => {
                    if (!card.agent_chat_id) return;
                    setOpen(false);
                    onSelectAgent(card.id, card.agent_chat_id);
                  }}
                />
              ))}
            </Flex>
          </>
        )}
      </Popover.Content>
    </Popover>
  );
};

interface NewChatModeButtonProps {
  disabled?: boolean;
  onCreate: (mode: string) => void;
}

const EXCLUDED_NEW_CHAT_MODES = new Set(["task_planner", "task_agent"]);

const NewChatModeButton: React.FC<NewChatModeButtonProps> = ({
  disabled,
  onCreate,
}) => {
  const [open, setOpen] = useState(false);
  const { data } = useGetChatModesQuery(undefined);
  const modes = useMemo(
    () =>
      (data?.modes ?? []).filter(
        (mode) => !EXCLUDED_NEW_CHAT_MODES.has(mode.id),
      ),
    [data],
  );

  return (
    <Popover open={open} onOpenChange={setOpen}>
      <Popover.Trigger asChild>
        <button
          type="button"
          className={styles.headerActionButton}
          disabled={disabled}
          aria-label="New chat"
          title="Create a linked chat without changing the board owner"
        >
          <Plus size={15} />
          <Text size="1">Chat</Text>
          <ChevronDown size={15} className={styles.chatSwitcherChevron} />
        </button>
      </Popover.Trigger>
      <Popover.Content
        align="end"
        sideOffset={6}
        maxWidth="320px"
        className={styles.chatSwitcherContent}
      >
        <Text
          size="1"
          weight="bold"
          color="gray"
          className={styles.sectionHeaderLabel}
        >
          New linked chat
        </Text>
        {modes.length === 0 ? (
          <Text size="1" color="gray">
            No modes available
          </Text>
        ) : (
          <div className={modeSelectStyles.modeList}>
            {modes.map((mode) => (
              <ModeMenuItem
                key={mode.id}
                mode={mode}
                isSelected={false}
                onSelect={() => {
                  setOpen(false);
                  onCreate(mode.id);
                }}
              />
            ))}
          </div>
        )}
      </Popover.Content>
    </Popover>
  );
};

interface CardDetailProps {
  taskId: string;
  card: BoardCard;
  board: TaskBoard;
  onOpenOwner: (chatId: string) => void;
  worktree: CardWorktreeTarget | null;
  worktreeLabel: string | null;
  isWorktreeLoading: boolean;
  navigationPending: boolean;
  navigationError: string | null;
  onManageCard: (target: CardEditTarget) => void;
  onViewDiff: (worktree: CardWorktreeTarget) => void;
  onMerge: (worktree: CardWorktreeTarget) => void;
  onOpenWorktree: (worktree: CardWorktreeTarget) => void;
  onDeleteWorktree: (worktree: CardWorktreeTarget) => void;
}

const CardDetail: React.FC<CardDetailProps> = ({
  taskId,
  card,
  board,
  onOpenOwner,
  worktree,
  worktreeLabel,
  isWorktreeLoading,
  navigationPending,
  navigationError,
  onManageCard,
  onViewDiff,
  onMerge,
  onOpenWorktree,
  onDeleteWorktree,
}) => {
  const worktreeActionsDisabled = !worktree || !isActionableWorktree(worktree);
  const worktreeActionsTooltip = worktree?.legacy
    ? LEGACY_WORKTREE_TOOLTIP
    : worktree?.stale
      ? "This worktree appears stale, missing, or deleted."
      : undefined;
  const invokeWorktreeAction = (
    action: (target: CardWorktreeTarget) => void,
  ) => {
    if (!worktree || worktreeActionsDisabled) return;
    action(worktree);
  };
  const wrapWorktreeAction = (button: React.ReactNode) =>
    worktreeActionsTooltip ? (
      <Tooltip content={worktreeActionsTooltip}>
        <span>{button}</span>
      </Tooltip>
    ) : (
      button
    );

  return (
    <Dialog.Content
      className={styles.cardDetailDialog}
      maxHeight="min(760px, calc(100dvh - var(--rf-space-5)))"
      maxWidth="720px"
    >
      <div className={styles.cardDetailRoot}>
        {navigationPending && (
          <Text role="status">Opening linked target...</Text>
        )}
        {navigationError && <Text role="alert">{navigationError}</Text>}
        <div className={styles.cardDetailHeader}>
          <div className={styles.cardDetailTitleGroup}>
            <Badge tone="muted">{card.id}</Badge>
            <Dialog.Title className={styles.cardDetailTitle}>
              {card.title}
            </Dialog.Title>
          </div>
          <Badge tone={cardStatusTone(card.column)}>
            {card.column === "doing" ||
            card.column === "done" ||
            card.column === "failed" ? (
              <AgentStatusDot status={card.column} size="small" />
            ) : null}
            {card.column}
          </Badge>
        </div>

        <section className={styles.cardDetailMetaGrid}>
          <div className={styles.cardDetailMetaItem}>
            <span className={styles.cardDetailMetaLabel}>Priority</span>
            <Badge
              tone={
                card.priority === "P0"
                  ? "danger"
                  : card.priority === "P1"
                    ? "warning"
                    : "muted"
              }
            >
              {card.priority}
            </Badge>
          </div>
          {card.depends_on.length > 0 && (
            <div className={styles.cardDetailMetaItem}>
              <span className={styles.cardDetailMetaLabel}>Dependencies</span>
              <div className={styles.cardDetailChipRow}>
                {card.depends_on.map((dep) => (
                  <Badge key={dep} tone="muted">
                    {dep}
                  </Badge>
                ))}
              </div>
            </div>
          )}
          {worktreeLabel && (
            <div className={styles.cardDetailMetaItem}>
              <span className={styles.cardDetailMetaLabel}>Worktree</span>
              <div className={styles.cardDetailChipRow}>
                <Badge tone="success" title={`Worktree: ${worktreeLabel}`}>
                  <BranchIcon /> {worktreeLabel}
                </Badge>
                {worktree?.record ?? worktree?.meta ? (
                  <WorktreeStatusBadge
                    worktree={worktree.meta ?? worktree.record?.meta}
                    record={worktree.record}
                  />
                ) : null}
                {worktree?.referenceCount && worktree.referenceCount > 1 ? (
                  <Badge tone="warning">
                    shared by {worktree.referenceCount}
                  </Badge>
                ) : null}
              </div>
            </div>
          )}
        </section>

        {worktreeLabel && (
          <section className={styles.cardDetailSectionBlock}>
            <div className={styles.cardDetailSectionHeader}>
              <Icon icon={GitBranch} size="sm" tone="muted" />
              <Text size="2" weight="medium">
                Worktree actions
              </Text>
            </div>
            <div className={styles.cardDetailWorktreeBody}>
              {isWorktreeLoading && (
                <Text size="1" color="gray">
                  Loading worktree metadata...
                </Text>
              )}
              {!isWorktreeLoading && !worktree && (
                <Text size="1" color="gray">
                  Worktree metadata is unavailable or stale.
                </Text>
              )}
              {worktree?.stale && (
                <Text size="1" color="amber">
                  This worktree appears stale, missing, or deleted.
                </Text>
              )}
              {worktree?.legacy && (
                <Text size="1" color="amber">
                  Legacy / unregistered worktree
                </Text>
              )}
              <div className={styles.cardDetailActions}>
                {wrapWorktreeAction(
                  <Button
                    type="button"
                    size="sm"
                    variant="soft"
                    disabled={worktreeActionsDisabled}
                    title={worktreeActionsTooltip}
                    onClick={() => invokeWorktreeAction(onViewDiff)}
                  >
                    View Diff
                  </Button>,
                )}
                {wrapWorktreeAction(
                  <Button
                    type="button"
                    size="sm"
                    variant="soft"
                    disabled={worktreeActionsDisabled}
                    title={worktreeActionsTooltip}
                    onClick={() => invokeWorktreeAction(onMerge)}
                  >
                    Merge
                  </Button>,
                )}
                {wrapWorktreeAction(
                  <Button
                    type="button"
                    size="sm"
                    variant="soft"
                    disabled={worktreeActionsDisabled}
                    title={worktreeActionsTooltip}
                    onClick={() => invokeWorktreeAction(onOpenWorktree)}
                  >
                    Open
                  </Button>,
                )}
                {wrapWorktreeAction(
                  <Button
                    type="button"
                    size="sm"
                    variant="danger"
                    disabled={worktreeActionsDisabled}
                    title={worktreeActionsTooltip}
                    onClick={() => invokeWorktreeAction(onDeleteWorktree)}
                  >
                    Discard/Delete
                  </Button>,
                )}
              </div>
            </div>
          </section>
        )}

        <section className={styles.cardDetailSectionBlock}>
          <div className={styles.cardDetailSectionHeader}>
            <Icon icon={Target} size="sm" tone="muted" />
            <Text size="2" weight="medium">
              Goal
            </Text>
          </div>
          <Box className={styles.cardDetailSection}>{card.title}</Box>
        </section>

        {card.target_files.length > 0 && (
          <section className={styles.cardDetailSectionBlock}>
            <div className={styles.cardDetailSectionHeader}>
              <Icon icon={FileText} size="sm" tone="muted" />
              <Text size="2" weight="medium">
                Files
              </Text>
            </div>
            <Box className={styles.cardDetailSection}>
              <div className={styles.cardDetailFileList}>
                {card.target_files.map((file) => (
                  <Badge key={file} tone="muted">
                    {file}
                  </Badge>
                ))}
              </div>
            </Box>
          </section>
        )}

        {card.instructions && (
          <section className={styles.cardDetailSectionBlock}>
            <div className={styles.cardDetailSectionHeader}>
              <Icon icon={ListChecks} size="sm" tone="muted" />
              <Text size="2" weight="medium">
                Instructions
              </Text>
            </div>
            <Box className={styles.cardDetailSection}>
              <Markdown canHaveInteractiveElements={false}>
                {card.instructions}
              </Markdown>
            </Box>
          </section>
        )}

        {card.final_report && (
          <section className={styles.cardDetailSectionBlock}>
            <div className={styles.cardDetailSectionHeader}>
              <Icon icon={FileText} size="sm" tone="muted" />
              <Text size="2" weight="medium">
                Agent-reported final report (not verification)
              </Text>
            </div>
            <Box
              className={`${styles.cardDetailSection} ${styles.finalReportSection}`}
            >
              <Markdown canHaveInteractiveElements={false}>
                {card.final_report}
              </Markdown>
            </Box>
          </section>
        )}

        <CardEvidencePanel card={card} board={board} />
        <CardWorkflowRequests
          key={card.id}
          taskId={taskId}
          card={card}
          board={board}
          onOpenOwner={onOpenOwner}
        />

        {card.status_updates.length > 0 && (
          <section className={styles.cardDetailSectionBlock}>
            <div className={styles.cardDetailSectionHeader}>
              <Icon icon={ListChecks} size="sm" tone="muted" />
              <Text size="2" weight="medium">
                Updates
              </Text>
            </div>
            <div className={`${styles.cardDetailUpdates} rf-stagger`}>
              {card.status_updates.map((update, i) => (
                <div
                  key={i}
                  className={`${styles.cardDetailUpdate} rf-enter-rise`}
                >
                  <Text size="1" color="gray">
                    {new Date(update.timestamp).toLocaleString()}
                  </Text>
                  <Text size="2">{update.message}</Text>
                </div>
              ))}
            </div>
          </section>
        )}

        <CardCommentsSection
          taskId={taskId}
          cardId={card.id}
          comments={card.comments ?? []}
        />

        <div
          className={`${styles.cardDetailFooter} ${cardManagementStyles.actions}`}
        >
          <Button
            size="sm"
            variant="soft"
            onClick={() => onManageCard({ mode: "edit", card })}
          >
            Edit card
          </Button>
          <Button
            size="sm"
            variant="soft"
            onClick={() => onManageCard({ mode: "move", card })}
          >
            Move card
          </Button>
          <Button
            size="sm"
            variant="danger"
            onClick={() => onManageCard({ mode: "delete", card })}
          >
            Delete card
          </Button>
          <Dialog.Close asChild>
            <Button variant="soft">Close</Button>
          </Dialog.Close>
        </div>
      </div>
    </Dialog.Content>
  );
};

interface TaskWorkspaceProps {
  taskId: string;
  cardId?: string;
  embedded?: boolean;
  focused?: boolean;
  onBack?: () => void;
}

export const TaskWorkspace: React.FC<TaskWorkspaceProps> = ({
  taskId,
  cardId,
  ...paneProps
}) => {
  const config = useAppSelector(selectConfig);
  return (
    <TaskWorkspaceContent
      key={`${taskId}:${getEngineEndpointIdentity(config)}:${
        config.apiKey ?? ""
      }`}
      taskId={taskId}
      cardId={cardId}
      {...paneProps}
    />
  );
};

const TaskWorkspaceContent: React.FC<TaskWorkspaceProps> = ({
  taskId,
  cardId: linkedCardId,
  embedded = false,
  focused = true,
  onBack,
}) => {
  const activePane = usePaneSurfaceActive();
  const [goalOpen, setGoalOpen] = useState(false);
  const dispatch = useAppDispatch();
  const store = useAppStore();
  const config = useAppSelector(selectConfig);
  const {
    currentData: task,
    isLoading: taskLoading,
    isError: taskError,
    error: taskQueryError,
    refetch: refetchTask,
  } = useGetTaskQuery(taskId, {
    pollingInterval: 0,
  });
  const {
    currentData: board,
    isLoading: boardLoading,
    isFetching: boardFetching,
    isError: boardError,
    error: boardQueryError,
    refetch: refetchBoard,
  } = useGetBoardQuery(taskId, {
    pollingInterval: 0,
  });
  const { data: worktreesData, isLoading: worktreesLoading } =
    useListWorktreesQuery(undefined);
  const [openWorktree] = useOpenWorktreeMutation();
  const boardOwnerId = board?.owner_chat_id;
  const [deleteWorktree, deleteWorktreeState] = useDeleteWorktreeMutation();
  const copyToClipboard = useCopyToClipboard();
  const { openFolderInNewWindow } = useEventsBusForIDE();
  const {
    currentData: savedPlanners,
    isLoading: savedPlannersLoading,
    isFetching: plannersFetching,
    error: plannersError,
    refetch: refetchPlanners,
  } = useListTaskTrajectoriesQuery({
    taskId,
    role: "planner",
  });
  const {
    currentData: savedAgents,
    isFetching: agentsFetching,
    error: agentsError,
    refetch: refetchAgents,
  } = useListTaskTrajectoriesQuery({
    taskId,
    role: "agents",
  });
  const [createPlannerChat, { isLoading: isCreatingPlanner }] =
    useCreatePlannerChatMutation();
  const [deletePlannerChat, { isLoading: isDeletingPlanner }] =
    useDeletePlannerChatMutation();
  const [plannerDeleteTarget, setPlannerDeleteTarget] =
    useState<PlannerInfo | null>(null);
  const [plannerDeleteError, setPlannerDeleteError] = useState<string | null>(
    null,
  );
  const [plannerCreateError, setPlannerCreateError] = useState<string | null>(
    null,
  );
  const createPlannerInFlight = React.useRef(false);
  const deletePlannerInFlight = React.useRef(false);
  const mounted = React.useRef(false);
  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);
  const openTasks = useAppSelector(selectOpenTasksFromRoot);
  const currentTaskUI = openTasks.find((t) => t.id === taskId);
  const plannerChats = useMemo(
    () =>
      [...(currentTaskUI?.plannerChats ?? [])].sort((a, b) =>
        b.updatedAt.localeCompare(a.updatedAt),
      ),
    [currentTaskUI?.plannerChats],
  );
  const linkedCardsByPlanner = useMemo(() => {
    const agentToPlanner = new Map<string, string>();
    for (const traj of savedAgents ?? []) {
      if (traj.parent_id) agentToPlanner.set(traj.id, traj.parent_id);
    }
    const result = new Map<string, string[]>();
    for (const card of board?.cards ?? []) {
      if (!card.agent_chat_id) continue;
      const plannerId = agentToPlanner.get(card.agent_chat_id);
      if (!plannerId) continue;
      const existing = result.get(plannerId);
      if (existing) {
        existing.push(card.id);
      } else {
        result.set(plannerId, [card.id]);
      }
    }
    return result;
  }, [savedAgents, board?.cards]);
  const eligibleOwnerId = plannersError
    ? undefined
    : savedPlanners?.find(
        (row) => row.id === boardOwnerId && row.task_role === "planner",
      )?.id;
  const availableWorkers = useMemo(
    () =>
      new Set((agentsError ? [] : savedAgents ?? []).map((agent) => agent.id)),
    [savedAgents, agentsError],
  );
  const savedWorkerCards = useMemo(
    () =>
      (board?.cards ?? []).filter(
        (card) =>
          card.agent_chat_id && availableWorkers.has(card.agent_chat_id),
      ),
    [board?.cards, availableWorkers],
  );
  const workerBindings = JSON.stringify(
    (board?.cards ?? [])
      .filter((card) => card.agent_chat_id)
      .map((card) => [
        card.id,
        card.agent_chat_id,
        card.started_at,
        card.column,
      ]),
  );
  const lastWorkerBindings = React.useRef(workerBindings);
  useEffect(() => {
    if (lastWorkerBindings.current !== workerBindings) {
      lastWorkerBindings.current = workerBindings;
      void refetchAgents();
    }
  }, [workerBindings, refetchAgents]);
  const requestedChat = useAppSelector((state) =>
    selectTaskActiveChat(state, taskId),
  );
  const pendingPlannerIds = useMemo(
    () => new Set(currentTaskUI?.pendingPlannerIds),
    [currentTaskUI?.pendingPlannerIds],
  );
  const deletedPlannerIdsRef = React.useRef<Set<string>>(new Set());
  const activeChat =
    requestedChat &&
    (requestedChat.type === "agent"
      ? savedWorkerCards.some(
          (card) =>
            card.id === requestedChat.cardId &&
            card.agent_chat_id === requestedChat.chatId,
        )
      : !deletedPlannerIdsRef.current.has(requestedChat.chatId) &&
        (pendingPlannerIds.has(requestedChat.chatId) ||
          savedPlanners?.some(
            (planner) => planner.id === requestedChat.chatId,
          )))
      ? requestedChat
      : null;
  const hasActiveChatRuntime = useAppSelector((state) =>
    activeChat ? Boolean(selectRuntimeById(state, activeChat.chatId)) : false,
  );
  const activeRole = useAppSelector((state) =>
    activeChat
      ? selectThreadById(state, activeChat.chatId)?.task_meta?.role
      : undefined,
  );
  const activeChatRef = React.useRef(activeChat);
  activeChatRef.current = activeChat;
  const currentThreadId = useAppSelector(selectCurrentThreadId);
  const selectedCardId = useAppSelector(
    (state) => state.workspace.contentCardByTask?.[taskId] ?? null,
  );
  const setSelectedCardId = useCallback(
    (cardId: string | null) => {
      dispatch(setContentCard({ taskId, cardId }));
    },
    [dispatch, taskId],
  );
  const [cardEditTarget, setCardEditTarget] = useState<CardEditTarget | null>(
    null,
  );
  const selectedCard = useMemo(
    () =>
      selectedCardId
        ? board?.cards.find((c) => c.id === selectedCardId) ?? null
        : null,
    [board, selectedCardId],
  );
  const [diffTarget, setDiffTarget] = useState<CardWorktreeTarget | null>(null);
  const [mergeTargetId, setMergeTargetId] = useState<string | null>(null);
  const [mergeTargetWorktree, setMergeTargetWorktree] =
    useState<CardWorktreeTarget | null>(null);
  const mergeTarget = useMemo(() => {
    if (!mergeTargetId || !mergeTargetWorktree) return null;
    const card = board?.cards.find((c) => c.id === mergeTargetId) ?? null;
    if (!card) return null;
    return { card, worktree: mergeTargetWorktree };
  }, [board, mergeTargetId, mergeTargetWorktree]);
  const [deleteTargetId, setDeleteTargetId] = useState<string | null>(null);
  const [deleteTargetWorktree, setDeleteTargetWorktree] =
    useState<CardWorktreeTarget | null>(null);
  const deleteTarget = useMemo(() => {
    if (!deleteTargetId || !deleteTargetWorktree) return null;
    const card = board?.cards.find((c) => c.id === deleteTargetId) ?? null;
    if (!card) return null;
    return { card, worktree: deleteTargetWorktree };
  }, [board, deleteTargetId, deleteTargetWorktree]);
  const [deleteBranch, setDeleteBranch] = useState(false);
  const [notification, setNotification] = useState<string | null>(null);
  const notificationTimerRef = React.useRef<ReturnType<
    typeof setTimeout
  > | null>(null);
  useEffect(() => {
    return () => {
      if (notificationTimerRef.current)
        clearTimeout(notificationTimerRef.current);
    };
  }, []);
  const [explicitTab, setExplicitTab] = useState<TaskWorkspaceTab | null>(() =>
    loadTaskWorkspaceTab(taskId),
  );
  const smartDefaultTab: TaskWorkspaceTab =
    (savedPlanners?.length ?? 0) > 0 ? "chat" : "board";
  const routedTab = useAppSelector(
    (state) => state.workspace.contentTaskView?.[taskId],
  );
  const workspaceTab: TaskWorkspaceTab =
    routedTab ?? explicitTab ?? smartDefaultTab;
  useEffect(() => {
    if (routedTab !== undefined) return;
    if (explicitTab === null && savedPlanners === undefined) return;
    dispatch(setContentTaskView({ taskId, view: workspaceTab }));
  }, [dispatch, taskId, routedTab, explicitTab, savedPlanners, workspaceTab]);
  const prevTaskStatusRef = React.useRef<string | undefined>(undefined);
  const worktreeRecords = useMemo(
    () => worktreesData?.worktrees ?? [],
    [worktreesData?.worktrees],
  );
  const selectedCardThread = useAppSelector((state) =>
    selectedCard?.agent_chat_id
      ? selectThreadById(state, selectedCard.agent_chat_id)
      : null,
  );
  const selectedCardWorktree = useMemo(
    () =>
      selectedCard
        ? resolveCardWorktree(
            taskId,
            selectedCard,
            worktreeRecords,
            selectedCardThread?.worktree,
          )
        : null,
    [selectedCard, selectedCardThread?.worktree, taskId, worktreeRecords],
  );
  const selectedCardWorktreeLabel = selectedCard
    ? selectedCardWorktree?.label ??
      worktreeLabel(selectedCard, undefined, selectedCardThread?.worktree)
    : null;

  useEffect(() => {
    if (task) {
      dispatch(openTask({ id: taskId, name: task.name }));
    }
  }, [dispatch, taskId, task]);

  useEffect(() => {
    if (!savedPlanners || !currentTaskUI) return;

    const retainedPlanners = savedPlanners.filter(
      (planner) => !deletedPlannerIdsRef.current.has(planner.id),
    );
    const savedPlannerIds = new Set(
      retainedPlanners.map((planner) => planner.id),
    );

    for (const planner of currentTaskUI.plannerChats) {
      if (
        !savedPlannerIds.has(planner.id) &&
        !pendingPlannerIds.has(planner.id)
      ) {
        dispatch(removePlannerChat({ taskId, chatId: planner.id }));
      }
    }

    for (const traj of retainedPlanners) {
      const priorMeta = selectThreadById(store.getState(), traj.id)?.task_meta;
      const linked = isListedLinkedChat(traj, boardOwnerId);
      dispatch(
        createChatWithId({
          id: traj.id,
          title: traj.title,
          isTaskChat: true,
          openTab: false,
          activate: false,
          mode: traj.mode ?? "TASK_PLANNER",
          taskMeta: {
            task_id: taskId,
            role: linked ? "linked" : "planner",
            planner_chat_id: linked
              ? priorMeta?.task_id === taskId && priorMeta.role === "linked"
                ? priorMeta.planner_chat_id
                : undefined
              : traj.id,
          },
        }),
      );

      const existing = currentTaskUI.plannerChats.find((p) => p.id === traj.id);
      if (existing) {
        if (
          existing.title !== traj.title ||
          existing.updatedAt !== traj.updated_at ||
          existing.sessionState !== traj.session_state ||
          existing.mode !== traj.mode ||
          !sameWaitingCards(
            existing.waitingForCardIds,
            traj.waiting_for_card_ids,
          )
        ) {
          dispatch(
            updatePlannerChat({
              taskId,
              planner: {
                id: traj.id,
                title: traj.title,
                updatedAt: traj.updated_at,
                sessionState: traj.session_state,
                mode: traj.mode,
                waitingForCardIds: traj.waiting_for_card_ids,
              },
            }),
          );
        }
        continue;
      }

      dispatch(
        restorePlannerChat({
          taskId,
          planner: {
            id: traj.id,
            title: traj.title,
            createdAt: traj.created_at,
            updatedAt: traj.updated_at,
            sessionState: traj.session_state,
            mode: traj.mode,
            waitingForCardIds: traj.waiting_for_card_ids,
          },
        }),
      );
    }
  }, [
    dispatch,
    store,
    taskId,
    savedPlanners,
    currentTaskUI,
    pendingPlannerIds,
    boardOwnerId,
  ]);

  useEffect(() => {
    if (
      activeChat !== null ||
      !currentTaskUI ||
      !board ||
      !savedPlanners ||
      (requestedChat?.type === "agent" &&
        (!savedAgents || Boolean(agentsError))) ||
      boardError ||
      plannersError
    )
      return;
    const planners = savedPlanners.filter(
      (p) =>
        !deletedPlannerIdsRef.current.has(p.id) &&
        !isListedLinkedChat(p, board.owner_chat_id),
    );
    const fallback = board.owner_chat_id
      ? planners.find((p) => p.id === board.owner_chat_id)
      : planners.reduce<TrajectoryInfo | undefined>(
          (latest, p) =>
            !latest || p.updated_at > latest.updated_at ? p : latest,
          undefined,
        );
    if (fallback !== undefined || requestedChat !== null) {
      dispatch(
        setTaskActiveChat({
          taskId,
          activeChat: fallback
            ? { type: "planner", chatId: fallback.id }
            : null,
        }),
      );
    }
  }, [
    activeChat,
    requestedChat,
    savedAgents,
    agentsError,
    currentTaskUI,
    board,
    savedPlanners,
    boardError,
    plannersError,
    dispatch,
    taskId,
  ]);

  useEffect(() => {
    if (activeChat?.type !== "agent" || !board || hasActiveChatRuntime) return;
    const card = board.cards.find(
      (candidate) =>
        candidate.id === activeChat.cardId &&
        candidate.agent_chat_id === activeChat.chatId,
    );
    if (!card) return;

    dispatch(
      createChatWithId({
        id: activeChat.chatId,
        title: formatAgentChatTitle(card.id, card.title),
        isTaskChat: true,
        openTab: false,
        activate: false,
        mode: "TASK_AGENT",
        taskMeta: {
          task_id: taskId,
          role: "agents",
          card_id: card.id,
        },
      }),
    );
  }, [activeChat, board, dispatch, hasActiveChatRuntime, taskId]);

  useEffect(() => {
    if (!task) return;

    const prevStatus = prevTaskStatusRef.current;
    const currentStatus = task.status;

    prevTaskStatusRef.current = currentStatus;

    if (prevStatus === "planning" && currentStatus === "active") {
      setNotification("Planning complete! You can now spawn agents.");
      if (notificationTimerRef.current)
        clearTimeout(notificationTimerRef.current);
      notificationTimerRef.current = setTimeout(
        () => setNotification(null),
        3000,
      );
    }
  }, [task]);

  useEffect(() => {
    if (!focused || !activePane || !activeChat || !hasActiveChatRuntime) return;
    if (currentThreadId === activeChat.chatId) return;
    dispatch(switchToThread({ id: activeChat.chatId, openTab: false }));
  }, [
    dispatch,
    activeChat,
    hasActiveChatRuntime,
    currentThreadId,
    focused,
    activePane,
  ]);

  const handleBack = useCallback(() => {
    if (onBack) onBack();
    else if (!embedded) dispatch(pop());
  }, [dispatch, embedded, onBack]);

  const handleCardClick = useCallback(
    (card: BoardCard) => {
      setSelectedCardId(card.id);
    },
    [setSelectedCardId],
  );

  const handleManageCard = useCallback(
    (target: CardEditTarget) => {
      setSelectedCardId(null);
      setCardEditTarget(target);
    },
    [setSelectedCardId],
  );

  const showNotification = useCallback((message: string) => {
    setNotification(message);
    if (notificationTimerRef.current)
      clearTimeout(notificationTimerRef.current);
    notificationTimerRef.current = setTimeout(
      () => setNotification(null),
      3000,
    );
  }, []);

  const handleWorkspaceTabChange = useCallback(
    (value: string) => {
      if (!isTaskWorkspaceTab(value)) return;
      setExplicitTab(value);
      dispatch(setContentTaskView({ taskId, view: value }));
      saveTaskWorkspaceTab(taskId, value);
    },
    [dispatch, taskId],
  );

  const openChatTab = useCallback(() => {
    handleWorkspaceTabChange("chat");
  }, [handleWorkspaceTabChange]);

  const openLinkedCard = useCallback(
    (_taskId: string, cardId: string) => {
      handleWorkspaceTabChange("board");
      setSelectedCardId(cardId);
    },
    [handleWorkspaceTabChange, setSelectedCardId],
  );
  const openLinkedWorktree = useCallback((record: WorktreeRecordView) => {
    setDiffTarget({
      id: record.meta.id,
      meta: record.meta,
      record,
      label: record.meta.branch ?? record.meta.id,
      legacy: false,
      stale: !record.status.path_exists,
    });
  }, []);
  const navigation = useInternalNavigation({
    scope: `${taskId}:${activeChat?.chatId ?? ""}:${selectedCardId ?? ""}`,
    localTaskChatContext:
      task &&
      task.id === taskId &&
      board &&
      savedPlanners &&
      currentTaskUI &&
      !taskError &&
      !boardError &&
      !plannersError
        ? {
            task,
            board,
            plannerChats,
            pendingPlannerIds,
            deletedPlannerIds: deletedPlannerIdsRef.current,
          }
        : undefined,
    onChatOpened: openChatTab,
    onCardOpened: openLinkedCard,
    onWorktreeOpened: openLinkedWorktree,
  });
  const appliedCardLink = React.useRef<string | undefined>();
  useEffect(() => {
    if (!linkedCardId || !board || appliedCardLink.current === linkedCardId)
      return;
    appliedCardLink.current = linkedCardId;
    if (board.cards.some((card) => card.id === linkedCardId))
      openLinkedCard(taskId, linkedCardId);
    else showNotification(`Card not found on this task: ${linkedCardId}`);
  }, [board, linkedCardId, openLinkedCard, showNotification, taskId]);

  const createTaskChat = useCallback(
    (mode: string) => {
      if (createPlannerInFlight.current) return;
      createPlannerInFlight.current = true;
      setPlannerCreateError(null);
      const originatingChat = activeChatRef.current;
      createPlannerChat({ taskId, mode })
        .unwrap()
        .then((result) => {
          if (!mounted.current) return;
          const newChatId = result.chat_id;
          const resolvedMode = result.mode ?? mode;
          const linked = isLinkedTaskChat(resolvedMode, result.task_role);
          const now = new Date().toISOString();
          dispatch(
            createChatWithId({
              id: newChatId,
              title: "",
              isTaskChat: true,
              openTab: false,
              activate: false,
              mode: resolvedMode,
              taskMeta: {
                task_id: taskId,
                role: linked ? "linked" : "planner",
                planner_chat_id:
                  result.planner_chat_id ?? (linked ? undefined : newChatId),
              },
            }),
          );
          dispatch(
            addPlannerChat({
              taskId,
              planner: {
                id: newChatId,
                title: "",
                createdAt: now,
                updatedAt: now,
                mode: resolvedMode,
              },
            }),
          );
          if (activeChatRef.current?.chatId === originatingChat?.chatId) {
            dispatch(
              setTaskActiveChat({
                taskId,
                activeChat: { type: "planner", chatId: newChatId },
              }),
            );
            openChatTab();
          }
        })
        .catch((err: unknown) => {
          if (!mounted.current) return;
          dispatch(
            tasksApi.util.invalidateTags([
              { type: "TaskGoal", id: taskId },
              { type: "TaskTrajectories", id: `${taskId}/planner` },
            ]),
          );
          setPlannerCreateError(`Create failed: ${taskErrorMessage(err)}`);
        })
        .finally(() => {
          createPlannerInFlight.current = false;
        });
    },
    [dispatch, taskId, createPlannerChat, openChatTab],
  );

  const handleNewPlanner = useCallback(() => {
    createTaskChat("task_planner");
  }, [createTaskChat]);

  const handleRemovePlanner = useCallback(
    (chatId: string) => {
      if (deletePlannerInFlight.current) return;
      setPlannerDeleteError(null);
      setPlannerDeleteTarget(plannerChats.find((p) => p.id === chatId) ?? null);
    },
    [plannerChats],
  );

  const handleConfirmRemovePlanner = useCallback(async () => {
    if (!plannerDeleteTarget || deletePlannerInFlight.current) return;
    const chatId = plannerDeleteTarget.id;
    deletePlannerInFlight.current = true;
    setPlannerDeleteError(null);
    try {
      const result = await deletePlannerChat({ taskId, chatId }).unwrap();
      if (!mounted.current) return;
      if (!result.deleted)
        throw new Error("The server did not confirm deletion.");
      deletedPlannerIdsRef.current.add(chatId);
      dispatch(removePlannerChat({ taskId, chatId }));
      if (
        activeChatRef.current?.type === "planner" &&
        activeChatRef.current.chatId === chatId
      ) {
        dispatch(setTaskActiveChat({ taskId, activeChat: null }));
      }
      setPlannerDeleteTarget(null);
      showNotification("Planner chat deleted.");
    } catch (err) {
      if (mounted.current)
        setPlannerDeleteError(`Delete failed: ${parsePlannerDeleteError(err)}`);
    } finally {
      deletePlannerInFlight.current = false;
    }
  }, [
    plannerDeleteTarget,
    deletePlannerChat,
    dispatch,
    taskId,
    showNotification,
  ]);

  const handleSelectPlanner = useCallback(
    (chatId: string) => {
      void navigation.navigateLocalTaskChat(chatId, taskId);
    },
    [navigation, taskId],
  );

  const handleSelectAgent = useCallback(
    (cardId: string, chatId: string) => {
      const card = board?.cards.find((c) => c.id === cardId);
      if (
        !card ||
        card.agent_chat_id !== chatId ||
        !availableWorkers.has(chatId)
      ) {
        showNotification("This chat is not the current agent for this card.");
        return;
      }
      void navigation.navigateLocalTaskChat(chatId, taskId, cardId);
    },
    [board, taskId, navigation, showNotification, availableWorkers],
  );

  const handleCardAgentClick = useCallback(
    (card: BoardCard) => {
      if (!card.agent_chat_id || !availableWorkers.has(card.agent_chat_id))
        return;
      void navigation
        .navigateLocalTaskChat(card.agent_chat_id, taskId, card.id)
        .then((opened) => {
          if (opened) setSelectedCardId(null);
        });
    },
    [navigation, taskId, setSelectedCardId, availableWorkers],
  );

  const handleInternalLink = useCallback(
    async (url: string, origin?: InternalLinkOrigin): Promise<boolean> => {
      const opened = await navigation.navigate(url, {
        ...origin,
        taskId,
        cardId: selectedCardId ?? origin?.cardId,
      });
      const target = parseRefactLink(url);
      if (
        opened &&
        !(target?.type === "task" && target.id === taskId && target.cardId)
      )
        setSelectedCardId(null);
      return opened;
    },
    [navigation, selectedCardId, taskId, setSelectedCardId],
  );

  useEffect(() => {
    if (!board || !selectedCardId) return;
    if (!board.cards.some((c) => c.id === selectedCardId)) {
      setSelectedCardId(null);
      showNotification("Card was deleted by another planner.");
    }
  }, [board, selectedCardId, showNotification, setSelectedCardId]);

  useEffect(() => {
    const onVisible = () => {
      if (document.visibilityState === "visible") {
        dispatch(
          tasksApi.util.invalidateTags([
            { type: "Board", id: taskId },
            { type: "TaskTrajectories", id: `${taskId}/agents` },
          ]),
        );
      }
    };
    document.addEventListener("visibilitychange", onVisible);
    return () => document.removeEventListener("visibilitychange", onVisible);
  }, [dispatch, taskId]);

  const invalidateTaskQueries = useCallback(() => {
    dispatch(
      tasksApi.util.invalidateTags([
        { type: "Tasks", id: taskId },
        { type: "Board", id: taskId },
        "Tasks",
      ]),
    );
  }, [dispatch, taskId]);

  const handleViewCardDiff = useCallback(
    (worktree: CardWorktreeTarget) => {
      if (!isActionableWorktree(worktree)) return;
      setSelectedCardId(null);
      setDiffTarget(worktree);
    },
    [setSelectedCardId],
  );

  const handleMergeCardWorktree = useCallback(
    (worktree: CardWorktreeTarget) => {
      if (!selectedCard || !isActionableWorktree(worktree)) return;
      setMergeTargetId(selectedCard.id);
      setMergeTargetWorktree(worktree);
    },
    [selectedCard],
  );

  const handleOpenCardWorktree = useCallback(
    async (worktree: CardWorktreeTarget) => {
      if (!isActionableWorktree(worktree)) return;
      try {
        const response = await openWorktree({
          id: worktree.id,
          source_workspace_root:
            worktree.record?.meta.source_workspace_root ??
            worktree.meta?.source_workspace_root,
        }).unwrap();
        const hostCanOpenFolder =
          config.host === "vscode" ||
          config.host === "jetbrains" ||
          config.host === "ide";
        if (response.can_open_folder && hostCanOpenFolder) {
          openFolderInNewWindow(response.path);
          showNotification("Opening worktree in a new window.");
        } else {
          copyToClipboard(response.path);
          showNotification("Worktree path copied to clipboard.");
        }
      } catch (error) {
        showNotification(`Open failed: ${worktreeErrorText(error)}`);
      }
    },
    [
      config.host,
      copyToClipboard,
      openFolderInNewWindow,
      openWorktree,
      showNotification,
    ],
  );

  const handleDeleteCardWorktree = useCallback(
    (worktree: CardWorktreeTarget) => {
      if (!selectedCard || !isActionableWorktree(worktree)) return;
      setDeleteBranch(false);
      setDeleteTargetId(selectedCard.id);
      setDeleteTargetWorktree(worktree);
    },
    [selectedCard],
  );

  const handleConfirmDeleteCardWorktree = useCallback(async () => {
    if (!deleteTarget || !isActionableWorktree(deleteTarget.worktree)) return;
    try {
      await deleteWorktree({
        id: deleteTarget.worktree.id,
        source_workspace_root:
          deleteTarget.worktree.record?.meta.source_workspace_root ??
          deleteTarget.worktree.meta?.source_workspace_root,
        delete_branch: deleteBranch,
        force_referenced: true,
      }).unwrap();
      if (deleteTarget.card.agent_chat_id) {
        dispatch(
          setThreadWorktree({
            chatId: deleteTarget.card.agent_chat_id,
            worktree: null,
          }),
        );
      }
      setDeleteTargetId(null);
      setDeleteTargetWorktree(null);
      invalidateTaskQueries();
      showNotification("Worktree deleted.");
    } catch (error) {
      showNotification(`Delete failed: ${worktreeErrorText(error)}`);
    }
  }, [
    deleteBranch,
    deleteTarget,
    deleteWorktree,
    dispatch,
    invalidateTaskQueries,
    showNotification,
  ]);

  const handleCardMergeCompleted = useCallback(
    (response: MergeWorktreeResponse) => {
      if (
        response.cleanup?.worktree_deleted &&
        mergeTarget?.card.agent_chat_id
      ) {
        dispatch(
          setThreadWorktree({
            chatId: mergeTarget.card.agent_chat_id,
            worktree: null,
          }),
        );
      }
      invalidateTaskQueries();
      showNotification("Worktree merge completed.");
    },
    [dispatch, invalidateTaskQueries, mergeTarget, showNotification],
  );

  const handleAskRefactForMerge = useCallback(
    async (
      files: string[],
      response: MergeWorktreeResponse,
      handoff: WorktreeConflictHandoff,
    ) => {
      if (!mergeTarget) throw new Error("No task worktree is selected.");
      const worker = mergeTarget.card.agent_chat_id;
      const savedWorker =
        worker &&
        availableWorkers.has(worker) &&
        savedWorkerCards.some(
          (card) =>
            card.id === mergeTarget.card.id && card.agent_chat_id === worker,
        );
      const chatId = savedWorker ? worker : eligibleOwnerId;
      if (!chatId) throw new Error("No agent or planner chat is available.");
      const apiKey = config.apiKey ?? undefined;
      const prompt = buildWorktreeConflictPrompt({
        worktree: mergeTarget.worktree.meta,
        record: mergeTarget.worktree.record,
        response,
        sync: handoff.sync,
        files,
        taskId,
        cardId: mergeTarget.card.id,
      });
      if (savedWorker) {
        dispatch(
          createChatWithId({
            id: chatId,
            title: formatAgentChatTitle(
              mergeTarget.card.id,
              mergeTarget.card.title,
            ),
            isTaskChat: true,
            openTab: false,
            activate: false,
            mode: "TASK_AGENT",
            taskMeta: {
              task_id: taskId,
              role: "agents",
              card_id: mergeTarget.card.id,
            },
            worktree: mergeTarget.worktree.meta ?? null,
          }),
        );
        dispatch(
          setTaskActiveChat({
            taskId,
            activeChat: {
              type: "agent",
              cardId: mergeTarget.card.id,
              chatId,
            },
          }),
        );
      } else {
        dispatch(
          setTaskActiveChat({
            taskId,
            activeChat: { type: "planner", chatId },
          }),
        );
      }
      openChatTab();
      if (focused && activePane)
        dispatch(switchToThread({ id: chatId, openTab: false }));
      if (mergeTarget.worktree.meta) {
        dispatch(
          setThreadWorktree({ chatId, worktree: mergeTarget.worktree.meta }),
        );
      }
      await updateChatParams(
        chatId,
        { worktree_id: mergeTarget.worktree.id },
        config,
        apiKey,
      );
      await sendUserMessage(chatId, prompt, config, apiKey, true);
      showNotification("Conflict resolution request sent to Refact.");
    },
    [
      availableWorkers,
      savedWorkerCards,
      eligibleOwnerId,
      focused,
      activePane,
      config,
      dispatch,
      mergeTarget,
      openChatTab,
      showNotification,
      taskId,
    ],
  );

  if ((taskError || boardError) && (!cardEditTarget || !task || !board)) {
    return (
      <Flex
        align="center"
        justify="center"
        className={styles.fullHeightEmptyState}
      >
        <Flex direction="column" gap="2">
          <Text role="alert">
            {taskQueryError &&
            typeof taskQueryError === "object" &&
            "status" in taskQueryError &&
            taskQueryError.status === 404
              ? "Task is no longer available."
              : `Failed to load task workspace: ${taskErrorMessage(
                  taskQueryError ?? boardQueryError,
                )}`}
          </Text>
          <Button
            variant="soft"
            onClick={() => {
              void refetchTask();
              void refetchBoard();
            }}
          >
            Retry workspace
          </Button>
        </Flex>
      </Flex>
    );
  }

  if (taskLoading || boardLoading || savedPlannersLoading || !task || !board) {
    return <ChatLoading />;
  }

  const chatLabel = !activeChat
    ? "No chat selected"
    : activeChat.type === "planner"
      ? taskChatKindLabel(
          plannerChats.find((p) => p.id === activeChat.chatId)?.mode,
          activeRole,
        )
      : formatAgentChatTitle(
          activeChat.cardId,
          board.cards.find((c) => c.id === activeChat.cardId)?.title ?? "",
        );
  const runningAgentCount = savedWorkerCards.filter(
    (card) => card.column === "doing" && card.agent_chat_id && !card.paused_at,
  ).length;
  const waitingPlannerCount = plannerChats.filter(
    (planner) => planner.sessionState === "waiting_user_input",
  ).length;

  return (
    <Box className={styles.taskWorkspace}>
      {(taskError || boardError) && (
        <Flex role="alert" gap="2" align="center" wrap="wrap">
          Failed to refresh task workspace:{" "}
          {taskErrorMessage(taskQueryError ?? boardQueryError)}
          <Button
            variant="soft"
            disabled={boardFetching}
            onClick={() => {
              void refetchTask();
              void refetchBoard();
            }}
          >
            Retry workspace
          </Button>
        </Flex>
      )}
      {!selectedCard && navigation.showProgress && (
        <Text role="status">Opening linked target...</Text>
      )}
      {!selectedCard && navigation.error && (
        <Text role="alert">{navigation.error}</Text>
      )}
      {plannersError && (
        <Flex role="alert" gap="2" align="center">
          Failed to load planner chats: {taskErrorMessage(plannersError)}
          <Button
            variant="soft"
            disabled={plannersFetching}
            onClick={() => void refetchPlanners()}
          >
            Retry planner chats
          </Button>
        </Flex>
      )}
      {agentsError && (
        <Flex role="alert" gap="2" align="center">
          Failed to load agent chat references: {taskErrorMessage(agentsError)}
          <Button
            variant="soft"
            disabled={agentsFetching}
            onClick={() => void refetchAgents()}
          >
            Retry agent references
          </Button>
        </Flex>
      )}
      {plannerCreateError && <Text role="alert">{plannerCreateError}</Text>}
      {plannersFetching && (
        <Text role="status">Refreshing planner chats...</Text>
      )}
      {isCreatingPlanner && <Text role="status">Creating planner chat...</Text>}
      <Tabs
        value={workspaceTab}
        onValueChange={handleWorkspaceTabChange}
        className={styles.workspaceTabs}
      >
        <div className={styles.workspaceHeader}>
          <Tabs.List
            activeIndex={workspaceTabIndex(workspaceTab)}
            className={styles.workspaceTabList}
            itemCount={4}
          >
            <Tabs.Trigger value="board">
              <span className={styles.tabTriggerContent}>
                Board
                {runningAgentCount > 0 && (
                  <Badge
                    tone="accent"
                    title={`${runningAgentCount} running agent${
                      runningAgentCount === 1 ? "" : "s"
                    }`}
                  >
                    {runningAgentCount}
                  </Badge>
                )}
                {waitingPlannerCount > 0 && (
                  <Badge
                    tone="warning"
                    title={`${waitingPlannerCount} planner${
                      waitingPlannerCount === 1 ? "" : "s"
                    } waiting for input`}
                  >
                    {waitingPlannerCount}
                  </Badge>
                )}
              </span>
            </Tabs.Trigger>
            <Tabs.Trigger value="chat">Chat</Tabs.Trigger>
            <Tabs.Trigger value="memories">Memories</Tabs.Trigger>
            <Tabs.Trigger value="documents">Documents</Tabs.Trigger>
          </Tabs.List>
          <div className={styles.headerActionsPanel}>
            <button
              type="button"
              className={styles.headerActionButton}
              onClick={() => setGoalOpen(true)}
              aria-label="Task goal"
              title="Task-owned goal and plan"
            >
              <Target size={15} />
              <Text size="1">Goal</Text>
            </button>
            <button
              type="button"
              className={styles.headerActionButton}
              onClick={handleNewPlanner}
              disabled={isCreatingPlanner}
              aria-label="New task planner"
              title="Create a planner chat without changing the board owner"
            >
              <Plus size={15} />
              <Text size="1">Planner</Text>
            </button>
            <NewChatModeButton
              disabled={isCreatingPlanner}
              onCreate={createTaskChat}
            />
            <ChatSwitcher
              label={chatLabel}
              plannerChats={plannerChats}
              cards={savedWorkerCards}
              activeChat={activeChat}
              linkedCardsByPlanner={linkedCardsByPlanner}
              onSelectPlanner={handleSelectPlanner}
              onRemovePlanner={handleRemovePlanner}
              removeDisabled={isDeletingPlanner}
              onSelectAgent={handleSelectAgent}
            />
          </div>
        </div>
        <Box className={styles.chatContent}>
          {workspaceTab === "board" ? (
            <Box className={styles.workspaceTabContent}>
              <BoardOwnerPanel
                taskId={taskId}
                board={board}
                planners={plannersError ? undefined : savedPlanners}
                onOpenOwner={(id) => {
                  void navigation.navigateLocalTaskChat(
                    id,
                    taskId,
                    undefined,
                    true,
                  );
                }}
              />
              <div className={styles.boardTabLayout}>
                <BoardRail
                  plannerChats={plannerChats}
                  cards={savedWorkerCards}
                  activeChat={activeChat}
                  linkedCardsByPlanner={linkedCardsByPlanner}
                  onSelectPlanner={handleSelectPlanner}
                  onRemovePlanner={handleRemovePlanner}
                  removeDisabled={isDeletingPlanner}
                  onSelectAgent={handleSelectAgent}
                />
                <Box className={styles.boardArea}>
                  <KanbanBoard
                    board={board}
                    availableWorkers={availableWorkers}
                    onOpenOwner={
                      eligibleOwnerId
                        ? () => {
                            void navigation.navigateLocalTaskChat(
                              eligibleOwnerId,
                              taskId,
                              undefined,
                              true,
                            );
                          }
                        : undefined
                    }
                    onCardClick={handleCardClick}
                    onAgentClick={handleCardAgentClick}
                    onManageCard={handleManageCard}
                  />
                </Box>
              </div>
            </Box>
          ) : workspaceTab === "chat" ? (
            <Box className={styles.workspaceTabContent}>
              {activeChat ? (
                hasActiveChatRuntime ? (
                  <InternalLinkProvider onInternalLink={handleInternalLink}>
                    <ChatThreadProvider chatId={activeChat.chatId}>
                      <Chat
                        host={config.host}
                        tabbed={false}
                        backFromChat={handleBack}
                        chatId={activeChat.chatId}
                      />
                    </ChatThreadProvider>
                  </InternalLinkProvider>
                ) : (
                  <Flex
                    align="center"
                    justify="center"
                    className={styles.fullHeightEmptyState}
                  >
                    <Text color="gray">Loading chat…</Text>
                  </Flex>
                )
              ) : (
                <Flex
                  align="center"
                  justify="center"
                  className={styles.fullHeightEmptyState}
                >
                  <Text color="gray">
                    No chat selected. Choose a task chat or create one.
                  </Text>
                </Flex>
              )}
            </Box>
          ) : workspaceTab === "memories" ? (
            <Box className={styles.workspaceTabContent}>
              <MemoryInboxPanel taskId={taskId} />
            </Box>
          ) : (
            <Box className={styles.workspaceTabContent}>
              <DocumentsPanel taskId={taskId} />
            </Box>
          )}
        </Box>
      </Tabs>

      {cardEditTarget && (
        <CardEditorDialog
          key={
            cardEditTarget.mode === "create"
              ? "create"
              : `${cardEditTarget.mode}:${cardEditTarget.card.id}`
          }
          taskId={taskId}
          board={board}
          target={cardEditTarget}
          boardFetching={boardFetching}
          boardUnavailable={boardError || taskError}
          onReload={() => refetchBoard().unwrap()}
          onClose={() => setCardEditTarget(null)}
        />
      )}

      <Dialog
        open={Boolean(plannerDeleteTarget)}
        onOpenChange={(open) => {
          if (!open && !deletePlannerInFlight.current)
            setPlannerDeleteTarget(null);
        }}
      >
        <Dialog.Content maxWidth="420px">
          <Dialog.Title>Delete planner chat</Dialog.Title>
          <Dialog.Description>
            Delete “
            {plannerDeleteTarget?.title
              ? plannerDeleteTarget.title
              : plannerDeleteTarget?.id}
            ”? This cannot be undone. The board owner and planners referenced by
            agents cannot be deleted here.
          </Dialog.Description>
          {plannerDeleteError && <Text role="alert">{plannerDeleteError}</Text>}
          <Dialog.Footer>
            <Dialog.Close asChild>
              <Button variant="soft" disabled={isDeletingPlanner}>
                Cancel
              </Button>
            </Dialog.Close>
            <Button
              variant="danger"
              disabled={isDeletingPlanner}
              loading={isDeletingPlanner}
              onClick={() => void handleConfirmRemovePlanner()}
            >
              {isDeletingPlanner ? "Deleting..." : "Delete planner chat"}
            </Button>
          </Dialog.Footer>
        </Dialog.Content>
      </Dialog>

      <Dialog open={goalOpen} onOpenChange={setGoalOpen}>
        <Dialog.Content
          maxWidth="760px"
          maxHeight="calc(100dvh - var(--rf-space-5))"
        >
          <Dialog.Title>Task goal</Dialog.Title>
          {goalOpen && <TaskGoalPanel key={taskId} taskId={taskId} />}
          <Dialog.Close asChild>
            <Button size="sm" variant="soft">
              Close
            </Button>
          </Dialog.Close>
        </Dialog.Content>
      </Dialog>

      <Dialog
        open={Boolean(selectedCard)}
        onOpenChange={(open) => {
          if (!open) setSelectedCardId(null);
        }}
      >
        {selectedCard && (
          <InternalLinkProvider onInternalLink={handleInternalLink}>
            <CardDetail
              taskId={taskId}
              card={selectedCard}
              board={board}
              onOpenOwner={(chatId) => {
                void navigation
                  .navigateLocalTaskChat(chatId, taskId, undefined, true)
                  .then((opened) => {
                    if (opened) setSelectedCardId(null);
                  });
              }}
              worktree={selectedCardWorktree}
              worktreeLabel={selectedCardWorktreeLabel}
              isWorktreeLoading={worktreesLoading}
              navigationPending={navigation.showProgress}
              navigationError={navigation.error}
              onManageCard={handleManageCard}
              onViewDiff={handleViewCardDiff}
              onMerge={handleMergeCardWorktree}
              onOpenWorktree={(worktree) =>
                void handleOpenCardWorktree(worktree)
              }
              onDeleteWorktree={handleDeleteCardWorktree}
            />
          </InternalLinkProvider>
        )}
      </Dialog>

      <WorktreeDiffPanel
        open={Boolean(diffTarget)}
        worktreeId={diffTarget?.id}
        worktree={diffTarget?.meta}
        record={diffTarget?.record}
        onOpenChange={(open) => {
          if (!open) setDiffTarget(null);
        }}
      />

      <MergeWorktreeModal
        open={Boolean(mergeTarget)}
        worktreeId={mergeTarget?.worktree.id}
        worktree={mergeTarget?.worktree.meta}
        record={mergeTarget?.worktree.record}
        taskId={taskId}
        defaultTargetBranch={task.base_branch}
        onOpenChange={(open) => {
          if (!open) {
            setMergeTargetId(null);
            setMergeTargetWorktree(null);
          }
        }}
        onMerged={handleCardMergeCompleted}
        onAskRefact={handleAskRefactForMerge}
        onOpenWorktree={() =>
          mergeTarget ? handleOpenCardWorktree(mergeTarget.worktree) : undefined
        }
      />

      <Dialog
        open={Boolean(deleteTarget)}
        onOpenChange={(open) => {
          if (!open) {
            setDeleteTargetId(null);
            setDeleteTargetWorktree(null);
          }
        }}
      >
        <Dialog.Content
          className={styles.deleteWorktreeDialog}
          maxWidth="420px"
        >
          <div className={styles.deleteWorktreeRoot}>
            <Dialog.Title>Delete worktree</Dialog.Title>
            <Dialog.Description>
              Delete or discard this task agent worktree from disk.
            </Dialog.Description>
            <div className={styles.deleteWorktreeBody}>
              <Text size="2" weight="medium">
                {deleteTarget?.worktree.label ?? "Worktree"}
              </Text>
              {deleteTarget?.worktree.referenceCount !== undefined &&
                deleteTarget.worktree.referenceCount > 1 && (
                  <Text size="2" color="amber">
                    This worktree is shared by{" "}
                    {deleteTarget.worktree.referenceCount} references.
                  </Text>
                )}
              <Checkbox
                checked={deleteBranch}
                onCheckedChange={(checked) => setDeleteBranch(checked === true)}
                disabled={deleteWorktreeState.isLoading}
              >
                Delete git branch too
              </Checkbox>
            </div>
            <div className={styles.deleteWorktreeActions}>
              <Dialog.Close asChild>
                <Button
                  type="button"
                  variant="soft"
                  disabled={deleteWorktreeState.isLoading}
                >
                  Cancel
                </Button>
              </Dialog.Close>
              <Button
                type="button"
                variant="danger"
                disabled={!deleteTarget || deleteWorktreeState.isLoading}
                loading={deleteWorktreeState.isLoading}
                onClick={() => void handleConfirmDeleteCardWorktree()}
              >
                {deleteWorktreeState.isLoading
                  ? "Deleting..."
                  : "Delete worktree"}
              </Button>
            </div>
          </div>
        </Dialog.Content>
      </Dialog>

      {notification && (
        <Box
          role="status"
          aria-live="polite"
          className={styles.notificationToast}
        >
          <Text size="2">{notification}</Text>
        </Box>
      )}
    </Box>
  );
};
