/* eslint-disable @typescript-eslint/naming-convention */
import { StringDecoder } from "string_decoder";

export const BUS_VERSION = 1;
export const MAX_TOPICS = 128;
export const MAX_CONTROL_BYTES = 32 * 1024;
export const MAX_RECORD_BYTES = 256 * 1024 + 4096;
export const MAX_SNAPSHOT_BYTES = 64 * 1024 * 1024;
export const MAX_SSE_EVENT_BYTES = 512 * 1024;
export const BUS_STREAM_PATH = "v1/event-bus";
export const BUS_CONTROL_PATH = "v1/event-bus/control";
export const DAEMON_BUS_STREAM_PATH = "daemon/v1/event-bus";
export const DAEMON_BUS_CONTROL_PATH = "daemon/v1/event-bus/control";

export const TOPIC_ENGINE_IDENTITY = "engine.identity";
export const TOPIC_WORKER_HEALTH = "worker.health";
export const TOPIC_WORKSPACE_INDEXING = "workspace.indexing";
export const TOPIC_CATALOG_CAPS = "catalog.caps";
export const TOPIC_CATALOG_CUSTOMIZATION = "catalog.customization";
export const TOPIC_DAEMON_IDENTITY = "daemon.identity";

export type ProjectScope = {
    kind: "project";
    project_id: string;
    chat_id?: string;
    resource_id?: string;
    variant?: string;
};
export type DaemonScope = { kind: "daemon" };
export type Scope = DaemonScope | ProjectScope;
export type TopicKey = { topic: string; scope: Scope };
export type Cursor = { epoch: string; seq: string };
export type Interest = TopicKey & { cursor?: Cursor };

export type DataType = "snapshot" | "snapshot_begin" | "snapshot_chunk" | "snapshot_end" | "delta" | "unavailable" | "gap";
export type ErrorCode =
    | "unauthorized" | "unsupported_topic" | "invalid_scope" | "invalid_control" | "stale_request"
    | "not_found" | "unavailable" | "slow_consumer" | "revoked" | "shutdown";

export type DataEnvelope = {
    v: 1;
    topic: string;
    scope: Scope;
    epoch: string;
    seq: string;
    subscription_revision: number;
    type: DataType;
    payload: unknown;
};

export type Identity =
    | { kind: "daemon"; instance_id: string; project_id?: string; launch_nonce?: string }
    | { kind: "worker"; instance_id: string; project_id: string };

export type Hello = {
    connection_id: string;
    identity: Identity;
    heartbeat_interval_ms: number;
    heartbeat_deadline_ms: number;
};

export type SubscriptionAck = { request_id: number; subscription_revision: number };
export type TopicError = { topic: string; scope: Scope; code: ErrorCode; request_id?: number };

export type ControlRecord =
    | { v: 1; topic: "_bus"; type: "hello"; payload: Hello }
    | { v: 1; topic: "_bus"; type: "heartbeat"; payload: Record<string, never> }
    | { v: 1; topic: "_bus"; type: "subscription_ack"; payload: SubscriptionAck }
    | { v: 1; topic: "_bus"; type: "topic_error"; payload: TopicError }
    | { v: 1; topic: "_bus"; type: "closing"; payload: { code: ErrorCode } };

export type WireRecord = DataEnvelope | ControlRecord;
export type HelloRecord = Extract<ControlRecord, { type: "hello" }>;

export type ControlRequest = {
    connection_id: string;
    request_id: number;
    replace?: Interest[];
    reset?: TopicKey[];
};

export class BusProtocolError extends Error {
    constructor(message: string) {
        super(message);
        this.name = "BusProtocolError";
    }
}

const DATA_TYPES: ReadonlySet<string> = new Set([
    "snapshot", "snapshot_begin", "snapshot_chunk", "snapshot_end", "delta", "unavailable", "gap",
]);
const ERROR_CODES: ReadonlySet<string> = new Set([
    "unauthorized", "unsupported_topic", "invalid_scope", "invalid_control", "stale_request",
    "not_found", "unavailable", "slow_consumer", "revoked", "shutdown",
]);
const SEQ_PATTERN = /^(0|[1-9][0-9]{0,19})$/;
const U64_MAX = BigInt("18446744073709551615");
const BASE64_PATTERN = /^(?:[A-Za-z0-9+/]{4})*(?:[A-Za-z0-9+/]{2}==|[A-Za-z0-9+/]{3}=)?$/;

function fail(message: string): never {
    throw new BusProtocolError(message);
}

export function isRecord(value: unknown): value is Record<string, unknown> {
    return typeof value === "object" && value !== null && !Array.isArray(value);
}

function requireRecord(value: unknown, what: string): Record<string, unknown> {
    return isRecord(value) ? value : fail(`${what} must be an object`);
}

