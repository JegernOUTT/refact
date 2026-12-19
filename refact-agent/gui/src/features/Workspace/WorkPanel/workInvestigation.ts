import type { BadgeTone } from "../../../components/ui";
import type { BoardCard, TaskBoard } from "../../../services/refact/tasks";
import type { WorktreeInspection } from "../../../services/refact/worktrees";
import {
  workKeyText,
  type WorkRoot,
  type WorkRow,
  type WorkState,
  type WorkWaitEdge,
  type WorkWaitGraph,
  type WorkWaitKind,
} from "../../../services/refact/workTypes";
import { humanizeIdentifier } from "../../../utils/displayNames";

export const rowKey = (row: WorkRow) => workKeyText(row.key);
export const isWithheld = (row: WorkRow) => row.disclosure === "withheld";

export function rowTitle(row: WorkRow): string {
  if (isWithheld(row)) return "Work withheld by privacy policy";
  return row.title ?? humanizeIdentifier(row.kind);
}

// Sentences follow the engine's documented meaning of each work state, so
// the row leads with what happened rather than a bare state name.
const OUTCOMES: Record<WorkState, string> = {
  queued: "Waiting for an admission slot",
  running: "In progress",
  parked: "Paused until resumed",
  waiting_user: "Blocked on a human response",
  idle: "Idle with nothing queued",
  completed: "Run finished — not proof of verification",
  failed: "Ended with a failure",
  cancelled: "Cancelled by a user or a parent",
  interrupted: "Stopped by an engine restart",
  closed: "Closed — the saved work can be resumed",
  unknown: "State could not be read without blocking",
};

export type WorkOutcome = { headline: string; tone: BadgeTone };

function outcomeTone(row: WorkRow): BadgeTone {
  if (row.state === "failed" || row.state === "interrupted") return "danger";
  if (row.attention || row.state === "waiting_user") return "warning";
  if (row.state === "running") return "accent";
  if (row.state === "completed") return "success";
  return "muted";
}

export function workOutcome(row: WorkRow): WorkOutcome {
  const tool =
    row.state === "running" && row.current_tool && !isWithheld(row)
      ? ` · using ${row.current_tool}`
      : "";
  return { headline: `${OUTCOMES[row.state]}${tool}`, tone: outcomeTone(row) };
}

export const workFilters = [
  { value: "all", label: "All" },
  { value: "attention", label: "Attention" },
  { value: "active", label: "Active" },
  { value: "waiting", label: "Waiting" },
  { value: "finished", label: "Finished" },
  { value: "failed", label: "Failed" },
] as const;
export type WorkFilter = (typeof workFilters)[number]["value"];

const STATE_GROUP: Record<WorkState, WorkFilter | null> = {
  queued: "waiting",
  running: "active",
  parked: "waiting",
  waiting_user: "waiting",
  idle: "waiting",
  completed: "finished",
  cancelled: "finished",
  closed: "finished",
  failed: "failed",
  interrupted: "failed",
  unknown: null,
};

export function matchesFilter(row: WorkRow, filter: WorkFilter): boolean {
  if (filter === "all") return true;
  if (filter === "attention") return row.attention;
  return STATE_GROUP[row.state] === filter;
}

export function filterCounts(rows: WorkRow[]): Record<WorkFilter, number> {
  const counts: Record<WorkFilter, number> = {
    all: 0,
    attention: 0,
    active: 0,
    waiting: 0,
    finished: 0,
    failed: 0,
  };
  for (const row of rows)
    for (const { value } of workFilters)
      if (matchesFilter(row, value)) counts[value] += 1;
  return counts;
}

/**
 * Every whitespace-separated term must appear somewhere the caller may see.
 * A withheld row only exposes its kind and state, so only those are searched.
 */
