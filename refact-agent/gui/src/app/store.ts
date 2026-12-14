import { appWorkspacePersistenceMiddleware } from "../features/Apps/appWorkspacePersistence";
import {
  browserViewsSlice,
  browserWorkspaceMiddleware,
} from "../features/Browser/browserViews";
import { browserShellSlice } from "../features/Browser/shell/browserShellSlice";
import { browserShellScopeMiddleware } from "../features/Browser/shell/browserShellScope";
import { browserShellApi } from "../services/refact/browserShellApi";
import { appsSlice } from "../features/Apps/appsSlice";
import { appsApi } from "../services/refact/apps";
import { surfaceSessionMiddleware } from "../features/Workspace/surfaceSessionState";
import { workspaceSyncReducer } from "../features/Workspace/sharedWorkspaceStatus";
import { combineSlices, configureStore } from "@reduxjs/toolkit";
import { storage } from "./storage";
import { registerPendingSubmissionStore } from "../features/Chat/PendingSubmission/state";
import { pruneStaleDraftMessages } from "../utils/threadStorage";
import {
  FLUSH,
  PAUSE,
  PERSIST,
  PURGE,
  REGISTER,
  REHYDRATE,
  persistReducer,
  persistStore,
  type PersistedState,
} from "redux-persist";
import { organizationApi } from "../services/refact/organization";
import { codeIntelApi } from "../services/refact/codeIntel";
import {
  capsApi,
  promptsApi,
  toolsApi,
  commandsApi,
  pathApi,
  pingApi,
  integrationsApi,
  knowledgeApi,
  knowledgeGraphApi,
  ragStatusApi,
  bugReportApi,
  providersApi,
  modelsApi,
  trajectoriesApi,
  trajectoryApi,
  tasksApi,
  taskMemoriesApi,
  taskDocumentsApi,
  browserApi,
  worktreesApi,
  indexingSettingsApi,
  performanceApi,
  skillsSettingsApi,
  backgroundAgentsApi,
} from "../services/refact";
import { daemonApi } from "../services/refact/daemon";
import { chatModesApi } from "../services/refact/chatModes";
import { customizationApi } from "../services/refact/customization";
import { projectInformationApi } from "../services/refact/projectInformation";
import { webSearchSettingsApi } from "../services/refact/webSearchSettings";
import { extensionsApi } from "../services/refact/extensions";
import { pluginsApi } from "../services/refact/plugins";
import { tipOfTheDaySlice } from "../features/TipOfTheDay";
import {
  reducer as configReducer,
  selectCapabilities,
} from "../features/Config/configSlice";
import { activeFileReducer } from "../features/Chat/activeFile";
import { selectedSnippetReducer } from "../features/Chat/selectedSnippet";
import { chatReducer } from "../features/Chat/Thread/reducer";
import {
  historySlice,
  historyMiddleware,
} from "../features/History/historySlice";
import { errorSlice } from "../features/Errors/errorsSlice";

import { pagesSlice } from "../features/Pages/pagesSlice";
import mergeInitialState from "redux-persist/lib/stateReconciler/autoMergeLevel2";
import { listenerMiddleware } from "./middleware";
import {
  eventBusMiddleware,
  eventBusSlice,
} from "../services/refact/eventBus/store";
import { informationSlice } from "../features/Errors/informationSlice";
import { linksApi } from "../services/refact/links";
import { integrationsSlice } from "../features/Integrations";
import { currentProjectInfoReducer } from "../features/Chat/currentProject";
import { patchesAndDiffsTrackerSlice } from "../features/PatchesAndDiffsTracker/patchesAndDiffsTrackerSlice";
import { tasksSlice } from "../features/Tasks";
import { knowledgeSlice } from "../features/Knowledge/knowledgeSlice";
import { connectionSlice } from "../features/Connection";
import { browserSlice } from "../features/Browser";
import { designSlice } from "../features/Design";
import { mcpServerInfoApi } from "../services/refact/mcpServerInfo";
import { mcpInteractionsApi } from "../services/refact/mcpInteractions";
import { mcpMarketplaceApi } from "../services/refact/mcpMarketplace";
import { extensionsMarketplaceApi } from "../services/refact/extensionsMarketplace";
import { memoryEnrichmentApi } from "../services/refact/memoryEnrichment";
import { gitReadApi } from "../services/refact/gitRead";
import { reviewApi } from "../services/refact/review";
import { reviewAdmissionMiddleware } from "../features/Review/reviewAdmission";
import { buddySlice } from "../features/Buddy/buddySlice";
import { configureBuddyFrontendErrorReporter } from "../features/Buddy/reportBuddyFrontendError";
import { sidebarReducer } from "../features/Sidebar/sidebarSlice";
import { buddyApi } from "../services/refact/buddy";
import { notificationsSlice } from "../features/Notifications";
import { schedulerSlice } from "../features/Scheduler";
import { schedulerApi } from "../services/refact/schedulerApi";
import {
  normalizeWorkspaceDock,
  reconcileWorkspaceState,
  selectWorkspaceContextChatIds,
  workspaceSlice,
} from "../features/Workspace/workspaceSlice";
import { terminalSlice } from "../features/Workspace/TerminalPanel/terminalSlice";
import { dashboardSlice } from "../features/DaemonDashboard/dashboardSlice";
import { filesApi } from "../services/refact/files";
import { filesPanelSlice } from "../features/Workspace/FilesPanel/filesPanelSlice";
import { gitPanelSlice } from "../features/Workspace/GitPanel/gitPanelSlice";
import { privacyApi } from "../services/refact/privacy";
import { shellPolicyApi } from "../services/refact/shellPolicy";
import { agentsPanelSlice } from "../features/AgentsPanel/agentsPanelSlice";

