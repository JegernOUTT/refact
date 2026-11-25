/* eslint-disable @typescript-eslint/naming-convention */
import {
    BusProtocolError,
    MAX_CONTROL_BYTES,
    MAX_TOPICS,
    buildControlBody,
    controlRecord,
    isControl,
    keyOf,
    parseWireRecord,
    projectScope,
    readSseMessages,
    seqValue,
    SnapshotAssembler,
    type ControlRecord,
    type ControlRequest,
    type Cursor,
    type DataEnvelope,
    type ErrorCode,
    type Hello,
    type HelloRecord,
    type Interest,
    type ParsedControlMessage,
    type Scope,
    type SubscriptionAck,
    type TopicError,
    type TopicKey,
    type WireRecord,
} from "./protocol";
import { classifyBusStatus, type BusControlResponse, type BusEndpoint, type BusStreamHandle, type BusTransport } from "./transport";

export const RECONNECT_BASE_MS = 1_000;
export const RECONNECT_CAP_MS = 30_000;
export const RECONNECT_ESCALATE_AFTER = 3;
export const HELLO_TIMEOUT_MS = 10_000;
export const REJECTION_GRACE_MS = 2_000;
const MAX_HELD_FRAMES = 8192;

export interface BusClock {
    setTimeout(callback: () => void, delayMs: number): unknown;
    clearTimeout(handle: unknown): void;
    now(): number;
    random(): number;
}

export const systemClock: BusClock = {
    setTimeout: (callback, delayMs) => setTimeout(callback, delayMs),
    clearTimeout: handle => clearTimeout(handle as ReturnType<typeof setTimeout>),
    now: () => performance.now(),
    random: () => Math.random(),
};

export type BusFailureKind = "auth" | "unsupported" | "identity_mismatch" | "protocol" | "control_rejected" | "unreachable";
export type BusFailure = { kind: BusFailureKind; detail: string; status?: number; authClosing?: boolean };
export type BusLossReason = "closed" | "error" | "liveness" | "closing" | "control";
export type BusLost = { reason: BusLossReason; code?: ErrorCode; willRetry: boolean };
export type BusState = "idle" | "connecting" | "live" | "backoff" | "failed" | "disposed";

export interface BusLifecycle {
    connected?(hello: Hello): void;
    lost?(event: BusLost): void;
    failed?(failure: BusFailure): void;
}

export type BusOwnerOptions = {
    clock?: BusClock;
    log?: (message: string) => void;
    reconnectBaseMs?: number;
    reconnectCapMs?: number;
    escalateAfter?: number;
    helloTimeoutMs?: number;
};

type PortKey = {
    gate?: number;
    awaitingSnapshot: boolean;
    waiting: boolean;
    requestId?: number;
    sequenceRevision?: number;
};

type KeyState = {
    keyStr: string;
    topic: string;
    scope: Scope;
    ports: Map<BusPort, PortKey>;
    cursor?: { epoch: string; seq: bigint };
    assembler: SnapshotAssembler;
    physGate: number;
    awaitingSnapshot: boolean;
    freshSnapshot: boolean;
};

type InFlight = {
    id: number;
    desired: Set<string>;
    replaces: boolean;
    added: Set<string>;
    resumed: Set<string>;
    resets: Set<string>;
    cancel: () => void;
};

type Connection = {
    endpoint: BusEndpoint;
    stream?: BusStreamHandle;
    state: "opening" | "live";
    hello?: HelloRecord;
    closing?: ErrorCode;
    timer?: unknown;
    deadlineMs: number;
    lastActivity: number;
    nextRequestId: number;
    lastCommittedId: number;
    committed: Set<string>;
    inFlight?: InFlight;
    rejection?: { requestId: number; status: number; timer: unknown };
    erroredRequests: Set<number>;
    held: DataEnvelope[];
};

type PendingAck = { requestId: number; revision: number; keys: string[]; added: string[] };

const KEY_LEVEL_STATUSES: ReadonlySet<number> = new Set([400, 403, 404]);
const KEY_LEVEL_CODES: ReadonlySet<string> = new Set(["unauthorized", "unsupported_topic", "invalid_scope", "not_found", "revoked"]);
const CURSOR_BUDGET: Cursor = { epoch: "a".repeat(128), seq: "18446744073709551615" };
// Hello accepts up to 512 characters; each can require six bytes of JSON escaping.
const MAX_WIRE_ID_JSON = "\0".repeat(512);

function controlSize(request: ControlRequest): number {
    return Buffer.byteLength(JSON.stringify(request), "utf8");
}

/** A refusal in the engine's error shape ({"code": ...}) that can name a single topic key. */
function isKeyLevelRejection(response: BusControlResponse): boolean {
    if (!KEY_LEVEL_STATUSES.has(response.status)) { return false; }
    try {
        const body = JSON.parse(response.body) as { code?: unknown } | null;
        return typeof body?.code === "string" && KEY_LEVEL_CODES.has(body.code);
    } catch {
        return false;
    }
}

function sameSet(left: ReadonlySet<string>, right: ReadonlySet<string>): boolean {
    if (left.size !== right.size) { return false; }
    for (const item of left) {
        if (!right.has(item)) { return false; }
    }
    return true;
}

