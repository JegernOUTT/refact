/* eslint-disable @typescript-eslint/naming-convention */
import * as fs from "fs";
import * as path from "path";
import type { BusClock } from "./owner";
import type { ControlRequest, Scope } from "./protocol";
import type { BusControlHandle, BusControlResponse, BusEndpoint, BusStreamHandle, BusTransport } from "./transport";

export type Corpus = {
    topics: Array<{ topic: string; scope: string; payload?: string }>;
    records: Array<Record<string, unknown> & { topic: string; type: string; payload: unknown }>;
    controls: Array<Record<string, unknown>>;
};

export function loadCorpus(): Corpus {
    const fixture = path.resolve(__dirname, "../../../..", "refact-agent", "engine", "crates", "refact-runtime-api", "fixtures", "event-bus-v1.json");
    return JSON.parse(fs.readFileSync(fixture, "utf8")) as Corpus;
}

export function corpusRecord(corpus: Corpus, topic: string, type: string, seq?: string): Record<string, unknown> {
    const found = corpus.records.find(record => record.topic === topic && record.type === type && (seq === undefined || record.seq === seq));
    if (!found) { throw new Error(`corpus has no ${topic} ${type}`); }
    return JSON.parse(JSON.stringify(found)) as Record<string, unknown>;
}

export const flush = (): Promise<void> => new Promise<void>(resolve => setImmediate(resolve));

export class FakeClock implements BusClock {
    time = 0;
    randomValue = 1;
    private nextId = 1;
    private readonly timers = new Map<number, { at: number; callback: () => void }>();

    now(): number { return this.time; }
    random(): number { return this.randomValue; }
    setTimeout(callback: () => void, delayMs: number): unknown {
        const id = this.nextId++;
        this.timers.set(id, { at: this.time + delayMs, callback });
        return id;
    }
    clearTimeout(handle: unknown): void { this.timers.delete(handle as number); }
    pending(): number { return this.timers.size; }
    delays(): number[] { return [...this.timers.values()].map(timer => timer.at - this.time).sort((a, b) => a - b); }

    async advance(ms: number): Promise<void> {
        const target = this.time + ms;
        for (;;) {
            const due = [...this.timers.entries()].filter(([, timer]) => timer.at <= target).sort((a, b) => a[1].at - b[1].at || a[0] - b[0])[0];
            if (!due) { break; }
            this.timers.delete(due[0]);
            this.time = Math.max(this.time, due[1].at);
            due[1].callback();
            await flush();
        }
        this.time = target;
        await flush();
    }
}

export class FakeStream implements BusStreamHandle {
    closed = false;
    readonly chunks: Promise<AsyncIterable<string>>;
    private readonly queue: Array<string | Error | undefined> = [];
    private wake?: () => void;
    private resolveChunks!: (value: AsyncIterable<string>) => void;
    private rejectChunks!: (error: unknown) => void;

    constructor(readonly endpoint: BusEndpoint, readonly index: number) {
        this.chunks = new Promise((resolve, reject) => {
            this.resolveChunks = resolve;
            this.rejectChunks = reject;
        });
        this.chunks.catch(() => undefined);
    }

    openOk(): void { this.resolveChunks(this.iterate()); }
    openFails(error: unknown): void { this.rejectChunks(error); }
    push(...records: unknown[]): void { for (const record of records) { this.pushRaw(`data: ${JSON.stringify(record)}\n\n`); } }
    pushRaw(text: string): void { this.queue.push(text); this.wake?.(); }
    end(): void { this.queue.push(undefined); this.wake?.(); }
    fail(error: Error): void { this.queue.push(error); this.wake?.(); }
    close(): void { this.closed = true; this.queue.push(undefined); this.wake?.(); }

    private async *iterate(): AsyncGenerator<string> {
        for (;;) {
            while (this.queue.length === 0) { await new Promise<void>(resolve => { this.wake = resolve; }); }
            const item = this.queue.shift();
            if (item === undefined) { return; }
            if (item instanceof Error) { throw item; }
            yield item;
        }
    }
}