function requireString(value: unknown, what: string, max = 4096): string {
    if (typeof value !== "string" || value.length === 0 || value.length > max) { fail(`${what} must be a non-empty string`); }
    return value;
}

function optionalString(value: unknown, what: string, max = 4096): string | undefined {
    if (value === undefined) { return undefined; }
    if (typeof value !== "string" || value.length > max) { fail(`${what} must be a string`); }
    return value;
}

function exactKeys(value: Record<string, unknown>, allowed: readonly string[], what: string): void {
    for (const key of Object.keys(value)) {
        if (!allowed.includes(key)) { fail(`${what} has unknown field ${key}`); }
    }
}

export function isSeq(value: unknown): value is string {
    return typeof value === "string" && SEQ_PATTERN.test(value) && BigInt(value) <= U64_MAX;
}

export function seqValue(value: string): bigint {
    return BigInt(value);
}

function safeInteger(value: unknown, what: string, min: number): number {
    if (typeof value !== "number" || !Number.isSafeInteger(value) || value < min) { fail(`${what} must be an integer >= ${min}`); }
    return value;
}

export function parseScope(value: unknown): Scope {
    const record = requireRecord(value, "scope");
    if (record.kind === "daemon") {
        exactKeys(record, ["kind"], "daemon scope");
        return { kind: "daemon" };
    }
    if (record.kind !== "project") { fail("scope kind must be daemon or project"); }
    exactKeys(record, ["kind", "project_id", "chat_id", "resource_id", "variant"], "project scope");
    const scope: ProjectScope = { kind: "project", project_id: requireString(record.project_id, "scope.project_id", 512) };
    const chat = optionalString(record.chat_id, "scope.chat_id", 512);
    const resource = optionalString(record.resource_id, "scope.resource_id", 1024);
    const variant = optionalString(record.variant, "scope.variant", 1024);
    if (chat !== undefined) { scope.chat_id = chat; }
    if (resource !== undefined) { scope.resource_id = resource; }
    if (variant !== undefined) { scope.variant = variant; }
    return scope;
}

export function projectScope(projectId: string, extra: Partial<Omit<ProjectScope, "kind" | "project_id">> = {}): ProjectScope {
    return { kind: "project", project_id: projectId, ...extra };
}

export function scopeKey(scope: Scope): string {
    return scope.kind === "daemon"
        ? "daemon"
        : JSON.stringify(["project", scope.project_id, scope.chat_id ?? null, scope.resource_id ?? null, scope.variant ?? null]);
}

export function keyOf(topic: string, scope: Scope): string {
    return `${topic}\u0000${scopeKey(scope)}`;
}

export function parseTopicKey(value: unknown, what = "topic key"): TopicKey {
    const record = requireRecord(value, what);
    exactKeys(record, ["topic", "scope"], what);
    return { topic: requireString(record.topic, `${what}.topic`, 128), scope: parseScope(record.scope) };
}

export function parseCursor(value: unknown): Cursor {
    const record = requireRecord(value, "cursor");
    exactKeys(record, ["epoch", "seq"], "cursor");
    if (!isSeq(record.seq)) { fail("cursor.seq must be a canonical decimal u64"); }
    return { epoch: requireString(record.epoch, "cursor.epoch", 256), seq: record.seq };
}

export function parseInterest(value: unknown): Interest {
    const record = requireRecord(value, "interest");
    exactKeys(record, ["topic", "scope", "cursor"], "interest");
    const interest: Interest = { topic: requireString(record.topic, "interest.topic", 128), scope: parseScope(record.scope) };
    if (record.cursor !== undefined) { interest.cursor = parseCursor(record.cursor); }
    return interest;
}

export type ParsedControlMessage = { request_id: number; replace?: Interest[]; reset?: TopicKey[] };

/** Validates a webview control payload; the result contains only protocol fields, never anything else. */
export function parseControlMessage(value: unknown): ParsedControlMessage {
    const record = requireRecord(value, "control");
    exactKeys(record, ["request_id", "replace", "reset"], "control");
    const parsed: ParsedControlMessage = { request_id: safeInteger(record.request_id, "request_id", 1) };
    if (record.replace !== undefined) {
        if (!Array.isArray(record.replace) || record.replace.length > MAX_TOPICS) { fail("replace must be an array of at most 128 interests"); }
        parsed.replace = record.replace.map(parseInterest);
    }
    if (record.reset !== undefined) {
        if (!Array.isArray(record.reset) || record.reset.length > MAX_TOPICS) { fail("reset must be an array of at most 128 keys"); }
        parsed.reset = record.reset.map(item => parseTopicKey(item, "reset key"));
    }
    if (parsed.replace === undefined && parsed.reset === undefined) { fail("control needs replace or reset"); }
    return parsed;
}