/** One participant (native consumer or embedded webview) of the shared bus connection. */
export class BusPort {
    /** @internal */ interests = new Map<string, Interest>();
    /** @internal */ keyStates = new Map<string, PortKey>();
    /** @internal */ revision = 0;
    /** @internal */ ackedRevision = 0;
    /** @internal */ lastRequestId = 0;
    /** @internal */ lastAck?: SubscriptionAck;
    /** @internal */ waiting: PendingAck[] = [];
    /** @internal */ ready: boolean;
    private disposed = false;

    constructor(
        private readonly owner: BusOwner,
        readonly name: string,
        readonly view: boolean,
        private readonly sink: (frame: WireRecord) => void,
        /** @internal */ readonly nativeProjectTopics: readonly string[],
    ) {
        this.ready = !view;
    }

    isDisposed(): boolean {
        return this.disposed;
    }

    /** Applies a validated control message (same shape as the HTTP control body minus connection_id). */
    control(message: ParsedControlMessage): void {
        if (!this.disposed) { this.owner.portControl(this, message); }
    }

    /** Marks the view's listeners as installed; the current hello is replayed every time. */
    markReady(): void {
        if (!this.disposed) { this.owner.portReady(this); }
    }

    /** Drops this view's interests, pending acknowledgements and request-id fence; the view must signal ready again. */
    clear(): void {
        if (!this.disposed) { this.owner.portClear(this); }
    }

    dispose(): void {
        if (this.disposed) { return; }
        this.disposed = true;
        this.owner.portDispose(this);
    }

    /** @internal */
    deliver(frame: WireRecord): void {
        if (this.disposed) { return; }
        try {
            this.sink(frame);
        } catch (error) {
            this.owner.logMessage(`bus port ${this.name} failed to handle a frame: ${error instanceof Error ? error.message : String(error)}`);
        }
    }
}

export class BusOwner {
    private readonly clock: BusClock;
    private readonly baseMs: number;
    private readonly capMs: number;
    private readonly escalateAfter: number;
    private readonly helloTimeoutMs: number;
    private state: BusState = "idle";
    private generation = 0;
    private endpoint?: BusEndpoint;
    private conn?: Connection;
    private terminalFrame?: Extract<ControlRecord, { type: "closing" }>;
    private readonly keys = new Map<string, KeyState>();
    private readonly ports = new Set<BusPort>();
    private readonly attachmentListeners = new Set<(generation: number) => void>();
    private readonly pendingResets = new Set<string>();
    private reconnectTimer?: unknown;
    private retries = 0;
    private failedAttempts = 0;
    private flushScheduled = false;

    constructor(
        private readonly transport: BusTransport,
        private readonly lifecycle: BusLifecycle = {},
        private readonly options: BusOwnerOptions = {},
    ) {
        this.clock = options.clock ?? systemClock;
        this.baseMs = options.reconnectBaseMs ?? RECONNECT_BASE_MS;
        this.capMs = options.reconnectCapMs ?? RECONNECT_CAP_MS;
        this.escalateAfter = options.escalateAfter ?? RECONNECT_ESCALATE_AFTER;
        this.helloTimeoutMs = options.helloTimeoutMs ?? HELLO_TIMEOUT_MS;
    }

    status(): BusState {
        return this.state;
    }

    attachmentGeneration(): number {
        return this.generation;
    }

    onAttachmentChanged(listener: (generation: number) => void): () => void {
        this.attachmentListeners.add(listener);
        return () => { this.attachmentListeners.delete(listener); };
    }

    private invalidateViews(): void {
        for (const port of [...this.ports]) { if (port.view) { port.dispose(); } }
        for (const listener of this.attachmentListeners) { this.notify(() => listener(this.generation)); }
    }

    currentHello(): Hello | undefined {
        return this.conn?.state === "live" ? this.conn.hello?.payload : undefined;
    }

    /** @internal */
    logMessage(message: string): void {
        this.options.log?.(message);
    }

    /** Starts a fresh attachment: any previous stream, timers and cursors are discarded first. */
    attach(endpoint: BusEndpoint): number {
        if (this.state === "disposed") { return this.generation; }
        this.generation++;
        this.stopConnection();
        this.terminalFrame = undefined;
        this.endpoint = endpoint;
        this.retries = 0;
        this.failedAttempts = 0;
        this.resetPhysical(false);
        this.state = "idle";
        this.invalidateViews();
        this.open();
        return this.generation;
    }

    /** Stops the feed without notifying the lifecycle; only native memberships survive an attachment. */
    detach(): void {
        if (this.state === "disposed") { return; }
        this.generation++;
        this.stopConnection();
        this.terminalFrame = undefined;
        this.endpoint = undefined;
        this.resetPhysical(false);
        this.state = "idle";
        this.invalidateViews();
    }

    dispose(): void {
        if (this.state === "disposed") { return; }
        this.detach();
        this.state = "disposed";
        for (const port of [...this.ports]) { port.dispose(); }
        this.ports.clear();
        this.keys.clear();
        this.pendingResets.clear();
        this.attachmentListeners.clear();
    }

    openPort(options: { name: string; view: boolean; onFrame: (frame: WireRecord) => void; nativeProjectTopics?: readonly string[] }): BusPort {
        const port = new BusPort(this, options.name, options.view, options.onFrame, options.nativeProjectTopics ?? []);
        this.ports.add(port);
        if (!options.view) {
            queueMicrotask(() => {
                const hello = this.conn?.state === "live" ? this.conn.hello : undefined;
                if (hello && !port.isDisposed()) { port.deliver(hello); }
            });
        }
        return port;
    }

