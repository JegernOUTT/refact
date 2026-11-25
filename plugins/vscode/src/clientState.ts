/* eslint-disable @typescript-eslint/naming-convention */
import type { BusOwner, BusPort } from "./eventBus/owner";
import {
    BusProtocolError,
    TOPIC_CATALOG_CAPS,
    TOPIC_CATALOG_CUSTOMIZATION,
    TOPIC_ENGINE_IDENTITY,
    TOPIC_WORKER_HEALTH,
    TOPIC_WORKSPACE_INDEXING,
    isControl,
    isRecord,
    keyOf,
    projectScope,
    type DataEnvelope,
    type TopicKey,
    type WireRecord,
} from "./eventBus/protocol";

export interface IndexingMetadata {
    counts: { files: number; nodes: number; edges: number; fts_docs: number } | null;
    queued: number;
    cross_file_edges: number | null;
    cross_file_ready: boolean;
    throughput_files_per_min: number;
    eta_seconds: number | null;
    state: "turned_off" | "indexing" | "working" | "error";
    parse_failures: number | null;
}

export type CapsState = { chat_models: string[]; chat_default_model: string };
export type CustomizationState = {
    system_prompts: Record<string, unknown>;
    toolbox_commands: Record<string, unknown>;
    code_lens: Record<string, unknown>;
};
export type EngineIdentityState = { instance_id: string; project_id: string; version: string };
export type WorkerHealthState = { state: "starting" | "ready" | "draining" | "offline"; instance_id: string | null };
export type IndexingRefreshResult = "requested" | "unavailable" | "failed";

export interface ClientStateSink {
    indexing?(value: IndexingMetadata | null): void;
    caps?(value: CapsState | null): void;
    customization?(value: CustomizationState | null): void;
    identity?(value: EngineIdentityState | null): void;
    health?(value: WorkerHealthState | null): void;
}

export const NATIVE_TOPICS: readonly string[] = [
    TOPIC_ENGINE_IDENTITY,
    TOPIC_WORKER_HEALTH,
    TOPIC_WORKSPACE_INDEXING,
    TOPIC_CATALOG_CAPS,
    TOPIC_CATALOG_CUSTOMIZATION,
];

function fail(message: string): never {
    throw new BusProtocolError(message);
}

function object(value: unknown, what: string): Record<string, unknown> {
    return isRecord(value) ? value : fail(`${what} must be an object`);
}

function nonNegative(value: unknown): value is number {
    return typeof value === "number" && Number.isFinite(value) && value >= 0;
}

export function decodeIndexing(value: unknown): IndexingMetadata | null {
    if (value === null) { return null; }
    if (isRecord(value) &&
        (value.counts === null || (isRecord(value.counts) &&
            [value.counts.files, value.counts.nodes, value.counts.edges, value.counts.fts_docs].every(nonNegative))) &&
        nonNegative(value.queued) && (value.cross_file_edges === null || nonNegative(value.cross_file_edges)) &&
        typeof value.cross_file_ready === "boolean" && nonNegative(value.throughput_files_per_min) &&
        (value.eta_seconds === null || nonNegative(value.eta_seconds)) &&
        (value.state === "turned_off" || value.state === "indexing" || value.state === "working" || value.state === "error") &&
        (value.parse_failures === null || nonNegative(value.parse_failures))) {
        return value as unknown as IndexingMetadata;
    }
    return fail("Invalid indexing metadata");
}

export function decodeCaps(value: unknown): CapsState | null {
    if (value === null) { return null; }
    const caps = object(value, "caps");
    const models = object(caps.chat_models, "caps.chat_models");
    if (typeof caps.chat_default_model !== "string") { fail("caps.chat_default_model must be a string"); }
    return { chat_models: Object.keys(models), chat_default_model: caps.chat_default_model };
}

export function decodeCustomization(value: unknown): CustomizationState {
    const custom = object(value, "customization");
    return {
        system_prompts: object(custom.system_prompts, "customization.system_prompts"),
        toolbox_commands: object(custom.toolbox_commands, "customization.toolbox_commands"),
        code_lens: object(custom.code_lens, "customization.code_lens"),
    };
}

