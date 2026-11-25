/* eslint-disable @typescript-eslint/no-explicit-any, @typescript-eslint/naming-convention */
import * as assert from "assert";
import { EventEmitter } from "events";
import { WorkspaceBusyError } from "./refactDaemon";
import { backendConfigForStatus } from "./backendStatus";
import { FakeBusTransport, FakeClock, flush, frame, type FakeStream } from "./eventBus/testSupport";
import { BusHttpError } from "./eventBus/transport";

type Scenario = {
    mode: string;
    debug?: boolean;
    folders: any[];
    port: number;
    projectId: string;
    authToken: string;
    workerPid: number;
    localVersion: string | undefined;
};

// Load the actual lifecycle class with inert IDE/network dependencies. No engine, socket, filesystem
// discovery, process or HTTP request escapes these mocks: the event bus is a loopback trace.
async function withBlob(run: (c: any) => Promise<void>): Promise<void> {
    const moduleLoader = require("module") as any;
    const originalLoad = moduleLoader._load;
    const originalTimeout = global.setTimeout;
    const originalClear = global.clearTimeout;
    const originalPanel = global.side_panel;
    const originalBar = global.status_bar;
    const originalTabs = global.open_chat_tabs;
    const originalCaps = global.have_caps;
    const originalModels = global.chat_models;
    const originalDefaultModel = global.chat_default_model;
    const originalToolbox = global.toolbox_config;
    const timers = new Map<object, { callback: () => void; ms: number }>();
    const calls = { resolve: 0, find: 0, download: 0, ensure: 0, open: 0 };
    const state: Scenario = {
        mode: "ready", folders: [], port: 9234, projectId: "test / one", authToken: "test-local-token", workerPid: 100, localVersion: "8.8.0",
    };
    const releases: { ready?: () => void; open?: () => void } = {};
    const snapshots: any[] = [];
    const socketErrors: string[] = [];
    const httpRequests: string[] = [];
    const statusIndexing: unknown[] = [];
    const quickActions: string[][] = [];
    const registered = { count: 0 };
    const activeDocuments: unknown[] = [];
    const bus = new FakeBusTransport();
    const busClock = new FakeClock();
    let blob: any;
    class FakeRequest {
        constructor(readonly url: string, readonly init: unknown) {}
    }
    class FakeSocket extends EventEmitter {
        destroyed = false;
        connect() {
            if (state.mode === "connection_refused") {
                this.emit("error", new Error("connect ECONNREFUSED"));
                this.emit("close");
                return;
            }
            this.emit("connect");
        }
        destroy() { this.destroyed = true; }
    }
    class FakeClient {
        start() { return { dispose() {} }; }
        async onReady() {
            if (state.mode === "lsp_failure") { throw new Error("LSP initialization failed"); }
            if (state.mode === "ready_deferred") { await new Promise<void>(resolve => { releases.ready = resolve; }); }
        }
        async stop() {}
    }
    const daemon = {
        ...require("./refactDaemon"),
        daemonEndpoints: () => [],
        sha256OfFile: async () => "inert-hash",
        findExistingDaemon: async () => {
            calls.find++;
            return state.mode === "missing" || state.mode === "ensure_failure" ? undefined : { port: state.port, version: "8.9.0", authToken: state.authToken };
        },
        ensureDaemon: async () => { calls.ensure++; throw new Error("ensure failed"); },
        openProject: async () => {
            calls.open++;
            if (state.mode === "busy") {
                throw new WorkspaceBusyError({ code: "workspace_busy", holderPid: 4082485, holderHttpPort: 8005 });
            }
            if (state.mode === "generic") { throw new Error("SECRET_SENTINEL /private/path?token=secret"); }
            if (state.mode === "deferred") {
                await new Promise<void>(resolve => { releases.open = resolve; });
                throw new Error("obsolete failure");
            }
            return { project_id: state.projectId, worker: { lsp_port: 9001, pid: state.workerPid } };
        },
    };
    const mocks: Record<string, any> = {
        vscode: {
            workspace: {
                get workspaceFolders() { return state.folders; },
                getConfiguration: () => ({
                    get: (key: string) => key === "refactai.daemonPort" ? state.port : key === "refactai.xDebug" ? state.debug : undefined,
                    inspect: () => undefined,
                }),
            },
            window: { createOutputChannel: () => ({}), showWarningMessage: () => undefined },
            extensions: { getExtension: () => ({ packageJSON: { version: "8.7.0" } }) },
        },
        "vscode-languageclient/node": { LanguageClient: FakeClient, RevealOutputChannelOn: { Error: 1 } },
        net: { Socket: FakeSocket },
        "fetch-h2": {
            Request: FakeRequest,
            fetch: async (request: FakeRequest) => { httpRequests.push(request.url); return { status: 200, json: async () => ({}) }; },
            disconnectAll: async () => undefined,
        },
        "./fetchAPI": { lsp_set_active_document: (editor: unknown) => { activeDocuments.push(editor); } },
        "./rconsoleCommands": { register_commands: async () => { registered.count++; } },
        "./quickProvider": { QuickActionProvider: { updateActions: async (commands: Record<string, unknown>) => { quickActions.push(Object.keys(commands)); } } },
        "./refactPathRegistration": {},
        "./refactDaemon": daemon,
        "./refactBinaryResolver": {
            resolveLocalRefactBinaryDetailedOrNull: async () => {
                calls.resolve++;
                if (state.mode === "resolution_failure") { throw new Error("resolution failed"); }
                return { binPath: "/inert/refact", version: state.localVersion };
            },
            resolveCompatibleSharedRefactBinaryOrNull: async () => null,
            resolveRefactBinaryDetailed: async () => { calls.download++; return { binPath: "/inert/refact" }; },
            isSharedRefactBinaryPath: () => false,
        },
    };
    const modulePath = require.resolve("./launchRust");
    const previousModule = require.cache[modulePath];
    try {
        moduleLoader._load = function(request: string, parent: any, isMain: boolean) {
            if (parent?.filename === modulePath && request in mocks) { return mocks[request]; }
            return originalLoad.call(this, request, parent, isMain);
        };
        global.setTimeout = ((callback: () => void, ms: number) => {
            const id = {};
            timers.set(id, { callback, ms });
            return id;
        }) as any;
        global.clearTimeout = ((id: object) => { timers.delete(id); }) as any;
        global.status_bar = {
            choose_color() {},
            set_socket_error(_failed: boolean, description: string) { socketErrors.push(description); },
            update_indexing_status(value: unknown) { statusIndexing.push(value); },
        } as any;
        global.open_chat_tabs = [];
        global.side_panel = { handleSettingsChange: () => {
            if (blob) { snapshots.push({ ...backendConfigForStatus(blob.backend_status(), blob.connection_issue()), daemonPort: blob.daemon_control_port(), runtimeVersions: blob.runtime_versions() }); }
        } } as any;
        delete require.cache[modulePath];
        const { RustBinaryBlob } = require("./launchRust") as typeof import("./launchRust");
        blob = new RustBinaryBlob("/inert/assets", undefined, { transport: bus, clock: busClock });
        assert.deepStrictEqual(blob.project_settings(), { ast: true, codegraph: true, ast_max_files: 35000, codegraph_max_files: 35000 });
        const scope = () => ({ kind: "project", project_id: state.projectId }) as any;
        const context = {
            blob, bus, busClock, timers, calls, state, releases, snapshots, socketErrors, httpRequests, statusIndexing, quickActions, registered, activeDocuments,
            flush: async () => { for (let n = 0; n < 40; n++) { await Promise.resolve(); } await flush(); },
            fireRetry: async () => {
                const entry = [...timers.entries()].find(([id]) => id === blob.reconnectTimer);
                assert.ok(entry, "a bounded reconnect timer exists");
                timers.delete(entry[0]);
                entry[1].callback();
                await context.flush();
            },
            attachBus: async (projectId = state.projectId): Promise<FakeStream> => {
                const stream = bus.streams[bus.streams.length - 1];
                bus.hello(stream, { kind: "daemon", projectId });
                await context.flush();
                return stream;
            },
            nativeFrames: (revision = 1) => [
                frame("engine.identity", scope(), "snapshot", "0", revision, { kind: "worker", instance_id: "worker-1", project_id: state.projectId, version: "9.0.0" }),
                frame("worker.health", scope(), "snapshot", "0", revision, { state: "ready", instance_id: "worker-1" }),
                frame("workspace.indexing", scope(), "snapshot", "0", revision, { schema_version: 1, sections: { indexing: {
                    counts: null, queued: 4, cross_file_edges: null, cross_file_ready: false, throughput_files_per_min: 0, eta_seconds: null, state: "indexing", parse_failures: null,
                } } }),
                frame("catalog.caps", scope(), "snapshot", "0", revision, { schema_version: 1, sections: { caps: { caps_version: 1, chat_models: { "model-a": {} }, chat_default_model: "model-a" } } }),
                frame("catalog.customization", scope(), "snapshot", "0", revision, {
                    system_prompts: {}, code_lens: { lens: { label: "Lens" } },
                    toolbox_commands: { explain: { description: "Explain", messages: [], selection_needed: [], selection_unwanted: false, insert_at_cursor: false } },
                }),
            ],
            healthFrame: (seq: string, health: string, revision = 1) => frame("worker.health", scope(), "delta", seq, revision, { state: health, instance_id: health === "starting" ? null : "worker-1" }),
            attachWorkspace: async () => {
                state.folders = [{ uri: { scheme: "file", fsPath: "/inert/workspace" } }];
                await blob.launch();
                assert.strictEqual(blob.backend_status(), "ready");
                const stream = await context.attachBus();
                for (const record of context.nativeFrames()) { stream.push(record); }
                await context.flush();
                return stream;
            },
        };
        await run(context);
        assert.deepStrictEqual(httpRequests, [], "no caps, ping, build_info, customization or status request is ever made");
    } finally {
        moduleLoader._load = originalLoad;
        global.setTimeout = originalTimeout;
        global.clearTimeout = originalClear;
        global.side_panel = originalPanel;
        global.status_bar = originalBar;
        global.open_chat_tabs = originalTabs;
        global.have_caps = originalCaps;
        global.chat_models = originalModels;
        global.chat_default_model = originalDefaultModel;
        global.toolbox_config = originalToolbox;
        if (previousModule) { require.cache[modulePath] = previousModule; } else { delete require.cache[modulePath]; }
    }
}

