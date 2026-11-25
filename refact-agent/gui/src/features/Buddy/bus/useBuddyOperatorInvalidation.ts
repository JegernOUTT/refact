import { useRef } from "react";
import { useAppDispatch } from "../../../hooks";
import {
  buddyOperatorApi,
  buddyOperatorWorkTag,
} from "../../../services/refact/buddyOperator";
import { useBusTopic } from "../../../services/refact/eventBus/store";
import { parseBuddySnapshotEnvelope } from "./envelope";
import {
  parseBuddyOperatorBody,
  type BuddyOperatorBody,
} from "./operatorStatus";

export function useBuddyOperatorInvalidation(ready: boolean): void {
  const dispatch = useAppDispatch();
  const last = useRef<{ key: string; seq: number }>();
  useBusTopic(ready ? { topic: "buddy.operator" } : undefined, (frame) => {
    if (!ready || frame.type !== "snapshot" || frame.scope.kind !== "project")
      return;
    let body: BuddyOperatorBody;
    try {
      body = parseBuddySnapshotEnvelope(
        frame.payload,
        parseBuddyOperatorBody,
      ).body;
    } catch {
      return;
    }
    const { status, change_seq: seq, changes_floor, recent_changes } = body;
    if (seq === undefined) return;
    const { project, worker } = status;
    const key = JSON.stringify([
      frame.scope.project_id,
      frame.epoch,
      project?.project_id ?? frame.scope.project_id,
      project?.canonical_root,
      worker?.worker_id,
      worker?.engine_instance_id,
      worker?.epoch,
    ]);
    const previous = last.current;
    last.current = { key, seq };
    if (!previous || (key === previous.key && seq === previous.seq)) return;
    const ids = new Set(
      recent_changes
        .filter((entry) => entry.change_seq > previous.seq)
        .map((entry) => entry.work_id),
    );
    if (
      key !== previous.key ||
      seq < previous.seq ||
      (changes_floor !== undefined && previous.seq < changes_floor) ||
      ids.has(null)
    ) {
      dispatch(buddyOperatorApi.util.invalidateTags(["BuddyOperatorWork"]));
    } else {
      dispatch(
        buddyOperatorApi.util.invalidateTags([
          buddyOperatorWorkTag("LIST"),
          ...Array.from(ids)
            .filter((id): id is string => id !== null)
            .map(buddyOperatorWorkTag),
        ]),
      );
    }
  });
}