export function decodeEngineIdentity(value: unknown): EngineIdentityState {
    const identity = object(value, "engine identity");
    if (identity.kind !== "worker" || typeof identity.instance_id !== "string" || typeof identity.project_id !== "string" || typeof identity.version !== "string") {
        fail("Invalid engine identity");
    }
    return { instance_id: identity.instance_id, project_id: identity.project_id, version: identity.version };
}

export function decodeWorkerHealth(value: unknown): WorkerHealthState {
    const health = object(value, "worker health");
    if (health.state !== "starting" && health.state !== "ready" && health.state !== "draining" && health.state !== "offline") {
        fail("Invalid worker health state");
    }
    if (health.instance_id !== null && typeof health.instance_id !== "string") { fail("Invalid worker health instance"); }
    return { state: health.state, instance_id: health.instance_id };
}

/** Unwraps a client-state projection: a one-section snapshot, or a single section change. */
export function decodeClientStateSection(payload: unknown, section: "indexing" | "caps" | "modes"): unknown {
    const envelope = object(payload, "client state");
    if (envelope.schema_version !== 1) { fail("Unsupported client state schema"); }
    if ("sections" in envelope) {
        const sections = object(envelope.sections, "client state sections");
        if (!(section in sections)) { fail(`Client state snapshot has no ${section} section`); }
        return sections[section];
    }
    if (envelope.section !== section || !("value" in envelope)) { fail(`Client state change is not for ${section}`); }
    return envelope.value;
}

/**
 * The native side of the engine's client state: identity, worker health, indexing, caps and
 * customization, read through the shared bus connection instead of per-route requests.
 */
export class ClientState {
    private readonly port: BusPort;
    private projectId?: string;
    private requestId = 0;
    private refreshPending?: { requestId: number; report: (result: IndexingRefreshResult) => void };
    private readonly resetRequested = new Set<string>();
    private latest: {
        indexing: IndexingMetadata | null;
        caps: CapsState | null;
        customization: CustomizationState | null;
        identity: EngineIdentityState | null;
        health: WorkerHealthState | null;
    } = { indexing: null, caps: null, customization: null, identity: null, health: null };

    constructor(
        owner: BusOwner,
        private readonly sink: ClientStateSink,
        private readonly log: (message: string) => void = () => {},
    ) {
        this.port = owner.openPort({ name: "native", view: false, nativeProjectTopics: NATIVE_TOPICS, onFrame: frame => this.onFrame(frame) });
    }

    indexing(): IndexingMetadata | null { return this.latest.indexing; }
    caps(): CapsState | null { return this.latest.caps; }
    customization(): CustomizationState | null { return this.latest.customization; }
    identity(): EngineIdentityState | null { return this.latest.identity; }
    health(): WorkerHealthState | null { return this.latest.health; }

    /** Explicit Refresh: a targeted resync that republishes the cached indexing projection. */
    refreshIndexing(report: (result: IndexingRefreshResult) => void): void {
        if (!this.projectId) {
            report("unavailable");
            return;
        }
        if (this.refreshPending) { return; }
        const requestId = ++this.requestId;
        this.refreshPending = { requestId, report };
        this.port.control({ request_id: requestId, reset: [this.indexingKey(this.projectId)] });
    }

    connectionLost(): void {
        if (this.latest.indexing === null) { return; }
        this.unavailable(TOPIC_WORKSPACE_INDEXING);
        if (this.projectId) {
            this.port.control({ request_id: ++this.requestId, reset: [this.indexingKey(this.projectId)] });
        }
    }

    /** Forgets cached projections; the next hello subscribes again. */
    detached(): void {
        this.projectId = undefined;
        this.refreshPending?.report("unavailable");
        this.refreshPending = undefined;
        this.resetRequested.clear();
        this.publishAll(null);
    }

    dispose(): void {
        this.refreshPending = undefined;
        this.port.dispose();
    }

    private indexingKey(projectId: string): TopicKey {
        return { topic: TOPIC_WORKSPACE_INDEXING, scope: projectScope(projectId) };
    }

