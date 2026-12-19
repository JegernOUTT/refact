import { useState } from "react";
import { FileSearch } from "lucide-react";
import { Badge, Button, EmptyState } from "../../../components/ui";
import type { WorkRow } from "../../../services/refact/workTypes";
import {
  isSharedFile,
  rowKey,
  rowTitle,
  type FileEntry,
  type FileMatrix,
} from "./workInvestigation";
import styles from "./WorkInvestigation.module.css";

function checkoutLabel(row: WorkRow): string {
  if (row.root.branch) return row.root.branch;
  return row.root.kind === "worktree" ? "Unnamed worktree" : "Project checkout";
}

function FileEntryItem({ entry }: { entry: FileEntry }) {
  const checkouts = new Set(entry.touchers.map((toucher) => toucher.checkout))
    .size;
  return (
    <li className={styles.fileRow} data-file={entry.display}>
      <div className={styles.rowHead}>
        <span className={styles.path}>{entry.display}</span>
        {entry.physical && (
          <Badge tone={entry.writers > 1 ? "danger" : "warning"}>
            Same file, same checkout
          </Badge>
        )}
        {entry.crossCheckout && (
          <Badge tone={entry.writers > 1 ? "warning" : "muted"}>
            {checkouts} checkouts
          </Badge>
        )}
      </div>
      {entry.physical && (
        <p className={styles.warning}>
          {entry.writers > 1
            ? `${entry.writers} work items wrote this file in the same checkout.`
            : `${entry.touchers.length} work items touch this file in the same checkout.`}
        </p>
      )}
      {entry.crossCheckout && (
        <p className={styles.muted}>
          The same repository path is touched from {checkouts} separate
          checkouts: a merge-time conflict candidate, not a lock and not a
          detected git conflict.
        </p>
      )}
      {!entry.relative && (
        <p className={styles.muted}>
          Outside any work checkout; compared exactly as recorded.
        </p>
      )}
      <ul
        className={styles.touchers}
        aria-label={`Work touching ${entry.display}`}
      >
        {entry.touchers.map((toucher) => (
          <li key={rowKey(toucher.row)} className={styles.toucher}>
            <span className={styles.marks}>
              {toucher.access.intends && <Badge tone="muted">Intends</Badge>}
              {toucher.access.read && <Badge tone="accent">Read</Badge>}
              {toucher.access.wrote && <Badge tone="warning">Wrote</Badge>}
            </span>
            <span className="rf-wrap-anywhere">{rowTitle(toucher.row)}</span>
            <span className={styles.muted}>{checkoutLabel(toucher.row)}</span>
          </li>
        ))}
      </ul>
    </li>
  );
}

/**
 * Who declared, read and wrote which file, across every checkout of the
 * project that is on the loaded page.
 */
export function WorkFileMatrix({
  matrix,
  visible,
  focus,
  onClearFocus,
}: {
  matrix: FileMatrix;
  /** Keys of the rows that pass the current search and filter. */
  visible: ReadonlySet<string>;
  /** Show only files touched by this row. */
  focus?: string;
  onClearFocus: () => void;
}) {
  const [sharedOnly, setSharedOnly] = useState(false);
  const entries = matrix.entries.filter(
    (entry) =>
      entry.touchers.some((toucher) => visible.has(rowKey(toucher.row))) &&
      (!focus ||
        entry.touchers.some((toucher) => rowKey(toucher.row) === focus)) &&
      (!sharedOnly || isSharedFile(entry)),
  );
  const shared = matrix.entries.filter(isSharedFile).length;
  return (
    <section className={styles.section} aria-label="File activity matrix">
      <p className={styles.muted}>
        Declared intent is not a lock. Read and write coverage is partial, so a
        missing file is not proof that it is untouched.
      </p>
      <div className={styles.actions}>
        <Button
          size="sm"
          variant="ghost"
          className={styles.filter}
          aria-pressed={sharedOnly}
          onClick={() => setSharedOnly((value) => !value)}
        >
          Shared files only <span className={styles.count}>{shared}</span>
        </Button>
        {focus && (
          <Button size="sm" variant="ghost" onClick={onClearFocus}>
            Show files of all work
          </Button>
        )}
      </div>
      {matrix.withheldRows > 0 && (
        <p className={styles.muted}>
          {matrix.withheldRows} withheld{" "}
          {matrix.withheldRows === 1 ? "row is" : "rows are"} not included.
        </p>
      )}
      {entries.length === 0 ? (
        <EmptyState
          icon={FileSearch}
          title="No matching file activity"
          description="No visible work on this page declared, read or wrote a file that matches. Coverage is partial."
          variant="compact"
        />
      ) : (
        <ul className={styles.list}>
          {entries.map((entry) => (
            <FileEntryItem key={entry.id} entry={entry} />
          ))}
        </ul>
      )}
    </section>
  );
}