export async function runRustBinaryBlobLifecycleTests() {
    await withBlob(async c => {
        const { blob, timers, calls, state, bus } = c;
        await blob.launch();
        assert.deepStrictEqual(blob.connection_issue(), { code: "workspace_required" });
        assert.deepStrictEqual(calls, { resolve: 0, find: 0, download: 0, ensure: 0, open: 0 });
        assert.strictEqual(timers.size, 0);
        const refreshResults: string[] = [];
        const refresh = () => blob.refresh_indexing_status((result: string) => refreshResults.push(result));
        await refresh();
        assert.deepStrictEqual(refreshResults.splice(0), ["unavailable"]);
        assert.strictEqual(bus.streams.length, 0);
        state.folders = [{ uri: { scheme: "file", fsPath: "/inert/workspace" } }];
        blob.workspace_folders_changed();
        blob.workspace_folders_changed();
        await c.flush();
        assert.strictEqual(calls.open, 1, "multiple webviews request only one folder-transition attach");
        assert.strictEqual(blob.backend_status(), "ready");
        assert.strictEqual(blob.connection_issue(), null);
        await c.flush();
        const versions = blob.runtime_versions();
        assert.strictEqual(versions.requestedVersion, "8.7.0");
        assert.strictEqual(versions.plugin.version, "8.7.0");
        assert.strictEqual(versions.selected.version, "8.8.0");
        assert.strictEqual(versions.daemon.version, "8.9.0");
        assert.strictEqual(versions.worker, null, "the worker version arrives with its identity topic, not a request");
        assert.strictEqual(versions.installed, null);
        assert.strictEqual(versions.staged, null);

        assert.strictEqual(bus.streams.length, 1, "exactly one native connection per attachment");
        const firstProject = `http://127.0.0.1:${state.port}/p/test%20%2F%20one/v1/event-bus`;
        assert.deepStrictEqual(bus.streams[0].endpoint, { streamUrl: firstProject, controlUrl: `${firstProject}/control`, expect: "project", authToken: "test-local-token" });
        const readySocket = blob.lsp_socket;
        const stream = await c.attachBus();
        for (const record of c.nativeFrames()) { stream.push(record); }
        await c.flush();
        const live = blob.runtime_versions();
        assert.strictEqual(live.worker.version, "9.0.0");
        assert.strictEqual(live.worker.commit, null);
        assert.strictEqual(live.worker.state, "observed");
        live.worker.version = "mutated";
        assert.strictEqual(blob.runtime_versions().worker.version, "9.0.0");
        assert.deepStrictEqual(global.chat_models, ["model-a"]);
        assert.strictEqual(global.chat_default_model, "model-a");
        assert.strictEqual(global.have_caps, true);
        assert.deepStrictEqual(Object.keys((global.toolbox_config as any).toolbox_commands), ["explain"]);
        assert.deepStrictEqual(blob.customization().code_lens, { lens: { label: "Lens" } });
        assert.deepStrictEqual(c.quickActions, [["explain"]]);
        assert.strictEqual(c.registered.count, 1);
        assert.strictEqual((c.statusIndexing[c.statusIndexing.length - 1] as any).queued, 4, "indexing reaches the status bar through the same owner");
        assert.strictEqual(bus.controls.length, 1, "caps, customization, identity, health and indexing share one subscription");

        await refresh();
        await c.flush();
        assert.deepStrictEqual(refreshResults.splice(0), ["requested"]);
        const lastControl = () => bus.controls[bus.controls.length - 1];
        assert.deepStrictEqual(lastControl().request.reset, [{ topic: "workspace.indexing", scope: { kind: "project", project_id: "test / one" } }]);
        assert.strictEqual(lastControl().request.replace, undefined, "refresh is a targeted bus control, not a status read");
        assert.strictEqual(bus.streams.length, 1, "refresh leaves the open stream alone");
        assert.strictEqual(calls.open, 1, "refresh does not reopen the project");

        bus.ackMode = "off";
        const controlsBefore = bus.controls.length;
        await refresh();
        await c.flush();
        await refresh();
        await c.flush();
        assert.strictEqual(bus.controls.length, controlsBefore + 1, "duplicate command while a refresh is pending is coalesced");
        const pendingRefresh = lastControl();
        readySocket.emit("close");
        assert.deepStrictEqual(refreshResults.splice(0), ["unavailable"], "socket close ends its pending refresh once");
        assert.ok(pendingRefresh.cancelled, "socket close cancels its pending control");
        assert.strictEqual(bus.streams[0].closed, true, "socket close cancels its feed");
        assert.strictEqual(blob.backend_status(), "connecting", "normal ready socket close remains transient");
        assert.strictEqual(blob.connection_issue(), null);
        assert.strictEqual(blob.runtime_versions().worker.state, "last_observed");
        assert.strictEqual(global.have_caps, false);
        state.mode = "missing";
        await c.fireRetry();
        assert.strictEqual(calls.ensure, 0, "automatic reconnect never upgrades/replaces an incompatible daemon");
        assert.strictEqual(calls.download, 0);
        assert.strictEqual(timers.size, 0);

        state.mode = "ensure_failure";
        await blob.settings_changed();
        assert.strictEqual(calls.ensure, 1);
        assert.strictEqual(timers.size, 0, "daemon startup failure requires an explicit action");
        state.mode = "generic";
        await blob.settings_changed();
        assert.strictEqual(blob.connection_issue().stage, "project_open");
        assert.ok(c.socketErrors.every((value: string) => !value.includes("SECRET_SENTINEL") && !value.includes("token=secret")));
        assert.strictEqual(timers.size, 0, "generic project-open failure never retries automatically");
        state.mode = "resolution_failure";
        await blob.settings_changed();
        assert.strictEqual(blob.connection_issue().stage, "engine_resolution");
        assert.strictEqual(timers.size, 0, "resolution failure never redownloads automatically");
        state.mode = "lsp_failure";
        await blob.settings_changed();
        assert.strictEqual(blob.connection_issue().stage, "lsp_attach");
        assert.ok(timers.size > 0, "actual LSP attach failure retains automatic recovery");
        state.mode = "ready";
        state.projectId = "replacement";
        state.authToken = "replacement-token";
        const streamsBeforeReplacement = bus.streams.length;
        await c.fireRetry();
        assert.strictEqual(blob.backend_status(), "ready");
        assert.strictEqual(bus.streams.length, streamsBeforeReplacement + 1, "the replacement opens exactly one feed");
        const replacementStream = bus.streams[bus.streams.length - 1];
        assert.strictEqual(replacementStream.endpoint.streamUrl, `http://127.0.0.1:${state.port}/p/replacement/v1/event-bus`);
        assert.strictEqual(replacementStream.endpoint.authToken, "replacement-token");
        bus.ackMode = "stream-first";
        await c.attachBus("replacement");
        await refresh();
        await c.flush();
        assert.deepStrictEqual(refreshResults.splice(0), ["requested"]);
        assert.deepStrictEqual(lastControl().request.reset, [{ topic: "workspace.indexing", scope: { kind: "project", project_id: "replacement" } }]);
        assert.strictEqual(lastControl().endpoint.authToken, "replacement-token");

        bus.ackMode = "off";
        await refresh();
        await c.flush();
        const lateControl = lastControl();
        const streamsBeforePidChange = bus.streams.length;
        state.workerPid++;
        await blob.reopen_primary_project();
        assert.deepStrictEqual(refreshResults.splice(0), ["unavailable"], "worker replacement cancels a pending refresh even when the project URL and token are unchanged");
        assert.strictEqual(bus.streams[streamsBeforePidChange - 1].closed, true);
        assert.strictEqual(bus.streams.length, streamsBeforePidChange + 1, "the replaced worker gets one new feed");
        bus.ack(lateControl);
        await c.flush();
        assert.deepStrictEqual(refreshResults, [], "late completion never reports to the new attachment");
        bus.ackMode = "stream-first";

        state.mode = "busy";
        await blob.settings_changed();
        assert.strictEqual(blob.get_port(), 0);
        assert.strictEqual(blob.rust_url(), "");
        assert.strictEqual(blob.browser_url(), "");
        assert.ok([...timers.values()].every(timer => timer.ms >= 5000));
        c.snapshots.length = 0;
        await c.fireRetry();
        assert.ok(c.snapshots.length > 0);
        assert.ok(c.snapshots.every((snapshot: any) => snapshot.connectionIssue?.code === "workspace_busy" && !snapshot.backendReady), "busy issue survives all timer retry broadcasts");
        assert.strictEqual(calls.ensure, 1);
        state.mode = "ready";
        await c.fireRetry();
        assert.strictEqual(blob.backend_status(), "ready");
        assert.strictEqual(blob.connection_issue(), null);

        state.mode = "deferred";
        const obsolete = blob.settings_changed();
        await c.flush();
        assert.ok(c.releases.open);
        state.port = 9345;
        const current = blob.settings_changed();
        state.mode = "ready";
        c.snapshots.length = 0;
        c.releases.open!();
        await obsolete;
        await current;
        assert.ok(c.snapshots.every((snapshot: any) => snapshot.connectionStatus !== "failed"), "stale generation cannot publish its failure");
        assert.strictEqual(c.snapshots[0].daemonPort, 9345, "new control port is assigned before connecting broadcast");
        assert.strictEqual(blob.daemon_control_port(), 9345);

        state.localVersion = undefined;
        await blob.settings_changed();
        await c.flush();
        assert.strictEqual(blob.backend_status(), "ready", "a worker that has not announced itself does not block readiness");
        assert.strictEqual(blob.runtime_versions().selected.version, null, "unchecked explicit binary stays unknown");
        assert.strictEqual(blob.runtime_versions().worker, null);
        const afterSettings = await c.attachBus();
        afterSettings.push(frame("engine.identity", { kind: "project", project_id: "replacement" } as any, "snapshot", "0", 1, { kind: "worker", instance_id: 7, project_id: "replacement" }));
        await c.flush();
        assert.strictEqual(blob.backend_status(), "ready", "an invalid identity payload does not block readiness");
        assert.strictEqual(blob.runtime_versions().worker, null);
        const previousStream = bus.streams[bus.streams.length - 1];
        const replacement = blob.settings_changed();
        assert.strictEqual(previousStream.closed, true, "new lifecycle generation cancels its prior stream immediately");
        previousStream.push(frame("engine.identity", { kind: "project", project_id: "replacement" } as any, "snapshot", "0", 1, { kind: "worker", instance_id: "x", project_id: "replacement", version: "STALE" }));
        assert.strictEqual(blob.runtime_versions().worker, null, "explicit settings clears synchronously");
        assert.strictEqual(blob.runtime_versions().daemon, null);
        await replacement;
        await c.flush();
        assert.strictEqual(blob.runtime_versions().worker, null, "a superseded attachment's identity cannot cross generations");
        assert.ok(c.snapshots.every((snapshot: any) => snapshot.runtimeVersions.worker?.version !== "STALE"));

        state.mode = "connection_refused";
        await blob.settings_changed();
        assert.deepStrictEqual(blob.connection_issue(), { code: "engine_start_failed", stage: "lsp_attach" }, "error plus close before connect is a startup failure");
        assert.strictEqual(blob.backend_status(), "failed");
        assert.ok(blob.reconnectTimer, "startup close retains bounded recovery");

        state.mode = "ready_deferred";
        const beforeReady = blob.settings_changed();
        await c.flush();
        const initializingSocket = blob.lsp_socket;
        initializingSocket.emit("close");
        await beforeReady;
        assert.deepStrictEqual(blob.connection_issue(), { code: "engine_start_failed", stage: "lsp_attach" }, "close during onReady is a startup failure");
        c.releases.ready!();
        await c.flush();
        assert.strictEqual(blob.backend_status(), "failed", "late onReady cannot revive closed socket");

        state.mode = "ready";
        const streamsBeforeClose = bus.streams.length;
        await blob.settings_changed();
        await c.flush();
        assert.strictEqual(blob.backend_status(), "ready");
        assert.strictEqual(bus.streams.length, streamsBeforeClose + 1);
        blob.lsp_socket.emit("close");
        assert.strictEqual(blob.backend_status(), "connecting", "close right after ready stays transient");
        assert.strictEqual(blob.connection_issue(), null);
        assert.ok(bus.streams[bus.streams.length - 1].closed);
        console.log("RustBinaryBlob mocked lifecycle: prerequisite, dedup, safe retries, busy persistence, transient close, one feed per attachment and stale generation passed");
    });

    await withBlob(async c => {
        const { blob, calls, state, timers } = c;
        state.folders = [{ uri: { scheme: "file", fsPath: "/inert/busy" } }];
        state.mode = "busy";
        await blob.launch();
        const delays: number[] = [];
        for (let retry = 0; retry < 8; retry++) {
            assert.strictEqual(timers.size, 1);
            delays.push([...timers.values()][0].ms);
            await c.fireRetry();
        }
        assert.deepStrictEqual(delays, [5000, 5000, 5000, 8000, 16000, 30000, 30000, 30000]);
        assert.strictEqual(calls.open, 9);
        state.folders = [{ uri: { scheme: "file", fsPath: "/inert/replacement" } }];
        await c.fireRetry();
        assert.strictEqual(calls.open, 9, "a queued lock retry cannot attach a different workspace before its folder-change event");
        assert.strictEqual(calls.find, 9);
        assert.strictEqual(timers.size, 0);
        assert.strictEqual(calls.ensure, 0);
        blob.workspace_folders_changed();
        await c.flush();
        assert.strictEqual(calls.open, 10, "the new workspace gets its own requested attachment");
        const [queued] = [...timers.values()];
        await blob.terminate();
        queued.callback();
        await c.flush();
        assert.strictEqual(calls.open, 10, "termination fences even an already queued timer callback");
        assert.strictEqual(timers.size, 0);
    });
}