export function matchesSearch(row: WorkRow, query: string): boolean {
  const terms = query.toLowerCase().split(/\s+/).filter(Boolean);
  if (terms.length === 0) return true;
  const visible = isWithheld(row)
    ? [row.kind, row.state, humanizeIdentifier(row.state)]
    : [
        rowTitle(row),
        row.summary,
        row.kind,
        humanizeIdentifier(row.kind),
        row.state,
        humanizeIdentifier(row.state),
        row.current_tool,
        row.root.branch,
        row.root.path,
        ...row.declared_files,
        ...row.observed_files,
        ...row.observed_reads,
      ];
  const haystack = visible
    .filter((entry): entry is string => typeof entry === "string")
    .join("\n")
    .toLowerCase();
  return terms.every((term) => haystack.includes(term));
}

// ---------------------------------------------------------------- files

export type FileAccess = { intends: boolean; read: boolean; wrote: boolean };
export type FileToucher = {
  row: WorkRow;
  path: string;
  checkout: string;
  access: FileAccess;
};
export type FileEntry = {
  id: string;
  /** Repository-relative when it could be derived, otherwise as recorded. */
  display: string;
  relative: boolean;
  touchers: FileToucher[];
  /** Two or more work items touch this very file on disk. */
  physical: boolean;
  /** The same repository path is touched from separate checkouts. */
  crossCheckout: boolean;
  writers: number;
};
export type FileMatrix = {
  entries: FileEntry[];
  withheldRows: number;
  rowsWithoutActivity: number;
};

const slashes = (path: string) => path.replace(/\\/g, "/");
const isAbsolute = (path: string) =>
  path.startsWith("/") || /^[A-Za-z]:\//.test(path);

/** Path relative to the work's checkout, or null when it cannot be derived. */
export function repoRelativePath(path: string, root: WorkRoot): string | null {
  const file = slashes(path);
  if (!isAbsolute(file)) return file.replace(/^(\.\/)+/, "");
  if (!root.path) return null;
  const base = slashes(root.path).replace(/\/+$/, "");
  return file.startsWith(`${base}/`) ? file.slice(base.length + 1) : null;
}

function rowAccess(row: WorkRow): Map<string, FileAccess> {
  const touched = new Map<string, FileAccess>();
  const mark = (paths: string[], kind: keyof FileAccess) => {
    for (const path of paths) {
      const access = touched.get(path) ?? {
        intends: false,
        read: false,
        wrote: false,
      };
      access[kind] = true;
      touched.set(path, access);
    }
  };
  mark(row.declared_files, "intends");
  mark(row.observed_reads, "read");
  mark(row.observed_files, "wrote");
  return touched;
}

function addToucher(
  entries: Map<string, FileEntry>,
  row: WorkRow,
  path: string,
  access: FileAccess,
) {
  const relative = repoRelativePath(path, row.root);
  const id =
    relative === null
      ? `file:${slashes(path)}`
      : `repo:${row.root.project}:${relative}`;
  const entry = entries.get(id) ?? {
    id,
    display: relative ?? path,
    relative: relative !== null,
    touchers: [],
    physical: false,
    crossCheckout: false,
    writers: 0,
  };
  const previous = entry.touchers.find(
    (toucher) => rowKey(toucher.row) === rowKey(row),
  );
  if (previous) {
    previous.access.intends ||= access.intends;
    previous.access.read ||= access.read;
    previous.access.wrote ||= access.wrote;
  } else {
    entry.touchers.push({ row, path, checkout: row.root.id, access });
  }
  entries.set(id, entry);
}

function classify(entry: FileEntry) {
  const perCheckout = new Map<string, number>();
  for (const toucher of entry.touchers)
    perCheckout.set(
      toucher.checkout,
      (perCheckout.get(toucher.checkout) ?? 0) + 1,
    );
  entry.physical = entry.relative
    ? [...perCheckout.values()].some((count) => count > 1)
    : entry.touchers.length > 1;
  entry.crossCheckout = entry.relative && perCheckout.size > 1;
  entry.writers = entry.touchers.filter(
    (toucher) => toucher.access.wrote,
  ).length;
}

