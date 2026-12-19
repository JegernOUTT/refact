export const workStates = [
  "queued",
  "running",
  "parked",
  "waiting_user",
  "idle",
  "completed",
  "failed",
  "cancelled",
  "interrupted",
  "closed",
  "unknown",
] as const;
export type WorkState = (typeof workStates)[number];

export const workFreshness = ["live", "recent", "stale", "unknown"] as const;
export type WorkFreshness = (typeof workFreshness)[number];

export const workDisclosures = ["full", "withheld"] as const;
export type WorkDisclosure = (typeof workDisclosures)[number];

export const workPriorities = [
  "user_blocking",
  "interactive",
  "normal",
  "speculative",
] as const;
export type WorkPriority = (typeof workPriorities)[number];

export const workRootPresences = ["present", "missing", "unknown"] as const;
export type WorkRootPresence = (typeof workRootPresences)[number];

export type WorkRoot = {
  id: string;
  kind: "project" | "worktree";
  project: string;
  path?: string;
  branch?: string;
  /** Whether the checkout was positively observed on disk. */
  presence?: WorkRootPresence;
};
export type WorkRow = {
  key: { runtime: string; id: string };
  kind: string;
  state: WorkState;
  attention: boolean;
  title?: string;
  summary?: string;
  chat_id?: string;
  task_id?: string | null;
  card_id?: string | null;
  root: WorkRoot;
  current_tool?: string;
  freshness: WorkFreshness;
  priority?: WorkPriority;
  open_questions?: number;
  declared_files: string[];
  observed_files: string[];
  observed_reads: string[];
  updated_at_ms: number;
  measured_tokens: number | null;
  measured_cost_cents: number | null;
  disclosure?: WorkDisclosure;
  /** Chat that spawned this work, as recorded by the engine. */
  parent_chat_id?: string | null;
  /** Top-level conversation this work descends from. */
  root_chat_id?: string | null;
  /** Wall-clock ms of the last recorded activity, when the source has one. */
  last_activity_at?: number | null;
  /** Wall-clock ms of the last recorded progress, when the source has one. */
  last_progress_at?: number | null;
};
export type WorkPage = {
  snapshot_id: string;
  seq: number;
  project: string;
  coverage: string;
  page_unit: "work" | "worktrees";
  rows: WorkRow[];
  roots: WorkRoot[];
  total: number;
  returned: number;
  truncated: boolean;
  next_cursor?: string;
  generated_at_ms: number;
  withheld_rows?: number;
  provenance_truncated?: boolean;
  omitted_provenance_records?: number;
  omitted_provenance_bytes?: number;
  /** Sources that could not be read for this snapshot. */
  degraded?: string[];
};

const object = (value: unknown): value is Record<string, unknown> =>
  typeof value === "object" && value !== null && !Array.isArray(value);
const strings = (value: unknown): value is string[] =>
  Array.isArray(value) && value.every((entry) => typeof entry === "string");
const integer = (value: unknown): value is number =>
  typeof value === "number" && Number.isSafeInteger(value) && value >= 0;
const optionalText = (value: unknown) =>
  value === undefined || value === null || typeof value === "string";
const optionalInteger = (value: unknown) =>
  value === undefined || value === null || integer(value);

