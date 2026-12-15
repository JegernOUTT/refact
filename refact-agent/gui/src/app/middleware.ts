// Buddy queue imports — keep at top to avoid circular deps
import {
  enqueueRuntimeEvent,
  clearNowPlaying,
  setBuddySnapshot,
  setBuddyStateProjection,
  dequeueRuntimeEvent,
} from "../features/Buddy/buddySlice";
import { registerBuddySpeechTtlListener } from "../features/Buddy/buddySpeechTtl";
import type { RootState, AppDispatch } from "./store";
import {
  createListenerMiddleware,
  isAnyOf,
  isRejected,
} from "@reduxjs/toolkit";
import {
  newChatAction,
  newOrdinaryChat,
  restoreChat,
  newIntegrationChat,
  applyChatEvent,
  clearThreadPauseReasons,
  setThreadConfirmationStatus,
  resetThreadImages,
  switchToThread,
  ideToolRequired,
  saveTitle,
  setBoostReasoning,
  setIncludeProjectInfo,
  setToolUse,
  setChatMode,
  setThreadMode,
  setChatModel,
  chatModelPatch,
  selectThreadById,
  setAutoApproveEditingTools,
  setAutoApproveDangerousCommands,
  setIncreaseMaxTokens,
  setMaxNewTokens,
  setAreFollowUpsEnabled,
  setSystemPrompt,
  setReasoningEffort,
  setThinkingBudget,
  setTemperature,
  setMaxTokens,
  setFrequencyPenalty,
  setParallelToolCalls,
  setAutoCompactEnabled,
  setAutoEnrichmentEnabled,
  clearChatSettingsConnection,
  observeChatSettingsHeader,
  setAutoCompressionCap,
  setContextTokensCap,
  updateChatRuntimeFromSessionState,
  openBuddyChat,
  newBuddyChatAction,
  createChatWithId,
  seedExplicitNewChat,
  hydratePersistedChatTabs,
  removeChatFromCache,
  closeThread,
  reorderOpenThreads,
} from "../features/Chat/Thread";
import { saveLastThreadParams } from "../utils/threadStorage";
import {
  getProjectStorageNamespace,
  isProjectStorageNamespaceTrusted,
  loadPersistedWorkspace,
  savePersistedChatTabs,
  savePersistedWorkspace,
  setProjectStorageNamespaceFromProjectInfo,
} from "../utils/chatUiPersistence";
import {
  getIntegrationScope,
  integrationsApi,
  STALE_INTEGRATION_SCOPE,
} from "../services/refact/integrations";
import { capsApi, capsModelSnapshotReceived } from "../services/refact/caps";
import {
  busProjectionReceived,
  eventBusSlice,
  stopEventBus,
} from "../services/refact/eventBus/store";
import {
  adoptFreshChat,
  invalidateDraftCreation,
  isLocalDraftChatId,
} from "../features/Chat/Thread/draftSettings";
import { toolsApi } from "../services/refact/tools";
import { commandsApi, isDetailMessage } from "../services/refact/commands";
import { pathApi } from "../services/refact/path";
import { pingApi } from "../services/refact/ping";
import {
  clearCapsProvidersError,
  clearError,
  getCapsProvidersErrorMessage,
  setError,
  setIsAuthError,
} from "../features/Errors/errorsSlice";
import { reportBuddyFrontendError } from "../features/Buddy/reportBuddyFrontendError";
import { setBackendStatus } from "../features/Connection";
import {
  selectCapabilities,
  setApiKey,
  setThemeMode,
  updateConfig,
} from "../features/Config/configSlice";
import {
  resolveProjectRoot,
  setCurrentProjectInfo,
} from "../features/Chat/currentProject";
import { resetSidebarState } from "../features/Sidebar/sidebarSlice";
import { nextTip } from "../features/TipOfTheDay";
import { tasksApi } from "../services/refact/tasks";
import { appBindingRemoved } from "../features/Apps/appsSlice";
import {
  closeTask,
  openTask,
  taskSseEventReceived,
} from "../features/Tasks/tasksSlice";
import {
  popBackTo,
  push,
  selectCurrentPage,
} from "../features/Pages/pagesSlice";
import {
  createWorkspace,
  removeWorkspace,
  switchWorkspace,
  selectActiveWorkspaceId,
  toggleWorkspaceZoom,
  workspaceHasSurface,
} from "../features/Workspace/namedWorkspaces";
import {
  dismissClosedResource,
  sharedWorkspacesReceived,
} from "../features/Workspace/sharedWorkspaceStatus";
import { cronFireReceived } from "../features/Scheduler";
import {
  processCompletionsRecovered,
  type RecoveredProcessCompletion,
} from "../features/Notifications";
import {
  ideToolCallResponse,
  ideTaskDone,
  ideAskQuestions,
  ideDecisionResolved,
} from "../hooks/useEventBusForIDE";
import {
  announceHostDecision,
  observeHostQuestionStatuses,
  scopeHostDecisions,
} from "../events/hostDecisionTracker";
import { upsertToolCallIntoHistory } from "../features/History/historySlice";
import {
  extractExecMetadata,
  getEventMetadata,
  isDiffChunk,
  isEventMessage,
  isDiffMessage,
  isToolMessage,
  modelsApi,
  providersApi,
  selectProviderCatalog,
  type ChatMessage,
  type DiffChunk,
} from "../services/refact";
import { sendChatCommand } from "../services/refact/chatCommands";
import {
  flushChatSettings,
  sameSettingsConnection,
  stageOrdinarySettings,
  stageValidatedSettings,
} from "../features/Chat/Thread/versionedSettings";
import { filesApi } from "../services/refact/files";
import { artifactsApi } from "../services/refact/artifacts";
import { taskDocumentsApi } from "../services/refact/taskDocumentsApi";
import { taskMemoriesApi } from "../services/refact/taskMemoriesApi";
import {
  getEngineEndpointIdentity,
  hasUsableEngineEndpoint,
} from "../services/refact/apiUrl";
import { daemonApi, resolveDaemonBaseUrl } from "../services/refact/daemon";
import {
  collectTabIds,
  findLeaf,
  findLeafByTab,
} from "../features/ChatPanes/panesTree";
import {
  addSurfaceToPane as addSurfaceToWorkspacePane,
  closePaneTab,
  openSurfaceInNewTab,
  closePane as closeWorkspacePane,
  ensureLiveEditSplit,
  closeTab as closeWorkspaceTab,
  focusPane as focusWorkspacePane,
  hydrateWorkspace,
  openTab as openWorkspaceTab,
  positionPinnedView,
  pinAppToChat,
  clearTaskSurfaces,
  setContentTaskView,
  setContentCard,
  reconcileWorkspace,
  clearWorkspaceChatState,
  selectWorkspaceContextChatIds,
  selectWorkspaceFocusedChatId,
  selectLiveEditsForChat,
  setActiveTab as setWorkspaceActiveTab,
  setPaneActive as setWorkspacePaneActive,
  splitPaneWithSurface,
  type WorkspaceState,
} from "../features/Workspace/workspaceSlice";
import {
  isChatSurface,
  isFileSurface,
  makeSurfaceKey,
} from "../features/Workspace/surfaceKey";
import {
  advanceEditPlayer,
  applyLiveFileUpdate,
  clearLiveFileUpdate,
  clearLiveFileUpdatesForChat,
  type EditPlayerStep,
  enqueueEditPlayerSteps,
  markLiveFileUpdateAuthoritative,
  openFileInFilesPanel,
  seekEditPlayer,
  selectEditPlayer,
  setEditPlayerStatus,
} from "../features/Workspace/FilesPanel/filesPanelSlice";
import { EDIT_PLAYER_STEP_MS } from "../features/Workspace/FilesPanel/editPlayer";
import { backgroundAgentsApi } from "../services/refact/backgroundAgents";
import {
  agentRosterIdentity,
  agentSourceChanged,
} from "../features/AgentsPanel/agentsPanelSlice";
import { firstChangedLine } from "../features/Workspace/FilesPanel/liveFileModel";
import {
  clearTerminalChatState,
  completedSessionsReconciled,
  MAX_RECENTLY_CLOSED_PROCESSES,
  selectTerminalSessions,
  sessionAdded,
  sessionRemoved,
  terminalSessionFromProcess,
} from "../features/Workspace/TerminalPanel/terminalSlice";

const AUTH_ERROR_MESSAGE =
  "There is an issue with your API key. Check out your API Key or re-login";
const WORKSPACE_DIFF_REFRESH_DEBOUNCE_MS = 250;

type WorkspaceDiffRefreshQueue = {
  artifactChatIds: Set<string>;
  timer: ReturnType<typeof setTimeout> | null;
};

const workspaceDiffRefreshQueues = new WeakMap<
  AppDispatch,
  WorkspaceDiffRefreshQueue
>();

