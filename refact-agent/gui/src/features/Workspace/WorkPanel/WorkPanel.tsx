import { useMemo, useState } from "react";
import { Activity, RefreshCw, SearchX } from "lucide-react";
import {
  Badge,
  Button,
  EmptyState,
  ErrorState,
  IconButton,
  LoadingState,
  SegmentedControl,
} from "../../../components/ui";
import { useGetWorkQuery } from "../../../services/refact/work";
import { humanizeIdentifier } from "../../../utils/displayNames";
import {
  withheldRowCount,
  type WorkPage,
  type WorkRow,
} from "../../../services/refact/workTypes";
import { panelErrorDescription } from "../panelError";
import { usePanelScope } from "../usePanelScope";
import { openSupervision } from "./supervisionNavigation";
import { useWorkWaitGraph } from "./useWorkWaitGraph";
import { RowInvestigation } from "./WorkEvidence";
import { WorkFileMatrix } from "./WorkFileMatrix";
import { WorkRelations } from "./WorkRelations";
import { WorkTimeline } from "./WorkTimeline";
import {
  ageAtSnapshot,
  fileMatrix,
  filterCounts,
  isWithheld,
  matchesFilter,
  matchesSearch,
  recordedIso,
  rowKey,
  rowTitle,
  sharedFilesByRow,
  workFilters,
  workOutcome,
  type WorkFilter,
} from "./workInvestigation";
import inv from "./WorkInvestigation.module.css";
import styles from "./WorkPanel.module.css";

const investigationViews = [
  { value: "work", label: "Work" },
  { value: "files", label: "Files" },
  { value: "relations", label: "Relations" },
  { value: "timeline", label: "Timeline" },
] as const;
type InvestigationView = (typeof investigationViews)[number]["value"];
const isInvestigationView = (value: string): value is InvestigationView =>
  investigationViews.some((view) => view.value === value);

function WaitingQuestions({ count }: { count?: number }) {
  return (
    <span aria-label="Waiting questions" data-value={count ?? "unknown"}>
      {count === undefined
        ? "Waiting questions: unknown"
        : count === 0
          ? "No waiting questions"
          : `${count} waiting ${count === 1 ? "question" : "questions"}`}
    </span>
  );
}

function AdmissionClass({ row }: { row: WorkRow }) {
  return (
    <span aria-label="Admission class" data-value={row.priority ?? "unknown"}>
      Admission class:{" "}
      {row.priority ? humanizeIdentifier(row.priority) : "unknown"}
    </span>
  );
}

function WorkItemDetail({
  row,
  shared,
  onShowFiles,
}: {
  row: WorkRow;
  shared: number;
  onShowFiles: () => void;
}) {
  const filesByKind: [string, string[]][] = [
    ["Declared", row.declared_files],
    ["Read", row.observed_reads],
    ["Written", row.observed_files],
  ];
  return (
    <>
      {row.summary && <p className={styles.summary}>{row.summary}</p>}
      <div className={inv.meta}>
        <WaitingQuestions count={row.open_questions} />
        <AdmissionClass row={row} />
        <span className="rf-wrap-anywhere">
          {row.root.branch ?? row.root.path ?? "Location unavailable"}
          {row.root.presence === "missing"
            ? " · checkout no longer on disk"
            : ""}
        </span>
      </div>
      {shared > 0 && (
        <div className={inv.actions}>
          <span aria-label="File overlap" data-value={shared}>
            Shares {shared} {shared === 1 ? "file" : "files"} with other work
          </span>
          <Button size="sm" variant="ghost" onClick={onShowFiles}>
            Show shared files
          </Button>
        </div>
      )}
      <details>
        <summary>
          File activity · {row.declared_files.length} declared ·{" "}
          {row.observed_reads.length} read · {row.observed_files.length} written
        </summary>
        <div className={styles.details}>
          <p>
            Declared intent is not a file lock. Read/write coverage is partial.
          </p>
          {filesByKind.map(([label, files]) => (
            <div key={label}>
              <strong>{label}</strong>
              <ul>
                {files.map((file) => (
                  <li className="rf-wrap-anywhere" key={file}>
                    {file}
                  </li>
                ))}
              </ul>
            </div>
          ))}
        </div>
      </details>
    </>
  );
}

