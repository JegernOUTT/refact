import { accountScopedTopics } from "./account";

export const MAX_TOPICS = 128;
export const MAX_CONTROL_BYTES = 32 * 1024;
export const MAX_RECORD_BYTES = 256 * 1024;
export const HEARTBEAT_DEADLINE_MS = 45_000;
export const MAX_SNAPSHOT_BYTES = 64 * 1024 * 1024;
export const MAX_CREDITS = 4;
export const MAX_ACK_BYTES = 4 * 1024;

const scopes = {
  "engine.identity": "project",
  "worker.health": "project",
  "workspace.roots": "project",
  "workspace.indexing": "project",
  "catalog.caps": "project",
  "catalog.modes": "project",
  "catalog.models": "project",
  "catalog.tools": "project",
  "catalog.commands": "project",
  "catalog.hooks": "project",
  "catalog.customization": "project",
  "settings.defaults": "project",
  "settings.project-defaults": "project",
  "settings.project-configs": "project",
  "settings.project-information": "project",
  "settings.indexing": "project",
  "settings.skills": "project",
  "settings.coordination": "project",
  "settings.browser": "project",
  "settings.web-search": "project",
  "settings.privacy-policy": "project",
  "settings.privacy-status": "project",
  "settings.trajectory": "project",
  "setup.status": "project",
  "provider.catalog": "project",
  "provider.readiness": "project",
  "provider.quota": "project",
  "provider.account": "project",
  "provider.oauth": "project",
  "chat.thread": "chat",
  "chat.settings": "chat",
  "chat.submission": "chat",
  "chat.persistence": "chat",
  "chat.skills": "chat",
  "chat.collaboration": "chat",
  "history.list": "project",
  "chat.activity": "project",
  notifications: "project",
  "agents.status": "project",
  "tasks.list": "project",
  "task.detail": "resource",
  "task.board": "resource",
  "daemon.identity": "daemon",
  "daemon.projects": "daemon",
  "daemon.workers": "daemon",
  "daemon.events": "daemon",
  "daemon.logs": "daemon",
  "daemon.update": "daemon",
  "daemon.runtime": "daemon",
  "daemon.scheduler": "daemon",
  "daemon.settings": "daemon",
  "daemon.live_chats": "daemon",
  "mcp.status": "project",
  "mcp.oauth": "resource",
  "mcp.interactions": "project",
  "integrations.catalog": "project",
  "task.documents": "resource",
  "task.memories": "resource",
  "task.goal": "resource",
  "jobs.status": "chat_resource",
  "exec.list": "project",
  "exec.process": "resource",
  "python.workspace": "project",
  "apps.catalog": "project",
  "apps.views": "project",
  "work.overview": "project",
  "work.causal": "project",
  attention: "project",
  "workspace.files": "project",
  "workspace.git": "project",
  "workspace.worktrees": "project",
  "workspace.organization": "project",
  "codeintel.status": "project",
  "scheduler.automation": "project",
  "scheduler.cron": "project",
  "metrics.overview": "project",
  "review.status": "resource",
  "review.deliveries": "resource",
  "buddy.state": "project",
  "buddy.work": "project",
  "buddy.attention": "project",
  "buddy.decisions": "project",
  "buddy.approvals": "project",
  "buddy.supervision": "project",
  "buddy.editorial": "project",
  "buddy.operator": "project",
  "voice.status": "project",
  "voice.transcript": "resource",
  "browser.status": "project",
  "browser.frame": "resource",
  "browser.selection": "resource",
  "provider.oauth-attempt": "resource",
  "project.logs": "project",
} as const;

export type Topic = keyof typeof scopes;
export type ChatPersistence = {
  incarnation: string;
  live_version: number;
  saved_version: number | null;
  pending_since: number | null;
} & (
  | { status: "pending" | "saved" }
  | { status: "failed"; reason: ChatPersistenceFailure }
);
const persistenceFailures = [
  "source_conflict",
  "source_busy",
  "storage_unavailable",
  "encode",
  "durability_uncertain",
  "owner_unavailable",
] as const;
type ChatPersistenceFailure = (typeof persistenceFailures)[number];

const chatSelectableTopics: ReadonlySet<Topic> = new Set<Topic>([
  "apps.views",
  "work.overview",
  "work.causal",
  "metrics.overview",
]);
export type Scope =
  | { kind: "daemon" }
  | ({ kind: "project"; project_id: string } & ScopeSelectors);