const ARTIFACT_PATH_CHAT_ID =
  /[\\/]python[\\/]([A-Za-z0-9_-]{1,128})[\\/]artifacts[\\/]/;

function artifactChatIdFromPath(path: string): string | null {
  return ARTIFACT_PATH_CHAT_ID.exec(path)?.[1] ?? null;
}

function scheduleWorkspaceDiffRefresh(
  dispatch: AppDispatch,
  artifactChatIds: Iterable<string>,
): void {
  let queue = workspaceDiffRefreshQueues.get(dispatch);
  if (!queue) {
    queue = {
      artifactChatIds: new Set(),
      timer: null,
    };
    workspaceDiffRefreshQueues.set(dispatch, queue);
  }

  for (const chatId of artifactChatIds) queue.artifactChatIds.add(chatId);
  if (queue.artifactChatIds.size === 0) return;
  if (queue.timer !== null) clearTimeout(queue.timer);

  queue.timer = setTimeout(() => {
    queue.timer = null;
    const artifactTags = [...queue.artifactChatIds].map((id) => ({
      type: "Artifact" as const,
      id,
    }));
    queue.artifactChatIds.clear();
    if (artifactTags.length > 0) {
      dispatch(artifactsApi.util.invalidateTags(artifactTags));
    }
  }, WORKSPACE_DIFF_REFRESH_DEBOUNCE_MS);
}

export const listenerMiddleware = createListenerMiddleware();
const startListening = listenerMiddleware.startListening.withTypes<
  RootState,
  AppDispatch
>();

startListening({
  predicate: (_action, current, previous) =>
    current.config !== previous.config ||
    current.current_project !== previous.current_project,
  effect: (_action, { getState }) => {
    getIntegrationScope(getState);
  },
});

function diffChunksFromMessage(message: ChatMessage): DiffChunk[] | null {
  if (isDiffMessage(message)) return message.content;

  const wireMessage = message as unknown as {
    role?: unknown;
    content?: unknown;
  };
  if (wireMessage.role !== "diff" || typeof wireMessage.content !== "string") {
    return null;
  }

  try {
    const parsed: unknown = JSON.parse(wireMessage.content);
    return Array.isArray(parsed) && parsed.every(isDiffChunk) ? parsed : null;
  } catch {
    return null;
  }
}

function syncProjectStorageNamespace(state: RootState): boolean {
  const previous = getProjectStorageNamespace();
  const wasTrusted = isProjectStorageNamespaceTrusted();
  const workspaceRoots = state.current_project.workspaceRoots;
  setProjectStorageNamespaceFromProjectInfo({
    workspaceRoots,
    projectRoot: state.current_project.projectRoot,
    projectName: workspaceRoots?.length
      ? state.current_project.name
      : undefined,
  });
  return (
    getProjectStorageNamespace() !== previous ||
    isProjectStorageNamespaceTrusted() !== wasTrusted
  );
}

function endpointConfigChanged(
  previous: RootState["config"],
  next: RootState["config"],
): boolean {
  return (
    getEngineEndpointIdentity(previous) !== getEngineEndpointIdentity(next) ||
    previous.host !== next.host ||
    previous.dev !== next.dev ||
    previous.engineServed !== next.engineServed ||
    previous.lspPort !== next.lspPort ||
    previous.lspUrl !== next.lspUrl ||
    previous.backendReady !== next.backendReady ||
    previous.connectionStatus !== next.connectionStatus
  );
}

function hasConfiguredEngineEndpoint(state: RootState): boolean {
  return hasUsableEngineEndpoint(state.config);
}

function persistOpenChatTabs(state: RootState): void {
  syncProjectStorageNamespace(state);
  const openThreadIds = state.workspace.catalog
    ? state.chat.open_thread_ids
    : state.chat.open_thread_ids.filter((id) => !isLocalDraftChatId(id));
  savePersistedChatTabs({
    openThreadIds,
    currentThreadId:
      !state.workspace.catalog &&
      isLocalDraftChatId(state.chat.current_thread_id)
        ? openThreadIds.at(-1) ?? ""
        : state.chat.current_thread_id,
    tabs: openThreadIds.map((id) => {
      const runtime = state.chat.threads[id];
      const historyItem = state.history.chats[id] as
        | (typeof state.history.chats)[string]
        | undefined;
      return {
        id,
        title: runtime?.thread.title ?? historyItem?.title,
        draftModel: runtime?.draft_settings?.seed.model,
        mode: runtime?.draft_settings
          ? runtime.draft_settings.seed.mode
          : runtime?.thread.mode ?? historyItem?.mode,
        tool_use: runtime?.thread.tool_use,
        session_state: runtime?.session_state ?? historyItem?.session_state,
        is_buddy_chat: Boolean(runtime?.thread.buddy_meta?.is_buddy_chat),
        is_task_chat: Boolean(runtime?.thread.is_task_chat),
      };
    }),
  });
}

function persistWorkspaceLayout(state: RootState): void {
  syncProjectStorageNamespace(state);
  savePersistedWorkspace(state.workspace, state.config.host);
}

function hydratePersistedChatUi(listenerApi: {
  dispatch: AppDispatch;
  getState: () => RootState;
}): void {
  const trustedWorkspace = isProjectStorageNamespaceTrusted()
    ? loadPersistedWorkspace(listenerApi.getState().config.host)
    : null;

  listenerApi.dispatch(hydratePersistedChatTabs());
  if (trustedWorkspace) {
    const workspaceCapabilities = selectCapabilities(listenerApi.getState());
    listenerApi.dispatch(
      hydrateWorkspace({
        ...trustedWorkspace,
        workspaceCapabilities,
        openThreadIds: listenerApi.getState().chat.open_thread_ids,
        contextChatIds: selectWorkspaceContextChatIds(listenerApi.getState()),
      }),
    );
    listenerApi.dispatch(
      reconcileWorkspace({
        openThreadIds: listenerApi.getState().chat.open_thread_ids,
        workspaceCapabilities,
        contextChatIds: selectWorkspaceContextChatIds(listenerApi.getState()),
      }),
    );
    switchToFocusedWorkspaceChat(listenerApi);
  }
}

function isWorkspaceRoutableChat(
  state: RootState,
  chatId: string | null | undefined,
): chatId is string {
  if (!chatId) return false;
  const runtime = state.chat.threads[chatId];
  if (!runtime) return false;
  return state.chat.open_thread_ids.includes(chatId);
}

function switchToFocusedWorkspaceChat(listenerApi: {
  dispatch: AppDispatch;
  getState: () => RootState;
}): void {
  const state = listenerApi.getState();
  const chatId = selectWorkspaceFocusedChatId(state);
  if (!isWorkspaceRoutableChat(state, chatId)) return;
  if (state.chat.current_thread_id === chatId) return;
  listenerApi.dispatch(switchToThread({ id: chatId, openTab: false }));
}

function openChatInWorkspace(
  listenerApi: {
    dispatch: AppDispatch;
    getState: () => RootState;
  },
  chatId?: string,
): void {
  const state = listenerApi.getState();
  const targetChatId = chatId ?? state.chat.current_thread_id;
  if (!isWorkspaceRoutableChat(state, targetChatId)) return;
  const surfaceKey = makeSurfaceKey("chat", targetChatId);

  for (const [tabId, group] of Object.entries(state.workspace.groups)) {
    if (!group || !collectTabIds(group.root).includes(surfaceKey)) continue;
    listenerApi.dispatch(setWorkspaceActiveTab(tabId));
    const leaf = findLeafByTab(group.root, surfaceKey);
    if (leaf) {
      listenerApi.dispatch(
        setWorkspacePaneActive({ tabId, leafId: leaf.id, surfaceKey }),
      );
    }
    return;
  }

  if (state.workspace.tabs.includes(surfaceKey)) {
    listenerApi.dispatch(setWorkspaceActiveTab(surfaceKey));
    return;
  }

  listenerApi.dispatch(openWorkspaceTab(surfaceKey));
}

function collectWorkspaceSurfaceKeys(workspace: WorkspaceState): Set<string> {
  const surfaces = new Set(workspace.tabs);

  for (const group of Object.values(workspace.groups)) {
    if (!group) continue;
    for (const key of collectTabIds(group.root)) {
      surfaces.add(key);
    }
  }

  return surfaces;
}

function closeRemovedWorkspaceChats(
  listenerApi: {
    dispatch: AppDispatch;
    getState: () => RootState;
  },
  originalSurfaceKeys: Iterable<string>,
): void {
  const remainingSurfaceKeys = collectWorkspaceSurfaceKeys(
    listenerApi.getState().workspace,
  );

  // Diff against post-action workspace state so corrupt duplicates and future
  // reducer shape changes cannot force-close a surviving chat surface.
  for (const key of new Set(originalSurfaceKeys)) {
    if (
      !isChatSurface(key) ||
      remainingSurfaceKeys.has(key) ||
      listenerApi
        .getState()
        .workspace.catalog?.inactive.some(({ layout }) =>
          workspaceHasSurface(layout, key),
        )
    )
      continue;
    listenerApi.dispatch(
      closeThread({ id: key.slice("chat:".length), force: true }),
    );
  }
}