export function buildControlBody(request: ControlRequest): string {
    const body = JSON.stringify(request);
    if (Buffer.byteLength(body, "utf8") > MAX_CONTROL_BYTES) { fail("control request exceeds 32 KiB"); }
    if ((request.replace?.length ?? 0) > MAX_TOPICS) { fail("control request exceeds 128 topics"); }
    return body;
}

function parseHello(payload: unknown): Hello {
    const record = requireRecord(payload, "hello");
    const identity = requireRecord(record.identity, "hello.identity");
    let parsed: Identity;
    if (identity.kind === "daemon") {
        parsed = { kind: "daemon", instance_id: requireString(identity.instance_id, "identity.instance_id", 512) };
        const project = optionalString(identity.project_id, "identity.project_id", 512);
        if (project) { parsed.project_id = project; }
        const nonce = optionalString(identity.launch_nonce, "identity.launch_nonce", 512);
        if (nonce !== undefined) { parsed.launch_nonce = nonce; }
    } else if (identity.kind === "worker") {
        parsed = {
            kind: "worker",
            instance_id: requireString(identity.instance_id, "identity.instance_id", 512),
            project_id: requireString(identity.project_id, "identity.project_id", 512),
        };
    } else {
        return fail("identity.kind must be daemon or worker");
    }
    const interval = safeInteger(record.heartbeat_interval_ms, "heartbeat_interval_ms", 1);
    const deadline = safeInteger(record.heartbeat_deadline_ms, "heartbeat_deadline_ms", 1000);
    return { connection_id: requireString(record.connection_id, "hello.connection_id", 512), identity: parsed, heartbeat_interval_ms: interval, heartbeat_deadline_ms: deadline };
}

function parseErrorCode(value: unknown, what: string): ErrorCode {
    if (typeof value !== "string" || !ERROR_CODES.has(value)) { fail(`${what} is not a known error code`); }
    return value as ErrorCode;
}

function parseControlRecord(record: Record<string, unknown>): ControlRecord {
    const payload = record.payload;
    switch (record.type) {
        case "hello": return { v: 1, topic: "_bus", type: "hello", payload: parseHello(payload) };
        case "heartbeat": requireRecord(payload, "heartbeat"); return { v: 1, topic: "_bus", type: "heartbeat", payload: {} };
        case "subscription_ack": {
            const ack = requireRecord(payload, "subscription_ack");
            return {
                v: 1, topic: "_bus", type: "subscription_ack",
                payload: { request_id: safeInteger(ack.request_id, "request_id", 1), subscription_revision: safeInteger(ack.subscription_revision, "subscription_revision", 0) },
            };
        }
        case "topic_error": {
            const error = requireRecord(payload, "topic_error");
            const parsed: TopicError = {
                topic: requireString(error.topic, "topic_error.topic", 128),
                scope: parseScope(error.scope),
                code: parseErrorCode(error.code, "topic_error.code"),
            };
            if (error.request_id !== undefined && error.request_id !== null) { parsed.request_id = safeInteger(error.request_id, "request_id", 1); }
            return { v: 1, topic: "_bus", type: "topic_error", payload: parsed };
        }
        case "closing": return { v: 1, topic: "_bus", type: "closing", payload: { code: parseErrorCode(requireRecord(payload, "closing").code, "closing.code") } };
        default: return fail("unknown control record type");
    }
}

export function parseWireRecord(text: string): WireRecord {
    if (Buffer.byteLength(text, "utf8") > MAX_RECORD_BYTES) { fail("record exceeds the maximum size"); }
    let json: unknown;
    try {
        json = JSON.parse(text);
    } catch {
        return fail("record is not valid JSON");
    }
    const record = requireRecord(json, "record");
    if (record.v !== BUS_VERSION) { fail("unsupported event bus version"); }
    if (record.topic === "_bus") { return parseControlRecord(record); }
    if (typeof record.type !== "string" || !DATA_TYPES.has(record.type)) { fail("unknown data record type"); }
    if (!isSeq(record.seq)) { fail("seq must be a canonical decimal u64"); }
    if (!("payload" in record)) { fail("data record has no payload"); }
    return {
        v: 1,
        topic: requireString(record.topic, "topic", 128),
        scope: parseScope(record.scope),
        epoch: requireString(record.epoch, "epoch", 256),
        seq: record.seq,
        subscription_revision: safeInteger(record.subscription_revision, "subscription_revision", 0),
        type: record.type as DataType,
        payload: record.payload,
    };
}

export function isControl(record: WireRecord): record is ControlRecord {
    return record.topic === "_bus";
}

