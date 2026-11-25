/* eslint-disable @typescript-eslint/naming-convention */
import * as assert from "assert";
import { once } from "events";
import * as http from "http";
import * as http2 from "http2";
import type { Socket } from "net";
import { test } from "node:test";
import {
    ClientState,
    NATIVE_TOPICS,
    decodeCaps,
    decodeClientStateSection,
    decodeCustomization,
    decodeIndexing,
    type ClientStateSink,
    type IndexingMetadata,
    type IndexingRefreshResult,
} from "./clientState";
import { BusOwner } from "./eventBus/owner";
import {
    BusProtocolError,
    SnapshotAssembler,
    buildControlBody,
    parseControlMessage,
    parseWireRecord,
    readSseMessages,
    type DataEnvelope,
} from "./eventBus/protocol";
import { ViewRelay } from "./eventBus/relay";
import type { BusEndpoint } from "./eventBus/transport";
import { FakeBusTransport, FakeClock, corpusRecord, flush, frame, loadCorpus, projectKey, type FakeStream } from "./eventBus/testSupport";

const ENDPOINT: BusEndpoint = {
    streamUrl: "http://127.0.0.1:8488/p/project-fixture/v1/event-bus",
    controlUrl: "http://127.0.0.1:8488/p/project-fixture/v1/event-bus/control",
    authToken: "daemon-token",
    expect: "project",
};
const PROJECT = { kind: "project", project_id: "project-fixture" } as const;
const corpus = loadCorpus();

function corpusDaemonHello() {
    for (const record of corpus.records) {
        if (record.topic !== "_bus" || record.type !== "hello") { continue; }
        const parsed = parseWireRecord(JSON.stringify(record));
        if (parsed.topic === "_bus" && parsed.type === "hello" && parsed.payload.identity.kind === "daemon") {
            return parsed;
        }
    }
    assert.fail("corpus has no daemon hello");
}

function harness(options: { escalateAfter?: number; reconnectCapMs?: number; reconnectBaseMs?: number } = {}) {
    const clock = new FakeClock();
    const transport = new FakeBusTransport();
    const events: string[] = [];
    const logs: string[] = [];
    const owner = new BusOwner(transport, {
        connected: () => events.push("connected"),
        lost: event => events.push(`lost:${event.reason}`),
        failed: failure => events.push(`failed:${failure.kind}`),
    }, { clock, log: message => logs.push(message), ...options });
    return { clock, transport, events, logs, owner };
}

type Seen = {
    indexing: Array<IndexingMetadata | null>;
    caps: Array<{ chat_models: string[]; chat_default_model: string } | null>;
    customization: unknown[];
    identity: unknown[];
    health: unknown[];
};

function recordingSink(): { seen: Seen; sink: ClientStateSink } {
    const seen: Seen = { indexing: [], caps: [], customization: [], identity: [], health: [] };
    return {
        seen,
        sink: {
            indexing: value => { seen.indexing.push(value); },
            caps: value => { seen.caps.push(value); },
            customization: value => { seen.customization.push(value); },
            identity: value => { seen.identity.push(value); },
            health: value => { seen.health.push(value); },
        },
    };
}

type Posted = { type: string; payload: Record<string, unknown> & { type?: string; topic?: string; subscription_revision?: number; payload?: unknown } };

function view(owner: BusOwner, name = "view") {
    const posted: Posted[] = [];
    const logs: string[] = [];
    let tuple: Record<string, unknown> = {};
    let connectionId: string | undefined;
    let openId = 0;
    const relay = new ViewRelay(owner, message => {
        if (message.type === "eventBus/opened") {
            tuple = { openId: message.openId, sessionId: message.sessionId, attachmentGeneration: message.attachmentGeneration };
        } else if (message.type === "eventBus/attachment") {
            tuple = {};
            connectionId = undefined;
        } else {
            if (message.payload.topic === "_bus" && message.payload.type === "hello") { connectionId = message.payload.payload.connection_id; }
            posted.push(message as unknown as Posted);
        }
        return Promise.resolve(true);
    }, line => logs.push(line), name);
    let nextId = 1;
    const control = (payload: unknown) => relay.handleMessage({ type: "eventBus/control", openId, ...tuple, connectionId, payload });
    return {
        posted, logs, relay, control,
        ready: () => relay.handleMessage({ type: "eventBus/ready", openId: ++openId }),
        repeatReady: () => relay.handleMessage({ type: "eventBus/ready", openId }),
        dispose: () => { relay.handleMessage({ type: "eventBus/dispose", openId, ...tuple }); tuple = {}; connectionId = undefined; },
        replace: (keys: unknown[], id = nextId++) => control({ request_id: id, replace: keys }),
        reset: (keys: unknown[], id = nextId++) => control({ request_id: id, reset: keys }),
        frames: () => posted.map(message => message.payload),
        data: (topic?: string) => posted.map(message => message.payload).filter(record => record.topic !== "_bus" && (topic === undefined || record.topic === topic)),
        bus: (type: string) => posted.map(message => message.payload).filter(record => record.topic === "_bus" && record.type === type),
        clear: () => { posted.length = 0; },
    };
}

async function connect(h: ReturnType<typeof harness>, options: Parameters<FakeBusTransport["hello"]>[1] = {}): Promise<{ stream: FakeStream; connectionId: string }> {
    h.owner.attach(ENDPOINT);
    await flush();
    const stream = h.transport.streams[h.transport.streams.length - 1];
    const connectionId = h.transport.hello(stream, options);
    await flush();
    return { stream, connectionId };
}

function dataOf(record: Record<string, unknown>): DataEnvelope {
    return parseWireRecord(JSON.stringify(record)) as DataEnvelope;
}

void test("corpus: every frozen record parses strictly and round-trips", () => {
    assert.strictEqual(new Set(corpus.topics.map(entry => entry.topic)).size, corpus.topics.length);
    for (const record of corpus.records) {
        const parsed = parseWireRecord(JSON.stringify(record));
        assert.deepStrictEqual(JSON.parse(JSON.stringify(parsed)), record);
        if (record.topic !== "_bus") { assert.ok(corpus.topics.some(entry => entry.topic === record.topic), record.topic); }
    }
    for (const type of ["hello", "heartbeat", "subscription_ack", "topic_error", "closing"]) {
        assert.ok(corpus.records.some(record => record.topic === "_bus" && record.type === type), type);
    }
});

void test("corpus: control requests validate and rebuild identical bodies", () => {
    assert.ok(corpus.controls.length > 0);
    for (const control of corpus.controls) {
        const { connection_id, ...message } = control;
        const parsed = parseControlMessage(message);
        assert.deepStrictEqual(JSON.parse(buildControlBody({ connection_id: String(connection_id), ...parsed })), control);
    }
    assert.throws(() => parseControlMessage({ request_id: 1 }), BusProtocolError, "needs replace or reset");
    assert.throws(() => parseControlMessage({ request_id: 0, replace: [] }), BusProtocolError);
    assert.throws(() => parseControlMessage({ request_id: 1, replace: [], token: "secret" }), BusProtocolError, "unknown fields never cross the bridge");
    assert.throws(() => parseControlMessage({ request_id: 1, replace: [{ topic: "a", scope: PROJECT, url: "http://x" }] }), BusProtocolError);
    assert.throws(() => parseControlMessage({ request_id: 1, replace: Array(129).fill({ topic: "a", scope: PROJECT }) }), BusProtocolError, "128 topics");
    assert.throws(() => buildControlBody({
        connection_id: "c", request_id: 1,
        replace: Array.from({ length: 128 }, (_, index) => ({ topic: `topic.${index}`, scope: { kind: "project", project_id: "p".repeat(500) } as const })),
    }), BusProtocolError, "32 KiB");
});

void test("strict decoding rejects records a conforming engine never sends", () => {
    const good = corpusRecord(corpus, "catalog.caps", "snapshot");
    const bad: Array<Record<string, unknown>> = [
        { v: 2 }, { seq: "01" }, { seq: 1 }, { seq: "+1" }, { seq: "18446744073709551616" }, { type: "patch" },
        { scope: { kind: "project" } }, { scope: { kind: "daemon", project_id: "x" } }, { scope: { kind: "project", project_id: "p", extra: 1 } },
        { subscription_revision: -1 }, { subscription_revision: 1.5 }, { epoch: "" },
    ];
    for (const patch of bad) {
        assert.throws(() => parseWireRecord(JSON.stringify({ ...good, ...patch })), BusProtocolError, JSON.stringify(patch));
    }
    const noPayload: Record<string, unknown> = { ...good };
    delete noPayload.payload;
    assert.throws(() => parseWireRecord(JSON.stringify(noPayload)), BusProtocolError);
    assert.throws(() => parseWireRecord("{nope"), BusProtocolError);
    assert.throws(() => parseWireRecord("[]"), BusProtocolError);
    const hello = corpusRecord(corpus, "_bus", "hello") as { payload: Record<string, unknown> };
    assert.throws(() => parseWireRecord(JSON.stringify({ ...hello, payload: { ...hello.payload, identity: { kind: "client", instance_id: "x" } } })), BusProtocolError);
    assert.throws(() => parseWireRecord(JSON.stringify({ ...hello, payload: { ...hello.payload, heartbeat_deadline_ms: 10 } })), BusProtocolError);
    assert.throws(() => parseWireRecord(JSON.stringify({ v: 1, topic: "_bus", type: "welcome", payload: {} })), BusProtocolError);
    assert.throws(() => parseWireRecord(JSON.stringify({ v: 1, topic: "_bus", type: "closing", payload: { code: "gone" } })), BusProtocolError);
    assert.throws(() => parseWireRecord("x".repeat(300 * 1024)), BusProtocolError, "records above 256 KiB are refused");
    assert.deepStrictEqual(corpusDaemonHello().payload.identity, { kind: "daemon", instance_id: "daemon-fixture", project_id: "project-fixture", launch_nonce: "launch-fixture" });
});

async function* bytes(text: string): AsyncGenerator<Buffer> {
    for (const byte of Buffer.from(text)) { yield Buffer.from([byte]); }
}

async function* chunked(text: string, size: number): AsyncGenerator<Buffer> {
    const data = Buffer.from(text);
    for (let offset = 0; offset < data.length; offset += size) { yield data.subarray(offset, offset + size); }
}

void test("SSE reader: byte-fragmented utf-8, CRLF/CR/LF, comments are activity, other events ignored", async () => {
    const messages: string[] = [];
    let activity = 0;
    await readSseMessages(bytes(
        ": keepalive\r\n\r\n" +
        "data: {\"a\":\"🚀\"}\r\n\r\n" +
        "event: message\ndata: one\ndata: two\n\n" +
        "event: other\ndata: ignored\n\n" +
        "data: carriage\r\r" +
        "data: dangling",
    ), data => messages.push(data), () => { activity++; });
    assert.deepStrictEqual(messages, ["{\"a\":\"🚀\"}", "one\ntwo", "carriage"]);
    assert.ok(activity > 20, "every byte is liveness activity");
    await assert.rejects(readSseMessages(chunked(`data: ${"x".repeat(600 * 1024)}\n\n`, 16 * 1024), () => undefined), BusProtocolError);
});