startListening({
  matcher: isAnyOf(
    adoptFreshChat,
    newChatAction,
    restoreChat,
    newIntegrationChat,
    removeChatFromCache,
    closeThread,
    switchToThread,
    reorderOpenThreads,
    saveTitle,
    createChatWithId,
    updateChatRuntimeFromSessionState,
    openBuddyChat,
    newBuddyChatAction,
    applyChatEvent,
  ),
  effect: (action, listenerApi) => {
    if (
      applyChatEvent.match(action) &&
      action.payload.type !== "snapshot" &&
      action.payload.type !== "thread_updated" &&
      action.payload.type !== "runtime_updated" &&
      action.payload.type !== "stream_finished"
    ) {
      return;
    }

    persistOpenChatTabs(listenerApi.getState());
  },
});

startListening({
  predicate: (action, state, before) =>
    !!state.workspaceSync.closedResource &&
    (state.pages !== before.pages ||
      selectActiveWorkspaceId(state) !== selectActiveWorkspaceId(before) ||
      isAnyOf(
        openWorkspaceTab,
        setWorkspaceActiveTab,
        setWorkspacePaneActive,
        openSurfaceInNewTab,
        switchWorkspace,
        hydrateWorkspace,
      )(action)),
  effect: (_, api) => {
    api.dispatch(dismissClosedResource());
  },
});

startListening({
  actionCreator: sharedWorkspacesReceived,
  effect: (_, api) => {
    persistOpenChatTabs(api.getState());
    persistWorkspaceLayout(api.getState());
  },
});

startListening({
  predicate: (action, state, previous) =>
    state.workspace !== previous.workspace &&
    !toggleWorkspaceZoom.match(action) &&
    !setContentTaskView.match(action) &&
    !setContentCard.match(action) &&
    (action.type.startsWith("workspace/") ||
      adoptFreshChat.match(action) ||
      appBindingRemoved.match(action) ||
      closeThread.match(action) ||
      removeChatFromCache.match(action)),
  effect: (_action, api) => persistWorkspaceLayout(api.getState()),
});

startListening({
  matcher: isAnyOf(createWorkspace, switchWorkspace, removeWorkspace),
  effect: (action, api) => {
    const before = api.getOriginalState();
    const state = api.getState();
    if (before.workspace === state.workspace) {
      if (
        switchWorkspace.match(action) &&
        action.payload === selectActiveWorkspaceId(state) &&
        !state.workspace.tabs.length &&
        !state.chat.open_thread_ids.length
      )
        api.dispatch(newOrdinaryChat());
      return;
    }
    if (createWorkspace.match(action)) persistOpenChatTabs(state);
    if (removeWorkspace.match(action)) {
      const removed =
        selectActiveWorkspaceId(before) === action.payload
          ? before.workspace
          : before.workspace.catalog?.inactive.find(
              ({ id }) => id === action.payload,
            )?.layout;
      if (removed)
        closeRemovedWorkspaceChats(api, collectWorkspaceSurfaceKeys(removed));
    }
    if (selectActiveWorkspaceId(before) === selectActiveWorkspaceId(state))
      return;
    switchToFocusedWorkspaceChat(api);
    if (
      !state.workspace.tabs.length &&
      selectCurrentPage(state)?.name === "chat"
    ) {
      api.dispatch(newOrdinaryChat());
    }
  },
});

startListening({
  predicate: (action, state, before) =>
    push.match(action) ||
    (state.pages !== before.pages && Boolean(state.workspace.zoomedSurface)),
  effect: (_action, api) => {
    const { workspace } = api.getState();
    if (selectCurrentPage(api.getState())?.name !== "chat") {
      if (workspace.zoomedSurface) api.dispatch(toggleWorkspaceZoom());
      return;
    }
    if (workspace.catalog && !workspace.tabs.length)
      api.dispatch(newOrdinaryChat());
  },
});

startListening({
  actionCreator: applyChatEvent,
  effect: (action, listenerApi) => {
    const event = action.payload;
    if (event.type !== "message_added") return;
    const state = listenerApi.getState();
    if (state.chat.threads[event.chat_id]?.last_applied_seq !== event.seq)
      return;
    if (!isDiffMessage(event.message)) return;
    const artifactChatIds = new Set<string>();
    for (const chunk of event.message.content) {
      const artifactChatId = artifactChatIdFromPath(chunk.file_name);
      if (artifactChatId) artifactChatIds.add(artifactChatId);
      if (chunk.file_action === "rename" && chunk.file_name_rename) {
        const renamedChatId = artifactChatIdFromPath(chunk.file_name_rename);
        if (renamedChatId) artifactChatIds.add(renamedChatId);
      }
    }

    scheduleWorkspaceDiffRefresh(listenerApi.dispatch, artifactChatIds);
  },
});

startListening({
  actionCreator: applyChatEvent,
  effect: async (action, listenerApi) => {
    const event = action.payload;
    if (event.type !== "message_added") return;
    const state = listenerApi.getState();
    if (state.chat.threads[event.chat_id]?.last_applied_seq !== event.seq)
      return;
    const diffChunks = diffChunksFromMessage(event.message);
    if (!diffChunks) return;

    const chunksByPath = new Map<string, DiffChunk[]>();
    const authoritativeUpdates: { path: string; revision: string }[] = [];
    const playerSteps: EditPlayerStep[] = [];
    for (const chunk of diffChunks) {
      const chunks = chunksByPath.get(chunk.file_name) ?? [];
      chunksByPath.set(chunk.file_name, [...chunks, chunk]);
    }

    const liveEdits = selectLiveEditsForChat(state, event.chat_id);
    for (const [path, chunks] of chunksByPath) {
      const renameChunk = chunks.find(
        (chunk) => chunk.file_action === "rename" && chunk.file_name_rename,
      );
      const operation = renameChunk
        ? "rename"
        : chunks.every((chunk) => chunk.file_action === "remove")
          ? "remove"
          : "write";
      const displayedPath = renameChunk?.file_name_rename ?? path;

      listenerApi.dispatch(
        applyLiveFileUpdate({
          chatId: event.chat_id,
          path,
          update: {
            revision: event.seq,
            chunks,
            operation,
            renamedTo: renameChunk?.file_name_rename ?? undefined,
          },
        }),
      );

      playerSteps.push({
        id: `${event.chat_id}:${event.seq}:${displayedPath}`,
        path: displayedPath,
        revision: event.seq,
        line: firstChangedLine(chunks),
        chunks,
        operation,
        renamedTo: renameChunk?.file_name_rename ?? undefined,
      });

      if (liveEdits && operation !== "remove") {
        listenerApi.dispatch(
          ensureLiveEditSplit({
            chatId: event.chat_id,
            filePath: displayedPath,
          }),
        );
      }

      if (operation === "write") {
        const request = listenerApi.dispatch(
          filesApi.endpoints.readFile.initiate(
            { path, chatId: event.chat_id, revision: event.seq },
            { forceRefetch: true, subscribe: false },
          ),
        );
        try {
          const response = await request.unwrap();
          const currentUpdate =
            listenerApi.getState().filesPanel.liveUpdatesByChat[
              event.chat_id
            ]?.[path];
          if (currentUpdate?.revision !== event.seq) continue;
          await listenerApi.dispatch(
            filesApi.util.upsertQueryData(
              "readFile",
              { path, chatId: event.chat_id },
              response,
            ),
          );
          listenerApi.dispatch(
            markLiveFileUpdateAuthoritative({
              chatId: event.chat_id,
              path,
              revision: event.seq,
            }),
          );
          authoritativeUpdates.push({ path, revision: event.seq });
        } catch {
          continue;
        } finally {
          request.unsubscribe();
        }
      } else {
        listenerApi.dispatch(
          filesApi.util.invalidateTags([{ type: "File", id: path }]),
        );
        if (operation === "rename") {
          listenerApi.dispatch(
            filesApi.util.invalidateTags([{ type: "File", id: displayedPath }]),
          );
        }
      }
    }
    const playbackDriven = liveEdits && playerSteps.length > 0;
    if (playbackDriven) {
      listenerApi.dispatch(
        enqueueEditPlayerSteps({ chatId: event.chat_id, steps: playerSteps }),
      );
    }
    if (authoritativeUpdates.length === 0) return;
    await listenerApi.delay(
      playbackDriven ? EDIT_PLAYER_STEP_MS * playerSteps.length + 1_800 : 1_800,
    );
    for (const update of authoritativeUpdates) {
      listenerApi.dispatch(
        clearLiveFileUpdate({
          chatId: event.chat_id,
          path: update.path,
          revision: update.revision,
        }),
      );
    }
  },
});