    /** @internal */
    portReady(port: BusPort): void {
        port.ready = true;
        const hello = this.conn?.state === "live" ? this.conn.hello : undefined;
        if (hello) { port.deliver(hello); }
        else if (this.terminalFrame) { port.deliver(this.terminalFrame); }
    }

    /** @internal */
    portDispose(port: BusPort): void {
        for (const key of [...port.keyStates.keys()]) { this.releaseKey(port, key); }
        this.ports.delete(port);
        this.scheduleFlush();
    }

    /** @internal */
    portClear(port: BusPort): void {
        port.waiting = [];
        port.lastAck = undefined;
        port.lastRequestId = 0;
        port.ready = !port.view;
        for (const key of [...port.keyStates.keys()]) { this.releaseKey(port, key); }
        port.interests.clear();
        this.scheduleFlush();
    }

    /** @internal */
    portControl(port: BusPort, message: ParsedControlMessage): void {
        if (message.request_id <= port.lastRequestId) {
            if (message.request_id === port.lastRequestId && port.lastAck?.request_id === message.request_id) {
                this.sendAck(port, port.lastAck);
            }
            return;
        }
        port.lastRequestId = message.request_id;
        const next = message.replace && new Map(message.replace.map(interest => [keyOf(interest.topic, interest.scope), interest]));
        if (port.view && next) {
            const refused = this.overBudget(port, next);
            if (refused) {
                const { topic, scope } = refused;
                port.deliver(controlRecord("topic_error", { topic, scope, code: "invalid_control", request_id: message.request_id }));
                return;
            }
        }
        const waitKeys: string[] = [];
        const addedKeys: string[] = [];
        if (next) {
            for (const key of [...port.interests.keys()]) {
                if (!next.has(key)) { this.releaseKey(port, key); }
            }
            for (const [key, interest] of next) {
                if (!port.interests.has(key)) { this.acquireKey(port, key, interest, waitKeys, addedKeys); }
                else if (port.keyStates.get(key)?.waiting) { waitKeys.push(key); }
            }
            port.interests = next;
        }
        for (const reset of message.reset ?? []) {
            const key = keyOf(reset.topic, reset.scope);
            const ks = this.keys.get(key);
            const pk = port.keyStates.get(key);
            if (!ks || !pk) { continue; }
            pk.awaitingSnapshot = true;
            if (!pk.waiting) {
                pk.waiting = true;
                pk.requestId = undefined;
            }
            this.requestSnapshot(ks);
            if (!waitKeys.includes(key)) { waitKeys.push(key); }
        }
        port.waiting.push({ requestId: message.request_id, revision: ++port.revision, keys: waitKeys, added: addedKeys });
        this.drainAcks(port);
        this.scheduleFlush();
    }

    private overBudget(port: BusPort, next: ReadonlyMap<string, Interest>): Interest | undefined {
        const replace = new Map<string, Interest>();
        const append = (key: string, { topic, scope }: TopicKey) => {
            replace.set(key, { topic, scope, cursor: CURSOR_BUDGET });
        };
        for (const [key, ks] of this.keys) {
            if ([...ks.ports.keys()].some(participant => participant !== port && participant.nativeProjectTopics.length === 0)) {
                append(key, ks);
            }
        }
        for (const [key, interest] of next) { append(key, interest); }
        // Native keys may not exist yet or may move to a new project; reserve independently of views.
        const reserves = new Set([...this.ports].flatMap(participant => [...participant.nativeProjectTopics]));
        const projectId = this.currentHello()?.identity.project_id;
        const scope = projectScope(projectId && Buffer.byteLength(JSON.stringify(projectId), "utf8") > 66 ? projectId : "a".repeat(64));
        const interests = [...replace.values(), ...[...reserves].map(topic => ({ topic, scope, cursor: CURSOR_BUDGET }))];
        const request = {
            connection_id: MAX_WIRE_ID_JSON, request_id: Number.MAX_SAFE_INTEGER,
            replace: interests, reset: interests.map(({ topic, scope }) => ({ topic, scope })),
        };
        if (request.replace.length <= MAX_TOPICS && controlSize(request) <= MAX_CONTROL_BYTES) { return undefined; }
        return [...next.entries()].find(([key]) => !port.interests.has(key))?.[1];
    }

    private acquireKey(port: BusPort, key: string, interest: Interest, waitKeys: string[], addedKeys: string[]): void {
        let ks = this.keys.get(key);
        if (!ks) {
            ks = {
                keyStr: key, topic: interest.topic, scope: interest.scope, ports: new Map(),
                assembler: new SnapshotAssembler(), physGate: 0, awaitingSnapshot: false, freshSnapshot: false,
            };
            this.keys.set(key, ks);
        }
        const conn = this.conn;
        const pk: PortKey = { awaitingSnapshot: true, waiting: true };
        const established = conn?.state === "live" && conn.committed.has(key);
        const continuous = established && !ks.awaitingSnapshot && !ks.assembler.active() && ks.cursor !== undefined &&
            interest.cursor !== undefined && interest.cursor.epoch === ks.cursor.epoch && seqValue(interest.cursor.seq) === ks.cursor.seq;
        ks.ports.set(port, pk);
        port.keyStates.set(key, pk);
        addedKeys.push(key);
        if (continuous) {
            pk.awaitingSnapshot = false;
            pk.waiting = false;
            return;
        }
        if (established || conn?.inFlight?.added.has(key) || conn?.inFlight?.resets.has(key)) {
            this.pendingResets.add(key);
        } else if (ks.ports.size > 1 || ks.cursor !== undefined) {
            ks.freshSnapshot = true;
        }
        waitKeys.push(key);
    }