void test("chunked snapshots assemble atomically and reject every violation", () => {
    const frames = corpus.records.filter(record => record.topic === "workspace.roots" && String(record.type).startsWith("snapshot_")).map(dataOf);
    assert.deepStrictEqual(frames.map(item => item.type), ["snapshot_begin", "snapshot_chunk", "snapshot_chunk", "snapshot_end"]);
    const assembler = new SnapshotAssembler();
    assembler.begin(frames[0]);
    assert.ok(assembler.active());
    assembler.chunk(frames[1]);
    assembler.chunk(frames[2]);
    assert.deepStrictEqual(assembler.end(frames[3]), { workspace_roots: [], project_root: null });
    assert.ok(!assembler.active());

    const rebuild = (mutate: (items: DataEnvelope[]) => DataEnvelope[]) => {
        const sequence = mutate(frames.map(item => JSON.parse(JSON.stringify(item)) as DataEnvelope));
        const fresh = new SnapshotAssembler();
        for (const item of sequence) {
            if (item.type === "snapshot_begin") { fresh.begin(item); } else if (item.type === "snapshot_chunk") { fresh.chunk(item); } else { fresh.end(item); }
        }
    };
    assert.throws(() => rebuild(items => [items[0], items[2], items[1], items[3]]), BusProtocolError, "out of order");
    assert.throws(() => rebuild(items => [items[0], { ...items[1], seq: "9" }, items[2], items[3]]), BusProtocolError, "other sequence");
    assert.throws(() => rebuild(items => [items[0], items[1], items[3]]), BusProtocolError, "missing chunk");
    assert.throws(() => rebuild(items => [{ ...items[0], payload: { ...(items[0].payload as object), byte_length: 41 } }, items[1], items[2], items[3]]), BusProtocolError, "length mismatch");
    assert.throws(() => rebuild(items => [items[0], { ...items[1], payload: { index: 0, data: "not base64!" } }, items[2], items[3]]), BusProtocolError);
    assert.throws(() => rebuild(items => [{ ...items[0], payload: { ...(items[0].payload as object), encoding: "gzip" } }, items[1], items[2], items[3]]), BusProtocolError);
    assert.throws(() => new SnapshotAssembler().chunk(frames[1]), BusProtocolError, "chunk without begin");
});

void test("client-state payloads decode strictly and keep only what the IDE needs", () => {
    const indexing = corpusRecord(corpus, "workspace.indexing", "snapshot").payload;
    const value = decodeIndexing(decodeClientStateSection(indexing, "indexing")) as IndexingMetadata;
    assert.strictEqual(value.state, "indexing");
    assert.strictEqual(decodeIndexing(decodeClientStateSection({ schema_version: 1, section: "indexing", value: null }, "indexing")), null);
    assert.throws(() => decodeClientStateSection({ schema_version: 2, sections: { indexing: null } }, "indexing"), BusProtocolError);
    assert.throws(() => decodeClientStateSection({ schema_version: 1, section: "caps", value: {} }, "indexing"), BusProtocolError);
    assert.throws(() => decodeClientStateSection({ schema_version: 1, sections: {} }, "indexing"), BusProtocolError);
    assert.throws(() => decodeIndexing({ ...value, queued: -1 }), BusProtocolError);
    assert.throws(() => decodeIndexing({ ...value, state: "paused" }), BusProtocolError);
    const caps = decodeCaps(decodeClientStateSection(corpusRecord(corpus, "catalog.caps", "snapshot").payload, "caps"));
    assert.deepStrictEqual(caps, { chat_models: [], chat_default_model: "" });
    assert.throws(() => decodeCaps({ chat_models: [], chat_default_model: "" }), BusProtocolError, "models are an object keyed by id");
    assert.deepStrictEqual(decodeCustomization(corpusRecord(corpus, "catalog.customization", "snapshot").payload), { system_prompts: {}, toolbox_commands: {}, code_lens: {} });
    assert.throws(() => decodeCustomization({ system_prompts: {}, toolbox_commands: {} }), BusProtocolError);
    assert.ok(NATIVE_TOPICS.every(topic => corpus.topics.some(entry => entry.topic === topic)), "every native topic is in the frozen catalog");
});

void test("native owner: one subscription after hello, Bearer on both requests, decoded projections", async () => {
    const h = harness();
    const { seen, sink } = recordingSink();
    new ClientState(h.owner, sink, line => h.logs.push(line));
    const { stream, connectionId } = await connect(h);
    assert.deepStrictEqual(h.events, ["connected"]);
    assert.strictEqual(h.transport.streams.length, 1);
    assert.strictEqual(h.transport.streams[0].endpoint.authToken, "daemon-token");
    assert.strictEqual(h.transport.controls.length, 1);
    const [control] = h.transport.controls;
    assert.strictEqual(control.endpoint.authToken, "daemon-token");
    assert.strictEqual(control.endpoint.controlUrl, ENDPOINT.controlUrl);
    assert.deepStrictEqual(control.request, {
        connection_id: connectionId, request_id: 1,
        replace: NATIVE_TOPICS.map(topic => ({ topic, scope: PROJECT })),
    });
    stream.push(
        corpusRecord(corpus, "engine.identity", "snapshot"), corpusRecord(corpus, "worker.health", "snapshot"),
        corpusRecord(corpus, "workspace.indexing", "snapshot"), corpusRecord(corpus, "catalog.caps", "snapshot"),
        corpusRecord(corpus, "catalog.customization", "snapshot"),
    );
    await flush();
    assert.deepStrictEqual(seen.identity, [{ instance_id: "worker-fixture", project_id: "project-fixture", version: "0.1.0" }]);
    assert.deepStrictEqual(seen.health, [{ state: "ready", instance_id: "worker-fixture" }]);
    assert.strictEqual(seen.indexing[0]?.queued, 4);
    assert.deepStrictEqual(seen.caps, [{ chat_models: [], chat_default_model: "" }]);
    assert.deepStrictEqual(seen.customization, [{ system_prompts: {}, toolbox_commands: {}, code_lens: {} }]);
    assert.deepStrictEqual(h.logs, []);
});

void test("idle bus: heartbeats keep exactly one stream and nothing is requested again", async () => {
    const h = harness();
    new ClientState(h.owner, recordingSink().sink);
    const { stream } = await connect(h);
    for (let beat = 0; beat < 40; beat++) {
        stream.push(corpusRecord(corpus, "_bus", "heartbeat"));
        await h.clock.advance(15_000);
    }
    assert.strictEqual(h.transport.streams.length, 1, "10 minutes: no reconnect");
    assert.strictEqual(h.transport.controls.length, 1, "10 minutes: no control without an interest change");
    assert.deepStrictEqual(h.events, ["connected"]);
    assert.strictEqual(h.clock.pending(), 1, "only the liveness deadline is armed");
});

void test("liveness: 45 s of silence loses the connection once, then capped-jitter retries, then escalates once", async () => {
    const h = harness();
    new ClientState(h.owner, recordingSink().sink);
    await connect(h);
    h.transport.openError = index => (index >= 1 ? Object.assign(new Error("connect ECONNREFUSED"), { code: "ECONNREFUSED" }) : undefined);
    await h.clock.advance(44_999);
    assert.deepStrictEqual(h.events, ["connected"]);
    await h.clock.advance(1);
    assert.deepStrictEqual(h.events, ["connected", "lost:liveness"]);
    assert.ok(h.transport.streams[0].closed, "the silent stream is torn down");
    assert.deepStrictEqual(h.clock.delays(), [1000]);
    await h.clock.advance(1000);
    assert.strictEqual(h.transport.streams.length, 2);
    assert.deepStrictEqual(h.clock.delays(), [2000]);
    await h.clock.advance(2000);
    assert.deepStrictEqual(h.clock.delays(), [4000]);
    assert.deepStrictEqual(h.events, ["connected", "lost:liveness"], "a failing retry is not a second loss");
    await h.clock.advance(4000);
    assert.deepStrictEqual(h.events, ["connected", "lost:liveness", "failed:unreachable"], "recovery is escalated exactly once");
    assert.strictEqual(h.transport.streams.length, 4);
    assert.strictEqual(h.clock.pending(), 0);
    await h.clock.advance(10 * 60_000);
    assert.strictEqual(h.transport.streams.length, 4, "the lifecycle owns recovery from here");
    assert.strictEqual(h.owner.status(), "failed");
});

void test("liveness deadline follows the server hello and is renewed by any traffic", async () => {
    const h = harness();
    await connect(h, { deadlineMs: 5000 });
    const stream = h.transport.streams[0];
    await h.clock.advance(4000);
    stream.pushRaw(": comment\n\n");
    await flush();
    await h.clock.advance(4000);
    assert.deepStrictEqual(h.events, ["connected"], "a comment line is activity");
    await h.clock.advance(1000);
    assert.deepStrictEqual(h.events, ["connected", "lost:liveness"]);
});

void test("reconnect backoff doubles to the cap and is jittered within half to full delay", async () => {
    for (const [random, expected] of [
        [1, [1000, 2000, 4000, 8000, 16000, 30000, 30000, 30000]],
        [0, [500, 1000, 2000, 4000, 8000, 15000, 15000, 15000]],
    ] as const) {
        const h = harness({ escalateAfter: 100 });
        h.clock.randomValue = random;
        const { stream } = await connect(h);
        h.transport.openError = () => new Error("down");
        stream.end();
        await flush();
        assert.deepStrictEqual(h.events, ["connected", "lost:closed"]);
        const delays: number[] = [];
        for (let attempt = 0; attempt < expected.length; attempt++) {
            const [delay] = h.clock.delays();
            delays.push(delay);
            await h.clock.advance(delay);
        }
        assert.deepStrictEqual(delays, [...expected]);
        h.owner.dispose();
        assert.strictEqual(h.clock.pending(), 0);
    }
});

void test("a recovered connection resets the backoff and the failure count", async () => {
    const h = harness();
    const { stream } = await connect(h);
    h.transport.openError = index => (index === 1 ? new Error("down") : undefined);
    stream.end();
    await flush();
    await h.clock.advance(1000);
    assert.deepStrictEqual(h.clock.delays(), [2000]);
    await h.clock.advance(2000);
    h.transport.hello(h.transport.streams[2]);
    await flush();
    assert.deepStrictEqual(h.events, ["connected", "lost:closed", "connected"]);
    h.transport.streams[2].end();
    await flush();
    assert.deepStrictEqual(h.clock.delays(), [1000], "a live period restarts the schedule");
});

void test("reconnect resumes with per-topic cursors; an interrupted chunked snapshot restarts fresh", async () => {
    const h = harness();
    new ClientState(h.owner, recordingSink().sink);
    const v = view(h.owner);
    const { stream } = await connect(h);
    v.ready();
    v.replace([projectKey("workspace.roots")]);
    await flush();
    assert.strictEqual(h.transport.controls.length, 2);
    stream.push(
        corpusRecord(corpus, "workspace.indexing", "snapshot"),
        { ...corpusRecord(corpus, "workspace.indexing", "snapshot"), seq: "1", type: "delta", payload: { schema_version: 1, section: "indexing", value: null } },
        { ...corpusRecord(corpus, "workspace.roots", "snapshot_begin"), subscription_revision: 2 },
        { ...corpusRecord(corpus, "workspace.roots", "snapshot_chunk"), subscription_revision: 2 },
    );
    await flush();
    assert.deepStrictEqual(v.data("workspace.roots").map(record => record.type), ["snapshot_begin", "snapshot_chunk"], "views receive the raw sequence as it arrives");
    stream.end();
    await flush();
    assert.ok(v.bus("closing").length === 1, "views learn the loss immediately");
    await h.clock.advance(1000);
    const second = h.transport.hello(h.transport.streams[1]);
    await flush();
    const replace = h.transport.controls[2].request;
    assert.strictEqual(replace.connection_id, second);
    assert.strictEqual(replace.request_id, 1, "request ids restart with the connection");
    const byTopic = Object.fromEntries((replace.replace ?? []).map(interest => [interest.topic, interest.cursor]));
    assert.deepStrictEqual(byTopic["workspace.indexing"], { epoch: "a", seq: "1" });
    assert.strictEqual(byTopic["workspace.roots"], undefined, "no cursor for a key whose snapshot never ended");
    assert.strictEqual(byTopic["catalog.caps"], undefined, "no cursor for a key that never delivered");
    assert.strictEqual(replace.reset, undefined);
    assert.ok(!replace.replace?.some(interest => interest.topic === "workspace.roots"), "the physical HELLO allocates a fresh logical port");
    v.replace([projectKey("workspace.roots")], 1);
    await flush();
    assert.equal(h.transport.controls[3]?.request.replace?.find(interest => interest.topic === "workspace.roots")?.cursor, undefined);
    assert.deepEqual(v.bus("subscription_ack").at(-1)?.payload, { request_id: 1, subscription_revision: 1 });
});