startListening({
  matcher: isAnyOf(enqueueEditPlayerSteps, setEditPlayerStatus, seekEditPlayer),
  effect: async (_action, listenerApi) => {
    listenerApi.cancelActiveListeners();
    for (;;) {
      const player = selectEditPlayer(listenerApi.getState());
      if (player.status !== "playing") return;
      if (player.index >= player.steps.length) return;
      const step = player.steps[player.index];
      if (step.operation !== "remove") {
        listenerApi.dispatch(
          openFileInFilesPanel({ path: step.path, line: step.line }),
        );
      }
      const speed = player.speed > 0 ? player.speed : 1;
      await listenerApi.delay(EDIT_PLAYER_STEP_MS / speed);
      const current = selectEditPlayer(listenerApi.getState());
      if (current.status !== "playing" || current.steps[current.index] !== step)
        return;
      listenerApi.dispatch(advanceEditPlayer());
    }
  },
});

startListening({
  matcher: isAnyOf(removeChatFromCache, closeThread),
  effect: (action, listenerApi) => {
    const payload = action.payload as { id: string };
    listenerApi.dispatch(clearLiveFileUpdatesForChat(payload.id));
    listenerApi.dispatch(clearWorkspaceChatState(payload.id));
    listenerApi.dispatch(clearTerminalChatState(payload.id));
  },
});

startListening({
  matcher: isAnyOf(closeWorkspaceTab, closeWorkspacePane),
  effect: (action, listenerApi) => {
    const originalState = listenerApi.getOriginalState();
    const removedSurfaces = new Set<string>();
    if (closeWorkspaceTab.match(action)) {
      removedSurfaces.add(action.payload);
      const group = originalState.workspace.groups[action.payload];
      if (group) {
        for (const surface of collectTabIds(group.root)) {
          removedSurfaces.add(surface);
        }
      }
    } else {
      const payload = action.payload as { tabId: string; leafId: string };
      const group = originalState.workspace.groups[payload.tabId];
      const leaf = group ? findLeaf(group.root, payload.leafId) : null;
      for (const surface of leaf?.tabIds ?? []) removedSurfaces.add(surface);
    }
    const remainingSurfaces = collectWorkspaceSurfaceKeys(
      listenerApi.getState().workspace,
    );
    const removedFilePaths = new Set(
      [...removedSurfaces]
        .filter(isFileSurface)
        .map((surface) => surface.slice("file:".length)),
    );
    for (const [chatId, updates] of Object.entries(
      originalState.filesPanel.liveUpdatesByChat,
    )) {
      for (const path of Object.keys(updates ?? {})) {
        if (!removedFilePaths.has(path)) continue;
        if (remainingSurfaces.has(makeSurfaceKey("file", path))) continue;
        listenerApi.dispatch(clearLiveFileUpdate({ chatId, path }));
      }
    }
  },
});

startListening({
  matcher: isAnyOf(
    newChatAction,
    restoreChat,
    newIntegrationChat,
    openBuddyChat,
    newBuddyChatAction,
  ),
  effect: (_action, listenerApi) => {
    openChatInWorkspace(listenerApi);
  },
});

startListening({
  actionCreator: createChatWithId,
  effect: (action, listenerApi) => {
    if (action.payload.openTab === false) return;
    openChatInWorkspace(listenerApi, action.payload.id);
  },
});

startListening({
  actionCreator: switchToThread,
  effect: (action, listenerApi) => {
    if (action.payload.openTab === false) return;
    openChatInWorkspace(listenerApi, action.payload.id);
  },
});

function closeWorkspaceChatTab(
  listenerApi: {
    dispatch: AppDispatch;
    getState: () => RootState;
    getOriginalState: () => RootState;
  },
  surfaceKey: string,
): void {
  const originalWorkspace = listenerApi.getOriginalState().workspace;
  if (!originalWorkspace.tabs.includes(surfaceKey)) return;
  const surfaceKeys = [surfaceKey];

  closeRemovedWorkspaceChats(listenerApi, surfaceKeys);
}

function closeWorkspacePaneChats(
  listenerApi: {
    dispatch: AppDispatch;
    getState: () => RootState;
    getOriginalState: () => RootState;
  },
  payload: { tabId: string; leafId: string },
): void {
  const originalWorkspace = listenerApi.getOriginalState().workspace;
  const group = originalWorkspace.groups[payload.tabId];
  if (!group) return;

  const leaf = findLeaf(group.root, payload.leafId);
  if (!leaf) return;

  closeRemovedWorkspaceChats(listenerApi, leaf.tabIds);
}

startListening({
  matcher: isAnyOf(
    setWorkspaceActiveTab,
    clearTaskSurfaces,
    pinAppToChat,
    positionPinnedView,
    closePaneTab,
    openSurfaceInNewTab,
    closeWorkspaceTab,
    closeWorkspacePane,
    setWorkspacePaneActive,
    focusWorkspacePane,
    addSurfaceToWorkspacePane,
    splitPaneWithSurface,
    sharedWorkspacesReceived,
    hydrateWorkspace,
    reconcileWorkspace,
  ),
  effect: (_action, listenerApi) => {
    switchToFocusedWorkspaceChat(listenerApi);
  },
});

startListening({
  actionCreator: closeWorkspaceTab,
  effect: (action, listenerApi) => {
    closeWorkspaceChatTab(listenerApi, action.payload);
  },
});

startListening({
  actionCreator: closeWorkspacePane,
  effect: (action, listenerApi) => {
    closeWorkspacePaneChats(listenerApi, action.payload);
  },
});

startListening({
  matcher: isAnyOf(
    removeChatFromCache,
    closeThread,
    reorderOpenThreads,
    hydratePersistedChatTabs,
    applyChatEvent,
  ),
  effect: (action, listenerApi) => {
    if (
      applyChatEvent.match(action) &&
      action.payload.type !== "snapshot" &&
      action.payload.type !== "thread_updated"
    ) {
      return;
    }

    listenerApi.dispatch(
      reconcileWorkspace({
        openThreadIds: listenerApi.getState().chat.open_thread_ids,
        contextChatIds: selectWorkspaceContextChatIds(listenerApi.getState()),
      }),
    );
  },
});

startListening({
  actionCreator: setError,
  effect: (action, listenerApi) => {
    const state = listenerApi.getState();
    const chatId = state.chat.current_thread_id || undefined;
    void reportBuddyFrontendError(
      {
        source: "ui_error_state",
        error: action.payload,
        sourceFile: "frontend/ui_error_state",
        toolName: "ui_error_state",
        chatId,
      },
      { getState: () => listenerApi.getState() },
    );
  },
});

startListening({
  actionCreator: newChatAction,
  effect: (_action, listenerApi) => {
    const state = listenerApi.getState();
    const chatId = state.chat.current_thread_id;

    [toolsApi.util.resetApiState(), commandsApi.util.resetApiState()].forEach(
      (api) => listenerApi.dispatch(api),
    );

    listenerApi.dispatch(resetThreadImages({ id: chatId }));
    listenerApi.dispatch(clearThreadPauseReasons({ id: chatId }));
    listenerApi.dispatch(
      setThreadConfirmationStatus({
        id: chatId,
        wasInteracted: false,
        confirmationStatus: true,
      }),
    );
    listenerApi.dispatch(clearError());

    if (_action.payload?.ordinaryDraft) return;
    const mode = _action.payload?.mode;
    if (!mode || !hasConfiguredEngineEndpoint(state) || !chatId) return;
    void seedExplicitNewChat(listenerApi, chatId, { mode }).catch(
      (error: unknown) => {
        listenerApi.dispatch(
          updateChatRuntimeFromSessionState({
            id: chatId,
            session_state: "error",
            error:
              error instanceof Error
                ? error.message
                : "Could not apply the requested chat settings.",
          }),
        );
      },
    );
  },
});

startListening({
  actionCreator: restoreChat,
  effect: (_action, listenerApi) => {
    const state = listenerApi.getState();
    const chatId = state.chat.current_thread_id;

    [toolsApi.util.resetApiState(), commandsApi.util.resetApiState()].forEach(
      (api) => listenerApi.dispatch(api),
    );

    listenerApi.dispatch(resetThreadImages({ id: chatId }));
    listenerApi.dispatch(clearError());
  },
});

// TODO: think about better cache invalidation approach instead of listening for an action dispatching globally
startListening({
  matcher: isAnyOf((d: unknown): d is ReturnType<typeof newIntegrationChat> =>
    newIntegrationChat.match(d),
  ),
  effect: (_action, listenerApi) => {
    [integrationsApi.util.resetApiState()].forEach((api) =>
      listenerApi.dispatch(api),
    );
    listenerApi.dispatch(clearError());
  },
});

