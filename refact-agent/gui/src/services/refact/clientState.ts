import { isRecord } from "../../utils/isRecord";
import type { ChatModeInfo, ChatModesMetadata } from "./chatModes";
import type { CapsModelSnapshot } from "./caps";
import {
  isCodeGraphState,
  type CodeGraphCounts,
  type CodeGraphState,
} from "./types";

const fileIndexStates = ["cold", "building", "ready", "degraded"] as const;
const walkOutcomes = [
  "complete",
  "cap_limited",
  "walk_error",
  "invalidated",
  "watcher_drops",
  "shutdown",
] as const;
const incompleteReasons = [
  "never_built",
  "building",
  "changed_since_walk",
  ...walkOutcomes.filter((outcome) => outcome !== "complete"),
] as const;

export type FileIndexStatus = {
  state: (typeof fileIndexStates)[number];
  entries: number;
  hard_linked_identities: number;
  bytes: number;
  cap_bytes: number;
  scanned: number;
  skipped_over_cap: number;
  complete: boolean;
  started_at_ms: number;
  finished_at_ms: number;
  last_walk_outcome: (typeof walkOutcomes)[number] | null;
  incomplete_reason: (typeof incompleteReasons)[number] | null;
  last_walk_duration_ms: number;
  consecutive_incomplete_walks: number;
  walk_running: boolean;
  rebuild_pending: boolean;
  next_walk_not_before_ms: number;
};

export type IndexingStatus = {
  state: CodeGraphState;
  counts: CodeGraphCounts | null;
  queued: number;
  cross_file_edges: number | null;
  cross_file_ready: boolean;
  throughput_files_per_min: number;
  eta_seconds: number | null;
  parse_failures: number | null;
  parse_failure_note?: string | null;
  file_index?: FileIndexStatus | null;
};

export type SectionFeed<T> =
  | { status: "connecting" }
  | { status: "unavailable"; reason?: string }
  | { status: "ready"; data: T };

export type IndexingFeed = SectionFeed<IndexingStatus> & { epoch?: string };

export type CapsFeed =
  | { status: "connecting" }
  | { status: "ready"; data: CapsModelSnapshot }
  | { status: "unavailable"; reason: string; authError?: boolean };

export type ClientStateFeed = {
  indexing: IndexingFeed;
  modes: SectionFeed<ChatModesMetadata>;
  caps: CapsFeed;
};

function isCount(value: unknown): value is number {
  return typeof value === "number" && Number.isInteger(value) && value >= 0;
}

function isFileIndexStatus(value: unknown): value is FileIndexStatus {
  if (!isRecord(value)) return false;
  return (
    fileIndexStates.some((state) => state === value.state) &&
    [
      value.entries,
      value.hard_linked_identities,
      value.bytes,
      value.cap_bytes,
      value.scanned,
      value.skipped_over_cap,
      value.started_at_ms,
      value.finished_at_ms,
      value.last_walk_duration_ms,
      value.consecutive_incomplete_walks,
      value.next_walk_not_before_ms,
    ].every(isCount) &&
    typeof value.complete === "boolean" &&
    typeof value.walk_running === "boolean" &&
    typeof value.rebuild_pending === "boolean" &&
    (value.last_walk_outcome === null ||
      walkOutcomes.some((outcome) => outcome === value.last_walk_outcome)) &&
    (value.incomplete_reason === null ||
      incompleteReasons.some((reason) => reason === value.incomplete_reason))
  );
}

export function isIndexingStatus(value: unknown): value is IndexingStatus {
  if (!isRecord(value) || !isCodeGraphState(value.state)) return false;
  const {
    counts,
    queued,
    cross_file_edges,
    cross_file_ready,
    throughput_files_per_min,
    eta_seconds,
    parse_failures,
    parse_failure_note,
    file_index,
  } = value;
  return (
    (counts === null ||
      (isRecord(counts) &&
        isCount(counts.nodes) &&
        isCount(counts.edges) &&
        isCount(counts.files) &&
        isCount(counts.fts_docs))) &&
    isCount(queued) &&
    (cross_file_edges === null || isCount(cross_file_edges)) &&
    typeof cross_file_ready === "boolean" &&
    typeof throughput_files_per_min === "number" &&
    Number.isFinite(throughput_files_per_min) &&
    (eta_seconds === null || isCount(eta_seconds)) &&
    (parse_failures === null || isCount(parse_failures)) &&
    (parse_failure_note == null || typeof parse_failure_note === "string") &&
    (file_index == null || isFileIndexStatus(file_index))
  );
}

function isChatModeInfo(value: unknown): value is ChatModeInfo {
  if (!isRecord(value)) return false;
  const { thread_defaults, ui } = value;
  return (
    typeof value.id === "string" &&
    typeof value.title === "string" &&
    typeof value.description === "string" &&
    isCount(value.tools_count) &&
    isRecord(thread_defaults) &&
    typeof thread_defaults.include_project_info === "boolean" &&
    typeof thread_defaults.auto_approve_editing_tools === "boolean" &&
    typeof thread_defaults.auto_approve_dangerous_commands === "boolean" &&
    isRecord(ui) &&
    Number.isInteger(ui.order) &&
    Array.isArray(ui.tags) &&
    ui.tags.every((tag) => typeof tag === "string")
  );
}

export function isChatModesMetadata(
  value: unknown,
): value is ChatModesMetadata {
  return (
    isRecord(value) &&
    Array.isArray(value.modes) &&
    value.modes.every(isChatModeInfo)
  );
}

export function readMetadataSection(
  payload: unknown,
  section: keyof ClientStateFeed,
): unknown {
  if (!isRecord(payload) || payload.schema_version !== 1) return undefined;
  if (isRecord(payload.sections)) return payload.sections[section];
  return payload.section === section ? payload.value : undefined;
}