export const isSharedFile = (entry: FileEntry) =>
  entry.physical || entry.crossCheckout;

/**
 * Group what each visible row declared, read and wrote by file. Paths inside a
 * checkout are compared repository-relative so separate worktrees of the same
 * project line up; anything else is compared exactly as recorded.
 */
export function fileMatrix(rows: WorkRow[]): FileMatrix {
  const entries = new Map<string, FileEntry>();
  let withheldRows = 0;
  let rowsWithoutActivity = 0;
  for (const row of rows) {
    if (isWithheld(row)) {
      withheldRows += 1;
      continue;
    }
    const touched = rowAccess(row);
    if (touched.size === 0) rowsWithoutActivity += 1;
    for (const [path, access] of touched)
      addToucher(entries, row, path, access);
  }
  for (const entry of entries.values()) classify(entry);
  return {
    entries: [...entries.values()].sort(
      (a, b) =>
        Number(isSharedFile(b)) - Number(isSharedFile(a)) ||
        b.writers - a.writers ||
        b.touchers.length - a.touchers.length ||
        a.display.localeCompare(b.display),
    ),
    withheldRows,
    rowsWithoutActivity,
  };
}

export function sharedFilesByRow(matrix: FileMatrix): Map<string, number> {
  const counts = new Map<string, number>();
  for (const entry of matrix.entries) {
    if (!isSharedFile(entry)) continue;
    for (const toucher of entry.touchers) {
      const key = rowKey(toucher.row);
      counts.set(key, (counts.get(key) ?? 0) + 1);
    }
  }
  return counts;
}

// ------------------------------------------------------------ relations

export type SpawnNode = {
  row: WorkRow;
  children: SpawnNode[];
  /** Spawned by a chat that is not on the loaded page. */
  parentOffPage: boolean;
};
export type SpawnForest = { roots: SpawnNode[]; links: number };

export function spawnForest(rows: WorkRow[]): SpawnForest {
  const byChat = new Map<string, WorkRow>();
  for (const row of rows) if (row.chat_id) byChat.set(row.chat_id, row);
  const children = new Map<string, WorkRow[]>();
  const roots: WorkRow[] = [];
  let links = 0;
  for (const row of rows) {
    const parent = row.parent_chat_id
      ? byChat.get(row.parent_chat_id)
      : undefined;
    if (parent && parent !== row) {
      const key = rowKey(parent);
      children.set(key, [...(children.get(key) ?? []), row]);
      links += 1;
    } else roots.push(row);
  }
  const visited = new Set<string>();
  const build = (row: WorkRow): SpawnNode => {
    visited.add(rowKey(row));
    const parentChat = row.parent_chat_id;
    return {
      row,
      parentOffPage: Boolean(parentChat) && !byChat.has(parentChat ?? ""),
      children: (children.get(rowKey(row)) ?? [])
        .filter((child) => !visited.has(rowKey(child)))
        .map(build),
    };
  };
  const forest = roots.map(build);
  // A recorded parent cycle has no root; keep every row reachable anyway.
  for (const row of rows)
    if (!visited.has(rowKey(row))) forest.push(build(row));
  return { roots: forest, links };
}

const WAIT_KINDS: Record<WorkWaitKind, string> = {
  child: "waits for its child",
  agent_wait: "waits for a reply from",
  question: "waits on a question to",
  approval: "waits on an approval from",
  capacity: "waits for capacity held by",
};
export const waitKindLabel = (kind: WorkWaitKind) => WAIT_KINDS[kind];

export type WaitLink = {
  edge: WorkWaitEdge;
  from?: WorkRow;
  to?: WorkRow;
  /** Set when the target is not a run (the user, a process or a timer). */
  external?: string;
  inDeadlock: boolean;
};

const externalTarget = (target: "user" | "timer" | { process: string }) =>
  target === "user" ? "the user" : target === "timer" ? "a timer" : "a process";