startListening({
  // TODO: figure out why this breaks the tests when it's not a function :/
  matcher: isAnyOf(isRejected),
  effect: (action, listenerApi) => {
    const backendConfirmed =
      listenerApi.getState().connection.backendStatus !== "unknown";
    if (
      toolsApi.endpoints.checkForConfirmation.matchRejected(action) &&
      !action.meta.condition
    ) {
      const errorStatus = action.payload?.status;
      const isAuthError = errorStatus === 401;
      const message = isAuthError
        ? AUTH_ERROR_MESSAGE
        : isDetailMessage(action.payload?.data)
          ? action.payload.data.detail
          : `confirmation check from lsp`;

      listenerApi.dispatch(setError(message));
      listenerApi.dispatch(setIsAuthError(isAuthError));
    }
    if (
      integrationsApi.endpoints.deleteIntegration.matchRejected(action) &&
      !action.meta.condition
    ) {
      const errorStatus = action.payload?.status;
      const isAuthError = errorStatus === 401;
      const message = isAuthError
        ? AUTH_ERROR_MESSAGE
        : isDetailMessage(action.payload?.data)
          ? action.payload.data.detail
          : `deleting integrations.`;

      listenerApi.dispatch(setError(message));
      listenerApi.dispatch(setIsAuthError(isAuthError));
    }

    if (
      integrationsApi.endpoints.getIntegrationByPath.matchRejected(action) &&
      !action.meta.condition &&
      !(
        typeof action.meta.arg.originalArgs !== "string" &&
        action.payload?.status === "CUSTOM_ERROR" &&
        action.payload.error === STALE_INTEGRATION_SCOPE
      )
    ) {
      const errorStatus = action.payload?.status;
      const isAuthError = errorStatus === 401;
      const message = isAuthError
        ? AUTH_ERROR_MESSAGE
        : isDetailMessage(action.payload?.data)
          ? action.payload.data.detail
          : `fetching integrations.`;

      listenerApi.dispatch(setError(message));
      listenerApi.dispatch(setIsAuthError(isAuthError));
    }

    if (
      pathApi.endpoints.getFullPath.matchRejected(action) &&
      !action.meta.condition
    ) {
      const errorStatus = action.payload?.status;
      const isAuthError = errorStatus === 401;
      const message = isAuthError
        ? AUTH_ERROR_MESSAGE
        : isDetailMessage(action.payload?.data)
          ? action.payload.data.detail
          : `getting full path of file.`;

      listenerApi.dispatch(setError(message));
      listenerApi.dispatch(setIsAuthError(isAuthError));
    }

    if (
      (providersApi.endpoints.updateProvider.matchRejected(action) ||
        (backendConfirmed &&
          providersApi.endpoints.getProvider.matchRejected(action))) &&
      !action.meta.condition
    ) {
      const payload = action.payload as
        | { status?: number; data?: unknown }
        | undefined;
      const errorStatus = payload?.status;
      const isAuthError = errorStatus === 401;
      const message = isAuthError
        ? AUTH_ERROR_MESSAGE
        : isDetailMessage(payload?.data)
          ? payload.data.detail
          : `provider update error.`;

      listenerApi.dispatch(setError(message));
      listenerApi.dispatch(setIsAuthError(isAuthError));
    }
  },
});

startListening({
  matcher: isAnyOf(
    providersApi.endpoints.updateProvider.matchFulfilled,
    providersApi.endpoints.oauthExchange.matchFulfilled,
  ),
  effect: (action, listenerApi) => {
    if (
      providersApi.endpoints.oauthExchange.matchFulfilled(action) &&
      !action.payload.success
    ) {
      return;
    }
    listenerApi.dispatch(clearError());
  },
});

startListening({
  matcher: isAnyOf(capsModelSnapshotReceived, busProjectionReceived),
  effect: (action, listenerApi) => {
    if (
      busProjectionReceived.match(action) &&
      action.payload.projection.frame?.topic !== "provider.catalog"
    )
      return;
    const state = listenerApi.getState();
    if (!getCapsProvidersErrorMessage(state) || !selectProviderCatalog(state))
      return;
    listenerApi.dispatch(clearCapsProvidersError());
  },
});

startListening({
  actionCreator: setBackendStatus,
  effect: (action, listenerApi) => {
    if (
      action.payload.status !== "online" ||
      listenerApi.getOriginalState().connection.backendStatus === "online"
    )
      return;
    listenerApi.dispatch(clearError());
    listenerApi.dispatch(clearCapsProvidersError());
  },
});

startListening({
  matcher: isAnyOf(updateConfig, setApiKey, setCurrentProjectInfo),
  effect: (_action, listenerApi) => {
    const previous = listenerApi.getOriginalState();
    const current = listenerApi.getState();
    if (
      agentRosterIdentity(previous) === agentRosterIdentity(current) &&
      previous.config.apiKey === current.config.apiKey
    )
      return;
    listenerApi.dispatch(agentSourceChanged());
    listenerApi.dispatch(backgroundAgentsApi.util.resetApiState());
  },
});

startListening({
  actionCreator: updateConfig,
  effect: (_action, listenerApi) => {
    const previousConfig = listenerApi.getOriginalState().config;
    const nextConfig = listenerApi.getState().config;
    const namespaceChanged = syncProjectStorageNamespace(
      listenerApi.getState(),
    );
    if (namespaceChanged) {
      hydratePersistedChatUi(listenerApi);
    }

    if (
      resolveDaemonBaseUrl(previousConfig) !== resolveDaemonBaseUrl(nextConfig)
    ) {
      listenerApi.dispatch(daemonApi.util.resetApiState());
    }

    if (endpointConfigChanged(previousConfig, nextConfig)) {
      listenerApi.dispatch(pingApi.util.resetApiState());
      listenerApi.dispatch(capsApi.util.resetApiState());
      listenerApi.dispatch(providersApi.util.resetApiState());
      listenerApi.dispatch(modelsApi.util.resetApiState());
      listenerApi.dispatch(resetSidebarState({ lspPort: nextConfig.lspPort }));
    }
  },
});

startListening({
  actionCreator: setCurrentProjectInfo,
  effect: (_action, listenerApi) => {
    const namespaceChanged = syncProjectStorageNamespace(
      listenerApi.getState(),
    );
    if (namespaceChanged) {
      hydratePersistedChatUi(listenerApi);
    }
  },
});

startListening({
  matcher: isAnyOf(restoreChat, newChatAction, updateConfig),
  effect: (action, listenerApi) => {
    const state = listenerApi.getState();
    const isUpdate = updateConfig.match(action);

    const host =
      isUpdate && action.payload.host ? action.payload.host : state.config.host;

    listenerApi.dispatch(nextTip({ host }));
  },
});

startListening({
  actionCreator: ideToolCallResponse,
  effect: async (action, listenerApi) => {
    const state = listenerApi.getState();
    const chatId = action.payload.chatId;
    const { toolCallId, accepted } = action.payload;

    listenerApi.dispatch(upsertToolCallIntoHistory(action.payload));

    if (!hasConfiguredEngineEndpoint(state)) return;

    const apiKey = state.config.apiKey;
    const content =
      accepted === true
        ? "The user accepted the changes."
        : accepted === false
          ? "The user rejected the changes."
          : "The user applied the changes with modifications.";

    try {
      await sendChatCommand(chatId, state.config, apiKey ?? undefined, {
        type: "ide_tool_result",
        tool_call_id: toolCallId,
        content,
        tool_failed: accepted === false,
      });
    } catch {
      // Silently ignore - backend may not support this command
    }
  },
});

startListening({
  matcher: isAnyOf(updateConfig.match, setThemeMode.match),
  effect: (_action, listenerApi) => {
    const appearance = listenerApi.getState().config.themeProps.appearance;
    if (appearance === "light" && document.body.className !== "vscode-light") {
      document.body.className = "vscode-light";
    } else if (
      appearance === "dark" &&
      document.body.className !== "vscode-dark"
    ) {
      document.body.className = "vscode-dark";
    } else if (appearance === "inherit") {
      // Drop classes written for previous explicit choices so "inherit"
      // resolves from the host/system signal instead of a stale class.
      document.body.classList.remove("vscode-light", "vscode-dark");
    }
  },
});

startListening({
  actionCreator: saveTitle,
  effect: async (action, listenerApi) => {
    const state = listenerApi.getState();
    const apiKey = state.config.apiKey;
    const chatId = action.payload.id;
    const title = action.payload.title;
    const isTitleGenerated = action.payload.isTitleGenerated;

    if (!hasConfiguredEngineEndpoint(state) || !chatId) return;

    try {
      const { sendChatCommand } = await import(
        "../services/refact/chatCommands"
      );
      await sendChatCommand(chatId, state.config, apiKey ?? undefined, {
        type: "set_params",
        patch: { title, is_title_generated: isTitleGenerated },
      });
    } catch {
      // Silently ignore - backend may not support this command
    }
  },
});