function isRoot(value: unknown): value is WorkRoot {
  return (
    object(value) &&
    typeof value.id === "string" &&
    typeof value.project === "string" &&
    (value.kind === "project" || value.kind === "worktree") &&
    optionalText(value.path) &&
    optionalText(value.branch) &&
    (value.presence === undefined ||
      workRootPresences.some((presence) => presence === value.presence))
  );
}
export function isWorkRow(value: unknown): value is WorkRow {
  return (
    object(value) &&
    object(value.key) &&
    typeof value.key.id === "string" &&
    typeof value.key.runtime === "string" &&
    typeof value.kind === "string" &&
    workStates.some((state) => state === value.state) &&
    typeof value.attention === "boolean" &&
    workFreshness.some((level) => level === value.freshness) &&
    (value.priority === undefined ||
      workPriorities.some((level) => level === value.priority)) &&
    (value.open_questions === undefined || integer(value.open_questions)) &&
    isRoot(value.root) &&
    strings(value.declared_files) &&
    strings(value.observed_files) &&
    strings(value.observed_reads) &&
    integer(value.updated_at_ms) &&
    [
      value.title,
      value.summary,
      value.chat_id,
      value.task_id,
      value.card_id,
      value.current_tool,
      value.parent_chat_id,
      value.root_chat_id,
    ].every(optionalText) &&
    optionalInteger(value.last_activity_at) &&
    optionalInteger(value.last_progress_at) &&
    (value.measured_tokens === null || integer(value.measured_tokens)) &&
    (value.measured_cost_cents === null ||
      integer(value.measured_cost_cents)) &&
    (value.disclosure === undefined ||
      workDisclosures.some((level) => level === value.disclosure))
  );
}
export function parseWorkPage(value: unknown): WorkPage | null {
  if (
    !object(value) ||
    typeof value.snapshot_id !== "string" ||
    !integer(value.seq) ||
    typeof value.project !== "string" ||
    typeof value.coverage !== "string" ||
    (value.page_unit !== "work" && value.page_unit !== "worktrees") ||
    !Array.isArray(value.rows) ||
    !value.rows.every(isWorkRow) ||
    !Array.isArray(value.roots) ||
    !value.roots.every(isRoot) ||
    !integer(value.total) ||
    !integer(value.returned) ||
    !integer(value.generated_at_ms) ||
    typeof value.truncated !== "boolean" ||
    !optionalText(value.next_cursor) ||
    (value.withheld_rows !== undefined && !integer(value.withheld_rows)) ||
    (value.provenance_truncated !== undefined &&
      typeof value.provenance_truncated !== "boolean") ||
    (value.omitted_provenance_records !== undefined &&
      !integer(value.omitted_provenance_records)) ||
    (value.omitted_provenance_bytes !== undefined &&
      !integer(value.omitted_provenance_bytes)) ||
    (value.degraded !== undefined && !strings(value.degraded))
  )
    return null;
  const count =
    value.page_unit === "work" ? value.rows.length : value.roots.length;
  if (count !== value.returned || count > value.total) return null;
  return value as WorkPage;
}

export function workSequence(
  previous: WorkPage | null,
  next: WorkPage,
): "accept" | "duplicate" | "reset" {
  if (!previous) return "accept";
  if (
    previous.snapshot_id !== next.snapshot_id ||
    previous.project !== next.project
  )
    return "reset";
  if (next.seq <= previous.seq) return "duplicate";
  return next.seq === previous.seq + 1 ? "accept" : "reset";
}
export type WorkOverlapKind = "physical" | "advisory";
export type WorkOverlap = { overlap: WorkOverlapKind; row: WorkRow };
export type WorkFileOverlaps = { paths: string[]; overlaps: WorkOverlap[] };

export function workKeyText(key: { runtime: string; id: string }): string {
  return `${key.runtime}:${key.id}`;
}

export function parseWorkFileOverlaps(
  value: unknown,
  page: WorkPage,
): WorkFileOverlaps | null {
  if (!object(value)) return null;
  const selector = value.selector;
  if (!object(selector) || selector.kind !== "files") return null;
  const paths = selector.paths;
  if (!strings(paths)) return null;
  const reported = value.integration_overlaps;
  let advisory: string[];
  if (reported === undefined) advisory = [];
  else if (strings(reported)) advisory = reported;
  else return null;
  return {
    paths,
    overlaps: page.rows.map((row) => ({
      overlap: advisory.includes(workKeyText(row.key))
        ? "advisory"
        : "physical",
      row,
    })),
  };
}

export function withheldRowCount(page: WorkPage): number | null {
  return typeof page.withheld_rows === "number" && page.withheld_rows > 0
    ? page.withheld_rows
    : null;
}