void test("sequence gaps request exactly one resync and drop deltas until the snapshot", async () => {
    const h = harness();
    const { seen, sink } = recordingSink();
    new ClientState(h.owner, sink, line => h.logs.push(line));
    const { stream } = await connect(h);
    const indexing = corpusRecord(corpus, "workspace.indexing", "snapshot");
    const delta = (seq: string, queued: number, epoch = "a", revision = 1) => ({
        ...indexing, seq, epoch, subscription_revision: revision, type: "delta",
        payload: { schema_version: 1, section: "indexing", value: { ...(indexing.payload as { sections: { indexing: object } }).sections.indexing, queued } },
    });
    stream.push(indexing, delta("1", 10));
    await flush();
    assert.deepStrictEqual(seen.indexing.map(value => value?.queued), [4, 10]);
    stream.push(delta("3", 30), delta("4", 40));
    await flush();
    assert.deepStrictEqual(seen.indexing.map(value => value?.queued), [4, 10], "deltas after a hole are never applied");
    assert.strictEqual(h.transport.controls.length, 2);
    assert.deepStrictEqual(h.transport.controls[1].request.reset, [projectKey("workspace.indexing")]);
    assert.strictEqual(h.transport.controls[1].request.replace, undefined);
    stream.push({ ...indexing, seq: "5", subscription_revision: 2, payload: { schema_version: 1, sections: { indexing: null } } }, delta("6", 60, "a", 2), delta("6", 61, "a", 2));
    await flush();
    assert.deepStrictEqual(seen.indexing.map(value => value?.queued), [4, 10, undefined, 60], "snapshot restores, contiguous delta applies, duplicate is idempotent");
    stream.push(delta("7", 70, "b", 2));
    await flush();
    assert.strictEqual(h.transport.controls.length, 3, "an epoch switch without a gap record is also resynced once");
    assert.deepStrictEqual(h.logs, []);
});

void test("server gap records clear the cursor and the next snapshot continues contiguously", async () => {
    const h = harness();
    const { seen, sink } = recordingSink();
    new ClientState(h.owner, sink);
    const v = view(h.owner);
    const { stream } = await connect(h);
    v.ready();
    v.replace([projectKey("workspace.indexing")]);
    await flush();
    const indexing = corpusRecord(corpus, "workspace.indexing", "snapshot");
    stream.push(
        { ...indexing, subscription_revision: 2 },
        { ...indexing, epoch: "b", seq: "0", subscription_revision: 2, type: "gap", payload: { reason: "epoch_changed" } },
        { ...indexing, epoch: "b", seq: "0", subscription_revision: 2 },
        { ...indexing, epoch: "b", seq: "1", subscription_revision: 2, type: "delta", payload: { schema_version: 1, section: "indexing", value: null } },
    );
    await flush();
    assert.deepStrictEqual(v.data("workspace.indexing").map(record => record.type), ["snapshot", "gap", "snapshot", "delta"]);
    assert.deepStrictEqual(seen.indexing.map(value => value === null ? null : value.queued), [4, 4, null]);
    assert.strictEqual(h.transport.controls.length, 2, "a server gap needs no client reset");
});

void test("attachment generations: a superseded attachment cannot touch the new one", async () => {
    const h = harness();
    const { seen, sink } = recordingSink();
    new ClientState(h.owner, sink);
    const v = view(h.owner);
    const first = await connect(h);
    v.ready();
    h.transport.ackMode = "off";
    v.replace([projectKey("workspace.roots")]);
    await flush();
    const pending = h.transport.controls[1];
    first.stream.push(corpusRecord(corpus, "workspace.indexing", "snapshot"), { v: 1, topic: "_bus", type: "closing", payload: { code: "revoked" } });
    h.owner.attach({ ...ENDPOINT, authToken: "rotated-token", streamUrl: "http://127.0.0.1:9/p/other/v1/event-bus", controlUrl: "http://127.0.0.1:9/p/other/v1/event-bus/control" });
    assert.ok(first.stream.closed, "the previous stream is closed synchronously");
    assert.ok(pending.cancelled, "its in-flight control is cancelled");
    await flush();
    const second = h.transport.streams[1];
    assert.strictEqual(second.endpoint.authToken, "rotated-token");
    h.transport.hello(second, { projectId: "other" });
    first.stream.fail(new Error("late failure of the old stream"));
    pending.respond(503, "late");
    await flush();
    assert.deepStrictEqual(h.events, ["connected", "connected"], "no lost/failed from the old generation");
    assert.deepStrictEqual(seen.indexing, [], "late frames of the old stream are discarded");
    assert.strictEqual(h.owner.status(), "live");
    assert.strictEqual(h.transport.streams.length, 2);
    assert.strictEqual(h.owner.attachmentGeneration(), 2);
});

void test("dispose and detach stop the feed: stream closed, timers cleared, nothing restarts", async () => {
    const h = harness();
    new ClientState(h.owner, recordingSink().sink);
    const v = view(h.owner);
    const { stream } = await connect(h);
    v.ready();
    h.owner.detach();
    await flush();
    assert.ok(stream.closed);
    assert.strictEqual(h.clock.pending(), 0);
    assert.strictEqual(h.owner.status(), "idle");
    assert.deepStrictEqual(h.events, ["connected"], "a lifecycle-initiated stop is not a loss");
    await h.clock.advance(120_000);
    assert.strictEqual(h.transport.streams.length, 1);
    h.owner.attach(ENDPOINT);
    await flush();
    assert.strictEqual(h.transport.streams.length, 2);
    h.transport.hello(h.transport.streams[1]);
    await flush();
    assert.strictEqual(h.transport.controls.length, 2, "the native port survives a detach and subscribes again");
    h.owner.dispose();
    await flush();
    assert.ok(h.transport.streams[1].closed);
    assert.strictEqual(h.clock.pending(), 0);
    assert.strictEqual(h.owner.status(), "disposed");
    h.owner.attach(ENDPOINT);
    v.replace([projectKey("workspace.roots")]);
    await h.clock.advance(120_000);
    assert.strictEqual(h.transport.streams.length, 2, "a disposed owner never reconnects");
    assert.strictEqual(h.transport.controls.length, 2);
});

void test("terminal protocol failures are visible and never retried", async () => {
    const { BusHttpError, BusUnsupportedError } = require("./eventBus/transport") as typeof import("./eventBus/transport");
    for (const [error, kind] of [
        [new BusHttpError(401), "auth"], [new BusHttpError(403), "auth"], [new BusHttpError(404), "unsupported"],
        [new BusHttpError(405), "unsupported"], [new BusHttpError(410), "unsupported"], [new BusHttpError(501), "unsupported"],
        [new BusUnsupportedError("text/html"), "unsupported"],
    ] as const) {
        const h = harness();
        h.transport.openError = () => error;
        h.owner.attach(ENDPOINT);
        await flush();
        assert.deepStrictEqual(h.events, [`failed:${kind}`], error.message);
        assert.strictEqual(h.clock.pending(), 0);
        await h.clock.advance(60_000);
        assert.strictEqual(h.transport.streams.length, 1, "no dual path and no retry");
    }
    const transient = harness();
    transient.transport.openError = () => new BusHttpError(503);
    transient.owner.attach(ENDPOINT);
    await flush();
    assert.deepStrictEqual(transient.events, []);
    assert.deepStrictEqual(transient.clock.delays(), [1000], "5xx is retried with backoff");

    const daemonEndpoint: BusEndpoint = { ...ENDPOINT, expect: "daemon" };
    const wrongKind = harness();
    wrongKind.owner.attach(daemonEndpoint);
    await flush();
    wrongKind.transport.hello(wrongKind.transport.streams[0], { kind: "worker" });
    await flush();
    assert.deepStrictEqual(wrongKind.events, ["failed:identity_mismatch"]);
    const projectless = harness();
    projectless.owner.attach(ENDPOINT);
    await flush();
    const helloRecord = corpusDaemonHello();
    delete helloRecord.payload.identity.project_id;
    projectless.transport.streams[0].push(helloRecord);
    await flush();
    assert.deepStrictEqual(projectless.events, ["failed:identity_mismatch"], "a project feed must name its project");
    const daemonServed = harness();
    daemonServed.owner.attach(ENDPOINT);
    await flush();
    daemonServed.transport.hello(daemonServed.transport.streams[0], { kind: "daemon", projectId: "project-fixture", nonce: "launch-fixture" });
    await flush();
    assert.deepStrictEqual(daemonServed.events, ["connected"], "a daemon-served project feed is accepted");

    const notHello = harness();
    notHello.owner.attach(ENDPOINT);
    await flush();
    notHello.transport.streams[0].push(corpusRecord(corpus, "_bus", "heartbeat"));
    await flush();
    assert.deepStrictEqual(notHello.events, ["failed:protocol"]);
    const malformed = harness();
    await connect(malformed);
    malformed.transport.streams[0].pushRaw("data: {\"v\":1,\n\n");
    await flush();
    assert.deepStrictEqual(malformed.events, ["connected", "failed:protocol"]);
    for (const code of ["unauthorized", "revoked"]) {
        const rejected = harness();
        const current = view(rejected.owner);
        const live = await connect(rejected);
        current.ready();
        live.stream.push({ v: 1, topic: "_bus", type: "closing", payload: { code } });
        await flush();
        assert.deepStrictEqual(rejected.events, ["connected", "failed:auth"], `${code} is terminal without waiting for EOF`);
        assert.strictEqual(live.stream.closed, true);
        assert.deepStrictEqual(current.bus("closing").map(record => record.payload), [{ code }]);
        await rejected.clock.advance(60_000);
        assert.strictEqual(rejected.transport.streams.length, 1);
    }
    const shutdown = harness();
    const closing = await connect(shutdown);
    closing.stream.push({ v: 1, topic: "_bus", type: "closing", payload: { code: "shutdown" } });
    closing.stream.end();
    await flush();
    assert.deepStrictEqual(shutdown.events, ["connected", "lost:closing"], "a graceful close is retried, not fatal");
    await shutdown.clock.advance(1_000);
    assert.strictEqual(shutdown.transport.streams.length, 2);
});