    private publishAll(value: null): void {
        const previous = this.latest;
        this.latest = { indexing: value, caps: value, customization: value, identity: value, health: value };
        if (previous.indexing !== null) { this.sink.indexing?.(null); }
        if (previous.caps !== null) { this.sink.caps?.(null); }
        if (previous.customization !== null) { this.sink.customization?.(null); }
        if (previous.identity !== null) { this.sink.identity?.(null); }
        if (previous.health !== null) { this.sink.health?.(null); }
    }

    private onFrame(frame: WireRecord): void {
        if (isControl(frame)) {
            this.onControl(frame);
            return;
        }
        try {
            this.onData(frame);
        } catch (error) {
            this.log(`client state ${frame.topic} could not be applied: ${error instanceof Error ? error.message : String(error)}`);
            this.resync(frame);
        }
    }

    private onControl(frame: Exclude<WireRecord, DataEnvelope>): void {
        if (frame.type === "hello") {
            const projectId = frame.payload.identity.project_id;
            if (!projectId) { return; }
            if (this.projectId !== projectId) {
                this.projectId = projectId;
                this.port.control({
                    request_id: ++this.requestId,
                    replace: NATIVE_TOPICS.map(topic => ({ topic, scope: projectScope(projectId) })),
                });
            }
        } else if (frame.type === "subscription_ack") {
            if (this.refreshPending?.requestId === frame.payload.request_id) {
                const { report } = this.refreshPending;
                this.refreshPending = undefined;
                report("requested");
            }
        } else if (frame.type === "topic_error") {
            if (this.refreshPending && frame.payload.request_id === this.refreshPending.requestId) {
                const { report } = this.refreshPending;
                this.refreshPending = undefined;
                report("failed");
            }
            this.unavailable(frame.payload.topic);
        }
    }

    private onData(frame: DataEnvelope): void {
        if (frame.type === "gap") { return; }
        if (frame.type === "unavailable") {
            this.unavailable(frame.topic);
            return;
        }
        if (frame.type !== "snapshot" && frame.type !== "delta") { return; }
        switch (frame.topic) {
            case TOPIC_WORKSPACE_INDEXING:
                this.latest.indexing = decodeIndexing(decodeClientStateSection(frame.payload, "indexing"));
                this.sink.indexing?.(this.latest.indexing);
                break;
            case TOPIC_CATALOG_CAPS:
                this.latest.caps = decodeCaps(decodeClientStateSection(frame.payload, "caps"));
                this.sink.caps?.(this.latest.caps);
                break;
            case TOPIC_CATALOG_CUSTOMIZATION:
                this.latest.customization = decodeCustomization(frame.payload);
                this.sink.customization?.(this.latest.customization);
                break;
            case TOPIC_ENGINE_IDENTITY:
                this.latest.identity = decodeEngineIdentity(frame.payload);
                this.sink.identity?.(this.latest.identity);
                break;
            case TOPIC_WORKER_HEALTH:
                this.latest.health = decodeWorkerHealth(frame.payload);
                this.sink.health?.(this.latest.health);
                break;
            default:
                return;
        }
        this.resetRequested.delete(keyOf(frame.topic, frame.scope));
    }

    private unavailable(topic: string): void {
        switch (topic) {
            case TOPIC_WORKSPACE_INDEXING: this.latest.indexing = null; this.sink.indexing?.(null); break;
            case TOPIC_CATALOG_CAPS: this.latest.caps = null; this.sink.caps?.(null); break;
            case TOPIC_CATALOG_CUSTOMIZATION: this.latest.customization = null; this.sink.customization?.(null); break;
            case TOPIC_ENGINE_IDENTITY: this.latest.identity = null; this.sink.identity?.(null); break;
            case TOPIC_WORKER_HEALTH: this.latest.health = null; this.sink.health?.(null); break;
        }
    }

    /** One targeted reset per key until a payload decodes again; there is no polling fallback. */
    private resync(frame: DataEnvelope): void {
        const key = keyOf(frame.topic, frame.scope);
        if (this.resetRequested.has(key)) { return; }
        this.resetRequested.add(key);
        this.port.control({ request_id: ++this.requestId, reset: [{ topic: frame.topic, scope: frame.scope }] });
    }
}
