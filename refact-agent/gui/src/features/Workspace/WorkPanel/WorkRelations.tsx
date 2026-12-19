import { Badge, Button } from "../../../components/ui";
import {
  workKeyText,
  type WorkRow,
  type WorkRunKey,
  type WorkWaitInspection,
} from "../../../services/refact/workTypes";
import { humanizeIdentifier } from "../../../utils/displayNames";
import { panelErrorDescription } from "../panelError";
import {
  isWithheld,
  rowKey,
  rowTitle,
  spawnForest,
  waitKindLabel,
  waitLinks,
  workOutcome,
  type SpawnNode,
  type WaitLink,
} from "./workInvestigation";
import styles from "./WorkInvestigation.module.css";

/** The on-demand `work-wait` inspection, as the panel holds it. */
export type WaitGraphState =
  | { requested: false }
  | {
      requested: true;
      inspection?: WorkWaitInspection;
      error: unknown;
      loading: boolean;
    };

function runName(run: WorkRunKey, row: WorkRow | undefined): string {
  if (row) return rowTitle(row);
  return `${humanizeIdentifier(run.work.runtime)} not on this page`;
}

export function WaitLinkLine({ link }: { link: WaitLink }) {
  const target =
    link.external ??
    (typeof link.edge.to === "object" && "run" in link.edge.to
      ? runName(link.edge.to.run, link.to)
      : "an unnamed target");
  return (
    <li
      className={styles.edge}
      data-kind={link.edge.kind}
      data-deadlock={link.inDeadlock}
    >
      <Badge tone={link.inDeadlock ? "danger" : "muted"}>
        {humanizeIdentifier(link.edge.kind)}
      </Badge>
      <span>
        <strong>{runName(link.edge.from, link.from)}</strong>{" "}
        {waitKindLabel(link.edge.kind)} <strong>{target}</strong>
      </span>
      {link.edge.detail && (
        <span className={styles.muted}>{link.edge.detail}</span>
      )}
    </li>
  );
}

function deadlockNames(inspection: WorkWaitInspection, rows: WorkRow[]) {
  const byKey = new Map(rows.map((row) => [rowKey(row), row]));
  return (inspection.graph.deadlock?.participants ?? []).map((run) =>
    runName(run, byKey.get(workKeyText(run.work))),
  );
}

export function WaitGraphSection({
  state,
  rows,
  onLoad,
}: {
  state: WaitGraphState;
  rows: WorkRow[];
  onLoad: () => void;
}) {
  if (!state.requested)
    return (
      <div className={styles.section}>
        <p className={styles.muted}>
          Who waits on whom is computed by the engine when requested.
        </p>
        <span>
          <Button size="sm" variant="outline" onClick={onLoad}>
            Load wait graph
          </Button>
        </span>
      </div>
    );
  if (state.error !== undefined || (!state.loading && !state.inspection))
    return (
      <p role="status" className={styles.warning}>
        The wait graph is unavailable. {panelErrorDescription(state.error)}
      </p>
    );
  if (!state.inspection)
    return (
      <p role="status" className={styles.muted}>
        Loading wait graph.
      </p>
    );
  const { graph, page } = state.inspection;
  const named = [...rows, ...page.rows];
  const links = waitLinks(graph, named);
  const blocked = graph.nodes.filter((node) => node.blocked).length;
  return (
    <section className={styles.section} aria-label="Wait graph">
      {graph.deadlock && (
        <p role="status" className={styles.warning}>
          Deadlock detected among {graph.deadlock.participants.length} runs:{" "}
          {deadlockNames(state.inspection, named).join(", ")}.
        </p>
      )}
      {graph.incomplete && <p className={styles.warning}>{graph.incomplete}</p>}
      {graph.withheld_nodes > 0 && (
        <p className={styles.muted}>
          {graph.withheld_nodes}{" "}
          {graph.withheld_nodes === 1 ? "run is" : "runs are"} withheld by your
          privacy policy and not shown.
        </p>
      )}
      <p className={styles.muted}>
        {blocked} of {graph.nodes.length} visible{" "}
        {graph.nodes.length === 1 ? "run is" : "runs are"} blocked.
      </p>
      {links.length === 0 ? (
        <p className={styles.muted}>
          No visible run is waiting on another run.
        </p>
      ) : (
        <ul className={styles.list} aria-label="Waits">
          {links.map((link, index) => (
            <WaitLinkLine key={index} link={link} />
          ))}
        </ul>
      )}
    </section>
  );
}

function SpawnTreeNode({
  node,
  onNavigate,
}: {
  node: SpawnNode;
  onNavigate?: (id: string) => void;
}) {
  const { row } = node;
  const chatId = row.chat_id;
  return (
    <li className={styles.node}>
      <span className={styles.nodeLine}>
        <Badge tone={workOutcome(row).tone}>
          {humanizeIdentifier(row.state)}
        </Badge>
        <span className="rf-wrap-anywhere">{rowTitle(row)}</span>
        {node.parentOffPage && (
          <span className={styles.muted}>spawned by work not on this page</span>
        )}
        {!isWithheld(row) && chatId && onNavigate && (
          <Button
            size="sm"
            variant="ghost"
            aria-label={`Open trajectory of ${rowTitle(row)}`}
            onClick={() => onNavigate(chatId)}
          >
            Open
          </Button>
        )}
      </span>
      {node.children.length > 0 && (
        <ul className={styles.tree}>
          {node.children.map((child) => (
            <SpawnTreeNode
              key={rowKey(child.row)}
              node={child}
              onNavigate={onNavigate}
            />
          ))}
        </ul>
      )}
    </li>
  );
}

/**
 * Relationships the engine recorded: who spawned whom (from each row's
 * parent chat) and, on request, who waits on whom.
 */
export function WorkRelations({
  rows,
  wait,
  onLoadWait,
  onNavigate,
}: {
  rows: WorkRow[];
  wait: WaitGraphState;
  onLoadWait: () => void;
  onNavigate?: (id: string) => void;
}) {
  const forest = spawnForest(rows);
  const related = forest.roots.filter(
    (node) => node.children.length > 0 || node.parentOffPage,
  );
  return (
    <div className={styles.section}>
      <section className={styles.section} aria-label="Spawn relationships">
        <h3 className={styles.sectionTitle}>Spawned work</h3>
        <p className={styles.muted}>
          Uses every loaded row, so filters do not hide a parent.
        </p>
        {related.length === 0 ? (
          <p className={styles.muted}>
            No spawn relationship is recorded among the loaded rows.
          </p>
        ) : (
          <ul className={`${styles.tree} ${styles.treeRoot}`}>
            {related.map((node) => (
              <SpawnTreeNode
                key={rowKey(node.row)}
                node={node}
                onNavigate={onNavigate}
              />
            ))}
          </ul>
        )}
      </section>
      <section className={styles.section} aria-label="Waiting relationships">
        <h3 className={styles.sectionTitle}>Waiting on</h3>
        <WaitGraphSection state={wait} rows={rows} onLoad={onLoadWait} />
      </section>
    </div>
  );
}
