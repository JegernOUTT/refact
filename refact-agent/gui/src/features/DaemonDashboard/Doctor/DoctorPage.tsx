import { useDashboardAccess } from "../useDashboardAccess";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { RefreshCw, Stethoscope } from "lucide-react";

import {
  Button,
  EmptyState,
  FieldSelect,
  Icon,
  Skeleton,
  Surface,
} from "../../../components/ui";
import { selectConfig } from "../../Config/configSlice";
import { useAppDispatch, useAppSelector } from "../../../hooks";
import {
  resolveDaemonBaseUrl,
  useListProjectsQuery,
  useRestartProjectMutation,
  type DaemonWorker,
} from "../../../services/refact/daemon";
import { navigateDashboard } from "../dashboardSlice";
import {
  fetchServerFindings,
  runClientChecks,
  type DoctorFinding,
  type DoctorFix,
  type DoctorSeverity,
  type StaleModelFix,
} from "./clientChecks";
import { useDoctorObservations } from "./useDoctorObservations";
import { applyStaleModelFix } from "./fixActions";
import { FindingCard } from "./FindingCard";
import styles from "./Doctor.module.css";

const emptyWorkers: DaemonWorker[] = [];

const SEVERITY_SECTIONS: { severity: DoctorSeverity; title: string }[] = [
  { severity: "critical", title: "Critical" },
  { severity: "warning", title: "Warnings" },
];

const serverCheckFailedFinding: DoctorFinding = {
  id: "check_failed:daemon:doctor",
  severity: "info",
  message: "Check failed: daemon doctor report",
  detail:
    "The daemon doctor endpoint could not be reached. Run checks again once the daemon is reachable.",
  fix: null,
};

type FixStatus = "idle" | "applying" | "applied" | "error";

function FixOutcome({ status }: { status: FixStatus }) {
  if (status === "applied") {
    return <span className={styles.fixSuccess}>Applied</span>;
  }
  if (status === "error") {
    return <span className={styles.fixError}>Fix failed. Try again.</span>;
  }
  return null;
}

function StaleModelFixControl({
  daemonBase,
  fix,
}: {
  daemonBase: string;
  fix: StaleModelFix;
}) {
  const [model, setModel] = useState(fix.availableModels[0] ?? "");
  const [status, setStatus] = useState<FixStatus>("idle");
  const options = fix.availableModels.map((value) => ({
    value,
    label: value,
  }));

  async function apply() {
    setStatus("applying");
    try {
      await applyStaleModelFix(daemonBase, fix, model);
      setStatus("applied");
    } catch {
      setStatus("error");
    }
  }

  return (
    <div className={styles.fixRow}>
      <FieldSelect
        aria-label={`Replacement model for ${fix.projectSlug}`}
        onChange={setModel}
        options={options}
        value={model}
      />
      <Button
        disabled={status === "applying" || model === ""}
        onClick={() => void apply()}
        size="sm"
      >
        {status === "applying" ? "Applying…" : "Apply"}
      </Button>
      <FixOutcome status={status} />
    </div>
  );
}

function RestartWorkerFixControl({ projectId }: { projectId: string }) {
  const [restartProject, result] = useRestartProjectMutation();
  const [status, setStatus] = useState<FixStatus>("idle");

  async function restart() {
    setStatus("applying");
    try {
      await restartProject(projectId).unwrap();
      setStatus("applied");
    } catch {
      setStatus("error");
    }
  }

  return (
    <div className={styles.fixRow}>
      <Button
        disabled={result.isLoading}
        onClick={() => void restart()}
        size="sm"
      >
        {result.isLoading ? "Restarting…" : "Restart worker"}
      </Button>
      <FixOutcome status={status} />
    </div>
  );
}