function WorkItem({
  row,
  generatedAt,
  shared,
  endpoint,
  titles,
  onNavigate,
  onShowFiles,
}: {
  row: WorkRow;
  generatedAt: number;
  shared: number;
  endpoint: string;
  titles: ReadonlyMap<string, string>;
  onNavigate?: (id: string) => void;
  onShowFiles: () => void;
}) {
  const [investigating, setInvestigating] = useState(false);
  // A withheld row deliberately omits waiting questions, admission class and
  // file activity: the privacy guard already reduced them, so rendering
  // "unknown" here would read as missing data rather than a policy decision.
  const withheld = isWithheld(row);
  const outcome = workOutcome(row);
  const chatId = row.chat_id;
  return (
    <li className={styles.item}>
      <div className={inv.rowHead}>
        <Badge
          tone={outcome.tone}
          data-value={row.state}
          aria-label="Work state"
        >
          {humanizeIdentifier(row.state)}
        </Badge>
        <strong className={inv.rowTitle}>{rowTitle(row)}</strong>
        {withheld && (
          <Badge tone="muted" aria-label="Withheld by privacy policy">
            Withheld
          </Badge>
        )}
      </div>
      <p className={inv.outcome}>{outcome.headline}</p>
      {row.attention && <span role="status">Needs attention</span>}
      <div className={inv.meta}>
        <span>{humanizeIdentifier(row.kind)}</span>
        <span aria-label="Freshness" data-value={row.freshness}>
          {humanizeIdentifier(row.freshness)}
        </span>
        <span title={recordedIso(row.updated_at_ms)}>
          Changed {ageAtSnapshot(row.updated_at_ms, generatedAt)}
        </span>
      </div>
      {withheld ? (
        <p className={styles.muted}>
          This work exists, but its title, files and location are not available
          to you.
        </p>
      ) : (
        <WorkItemDetail row={row} shared={shared} onShowFiles={onShowFiles} />
      )}
      <div className={inv.actions}>
        {!withheld && chatId && onNavigate && (
          <Button size="sm" variant="ghost" onClick={() => onNavigate(chatId)}>
            Open trajectory
          </Button>
        )}
        {row.attention && (
          <Button
            size="sm"
            variant="ghost"
            onClick={() => openSupervision("attention")}
          >
            Open Attention queue
          </Button>
        )}
        {!withheld && (
          <Button
            size="sm"
            variant="ghost"
            aria-expanded={investigating}
            onClick={() => setInvestigating((open) => !open)}
          >
            Investigate
          </Button>
        )}
      </div>
      {!withheld && investigating && (
        <RowInvestigation row={row} endpoint={endpoint} titles={titles} />
      )}
    </li>
  );
}

function WithheldNotice({ count }: { count: number | null }) {
  if (count === null) return null;
  return (
    <p role="status" aria-label="Withheld work count" className={styles.muted}>
      {count} {count === 1 ? "row was" : "rows were"} reduced by your privacy
      policy.
    </p>
  );
}

function CoverageNotes({ page }: { page: WorkPage }) {
  const notes: string[] = [];
  if (page.degraded && page.degraded.length > 0)
    notes.push(`Some sources could not be read: ${page.degraded.join("; ")}.`);
  if (page.provenance_truncated)
    notes.push(
      page.omitted_provenance_records
        ? `File provenance was truncated; ${page.omitted_provenance_records} records were omitted.`
        : "File provenance was truncated.",
    );
  if (notes.length === 0) return null;
  return (
    <p role="status" aria-label="Coverage gaps" className={inv.warning}>
      {notes.join(" ")}
    </p>
  );
}