void test("control failures: transport errors reconnect, auth and rejection are terminal", async () => {
    const transportError = harness();
    transportError.transport.ackMode = "off";
    new ClientState(transportError.owner, recordingSink().sink);
    await connect(transportError);
    transportError.transport.controls[0].fail(new Error("socket hang up"));
    await flush();
    assert.deepStrictEqual(transportError.events, ["connected", "lost:control"]);
    assert.deepStrictEqual(transportError.clock.delays(), [1000]);

    for (const [status, expected] of [[503, "lost:control"], [429, "lost:control"], [401, "failed:auth"], [403, "failed:auth"], [404, "failed:unsupported"], [422, "failed:control_rejected"]] as const) {
        const h = harness();
        h.transport.ackMode = "off";
        new ClientState(h.owner, recordingSink().sink);
        await connect(h);
        h.transport.controls[0].respond(status, "{}");
        await flush();
        assert.deepStrictEqual(h.events, ["connected", expected], String(status));
    }
    const malformed = harness();
    malformed.transport.ackMode = "off";
    new ClientState(malformed.owner, recordingSink().sink);
    await connect(malformed);
    malformed.transport.controls[0].respond(200, { request_id: 99, subscription_revision: 1 });
    await flush();
    assert.deepStrictEqual(malformed.events, ["connected", "failed:protocol"], "a response must echo its request");
});

void test("commit is idempotent whichever of the HTTP response or stream ack arrives first", async () => {
    for (const ackMode of ["stream-first", "http-first"] as const) {
        const h = harness();
        h.transport.ackMode = ackMode;
        const v = view(h.owner);
        await connect(h);
        v.ready();
        v.replace([projectKey("workspace.roots")]);
        await flush();
        assert.deepStrictEqual(v.bus("subscription_ack").map(record => record.payload), [{ request_id: 1, subscription_revision: 1 }], ackMode);
        assert.strictEqual(h.transport.controls.length, 1);
    }
});

const ROOTS = projectKey("workspace.roots");
const THREAD = projectKey("chat.thread", "project-fixture", { chat_id: "chat-fixture" });
const SKILLS = projectKey("chat.skills", "project-fixture", { chat_id: "chat-fixture" });
const rootsFrame = (type: string, revision: number, seq = "0", payload?: unknown) =>
    ({ ...corpusRecord(corpus, "workspace.roots", "snapshot"), type, seq, subscription_revision: revision, ...(payload !== undefined ? { payload } : {}) });
const ROOTS_VALUE = { workspace_roots: ["/fixture"], project_root: "/fixture" };
const stamp = (records: Array<Record<string, unknown>>) => records.map(record => record.subscription_revision);

void test("one physical connection serves the native consumer and every webview", async () => {
    const h = harness();
    new ClientState(h.owner, recordingSink().sink);
    const a = view(h.owner, "a");
    const b = view(h.owner, "b");
    const { stream, connectionId } = await connect(h);
    a.ready();
    b.ready();
    for (const v of [a, b]) {
        assert.deepStrictEqual(v.bus("hello").map(record => (record.payload as { connection_id: string }).connection_id), [connectionId], "ready replays the live hello");
    }
    a.replace([THREAD, ROOTS], 1);
    b.replace([ROOTS], 1);
    await flush();
    assert.strictEqual(h.transport.streams.length, 1, "native consumer and both webviews share one stream");
    assert.strictEqual(h.transport.controls.length, 2, "both views' interests coalesce into one union request");
    const union = h.transport.controls[1].request.replace ?? [];
    assert.deepStrictEqual(union.map(interest => interest.topic), [...NATIVE_TOPICS, "chat.thread", "workspace.roots"]);
    assert.deepStrictEqual(a.bus("subscription_ack").map(record => record.payload), [{ request_id: 1, subscription_revision: 1 }]);
    assert.deepStrictEqual(b.bus("subscription_ack").map(record => record.payload), [{ request_id: 1, subscription_revision: 1 }]);
    stream.push(
        rootsFrame("snapshot", 2, "0", ROOTS_VALUE),
        frame("chat.thread", THREAD.scope, "snapshot", "0", 2, { chat_id: "chat-fixture", type: "snapshot" }),
    );
    await flush();
    assert.deepStrictEqual(a.data().map(record => record.topic), ["workspace.roots", "chat.thread"]);
    assert.deepStrictEqual(b.data().map(record => record.topic), ["workspace.roots"], "frames reach only the views that subscribed");
    assert.deepStrictEqual(stamp(a.data()), [1, 1]);
    const serialized = JSON.stringify([a.frames(), b.frames()]);
    assert.ok(!serialized.includes("daemon-token") && !serialized.includes("127.0.0.1"), "no credential or endpoint crosses the bridge");
    h.owner.dispose();
});

void test("relay passes opaque topics and payloads between engine and a webview without a topic registry", async () => {
    const h = harness();
    new ClientState(h.owner, recordingSink().sink);
    const consumer = view(h.owner, "consumer");
    const other = view(h.owner, "other");
    const { stream, connectionId } = await connect(h);
    consumer.ready();
    other.ready();
    const keys = [projectKey("buddy.state"), projectKey("mcp.status"), projectKey("future.never-seen")];
    consumer.replace(keys);
    await flush();
    assert.deepStrictEqual(h.transport.controls[1].request.replace?.slice(-keys.length), keys);
    const revision = h.transport.revisionOf(connectionId);
    const frames = [
        frame(keys[0].topic, keys[0].scope, "snapshot", "0", revision, { nested: [true, null, { title: "🧪" }] }),
        frame(keys[1].topic, keys[1].scope, "snapshot", "0", revision, ["different", { arbitrary: 42 }]),
        frame(keys[2].topic, keys[2].scope, "snapshot", "0", revision, null),
        frame(keys[0].topic, keys[0].scope, "delta", "1", revision, { arbitrary: [null, false] }),
    ];
    stream.push(...frames);
    await flush();
    assert.deepStrictEqual(consumer.bus("subscription_ack").map(record => record.payload), [{ request_id: 1, subscription_revision: 1 }]);
    assert.deepStrictEqual(consumer.data(), frames.map(record => ({ ...record, subscription_revision: 1 })));
    assert.deepStrictEqual(other.data(), []);
    assert.strictEqual(h.transport.streams.length, 1);
    h.owner.dispose();
});

void test("every forwarded frame carries the view's currently acknowledged revision", async () => {
    const h = harness();
    const a = view(h.owner);
    const { stream } = await connect(h);
    a.ready();
    a.replace([ROOTS], 1);
    await flush();
    stream.push(rootsFrame("snapshot", 2, "0", ROOTS_VALUE));
    await flush();
    assert.deepStrictEqual(stamp(a.data("workspace.roots")), [1], "A subscribed at revision 1");
    a.replace([ROOTS, THREAD], 2);
    await flush();
    assert.deepStrictEqual(a.bus("subscription_ack").map(record => record.payload), [
        { request_id: 1, subscription_revision: 1 }, { request_id: 2, subscription_revision: 2 },
    ]);
    stream.push({ ...rootsFrame("delta", 2, "1", ROOTS_VALUE) });
    await flush();
    assert.deepStrictEqual(stamp(a.data("workspace.roots")), [1, 2], "the still-subscribed key is restamped with the new acknowledged revision");
});

void test("a later no-op control waits for earlier pending subscription acknowledgements", async () => {
    const h = harness();
    h.transport.ackMode = "off";
    const a = view(h.owner);
    const { stream } = await connect(h);
    a.ready();
    a.replace([ROOTS]);
    await flush();
    a.replace([ROOTS]);
    a.replace([ROOTS], 2);
    await flush();
    assert.deepStrictEqual(a.bus("subscription_ack"), []);
    const [request] = h.transport.controls;
    h.transport.ack(request);
    await flush();
    stream.push(rootsFrame("snapshot", 1, "0", ROOTS_VALUE));
    await flush();
    assert.deepStrictEqual(a.bus("subscription_ack").map(record => record.payload), [
        { request_id: 1, subscription_revision: 1 }, { request_id: 2, subscription_revision: 2 },
    ]);
    assert.deepStrictEqual(stamp(a.data()), [2]);
    a.replace([ROOTS], 2);
    assert.deepStrictEqual(a.bus("subscription_ack").at(-1)?.payload, { request_id: 2, subscription_revision: 2 });
});

void test("removed and reset keys drop old frames; a continuously subscribed key still advances", async () => {
    const h = harness();
    const a = view(h.owner);
    const b = view(h.owner);
    const { stream } = await connect(h);
    a.ready();
    b.ready();
    a.replace([ROOTS, THREAD, SKILLS]);
    b.replace([SKILLS]);
    await flush();
    const record = (key: typeof ROOTS, type: string, revision: number, seq: string) =>
        frame(key.topic, key.scope, type, seq, revision, {});
    stream.push(...[ROOTS, THREAD, SKILLS].map(key => record(key, "snapshot", 1, "0")));
    await flush();
    a.clear();
    b.clear();
    a.control({ request_id: 2, replace: [ROOTS, THREAD], reset: [THREAD] });
    await flush();
    stream.push(...[ROOTS, THREAD, SKILLS].map(key => record(key, "delta", 1, "1")), record(THREAD, "snapshot", 2, "2"));
    await flush();
    assert.deepStrictEqual(a.data().map(({ topic, type, subscription_revision }) => [topic, type, subscription_revision]), [
        [ROOTS.topic, "delta", 2], [THREAD.topic, "snapshot", 2],
    ]);
    assert.deepStrictEqual(b.data().map(({ topic, type, subscription_revision }) => [topic, type, subscription_revision]), [[SKILLS.topic, "delta", 1]]);
});

void test("a key re-added during an in-flight removal requires a fresh snapshot, not an old cursor", async () => {
    const h = harness();
    const a = view(h.owner);
    const { stream } = await connect(h);
    a.ready();
    a.replace([ROOTS]);
    await flush();
    stream.push(rootsFrame("snapshot", 1, "0", ROOTS_VALUE));
    await flush();
    h.transport.ackMode = "off";
    a.replace([]);
    await flush();
    a.replace([ROOTS]);
    stream.push(rootsFrame("snapshot", 1, "1", ROOTS_VALUE));
    await flush();
    h.transport.ack(h.transport.controls[1]);
    await flush();
    assert.deepStrictEqual(h.transport.controls[2].request.replace, [ROOTS], "the old snapshot must not seed a resume for the new incarnation");
    h.transport.ack(h.transport.controls[2]);
    await flush();
    stream.push(rootsFrame("snapshot", 3, "2", ROOTS_VALUE));
    await flush();
    assert.deepStrictEqual(stamp(a.data()), [1, 3]);
});

for (const limit of ["keys", "bytes"]) {
    void test(`an over-budget view replace (${limit}) leaves native and existing views live`, async () => {
        const h = harness();
        const { seen, sink } = recordingSink();
        new ClientState(h.owner, sink);
        const other = view(h.owner, "other");
        const offender = view(h.owner, "over budget");
        const { stream } = await connect(h);
        other.ready();
        offender.ready();
        other.replace([ROOTS]);
        offender.replace([THREAD]);
        await flush();
        const controlled = h.transport.controls.length;
        const keys = Array.from({ length: limit === "keys" ? 128 : 40 }, (_, i) =>
            projectKey(`test.${i}`, "project-fixture", limit === "bytes" ? { resource_id: "🚀".repeat(250) } : {}));
        offender.replace([THREAD, ...keys.slice(1)]);
        await flush();
        const [error] = offender.bus("topic_error");
        assert.strictEqual((error?.payload as { code?: string } | undefined)?.code, "invalid_control");
        assert.strictEqual((error.payload as { request_id?: number }).request_id, 2);
        assert.deepStrictEqual(other.bus("topic_error"), []);
        assert.strictEqual(h.transport.controls.length, controlled, "overflow does not mutate the union");
        stream.push(corpusRecord(corpus, "workspace.indexing", "snapshot"), rootsFrame("snapshot", 2, "0", ROOTS_VALUE), frame(THREAD.topic, THREAD.scope, "snapshot", "0", 2, {}));
        await flush();
        assert.strictEqual(h.owner.status(), "live");
        assert.strictEqual(seen.indexing.at(-1)?.queued, 4);
        assert.strictEqual(other.data().length, 1);
        assert.strictEqual(offender.data().length, 1, "the rejected view retains its old interest");
        offender.replace([SKILLS]);
        await flush();
        assert.strictEqual(h.transport.controls.length, controlled + 1, "the same view can submit a smaller request");
        assert.strictEqual(h.transport.streams.length, 1);
    });
}

