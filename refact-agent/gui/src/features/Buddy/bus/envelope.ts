import { isRecord } from "../../../utils/isRecord";

export type BuddyTopic =
  | "buddy.state"
  | "buddy.work"
  | "buddy.attention"
  | "buddy.decisions"
  | "buddy.approvals"
  | "buddy.supervision"
  | "buddy.editorial"
  | "buddy.operator";

export type BuddySnapshotEnvelope<T> = {
  schema_version: 1;
  revision: number;
  body: T;
};

export type BuddyDeltaEnvelope<T> = {
  schema_version: 1;
  revision: number;
  event: T;
};

export class BuddyPayloadError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "BuddyPayloadError";
  }
}

function envelopeHeader(value: unknown): Record<string, unknown> {
  if (
    !isRecord(value) ||
    value.schema_version !== 1 ||
    typeof value.revision !== "number" ||
    !Number.isSafeInteger(value.revision) ||
    value.revision < 1
  )
    throw new BuddyPayloadError("Unsupported Buddy payload envelope");
  return value;
}

export function parseBuddySnapshotEnvelope<T>(
  value: unknown,
  parseBody: (body: Record<string, unknown>) => T,
): BuddySnapshotEnvelope<T> {
  const record = envelopeHeader(value);
  const { schema_version: _schema, revision, ...rest } = record;
  return {
    schema_version: 1,
    revision: Number(revision),
    body: parseBody(rest),
  };
}

export function parseBuddyDeltaEnvelope<T>(
  value: unknown,
  parseEvent: (event: unknown) => T,
): BuddyDeltaEnvelope<T> {
  const record = envelopeHeader(value);
  if (!("event" in record))
    throw new BuddyPayloadError("Buddy delta has no event");
  return {
    schema_version: 1,
    revision: Number(record.revision),
    event: parseEvent(record.event),
  };
}