function CopyCommandControl({
  command,
  hint,
  label,
}: {
  command: string;
  hint?: string;
  label?: string;
}) {
  const [status, setStatus] = useState<FixStatus>("idle");
  const copyLabel = label ?? "Copy command";

  async function copy() {
    try {
      await navigator.clipboard.writeText(command);
      setStatus("applied");
    } catch {
      setStatus("error");
    }
  }

  return (
    <div className={styles.fixColumn}>
      <div className={styles.fixRow}>
        <code className={styles.command}>{command}</code>
        <Button onClick={() => void copy()} size="sm" variant="outline">
          {status === "applied" ? "Copied" : copyLabel}
        </Button>
        {status === "error" ? (
          <span className={styles.fixError}>
            Copy failed. Copy it manually.
          </span>
        ) : null}
      </div>
      {hint ? <p className={styles.fixHint}>{hint}</p> : null}
    </div>
  );
}

function FindingFix({
  daemonBase,
  fix,
  onOpenSettings,
}: {
  daemonBase: string;
  fix: DoctorFix;
  onOpenSettings: () => void;
}) {
  const { manageHostRuntime } = useDashboardAccess();
  if (
    !manageHostRuntime &&
    (fix.kind === "open_settings" || fix.kind === "run_update")
  )
    return null;
  switch (fix.kind) {
    case "stale_default_model":
      return <StaleModelFixControl daemonBase={daemonBase} fix={fix} />;
    case "restart_worker":
      return <RestartWorkerFixControl projectId={fix.projectId} />;
    case "run_update":
      return (
        <Button onClick={onOpenSettings} size="sm">
          Open updates
        </Button>
      );
    case "open_settings":
      return (
        <Button onClick={onOpenSettings} size="sm">
          Open settings
        </Button>
      );
    case "copy_command":
      return (
        <CopyCommandControl
          command={fix.command}
          hint={fix.hint}
          label={fix.label}
        />
      );
    case "open_project_providers":
      return (
        <a
          className={styles.providerLink}
          href={`/p/${encodeURIComponent(fix.projectId)}/?page=providers`}
        >
          Open provider settings
        </a>
      );
  }
}