function isSettledExecStatus(status: string): boolean {
  return (
    status === "exited" ||
    status === "failed" ||
    status === "killed" ||
    status === "timed_out" ||
    status === "sandbox_launcher_failed"
  );
}

function settledProcessId(message: ChatMessage): string | undefined {
  const completion = readRecoveredProcessCompletion(message);
  if (completion && isSettledExecStatus(completion.status)) {
    return completion.processId;
  }
  if (!isToolMessage(message)) return;
  const exec =
    extractExecMetadata(message.extra) ??
    ("exec" in message
      ? extractExecMetadata({ exec: message.exec })
      : undefined);
  if (exec?.process_id && exec.status && isSettledExecStatus(exec.status)) {
    return exec.process_id;
  }
}

startListening({
  actionCreator: applyChatEvent,
  effect: (action, listenerApi) => {
    const event = action.payload;
    if (event.type === "exec_process_spawned") {
      listenerApi.dispatch(
        sessionAdded({
          chatId: event.chat_id,
          session: terminalSessionFromProcess({
            process_id: event.process.process_id,
            command_preview: event.process.command_preview,
            status: event.process.status,
            tty: event.process.tty,
          }),
        }),
      );
      return;
    }
    if (event.type === "process_completed") {
      const { status } = event;
      if (isSettledExecStatus(status)) {
        listenerApi.dispatch(
          sessionRemoved({
            chatId: event.chat_id,
            processId: event.process_id,
          }),
        );
      }
    }
    if (event.type === "message_added" || event.type === "message_updated") {
      const processId = settledProcessId(event.message);
      if (processId) {
        listenerApi.dispatch(
          sessionRemoved({ chatId: event.chat_id, processId }),
        );
      }
    }
    if (event.type === "snapshot") {
      const sessions = selectTerminalSessions(
        listenerApi.getState(),
        event.chat_id,
      );
      const openIds = new Set(sessions.map((session) => session.process_id));
      const completedIds = new Set<string>();
      const recentIds = new Set<string>();
      for (let index = event.messages.length - 1; index >= 0; index -= 1) {
        const processId = settledProcessId(event.messages[index]);
        if (!processId) continue;
        if (openIds.delete(processId)) completedIds.add(processId);
        if (recentIds.size < MAX_RECENTLY_CLOSED_PROCESSES)
          recentIds.add(processId);
        if (
          openIds.size === 0 &&
          recentIds.size === MAX_RECENTLY_CLOSED_PROCESSES
        ) {
          break;
        }
      }
      const processIds = [...completedIds, ...Array.from(recentIds).reverse()];
      if (processIds.length > 0) {
        listenerApi.dispatch(
          completedSessionsReconciled({ chatId: event.chat_id, processIds }),
        );
      }
    }
    if (event.type === "ide_tool_required") {
      listenerApi.dispatch(
        ideToolRequired({
          chatId: event.chat_id,
          toolCallId: event.tool_call_id,
          toolName: event.tool_name,
          args: event.args,
        }),
      );
    }
  },
});

startListening({
  actionCreator: applyChatEvent,
  effect: (action, listenerApi) => {
    const event = action.payload;
    if (event.type !== "message_added") return;
    const message = event.message;
    if (!isEventMessage(message)) return;
    if (getEventMetadata(message)?.subkind !== "cron_fire") return;
    listenerApi.dispatch(cronFireReceived(Date.now()));
  },
});

function readRecoveredProcessCompletion(
  message: ChatMessage,
): RecoveredProcessCompletion | null {
  if (!isEventMessage(message)) return null;
  const metadata = getEventMetadata(message);
  if (!metadata || metadata.subkind !== "process_completed") return null;
  const payload = metadata.payload;
  if (typeof payload !== "object" || payload === null) return null;
  const record = payload as Record<string, unknown>;
  const processId = record.process_id;
  if (typeof processId !== "string" || processId.length === 0) return null;
  return {
    processId,
    status: typeof record.status === "string" ? record.status : "",
    exitCode: typeof record.exit_code === "number" ? record.exit_code : null,
    shortDescription:
      typeof record.short_description === "string"
        ? record.short_description
        : "",
    mode: typeof record.mode === "string" ? record.mode : "",
  };
}

export function planProcessCompletionRecovery(
  chatId: string,
  currentThreadId: string | null | undefined,
  prevSnapshotReceived: boolean,
  prevMessages: readonly ChatMessage[],
  snapshotMessages: readonly ChatMessage[],
): RecoveredProcessCompletion[] {
  if (!prevSnapshotReceived) return [];
  if (currentThreadId === chatId) return [];

  const knownProcessIds = new Set<string>();
  for (const message of prevMessages) {
    const completion = readRecoveredProcessCompletion(message);
    if (completion) knownProcessIds.add(completion.processId);
  }

  const completions: RecoveredProcessCompletion[] = [];
  const collected = new Set<string>();
  for (const message of snapshotMessages) {
    const completion = readRecoveredProcessCompletion(message);
    if (!completion) continue;
    if (knownProcessIds.has(completion.processId)) continue;
    if (collected.has(completion.processId)) continue;
    collected.add(completion.processId);
    completions.push(completion);
  }
  return completions;
}

startListening({
  actionCreator: applyChatEvent,
  effect: (action, listenerApi) => {
    const event = action.payload;
    if (event.type !== "snapshot") return;
    const prevRuntime =
      listenerApi.getOriginalState().chat.threads[event.chat_id];
    if (!prevRuntime) return;

    const completions = planProcessCompletionRecovery(
      event.chat_id,
      listenerApi.getState().chat.current_thread_id,
      prevRuntime.snapshot_received,
      prevRuntime.thread.messages,
      event.messages,
    );

    if (completions.length > 0) {
      listenerApi.dispatch(
        processCompletionsRecovered({
          threadId: event.chat_id,
          completions,
        }),
      );
    }
  },
});

// Type definitions for tool message content
interface TaskDoneContent {
  type: "task_done";
  summary?: string;
  knowledge_path?: string;
}

interface AskQuestionsContent {
  type: "ask_questions";
  questions: { id: string; type: string; text: string; options?: string[] }[];
}

type ToolMessageContent =
  | TaskDoneContent
  | AskQuestionsContent
  | { type: string };

function isTaskDoneContent(
  content: ToolMessageContent,
): content is TaskDoneContent {
  return content.type === "task_done";
}

function isAskQuestionsContent(
  content: ToolMessageContent,
): content is AskQuestionsContent {
  return (
    content.type === "ask_questions" &&
    "questions" in content &&
    Array.isArray(content.questions)
  );
}

let cachedPostMessage: ((message: Record<string, unknown>) => void) | null =
  null;

function getPostMessageForHost(): (message: Record<string, unknown>) => void {
  if (cachedPostMessage) return cachedPostMessage;
  if (window.acquireVsCodeApi) {
    cachedPostMessage = window.acquireVsCodeApi().postMessage;
  } else if (window.postIntellijMessage) {
    cachedPostMessage = window.postIntellijMessage;
  } else {
    cachedPostMessage = (msg) => window.postMessage(msg, "*");
  }
  return cachedPostMessage;
}

function isIdeHost(): boolean {
  return !!(window.acquireVsCodeApi ?? window.postIntellijMessage);
}

function safeParseJson(str: string): unknown {
  try {
    return JSON.parse(str);
  } catch {
    return undefined;
  }
}

startListening({
  actionCreator: applyChatEvent,
  effect: (action, listenerApi) => {
    if (!isIdeHost()) return;
    const state = listenerApi.getState();
    const event = action.payload;
    const scope = {
      projectRoot: resolveProjectRoot(
        state.current_project.projectRoot,
        state.current_project.workspaceRoots,
      ),
      endpointIdentity: getEngineEndpointIdentity(state.config),
    };
    scopeHostDecisions(scope);
    if (event.type === "snapshot") {
      for (const payload of observeHostQuestionStatuses(
        scope,
        event.chat_id,
        event.pending_questions,
      )) {
        getPostMessageForHost()(ideDecisionResolved(payload));
      }
      return;
    }
    if (event.type !== "message_added") return;
    if (state.chat.threads[event.chat_id]?.last_applied_seq !== event.seq)
      return;

    const msg = event.message;
    if (!isToolMessage(msg)) return;
    if (typeof msg.content !== "string") return;

    const parsed = safeParseJson(msg.content);
    if (!parsed || typeof parsed !== "object") return;

    const content = parsed as ToolMessageContent;
    const chatId = event.chat_id;
    const toolCallId = msg.tool_call_id;
    const postToIde = getPostMessageForHost();

    if (isTaskDoneContent(content)) {
      postToIde(
        ideTaskDone({
          chatId,
          toolCallId,
          summary: content.summary ?? "Task completed",
          knowledgePath: content.knowledge_path,
        }),
      );
    } else if (isAskQuestionsContent(content)) {
      const native = state.chat.threads[chatId]?.thread.pending_questions?.find(
        (question) => question.tool_call_id === toolCallId,
      );
      if (native && native.status !== "pending") return;
      const askedAtMs =
        native?.asked_at_ms ?? (parsed as { asked_at_ms?: number }).asked_at_ms;
      const payload = {
        chatId,
        toolCallId,
        questions: content.questions,
        askedAtMs,
        scope,
        origin: "native_chat_event" as const,
      };
      if (announceHostDecision(payload, scope))
        postToIde(ideAskQuestions(payload));
    }
  },
});