export type ScopeSelectors = {
  chat_id?: string;
  resource_id?: string;
  variant?: string;
};
export type TopicKey = { topic: Topic; scope: Scope };
export type Cursor = { epoch: string; seq: string };
export type Interest = TopicKey & { cursor?: Cursor; credits?: number };
export type FrameAck = TopicKey & { connection_id: string; seq: string };
export const supportsCredits = (topic: Topic) => topic === "browser.frame";
export type ControlRequest = {
  connection_id: string;
  request_id: number;
  replace?: Interest[];
  reset?: TopicKey[];
};
export type Ack = { request_id: number; subscription_revision: number };
export type Identity =
  | {
      kind: "daemon";
      instance_id: string;
      launch_nonce?: string;
      project_id?: string;
    }
  | { kind: "worker"; instance_id: string; project_id: string };
export type Hello = {
  connection_id: string;
  identity: Identity;
  heartbeat_interval_ms: 15000;
  heartbeat_deadline_ms: 45000;
};
const errorCodes = [
  "unauthorized",
  "unsupported_topic",
  "invalid_scope",
  "invalid_control",
  "stale_request",
  "not_found",
  "unavailable",
  "slow_consumer",
  "revoked",
  "shutdown",
] as const;
export type ErrorCode = (typeof errorCodes)[number];
export type TopicError = TopicKey & { code: ErrorCode; request_id?: number };

type BusMessage<T extends string, P> = {
  v: 1;
  topic: "_bus";
  type: T;
  payload: P;
};
export type ControlFrame =
  | BusMessage<"hello", Hello>
  | BusMessage<"heartbeat", object>
  | BusMessage<"subscription_ack", Ack>
  | BusMessage<"topic_error", TopicError>
  | BusMessage<"closing", { code: ErrorCode }>;
type RecordOf<T extends string, P> = TopicKey &
  Cursor & { v: 1; subscription_revision: number; type: T; payload: P };
export type ProjectionFrame = RecordOf<
  "snapshot" | "delta" | "unavailable",
  unknown
>;
export type DataEnvelope =
  | ProjectionFrame
  | RecordOf<"gap", { reason: string }>
  | RecordOf<
      "snapshot_begin",
      { encoding: "base64-json"; byte_length: number; chunk_count: number }
    >
  | RecordOf<"snapshot_chunk", { index: number; data: string }>
  | RecordOf<"snapshot_end", { chunk_count: number }>;
export type BusFrame = ControlFrame | DataEnvelope;

export class BusProtocolError extends Error {
  constructor(
    message: string,
    readonly terminal = false,
  ) {
    super(message);
  }
}

function record(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}
const hasOwn = (value: object, key: PropertyKey) =>
  Object.prototype.hasOwnProperty.call(value, key);