void test("view admission reserves space for an atomic replace and reset", async () => {
    const h = harness();
    const a = view(h.owner);
    const { stream } = await connect(h);
    a.ready();
    const keys = Array.from({ length: 36 }, (_, i) => projectKey(`test.${i}`, "project-fixture", { resource_id: "a".repeat(500) }));
    const previous = keys.slice(0, 18);
    a.replace(previous);
    await flush();
    const cursor = { epoch: "a".repeat(128), seq: "18446744073709551615" };
    stream.push(...previous.map(key => frame(key.topic, key.scope, "snapshot", cursor.seq, 1, {}, cursor.epoch)));
    await flush();
    const resetKeys = previous.slice(0, 15);
    a.control({ request_id: 2, replace: keys, reset: resetKeys });
    await flush();
    assert.strictEqual(h.owner.status(), "live");
    assert.strictEqual(h.transport.controls.length, 1, "over-budget views do not mutate the physical interests");
    assert.strictEqual((a.bus("topic_error").at(-1)?.payload as { code: string }).code, "invalid_control");

    h.transport.ackMode = "off";
    const added = keys[18];
    a.control({ request_id: 3, replace: [...previous, added], reset: resetKeys });
    await flush();
    const [, replace] = h.transport.controls;
    assert.strictEqual(replace.request.replace?.length, 19);
    assert.deepStrictEqual(replace.request.reset, resetKeys);
    assert.deepStrictEqual(replace.request.replace?.find(interest => interest.topic === previous[15].topic)?.cursor, cursor,
        "continuous interests retain their wire cursors");
    stream.push(frame(added.topic, added.scope, "snapshot", "0", 2, {}));
    await flush();
    assert.deepStrictEqual(a.data(added.topic), [], "new data waits for the atomic commit");
    h.transport.ack(replace);
    await flush();
    assert.deepStrictEqual(a.bus("subscription_ack").map(record => record.payload), [
        { request_id: 1, subscription_revision: 1 }, { request_id: 3, subscription_revision: 2 },
    ]);
    assert.deepStrictEqual(stamp(a.data(added.topic)), [2]);
});

void test("native capacity is reserved for native keys and across attachments", async () => {
    const h = harness();
    const { seen, sink } = recordingSink();
    new ClientState(h.owner, sink);
    const a = view(h.owner);
    const { stream } = await connect(h);
    a.ready();
    const keys = Array.from({ length: 124 }, (_, i) => projectKey(`test.${i}`));
    a.replace(keys);
    assert.strictEqual(a.bus("topic_error").length, 1);
    assert.strictEqual(h.transport.controls[0].request.replace?.length, NATIVE_TOPICS.length);
    a.replace([...keys.slice(0, 123), projectKey("workspace.indexing")]);
    await flush();
    assert.strictEqual(a.bus("topic_error").length, 2, "sharing a native key on this project cannot consume capacity needed across attachments");
    a.replace(keys.slice(0, 48));
    await flush();
    assert.strictEqual(h.transport.controls.at(-1)?.request.replace?.length, 48 + NATIVE_TOPICS.length);
    stream.push(corpusRecord(corpus, "workspace.indexing", "snapshot"));
    await flush();
    assert.strictEqual(seen.indexing.at(-1)?.queued, 4);
    await connect(h, { projectId: "another-project" });
    assert.strictEqual(h.owner.status(), "live");
    assert.strictEqual(h.transport.controls.at(-1)?.request.replace?.filter(key => key.scope.kind === "project" && key.scope.project_id === "another-project").length, NATIVE_TOPICS.length);
});

void test("a rejected native key does not drop the other native subscriptions", async () => {
    const h = harness();
    const { seen, sink } = recordingSink();
    new ClientState(h.owner, sink);
    h.transport.ackMode = "off";
    const { stream } = await connect(h);
    const refused = projectKey("catalog.customization");
    stream.push({ v: 1, topic: "_bus", type: "topic_error", payload: { ...refused, code: "unsupported_topic", request_id: 1 } });
    h.transport.controls[0].respond(404, { code: "unsupported_topic" });
    await flush();
    const retry = h.transport.controls[1];
    assert.deepStrictEqual(retry?.request.replace, NATIVE_TOPICS.filter(topic => topic !== refused.topic).map(topic => projectKey(topic)));
    h.transport.ack(retry);
    stream.push(corpusRecord(corpus, "workspace.indexing", "snapshot"));
    await flush();
    assert.strictEqual(seen.indexing.at(-1)?.queued, 4);
    assert.strictEqual(h.owner.status(), "live");
});

void test("pipelined replacements that depend on a refused key are rejected, not acknowledged", async () => {
    const h = harness();
    h.transport.ackMode = "off";
    const a = view(h.owner);
    const { stream } = await connect(h);
    a.ready();
    a.replace([ROOTS, THREAD]);
    await flush();
    a.replace([ROOTS, THREAD]);
    stream.push({ v: 1, topic: "_bus", type: "topic_error", payload: { ...ROOTS, code: "unsupported_topic", request_id: 1 } });
    h.transport.controls[0].respond(404, { code: "unsupported_topic" });
    await flush();
    assert.deepStrictEqual(a.bus("subscription_ack"), []);
    assert.deepStrictEqual(a.bus("topic_error").map(record => record.payload), [1, 2].map(request_id => ({ ...ROOTS, code: "unsupported_topic", request_id })));
    a.replace([THREAD]);
    await flush();
    h.transport.ack(h.transport.controls[1]);
    await flush();
    assert.deepStrictEqual(a.bus("subscription_ack").map(record => record.payload), [{ request_id: 3, subscription_revision: 3 }]);
});

void test("a refusal still reaches the pending view request after its rejected key is removed locally", async () => {
    const h = harness();
    h.transport.ackMode = "off";
    const a = view(h.owner);
    const other = view(h.owner);
    const { stream } = await connect(h);
    a.ready();
    other.ready();
    a.replace([ROOTS, THREAD]);
    other.replace([THREAD]);
    await flush();
    a.replace([THREAD]);
    stream.push({ v: 1, topic: "_bus", type: "topic_error", payload: { ...ROOTS, code: "unsupported_topic", request_id: 1 } });
    h.transport.controls[0].respond(404, { code: "unsupported_topic" });
    await flush();
    assert.deepStrictEqual(a.bus("topic_error").map(record => record.payload), [{ ...ROOTS, code: "unsupported_topic", request_id: 1 }]);
    assert.deepStrictEqual(other.bus("topic_error"), []);
    const retry = h.transport.controls[1];
    assert.deepStrictEqual(retry.request.replace, [THREAD]);
    h.transport.ack(retry);
    stream.push(frame(THREAD.topic, THREAD.scope, "snapshot", "0", 1, {}));
    await flush();
    assert.deepStrictEqual(a.bus("subscription_ack").map(record => record.payload), [{ request_id: 2, subscription_revision: 2 }]);
    assert.deepStrictEqual(other.bus("subscription_ack").map(record => record.payload), [{ request_id: 1, subscription_revision: 1 }]);
    assert.deepStrictEqual(stamp(a.data()), [2], "the later replacement still owns the retained key");
});

void test("typed refusal of a retained key on removal-only replace is not a connection failure", async () => {
    const h = harness();
    const a = view(h.owner);
    const { stream } = await connect(h);
    a.ready();
    a.replace([ROOTS, THREAD]);
    await flush();
    h.transport.ackMode = "off";
    a.replace([ROOTS]);
    await flush();
    const rejected = h.transport.controls[1];
    assert.deepStrictEqual(rejected.request.replace, [ROOTS]);
    rejected.respond(403, { code: "revoked" });
    await flush();
    stream.push({ v: 1, topic: "_bus", type: "topic_error", payload: { ...ROOTS, code: "revoked", request_id: 2 } });
    await flush();
    assert.strictEqual(h.owner.status(), "live");
    assert.deepStrictEqual(h.transport.controls.at(-1)?.request.replace, []);
    assert.deepStrictEqual(a.bus("topic_error").at(-1)?.payload, { ...ROOTS, code: "revoked" });
});

void test("a view joining an established key triggers one targeted reset and gates stale frames", async () => {
    const h = harness();
    const a = view(h.owner, "a");
    const b = view(h.owner, "b");
    const { stream, connectionId } = await connect(h);
    a.ready();
    b.ready();
    a.replace([ROOTS], 1);
    await flush();
    stream.push(rootsFrame("snapshot", 1, "0", ROOTS_VALUE));
    await flush();
    assert.strictEqual(a.data("workspace.roots").length, 1);
    b.replace([ROOTS], 1);
    await flush();
    const reset = h.transport.controls[h.transport.controls.length - 1].request;
    assert.strictEqual(reset.replace, undefined, "membership is unchanged; only a resync is requested");
    assert.deepStrictEqual(reset.reset, [ROOTS]);
    assert.deepStrictEqual(b.bus("subscription_ack").map(record => record.payload), [{ request_id: 1, subscription_revision: 1 }]);
    const committed = h.transport.revisionOf(connectionId);
    stream.push(rootsFrame("delta", committed - 1, "1", ROOTS_VALUE), rootsFrame("delta", committed, "1", ROOTS_VALUE));
    await flush();
    assert.strictEqual(b.data("workspace.roots").length, 0, "no delta reaches a joiner before its snapshot");
    assert.strictEqual(a.data("workspace.roots").length, 1, "frames of the superseded incarnation are dropped for everyone");
    stream.push(rootsFrame("snapshot", committed, "2", ROOTS_VALUE));
    await flush();
    assert.deepStrictEqual(b.data("workspace.roots").map(record => record.type), ["snapshot"]);
    assert.deepStrictEqual(a.data("workspace.roots").map(record => record.type), ["snapshot", "snapshot"], "the existing view is resynced too");
    stream.push(rootsFrame("delta", committed, "3", ROOTS_VALUE));
    await flush();
    assert.strictEqual(b.data("workspace.roots").length, 2);
});