    private releaseKey(port: BusPort, key: string): void {
        const ks = this.keys.get(key);
        port.interests.delete(key);
        port.keyStates.delete(key);
        if (ks) {
            ks.ports.delete(port);
            if (ks.ports.size === 0) {
                this.keys.delete(key);
                this.pendingResets.delete(key);
            }
        }
        this.drainAcks(port);
    }

    private requestSnapshot(ks: KeyState): void {
        const conn = this.conn;
        if (conn?.state === "live" && conn.committed.has(ks.keyStr)) {
            this.pendingResets.add(ks.keyStr);
        } else {
            ks.freshSnapshot = true;
        }
    }

    private sendAck(port: BusPort, ack: SubscriptionAck): void {
        port.lastAck = ack;
        port.ackedRevision = ack.subscription_revision;
        port.deliver(controlRecord("subscription_ack", ack));
    }

    private drainAcks(port: BusPort): void {
        while (port.waiting.length > 0) {
            const next = port.waiting[0];
            const blocked = next.keys.some(key => port.keyStates.get(key)?.waiting === true);
            if (blocked) { return; }
            port.waiting.shift();
            this.sendAck(port, { request_id: next.requestId, subscription_revision: next.revision });
        }
    }

    private drainAllAcks(): void {
        for (const port of this.ports) { this.drainAcks(port); }
    }

    private scheduleFlush(): void {
        if (this.flushScheduled) { return; }
        this.flushScheduled = true;
        queueMicrotask(() => this.flush());
    }

    private composeInterests(conn: Connection): { all: Map<string, Interest>; added: Set<string>; resumed: Set<string> } {
        const all = new Map<string, Interest>();
        const added = new Set<string>();
        const resumed = new Set<string>();
        for (const [key, ks] of this.keys) {
            if (ks.ports.size === 0) { continue; }
            const interest: Interest = { topic: ks.topic, scope: ks.scope };
            const isAdded = !conn.committed.has(key);
            if (isAdded) { added.add(key); }
            if (ks.cursor && /^[a-zA-Z0-9_.:=~/-]{1,128}$/.test(ks.cursor.epoch) &&
                !ks.freshSnapshot && !ks.awaitingSnapshot && !ks.assembler.active() && !this.pendingResets.has(key)) {
                interest.cursor = { epoch: ks.cursor.epoch, seq: ks.cursor.seq.toString() };
                if (isAdded) { resumed.add(key); }
            }
            all.set(key, interest);
        }
        return { all, added, resumed };
    }

    private flush(): void {
        this.flushScheduled = false;
        const conn = this.conn;
        if (!conn || conn.state !== "live" || conn.inFlight || conn.rejection || !conn.hello || !this.isCurrent(conn)) { return; }
        const { all, added, resumed } = this.composeInterests(conn);
        const membershipChanged = added.size > 0 || [...conn.committed].some(key => !all.has(key));
        const resets = [...this.pendingResets].filter(key => all.has(key) && !added.has(key) && conn.committed.has(key));
        for (const key of [...this.pendingResets]) {
            if (!all.has(key) || added.has(key)) { this.pendingResets.delete(key); }
        }
        if (!membershipChanged && resets.length === 0) {
            this.drainAllAcks();
            return;
        }
        const requestId = ++conn.nextRequestId;
        const request: ControlRequest = { connection_id: conn.hello.payload.connection_id, request_id: requestId };
        if (membershipChanged) { request.replace = [...all.values()]; }
        if (resets.length > 0) { request.reset = resets.map(key => ({ topic: this.keys.get(key)!.topic, scope: this.keys.get(key)!.scope })); }
        let body: string;
        try {
            body = buildControlBody(request);
        } catch (error) {
            this.fail(conn, { kind: "protocol", detail: error instanceof Error ? error.message : String(error) });
            return;
        }
        for (const key of resets) { this.pendingResets.delete(key); }
        for (const key of [...added, ...resets]) {
            const ks = this.keys.get(key);
            if (!ks) { continue; }
            for (const pk of ks.ports.values()) {
                if (pk.waiting && pk.requestId === undefined) { pk.requestId = requestId; }
            }
        }
        const handle = this.transport.postControl(conn.endpoint, body);
        conn.inFlight = { id: requestId, desired: new Set(all.keys()), replaces: membershipChanged, added, resumed, resets: new Set(resets), cancel: () => handle.cancel() };
        handle.response.then(
            response => this.onControlResponse(conn, requestId, response),
            error => {
                if (this.isCurrent(conn) && conn.inFlight?.id === requestId) {
                    this.logMessage(`bus control failed: ${error instanceof Error ? error.message : String(error)}`);
                    this.lose(conn, "control");
                }
            },
        );
    }