function keys(
  value: Record<string, unknown>,
  required: string[],
  optional: string[] = [],
): boolean {
  return (
    required.every((key) => hasOwn(value, key)) &&
    Object.keys(value).every(
      (key) => required.includes(key) || optional.includes(key),
    )
  );
}
function text(value: unknown): value is string {
  return typeof value === "string" && value.length > 0;
}
function integer(
  value: unknown,
  min = 1,
  max = Number.MAX_SAFE_INTEGER,
): value is number {
  return (
    typeof value === "number" &&
    Number.isSafeInteger(value) &&
    value >= min &&
    value <= max
  );
}
function errorCode(value: unknown): value is ErrorCode {
  return errorCodes.some((code) => code === value);
}
export function isChatPersistence(value: unknown): value is ChatPersistence {
  if (!record(value)) return false;
  const { incarnation, live_version, saved_version, pending_since, status } =
    value;
  const required = [
    "incarnation",
    "live_version",
    "saved_version",
    "pending_since",
    "status",
  ];
  if (
    !text(incarnation) ||
    !integer(live_version, 0) ||
    (saved_version !== null && !integer(saved_version, 0, live_version)) ||
    (pending_since !== null && !integer(pending_since, 0))
  )
    return false;
  if (status === "saved")
    return (
      keys(value, required) &&
      saved_version === live_version &&
      pending_since === null
    );
  if (saved_version === live_version || pending_since === null) return false;
  if (status === "pending") return keys(value, required);
  return (
    status === "failed" &&
    keys(value, [...required, "reason"]) &&
    persistenceFailures.some((reason) => value.reason === reason)
  );
}
// An invalidation only: no content, actors or inbox recipients ever cross the bus.
export type ChatCollaborationSignal = {
  revision: number | null;
  presence: number;
};
export function isChatCollaborationSignal(
  value: unknown,
): value is ChatCollaborationSignal {
  return (
    record(value) &&
    keys(value, ["revision", "presence"]) &&
    (value.revision === null || integer(value.revision, 0)) &&
    integer(value.presence, 0)
  );
}
export function isTopic(value: unknown): value is Topic {
  return typeof value === "string" && hasOwn(scopes, value);
}
function seq(value: unknown): value is string {
  return (
    typeof value === "string" &&
    /^(0|[1-9][0-9]{0,19})$/.test(value) &&
    (value.length < 20 || value <= "18446744073709551615")
  );
}
export function scopeMatchesTopic(
  topic: Topic,
  value: unknown,
): value is Scope {
  if (!record(value)) return false;
  const kind = scopes[topic];
  if (kind === "daemon")
    return value.kind === "daemon" && keys(value, ["kind"]);
  const required = ["kind", "project_id"];
  if (accountScopedTopics.has(topic)) {
    const optional = ["resource_id"];
    if (topic === "agents.status") optional.push("chat_id");
    if (
      topic === "history.list" ||
      topic === "workspace.files" ||
      topic === "workspace.git" ||
      topic === "codeintel.status"
    )
      optional.push("variant");
    return (
      value.kind === "project" &&
      keys(value, required, optional) &&
      text(value.project_id) &&
      optional.every((key) => !hasOwn(value, key) || text(value[key]))
    );
  }
  if (topic === "python.workspace")
    return (
      value.kind === "project" &&
      keys(value, [...required, "chat_id"]) &&
      text(value.project_id) &&
      text(value.chat_id)
    );
  if (chatSelectableTopics.has(topic))
    return (
      value.kind === "project" &&
      keys(value, required, ["chat_id", "variant"]) &&
      text(value.project_id) &&
      (!hasOwn(value, "chat_id") || text(value.chat_id)) &&
      (!hasOwn(value, "variant") || text(value.variant))
    );
  if (topic === "exec.list" || topic === "exec.process")
    return (
      value.kind === "project" &&
      keys(
        value,
        topic === "exec.list"
          ? required
          : [...required, "resource_id", "variant"],
        ["chat_id"],
      ) &&
      text(value.project_id) &&
      (!hasOwn(value, "chat_id") || text(value.chat_id)) &&
      (topic === "exec.list" ||
        (text(value.resource_id) &&
          (value.variant === "raw" || value.variant === "transcript")))
    );
  if (kind === "chat" || kind === "chat_resource") required.push("chat_id");
  if (kind === "resource" || kind === "chat_resource")
    required.push("resource_id");
  return (
    value.kind === "project" &&
    keys(value, required, ["variant"]) &&
    required.slice(1).every((key) => text(value[key])) &&
    (!hasOwn(value, "variant") || text(value.variant))
  );
}
export function topicKeyId({ topic, scope }: TopicKey): string {
  return JSON.stringify(
    scope.kind === "daemon"
      ? [topic]
      : [
          topic,
          scope.project_id,
          scope.chat_id ?? "",
          scope.resource_id ?? "",
          scope.variant ?? "",
        ],
  );
}

export function isAck(value: unknown): value is Ack {
  return (
    record(value) &&
    keys(value, ["request_id", "subscription_revision"]) &&
    integer(value.request_id) &&
    integer(value.subscription_revision)
  );
}

function isIdentity(value: unknown): boolean {
  if (!record(value) || !text(value.instance_id)) return false;
  if (value.kind === "daemon")
    return (
      keys(value, ["kind", "instance_id"], ["launch_nonce", "project_id"]) &&
      (!hasOwn(value, "launch_nonce") || text(value.launch_nonce)) &&
      (!hasOwn(value, "project_id") || text(value.project_id))
    );
  return (
    value.kind === "worker" &&
    keys(value, ["kind", "instance_id", "project_id"]) &&
    text(value.project_id)
  );
}
function validControl(type: unknown, payload: unknown): boolean {
  if (!record(payload)) return false;
  switch (type) {
    case "hello":
      return (
        keys(payload, [
          "connection_id",
          "identity",
          "heartbeat_interval_ms",
          "heartbeat_deadline_ms",
        ]) &&
        text(payload.connection_id) &&
        isIdentity(payload.identity) &&
        payload.heartbeat_interval_ms === 15000 &&
        payload.heartbeat_deadline_ms === HEARTBEAT_DEADLINE_MS
      );
    case "heartbeat":
      return keys(payload, []);
    case "subscription_ack":
      return isAck(payload);
    case "topic_error":
      return (
        keys(payload, ["topic", "scope", "code"], ["request_id"]) &&
        isTopic(payload.topic) &&
        scopeMatchesTopic(payload.topic, payload.scope) &&
        errorCode(payload.code) &&
        (!hasOwn(payload, "request_id") || integer(payload.request_id))
      );
    case "closing":
      return keys(payload, ["code"]) && errorCode(payload.code);
    default:
      return false;
  }
}
function validData(type: unknown, payload: unknown): boolean {
  switch (type) {
    case "snapshot":
    case "delta":
      return true;
    default:
      break;
  }
  if (!record(payload)) return false;
  switch (type) {
    case "snapshot_begin":
      return (
        keys(payload, ["encoding", "byte_length", "chunk_count"]) &&
        payload.encoding === "base64-json" &&
        integer(payload.byte_length, 1, MAX_SNAPSHOT_BYTES) &&
        integer(payload.chunk_count, 1, 8192)
      );
    case "snapshot_chunk":
      return (
        keys(payload, ["index", "data"]) &&
        integer(payload.index, 0, 8191) &&
        text(payload.data) &&
        payload.data.length <= MAX_RECORD_BYTES &&
        payload.data.length % 4 === 0 &&
        /^[a-zA-Z0-9+/]+={0,2}$/.test(payload.data)
      );
    case "snapshot_end":
      return (
        keys(payload, ["chunk_count"]) && integer(payload.chunk_count, 1, 8192)
      );
    case "unavailable":
      return keys(payload, ["code"]) && errorCode(payload.code);
    case "gap":
      return (
        keys(payload, ["reason"]) &&
        [
          "replay_expired",
          "epoch_changed",
          "source_lag",
          "retention_boundary",
        ].some((x) => x === payload.reason)
      );
    default:
      return false;
  }
}