void test("dispose, ready, replace(request_id=1) works on the same physical connection", async () => {
    const h = harness();
    new ClientState(h.owner, recordingSink().sink);
    const a = view(h.owner);
    const { stream, connectionId } = await connect(h);
    a.ready();
    a.replace([ROOTS], 1);
    await flush();
    stream.push(rootsFrame("snapshot", 2, "0", ROOTS_VALUE));
    await flush();
    assert.deepStrictEqual(a.bus("subscription_ack").map(record => record.payload), [{ request_id: 1, subscription_revision: 1 }]);
    const controlsBefore = h.transport.controls.length;

    a.dispose();
    await flush();
    const shrink = h.transport.controls[h.transport.controls.length - 1].request;
    assert.ok(h.transport.controls.length > controlsBefore);
    assert.ok(!(shrink.replace ?? []).some(interest => interest.topic === "workspace.roots"), "the merged upstream interests are recomputed");
    a.clear();
    stream.push(rootsFrame("delta", 2, "1", ROOTS_VALUE));
    await flush();
    assert.strictEqual(a.posted.length, 0, "a disposed view receives nothing until it is ready again");
    a.replace([ROOTS], 1);
    await flush();
    assert.strictEqual(h.transport.controls.length, controlsBefore + 1, "control before ready is ignored");

    a.ready();
    assert.deepStrictEqual(a.bus("hello").map(record => (record.payload as { connection_id: string }).connection_id), [connectionId], "hello is replayed on the existing stream");
    a.repeatReady();
    assert.strictEqual(a.bus("hello").length, 1, "a duplicate ready cannot reset the port");
    assert.strictEqual(a.replace([ROOTS], 1), true);
    await flush();
    assert.strictEqual(h.transport.streams.length, 1, "still the same physical connection");
    assert.deepStrictEqual(a.bus("subscription_ack").map(record => record.payload), [{ request_id: 1, subscription_revision: 1 }], "a restarted request sequence is accepted on a fresh logical port");
    stream.push(rootsFrame("snapshot", h.transport.revisionOf(connectionId), "0", ROOTS_VALUE));
    await flush();
    assert.deepStrictEqual(a.data("workspace.roots").map(record => record.type), ["snapshot"]);
    assert.deepStrictEqual(stamp(a.data("workspace.roots")), [1]);
});

void test("a chunk sequence started under an older revision is never mixed into the new generation", async () => {
    const h = harness();
    const a = view(h.owner);
    const { stream, connectionId } = await connect(h);
    a.ready();
    a.replace([ROOTS], 1);
    await flush();
    const frames = corpus.records.filter(record => record.topic === "workspace.roots" && String(record.type).startsWith("snapshot_"));
    const withRevision = (record: Record<string, unknown>, revision: number) => ({ ...record, subscription_revision: revision });
    stream.push(withRevision(frames[0], 2), withRevision(frames[1], 2));
    await flush();
    assert.deepStrictEqual(a.data("workspace.roots").map(record => record.type), ["snapshot_begin", "snapshot_chunk"]);
    a.replace([ROOTS, THREAD], 2);
    await flush();
    assert.deepStrictEqual(a.bus("subscription_ack").map(record => record.payload).pop(), { request_id: 2, subscription_revision: 2 });
    stream.push(withRevision(frames[2], 2), withRevision(frames[3], 2));
    await flush();
    assert.strictEqual(a.data("workspace.roots").length, 2, "the tail of the old sequence is withheld");
    const resync = h.transport.controls[h.transport.controls.length - 1].request;
    assert.deepStrictEqual(resync.reset, [ROOTS], "a complete fresh sequence is requested");
    const revision = h.transport.revisionOf(connectionId);
    stream.push(...frames.map(record => withRevision(record, revision)));
    await flush();
    const types = a.data("workspace.roots").map(record => record.type);
    assert.deepStrictEqual(types.slice(2), ["snapshot_begin", "snapshot_chunk", "snapshot_chunk", "snapshot_end"]);
    assert.deepStrictEqual(stamp(a.data("workspace.roots")).slice(2), [2, 2, 2, 2], "the new sequence is consistently stamped");
});

void test("frames that beat their acknowledgement are held, then delivered after the ack", async () => {
    const h = harness();
    h.transport.ackMode = "off";
    const a = view(h.owner);
    const { stream } = await connect(h);
    a.ready();
    a.replace([ROOTS], 1);
    await flush();
    stream.push(rootsFrame("snapshot", 1, "0", ROOTS_VALUE), rootsFrame("snapshot", 0, "0", { workspace_roots: ["stale"], project_root: null }));
    await flush();
    assert.deepStrictEqual(a.frames().filter(record => record.topic !== "_bus"), [], "nothing is delivered before the commit");
    h.transport.ack(h.transport.controls[0]);
    await flush();
    const order = a.frames().map(record => record.topic === "_bus" ? String(record.type) : "data");
    assert.deepStrictEqual(order.filter(type => type !== "hello"), ["subscription_ack", "data"]);
    assert.deepStrictEqual((a.data("workspace.roots")[0].payload as { workspace_roots: string[] }).workspace_roots, ["/fixture"], "the stale incarnation is discarded");
});

void test("webview bridge input is validated and fenced by page readiness", async () => {
    const h = harness();
    const v = view(h.owner);
    await connect(h);
    assert.strictEqual(v.relay.handleMessage({ type: "ide/other" }), false, "other messages stay with the sidebar");
    assert.strictEqual(v.relay.handleMessage("text"), false);
    assert.strictEqual(v.replace([ROOTS], 1), true);
    await flush();
    assert.strictEqual(h.transport.controls.length, 0, "no subscription before the page is ready");
    v.ready();
    const rejected = [
        { request_id: 0, replace: [] },
        { request_id: 1, replace: [{ topic: "x", scope: { kind: "project" } }] },
        { request_id: 1, replace: [], token: "secret" },
        { request_id: 1 },
        null,
    ];
    for (const payload of rejected) {
        assert.strictEqual(v.control(payload), true);
    }
    await flush();
    assert.strictEqual(h.transport.controls.length, 0);
    assert.strictEqual(v.logs.filter(line => line.includes("rejected")).length, rejected.length);
    v.relay.dispose();
    assert.strictEqual(v.replace([ROOTS], 1), true);
    await flush();
    assert.strictEqual(h.transport.controls.length, 0, "a replaced page cannot subscribe through its disposed relay");
});

void test("topic errors reach only the interested views; revoked keys leave the union", async () => {
    const h = harness();
    h.transport.ackMode = "off";
    const a = view(h.owner, "a");
    const b = view(h.owner, "b");
    const { stream, connectionId } = await connect(h);
    a.ready();
    b.ready();
    a.replace([SKILLS], 7);
    b.replace([ROOTS], 3);
    await flush();
    const control = h.transport.controls[0];
    assert.strictEqual(control.request.request_id, 1);
    stream.push({ v: 1, topic: "_bus", type: "topic_error", payload: { ...SKILLS, code: "invalid_scope", request_id: 1 } });
    await flush();
    const [error] = a.bus("topic_error");
    assert.deepStrictEqual(error.payload, { ...SKILLS, code: "invalid_scope", request_id: 7 }, "the physical request id is mapped back to the view's own");
    assert.strictEqual(b.bus("topic_error").length, 0);
    h.transport.ack(control);
    await flush();
    const next = h.transport.controls[h.transport.controls.length - 1];
    assert.ok(!(next.request.replace ?? []).some(interest => interest.topic === "chat.skills"), "a rejected key is not re-sent");
    assert.ok((next.request.replace ?? []).some(interest => interest.topic === "workspace.roots"));
    assert.strictEqual(next.request.connection_id, connectionId);
    h.transport.ack(next);
    await flush();
    stream.push({ v: 1, topic: "_bus", type: "topic_error", payload: { ...ROOTS, code: "slow_consumer" } });
    await flush();
    const reset = h.transport.controls[h.transport.controls.length - 1];
    assert.deepStrictEqual(reset.request.reset, [ROOTS], "a slow consumer is resynced, not dropped");
    h.transport.ack(reset);
    await flush();
    stream.push({ v: 1, topic: "_bus", type: "topic_error", payload: { ...ROOTS, code: "revoked" } });
    await flush();
    assert.strictEqual(h.owner.status(), "live", "a keyed revocation is not connection auth failure");
    assert.deepStrictEqual(b.bus("topic_error").at(-1)?.payload, { ...ROOTS, code: "revoked" });
    assert.strictEqual(a.bus("topic_error").length, 1);
    assert.deepStrictEqual(h.transport.controls.at(-1)?.request.replace, []);
});

void test("established keys keep their cursors in every replace so the engine does not resnapshot them", async () => {
    const h = harness();
    const a = view(h.owner, "a");
    const { stream } = await connect(h);
    a.ready();
    a.replace([ROOTS], 1);
    await flush();
    const epoch = corpusRecord(corpus, "workspace.roots", "snapshot").epoch as string;
    stream.push(rootsFrame("snapshot", 1, "0", ROOTS_VALUE), rootsFrame("delta", 1, "1", ROOTS_VALUE));
    await flush();
    a.replace([ROOTS, THREAD], 2);
    await flush();
    const request = h.transport.controls[h.transport.controls.length - 1].request;
    assert.deepStrictEqual(request.replace, [{ ...ROOTS, cursor: { epoch, seq: "1" } }, THREAD]);
    assert.strictEqual(request.reset, undefined);
    a.replace([ROOTS, THREAD], 3);
    a.reset([ROOTS], 4);
    await flush();
    const resync = h.transport.controls[h.transport.controls.length - 1].request;
    assert.deepStrictEqual(resync.reset, [ROOTS], "an explicit resync asks for a fresh snapshot");
    a.replace([ROOTS, THREAD, SKILLS], 5);
    await flush();
    const joined = h.transport.controls[h.transport.controls.length - 1].request;
    assert.strictEqual(joined.replace?.find(interest => interest.topic === "workspace.roots")?.cursor, undefined, "a key still owed its snapshot has no cursor to resume from");
});

void test("a refused key voids the view's request: no acknowledgement, the next request is acknowledged, the connection survives", async () => {
    for (const order of ["error-first", "response-first"] as const) {
        const h = harness();
        h.transport.ackMode = "off";
        const a = view(h.owner, "a");
        const { stream } = await connect(h);
        a.ready();
        a.replace([ROOTS, THREAD], 4);
        await flush();
        const first = h.transport.controls[0];
        assert.deepStrictEqual((first.request.replace ?? []).map(interest => interest.topic), ["workspace.roots", "chat.thread"]);
        const error = { v: 1, topic: "_bus", type: "topic_error", payload: { ...THREAD, code: "not_found", request_id: first.request.request_id } };
        if (order === "error-first") {
            stream.push(error);
            await flush();
            first.respond(404, { code: "not_found" });
        } else {
            first.respond(404, { code: "not_found" });
            await flush();
            assert.strictEqual(h.transport.controls.length, 1, "nothing is re-sent before the refused key is known");
            stream.push(error);
        }
        await flush();
        assert.deepStrictEqual(h.events, ["connected"], order);
        assert.deepStrictEqual(a.bus("topic_error").map(record => record.payload), [{ ...THREAD, code: "not_found", request_id: 4 }], order);
        assert.deepStrictEqual(a.bus("subscription_ack"), [], "a refused request is never acknowledged");
        assert.strictEqual(h.transport.controls.length, 1, "the keys the void request added left the union; nothing is re-sent");
        a.replace([ROOTS], 5);
        await flush();
        const retry = h.transport.controls[1];
        assert.deepStrictEqual((retry.request.replace ?? []).map(interest => interest.topic), ["workspace.roots"], "only the accepted key is subscribed again");
        assert.ok(retry.request.request_id > first.request.request_id);
        stream.push(rootsFrame("snapshot", 1, "0", ROOTS_VALUE));
        await flush();
        assert.strictEqual(a.data("workspace.roots").length, 0, "no frame reaches the view before its acknowledgement");
        h.transport.ack(retry);
        await flush();
        assert.deepStrictEqual(a.bus("subscription_ack").map(record => record.payload), [{ request_id: 5, subscription_revision: 2 }], order);
        assert.deepStrictEqual(a.data("workspace.roots").map(record => record.subscription_revision), [2], "the held snapshot follows the acknowledgement and carries its revision");
        assert.strictEqual(h.clock.pending(), 1, "only the liveness deadline remains; the rejection grace timer is gone");
    }
});