const tipOfTheDayPersistConfig = {
  key: "totd",
  storage: storage(),
  stateReconciler: mergeInitialState,
};

const persistedTipOfTheDayReducer = persistReducer<
  ReturnType<typeof tipOfTheDaySlice.reducer>
>(tipOfTheDayPersistConfig, tipOfTheDaySlice.reducer);

type PersistedWorkspaceState = ReturnType<typeof workspaceSlice.reducer>;

const workspacePersistConfig = {
  key: "workspace",
  storage: storage(),
  whitelist: ["dock"],
  version: 1,
  stateReconciler: mergeInitialState,
  migrate: (state?: PersistedState) =>
    Promise.resolve(
      state
        ? {
            ...state,
            dock: normalizeWorkspaceDock(
              (state as Partial<PersistedWorkspaceState>).dock,
            ),
          }
        : state,
    ),
};

const persistedWorkspaceReducer = persistReducer<PersistedWorkspaceState>(
  workspacePersistConfig,
  workspaceSlice.reducer,
) as unknown as typeof workspaceSlice.reducer;

// https://redux-toolkit.js.org/api/combineSlices
// `combineSlices` automatically combines the reducers using
// their `reducerPath`s, therefore we no longer need to call `combineReducers`.
const rootReducer = combineSlices(
  {
    // tipOfTheDay: persistedTipOfTheDayReducer,
    [tipOfTheDaySlice.reducerPath]: persistedTipOfTheDayReducer,
    [workspaceSlice.reducerPath]: persistedWorkspaceReducer,
    workspaceSync: workspaceSyncReducer,
    config: configReducer,
    active_file: activeFileReducer,
    current_project: currentProjectInfoReducer,
    sidebar: sidebarReducer,
    selected_snippet: selectedSnippetReducer,
    chat: chatReducer,
    [appsApi.reducerPath]: appsApi.reducer,
    [organizationApi.reducerPath]: organizationApi.reducer,
    [codeIntelApi.reducerPath]: codeIntelApi.reducer,
    [capsApi.reducerPath]: capsApi.reducer,
    [promptsApi.reducerPath]: promptsApi.reducer,
    [toolsApi.reducerPath]: toolsApi.reducer,
    [commandsApi.reducerPath]: commandsApi.reducer,
    [pathApi.reducerPath]: pathApi.reducer,
    [pingApi.reducerPath]: pingApi.reducer,
    [linksApi.reducerPath]: linksApi.reducer,
    [knowledgeApi.reducerPath]: knowledgeApi.reducer,
    [knowledgeGraphApi.reducerPath]: knowledgeGraphApi.reducer,
    [ragStatusApi.reducerPath]: ragStatusApi.reducer,
    [bugReportApi.reducerPath]: bugReportApi.reducer,
    [providersApi.reducerPath]: providersApi.reducer,
    [modelsApi.reducerPath]: modelsApi.reducer,
    [trajectoriesApi.reducerPath]: trajectoriesApi.reducer,
    [trajectoryApi.reducerPath]: trajectoryApi.reducer,
    [tasksApi.reducerPath]: tasksApi.reducer,
    [schedulerApi.reducerPath]: schedulerApi.reducer,
    [taskMemoriesApi.reducerPath]: taskMemoriesApi.reducer,
    [taskDocumentsApi.reducerPath]: taskDocumentsApi.reducer,
    [browserApi.reducerPath]: browserApi.reducer,
    [browserShellApi.reducerPath]: browserShellApi.reducer,
    [worktreesApi.reducerPath]: worktreesApi.reducer,
    [gitReadApi.reducerPath]: gitReadApi.reducer,
    [reviewApi.reducerPath]: reviewApi.reducer,
    [daemonApi.reducerPath]: daemonApi.reducer,
    [mcpServerInfoApi.reducerPath]: mcpServerInfoApi.reducer,
    [mcpInteractionsApi.reducerPath]: mcpInteractionsApi.reducer,
    [chatModesApi.reducerPath]: chatModesApi.reducer,
    [customizationApi.reducerPath]: customizationApi.reducer,
    [projectInformationApi.reducerPath]: projectInformationApi.reducer,
    [extensionsApi.reducerPath]: extensionsApi.reducer,
    [pluginsApi.reducerPath]: pluginsApi.reducer,
    [mcpMarketplaceApi.reducerPath]: mcpMarketplaceApi.reducer,
    [extensionsMarketplaceApi.reducerPath]: extensionsMarketplaceApi.reducer,
    [memoryEnrichmentApi.reducerPath]: memoryEnrichmentApi.reducer,
    [buddyApi.reducerPath]: buddyApi.reducer,
    [filesApi.reducerPath]: filesApi.reducer,
    [privacyApi.reducerPath]: privacyApi.reducer,
    [shellPolicyApi.reducerPath]: shellPolicyApi.reducer,
    [indexingSettingsApi.reducerPath]: indexingSettingsApi.reducer,
    [webSearchSettingsApi.reducerPath]: webSearchSettingsApi.reducer,
    [performanceApi.reducerPath]: performanceApi.reducer,
    [skillsSettingsApi.reducerPath]: skillsSettingsApi.reducer,
    [backgroundAgentsApi.reducerPath]: backgroundAgentsApi.reducer,
  },
  appsSlice,
  eventBusSlice,
  historySlice,
  buddySlice,
  errorSlice,
  informationSlice,
  pagesSlice,
  integrationsApi,
  integrationsSlice,
  patchesAndDiffsTrackerSlice,
  tasksSlice,
  knowledgeSlice,
  connectionSlice,
  browserSlice,
  browserViewsSlice,
  browserShellSlice,
  designSlice,
  notificationsSlice,
  schedulerSlice,
  terminalSlice,
  dashboardSlice,
  filesPanelSlice,
  gitPanelSlice,
  agentsPanelSlice,
);