export function DoctorPage() {
  const dispatch = useAppDispatch();
  const config = useAppSelector(selectConfig);
  const daemonBase = resolveDaemonBaseUrl(config);
  const {
    data: workers,
    isLoading: workersLoading,
    error: workersError,
  } = useListProjectsQuery();
  const observations = useDoctorObservations(workers ?? emptyWorkers);
  const [liveFindings, setLiveFindings] = useState<DoctorFinding[] | null>(
    null,
  );
  const [running, setRunning] = useState(false);
  const pending = useRef<AbortController | null>(null);
  useEffect(() => () => pending.current?.abort(), []);

  async function recheck() {
    if (pending.current && !pending.current.signal.aborted) return;
    const controller = new AbortController();
    pending.current = controller;
    setRunning(true);
    try {
      const [serverFindings, clientFindings] = await Promise.all([
        fetchServerFindings(daemonBase, controller.signal).catch(() => [
          serverCheckFailedFinding,
        ]),
        runClientChecks(daemonBase, observations.projects, controller.signal),
      ]);
      if (!controller.signal.aborted)
        setLiveFindings([...serverFindings, ...clientFindings]);
    } finally {
      if (!controller.signal.aborted) setRunning(false);
      if (pending.current === controller) pending.current = null;
    }
  }

  const openSettings = useCallback(() => {
    dispatch(navigateDashboard({ page: "settings", params: {} }));
  }, [dispatch]);
  const findings = useMemo(
    () => [
      ...new Map(
        [...(liveFindings ?? []), ...observations.findings].map((finding) => [
          finding.id,
          finding,
        ]),
      ).values(),
    ],
    [liveFindings, observations.findings],
  );
  const loading = workersLoading || observations.loading;

  const sections = useMemo(
    () =>
      SEVERITY_SECTIONS.map((section) => ({
        ...section,
        findings: findings.filter(
          (finding) => finding.severity === section.severity,
        ),
      })).filter((section) => section.findings.length > 0),
    [findings],
  );

  const infoFindings = useMemo(
    () => findings.filter((finding) => finding.severity === "info"),
    [findings],
  );

  const allGreen =
    !running &&
    !loading &&
    !workersError &&
    liveFindings !== null &&
    findings.every((finding) => finding.severity === "info");

  return (
    <section className={styles.page} aria-labelledby="doctor-heading">
      <header className={styles.pageHeader}>
        <div>
          <h2 id="doctor-heading">Doctor</h2>
          <p>Daemon and project health checks with guided fixes.</p>
        </div>
        <Button
          disabled={running || loading}
          onClick={() => void recheck()}
          variant="outline"
        >
          <Icon icon={RefreshCw} size="sm" />
          {running ? "Running checks…" : "Run checks"}
        </Button>
      </header>

      {(loading || (running && liveFindings === null)) &&
      findings.length === 0 ? (
        <Surface
          aria-label="Running checks"
          className={styles.group}
          data-testid="doctor-skeleton"
          radius="card"
          role="status"
          variant="glass"
        >
          <ul className={styles.findingList}>
            {[0, 1, 2, 3].map((row) => (
              <li className={styles.finding} key={row}>
                <div className={styles.findingCopy}>
                  <div className={styles.findingHeader}>
                    <Skeleton className={styles.skeletonBadge} radius="pill" />
                    <Skeleton className={styles.skeletonTitle} radius="chip" />
                  </div>
                  <Skeleton className={styles.skeletonDetail} radius="chip" />
                </div>
              </li>
            ))}
          </ul>
        </Surface>
      ) : null}

      {workersError ? <p role="alert">Project health is unavailable.</p> : null}
      {!loading &&
      !running &&
      !workersError &&
      liveFindings === null &&
      findings.length === 0 ? (
        <EmptyState
          description="No issues reported by the live project data. Run checks for a daemon and provider diagnostic."
          icon={Stethoscope}
          title="No project issues reported"
        />
      ) : null}
      {allGreen ? (
        <EmptyState
          description="Daemon, workers, providers, and default models look healthy."
          icon={Stethoscope}
          title="All checks passed 🩺"
        />
      ) : null}

      {sections.map((section) => (
        <Surface
          as="section"
          aria-labelledby={`doctor-${section.severity}`}
          className={styles.group}
          key={section.severity}
          radius="card"
          variant="glass"
        >
          <h3 id={`doctor-${section.severity}`}>{section.title}</h3>
          <ul className={styles.findingList}>
            {section.findings.map((finding) => (
              <FindingCardWithFix
                daemonBase={daemonBase}
                finding={finding}
                key={finding.id}
                onOpenSettings={openSettings}
              />
            ))}
          </ul>
        </Surface>
      ))}

      {infoFindings.length > 0 ? (
        <Surface
          as="section"
          aria-label="Informational findings"
          className={styles.group}
          radius="card"
          variant="glass"
        >
          <details className={styles.infoDetails}>
            <summary className={styles.infoSummary}>
              Informational ({infoFindings.length})
            </summary>
            <ul className={styles.findingList}>
              {infoFindings.map((finding) => (
                <FindingCardWithFix
                  daemonBase={daemonBase}
                  finding={finding}
                  key={finding.id}
                  onOpenSettings={openSettings}
                />
              ))}
            </ul>
          </details>
        </Surface>
      ) : null}
    </section>
  );
}

function FindingCardWithFix({
  daemonBase,
  finding,
  onOpenSettings,
}: {
  daemonBase: string;
  finding: DoctorFinding;
  onOpenSettings: () => void;
}) {
  return (
    <FindingCard
      action={
        finding.fix ? (
          <FindingFix
            daemonBase={daemonBase}
            fix={finding.fix}
            onOpenSettings={onOpenSettings}
          />
        ) : undefined
      }
      finding={finding}
    />
  );
}