    private onControlResponse(conn: Connection, requestId: number, response: BusControlResponse): void {
        if (!this.isCurrent(conn) || conn.inFlight?.id !== requestId) { return; }
        if (response.status >= 200 && response.status < 300) {
            let ack: unknown;
            try {
                ack = JSON.parse(response.body);
            } catch {
                this.fail(conn, { kind: "protocol", detail: "control response is not JSON" });
                return;
            }
            const record = ack as Partial<SubscriptionAck> | null;
            if (!record || record.request_id !== requestId || !Number.isSafeInteger(record.subscription_revision) || (record.subscription_revision as number) < 0) {
                this.fail(conn, { kind: "protocol", detail: "control response does not echo the request" });
                return;
            }
            this.onCommitted(conn, requestId, record.subscription_revision as number);
            return;
        }
        const inflight = conn.inFlight;
        if (inflight && (inflight.replaces || inflight.resets.size > 0) && isKeyLevelRejection(response)) {
            this.deferRejection(conn, requestId, response.status);
            return;
        }
        this.failControl(conn, requestId, response.status);
    }

    private failControl(conn: Connection, requestId: number, status: number, settled = false): void {
        switch (classifyBusStatus(status)) {
            case "auth": this.fail(conn, { kind: "auth", detail: `control returned HTTP ${status}`, status }); return;
            case "unsupported": this.fail(conn, { kind: "unsupported", detail: `control returned HTTP ${status}`, status }); return;
            case "rejected":
                if (settled) {
                    this.fail(conn, { kind: "control_rejected", detail: `control rejected with HTTP ${status}`, status });
                } else {
                    this.onRejected(conn, requestId, status);
                }
                return;
            default: this.lose(conn, "control");
        }
    }

    /**
     * A refused key refuses the whole control request atomically. The engine names the offending key
     * in a topic_error carrying the request id, so the request stays unresolved until that record
     * (possibly already seen) arrives; without it the refusal is a failure of the control channel.
     */
    private deferRejection(conn: Connection, requestId: number, status: number): void {
        const inflight = conn.inFlight;
        if (!inflight) { return; }
        conn.inFlight = undefined;
        for (const key of inflight.resets) {
            if (this.keys.has(key)) { this.pendingResets.add(key); }
        }
        if (conn.erroredRequests.delete(requestId)) {
            this.releaseRequestFences(requestId);
            this.scheduleFlush();
            return;
        }
        conn.rejection = {
            requestId,
            status,
            timer: this.clock.setTimeout(() => {
                if (!this.isCurrent(conn) || conn.rejection?.requestId !== requestId) { return; }
                conn.rejection = undefined;
                this.failControl(conn, requestId, status, true);
            }, REJECTION_GRACE_MS),
        };
    }

    private releaseRequestFences(requestId: number): void {
        for (const ks of this.keys.values()) {
            for (const pk of ks.ports.values()) {
                if (pk.requestId === requestId) { pk.requestId = undefined; }
            }
        }
    }

    private onRejected(conn: Connection, requestId: number, status: number): void {
        const inflight = conn.inFlight;
        if (!inflight) { return; }
        conn.inFlight = undefined;
        for (const key of inflight.resets) {
            if (this.keys.has(key)) { this.pendingResets.add(key); }
        }
        for (const ks of this.keys.values()) {
            for (const pk of ks.ports.values()) {
                if (pk.requestId === requestId) { pk.requestId = undefined; }
            }
        }
        const { all } = this.composeInterests(conn);
        if (sameSet(new Set(all.keys()), inflight.desired) && inflight.resets.size === 0) {
            this.fail(conn, { kind: "control_rejected", detail: `control rejected with HTTP ${status}`, status });
            return;
        }
        this.scheduleFlush();
    }

    private onCommitted(conn: Connection, requestId: number, revision: number): void {
        if (requestId <= conn.lastCommittedId) { return; }
        const inflight = conn.inFlight;
        if (!inflight || inflight.id !== requestId) { return; }
        conn.lastCommittedId = requestId;
        conn.inFlight = undefined;
        conn.erroredRequests.delete(requestId);
        conn.committed = inflight.desired;
        for (const key of [...inflight.added, ...inflight.resets]) {
            const ks = this.keys.get(key);
            if (!ks) { continue; }
            ks.physGate = Math.max(ks.physGate, revision);
            ks.freshSnapshot = false;
            ks.awaitingSnapshot = !inflight.resumed.has(key);
            for (const pk of ks.ports.values()) {
                if (pk.waiting && pk.requestId === requestId) {
                    pk.waiting = false;
                    pk.gate = revision;
                    pk.requestId = undefined;
                }
            }
        }
        this.drainAllAcks();
        const held = conn.held;
        conn.held = [];
        for (const frame of held) { this.onData(conn, frame); }
        this.scheduleFlush();
    }

    private open(): void {
        const endpoint = this.endpoint;
        if (!endpoint || this.state === "disposed") { return; }
        this.state = "connecting";
        const conn: Connection = {
            endpoint, state: "opening", deadlineMs: this.helloTimeoutMs,
            lastActivity: this.clock.now(), nextRequestId: 0, lastCommittedId: 0, committed: new Set(), erroredRequests: new Set(), held: [],
        };
        this.conn = conn;
        let stream: BusStreamHandle;
        try {
            stream = this.transport.openStream(endpoint);
        } catch (error) {
            this.logMessage(`bus stream could not be opened: ${error instanceof Error ? error.message : String(error)}`);
            this.openFailed(conn, error);
            return;
        }
        conn.stream = stream;
        this.scheduleDeadline(conn, this.helloTimeoutMs);
        stream.chunks.then(
            chunks => { void this.consume(conn, chunks); },
            error => this.openFailed(conn, error),
        );
    }