function WorkInvestigation({
  page,
  endpoint,
  onNavigate,
}: {
  page: WorkPage;
  endpoint: string;
  onNavigate?: (id: string) => void;
}) {
  const [query, setQuery] = useState("");
  const [filter, setFilter] = useState<WorkFilter>("all");
  const [view, setView] = useState<InvestigationView>("work");
  const [fileFocus, setFileFocus] = useState<string>();
  const [waitRequested, setWaitRequested] = useState(false);
  const wait = useWorkWaitGraph(waitRequested);
  const rows = page.rows;
  const counts = useMemo(() => filterCounts(rows), [rows]);
  const visibleRows = useMemo(
    () =>
      rows.filter(
        (row) => matchesFilter(row, filter) && matchesSearch(row, query),
      ),
    [rows, filter, query],
  );
  const visibleKeys = useMemo(
    () => new Set(visibleRows.map(rowKey)),
    [visibleRows],
  );
  const matrix = useMemo(() => fileMatrix(rows), [rows]);
  const shared = useMemo(() => sharedFilesByRow(matrix), [matrix]);
  const titles = useMemo(
    () => new Map(rows.map((row) => [rowKey(row), rowTitle(row)])),
    [rows],
  );
  const loadWait = () => setWaitRequested(true);
  if (rows.length === 0)
    return (
      <div className={styles.body}>
        <EmptyState
          icon={Activity}
          title="No observed work"
          description="No work was observed in this engine and scope. This does not mean files are safe to overwrite."
          variant="compact"
        />
      </div>
    );
  const filtered = query.trim() !== "" || filter !== "all";
  return (
    <div className={inv.investigation}>
      <div className={inv.toolbar}>
        <input
          type="search"
          className={inv.search}
          aria-label="Search loaded work"
          placeholder="Search titles, files, branches, tools"
          value={query}
          onChange={(change) => setQuery(change.target.value)}
        />
        <div
          className={inv.filters}
          role="group"
          aria-label="Filter by outcome"
        >
          {workFilters.map(({ value, label }) => (
            <Button
              key={value}
              size="sm"
              variant="ghost"
              className={inv.filter}
              aria-pressed={filter === value}
              onClick={() => setFilter(value)}
            >
              {label} <span className={inv.count}>{counts[value]}</span>
            </Button>
          ))}
        </div>
        <SegmentedControl
          className={inv.views}
          aria-label="Investigation view"
          size="sm"
          layout="content"
          options={investigationViews.map(({ value, label }) => ({
            value,
            label,
          }))}
          value={view}
          onValueChange={(next) => {
            if (isInvestigationView(next)) setView(next);
          }}
        />
        {filtered && (
          <p role="status" className={styles.muted}>
            Showing {visibleRows.length} of {rows.length} loaded rows. Search
            and filters cover this page only.
          </p>
        )}
      </div>
      <div className={styles.body}>
        {view === "work" &&
          (visibleRows.length === 0 ? (
            <EmptyState
              icon={SearchX}
              title="No loaded work matches"
              description="Clear the search or filter, or open another page."
              variant="compact"
            />
          ) : (
            <ul className={styles.list}>
              {visibleRows.map((row) => (
                <WorkItem
                  row={row}
                  key={`${rowKey(row)}:${row.disclosure ?? "full"}`}
                  generatedAt={page.generated_at_ms}
                  shared={shared.get(rowKey(row)) ?? 0}
                  endpoint={endpoint}
                  titles={titles}
                  onNavigate={onNavigate}
                  onShowFiles={() => {
                    setFileFocus(rowKey(row));
                    setView("files");
                  }}
                />
              ))}
            </ul>
          ))}
        {view === "files" && (
          <WorkFileMatrix
            matrix={matrix}
            visible={visibleKeys}
            focus={fileFocus}
            onClearFocus={() => setFileFocus(undefined)}
          />
        )}
        {view === "relations" && (
          <WorkRelations
            rows={rows}
            wait={wait}
            onLoadWait={loadWait}
            onNavigate={onNavigate}
          />
        )}
        {view === "timeline" && (
          <WorkTimeline
            rows={visibleRows}
            generatedAt={page.generated_at_ms}
            wait={wait}
            onLoadWait={loadWait}
          />
        )}
      </div>
    </div>
  );
}

export function WorkPanel({
  onNavigate,
}: {
  onNavigate?: (id: string) => void;
}) {
  const endpoint = usePanelScope();
  return (
    <WorkPanelContents
      key={endpoint}
      endpoint={endpoint}
      onNavigate={onNavigate}
    />
  );
}

function WorkPanelContents({
  endpoint,
  onNavigate,
}: {
  endpoint: string;
  onNavigate?: (id: string) => void;
}) {
  const [cursor, setCursor] = useState<string>();
  const first = useGetWorkQuery({ endpoint });
  const later = useGetWorkQuery({ endpoint, cursor }, { skip: !cursor });
  const { data: page, isFetching, isLoading, error } = cursor ? later : first;
  const refresh = () => {
    setCursor(undefined);
    first.refetch();
  };
  return (
    <section className={styles.panel} aria-label="Project work">
      <header className={styles.heading}>
        <h2>Project work</h2>
        <IconButton
          aria-label="Refresh project work"
          icon={RefreshCw}
          variant="ghost"
          size="sm"
          onClick={refresh}
          disabled={isFetching}
        />
      </header>
      <p className={styles.muted}>
        Chats and board agents in this engine. Discovery does not grant control
        authority.
      </p>
      {isFetching && page && (
        <p role="status">
          Refreshing snapshot. Previously loaded data may be stale.
        </p>
      )}
      {error !== undefined || (!isLoading && !page) ? (
        <ErrorState
          title="Work unavailable"
          description={panelErrorDescription(error)}
          retry={<Button onClick={refresh}>Refresh</Button>}
        />
      ) : !page ? (
        <LoadingState label="Loading project work" />
      ) : (
        <>
          <p role="status" className={styles.muted}>
            {page.total} observed · {humanizeIdentifier(page.coverage)} coverage
          </p>
          <CoverageNotes page={page} />
          <WithheldNotice count={withheldRowCount(page)} />
          <WorkInvestigation
            page={page}
            endpoint={endpoint}
            onNavigate={onNavigate}
          />
          <footer className={styles.heading}>
            <Button
              size="sm"
              variant="ghost"
              onClick={refresh}
              disabled={!cursor}
            >
              First page
            </Button>
            <Button
              size="sm"
              variant="ghost"
              disabled={!page.next_cursor || isFetching}
              onClick={() => setCursor(page.next_cursor)}
            >
              Next page
            </Button>
          </footer>
        </>
      )}
    </section>
  );
}