export function parseBusFrame(value: unknown): BusFrame {
  if (!record(value)) throw new BusProtocolError("Invalid event bus frame");
  if (typeof value.v === "number" && value.v !== 1)
    throw new BusProtocolError("Unsupported event bus protocol version", true);
  if (value.v === 1) {
    if (value.topic === "_bus") {
      if (
        keys(value, ["v", "topic", "type", "payload"]) &&
        validControl(value.type, value.payload)
      )
        return value as ControlFrame;
    } else if (
      keys(value, [
        "v",
        "topic",
        "scope",
        "epoch",
        "seq",
        "subscription_revision",
        "type",
        "payload",
      ]) &&
      isTopic(value.topic) &&
      scopeMatchesTopic(value.topic, value.scope) &&
      text(value.epoch) &&
      seq(value.seq) &&
      integer(value.subscription_revision) &&
      validData(value.type, value.payload) &&
      (value.topic !== "chat.persistence" ||
        (value.type !== "snapshot" && value.type !== "delta") ||
        isChatPersistence(value.payload)) &&
      (value.topic !== "chat.collaboration" ||
        (value.type !== "snapshot" && value.type !== "delta") ||
        isChatCollaborationSignal(value.payload))
    )
      return value as DataEnvelope;
  }
  throw new BusProtocolError("Invalid event bus frame");
}

export function encodeControl(value: ControlRequest): string {
  const { replace, reset } = value;
  if (
    !text(value.connection_id) ||
    !integer(value.request_id) ||
    (replace === undefined && reset === undefined) ||
    (replace?.length ?? 0) > MAX_TOPICS ||
    (reset?.length ?? 0) > MAX_TOPICS
  )
    throw new BusProtocolError("Invalid event bus control", true);
  const replaceIds = new Set<string>();
  const resetIds = new Set<string>();
  for (const interest of replace ?? []) {
    const { cursor, credits } = interest;
    const invalidCursor =
      cursor === undefined ? false : !text(cursor.epoch) || !seq(cursor.seq);
    const invalidCredits =
      credits !== undefined &&
      (!supportsCredits(interest.topic) || !integer(credits, 1, MAX_CREDITS));
    if (
      !scopeMatchesTopic(interest.topic, interest.scope) ||
      invalidCursor ||
      invalidCredits ||
      replaceIds.has(topicKeyId(interest))
    )
      throw new BusProtocolError("Invalid event bus interest", true);
    replaceIds.add(topicKeyId(interest));
  }
  for (const interest of reset ?? []) {
    if (
      !scopeMatchesTopic(interest.topic, interest.scope) ||
      resetIds.has(topicKeyId(interest))
    )
      throw new BusProtocolError("Invalid event bus reset", true);
    resetIds.add(topicKeyId(interest));
  }
  const body = JSON.stringify(value);
  if (new TextEncoder().encode(body).byteLength > MAX_CONTROL_BYTES)
    throw new BusProtocolError("Event bus control exceeds limit", true);
  return body;
}

export function encodeFrameAck(value: FrameAck): string {
  if (
    !text(value.connection_id) ||
    !supportsCredits(value.topic) ||
    !scopeMatchesTopic(value.topic, value.scope) ||
    !seq(value.seq)
  )
    throw new BusProtocolError("Invalid event bus frame ack");
  const body = JSON.stringify({
    connection_id: value.connection_id,
    topic: value.topic,
    scope: value.scope,
    seq: value.seq,
  });
  if (new TextEncoder().encode(body).byteLength > MAX_ACK_BYTES)
    throw new BusProtocolError("Event bus frame ack exceeds limit");
  return body;
}