    private openFailed(conn: Connection, error: unknown): void {
        if (!this.isCurrent(conn)) { return; }
        const status = (error as { status?: unknown } | null)?.status;
        if (typeof status === "number") {
            const kind = classifyBusStatus(status);
            if (kind === "auth") { this.fail(conn, { kind: "auth", detail: `event bus returned HTTP ${status}`, status }); return; }
            if (kind === "unsupported" || kind === "rejected") { this.fail(conn, { kind: "unsupported", detail: `event bus returned HTTP ${status}`, status }); return; }
        }
        if ((error as { name?: unknown } | null)?.name === "BusUnsupportedError") {
            this.fail(conn, { kind: "unsupported", detail: error instanceof Error ? error.message : "unsupported event bus" });
            return;
        }
        this.logMessage(`bus stream failed to open: ${error instanceof Error ? error.message : String(error)}`);
        this.lose(conn, "error");
    }

    private async consume(conn: Connection, chunks: AsyncIterable<Buffer | string>): Promise<void> {
        if (!this.isCurrent(conn)) { return; }
        try {
            await readSseMessages(chunks, data => this.onMessage(conn, data), () => { conn.lastActivity = this.clock.now(); });
        } catch (error) {
            if (!this.isCurrent(conn)) { return; }
            if (error instanceof BusProtocolError) {
                this.fail(conn, { kind: "protocol", detail: error.message });
            } else {
                this.logMessage(`bus stream failed: ${error instanceof Error ? error.message : String(error)}`);
                this.lose(conn, "error");
            }
            return;
        }
        if (this.isCurrent(conn)) { this.lose(conn, conn.closing ? "closing" : "closed", conn.closing); }
    }

    private onMessage(conn: Connection, data: string): void {
        if (!this.isCurrent(conn)) { return; }
        conn.lastActivity = this.clock.now();
        const record = parseWireRecord(data);
        if (conn.state === "opening") {
            if (!isControl(record) || record.type !== "hello") { throw new BusProtocolError("the first record must be hello"); }
            this.onHello(conn, record);
            return;
        }
        if (isControl(record)) {
            this.onControlRecord(conn, record);
        } else {
            this.onData(conn, record);
        }
    }

    private onHello(conn: Connection, record: HelloRecord): void {
        const hello = record.payload;
        const identity = hello.identity;
        const matches = conn.endpoint.expect === "daemon" ? identity.kind === "daemon" : Boolean(identity.project_id);
        if (!matches) {
            this.fail(conn, { kind: "identity_mismatch", detail: `expected a ${conn.endpoint.expect} event bus, got ${identity.kind}` });
            return;
        }
        conn.hello = record;
        conn.state = "live";
        this.state = "live";
        this.retries = 0;
        this.failedAttempts = 0;
        conn.deadlineMs = hello.heartbeat_deadline_ms;
        conn.lastActivity = this.clock.now();
        if (conn.timer !== undefined) { this.clock.clearTimeout(conn.timer); }
        this.scheduleDeadline(conn, conn.deadlineMs);
        for (const port of [...this.ports]) {
            if (port.ready) { port.deliver(record); }
        }
        this.notify(() => this.lifecycle.connected?.(hello));
        this.scheduleFlush();
    }

    private onControlRecord(conn: Connection, record: ControlRecord): void {
        switch (record.type) {
            case "hello": throw new BusProtocolError("hello may only open a connection");
            case "heartbeat": this.broadcast(record, true); return;
            case "subscription_ack": this.onCommitted(conn, record.payload.request_id, record.payload.subscription_revision); return;
            case "topic_error": this.onTopicError(record.payload); return;
            case "closing":
                if (record.payload.code === "unauthorized" || record.payload.code === "revoked") {
                    this.fail(conn, { kind: "auth", detail: `event bus closed: ${record.payload.code}`, authClosing: true }, record.payload.code);
                    return;
                }
                conn.closing = record.payload.code;
                this.broadcast(record, true);
                return;
        }
    }

    private broadcast(record: ControlRecord, viewsOnly: boolean): void {
        for (const port of this.ports) {
            if (port.ready && (!viewsOnly || port.view)) { port.deliver(record); }
        }
    }

    private onTopicError(error: TopicError): void {
        const conn = this.conn;
        const requestId = error.request_id;
        const refusal = conn !== undefined && requestId !== undefined &&
            (conn.inFlight?.id === requestId || conn.rejection?.requestId === requestId);
        if (refusal && conn && requestId !== undefined) { conn.erroredRequests.add(requestId); }
        this.applyTopicError(error, refusal);
        if (refusal && conn && requestId !== undefined && conn.rejection?.requestId === requestId) {
            this.clock.clearTimeout(conn.rejection.timer);
            conn.rejection = undefined;
            conn.erroredRequests.delete(requestId);
            this.releaseRequestFences(requestId);
            this.scheduleFlush();
        }
    }