void test("a refusal that names no key is a control failure after one grace period", async () => {
    for (const [status, code, expected] of [[404, "not_found", "failed:unsupported"], [403, "unauthorized", "failed:auth"], [400, "invalid_scope", "failed:control_rejected"]] as const) {
        const h = harness();
        h.transport.ackMode = "off";
        const a = view(h.owner, "a");
        await connect(h);
        a.ready();
        a.replace([THREAD], 1);
        await flush();
        h.transport.controls[0].respond(status, { code });
        await flush();
        assert.deepStrictEqual(h.events, ["connected"], "the grace period is a deadline, not a poll");
        await h.clock.advance(1_999);
        assert.deepStrictEqual(h.events, ["connected"]);
        assert.strictEqual(h.transport.controls.length, 1, "nothing is retried while waiting");
        await h.clock.advance(2);
        assert.deepStrictEqual(h.events, ["connected", expected], `${status}`);
    }
});

void test("unavailable starts a key's state like a snapshot and a later snapshot continues from it", async () => {
    const h = harness();
    const a = view(h.owner, "a");
    const { stream } = await connect(h);
    a.ready();
    a.replace([ROOTS], 1);
    await flush();
    stream.push(rootsFrame("unavailable", 1, "0", { code: "unavailable" }));
    await flush();
    assert.deepStrictEqual(a.data("workspace.roots").map(record => record.type), ["unavailable"]);
    stream.push(rootsFrame("snapshot", 1, "1", ROOTS_VALUE), rootsFrame("delta", 1, "2", ROOTS_VALUE));
    await flush();
    assert.deepStrictEqual(a.data("workspace.roots").map(record => record.type), ["unavailable", "snapshot", "delta"]);
    a.replace([ROOTS, THREAD], 2);
    await flush();
    const cursor = h.transport.controls[h.transport.controls.length - 1].request.replace?.find(interest => interest.topic === "workspace.roots")?.cursor;
    assert.strictEqual(cursor?.seq, "2");
});

void test("native consumer: decode failures reset once per key, unavailable clears, refresh is a coalesced targeted reset", async () => {
    const h = harness();
    const { seen, sink } = recordingSink();
    const state = new ClientState(h.owner, sink, line => h.logs.push(line));
    const early: IndexingRefreshResult[] = [];
    state.refreshIndexing(result => early.push(result));
    assert.deepStrictEqual(early, ["unavailable"], "nothing to refresh before the feed has told us its project");
    const { stream } = await connect(h);
    const indexing = corpusRecord(corpus, "workspace.indexing", "snapshot");
    stream.push({ ...indexing, payload: { schema_version: 1, sections: { indexing: { queued: -1 } } } });
    await flush();
    assert.strictEqual(seen.indexing.length, 0);
    assert.strictEqual(h.logs.length, 1);
    assert.deepStrictEqual(h.transport.controls[1].request.reset, [projectKey("workspace.indexing")]);
    stream.push({ ...indexing, seq: "1", type: "delta", payload: { schema_version: 1, section: "indexing", value: { queued: -2 } } });
    await flush();
    assert.strictEqual(h.transport.controls.length, 2, "no second reset while one is outstanding");
    const revision = h.transport.revisionOf(h.transport.controls[1].request.connection_id);
    stream.push({ ...indexing, seq: "2", subscription_revision: revision });
    await flush();
    assert.strictEqual(seen.indexing[0]?.queued, 4);
    stream.push({ ...indexing, seq: "3", subscription_revision: revision, type: "unavailable", payload: { code: "unavailable" } });
    await flush();
    assert.strictEqual(seen.indexing[seen.indexing.length - 1], null, "an unavailable projection clears the status");

    const results: IndexingRefreshResult[] = [];
    state.refreshIndexing(result => results.push(result));
    state.refreshIndexing(result => results.push(result));
    await flush();
    assert.deepStrictEqual(results, ["requested"], "a refresh while one is pending is coalesced");
    const refresh = h.transport.controls[h.transport.controls.length - 1].request;
    assert.deepStrictEqual(refresh.reset, [projectKey("workspace.indexing")]);
    assert.strictEqual(refresh.replace, undefined, "no dedicated route and no status read");

    h.transport.ackMode = "off";
    state.refreshIndexing(result => results.push(result));
    await flush();
    const pending = h.transport.controls[h.transport.controls.length - 1];
    h.transport.streams[0].push({ v: 1, topic: "_bus", type: "topic_error", payload: { ...projectKey("workspace.indexing"), code: "unavailable", request_id: pending.request.request_id } });
    await flush();
    assert.deepStrictEqual(results, ["requested", "failed"]);
    stream.push({ ...corpusRecord(corpus, "catalog.caps", "snapshot"), subscription_revision: h.transport.revisionOf(h.transport.controls[1].request.connection_id) });
    await flush();
    assert.deepStrictEqual(seen.caps[seen.caps.length - 1], { chat_models: [], chat_default_model: "" });
    state.detached();
    assert.deepStrictEqual(seen.caps[seen.caps.length - 1], null, "detaching clears what had been published");
    const publishedBefore = seen.indexing.length;
    state.detached();
    assert.strictEqual(seen.indexing.length, publishedBefore, "a second detach publishes nothing new");
    state.refreshIndexing(result => results.push(result));
    assert.deepStrictEqual(results[results.length - 1], "unavailable");
});

type LoggedRequest = { method: string; path: string; headers: Record<string, string | string[] | undefined>; body: string };

async function withLoopbackServer(
    protocol: "http" | "http2",
    handlers: {
        onStream: (open: { write(text: string): void; destroy(): void; request: LoggedRequest }) => void;
        onControl: (request: LoggedRequest, reply: (status: number, body: unknown) => void) => void;
        onOther?: (request: LoggedRequest, reply: (status: number, body: unknown, headers?: Record<string, string>) => void) => void;
    },
    exercise: (base: string, requests: LoggedRequest[]) => Promise<void>,
): Promise<void> {
    const requests: LoggedRequest[] = [];
    const sockets = new Set<Socket>();
    const isStream = (method: string, path: string) => method === "GET" && path === "/p/test/v1/event-bus";
    const isControl = (method: string, path: string) => method === "POST" && path === "/p/test/v1/event-bus/control";
    let server: http.Server | http2.Http2Server;
    if (protocol === "http") {
        const instance = http.createServer((request, response) => {
            const logged: LoggedRequest = { method: request.method ?? "", path: request.url ?? "", headers: request.headers, body: "" };
            requests.push(logged);
            const reply = (status: number, body: unknown, headers: Record<string, string> = {}) => {
                response.writeHead(status, { "content-type": "application/json", ...headers });
                response.end(typeof body === "string" ? body : JSON.stringify(body));
            };
            if (isStream(logged.method, logged.path)) {
                response.writeHead(200, { "content-type": "text/event-stream; charset=utf-8" });
                handlers.onStream({ write: text => { response.write(text); }, destroy: () => { request.socket.destroy(); }, request: logged });
            } else if (isControl(logged.method, logged.path)) {
                request.on("data", chunk => { logged.body += String(chunk); });
                request.on("end", () => handlers.onControl(logged, reply));
            } else {
                handlers.onOther?.(logged, reply);
            }
        });
        server = instance;
    } else {
        const instance = http2.createServer();
        instance.on("stream", (stream, headers) => {
            const logged: LoggedRequest = { method: String(headers[":method"]), path: String(headers[":path"]), headers, body: "" };
            requests.push(logged);
            const reply = (status: number, body: unknown, extra: Record<string, string> = {}) => {
                stream.respond({ ":status": status, "content-type": "application/json", ...extra });
                stream.end(typeof body === "string" ? body : JSON.stringify(body));
            };
            if (isStream(logged.method, logged.path)) {
                stream.respond({ ":status": 200, "content-type": "text/event-stream" });
                handlers.onStream({ write: text => { stream.write(text); }, destroy: () => { stream.close(http2.constants.NGHTTP2_CANCEL); }, request: logged });
            } else if (isControl(logged.method, logged.path)) {
                stream.on("data", chunk => { logged.body += String(chunk); });
                stream.on("end", () => handlers.onControl(logged, reply));
            } else {
                handlers.onOther?.(logged, reply);
            }
        });
        server = instance;
    }
    server.on("connection", (socket: Socket) => { sockets.add(socket); socket.once("close", () => sockets.delete(socket)); });
    server.listen(0, "127.0.0.1");
    await once(server, "listening");
    const address = server.address();
    assert.ok(address && typeof address !== "string");
    let deadline: ReturnType<typeof setTimeout> | undefined;
    try {
        await Promise.race([
            exercise(`${protocol}://127.0.0.1:${address.port}`, requests),
            new Promise<void>((_, reject) => { deadline = setTimeout(() => reject(new Error(`${protocol} loopback test did not complete`)), 8_000); }),
        ]);
    } finally {
        clearTimeout(deadline);
        for (const socket of sockets) { socket.destroy(); }
        await new Promise<void>(resolve => { server.close(() => resolve()); });
    }
}

function deferred<T = void>() {
    let resolve!: (value: T) => void;
    const promise = new Promise<T>(done => { resolve = done; });
    return { resolve, promise };
}

for (const protocol of ["http", "http2"] as const) {
    void test(`${protocol} loopback: Bearer, one stream, resume after a peer reset, and no other request ever`, async () => {
        let connections = 0;
        let streamWrite: ((text: string) => void) | undefined;
        let streamDestroy: (() => void) | undefined;
        let revision = 0;
        const controlBodies: Array<Record<string, unknown>> = [];
        const controlSeen = [deferred(), deferred()];
        const write = (record: unknown) => streamWrite?.(`data: ${JSON.stringify(record)}\n\n`);
        await withLoopbackServer(protocol, {
            onStream: open => {
                connections++;
                streamWrite = open.write;
                streamDestroy = open.destroy;
                revision = 0;
                write({ v: 1, topic: "_bus", type: "hello", payload: {
                    connection_id: `loopback-${connections}`, identity: { kind: "daemon", instance_id: "d", project_id: "test" },
                    heartbeat_interval_ms: 15000, heartbeat_deadline_ms: 45000,
                } });
            },
            onControl: (request, reply) => {
                const body = JSON.parse(request.body) as { request_id: number };
                controlBodies.push(body as Record<string, unknown>);
                const ack = { request_id: body.request_id, subscription_revision: ++revision };
                write({ v: 1, topic: "_bus", type: "subscription_ack", payload: ack });
                reply(200, ack);
                const indexing = corpusRecord(corpus, "workspace.indexing", "snapshot");
                write({ ...indexing, scope: { kind: "project", project_id: "test" }, subscription_revision: revision, seq: String(connections) });
                controlSeen[connections - 1]?.resolve();
            },
        }, async (base, requests) => {
            const transport = (require("./eventBus/transport") as typeof import("./eventBus/transport")).nodeBusTransport;
            const owner = new BusOwner(transport, {}, { reconnectBaseMs: 5, reconnectCapMs: 20 });
            const indexing: Array<IndexingMetadata | null> = [];
            const seen = deferred();
            new ClientState(owner, { indexing: value => { indexing.push(value); seen.resolve(); } });
            owner.attach({
                streamUrl: `${base}/p/test/v1/event-bus`, controlUrl: `${base}/p/test/v1/event-bus/control`,
                authToken: "loopback-token", expect: "project",
            });
            await controlSeen[0].promise;
            await seen.promise;
            assert.strictEqual(indexing[0]?.queued, 4);
            const [stream, control] = requests;
            assert.strictEqual(stream.method, "GET");
            assert.strictEqual(stream.path, "/p/test/v1/event-bus", "no query string and no token in the URL");
            assert.strictEqual(stream.headers.accept, "text/event-stream");
            assert.strictEqual(stream.headers.authorization, "Bearer loopback-token");
            assert.strictEqual(control.method, "POST");
            assert.strictEqual(control.headers.authorization, "Bearer loopback-token");
            assert.strictEqual(control.headers["content-type"], "application/json");
            assert.ok(!control.body.includes("loopback-token"), "no token in bodies");
            assert.strictEqual(controlBodies[0].connection_id, "loopback-1");
            assert.strictEqual(controlBodies[0].request_id, 1);
            assert.strictEqual(controlBodies[0].reset, undefined);
            assert.strictEqual((controlBodies[0].replace as unknown[]).length, NATIVE_TOPICS.length);
            assert.ok(!(controlBodies[0].replace as Array<{ cursor?: unknown }>).some(interest => interest.cursor), "a first connection has no cursors");

            streamDestroy?.();
            await controlSeen[1].promise;
            assert.strictEqual(connections, 2, "the owner reconnected once");
            const resumed = (controlBodies[1].replace as Array<{ topic: string; cursor?: { epoch: string; seq: string } }>).find(interest => interest.topic === "workspace.indexing");
            assert.deepStrictEqual(resumed?.cursor, { epoch: "a", seq: "1" }, "reconnect resumes from the last contiguous cursor");
            assert.strictEqual(controlBodies[1].connection_id, "loopback-2");
            assert.strictEqual(controlBodies[1].request_id, 1);
            const paths = new Set(requests.map(request => `${request.method} ${request.path}`));
            assert.deepStrictEqual([...paths].sort(), ["GET /p/test/v1/event-bus", "POST /p/test/v1/event-bus/control"],
                "no caps, ping, build_info, customization, status or any other state read");
            owner.dispose();
        });
    });
}