const rootPersistConfig = {
  key: "root",
  storage: storage(),
  whitelist: [],
  stateReconciler: mergeInitialState,
};

const APPLY_CHAT_EVENT_ACTION = "chatThread/applyChatEvent";

type AppState = ReturnType<typeof rootReducer>;

const workspaceInvariantReducer = (
  state: AppState,
  previous?: Partial<AppState>,
): AppState => {
  if (
    previous?.chat &&
    state.workspace === previous.workspace &&
    state.chat.open_thread_ids === previous.chat.open_thread_ids &&
    state.config === previous.config &&
    state.tasksUI === previous.tasksUI &&
    state.pages === previous.pages &&
    (!state.tasksUI.openTasks.length ||
      state.chat.threads === previous.chat.threads)
  )
    return state;
  const capabilities = selectCapabilities(state as RootState);
  const context = selectWorkspaceContextChatIds(state);
  const reconcile = (layout: PersistedWorkspaceState) =>
    reconcileWorkspaceState(
      layout,
      state.chat.open_thread_ids,
      capabilities,
      context,
    );
  let nextWorkspace = reconcile(state.workspace);
  const catalog = nextWorkspace.catalog;
  if (
    catalog &&
    (!previous?.chat ||
      state.chat.open_thread_ids !== previous.chat.open_thread_ids ||
      state.config !== previous.config ||
      state.workspace.catalog !== previous.workspace?.catalog ||
      state.tasksUI !== previous.tasksUI)
  ) {
    const inactive = catalog.inactive.map((item) => {
      const layout = reconcile(item.layout);
      return layout === item.layout ? item : { ...item, layout };
    });
    if (inactive.some((item, index) => item !== catalog.inactive[index])) {
      nextWorkspace = { ...nextWorkspace, catalog: { ...catalog, inactive } };
    }
  }

  if (nextWorkspace === state.workspace) {
    return state;
  }

  return {
    ...state,
    workspace: nextWorkspace,
  };
};

