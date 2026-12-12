import { useDashboardAccess } from "../useDashboardAccess";
import { useEffect, useMemo, useState } from "react";

import { useAppDispatch } from "../../../hooks";
import {
  useListProjectsQuery,
  useGetLiveChatsQuery,
  type DaemonProjectOpenResponse,
  type DaemonWorker,
} from "../../../services/refact/daemon";
import { navigateDashboard, type DashboardPage } from "../dashboardSlice";
import { AddProjectDialog } from "../Projects/AddProjectDialog";
import { isReadyWorker, workerStateName } from "../Projects/projectRagStatus";
import { ContinueWidget } from "./ContinueWidget";
import { FirstRunWizard } from "./FirstRunWizard";
import { failedProjectCrons } from "./homeFanout";
import type { CronTask } from "../../../services/refact/schedulerApi";
import { useDaemonWorkerProjections } from "../Scheduler/useDaemonWorkerProjections";
import { NeedsAttentionWidget } from "./NeedsAttentionWidget";
import { QuickActions } from "./QuickActions";
import styles from "./Home.module.css";

const emptyWorkers: DaemonWorker[] = [];

export const WIZARD_DONE_KEY = "dashboard:v1:wizard_done";

function pendingWorker(response: DaemonProjectOpenResponse): DaemonWorker {
  return {
    project_id: response.project_id,
    slug: response.slug,
    root: response.root,
    pinned: response.pinned,
    root_exists: true,
    last_active_ms: null,
    state: "starting",
    pid: null,
    http_port: null,
    lsp_port: null,
    lsp_clients: 0,
    busy_chats: 0,
    exec_running: 0,
    live_proxy_streams: 0,
    cron_next_fire_ms: null,
    idle_deadline_ms: null,
    last_status_report_ms: null,
    last_error: null,
  };
}

function readWizardDone(): boolean {
  try {
    return window.localStorage.getItem(WIZARD_DONE_KEY) === "true";
  } catch {
    return false;
  }
}

export function HomePage() {
  const { manageHostRuntime } = useDashboardAccess();
  const dispatch = useAppDispatch();
  const [wizardDone, setWizardDone] = useState(readWizardDone);
  const [setupRequested, setSetupRequested] = useState(false);
  const [addProjectOpen, setAddProjectOpen] = useState(false);
  const [optimisticWorker, setOptimisticWorker] = useState<DaemonWorker | null>(
    null,
  );
  const liveChats = useGetLiveChatsQuery();
  const fanoutLoading = liveChats.isLoading;
  const {
    data: workersData = emptyWorkers,
    isLoading,
    error: workersError,
  } = useListProjectsQuery();

  useEffect(() => {
    if (
      optimisticWorker &&
      workersData.some(
        (worker) =>
          worker.project_id === optimisticWorker.project_id ||
          worker.root === optimisticWorker.root,
      )
    ) {
      setOptimisticWorker(null);
    }
  }, [optimisticWorker, workersData]);

  const workers = useMemo(() => {
    if (
      !optimisticWorker ||
      workersData.some(
        (worker) =>
          worker.project_id === optimisticWorker.project_id ||
          worker.root === optimisticWorker.root,
      )
    ) {
      return workersData;
    }
    return [optimisticWorker, ...workersData];
  }, [optimisticWorker, workersData]);
  const readyWorkers = workers.filter(isReadyWorker);
  const cron = useDaemonWorkerProjections<CronTask[]>(
    "scheduler.cron",
    readyWorkers.map((worker) => worker.project_id),
  );
  const cronLoading = [...cron.values()].some(
    (projection) => projection.isLoading,
  );
  const failedCrons = readyWorkers.flatMap((worker) =>
    failedProjectCrons(worker, cron.get(worker.project_id)?.data ?? []),
  );
  const coverageUnknown =
    workers.some((worker) => !isReadyWorker(worker)) ||
    [...cron.values()].some(
      (projection) => !projection.isLoading && !projection.data,
    );
  const chatsHadErrors =
    Boolean(liveChats.error) ||
    !liveChats.data ||
    liveChats.data.engines.some((engine) => engine.status !== "available");
  const chats =
    liveChats.data?.engines.flatMap((engine) => {
      const project = workers.find(
        (worker) => engine.engine_id === `managed:${worker.project_id}`,
      );
      if (!project || engine.status !== "available") return [];
      return engine.chats.map((chat) => ({
        id: chat.id,
        projectId: project.project_id,
        projectSlug: project.slug,
        title: chat.title,
        updatedAt: new Date(chat.updated_at_ms).toISOString(),
      }));
    }) ?? [];

  function persistWizardDone(done: boolean) {
    setWizardDone(done);
    if (done) setSetupRequested(false);
    try {
      if (done) window.localStorage.setItem(WIZARD_DONE_KEY, "true");
      else window.localStorage.removeItem(WIZARD_DONE_KEY);
    } catch {
      return;
    }
  }

  function openSetup() {
    setSetupRequested(true);
    persistWizardDone(false);
  }

  function navigate(page: DashboardPage) {
    dispatch(navigateDashboard({ page, params: {} }));
  }

  function handleProjectOpened(response: DaemonProjectOpenResponse) {
    setOptimisticWorker(pendingWorker(response));
  }

  const crashedWorkers = workers.filter((worker) => {
    const state = workerStateName(worker);
    return state === "crashed" || state === "failed";
  });

  return (
    <section className={styles.page} aria-labelledby="home-heading">
      <header className={styles.pageHeader}>
        <div>
          <h2 id="home-heading">Home</h2>
          <p>Your projects, recent work, and the next useful move.</p>
        </div>
      </header>

      {manageHostRuntime && !isLoading && !wizardDone ? (
        <FirstRunWizard
          hasChats={chats.length > 0}
          onDone={() => persistWizardDone(true)}
          onProjectOpened={handleProjectOpened}
          userRequested={setupRequested}
          workers={workers}
        />
      ) : null}

      <div className={styles.widgets}>
        <ContinueWidget
          chats={chats}
          hadErrors={chatsHadErrors}
          loading={fanoutLoading}
        />
        <div
          className={styles.secondaryWidgets}
          data-testid="home-secondary-column"
        >
          <NeedsAttentionWidget
            coverageUnknown={coverageUnknown}
            workersUnavailable={Boolean(workersError)}
            crashedWorkers={crashedWorkers}
            failedCrons={failedCrons}
            loading={isLoading || cronLoading}
            onNavigate={navigate}
          />
          <QuickActions
            onAddProject={
              manageHostRuntime ? () => setAddProjectOpen(true) : undefined
            }
            onNavigate={navigate}
            onSetup={openSetup}
            setupAvailable={manageHostRuntime && wizardDone}
          />
        </div>
      </div>

      <AddProjectDialog
        onFailed={() => setOptimisticWorker(null)}
        onOpenChange={setAddProjectOpen}
        onOpening={() => undefined}
        onProjectOpened={handleProjectOpened}
        open={manageHostRuntime && addProjectOpen}
      />
    </section>
  );
}