async function listen(server: http.Server | http2.Http2Server): Promise<{ base: string; sockets: Set<Socket>; stop: () => Promise<void> }> {
    const sockets = new Set<Socket>();
    server.on("connection", (socket: Socket) => { sockets.add(socket); socket.once("close", () => sockets.delete(socket)); });
    server.listen(0, "127.0.0.1");
    await once(server, "listening");
    const address = server.address();
    assert.ok(address && typeof address !== "string");
    return {
        base: `127.0.0.1:${address.port}`,
        sockets,
        stop: async () => {
            for (const socket of sockets) { socket.destroy(); }
            await new Promise<void>(resolve => { server.close(() => resolve()); });
        },
    };
}

void test("loopback: terminal statuses stop at one request and keep credentials on one origin", async () => {
    const transport = (require("./eventBus/transport") as typeof import("./eventBus/transport")).nodeBusTransport;
    for (const [status, type, expected] of [
        [401, "application/json", "failed:auth"], [403, "application/json", "failed:auth"],
        [404, "application/json", "failed:unsupported"], [405, "application/json", "failed:unsupported"],
        [200, "text/html", "failed:unsupported"],
    ] as const) {
        const seen: http.IncomingHttpHeaders[] = [];
        const server = http.createServer((request, response) => { seen.push(request.headers); response.writeHead(status, { "content-type": type }); response.end("{}"); });
        const { base, stop } = await listen(server);
        try {
            const failed = deferred<string>();
            const owner = new BusOwner(transport, { failed: failure => failed.resolve(`failed:${failure.kind}`) }, { reconnectBaseMs: 2, reconnectCapMs: 4 });
            owner.attach({ streamUrl: `http://${base}/v1/event-bus`, controlUrl: `http://${base}/v1/event-bus/control`, authToken: "t", expect: "project" });
            assert.strictEqual(await failed.promise, expected, `HTTP ${status} ${type}`);
            await new Promise<void>(resolve => setTimeout(resolve, 30));
            assert.strictEqual(seen.length, 1, `HTTP ${status} is never retried`);
            assert.strictEqual(seen[0].authorization, "Bearer t");
            owner.dispose();
        } finally { await stop(); }
    }
    let attempts = 0;
    const flaky = http.createServer((_request, response) => { attempts++; response.writeHead(503); response.end(); });
    const { base, stop } = await listen(flaky);
    try {
        const failed = deferred<string>();
        const owner = new BusOwner(transport, { failed: failure => failed.resolve(`failed:${failure.kind}`) }, { reconnectBaseMs: 2, reconnectCapMs: 4, escalateAfter: 3 });
        owner.attach({ streamUrl: `http://${base}/v1/event-bus`, controlUrl: `http://${base}/v1/event-bus/control`, expect: "project" });
        assert.strictEqual(await failed.promise, "failed:unreachable");
        assert.strictEqual(attempts, 3, "transient failures are retried a bounded number of times, then escalated");
        owner.dispose();
    } finally { await stop(); }

    let targetRequests = 0;
    const target = http.createServer((_request, response) => { targetRequests++; response.end(); });
    const targetServer = await listen(target);
    const source = http.createServer((_request, response) => { response.writeHead(302, { location: `http://${targetServer.base}/` }); response.end(); });
    const sourceServer = await listen(source);
    try {
        const handle = transport.openStream({ streamUrl: `http://${sourceServer.base}/v1/event-bus`, controlUrl: "", authToken: "t", expect: "project" });
        await assert.rejects(handle.chunks, (error: Error & { status?: number }) => error.status === 302);
        const posted = transport.postControl({ streamUrl: "", controlUrl: `http://${sourceServer.base}/v1/event-bus/control`, authToken: "t", expect: "project" }, "{}");
        assert.strictEqual((await posted.response).status, 302, "redirects are surfaced, never followed");
        assert.strictEqual(targetRequests, 0);
        handle.close();
    } finally { await sourceServer.stop(); await targetServer.stop(); }
});

async function withFakeTimers(body: (timers: Map<object, { callback: () => void; delay: number }>) => Promise<void>): Promise<void> {
    const originalSetTimeout = global.setTimeout;
    const originalClearTimeout = global.clearTimeout;
    const timers = new Map<object, { callback: () => void; delay: number }>();
    global.setTimeout = ((callback: () => void, delay: number) => {
        const timer = {};
        timers.set(timer, { callback, delay });
        return timer;
    }) as unknown as typeof setTimeout;
    global.clearTimeout = ((timer: object) => timers.delete(timer)) as unknown as typeof clearTimeout;
    try {
        await body(timers);
    } finally {
        global.setTimeout = originalSetTimeout;
        global.clearTimeout = originalClearTimeout;
    }
}

for (const protocol of ["http", "http2"] as const) {
    for (const timeout of [false, true]) {
        void test(`${protocol}: a held response ${timeout ? "times out after 10 s" : "is closed on request"} and tears the transport down`, async () => {
            const transport = (require("./eventBus/transport") as typeof import("./eventBus/transport")).nodeBusTransport;
            const requested = deferred();
            const disconnected = deferred();
            const server = protocol === "http" ? http.createServer() : http2.createServer();
            server.once("connection", (socket: Socket) => { socket.once("close", disconnected.resolve); });
            server.on(protocol === "http" ? "request" : "stream", () => requested.resolve());
            const { base, stop } = await listen(server);
            try {
                await withFakeTimers(async timers => {
                    const url = `${protocol}://${base}/v1/event-bus`;
                    const stream = transport.openStream({ streamUrl: url, controlUrl: url, expect: "project" });
                    const rejected = assert.rejects(stream.chunks, timeout ? /Timed out/ : /closed/);
                    await requested.promise;
                    assert.deepStrictEqual([...timers.values()].map(timer => timer.delay), [10_000], "the header wait is bounded");
                    if (timeout) { [...timers.values()][0].callback(); } else { stream.close(); }
                    await rejected;
                    await disconnected.promise;
                    assert.deepStrictEqual([...timers.values()].map(timer => timer.delay), [], "no timer outlives the transport");
                });
            } finally { await stop(); }
        });
    }
}

void test("control POST is bounded by a deadline and can be cancelled", async () => {
    const transport = (require("./eventBus/transport") as typeof import("./eventBus/transport")).nodeBusTransport;
    for (const cancel of [false, true]) {
        const requested = deferred();
        const server = http.createServer(() => { requested.resolve(); });
        const { base, stop } = await listen(server);
        try {
            await withFakeTimers(async timers => {
                const handle = transport.postControl({ streamUrl: "", controlUrl: `http://${base}/v1/event-bus/control`, expect: "project" }, "{}");
                const rejected = assert.rejects(handle.response, cancel ? /cancelled/ : /Timed out/);
                await requested.promise;
                assert.deepStrictEqual([...timers.values()].map(timer => timer.delay), [10_000]);
                if (cancel) { handle.cancel(); } else { [...timers.values()][0].callback(); }
                await rejected;
                assert.strictEqual(timers.size, 0);
            });
        } finally { await stop(); }
    }
});

void test("native document handoff retires only owned opens and attachment memberships", async () => {
    const h = harness();
    const native = h.owner.openPort({ name: "indexer", view: false, onFrame: () => {} });
    const first = await connect(h);
    const nativeTopic = projectKey("workspace.indexing");
    native.control({ request_id: 1, replace: [nativeTopic] });
    await flush();
    const posted: import("./eventBus/relay").BusBridgeMessage[] = [];
    const relay = new ViewRelay(h.owner, message => posted.push(message));
    const ready = (openId: number) => relay.handleMessage({ type: "eventBus/ready", openId });
    const opened = () => posted.filter(message => message.type === "eventBus/opened").at(-1)!;
    const control = (session: ReturnType<typeof opened>, connectionId: string, topic: ReturnType<typeof projectKey>, request_id: number) =>
        relay.handleMessage({ ...session, type: "eventBus/control", connectionId, payload: { request_id, replace: [topic] } });
    ready(2);
    const a = opened();
    relay.handleMessage({ type: "eventBus/cancelOpen", openId: 3 });
    ready(1); ready(2); ready(3);
    assert.equal(opened(), a, "lower, duplicate and aborted opens cannot replace A");
    h.transport.ackMode = "off";
    control(a, first.connectionId, ROOTS, 5);
    await flush();
    const old = h.transport.controls.at(-1)!;
    assert.ok(old.request.replace?.some(key => key.topic === ROOTS.topic));
    h.owner.detach();
    assert.equal(posted.at(-1)?.type, "eventBus/attachment");
    assert.ok(old.cancelled);
    h.owner.attach(ENDPOINT);
    const second = h.transport.hello(h.transport.streams[1], { projectId: "second" });
    await flush();
    const nativeRebind = h.transport.controls.at(-1)!;
    assert.deepEqual(nativeRebind.request.replace, [nativeTopic]);
    ready(4);
    const b = opened();
    assert.notEqual(b.sessionId, a.sessionId);
    assert.deepEqual(posted.slice(-2).map(message => message.type), ["eventBus/opened", "eventBus/frame"]);
    relay.handleMessage({ ...a, type: "eventBus/dispose" });
    control(a, first.connectionId, ROOTS, 6);
    h.transport.ack(old);
    h.transport.ack(nativeRebind);
    control(b, second, projectKey("workspace.roots", "second"), 1);
    await flush();
    const next = h.transport.controls.at(-1)!;
    assert.equal(next.request.connection_id, second);
    assert.deepEqual(next.request.replace, [nativeTopic, projectKey("workspace.roots", "second")]);
    h.transport.ack(next);
    await flush();
    assert.ok(posted.some(message => message.type === "eventBus/frame" && message.sessionId === b.sessionId &&
        message.payload.topic === "_bus" && message.payload.type === "subscription_ack" && message.payload.payload.request_id === 1));
    assert.equal(h.transport.streams.length, 2);
    relay.dispose();
    h.owner.dispose();
});