export const workWaitKinds = [
  "child",
  "agent_wait",
  "question",
  "approval",
  "capacity",
] as const;
export type WorkWaitKind = (typeof workWaitKinds)[number];

export type WorkRunKey = {
  work: { runtime: string; id: string };
  attempt: number;
};
/** Mirrors the engine's externally tagged `WaitTarget`. */
export type WorkWaitTarget =
  | { run: WorkRunKey }
  | { process: string }
  | "user"
  | "timer";
export type WorkWaitEdge = {
  from: WorkRunKey;
  to: WorkWaitTarget;
  kind: WorkWaitKind;
  group?: number;
  detail: string;
};
export type WorkWaitNode = {
  run: WorkRunKey;
  blocked: boolean;
  waiting_on_external: boolean;
  version: number;
};
export type WorkDeadlock = {
  participants: WorkRunKey[];
  cycle: WorkWaitEdge[];
  closing_edge: WorkWaitEdge;
  attempts: number;
};
/** Who waits on whom, restricted by the engine to runs the caller may see. */
export type WorkWaitGraph = {
  nodes: WorkWaitNode[];
  edges: WorkWaitEdge[];
  withheld_nodes: number;
  incomplete?: string;
  deadlock?: WorkDeadlock;
};
export type WorkWaitInspection = { graph: WorkWaitGraph; page: WorkPage };

function isRunKey(value: unknown): value is WorkRunKey {
  return (
    object(value) &&
    object(value.work) &&
    typeof value.work.runtime === "string" &&
    typeof value.work.id === "string" &&
    integer(value.attempt)
  );
}

function isWaitTarget(value: unknown): value is WorkWaitTarget {
  if (value === "user" || value === "timer") return true;
  if (!object(value)) return false;
  const keys = Object.keys(value);
  if (keys.length !== 1) return false;
  if (keys[0] === "run") return isRunKey(value.run);
  return keys[0] === "process" && typeof value.process === "string";
}

function isWaitEdge(value: unknown): value is WorkWaitEdge {
  return (
    object(value) &&
    isRunKey(value.from) &&
    isWaitTarget(value.to) &&
    workWaitKinds.some((kind) => kind === value.kind) &&
    (value.group === undefined || integer(value.group)) &&
    typeof value.detail === "string"
  );
}

function isWaitNode(value: unknown): value is WorkWaitNode {
  return (
    object(value) &&
    isRunKey(value.run) &&
    typeof value.blocked === "boolean" &&
    typeof value.waiting_on_external === "boolean" &&
    integer(value.version)
  );
}

function isDeadlock(value: unknown): value is WorkDeadlock {
  return (
    object(value) &&
    Array.isArray(value.participants) &&
    value.participants.every(isRunKey) &&
    Array.isArray(value.cycle) &&
    value.cycle.every(isWaitEdge) &&
    isWaitEdge(value.closing_edge) &&
    integer(value.attempts)
  );
}

function isWaitGraph(value: unknown): value is WorkWaitGraph {
  return (
    object(value) &&
    Array.isArray(value.nodes) &&
    value.nodes.every(isWaitNode) &&
    Array.isArray(value.edges) &&
    value.edges.every(isWaitEdge) &&
    integer(value.withheld_nodes) &&
    (value.incomplete === undefined || typeof value.incomplete === "string") &&
    (value.deadlock === undefined || isDeadlock(value.deadlock))
  );
}

/**
 * Decode the `work-wait` inspection of `work.overview`. The graph is required:
 * a wait-graph answer without one would read as "nobody waits on anybody".
 */
export function parseWorkWaitInspection(
  value: unknown,
): WorkWaitInspection | null {
  if (!object(value) || !object(value.selector)) return null;
  if (value.selector.kind !== "wait_graph") return null;
  if (!isWaitGraph(value.wait_graph)) return null;
  const page = parseWorkPage(value);
  if (!page) return null;
  return { graph: value.wait_graph, page };
}

export function runKeyText(run: WorkRunKey): string {
  return `${workKeyText(run.work)}#${run.attempt}`;
}