const isSamplingSettingsAction = isAnyOf(
  setBoostReasoning,
  setReasoningEffort,
  setThinkingBudget,
  setTemperature,
  setFrequencyPenalty,
  setMaxTokens,
);
startListening({
  matcher: isSamplingSettingsAction,
  effect: (action, listenerApi) => {
    if (!isSamplingSettingsAction(action)) return;
    const { chatId } = action.payload;
    const value = action.payload.value;
    if (!hasConfiguredEngineEndpoint(listenerApi.getState()) || !chatId) return;
    if (setBoostReasoning.match(action)) {
      stageOrdinarySettings(listenerApi, chatId, {
        boost_reasoning: action.payload.value,
        ...(action.payload.value ? { temperature: null } : {}),
      });
    } else if (setReasoningEffort.match(action)) {
      stageOrdinarySettings(listenerApi, chatId, {
        reasoning_effort: action.payload.value,
        ...(action.payload.value != null ? { temperature: null } : {}),
      });
    } else if (setThinkingBudget.match(action)) {
      stageOrdinarySettings(listenerApi, chatId, {
        thinking_budget: action.payload.value,
        ...(action.payload.value != null ? { temperature: null } : {}),
      });
    } else if (setTemperature.match(action)) {
      stageOrdinarySettings(listenerApi, chatId, {
        temperature: typeof value === "number" ? value : null,
      });
    } else if (setFrequencyPenalty.match(action)) {
      stageOrdinarySettings(listenerApi, chatId, {
        frequency_penalty: typeof value === "number" ? value : null,
      });
    } else {
      stageOrdinarySettings(listenerApi, chatId, {
        max_tokens: typeof value === "number" ? value : null,
      });
    }
  },
});

const isValidatedSettingsAction = isAnyOf(
  setAutoCompressionCap,
  setAutoApproveEditingTools,
  setAutoApproveDangerousCommands,
  setIncludeProjectInfo,
  setContextTokensCap,
  setParallelToolCalls,
  setAutoCompactEnabled,
  setAutoEnrichmentEnabled,
);
startListening({
  matcher: isValidatedSettingsAction,
  effect: (action, listenerApi) => {
    if (!isValidatedSettingsAction(action)) return;
    const { chatId, value } = action.payload;
    if (
      !chatId ||
      (!listenerApi.getState().chat.threads[chatId]?.draft_settings &&
        !hasConfiguredEngineEndpoint(listenerApi.getState()))
    )
      return;
    const field = setAutoCompressionCap.match(action)
      ? "auto_compression_cap"
      : setAutoApproveEditingTools.match(action)
        ? "auto_approve_editing_tools"
        : setAutoApproveDangerousCommands.match(action)
          ? "auto_approve_dangerous_commands"
          : setIncludeProjectInfo.match(action)
            ? "include_project_info"
            : setContextTokensCap.match(action)
              ? "context_tokens_cap"
              : setParallelToolCalls.match(action)
                ? "parallel_tool_calls"
                : setAutoCompactEnabled.match(action)
                  ? "auto_compact_enabled"
                  : "auto_enrichment_enabled";
    if (
      setAutoApproveEditingTools.match(action) ||
      setAutoApproveDangerousCommands.match(action)
    ) {
      stageValidatedSettings(listenerApi, chatId, { [field]: value });
    } else {
      stageOrdinarySettings(listenerApi, chatId, { [field]: value });
    }
  },
});

startListening({
  predicate: (action, now, before) =>
    !sameSettingsConnection(before, now) ||
    before.config.backendReady !== now.config.backendReady ||
    before.config.connectionStatus !== now.config.connectionStatus ||
    (!now.eventBus.localDaemon &&
      before.connection.browserOnline !== now.connection.browserOnline) ||
    (before.connection.backendStatus !== now.connection.backendStatus &&
      now.connection.backendStatus === "offline") ||
    (before.eventBus.status !== now.eventBus.status &&
      ["reconnecting", "failed"].includes(now.eventBus.status)) ||
    (before.eventBus.identity?.instance_id !== undefined &&
      before.eventBus.identity.instance_id !==
        now.eventBus.identity?.instance_id) ||
    eventBusSlice.actions.bindingReset.match(action) ||
    stopEventBus.match(action),
  effect: (_action, api) => {
    api.dispatch(invalidateDraftCreation());
  },
});

const isModelModeAction = isAnyOf(
  setToolUse,
  setChatMode,
  setThreadMode,
  setChatModel,
);
startListening({
  matcher: isModelModeAction,
  effect: (action, listenerApi) => {
    if (!isModelModeAction(action)) return;
    const state = listenerApi.getState();
    const current = state.chat.current_thread_id;
    const chatId =
      typeof action.payload === "string"
        ? current
        : action.payload.chatId ?? current;
    const rt = state.chat.threads[chatId];
    if (
      !chatId ||
      !rt ||
      (!rt.draft_settings && !hasConfiguredEngineEndpoint(state))
    )
      return;
    if (setChatModel.match(action)) {
      const previous = selectThreadById(listenerApi.getOriginalState(), chatId);
      stageOrdinarySettings(
        listenerApi,
        chatId,
        chatModelPatch(previous, action.payload.model),
      );
      return;
    }
    if (setToolUse.match(action)) {
      stageOrdinarySettings(listenerApi, chatId, {
        tool_use: action.payload,
        mode: rt.thread.mode,
      });
      return;
    }
    if (setThreadMode.match(action) && rt.thread.messages.length > 0) return;
    const mode =
      typeof action.payload === "string" ? action.payload : action.payload.mode;
    stageOrdinarySettings(listenerApi, chatId, { mode });
  },
});

const isSettingsObservationAction = isAnyOf(
  applyChatEvent,
  observeChatSettingsHeader,
);
startListening({
  matcher: isSettingsObservationAction,
  effect: (action, listenerApi) => {
    if (!isSettingsObservationAction(action)) return;
    if (observeChatSettingsHeader.match(action)) {
      flushChatSettings(listenerApi, action.payload.chatId);
    } else if (
      action.payload.type === "snapshot" ||
      action.payload.type === "thread_updated"
    ) {
      flushChatSettings(listenerApi, action.payload.chat_id);
    }
  },
});

startListening({
  predicate: (_action, current, previous) =>
    !sameSettingsConnection(previous, current) ||
    previous.config.backendReady !== current.config.backendReady ||
    previous.config.connectionStatus !== current.config.connectionStatus,
  effect: (_action, listenerApi) => {
    const keepProfile = sameSettingsConnection(
      listenerApi.getOriginalState(),
      listenerApi.getState(),
    );
    listenerApi.dispatch(clearChatSettingsConnection({ keepProfile }));
  },
});

startListening({
  matcher: isAnyOf(
    setChatModel,
    setBoostReasoning,
    setReasoningEffort,
    setThinkingBudget,
    setTemperature,
    setMaxTokens,
    setIncreaseMaxTokens,
    setIncludeProjectInfo,
    setAreFollowUpsEnabled,
    setChatMode,
    setThreadMode,
    setSystemPrompt,
  ),
  effect: (_action, listenerApi) => {
    const state = listenerApi.getState();
    const chatId = setThreadMode.match(_action)
      ? _action.payload.chatId
      : setChatModel.match(_action)
        ? _action.payload.chatId ?? state.chat.current_thread_id
        : setChatMode.match(_action)
          ? typeof _action.payload === "string"
            ? state.chat.current_thread_id
            : _action.payload.chatId ?? state.chat.current_thread_id
          : setIncreaseMaxTokens.match(_action) &&
              typeof _action.payload !== "boolean"
            ? _action.payload.chatId
            : setMaxNewTokens.match(_action) &&
                typeof _action.payload !== "number"
              ? _action.payload.chatId ?? state.chat.current_thread_id
              : state.chat.current_thread_id;
    const actionChatId =
      "payload" in _action &&
      _action.payload &&
      typeof _action.payload === "object" &&
      "chatId" in _action.payload &&
      typeof _action.payload.chatId === "string"
        ? _action.payload.chatId
        : chatId;
    const runtime = state.chat.threads[actionChatId];
    if (!runtime || runtime.draft_settings) return;

    const isUnstartedChat = runtime.thread.messages.length === 0;
    const shouldPersistForNewChats =
      isUnstartedChat ||
      setBoostReasoning.match(_action) ||
      setReasoningEffort.match(_action) ||
      setThinkingBudget.match(_action);
    if (!shouldPersistForNewChats) return;

    // Persist the updated param(s) as defaults for *new* chats.
    // IMPORTANT: For started chats, we only persist reasoning-related toggles
    // (boost_reasoning / reasoning_effort / thinking_budget), keeping other
    // sampling params “sticky” only before the first message.
    const mode = runtime.thread.mode;
    const patch: Parameters<typeof saveLastThreadParams>[0] = { mode };

    if (isUnstartedChat) {
      patch.model = runtime.thread.model;
      patch.max_tokens = runtime.thread.max_tokens ?? undefined;
      patch.increase_max_tokens = runtime.thread.increase_max_tokens;
      patch.include_project_info = runtime.thread.include_project_info;
      patch.system_prompt = state.chat.system_prompt;
      patch.follow_ups_enabled = state.chat.follow_ups_enabled;
    }

    if (setBoostReasoning.match(_action)) {
      patch.boost_reasoning = runtime.thread.boost_reasoning;
    }
    if (setReasoningEffort.match(_action)) {
      patch.reasoning_effort = runtime.thread.reasoning_effort ?? undefined;
    }
    if (setThinkingBudget.match(_action)) {
      patch.thinking_budget = runtime.thread.thinking_budget ?? undefined;
    }

    // Still persist model changes after start (matches current UX).
    if (setChatModel.match(_action)) {
      patch.model = runtime.thread.model;
    }

    saveLastThreadParams(patch);
  },
});