export function waitLinks(graph: WorkWaitGraph, rows: WorkRow[]): WaitLink[] {
  const byKey = new Map(rows.map((row) => [rowKey(row), row]));
  const cycle = new Set(
    (graph.deadlock?.participants ?? []).map((run) => workKeyText(run.work)),
  );
  return graph.edges.map((edge) => {
    const from = workKeyText(edge.from.work);
    const target = edge.to;
    if (typeof target === "string" || !("run" in target))
      return {
        edge,
        from: byKey.get(from),
        external: externalTarget(target),
        inDeadlock: false,
      };
    const to = workKeyText(target.run.work);
    return {
      edge,
      from: byKey.get(from),
      to: byKey.get(to),
      inDeadlock: cycle.has(from) && cycle.has(to),
    };
  });
}

// ------------------------------------------------------------- timeline

export type TimelineEntry = {
  id: string;
  at: number;
  row: WorkRow;
  label: string;
};

export function activityTimeline(rows: WorkRow[]): TimelineEntry[] {
  const entries: TimelineEntry[] = [];
  for (const row of rows) {
    const key = rowKey(row);
    const seen = new Set<number>();
    const add = (at: number | null | undefined, label: string) => {
      if (typeof at !== "number" || at <= 0 || seen.has(at)) return;
      seen.add(at);
      entries.push({ id: `${key}:${label}:${at}`, at, row, label });
    };
    add(row.updated_at_ms, `Recorded as ${humanizeIdentifier(row.state)}`);
    add(row.last_progress_at, "Progress recorded");
    add(row.last_activity_at, "Activity recorded");
  }
  return entries.sort((a, b) => b.at - a.at || a.id.localeCompare(b.id));
}

/** ISO time for a recorded millisecond timestamp, if it is a valid date. */
export function recordedIso(ms: number): string | undefined {
  const date = new Date(ms);
  return Number.isNaN(date.getTime()) ? undefined : date.toISOString();
}

/** Age relative to the snapshot, so a frozen snapshot never looks live. */
export function ageAtSnapshot(at: number, generatedAt: number): string {
  const seconds = Math.max(0, Math.floor((generatedAt - at) / 1000));
  if (seconds < 60) return "at snapshot";
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) return `${minutes} min before snapshot`;
  const hours = Math.floor(minutes / 60);
  if (hours < 48) return `${hours} h before snapshot`;
  return `${Math.floor(hours / 24)} d before snapshot`;
}

// ------------------------------------------------------------- evidence

export type EvidenceStatus =
  | "passed"
  | "recorded"
  | "failed"
  | "pending"
  | "missing"
  | "unknown";
export type EvidenceStep = {
  id: string;
  label: string;
  status: EvidenceStatus;
  detail: string;
  source: string;
};

export type BoardEvidence =
  | { state: "not_board" }
  | { state: "not_loaded" }
  | { state: "loading" }
  | { state: "unavailable" }
  | { state: "loaded"; board: TaskBoard; card?: BoardCard };

export type MergeEvidence =
  | { state: "not_worktree" }
  | { state: "not_loaded" }
  | { state: "loading" }
  | { state: "unavailable" }
  | {
      state: "loaded";
      worktree?: Omit<WorktreeInspection, "status"> & {
        status?: Partial<WorktreeInspection["status"]> | null;
      };
    };

const plural = (n: number, noun: string) => `${n} ${noun}${n === 1 ? "" : "s"}`;

function runStep(row: WorkRow): EvidenceStep {
  const step = { id: "run", label: "Run outcome", source: "Work projection" };
  if (row.state === "failed" || row.state === "interrupted")
    return { ...step, status: "failed", detail: workOutcome(row).headline };
  if (row.state === "completed")
    return {
      ...step,
      status: "recorded",
      detail: "Run finished. Finishing is not verification.",
    };
  return {
    ...step,
    status: row.state === "unknown" ? "unknown" : "pending",
    detail: workOutcome(row).headline,
  };
}