export function controlRecord<T extends ControlRecord["type"]>(type: T, payload: Extract<ControlRecord, { type: T }>["payload"]): Extract<ControlRecord, { type: T }> {
    return { v: 1, topic: "_bus", type, payload } as Extract<ControlRecord, { type: T }>;
}

/**
 * Server-sent-events reader for the bus stream. Every byte is activity (liveness); each completed
 * message event yields its data lines joined by LF. Comment lines count as activity only.
 */
export async function readSseMessages(
    chunks: AsyncIterable<Buffer | string>,
    onMessage: (data: string) => void,
    onActivity: () => void = () => {},
): Promise<void> {
    const utf8 = new StringDecoder("utf8");
    let pending = "";
    let event = "";
    let data = "";
    let hasData = false;
    let skipLf = false;
    for await (const chunk of chunks) {
        if (chunk.length > 0) { onActivity(); }
        let text = typeof chunk === "string" ? chunk : utf8.write(chunk);
        if (!text) { continue; }
        if (skipLf && text.startsWith("\n")) { text = text.slice(1); }
        skipLf = text.endsWith("\r");
        const lines = (pending + text).split(/\r\n|\r|\n/);
        pending = lines.pop() ?? "";
        for (const line of lines) {
            if (line.length + data.length > MAX_SSE_EVENT_BYTES) { fail("event stream message too large"); }
            if (line === "") {
                if (hasData && (event === "" || event === "message")) { onMessage(data); }
                event = data = "";
                hasData = false;
            } else if (!line.startsWith(":")) {
                const colon = line.indexOf(":");
                const name = colon < 0 ? line : line.slice(0, colon);
                const value = colon < 0 ? "" : line.slice(colon + 1).replace(/^ /, "");
                if (name === "event") { event = value; }
                if (name === "data") { data = hasData ? `${data}\n${value}` : value; hasData = true; }
            }
        }
        if (pending.length + data.length > MAX_SSE_EVENT_BYTES) { fail("event stream message too large"); }
    }
}

/** Reassembles one chunked snapshot (base64-json) so it commits atomically at snapshot_end. */
export class SnapshotAssembler {
    private begun?: { epoch: string; seq: string; byteLength: number; chunkCount: number };
    private parts: Buffer[] = [];
    private bytes = 0;

    active(): boolean {
        return this.begun !== undefined;
    }

    reset(): void {
        this.begun = undefined;
        this.parts = [];
        this.bytes = 0;
    }

    begin(frame: DataEnvelope): void {
        const payload = requireRecord(frame.payload, "snapshot_begin");
        if (payload.encoding !== "base64-json") { fail("unsupported snapshot encoding"); }
        const byteLength = safeInteger(payload.byte_length, "byte_length", 0);
        const chunkCount = safeInteger(payload.chunk_count, "chunk_count", 1);
        if (byteLength > MAX_SNAPSHOT_BYTES) { fail("snapshot is too large"); }
        this.reset();
        this.begun = { epoch: frame.epoch, seq: frame.seq, byteLength, chunkCount };
    }

    chunk(frame: DataEnvelope): void {
        const begun = this.begun;
        if (!begun || begun.epoch !== frame.epoch || begun.seq !== frame.seq) { fail("snapshot chunk does not belong to the open snapshot"); }
        const payload = requireRecord(frame.payload, "snapshot_chunk");
        if (safeInteger(payload.index, "index", 0) !== this.parts.length || this.parts.length >= begun.chunkCount) { fail("snapshot chunk out of order"); }
        const data = payload.data;
        if (typeof data !== "string" || !BASE64_PATTERN.test(data)) { fail("snapshot chunk is not base64"); }
        const decoded = Buffer.from(data, "base64");
        this.bytes += decoded.length;
        if (this.bytes > begun.byteLength) { fail("snapshot exceeds its declared length"); }
        this.parts.push(decoded);
    }

    end(frame: DataEnvelope): unknown {
        const begun = this.begun;
        if (!begun || begun.epoch !== frame.epoch || begun.seq !== frame.seq) { fail("snapshot_end does not belong to the open snapshot"); }
        const payload = requireRecord(frame.payload, "snapshot_end");
        if (safeInteger(payload.chunk_count, "chunk_count", 1) !== begun.chunkCount || this.parts.length !== begun.chunkCount) { fail("snapshot chunk count mismatch"); }
        if (this.bytes !== begun.byteLength) { fail("snapshot length mismatch"); }
        const bytes = Buffer.concat(this.parts);
        this.reset();
        try {
            return JSON.parse(new TextDecoder("utf-8", { fatal: true }).decode(bytes));
        } catch {
            return fail("snapshot is not valid UTF-8 JSON");
        }
    }
}
