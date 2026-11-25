import type { RootState } from "../../../app/store";
import {
  parseOperatorStatus,
  parseOperatorWorkPage,
  type OperatorStatus,
} from "../../../services/refact/buddyOperator";
import { topicKeyId } from "../../../services/refact/eventBus/protocol";
import { isRecord } from "../../../utils/isRecord";
import { BuddyPayloadError, parseBuddySnapshotEnvelope } from "./envelope";
import { useBuddyProjection } from "./useBuddyProjection";

type OperatorHome = {
  needs_you: ReturnType<typeof parseOperatorWorkPage>;
  delivered: ReturnType<typeof parseOperatorWorkPage>;
};

type OperatorChange = { work_id: string | null; change_seq: number };

export type BuddyOperatorBody = {
  status: OperatorStatus;
  home: OperatorHome | null;
  home_failed: boolean;
  change_seq: number | undefined;
  changes_floor: number | undefined;
  recent_changes: OperatorChange[];
};

function parseChangeSequence(value: unknown): number {
  if (typeof value !== "number" || !Number.isSafeInteger(value) || value < 0)
    throw new BuddyPayloadError("Invalid operator change sequence");
  return value;
}

export function parseBuddyOperatorBody(
  body: Record<string, unknown>,
): BuddyOperatorBody {
  const status = parseOperatorStatus(body.status);
  const { home, home_failed, change_seq, changes_floor, recent_changes } = body;
  let panels: OperatorHome | null = null;
  if (home !== undefined && home !== null) {
    if (!isRecord(home))
      throw new BuddyPayloadError("Invalid operator Home panels");
    panels = {
      needs_you: parseOperatorWorkPage(home.needs_you),
      delivered: parseOperatorWorkPage(home.delivered),
    };
  }
  if (home_failed !== undefined && typeof home_failed !== "boolean")
    throw new BuddyPayloadError("Invalid operator Home error flag");
  if (
    recent_changes !== undefined &&
    (!Array.isArray(recent_changes) || recent_changes.length > 64)
  )
    throw new BuddyPayloadError("Invalid operator change journal");
  return {
    status,
    home: panels,
    home_failed: home_failed ?? false,
    change_seq:
      change_seq === undefined ? undefined : parseChangeSequence(change_seq),
    changes_floor:
      changes_floor === undefined
        ? undefined
        : parseChangeSequence(changes_floor),
    recent_changes: (recent_changes ?? []).map((entry: unknown) => {
      if (
        !isRecord(entry) ||
        (entry.work_id !== null &&
          (typeof entry.work_id !== "string" || !entry.work_id.trim()))
      )
        throw new BuddyPayloadError("Invalid operator work change");
      return {
        work_id: entry.work_id,
        change_seq: parseChangeSequence(entry.change_seq),
      };
    }),
  };
}

export function useBuddyOperatorHome(skip = false) {
  const projection = useBuddyProjection(
    "buddy.operator",
    parseBuddyOperatorBody,
    skip,
  );
  return {
    home: projection.currentData?.body.home,
    homeFailed: projection.currentData?.body.home_failed,
    error: projection.error,
    isFetching: projection.isFetching,
    refetch: projection.refetch,
  };
}

export function useBuddyOperatorStatus() {
  const projection = useBuddyProjection(
    "buddy.operator",
    parseBuddyOperatorBody,
  );
  return {
    currentData: projection.currentData?.body.status,
    error: projection.error,
    isFetching: projection.isFetching,
    isLoading: projection.isLoading,
    refetch: projection.refetch,
  };
}

export type RetainedOperatorStatus =
  | { status: OperatorStatus; failed: false }
  | { status: undefined; failed: boolean };

export function selectBuddyOperatorStatus(
  state: RootState,
): RetainedOperatorStatus {
  const identity = state.eventBus.identity;
  if (!identity?.project_id) return { status: undefined, failed: false };
  const retained =
    state.eventBus.byKey[
      topicKeyId({
        topic: "buddy.operator",
        scope: { kind: "project", project_id: identity.project_id },
      })
    ];
  if (retained?.error) return { status: undefined, failed: true };
  const payload: unknown = retained?.frame?.payload;
  if (!isRecord(payload)) return { status: undefined, failed: false };
  try {
    return {
      status: parseBuddySnapshotEnvelope(payload, parseBuddyOperatorBody).body
        .status,
      failed: false,
    };
  } catch {
    return { status: undefined, failed: true };
  }
}