const BOARD_STEPS = [
  ["report", "Agent report"],
  ["verifier", "Verifier report"],
  ["review", "Review attestation"],
  ["finalized", "Finalization"],
] as const;
const BOARD_SOURCE = "Task board card";

function reportStep(card: BoardCard): EvidenceStep {
  const step = { id: "report", label: "Agent report", source: BOARD_SOURCE };
  const report = card.final_report_structured;
  if (!report)
    return {
      ...step,
      status: "missing",
      detail: "No structured agent report recorded.",
    };
  if (report.success === undefined)
    return {
      ...step,
      status: "unknown",
      detail: "Agent report recorded; reported result unknown.",
    };
  return report.success
    ? {
        ...step,
        status: "recorded",
        detail:
          "Agent reported success — a claim, not independent verification.",
      }
    : { ...step, status: "failed", detail: "Agent reported failure." };
}

function verifierStep(card: BoardCard): EvidenceStep {
  const step = {
    id: "verifier",
    label: "Verifier report",
    source: BOARD_SOURCE,
  };
  const verifier = card.verifier_report;
  if (!verifier)
    return {
      ...step,
      status: "missing",
      detail: "No verifier report recorded.",
    };
  const classification = verifier.classification ?? "unknown";
  const status: EvidenceStatus =
    verifier.passed === true && classification === "passed"
      ? "passed"
      : classification === "unavailable"
        ? "unknown"
        : classification === "human_review"
          ? "pending"
          : verifier.passed === false ||
              classification === "verification_failed"
            ? "failed"
            : "unknown";
  return {
    ...step,
    status,
    detail: `Classified ${humanizeIdentifier(
      classification,
    ).toLowerCase()}; ${plural(
      verifier.command_results?.length ?? 0,
      "command result",
    )} recorded.`,
  };
}

function boardSteps(evidence: BoardEvidence): EvidenceStep[] {
  if (evidence.state === "loaded" && evidence.card) {
    const { board, card } = evidence;
    const attestation = board.review_attestations?.[card.id];
    const finalized = board.card_outcomes?.[card.id]?.finalized;
    return [
      reportStep(card),
      verifierStep(card),
      attestation
        ? {
            id: "review",
            label: "Review attestation",
            status: "recorded",
            detail: `Reviewed at ${attestation.reviewed_at}.`,
            source: BOARD_SOURCE,
          }
        : {
            id: "review",
            label: "Review attestation",
            status: "missing",
            detail: "No review attestation recorded.",
            source: BOARD_SOURCE,
          },
      finalized
        ? {
            id: "finalized",
            label: "Finalization",
            status: "recorded",
            detail: `Finalized at ${finalized.finalized_at}.`,
            source: BOARD_SOURCE,
          }
        : {
            id: "finalized",
            label: "Finalization",
            status: "missing",
            detail: "Not finalized — not inferred from the card column.",
            source: BOARD_SOURCE,
          },
    ];
  }
  const detail =
    evidence.state === "not_loaded"
      ? "Board evidence not loaded."
      : evidence.state === "loading"
        ? "Loading board evidence."
        : evidence.state === "unavailable"
          ? "The task board could not be read."
          : "This card is not on the task board.";
  return BOARD_STEPS.map(([id, label]) => ({
    id,
    label,
    status: "unknown",
    detail,
    source: BOARD_SOURCE,
  }));
}