    private applyTopicError(error: TopicError, refusal: boolean): void {
        const key = keyOf(error.topic, error.scope);
        const ks = this.keys.get(key);
        const terminal = error.code !== "unavailable" && error.code !== "slow_consumer";
        if (!ks && !(refusal && terminal)) { return; }
        const payload = { topic: error.topic, scope: error.scope, code: error.code };
        const voided = new Map<BusPort, Set<number>>();
        const recipients = refusal && terminal ? this.ports : ks?.ports.keys() ?? [];
        for (const port of recipients) {
            const pk = ks?.ports.get(port);
            const correlated = error.request_id !== undefined && pk?.waiting && pk.requestId === error.request_id;
            const dependencies = port.waiting.filter(entry => entry.keys.includes(key));
            const requests = port.view && terminal ? dependencies : correlated ? dependencies.slice(0, 1) : [];
            if (port.view && terminal && requests.length > 0) {
                voided.set(port, new Set(requests.map(entry => entry.requestId)));
            }
            if (!port.ready) { continue; }
            if (requests.length === 0 && pk) { port.deliver(controlRecord("topic_error", payload)); }
            for (const { requestId } of requests) {
                port.deliver(controlRecord("topic_error", { ...payload, request_id: requestId }));
            }
        }
        if (terminal) { this.voidRequests(voided); }
        if (error.code === "unavailable") { return; }
        if (error.code === "slow_consumer") {
            if (ks) { this.resync(ks); }
            return;
        }
        for (const port of [...(ks?.ports.keys() ?? [])]) { this.releaseKey(port, key); }
        this.drainAllAcks();
        this.scheduleFlush();
    }

    /**
     * A view's request that names a refused key is void as a whole: it is never acknowledged, and the keys it
     * newly added are released so the view's next request acquires them afresh (snapshots follow its ack).
     */
    private voidRequests(voided: ReadonlyMap<BusPort, ReadonlySet<number>>): void {
        for (const [port, requests] of voided) {
            const rejected = port.waiting.filter(entry => requests.has(entry.requestId));
            port.waiting = port.waiting.filter(entry => !requests.has(entry.requestId));
            for (const entry of rejected) {
                for (const added of entry.added) {
                    if (!port.waiting.some(other => other.requestId > entry.requestId && other.keys.includes(added))) {
                        this.releaseKey(port, added);
                    }
                }
            }
        }
    }

    private onData(conn: Connection, frame: DataEnvelope): void {
        const key = keyOf(frame.topic, frame.scope);
        const ks = this.keys.get(key);
        if (!ks) { return; }
        const inflight = conn.inFlight;
        if (inflight && (inflight.added.has(key) || inflight.resets.has(key))) {
            if (conn.held.length >= MAX_HELD_FRAMES) { throw new BusProtocolError("too many frames arrived before the control commit"); }
            conn.held.push(frame);
            return;
        }
        if (frame.subscription_revision < ks.physGate) { return; }
        switch (frame.type) {
            case "snapshot_begin":
                ks.assembler.begin(frame);
                this.fanOut(ks, frame);
                return;
            case "snapshot_chunk":
                ks.assembler.chunk(frame);
                this.fanOut(ks, frame);
                return;
            case "snapshot_end": {
                const value = ks.assembler.end(frame);
                ks.cursor = { epoch: frame.epoch, seq: seqValue(frame.seq) };
                ks.awaitingSnapshot = false;
                this.fanOut(ks, frame, { ...frame, type: "snapshot", payload: value });
                return;
            }
            case "snapshot":
                ks.assembler.reset();
                ks.cursor = { epoch: frame.epoch, seq: seqValue(frame.seq) };
                ks.awaitingSnapshot = false;
                this.fanOut(ks, frame);
                return;
            case "gap":
                ks.assembler.reset();
                ks.cursor = undefined;
                ks.awaitingSnapshot = true;
                this.fanOut(ks, frame);
                return;
            case "unavailable":
                ks.assembler.reset();
                ks.cursor = { epoch: frame.epoch, seq: seqValue(frame.seq) };
                ks.awaitingSnapshot = false;
                this.fanOut(ks, frame);
                return;
            case "delta": {
                if (ks.awaitingSnapshot) { return; }
                const seq = seqValue(frame.seq);
                const cursor = ks.cursor;
                if (cursor && cursor.epoch === frame.epoch && seq <= cursor.seq) { return; }
                if (!cursor || cursor.epoch !== frame.epoch || seq !== cursor.seq + BigInt(1) || ks.assembler.active()) {
                    this.resync(ks);
                    return;
                }
                ks.cursor = { epoch: frame.epoch, seq };
                this.fanOut(ks, frame);
                return;
            }
        }
    }

    private resync(ks: KeyState): void {
        ks.assembler.reset();
        ks.cursor = undefined;
        ks.awaitingSnapshot = true;
        for (const pk of ks.ports.values()) { pk.awaitingSnapshot = true; }
        this.requestSnapshot(ks);
        this.scheduleFlush();
    }