export class FakeControl implements BusControlHandle {
    cancelled = false;
    readonly request: ControlRequest;
    readonly response: Promise<BusControlResponse>;
    private resolve!: (value: BusControlResponse) => void;
    private reject!: (error: unknown) => void;

    constructor(readonly endpoint: BusEndpoint, readonly body: string) {
        this.request = JSON.parse(body) as ControlRequest;
        this.response = new Promise((resolve, reject) => {
            this.resolve = resolve;
            this.reject = reject;
        });
        this.response.catch(() => undefined);
    }

    respond(status: number, body: unknown): void { this.resolve({ status, body: typeof body === "string" ? body : JSON.stringify(body) }); }
    fail(error: Error): void { this.reject(error); }
    cancel(): void {
        this.cancelled = true;
        this.reject(new Error("control cancelled"));
    }
}

export type AckMode = "stream-first" | "http-first" | "off";

/** Loopback server for tests: records every stream/control request and acknowledges controls like the engine. */
export class FakeBusTransport implements BusTransport {
    readonly streams: FakeStream[] = [];
    readonly controls: FakeControl[] = [];
    autoOpen = true;
    ackMode: AckMode = "stream-first";
    openError?: (index: number) => unknown;
    readonly revisions = new Map<string, number>();
    private readonly connections = new Map<string, FakeStream>();

    openStream(endpoint: BusEndpoint): FakeStream {
        const stream = new FakeStream(endpoint, this.streams.length);
        this.streams.push(stream);
        if (this.autoOpen) {
            const error = this.openError?.(stream.index);
            if (error !== undefined) { stream.openFails(error); } else { stream.openOk(); }
        }
        return stream;
    }

    postControl(endpoint: BusEndpoint, body: string): FakeControl {
        const control = new FakeControl(endpoint, body);
        this.controls.push(control);
        if (this.ackMode !== "off") { queueMicrotask(() => this.ack(control)); }
        return control;
    }

    hello(stream: FakeStream, options: {
        connectionId?: string;
        projectId?: string;
        kind?: "worker" | "daemon";
        nonce?: string;
        deadlineMs?: number;
    } = {}): string {
        const connectionId = options.connectionId ?? `00000000-0000-4000-8000-${String(stream.index + 1).padStart(12, "0")}`;
        this.connections.set(connectionId, stream);
        const identity: Record<string, unknown> = { kind: options.kind ?? "worker", instance_id: "instance-fixture" };
        if (options.projectId !== undefined || (options.kind ?? "worker") === "worker") { identity.project_id = options.projectId ?? "project-fixture"; }
        if (options.nonce) { identity.launch_nonce = options.nonce; }
        stream.push({
            v: 1, topic: "_bus", type: "hello",
            payload: { connection_id: connectionId, identity, heartbeat_interval_ms: 15000, heartbeat_deadline_ms: options.deadlineMs ?? 45000 },
        });
        return connectionId;
    }

    ack(control: FakeControl): void {
        const id = control.request.connection_id;
        const stream = this.connections.get(id);
        const revision = (this.revisions.get(id) ?? 0) + 1;
        this.revisions.set(id, revision);
        const ack = { request_id: control.request.request_id, subscription_revision: revision };
        const record = { v: 1, topic: "_bus", type: "subscription_ack", payload: ack };
        if (this.ackMode === "http-first") {
            control.respond(200, ack);
            stream?.push(record);
        } else {
            stream?.push(record);
            control.respond(200, ack);
        }
    }

    revisionOf(connectionId: string): number { return this.revisions.get(connectionId) ?? 0; }
}

export function frame(
    topic: string, scope: Scope, type: string, seq: string, revision: number, payload: unknown, epoch = "a",
): Record<string, unknown> {
    return { v: 1, topic, scope, epoch, seq, subscription_revision: revision, type, payload };
}

export function projectKey(topic: string, projectId = "project-fixture", extra: Record<string, string> = {}): { topic: string; scope: Scope } {
    return { topic, scope: { kind: "project", project_id: projectId, ...extra } as Scope };
}
