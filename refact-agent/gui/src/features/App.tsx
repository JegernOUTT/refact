import { useSubmissionReceiptSubscriptions } from "./Chat/PendingSubmission/usePendingSubmissions";
import React, {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import { Flex } from "@radix-ui/themes";
import { ArrowLeft } from "lucide-react";
import { ScrollArea } from "../components/ScrollArea";
import {
  selectThreadIds,
  selectChatId,
  selectIsStreaming,
  switchToThread,
} from "./Chat";
import { WorkspaceView } from "./Workspace/WorkspaceView";
import { WorkspaceShell } from "./Workspace/WorkspaceShell";
import { useSharedWorkspaces } from "./Workspace/useSharedWorkspaces";
import { WorkspaceSyncNotice } from "./Workspace/WorkspaceSyncNotice";

import {
  useAppSelector,
  useAppDispatch,
  useConfig,
  useEffectOnce,
  useEventsBusForIDE,
  useSidebarSubscription,
  useAllChatsSubscription,
  useProviderBootstrapState,
  useResizeObserverOnRef,
} from "../hooks";
import { useBrowserOnlineStatus } from "../hooks/useBrowserOnlineStatus";
import { useProjectBrowserAutoOpen } from "./Workspace/useProjectBrowserAutoOpen";
import { useChatDeepLink } from "../hooks/useChatDeepLink";
import { useContentRouting } from "../hooks/useContentRouting";
import { useInternalNavigation } from "../hooks/useInternalNavigation";
import { useBuddyWorkDeepLink } from "../hooks/useBuddyWorkDeepLink";
import { store } from "../app/store";
import { Provider } from "react-redux";
import { Theme } from "../components/Theme";
import { useEventBusForWeb } from "../hooks/useEventBusForWeb";
import {
  type Page,
  change,
  push,
  popBackTo,
  pop,
  selectPages,
} from "../features/Pages/pagesSlice";
import { useEventBusForApp } from "../hooks/useEventBusForApp";
import { AbortControllerProvider } from "../contexts/AbortControllers";
import { Toolbar } from "../components/Toolbar";
import { Tab } from "../components/Toolbar/Toolbar";
import { PageWrapper } from "../components/PageWrapper";

import { LoginPage } from "./Login";
import { useAccountNavigation } from "./Users/AccountNavigation";
import { UsersWorkspace } from "./Users/UsersWorkspace";
import { selectOpenTasksFromRoot, TaskList } from "./Tasks";
import { KnowledgeWorkspace } from "./Knowledge";
import { CodeIntelWorkspace } from "./CodeIntel";

import { StatsDashboard } from "./StatsDashboard";
import { PerformancePage } from "./Performance";
import { RefactDaemonPage } from "./RefactDaemon";
import { BugReportPage, installWebuiConsoleCapture } from "./BugReport";
import { Dashboard } from "./Dashboard";
import { SettingsHub, isSettingsPage } from "./Settings";
import { WorkspaceSurfaceRoutes } from "./Workspace/WorkspaceSurfaceRoutes";
import { BuddyCompanion } from "./Buddy/Companion/BuddyCompanion";
import { BuddyErrorBoundary } from "./Buddy/BuddyErrorBoundary";

import { ChatLoading } from "../components/ChatContent/ChatLoading";
import { Button, ErrorState, LoadingState } from "../components/ui";
import { SplashScreen } from "./Splash";
import { StartupScreen } from "./Splash/StartupScreen";
import { startupCopy } from "./Splash/startupCopy";
import { selectBackendLastOkAt, selectBackendStatus } from "./Connection";
import {
  beginBuddyCrashSession,
  buildBuddyCrashRecoveryError,
  closeBuddyCrashSession,
  reportBuddyFrontendError,
  touchBuddyCrashSession,
} from "./Buddy/reportBuddyFrontendError";

import styles from "./App.module.css";
import { usePatchesAndDiffsEventsForIDE } from "../hooks/usePatchesAndDiffEventsForIDE";
import {
  getProjectStorageNamespace,
  isProjectStorageNamespaceTrusted,
  loadPersistedActiveTab,
  savePersistedActiveTab,
} from "../utils/chatUiPersistence";
import { selectWorkspaceFocusedChatId } from "./Workspace";
import { InternalLinkProvider } from "../contexts/InternalLinkContext";
import { ProcessCompletedToasts } from "./Notifications";
import { CapsProvidersErrorBanner } from "./Errors/CapsProvidersErrorBanner";
import { getIsAuthError } from "./Errors/errorsSlice";
import { MCPInteractionCenter } from "../components/MCPInteractionCenter";
import { hasUsableEngineEndpoint } from "../services/refact/apiUrl";
import { isPointerDragHost } from "./ChatPanes/pointerDrag";
import { useHostIdleLowPower } from "../hooks/useHostIdleLowPower";
import { PointerDragGhost } from "./ChatPanes/PointerDragGhost";
import { selectSurface } from "./Config/configSlice";
import { DaemonDashboardShell } from "./DaemonDashboard";
import { BuildMismatchBanner } from "../components/BuildMismatchBanner";

const STARTUP_SPLASH_DEADLINE_MS = 12_000;
const APP_ACCESS_LOSS_GRACE_MS = 3_000;

export interface AppProps {
  style?: React.CSSProperties;
}

const MaybeWorkspaceShell: React.FC<{
  enabled: boolean;
  toolbar?: React.ReactNode;
  children: React.ReactNode;
}> = ({ enabled, toolbar, children }) =>
  enabled ? (
    <WorkspaceShell toolbar={toolbar}>{children}</WorkspaceShell>
  ) : (
    <>
      {toolbar}
      {children}
    </>
  );

const WorkspaceApp: React.FC<AppProps> = ({ style }: AppProps) => {
  const dispatch = useAppDispatch();
  const rootRef = useRef<HTMLDivElement>(null);
  const sawZeroHeightRef = useRef(false);
  const crashSessionStartedRef = useRef(false);
  const restoredActiveTabRef = useRef(false);
  const [activeTabRestored, setActiveTabRestored] = useState(false);
  const persistedActiveTabRef = useRef<ReturnType<
    typeof loadPersistedActiveTab
  > | null>(null);
  const lastProjectStorageRestoreIdentityRef = useRef<string | null>(null);
  const lastTrustedProjectStorageNamespaceRef = useRef<string | null>(null);

  const pages = useAppSelector(selectPages);
  const isStreaming = useAppSelector(selectIsStreaming);
  const threadIds = useAppSelector(selectThreadIds);
  const openTasks = useAppSelector(selectOpenTasksFromRoot);
  const focusedWorkspaceChatId = useAppSelector(selectWorkspaceFocusedChatId);

  const isPageInHistory = useCallback(
    (pageName: string) => {
      return pages.some((page) => page.name === pageName);
    },
    [pages],
  );

  const { chatPageChange, setIsChatStreaming, setIsChatReady } =
    useEventsBusForIDE();
  const chatId = useAppSelector(selectChatId);
  const backendStatus = useAppSelector(selectBackendStatus);
  const backendLastOkAt = useAppSelector(selectBackendLastOkAt);
  const isGlobalAuthError = useAppSelector(getIsAuthError);
  const config = useConfig();
  const { manageProjectSettings, isMember } = useAccountNavigation(config.host);
  const providerBootstrap = useProviderBootstrapState(manageProjectSettings);
  const busError = isMember
    ? providerBootstrap.capsQuery.connection.error
    : undefined;
  const isAuthError =
    busError?.code === "unauthorized" ||
    busError?.code === "revoked" ||
    providerBootstrap.capsQuery.isAuthError ||
    providerBootstrap.providersQuery.isAuthError ||
    isGlobalAuthError;
  useEventBusForWeb();
  useEventBusForApp();
  usePatchesAndDiffsEventsForIDE();
  useSidebarSubscription();
  useAllChatsSubscription();
  useSubmissionReceiptSubscriptions();
  useProjectBrowserAutoOpen();
  useBrowserOnlineStatus();

  const projectStorageNamespaceTrusted = isProjectStorageNamespaceTrusted();
  const projectStorageNamespace = getProjectStorageNamespace();
  const trustedProjectStorageNamespace = projectStorageNamespaceTrusted
    ? projectStorageNamespace
    : null;
  const projectStorageRestoreIdentity = projectStorageNamespaceTrusted
    ? `trusted:${projectStorageNamespace ?? ""}`
    : "untrusted";

  useEffectOnce(() => {
    if (crashSessionStartedRef.current) return;
    crashSessionStartedRef.current = true;

    const previous = beginBuddyCrashSession({
      host: config.host,
      page: pages[pages.length - 1]?.name,
      chatId,
      isStreaming,
    });

    if (previous) {
      void reportBuddyFrontendError({
        source: "possible_renderer_crash",
        error: buildBuddyCrashRecoveryError(previous),
        sourceFile: "frontend/possible_renderer_crash",
        toolName: "renderer_crash_recovery",
        chatId: previous.chatId,
      });
    }

    const onPageHide = () => {
      closeBuddyCrashSession("pagehide");
    };

    window.addEventListener("pagehide", onPageHide);
    window.addEventListener("beforeunload", onPageHide);
    return () => {
      window.removeEventListener("pagehide", onPageHide);
      window.removeEventListener("beforeunload", onPageHide);
      closeBuddyCrashSession("unmount");
    };
  });

  useEffect(() => {
    touchBuddyCrashSession({
      host: config.host,
      page: pages[pages.length - 1]?.name,
      chatId,
      isStreaming,
    });
  }, [config.host, pages, chatId, isStreaming]);

  const checkIdeRootLayout = useCallback(() => {
    if (config.host !== "jetbrains" && config.host !== "ide") return;

    const elem = rootRef.current;
    if (!elem) return;

    const rect = elem.getBoundingClientRect();
    const height = Math.max(elem.clientHeight, rect.height);

    if (height <= 0) {
      sawZeroHeightRef.current = true;
      return;
    }

    if (!sawZeroHeightRef.current) return;

    sawZeroHeightRef.current = false;
    requestAnimationFrame(() => {
      window.dispatchEvent(new Event("resize"));
    });
  }, [config.host]);

  useResizeObserverOnRef(rootRef, checkIdeRootLayout);

  useEffect(() => {
    if (config.host !== "jetbrains" && config.host !== "ide") return;

    const onResize = () => {
      checkIdeRootLayout();
    };

    window.addEventListener("resize", onResize);
    const rafId = requestAnimationFrame(() => {
      checkIdeRootLayout();
    });

    return () => {
      window.removeEventListener("resize", onResize);
      cancelAnimationFrame(rafId);
    };
  }, [checkIdeRootLayout, config.host]);

  useEffect(() => {
    return installWebuiConsoleCapture();
  }, []);

  useEffect(() => {
    const onError = (event: ErrorEvent) => {
      void reportBuddyFrontendError({
        source: "window_error",
        error: event.error ?? event.message,
        sourceFile: event.filename || "frontend/window_error",
        chatId,
      });
    };

    const onRejection = (event: PromiseRejectionEvent) => {
      void reportBuddyFrontendError({
        source: "unhandledrejection",
        error: event.reason,
        sourceFile: "frontend/unhandledrejection",
        chatId,
      });
    };

    window.addEventListener("error", onError);
    window.addEventListener("unhandledrejection", onRejection);
    return () => {
      window.removeEventListener("error", onError);
      window.removeEventListener("unhandledrejection", onRejection);
    };
  }, [chatId]);

  const routePage = pages[pages.length - 1];
  const desiredPage = useMemo(
    () =>
      routePage.name === "task workspace" || routePage.name === "buddy"
        ? { name: "chat" as const }
        : routePage,
    [routePage],
  );
  const [renderedPage, setRenderedPage] = useState(desiredPage);

  useEffect(() => {
    if (desiredPage === renderedPage) return;
    if (desiredPage.name === renderedPage.name) {
      setRenderedPage(desiredPage);
      return;
    }
    const rafId = requestAnimationFrame(() => {
      setRenderedPage(desiredPage);
    });
    return () => cancelAnimationFrame(rafId);
  }, [desiredPage, renderedPage]);

  const pageSwitching =
    desiredPage !== renderedPage &&
    !(desiredPage.name === "chat" && renderedPage.name === "chat");

  const isLoggedIn =
    isPageInHistory("history") ||
    isPageInHistory("chat") ||
    isPageInHistory("tasks list") ||
    isPageInHistory("task workspace") ||
    isPageInHistory("task agent");

  const canAccessApp =
    providerBootstrap.canAccessApp && (!isMember || !isAuthError);
  const shared = useSharedWorkspaces(canAccessApp && isLoggedIn);
  const canNavigate = canAccessApp && isLoggedIn && !shared.pending;
  useBuddyWorkDeepLink(canNavigate);
  const deepLink = useChatDeepLink(canNavigate, !window.location.hash);
  const contentRouting = useContentRouting(
    canNavigate && !deepLink.pending,
    activeTabRestored,
    shared.open,
  );
  const navigation = useInternalNavigation();
  const hadAppAccessRef = useRef(canAccessApp);
  const [startupResolved, setStartupResolved] = useState(false);
  const [startupDeadlineReached, setStartupDeadlineReached] = useState(false);
  const hasEndpoint = hasUsableEngineEndpoint(config);
  const isBackendInstalling = providerBootstrap.status === "backend_installing";

  useEffect(() => {
    setStartupDeadlineReached(false);
    const timeoutId = setTimeout(() => {
      setStartupDeadlineReached(true);
    }, STARTUP_SPLASH_DEADLINE_MS);
    return () => clearTimeout(timeoutId);
  }, [
    config.dev,
    config.engineServed,
    config.host,
    config.lspPort,
    config.lspUrl,
  ]);

  useEffect(() => {
    if (
      backendStatus !== "online" ||
      providerBootstrap.status === "backend_connecting" ||
      providerBootstrap.status === "backend_installing"
    ) {
      setStartupResolved(false);
      return;
    }

    if (providerBootstrap.status !== "provider_loading") {
      setStartupResolved(true);
    }
  }, [backendStatus, providerBootstrap.status]);

  const showStartupSplash =
    desiredPage.name !== "refact daemon" &&
    !startupDeadlineReached &&
    (hasEndpoint || isBackendInstalling) &&
    !startupResolved &&
    backendLastOkAt === null &&
    providerBootstrap.status !== "ready" &&
    providerBootstrap.status !== "setup_required" &&
    providerBootstrap.status !== "workspace_required" &&
    providerBootstrap.status !== "workspace_busy" &&
    providerBootstrap.status !== "engine_start_failed" &&
    providerBootstrap.status !== "provider_error";
  useEffect(() => {
    if (canAccessApp) {
      hadAppAccessRef.current = true;
      if (!isLoggedIn) {
        dispatch(push({ name: "history" }));
      } else if (isMember && desiredPage.name === "login page") {
        dispatch(popBackTo({ name: "history" }));
      }
      return;
    }

    const shouldShowLoginPage =
      providerBootstrap.status !== "backend_connecting" &&
      providerBootstrap.status !== "backend_installing" &&
      providerBootstrap.status !== "provider_loading";
    if (
      !shouldShowLoginPage ||
      desiredPage.name === "login page" ||
      desiredPage.name === "refact daemon"
    )
      return;

    if (!hadAppAccessRef.current) {
      dispatch(popBackTo({ name: "login page" }));
      return;
    }

    const bannerOwnsRecovery =
      providerBootstrap.status === "provider_error" && !isAuthError;
    if (bannerOwnsRecovery) return;

    const timeoutId = setTimeout(() => {
      dispatch(popBackTo({ name: "login page" }));
    }, APP_ACCESS_LOSS_GRACE_MS);

    return () => clearTimeout(timeoutId);
  }, [
    canAccessApp,
    providerBootstrap.status,
    desiredPage.name,
    isAuthError,
    isMember,
    isLoggedIn,
    dispatch,
  ]);

  useEffect(() => {
    if (pages.length > 1) {
      const currentPage = pages.slice(-1)[0];
      chatPageChange(currentPage.name);
    }
  }, [pages, chatPageChange]);

  useEffect(() => {
    setIsChatStreaming(isStreaming);
  }, [isStreaming, setIsChatStreaming]);

  useEffectOnce(() => {
    setIsChatReady(true);
  });

  const pageWrapperStyle = useMemo<React.CSSProperties | undefined>(() => {
    if (renderedPage.name === "history") {
      return {
        paddingTop: 0,
        paddingRight: 0,
        paddingBottom: 0,
        paddingLeft: 0,
      };
    }

    return undefined;
  }, [renderedPage.name]);

  const activeTab: Tab | undefined = useMemo(() => {
    if (desiredPage.name === "chat") {
      return {
        type: "chat",
        id: focusedWorkspaceChatId ?? chatId,
      };
    }
    if (desiredPage.name === "history") {
      return {
        type: "dashboard",
      };
    }
    if (
      desiredPage.name === "knowledge graph" ||
      desiredPage.name === "users" ||
      desiredPage.name === "code intel" ||
      desiredPage.name === "performance" ||
      desiredPage.name === "refact daemon" ||
      desiredPage.name === "bug report"
    ) {
      return {
        type: "dashboard",
      };
    }
  }, [desiredPage, chatId, focusedWorkspaceChatId]);

  useEffect(() => {
    const previousIdentity = lastProjectStorageRestoreIdentityRef.current;
    if (previousIdentity === null) {
      lastProjectStorageRestoreIdentityRef.current =
        projectStorageRestoreIdentity;
      if (trustedProjectStorageNamespace !== null) {
        lastTrustedProjectStorageNamespaceRef.current =
          trustedProjectStorageNamespace;
      }
      return;
    }

    if (projectStorageRestoreIdentity !== previousIdentity) {
      const previousTrustedNamespace =
        lastTrustedProjectStorageNamespaceRef.current;
      if (
        trustedProjectStorageNamespace !== null &&
        previousTrustedNamespace !== null &&
        trustedProjectStorageNamespace !== previousTrustedNamespace
      ) {
        restoredActiveTabRef.current = false;
        setActiveTabRestored(false);
        persistedActiveTabRef.current = null;
      }
    }

    if (trustedProjectStorageNamespace !== null) {
      lastTrustedProjectStorageNamespaceRef.current =
        trustedProjectStorageNamespace;
    }
    lastProjectStorageRestoreIdentityRef.current =
      projectStorageRestoreIdentity;
  }, [projectStorageRestoreIdentity, trustedProjectStorageNamespace]);

  useEffect(() => {
    if (!restoredActiveTabRef.current) return;
    if (!activeTab) return;
    if (activeTab.type === "chat" && !activeTab.id) return;

    savePersistedActiveTab(activeTab);
  }, [activeTab]);

  useEffect(() => {
    if (restoredActiveTabRef.current) return;
    if (!canNavigate) return;
    if (contentRouting.hasInitialTarget || deepLink.targetId) {
      restoredActiveTabRef.current = true;
      setActiveTabRestored(true);
      return;
    }
    if (!isProjectStorageNamespaceTrusted()) return;

    const persistedActiveTab =
      persistedActiveTabRef.current ?? loadPersistedActiveTab();
    persistedActiveTabRef.current = persistedActiveTab;
    if (!persistedActiveTab) {
      restoredActiveTabRef.current = true;
      setActiveTabRestored(true);
      return;
    }

    if (persistedActiveTab.type === "dashboard") {
      restoredActiveTabRef.current = true;
      setActiveTabRestored(true);
      dispatch(popBackTo({ name: "history" }));
      return;
    }

    if (persistedActiveTab.type === "buddy") {
      restoredActiveTabRef.current = true;
      setActiveTabRestored(true);
      dispatch(popBackTo({ name: "history" }));
      dispatch(push({ name: "buddy" }));
      return;
    }

    if (persistedActiveTab.type === "chat") {
      const restoredChatId =
        focusedWorkspaceChatId && threadIds.includes(focusedWorkspaceChatId)
          ? focusedWorkspaceChatId
          : persistedActiveTab.id;
      restoredActiveTabRef.current = true;
      setActiveTabRestored(true);
      if (threadIds.includes(restoredChatId)) {
        dispatch(switchToThread({ id: restoredChatId, openTab: false }));
        dispatch(popBackTo({ name: "history" }));
        dispatch(push({ name: "chat" }));
      } else {
        dispatch(popBackTo({ name: "history" }));
      }
      return;
    }

    restoredActiveTabRef.current = true;
    setActiveTabRestored(true);
    dispatch(popBackTo({ name: "history" }));
    if (openTasks.some((task) => task.id === persistedActiveTab.taskId)) {
      dispatch(
        push({ name: "task workspace", taskId: persistedActiveTab.taskId }),
      );
    }
  }, [
    threadIds,
    canNavigate,
    contentRouting.hasInitialTarget,
    deepLink.targetId,
    dispatch,
    focusedWorkspaceChatId,
    openTasks,
  ]);

  const pageHidden = pageSwitching || deepLink.resolving;

  const showWorkspaceShell =
    canAccessApp && isLoggedIn && renderedPage.name !== "login page";
  const restrictedStartup =
    !manageProjectSettings &&
    !canAccessApp &&
    (isAuthError ? (
      <ErrorState title="Workspace access denied" />
    ) : (
      <StartupScreen
        {...startupCopy(
          providerBootstrap.status,
          providerBootstrap.connectionIssue,
        )}
        showDiagnostics={false}
        actions={
          providerBootstrap.status === "provider_error" && (
            <Button
              onClick={providerBootstrap.retry}
              disabled={providerBootstrap.isRetrying}
            >
              Retry
            </Button>
          )
        }
      />
    ));

  return (
    <Flex
      ref={rootRef}
      align="stretch"
      direction="column"
      style={style}
      className={styles.rootFlex}
      data-element="app-root"
    >
      {restrictedStartup ? (
        restrictedStartup
      ) : shared.pending ? (
        shared.issue === "load" || shared.issue === "denied" ? (
          <ErrorState
            title={
              shared.issue === "denied"
                ? "Workspace access denied"
                : "Couldn’t load shared workspaces"
            }
            description={
              shared.volatile
                ? "Reloading this tab will lose unsaved edits."
                : undefined
            }
            retry={
              <Button onClick={() => shared.recover(false)}>Retry sync</Button>
            }
          />
        ) : (
          <LoadingState label="Loading workspaces…" variant="full" />
        )
      ) : showStartupSplash ? (
        <SplashScreen
          status={providerBootstrap.status}
          issue={providerBootstrap.connectionIssue}
        />
      ) : (
        <>
          <MaybeWorkspaceShell
            enabled={showWorkspaceShell}
            toolbar={
              showWorkspaceShell &&
              activeTab && <Toolbar activeTab={activeTab} />
            }
          >
            <PageWrapper
              host={config.host}
              style={pageWrapperStyle}
              flush={
                renderedPage.name === "chat" ||
                renderedPage.name === "login page"
              }
            >
              {renderedPage.name === "login page" && manageProjectSettings && (
                <LoginPage />
              )}
              {navigation.pending && (
                <LoadingState label="Opening linked target…" />
              )}
              {navigation.error && (
                <ErrorState
                  title="Could not open link"
                  description={navigation.error}
                />
              )}
              {deepLink.error && (
                <ErrorState
                  title="Could not open linked chat"
                  description={deepLink.error}
                  retry={
                    <Button size="sm" onClick={deepLink.dismissError}>
                      Dismiss
                    </Button>
                  }
                />
              )}
              {contentRouting.error && (
                <ErrorState
                  title="Could not open content link"
                  description={contentRouting.error}
                  retry={
                    <Button size="sm" onClick={contentRouting.dismissError}>
                      Dismiss
                    </Button>
                  }
                />
              )}
              {contentRouting.pending && (
                <LoadingState label="Opening link…" variant="full" />
              )}
              {!contentRouting.pending && pageSwitching && <ChatLoading />}
              {!pageHidden && renderedPage.name === "history" && <Dashboard />}
              {!pageHidden && renderedPage.name === "chat" && (
                <InternalLinkProvider onInternalLink={navigation.navigate}>
                  <WorkspaceView />
                </InternalLinkProvider>
              )}
              {!pageHidden && <WorkspacePage page={renderedPage} />}
            </PageWrapper>
          </MaybeWorkspaceShell>
          {/* Below the workspace, so the text being read does not move. */}
          {shared.issue && (
            <WorkspaceSyncNotice
              issue={shared.issue}
              recover={shared.recover}
              saveCopy={shared.canSaveCopy ? shared.saveCopy : undefined}
              volatile={shared.volatile}
            />
          )}
          {renderedPage.name !== "login page" && (
            <CapsProvidersErrorBanner
              capsError={providerBootstrap.capsQuery.error}
              capsAuthError={providerBootstrap.capsQuery.isAuthError}
              providerError={providerBootstrap.providersQuery.error}
              providerAuthError={providerBootstrap.providersQuery.isAuthError}
              onRetry={providerBootstrap.retry}
              isRetrying={providerBootstrap.isRetrying}
            />
          )}
          <ProcessCompletedToasts />
          {showWorkspaceShell && !isMember && <BuddyCompanion />}
          <MCPInteractionCenter />
          {isPointerDragHost(config.host) && <PointerDragGhost />}
        </>
      )}
    </Flex>
  );
};

export function WorkspacePage({ page }: { page: Page }) {
  const { host, tabbed } = useConfig();
  const access = useAccountNavigation(host);
  const dispatch = useAppDispatch();
  const hasPrevious = useAppSelector((state) => selectPages(state).length > 1);
  const goBack = useCallback(() => {
    dispatch(hasPrevious ? pop() : change({ name: "history" }));
  }, [dispatch, hasPrevious]);
  const back = (
    <Button variant="ghost" leftIcon={ArrowLeft} onClick={goBack}>
      Back
    </Button>
  );
  const denied = <ErrorState title="This page is unavailable" retry={back} />;

  switch (page.name) {
    case "users":
      return access.users ? (
        <ScrollArea asChild scrollbars="vertical">
          <main>
            {back}
            <UsersWorkspace {...access.users} />
          </main>
        </ScrollArea>
      ) : (
        denied
      );
    case "tasks list":
      return <TaskList backFromTasks={goBack} />;
    case "knowledge graph":
      return access.readKnowledge ? <KnowledgeWorkspace /> : denied;
    case "code intel":
      return access.readCodeIntelligence ? (
        <CodeIntelWorkspace backFromCodeIntel={goBack} host={host} />
      ) : (
        denied
      );
    case "history":
    case "chat":
    case "login page":
    case "task workspace":
    case "task agent":
    case "buddy":
      return null;
  }

  if (!access.manageProjectSettings) return denied;
  switch (page.name) {
    case "stats dashboard":
      return (
        <StatsDashboard
          backFromDashboard={goBack}
          tabbed={tabbed}
          host={host}
        />
      );
    case "performance":
      return <PerformancePage onBack={goBack} />;
    case "refact daemon":
      return <RefactDaemonPage backFromDaemon={goBack} />;
    case "bug report":
      return <BugReportPage onBack={goBack} />;
    default:
      return isSettingsPage(page) ? (
        <SettingsHub page={page} onBack={goBack} host={host} tabbed={tabbed} />
      ) : null;
  }
}

export const InnerApp: React.FC<AppProps> = (props) => {
  const surface = useAppSelector(selectSurface);
  const { host } = useConfig();
  const access = useAccountNavigation(host);
  if (surface === "dashboard") {
    return access.manageProjectSettings ? (
      <DaemonDashboardShell />
    ) : (
      <ErrorState title="This page is unavailable" />
    );
  }
  if (!access.manageProjectSettings && !access.isMember) {
    return <ErrorState title="Workspace access denied" />;
  }
  return (
    <WorkspaceSurfaceRoutes>
      <WorkspaceApp {...props} />
    </WorkspaceSurfaceRoutes>
  );
};

// TODO: move this to the `app` directory.
export const App = ({
  wrapWorkspace,
}: {
  wrapWorkspace?: (children: React.ReactNode) => React.ReactNode;
}) => {
  useHostIdleLowPower();
  const workspace = (
    <>
      <BuildMismatchBanner />
      <AbortControllerProvider>
        <BuddyErrorBoundary showThreadReportPanel>
          <InnerApp />
        </BuddyErrorBoundary>
      </AbortControllerProvider>
    </>
  );
  return (
    <BuddyErrorBoundary>
      <Provider store={store}>
        <Theme>{wrapWorkspace ? wrapWorkspace(workspace) : workspace}</Theme>
      </Provider>
    </BuddyErrorBoundary>
  );
};