function mergeStep(evidence: MergeEvidence): EvidenceStep | null {
  if (evidence.state === "not_worktree") return null;
  const step = {
    id: "merge",
    label: "Merge state",
    source: "Worktree inventory",
  };
  if (evidence.state === "not_loaded")
    return { ...step, status: "unknown", detail: "Merge state not loaded." };
  if (evidence.state === "loading")
    return { ...step, status: "unknown", detail: "Loading merge state." };
  if (evidence.state === "unavailable")
    return {
      ...step,
      status: "unknown",
      detail: "The worktree inventory could not be read.",
    };
  const worktree = evidence.worktree;
  if (!worktree)
    return {
      ...step,
      status: "unknown",
      detail: "This checkout is not in the registered worktree inventory.",
    };
  const status = worktree.status;
  if (worktree.conflicted || status?.conflicted)
    return { ...step, status: "failed", detail: "The worktree is conflicted." };
  if (
    worktree.stale ||
    !status?.path_exists ||
    !status.is_git_worktree ||
    status.deleted === true ||
    status.stale === true ||
    Boolean(status.error)
  )
    return {
      ...step,
      status: "unknown",
      detail: "The checkout status is unavailable or stale.",
    };
  if (worktree.branch_merged === true) {
    const changes = [
      worktree.staged_files,
      worktree.unstaged_files,
      worktree.untracked_files,
      status.staged_count,
      status.unstaged_count,
      status.untracked_count,
    ];
    if (
      status.dirty === true ||
      changes.some((count) => count !== undefined && count > 0)
    )
      return {
        ...step,
        status: "pending",
        detail:
          "Branch tip is in the base, but the checkout still has uncommitted changes.",
      };
    if (status.dirty !== false || changes.some((count) => count !== 0))
      return {
        ...step,
        status: "unknown",
        detail: "The checkout status is incomplete.",
      };
    if (!(worktree.committed_files > 0))
      return {
        ...step,
        status: "unknown",
        detail:
          "Branch tip is in the base. No committed change was confirmed for this checkout.",
      };
    return {
      ...step,
      status: "recorded",
      detail: `Branch tip is in its base${
        worktree.base_branch ? ` (${worktree.base_branch})` : ""
      }. Target verification is separate.`,
    };
  }
  if (worktree.branch_merged === false)
    return {
      ...step,
      status: "pending",
      detail: `Branch ancestry in the base was not confirmed; ${plural(
        worktree.changed_files,
        "changed file",
      )}.`,
    };
  return {
    ...step,
    status: "unknown",
    detail: "Merge state was not determined.",
  };
}

/**
 * Ordered weakest to strongest: what the work said it would do, what was
 * observed, how the run ended, what the agent claimed, what an independent
 * verifier and reviewer recorded, and whether it landed.
 */
export function evidenceLadder(
  row: WorkRow,
  board: BoardEvidence,
  merge: MergeEvidence,
): EvidenceStep[] {
  const source = "Work projection";
  const declared = row.declared_files.length;
  const reads = row.observed_reads.length;
  const writes = row.observed_files.length;
  const steps: EvidenceStep[] = [
    {
      id: "intent",
      label: "Declared intent",
      status: declared > 0 ? "recorded" : "missing",
      detail:
        declared > 0
          ? `${plural(declared, "file")} declared. Intent is not a lock.`
          : "No target files declared.",
      source,
    },
    {
      id: "activity",
      label: "Observed activity",
      status: reads + writes > 0 ? "recorded" : "unknown",
      detail:
        reads + writes > 0
          ? `${plural(reads, "read")} and ${plural(
              writes,
              "write",
            )} observed; coverage is partial.`
          : "No reads or writes observed. Coverage is partial, so this is not proof of none.",
      source,
    },
    runStep(row),
  ];
  if (board.state !== "not_board") steps.push(...boardSteps(board));
  const merged = mergeStep(merge);
  if (merged) steps.push(merged);
  return steps;
}

/**
 * Causal roots the engine records for this work under its own naming:
 * `spawn:<child chat>` when a chat was spawned and `completion:<agent>` when
 * a background agent finished. They are only candidates: a trace is looked up
 * before anything is offered as a recorded event.
 */
export function causalRootCandidates(row: WorkRow): string[] {
  const roots: string[] = [];
  if (row.parent_chat_id && row.chat_id) roots.push(`spawn:${row.chat_id}`);
  if (row.key.runtime === "background_agent")
    roots.push(`completion:${row.key.id}`);
  return roots;
}
