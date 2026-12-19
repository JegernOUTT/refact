import { History } from "lucide-react";
import { Badge, Button, EmptyState } from "../../../components/ui";
import type { WorkRow } from "../../../services/refact/workTypes";
import { humanizeIdentifier } from "../../../utils/displayNames";
import { WaitLinkLine, type WaitGraphState } from "./WorkRelations";
import {
  activityTimeline,
  ageAtSnapshot,
  recordedIso,
  rowTitle,
  waitLinks,
  workOutcome,
} from "./workInvestigation";
import styles from "./WorkInvestigation.module.css";

function InFlightWaits({
  wait,
  rows,
  onLoad,
}: {
  wait: WaitGraphState;
  rows: WorkRow[];
  onLoad: () => void;
}) {
  if (!wait.requested)
    return (
      <span>
        <Button size="sm" variant="outline" onClick={onLoad}>
          Load current waits
        </Button>
      </span>
    );
  if (!wait.inspection)
    return (
      <p role="status" className={styles.muted}>
        {wait.error !== undefined || !wait.loading
          ? "Current waits are unavailable."
          : "Loading current waits."}
      </p>
    );
  const links = waitLinks(wait.inspection.graph, [
    ...rows,
    ...wait.inspection.page.rows,
  ]);
  return links.length === 0 ? (
    <p className={styles.muted}>
      No visible run is waiting on another run now.
    </p>
  ) : (
    <ul className={styles.list} aria-label="Current waits">
      {links.map((link, index) => (
        <WaitLinkLine key={index} link={link} />
      ))}
    </ul>
  );
}

/**
 * Recorded activity of the loaded work, newest first, measured against the
 * snapshot time so an old snapshot never reads as live.
 */
export function WorkTimeline({
  rows,
  generatedAt,
  wait,
  onLoadWait,
}: {
  rows: WorkRow[];
  generatedAt: number;
  wait: WaitGraphState;
  onLoadWait: () => void;
}) {
  const entries = activityTimeline(rows);
  return (
    <div className={styles.section}>
      <section className={styles.section} aria-label="Communication in flight">
        <h3 className={styles.sectionTitle}>In flight</h3>
        <p className={styles.muted}>
          Message contents are not part of this projection. Investigate a row to
          look up its recorded deliveries and causes.
        </p>
        <InFlightWaits wait={wait} rows={rows} onLoad={onLoadWait} />
      </section>
      <section className={styles.section} aria-label="Activity timeline">
        <h3 className={styles.sectionTitle}>Recorded activity</h3>
        {entries.length === 0 ? (
          <EmptyState
            icon={History}
            title="No recorded activity"
            description="No visible work on this page carries a recorded time."
            variant="compact"
          />
        ) : (
          <ol className={styles.timeline}>
            {entries.map((entry) => (
              <li key={entry.id} className={styles.event}>
                <span className={styles.muted} title={recordedIso(entry.at)}>
                  {ageAtSnapshot(entry.at, generatedAt)}
                </span>
                <span className={styles.nodeLine}>
                  <Badge tone={workOutcome(entry.row).tone}>
                    {humanizeIdentifier(entry.row.kind)}
                  </Badge>
                  <span className="rf-wrap-anywhere">
                    {rowTitle(entry.row)}
                  </span>
                </span>
                <span>{entry.label}</span>
              </li>
            ))}
          </ol>
        )}
      </section>
    </div>
  );
}