// Thread params (model, temperature, etc.) are now sent synchronously
// before the user_message in each submit code path (actions.ts, useChatActions.ts),
// eliminating the race condition where this async listener could fire
// after the user_message had already triggered generation.

function clearDeletedTaskState(
  taskId: string,
  listenerApi: {
    dispatch: AppDispatch;
    getState: () => RootState;
  },
): void {
  const state = listenerApi.getState();
  const threads = state.chat.threads as Record<
    string,
    | {
        thread: {
          task_meta?: { task_id: string };
        };
      }
    | undefined
  >;

  for (const [threadId, runtime] of Object.entries(threads)) {
    if (!runtime) continue;
    if (runtime.thread.task_meta?.task_id === taskId) {
      listenerApi.dispatch(closeThread({ id: threadId, force: true }));
    }
  }

  listenerApi.dispatch(closeTask(taskId));

  const currentPage = selectCurrentPage(listenerApi.getState());
  if (currentPage?.name === "task workspace" && currentPage.taskId === taskId) {
    listenerApi.dispatch(popBackTo({ name: "history" }));
  }
}

startListening({
  matcher: isAnyOf(updateConfig, setApiKey, setCurrentProjectInfo),
  effect: (_action, listenerApi) => {
    const previous = listenerApi.getOriginalState();
    const current = listenerApi.getState();
    const cacheScopeChanged =
      getEngineEndpointIdentity(previous.config) !==
        getEngineEndpointIdentity(current.config) ||
      resolveProjectRoot(
        previous.current_project.projectRoot,
        previous.current_project.workspaceRoots,
      ) !==
        resolveProjectRoot(
          current.current_project.projectRoot,
          current.current_project.workspaceRoots,
        ) ||
      previous.config.apiKey !== current.config.apiKey;
    if (cacheScopeChanged) {
      listenerApi.dispatch(tasksApi.util.resetApiState());
      listenerApi.dispatch(taskDocumentsApi.util.resetApiState());
      listenerApi.dispatch(taskMemoriesApi.util.resetApiState());
    }
  },
});

startListening({
  matcher: tasksApi.endpoints.deleteTask.matchFulfilled,
  effect: (action, listenerApi) => {
    const taskId = action.meta.arg.originalArgs;
    clearDeletedTaskState(taskId, listenerApi);
  },
});

startListening({
  actionCreator: taskSseEventReceived,
  effect: (action, listenerApi) => {
    const event = action.payload;
    if (event.type === "task_deleted") {
      clearDeletedTaskState(event.task_id, listenerApi);
    }
  },
});

// ─── Buddy runtime-queue manager ───────────────────────────────────────────
// Dequeue exactly once (in Redux middleware) so multiple mounted useBuddyState
// instances never race to dispatch dequeueRuntimeEvent simultaneously.
listenerMiddleware.startListening({
  matcher: isAnyOf(
    enqueueRuntimeEvent,
    clearNowPlaying,
    setBuddySnapshot,
    setBuddyStateProjection,
  ),
  effect: (_action, { getState, dispatch }) => {
    const buddy = (getState() as RootState).buddy;
    if (buddy.nowPlaying === null && buddy.runtimeQueue.length > 0) {
      dispatch(dequeueRuntimeEvent());
    }
  },
});

// ─── Buddy speech TTL ──────────────────────────────────────────────────────
// The engine emits BuddySpeechItem with `persistent: bool` and `ttl_seconds`,
// but nothing clears non-persistent speeches client-side, so they hang in the
// cloud until the user dismisses them or another speech overwrites them.
// `registerBuddySpeechTtlListener` honors the TTL — see `buddySpeechTtl.ts`.
registerBuddySpeechTtlListener(listenerMiddleware);

startListening({
  actionCreator: closePaneTab,
  effect: (action, listenerApi) => {
    const { tabId, leafId, surfaceKey } = action.payload;
    const group = listenerApi.getOriginalState().workspace.groups[tabId];
    if (!group || !findLeaf(group.root, leafId)?.tabIds.includes(surfaceKey))
      return;
    if (!isChatSurface(surfaceKey)) return;
    const state = listenerApi.getState();
    if (
      workspaceHasSurface(state.workspace, surfaceKey) ||
      state.workspace.catalog?.inactive.some(({ layout }) =>
        workspaceHasSurface(layout, surfaceKey),
      )
    )
      return;
    const chatId = surfaceKey.slice("chat:".length);
    listenerApi.dispatch(closeThread({ id: chatId }));
  },
});

// Tasks UI actions are lifecycle-only; neither direction deletes engine tasks,
// planner trajectories, worktrees, or running agents.
startListening({
  actionCreator: openTask,
  effect: (action, api) => {
    const key = makeSurfaceKey("task", action.payload.id);
    if (!collectWorkspaceSurfaceKeys(api.getState().workspace).has(key))
      api.dispatch(openWorkspaceTab(key));
  },
});
startListening({
  actionCreator: closeTask,
  effect: (action, api) => {
    api.dispatch(clearTaskSurfaces(action.payload));
  },
});
startListening({
  matcher: isAnyOf(
    closePaneTab,
    closeWorkspaceTab,
    closeWorkspacePane,
    removeWorkspace,
    clearTaskSurfaces,
  ),
  effect: (action, api) => {
    const original = api.getOriginalState().workspace;
    const removed = removeWorkspace.match(action)
      ? original.catalog?.inactive.find((item) => item.id === action.payload)
          ?.layout
      : undefined;
    const before = collectWorkspaceSurfaceKeys(removed ?? original);
    const after = collectWorkspaceSurfaceKeys(api.getState().workspace);
    for (const key of before) {
      if (
        !clearTaskSurfaces.match(action) &&
        key.startsWith("task:") &&
        !after.has(key) &&
        !api
          .getState()
          .workspace.catalog?.inactive.some(({ layout }) =>
            workspaceHasSurface(layout, key),
          )
      )
        api.dispatch(closeTask(key.slice("task:".length)));
    }
    if (
      !removeWorkspace.match(action) &&
      before.size > 0 &&
      after.size === 0 &&
      selectCurrentPage(api.getState())?.name === "chat"
    ) {
      api.dispatch(popBackTo({ name: "history" }));
    }
  },
});

// Keep throttling isolated to each store and discard expired chat entries.
const pythonWorkspaceCallInvalidations = new WeakMap<
  object,
  Map<string, number>
>();
startListening({
  actionCreator: applyChatEvent,
  effect: (action, listenerApi) => {
    const event = action.payload;
    if (event.type !== "python_run_update") return;
    if (event.update.kind === "call_finished") {
      let lastCalls = pythonWorkspaceCallInvalidations.get(
        listenerApi.dispatch,
      );
      if (!lastCalls) {
        lastCalls = new Map();
        pythonWorkspaceCallInvalidations.set(listenerApi.dispatch, lastCalls);
      }
      const now = Date.now();
      for (const [chatId, timestamp] of lastCalls) {
        if (now - timestamp >= 2000) lastCalls.delete(chatId);
      }
      if (lastCalls.has(event.chat_id)) return;
      lastCalls.set(event.chat_id, now);
    } else if (
      event.update.kind !== "started" &&
      event.update.kind !== "finished"
    ) {
      return;
    }
    listenerApi.dispatch(
      artifactsApi.util.invalidateTags([
        { type: "Artifact", id: event.chat_id },
      ]),
    );
  },
});