export async function runRustBinaryBlobHealthTests() {
    for (const loss of ["idle", "peer reset"]) {
        await withBlob(async c => {
            const { blob, bus, busClock, statusIndexing } = c;
            const stream = await c.attachWorkspace();
            assert.strictEqual(statusIndexing.at(-1)?.queued, 4);
            if (loss === "idle") { await busClock.advance(45_000); }
            else { stream.fail(new Error("ECONNRESET")); }
            await c.flush();
            assert.strictEqual(statusIndexing.at(-1), null, `${loss} makes indexing unknown`);
            assert.strictEqual(blob.backend_status(), "ready", "transient bus loss does not tear down the LSP connection");
            assert.deepStrictEqual(busClock.delays(), [1000]);
            await busClock.advance(1000);
            const recovered = await c.attachBus();
            assert.strictEqual(bus.controls.at(-1).request.replace.find((interest: { topic: string; cursor?: unknown }) =>
                interest.topic === "workspace.indexing").cursor, undefined, "the cleared indexing projection needs a snapshot, not a cursor");
            assert.strictEqual(statusIndexing.at(-1), null, "hello alone does not restore stale data");
            recovered.push(c.nativeFrames()[2]);
            await c.flush();
            assert.strictEqual(statusIndexing.at(-1)?.queued, 4);
        });
    }

    await withBlob(async c => {
        const { blob, bus, busClock, timers, calls, state } = c;
        state.debug = true;
        bus.openError = () => new BusHttpError(401);
        await blob.launch();
        await c.flush();
        assert.deepStrictEqual(blob.connection_issue(), { code: "engine_start_failed", stage: "health_check" });
        assert.strictEqual(blob.backend_status(), "failed", "debug mode must not impersonate a ready backend");
        const late: unknown[] = [];
        const view = blob.open_bus_view((message: unknown) => late.push(message));
        view.handleMessage({ type: "eventBus/ready", openId: 1 });
        const opened = late[0] as { type: string; openId: number; sessionId: number; attachmentGeneration: number };
        assert.equal(opened.type, "eventBus/opened");
        assert.equal(opened.openId, 1);
        assert.ok(opened.sessionId > 0);
        assert.deepStrictEqual(late[1], { ...opened, type: "eventBus/frame", payload: { v: 1, topic: "_bus", type: "closing", payload: { code: "unauthorized" } } });
        assert.strictEqual(timers.size, 0);
        await busClock.advance(120_000);
        assert.strictEqual(bus.streams.length, 1);
        assert.strictEqual(calls.open, 0, "debug does not start a replacement worker");
        bus.openError = undefined;
        await blob.settings_changed();
        const feed = bus.streams.at(-1);
        bus.hello(feed);
        await c.flush();
        assert.strictEqual(blob.backend_status(), "ready");
        assert.ok(late.slice(2).some(message => (message as { type: string }).type === "eventBus/attachment"));
        view.handleMessage({ type: "eventBus/ready", openId: 2 });
        assert.strictEqual((late.at(-1) as { payload?: { type: string } })?.payload?.type, "hello", "explicit reattach clears the terminal marker");
        view.dispose();
    });

    for (const code of ["unauthorized", "revoked"]) {
        await withBlob(async c => {
            const { blob, bus, busClock, calls, timers } = c;
            const stream = await c.attachWorkspace();
            stream.push({ v: 1, topic: "_bus", type: "closing", payload: { code } });
            await c.flush();
            assert.strictEqual(blob.backend_status(), "failed");
            assert.strictEqual(timers.size, 0, "an explicit authorization closing cannot schedule another project open");
            await busClock.advance(120_000);
            assert.strictEqual(calls.open, 1);
            assert.strictEqual(bus.streams.length, 1);
        });
    }

    for (const status of [401, 404]) {
        await withBlob(async c => {
            const { blob, bus, busClock, timers, calls, state } = c;
            state.folders = [{ uri: { scheme: "file", fsPath: "/inert/workspace" } }];
            bus.openError = () => new BusHttpError(status);
            await blob.launch();
            await c.flush();
            assert.deepStrictEqual(blob.connection_issue(), { code: "engine_start_failed", stage: "health_check" });
            assert.strictEqual(blob.backend_status(), "failed");
            assert.deepStrictEqual([...timers.values()].map(timer => timer.ms), [1000], `HTTP ${status} schedules exactly one recovery`);
            assert.strictEqual(busClock.pending(), 0);
            await c.fireRetry();
            assert.strictEqual(calls.open, 2, "the one recovery re-opens the project");
            assert.strictEqual(bus.streams.length, 2);
            assert.strictEqual(blob.backend_status(), "failed");
            assert.strictEqual(timers.size, 0, `a recovered feed refused again (HTTP ${status}) stays failed`);
            await busClock.advance(120_000);
            assert.strictEqual(bus.streams.length, 2, "terminal bus errors are never retried by the owner");
            assert.strictEqual(calls.open, 2);
        });
    }

    await withBlob(async c => {
        const { blob, bus, timers, calls, state } = c;
        state.folders = [{ uri: { scheme: "file", fsPath: "/inert/workspace" } }];
        bus.openError = () => new BusHttpError(401);
        await blob.launch();
        await c.flush();
        await c.fireRetry();
        assert.strictEqual(calls.open, 2);
        assert.strictEqual(timers.size, 0, "the single recovery of a refused feed is spent");
        await blob.settings_changed();
        await c.flush();
        assert.deepStrictEqual([...timers.values()].map(timer => timer.ms), [1000], "an explicit restart earns a new recovery");
        await c.fireRetry();
        assert.strictEqual(calls.open, 4);
        assert.strictEqual(timers.size, 0);
        assert.strictEqual(blob.backend_status(), "failed");
    });

    await withBlob(async c => {
        const { blob, bus, busClock, timers, calls } = c;
        await c.attachWorkspace();
        assert.strictEqual(calls.open, 1);
        for (const loss of [1, 2]) {
            bus.openError = () => new BusHttpError(401);
            bus.streams[bus.streams.length - 1].end();
            await c.flush();
            await busClock.advance(1_000);
            await c.flush();
            assert.deepStrictEqual([...timers.values()].map(timer => timer.ms), [1000], `loss ${loss} is recovered once`);
            bus.openError = undefined;
            await c.fireRetry();
            await c.attachBus();
            assert.strictEqual(calls.open, 1 + loss, "one project re-open per recovered loss");
            assert.strictEqual(blob.backend_status(), "ready");
        }
    });

    await withBlob(async c => {
        const { blob, bus, busClock, timers, calls } = c;
        await c.attachWorkspace();
        assert.strictEqual(bus.streams.length, 1);
        assert.strictEqual(timers.size, 0, "no lifecycle health timer exists while the bus is healthy");
        bus.openError = (index: number) => (index >= 1 ? Object.assign(new Error("connect ECONNREFUSED"), { code: "ECONNREFUSED" }) : undefined);
        await busClock.advance(44_999);
        assert.strictEqual(blob.backend_status(), "ready");
        assert.strictEqual(bus.streams.length, 1, "heartbeat silence below the deadline changes nothing");
        await busClock.advance(1);
        assert.strictEqual(blob.backend_status(), "ready", "a lost feed alone does not tear down a connected worker");
        assert.strictEqual(blob.runtime_versions().worker.state, "last_observed");
        assert.strictEqual(timers.size, 0, "stream retries run on the owner's own clock");
        assert.ok(busClock.delays()[0] >= 500 && busClock.delays()[0] <= 1000, "first retry is jittered within the cap");
        const delays: number[] = [];
        for (let attempt = 0; attempt < 3; attempt++) {
            const [delay] = busClock.delays();
            delays.push(delay);
            await busClock.advance(delay);
        }
        assert.ok(delays[1] >= 1000 && delays[1] <= 2000 && delays[2] >= 2000 && delays[2] <= 4000, `capped exponential backoff, got ${delays}`);
        assert.strictEqual(bus.streams.length, 4, "three failed reconnects, then the lifecycle takes over");
        assert.deepStrictEqual(blob.connection_issue(), { code: "engine_start_failed", stage: "health_check" });
        assert.strictEqual(blob.backend_status(), "failed");
        assert.strictEqual(blob.lsp_socket, undefined, "recovery disposes the language server socket");
        assert.deepStrictEqual([...timers.values()].map(timer => timer.ms), [1000], "exactly one lifecycle recovery is scheduled, with its own capped backoff");
        await busClock.advance(10 * 60_000);
        assert.strictEqual(bus.streams.length, 4, "the owner stays quiet once recovery belongs to the lifecycle");
        assert.strictEqual(calls.open, 1);

        bus.openError = undefined;
        await c.fireRetry();
        assert.strictEqual(calls.open, 2, "recovery reopens the project through the daemon");
        assert.strictEqual(blob.backend_status(), "ready");
        assert.strictEqual(bus.streams.length, 5, "and attaches one new feed");
        assert.strictEqual(timers.size, 0);
    });

    await withBlob(async c => {
        const { blob, bus, timers } = c;
        const stream = await c.attachWorkspace();
        stream.push(c.healthFrame("1", "starting"), c.healthFrame("2", "draining"));
        await c.flush();
        assert.strictEqual(blob.backend_status(), "ready", "starting and draining are announcements, not failures");
        assert.strictEqual(timers.size, 0);
        stream.push(c.healthFrame("3", "offline"));
        await c.flush();
        assert.strictEqual(blob.backend_status(), "failed");
        assert.deepStrictEqual(blob.connection_issue(), { code: "engine_start_failed", stage: "health_check" });
        assert.deepStrictEqual([...timers.values()].map(timer => timer.ms), [1000]);
        stream.push(c.healthFrame("4", "offline"));
        await c.flush();
        assert.strictEqual(timers.size, 1, "a second offline report cannot schedule a second recovery");
        assert.ok(bus.streams[0].closed);
    });

    await withBlob(async c => {
        const { blob, bus, timers } = c;
        const first = await c.attachWorkspace();
        const replacement = blob.settings_changed();
        await replacement;
        await c.flush();
        assert.ok(first.closed);
        const second = await c.attachBus();
        first.push(c.healthFrame("1", "offline"), { v: 1, topic: "_bus", type: "closing", payload: { code: "revoked" } });
        first.fail(new Error("late failure of a superseded attachment"));
        await c.flush();
        assert.strictEqual(blob.backend_status(), "ready", "an old attachment cannot recover or fail the new one");
        assert.strictEqual(timers.size, 0);
        assert.strictEqual(bus.streams.length, 2);
        assert.ok(!second.closed);
    });

    await withBlob(async c => {
        const { blob, bus, busClock, timers } = c;
        const stream = await c.attachWorkspace();
        await blob.terminate();
        await c.flush();
        assert.ok(stream.closed, "dispose stops the feed");
        assert.strictEqual(busClock.pending(), 0);
        assert.strictEqual(timers.size, 0);
        await busClock.advance(120_000);
        assert.strictEqual(bus.streams.length, 1);
        assert.strictEqual(blob.bus_owner().status(), "disposed");
    });
    console.log("RustBinaryBlob bus liveness: no health timer, one recovery with capped backoff, health topic, generation fencing and dispose passed");
}