    private fanOut(ks: KeyState, frame: DataEnvelope, assembled?: DataEnvelope): void {
        for (const [port, pk] of ks.ports) {
            if (!port.ready || pk.waiting) { continue; }
            if (pk.gate !== undefined && frame.subscription_revision < pk.gate) { continue; }
            let out: DataEnvelope | undefined;
            if (port.view) {
                out = frame;
            } else if (frame.type === "snapshot" || frame.type === "delta" || frame.type === "unavailable" || frame.type === "gap") {
                out = frame;
            } else if (frame.type === "snapshot_end") {
                out = assembled;
            }
            if (!out) { continue; }
            const inSequence = out.type === "snapshot_chunk" || out.type === "snapshot_end";
            if (inSequence) {
                if (pk.sequenceRevision === undefined) { continue; }
                if (pk.sequenceRevision !== port.ackedRevision) {
                    pk.sequenceRevision = undefined;
                    pk.awaitingSnapshot = true;
                    this.requestSnapshot(ks);
                    this.scheduleFlush();
                    continue;
                }
            }
            if (pk.awaitingSnapshot && out.type !== "gap") {
                const startsState = out.type === "snapshot" || out.type === "unavailable" || (port.view && out.type === "snapshot_begin");
                if (!startsState) { continue; }
                pk.awaitingSnapshot = false;
            }
            if (out.type === "gap") {
                pk.awaitingSnapshot = true;
                pk.sequenceRevision = undefined;
            }
            if (out.type === "snapshot_begin") { pk.sequenceRevision = port.ackedRevision; }
            if (out.type === "snapshot_end") { pk.sequenceRevision = undefined; }
            port.deliver({ ...out, subscription_revision: port.ackedRevision });
        }
    }

    private isCurrent(conn: Connection): boolean {
        return this.conn === conn && this.state !== "disposed" && this.state !== "failed" && this.state !== "idle";
    }

    private scheduleDeadline(conn: Connection, delayMs: number): void {
        conn.timer = this.clock.setTimeout(() => {
            conn.timer = undefined;
            if (!this.isCurrent(conn)) { return; }
            const idle = this.clock.now() - conn.lastActivity;
            if (idle >= conn.deadlineMs) {
                this.lose(conn, "liveness");
            } else {
                this.scheduleDeadline(conn, conn.deadlineMs - idle);
            }
        }, delayMs);
    }

    private teardown(conn: Connection): void {
        if (conn.timer !== undefined) {
            this.clock.clearTimeout(conn.timer);
            conn.timer = undefined;
        }
        conn.inFlight?.cancel();
        conn.inFlight = undefined;
        if (conn.rejection) { this.clock.clearTimeout(conn.rejection.timer); }
        conn.rejection = undefined;
        conn.erroredRequests.clear();
        conn.held = [];
        conn.stream?.close();
        conn.stream = undefined;
    }

    private stopConnection(): void {
        if (this.reconnectTimer !== undefined) {
            this.clock.clearTimeout(this.reconnectTimer);
            this.reconnectTimer = undefined;
        }
        const conn = this.conn;
        this.conn = undefined;
        if (conn) { this.teardown(conn); }
    }

    /** Keeps cursors for a transport-level reconnect; a key with an open snapshot restarts without one. */
    private resetPhysical(keepCursors: boolean): void {
        this.pendingResets.clear();
        this.flushScheduled = false;
        for (const ks of this.keys.values()) {
            ks.freshSnapshot = ks.freshSnapshot || ks.awaitingSnapshot || ks.assembler.active() ||
                [...ks.ports.values()].some(pk => pk.awaitingSnapshot);
            ks.assembler.reset();
            ks.physGate = 0;
            ks.awaitingSnapshot = false;
            if (!keepCursors) { ks.cursor = undefined; }
            for (const pk of ks.ports.values()) {
                pk.gate = undefined;
                if (pk.waiting) { pk.requestId = undefined; }
            }
        }
    }

    private lose(conn: Connection, reason: BusLossReason, code?: ErrorCode): void {
        if (!this.isCurrent(conn)) { return; }
        const wasLive = conn.state === "live";
        const announced = conn.closing !== undefined;
        this.teardown(conn);
        this.conn = undefined;
        this.resetPhysical(true);
        if (wasLive) {
            this.failedAttempts = 0;
            if (!announced) { this.broadcast(controlRecord("closing", { code: code ?? "unavailable" }), true); }
            this.state = "backoff";
            this.notify(() => this.lifecycle.lost?.({ reason, code, willRetry: true }));
        } else {
            this.failedAttempts += 1;
        }
        if (this.conn !== undefined || (this.state !== "backoff" && this.state !== "connecting")) { return; }
        this.scheduleReconnect();
    }

    private scheduleReconnect(): void {
        if (this.failedAttempts >= this.escalateAfter) {
            this.fail(undefined, { kind: "unreachable", detail: `event bus unreachable after ${this.failedAttempts} attempts` });
            return;
        }
        const ceiling = Math.min(this.capMs, this.baseMs * Math.pow(2, this.retries));
        this.retries += 1;
        const delay = Math.max(1, Math.round(ceiling * (0.5 + 0.5 * this.clock.random())));
        this.state = "backoff";
        this.reconnectTimer = this.clock.setTimeout(() => {
            this.reconnectTimer = undefined;
            if (this.state === "backoff") { this.open(); }
        }, delay);
    }

    private fail(conn: Connection | undefined, failure: BusFailure, code: ErrorCode = failure.kind === "auth" ? "unauthorized" : "unavailable"): void {
        if (conn && !this.isCurrent(conn)) { return; }
        if (this.state === "failed" || this.state === "disposed") { return; }
        this.stopConnection();
        this.state = "failed";
        const closing = controlRecord("closing", { code });
        this.terminalFrame = closing;
        this.broadcast(closing, true);
        this.notify(() => this.lifecycle.failed?.(failure));
    }

    private notify(callback: () => void): void {
        try {
            callback();
        } catch (error) {
            this.logMessage(`bus lifecycle callback failed: ${error instanceof Error ? error.message : String(error)}`);
        }
    }
}
