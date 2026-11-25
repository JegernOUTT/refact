import { Webhook } from "lucide-react";
import {
  Badge,
  EmptyState,
  ErrorState,
  LoadingState,
} from "../../../components/ui";
import {
  isDenial,
  useHookSurface,
  type HookActivity,
  type HookRegistration,
  type HookSurface,
} from "../../../services/refact/hookSurface";
import { humanizeIdentifier } from "../../../utils/displayNames";
import styles from "./HooksPanel.module.css";

function verdictLabel(activity: HookActivity): string {
  if (activity.verdict === "recursion_blocked") return "Recursion cap reached";
  if (activity.verdict === "rewrite_refused") return "Rewrite refused";
  if (activity.verdict === "rewrite_accepted") return "Rewrite revalidated";
  return humanizeIdentifier(activity.verdict);
}

function RegistrationItem({ entry }: { entry: HookRegistration }) {
  return (
    <li className={styles.item}>
      <div className={styles.heading}>
        <strong className={styles.command}>{entry.event}</strong>
        <Badge tone={entry.runs ? "muted" : "warning"}>
          {entry.runs ? "Runs" : "Never executed"}
        </Badge>
      </div>
      <span className={styles.muted}>
        {humanizeIdentifier(entry.kind)} · {humanizeIdentifier(entry.trust)}
      </span>
      {entry.blocked_reason !== null && (
        <p className={styles.warning} role="status">
          {entry.blocked_reason}
        </p>
      )}
    </li>
  );
}

function ActivityItem({ activity }: { activity: HookActivity }) {
  const decided = activity.runs.find((run) => run.decided);
  return (
    <li className={styles.item}>
      <div className={styles.heading}>
        <strong className="rf-wrap-anywhere">{activity.event}</strong>
        <Badge tone={isDenial(activity) ? "warning" : "muted"}>
          {verdictLabel(activity)}
        </Badge>
      </div>
      {decided ? (
        <p className={styles.warning} aria-label="Deciding hook">
          {humanizeIdentifier(decided.trust)} hook decided this:{" "}
          {humanizeIdentifier(decided.outcome)}. Deny outranks every other
          answer.
        </p>
      ) : (
        activity.verdict === "allow" && (
          <p className={styles.muted}>No hook objected.</p>
        )
      )}
      {activity.runs.length > 0 && (
        <ul
          className={styles.runs}
          aria-label={`Hooks that ran for ${activity.event}`}
        >
          {activity.runs.map((run, index) => (
            <li
              className={styles.command}
              key={`${run.trust}:${run.outcome}:${index}`}
            >
              {humanizeIdentifier(run.trust)} hook returned{" "}
              {humanizeIdentifier(run.outcome)}
              {run.decided ? " (decided)" : ""}
            </li>
          ))}
          {activity.run_count > activity.runs.length && (
            <li>{activity.run_count - activity.runs.length} more hooks ran.</li>
          )}
        </ul>
      )}
    </li>
  );
}

function SurfaceSummary({ surface }: { surface: HookSurface }) {
  return (
    <>
      <p role="status" className={styles.muted}>
        {surface.registered} registered · {surface.runnable} run ·{" "}
        {surface.blocked} never executed
      </p>
      {!surface.enabled && (
        <p role="status" className={styles.warning}>
          Hooks are disabled, so nothing registered here is executed.
        </p>
      )}
      {surface.denials > 0 && (
        <p role="status" aria-label="Recent denials" className={styles.warning}>
          {surface.denials} recent{" "}
          {surface.denials === 1 ? "event was" : "events were"} denied or
          refused.
        </p>
      )}
    </>
  );
}

export function HooksPanel() {
  const { surface, isLoading, error } = useHookSurface();
  return (
    <section className={styles.panel} aria-label="Hooks">
      <header className={styles.heading}>
        <h2>Hooks</h2>
      </header>
      <p className={styles.muted}>
        Hook registrations, trust, and recent outcomes for this project.
        Commands and output are not shown.
      </p>
      {isLoading ? (
        <LoadingState label="Loading hooks" />
      ) : !surface ? (
        <ErrorState
          title="Hooks unavailable"
          description={
            error?.status === "CUSTOM_ERROR"
              ? "The engine sent an unreadable snapshot. Check that GUI and engine versions match."
              : error?.status === 401 ||
                  (error && "code" in error && error.code === "unauthorized")
                ? "Authentication is required for this project. Check your connection credentials."
                : "No hook snapshot is available for this project. Check the engine connection."
          }
        />
      ) : (
        <>
          <SurfaceSummary surface={surface} />
          <div className={styles.body}>
            {surface.registrations.length === 0 ? (
              <EmptyState
                icon={Webhook}
                title="No hooks registered"
                description="No hook is registered for this project or globally."
                variant="compact"
              />
            ) : (
              <ul className={styles.list} aria-label="Registered hooks">
                {surface.registrations.map((entry, index) => (
                  <RegistrationItem
                    key={`${entry.event}:${entry.trust}:${index}`}
                    entry={entry}
                  />
                ))}
              </ul>
            )}
            <section aria-label="Recent hook activity">
              <div className={styles.heading}>
                <strong>Recent activity</strong>
                <Badge tone={surface.denials > 0 ? "warning" : "muted"}>
                  {surface.recent.length} recorded
                </Badge>
              </div>
              {surface.recent.length === 0 ? (
                <p className={styles.muted}>
                  No recent hooks recorded for this project.
                </p>
              ) : (
                <ul className={styles.list}>
                  {surface.recent.map((activity, index) => (
                    <ActivityItem
                      key={`${activity.at_ms}:${activity.event}:${index}`}
                      activity={activity}
                    />
                  ))}
                </ul>
              )}
            </section>
          </div>
        </>
      )}
    </section>
  );
}