const persistedReducer = persistReducer<ReturnType<typeof rootReducer>>(
  rootPersistConfig,
  (state, action) =>
    workspaceInvariantReducer(
      rootReducer(state, action),
      action.type.startsWith("@@redux/INIT") ? undefined : state,
    ),
);

export type RootState = ReturnType<typeof persistedReducer>;

export function setUpStore(preloadedState?: Partial<RootState>) {
  const initialState = {
    ...preloadedState,
    ...window.__INITIAL_STATE__,
  } as RootState;

  const store = configureStore({
    reducer: persistedReducer,
    preloadedState: initialState,
    devTools: {
      maxAge: 50,
    },
    middleware: (getDefaultMiddleware) => {
      const production = import.meta.env.MODE === "production";
      const middleware = production
        ? getDefaultMiddleware({
            thunk: true,
            serializableCheck: false,
            immutableCheck: false,
          })
        : getDefaultMiddleware({
            serializableCheck: {
              ignoredActions: [
                FLUSH,
                REHYDRATE,
                PAUSE,
                PERSIST,
                PURGE,
                REGISTER,
                APPLY_CHAT_EVENT_ACTION,
              ],
              ignoredPaths: ["chat.threads"],
            },
            immutableCheck: {
              ignoredPaths: ["chat.threads"],
            },
          });

      return middleware
        .prepend(
          appsApi.middleware,
          pingApi.middleware,
          organizationApi.middleware,
          codeIntelApi.middleware,
          capsApi.middleware,
          promptsApi.middleware,
          toolsApi.middleware,
          commandsApi.middleware,
          pathApi.middleware,
          linksApi.middleware,
          integrationsApi.middleware,
          knowledgeApi.middleware,
          knowledgeGraphApi.middleware,
          ragStatusApi.middleware,
          bugReportApi.middleware,
          providersApi.middleware,
          modelsApi.middleware,
          trajectoriesApi.middleware,
          trajectoryApi.middleware,
          tasksApi.middleware,
          schedulerApi.middleware,
          taskMemoriesApi.middleware,
          taskDocumentsApi.middleware,
          browserApi.middleware,
          browserShellApi.middleware,
          worktreesApi.middleware,
          reviewApi.middleware,
          gitReadApi.middleware,
          daemonApi.middleware,
          chatModesApi.middleware,
          customizationApi.middleware,
          projectInformationApi.middleware,
          extensionsApi.middleware,
          pluginsApi.middleware,
          mcpServerInfoApi.middleware,
          mcpInteractionsApi.middleware,
          mcpMarketplaceApi.middleware,
          extensionsMarketplaceApi.middleware,
          memoryEnrichmentApi.middleware,
          buddyApi.middleware,
          filesApi.middleware,
          privacyApi.middleware,
          shellPolicyApi.middleware,
          indexingSettingsApi.middleware,
          webSearchSettingsApi.middleware,
          performanceApi.middleware,
          skillsSettingsApi.middleware,
          backgroundAgentsApi.middleware,
        )
        .prepend(historyMiddleware.middleware)
        .prepend(
          appWorkspacePersistenceMiddleware,
          browserWorkspaceMiddleware,
          surfaceSessionMiddleware,
          listenerMiddleware.middleware,
          reviewAdmissionMiddleware,
          eventBusMiddleware,
          browserShellScopeMiddleware,
        );
    },
  });

  registerPendingSubmissionStore(store);
  return store;
}

pruneStaleDraftMessages();

export const store = setUpStore();
configureBuddyFrontendErrorReporter(() => store.getState());
export type Store = typeof store;

export const persistor = persistStore(store);
// TODO: sync storage across windows (was buggy when deleting).
// window.onstorage = (event) => {
//   if (!event.key || !event.key.endsWith(persistConfig.key)) {
//     return;
//   }

//   if (event.oldValue === event.newValue) {
//     return;
//   }
//   if (event.newValue === null) {
//     return;
//   }

// Infer the `RootState` and `AppDispatch` types from the store itself
// export type RootState = ReturnType<typeof store.getState>;
// Inferred type: {posts: PostsState, comments: CommentsState, users: UsersState}
export type AppDispatch = typeof store.dispatch;

// Infer the type of `store`
export type AppStore = typeof store;

declare global {
  interface Window {
    __INITIAL_STATE__?: RootState;
  }
}
