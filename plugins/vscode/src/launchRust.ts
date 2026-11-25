/* eslint-disable @typescript-eslint/naming-convention */
import * as vscode from 'vscode';
import * as fetchH2 from 'fetch-h2';
import * as fetchAPI from "./fetchAPI";
import * as lspClient from 'vscode-languageclient/node';
import * as net from 'net';
import * as path from 'path';
import { register_commands } from './rconsoleCommands';
import { QuickActionProvider } from './quickProvider';
import * as os from 'os';
import * as refactBinary from './refactBinaryResolver';
import * as refactDaemon from './refactDaemon';
import { registerSharedRefactPath } from './refactPathRegistration';
import { backendReadyForStatus, connectionIssueDescription, WorkspaceRequiredError, type RefactConnectionIssue, type RefactBackendConnectionStatus } from './backendStatus';
import {
    lspClientReadyTimeoutMs,
    lspClientStopTimeoutMs,
    lspSocketCloseAction,
    lspSocketConnectTimeoutMs,
    attachStateForDaemonOpenProject,
    browserUrlForBackendStatus,
    connectionIssueForAttachError,
    shouldRunLifecycleGeneration,
} from './launchRustLifecycle';
import {
    ClientState,
    type CapsState,
    type CustomizationState,
    type EngineIdentityState,
    type IndexingRefreshResult,
    type WorkerHealthState,
} from './clientState';
import { BusOwner, type BusClock, type BusFailure, type BusLost } from './eventBus/owner';
import { BUS_CONTROL_PATH, BUS_STREAM_PATH } from './eventBus/protocol';
import { ViewRelay, type BusBridgeMessage } from './eventBus/relay';
import { nodeBusTransport, type BusTransport } from './eventBus/transport';
import { emptyRuntimeVersions, lastObserved, observedVersion, type RuntimeVersions } from './runtimeVersions';

const DEBUG_HTTP_PORT = 8001;
const DEBUG_LSP_PORT = 8002;

type ProjectProxyRequestInit = Omit<Partial<fetchH2.RequestInit>, "headers"> & {
    headers?: Record<string, string>;
};

type OpenPrimaryProjectResult = {
    response: refactDaemon.OpenProjectResponse;
    lspPort: number;
};

export class RustBinaryBlob {
    public asset_path: string;
    public binary_cache_path: string;
    public port: number = 0;
    public project_id: string = "";
    public lsp_port: number = 0;
    private daemon_auth_token: string = "";
    public lsp_disposable: vscode.Disposable | undefined = undefined;
    public lsp_client: lspClient.LanguageClient | undefined = undefined;
    public lsp_socket: net.Socket | undefined = undefined;
    public lsp_client_options: lspClient.LanguageClientOptions;
    private lifecycleQueue: Promise<void> = Promise.resolve();
    private lifecycleGeneration: number = 0;
    private reconnectGeneration: number | undefined = undefined;
    private reconnectTimer: NodeJS.Timeout | undefined = undefined;
    private reconnectAttempts: number = 0;
    private busRecoveryAttempted: boolean = false;
    private openedProjects: Map<string, refactDaemon.OpenProjectResponse> = new Map();
    private primaryWorkspaceRoot?: string;
    private attachState: RefactBackendConnectionStatus = "connecting";
    private connectionIssue: RefactConnectionIssue | null = null;
    private attachStage: RefactConnectionIssue["stage"] = "engine_resolution";
    private controlPort: number = refactDaemon.DEFAULT_DAEMON_PORT;
    private readonly busOwner: BusOwner;
    private readonly clientState: ClientState;
    private busGeneration: number = -1;
    private capsAnnounced: boolean = false;
    private readonly customizationListeners: Set<() => void> = new Set();
    private readonly projectReadyListeners: Set<() => void> = new Set();
    private runtimeVersions: RuntimeVersions;
    private warned_engine_fallbacks: Set<string> = new Set();

    constructor(asset_path: string, binary_cache_path?: string, deps: { transport?: BusTransport; clock?: BusClock } = {}) {
        this.asset_path = asset_path;
        this.runtimeVersions = emptyRuntimeVersions(this.plugin_metadata_version());
        this.binary_cache_path = binary_cache_path ?? path.join(asset_path, "refact-bin");
        this.busOwner = new BusOwner(deps.transport ?? nodeBusTransport, {
            connected: () => this.on_bus_connected(),
            lost: event => this.on_bus_lost(event),
            failed: failure => this.on_bus_failed(failure),
        }, { clock: deps.clock, log: message => console.log(message) });
        this.clientState = new ClientState(this.busOwner, {
            indexing: value => global.status_bar?.update_indexing_status(value),
            caps: value => this.apply_caps(value),
            customization: value => this.apply_customization(value),
            identity: value => this.apply_identity(value),
            health: value => this.apply_health(value),
        }, message => console.log(message));
        this.lsp_client_options = {
            documentSelector: [{ scheme: 'file', language: '*' }],
            diagnosticCollectionName: 'RUST LSP',
            progressOnInitialization: true,
            traceOutputChannel: vscode.window.createOutputChannel('RUST LSP'),
            revealOutputChannelOn: lspClient.RevealOutputChannelOn.Error,
        };
    }

    public x_debug(): number {
        let xdebug = vscode.workspace.getConfiguration().get("refactai.xDebug");
        if (xdebug === undefined || xdebug === null || xdebug === 0 || xdebug === "0" || xdebug === false || xdebug === "false") {
            return 0;
        }
        return 1;
    }

    public get_port(): number {
        if (this.connectionIssue) {
            return 0;
        }
        if (this.x_debug()) {
            return DEBUG_HTTP_PORT;
        }
        return this.port;
    }

    public rust_url(): string {
        if (this.connectionIssue) {
            return "";
        }
        if (this.x_debug()) {
            return `http2://127.0.0.1:${DEBUG_HTTP_PORT}/`;
        }
        if (!this.port || !this.project_id) {
            return "";
        }
        return refactDaemon.projectProxyBaseUrl(this.port, this.project_id);
    }

    public backend_status(): RefactBackendConnectionStatus {
        return this.attachState;
    }

    public backend_ready(): boolean {
        return backendReadyForStatus(this.attachState) && !this.connectionIssue;
    }

    public connection_issue(): RefactConnectionIssue | null {
        return this.connectionIssue;
    }

    public runtime_versions(): RuntimeVersions {
        return JSON.parse(JSON.stringify(this.runtimeVersions)) as RuntimeVersions;
    }

    private publish_runtime_versions(): void {
        global.side_panel?.handleSettingsChange();
        global.open_chat_tabs?.forEach(tab => tab.handleSettingsChange());
    }

    private stale_runtime_versions(): void {
        this.runtimeVersions.daemon = lastObserved(this.runtimeVersions.daemon);
        this.runtimeVersions.worker = lastObserved(this.runtimeVersions.worker);
    }

    public daemon_control_port(): number {
        return refactDaemon.normalizeDaemonSpawnPort(this.controlPort) ?? refactDaemon.DEFAULT_DAEMON_PORT;
    }

    public workspace_folders_changed(): void {
        if (this.x_debug()) { return; }
        const primary = this.workspace_roots()[0];
        if (primary === this.primaryWorkspaceRoot) { return; }
        this.primaryWorkspaceRoot = primary;
        this.set_attach_state("connecting");
        void this.settings_changed();
    }

    public set_backend_status_for_test(status: RefactBackendConnectionStatus) {
        this.set_attach_state(status);
    }

    private set_attach_state(status: RefactBackendConnectionStatus, issue: RefactConnectionIssue | null = null) {
        if (this.attachState === status && this.connectionIssue === issue) {
            return;
        }
        this.attachState = status;
        this.connectionIssue = issue;
        global.side_panel?.handleSettingsChange();
        global.open_chat_tabs?.forEach(tab => tab.handleSettingsChange());
        global.status_bar?.choose_color();
    }

    private is_current_generation(generation: number): boolean {
        return shouldRunLifecycleGeneration(generation, this.lifecycleGeneration);
    }

    private dispose_lsp_resources(
        socket: net.Socket,
        client?: lspClient.LanguageClient,
        disposable?: vscode.Disposable,
    ): void {
        const currentSocket = this.lsp_socket === socket;
        if (disposable) {
            disposable.dispose();
            if (this.lsp_disposable === disposable) {
                this.lsp_disposable = undefined;
            }
        } else if (currentSocket && this.lsp_disposable) {
            this.lsp_disposable.dispose();
            this.lsp_disposable = undefined;
        }
        if (client) {
            if (this.lsp_client === client) {
                this.lsp_client = undefined;
            }
        } else if (currentSocket) {
            this.lsp_client = undefined;
        }
        if (currentSocket) {
            this.lsp_socket = undefined;
        }
        if (!socket.destroyed) {
            socket.destroy();
        }
    }

    private mark_lsp_disconnected(): void {
        this.stop_bus();
        this.stale_runtime_versions();
        global.have_caps = false;
        this.set_attach_state("connecting");
    }

    private stop_bus(): void {
        this.busGeneration = -1;
        this.capsAnnounced = false;
        this.busOwner.detach();
        this.clientState.detached();
    }

    private start_bus(generation: number): void {
        const streamUrl = this.project_proxy_url(BUS_STREAM_PATH);
        const controlUrl = this.project_proxy_url(BUS_CONTROL_PATH);
        if (!streamUrl || !controlUrl) { return; }
        this.busGeneration = generation;
        this.capsAnnounced = false;
        this.busOwner.attach({
            streamUrl,
            controlUrl,
            expect: "project",
            authToken: this.x_debug() ? "" : this.daemon_auth_token,
        });
    }

    private is_current_bus(): boolean {
        return this.busGeneration >= 0 && this.is_current_generation(this.busGeneration);
    }

    public bus_owner(): BusOwner {
        return this.busOwner;
    }

    public open_bus_view(post: (message: BusBridgeMessage) => unknown): ViewRelay {
        return new ViewRelay(this.busOwner, post, message => console.log(message));
    }

    public customization(): CustomizationState | null {
        return this.clientState.customization();
    }

    public on_customization_changed(listener: () => void): () => void {
        this.customizationListeners.add(listener);
        return () => { this.customizationListeners.delete(listener); };
    }

    public on_project_ready(listener: () => void): () => void {
        this.projectReadyListeners.add(listener);
        return () => { this.projectReadyListeners.delete(listener); };
    }

    public refresh_indexing_status(report: (result: IndexingRefreshResult) => void): Promise<void> {
        if (!this.backend_ready()) {
            report("unavailable");
            return Promise.resolve();
        }
        this.clientState.refreshIndexing(report);
        return Promise.resolve();
    }

    private mark_lsp_ready(generation: number): void {
        this.set_attach_state("ready");
        this.start_bus(generation);
        this.reconnectAttempts = 0;
        for (const listener of this.projectReadyListeners) { listener(); }
    }

    private mark_worker_unhealthy(): void {
        this.lsp_dispose();
        this.stale_runtime_versions();
        global.have_caps = false;
        this.set_attach_state("failed", { code: "engine_start_failed", stage: "health_check" });
    }

    private on_bus_connected(): void {
        if (this.is_current_bus()) { this.busRecoveryAttempted = false; }
    }

    private on_bus_lost(event: BusLost): void {
        if (!this.is_current_bus()) { return; }
        console.log(["event bus connection lost", event.reason, event.code]);
        this.clientState.connectionLost();
        this.stale_runtime_versions();
        this.publish_runtime_versions();
    }

    private on_bus_failed(failure: BusFailure): void {
        if (!this.is_current_bus()) { return; }
        console.log(["event bus failed", failure.kind, failure.detail]);
        if (this.x_debug() || failure.authClosing) {
            this.dispose_lsp_client();
            this.clientState.detached();
            this.stale_runtime_versions();
            const issue = { code: "engine_start_failed", stage: "health_check" } as const;
            this.set_attach_state("failed", issue);
            global.status_bar?.set_socket_error(true, connectionIssueDescription(issue));
            return;
        }
        this.recover_unhealthy_worker();
    }

    private apply_health(value: WorkerHealthState | null): void {
        if (value?.state === "offline" && this.is_current_bus()) { this.recover_unhealthy_worker(); }
    }

    private apply_identity(value: EngineIdentityState | null): void {
        if (!value || !this.is_current_bus()) { return; }
        const previous = this.runtimeVersions.worker;
        const observation = observedVersion("worker", value.version);
        this.runtimeVersions.worker = observation;
        if (previous?.state !== observation.state || previous?.version !== observation.version || previous?.commit !== observation.commit) {
            this.publish_runtime_versions();
        }
    }

    private apply_caps(value: CapsState | null): void {
        if (!value) {
            global.chat_models = [];
            global.have_caps = false;
            global.status_bar?.choose_color();
            return;
        }
        global.chat_models = value.chat_models;
        global.chat_default_model = value.chat_default_model;
        global.have_caps = true;
        global.status_bar?.set_socket_error(false, "");
        global.status_bar?.choose_color();
        if (!this.capsAnnounced) {
            this.capsAnnounced = true;
            const editor = vscode.window.activeTextEditor;
            if (editor) { fetchAPI.lsp_set_active_document(editor); }
        }
    }

    private apply_customization(value: CustomizationState | null): void {
        global.toolbox_config = value
            ? { system_prompts: value.system_prompts, toolbox_commands: value.toolbox_commands } as unknown as ToolboxConfig
            : undefined;
        if (value) {
            void Promise.resolve()
                .then(() => QuickActionProvider.updateActions(value.toolbox_commands as Record<string, ToolboxCommand>))
                .then(() => register_commands())
                .catch(error => console.log(["customization commands", error]));
        }
        for (const listener of this.customizationListeners) { listener(); }
    }

    private recover_unhealthy_worker(): void {
        if (this.x_debug() || this.reconnectTimer || !this.is_current_generation(this.lifecycleGeneration)) {
            return;
        }
        if (this.busRecoveryAttempted) {
            console.log("RUST worker is still unhealthy after a recovery; not restarting it again");
            this.reconnectGeneration = undefined;
            this.mark_worker_unhealthy();
            return;
        }
        this.busRecoveryAttempted = true;
        console.log("RUST worker lost its event bus; scheduling daemon reconnect");
        this.mark_worker_unhealthy();
        this.reconnectGeneration = this.lifecycleGeneration;
        this.schedule_lsp_reconnect(this.lifecycleGeneration);
    }

    public browser_url(): string {
        const configuredHost = vscode.workspace.getConfiguration().get<string>("refactai.browserHost")?.trim();
        return browserUrlForBackendStatus({
            status: this.attachState,
            debug: Boolean(this.x_debug()),
            debugHttpPort: DEBUG_HTTP_PORT,
            port: this.port,
            projectId: this.project_id,
            configuredHost,
            authToken: this.daemon_auth_token,
        });
    }

    public attemping_to_reach(): string {
        if (this.x_debug()) {
            return `debug rust binary on ports ${DEBUG_HTTP_PORT} and ${DEBUG_LSP_PORT}`;
        }
        if (this.project_id) {
            return `Refact daemon project ${this.project_id} on port ${this.daemon_port()}`;
        }
        return `Refact daemon on port ${this.daemon_port()}`;
    }

    public async settings_changed() {
        return this.enqueueLifecycle(async (generation) => this.settings_changed_serialized(generation));
    }

    private enqueueLifecycle(operation: (generation: number) => Promise<void>, automatic = false): Promise<void> {
        const generation = ++this.lifecycleGeneration;
        this.primaryWorkspaceRoot = this.workspace_roots()[0];
        this.stop_bus();
        if (automatic) {
            this.stale_runtime_versions();
        } else {
            this.busRecoveryAttempted = false;
            this.runtimeVersions = emptyRuntimeVersions(this.plugin_metadata_version());
        }
        const run = this.lifecycleQueue.catch(() => undefined).then(() => {
            if (!this.is_current_generation(generation)) {
                return undefined;
            }
            return operation(generation);
        });
        this.lifecycleQueue = run.catch(() => undefined);
        return run;
    }

    private async settings_changed_serialized(generation: number, automatic = false) {
        const heldIssue = automatic && this.connectionIssue?.code === "workspace_busy" ? this.connectionIssue : null;
        this.attachStage = "engine_resolution";
        if (!automatic) {
            this.controlPort = this.daemon_port();
        }
        this.set_attach_state("connecting", heldIssue);
        global.status_bar?.set_socket_error(false, "");
        try {
            if (this.x_debug()) {
                await this.attach_debug_serialized(generation);
            } else {
                await this.attach_daemon_serialized(generation, automatic, heldIssue);
            }
        } catch (error) {
            if (!this.is_current_generation(generation)) {
                return;
            }
            console.log(["Refact attach failed", error]);
            global.have_caps = false;
            this.reset_daemon_state();
            const issue = connectionIssueForAttachError(error, this.attachStage) ?? { code: "engine_start_failed" as const };
            this.stale_runtime_versions();
            this.set_attach_state("failed", issue);
            global.status_bar.set_socket_error(true, connectionIssueDescription(issue));
            if ((issue.code === "workspace_busy" || issue.stage === "lsp_attach" || issue.stage === "health_check") && !this.x_debug()) {
                this.reconnectGeneration = generation;
                this.schedule_lsp_reconnect(generation, issue.code === "workspace_busy");
            }
            if (issue?.code === "workspace_required") {
                this.workspace_folders_changed();
            }
        } finally {
            if (this.is_current_generation(generation)) {
                global.side_panel?.handleSettingsChange();
            }
        }
    }

    public async launch() {
        return this.enqueueLifecycle(async (generation) => this.launch_serialized(generation));
    }

    private async launch_serialized(generation: number) {
        await this.settings_changed_serialized(generation);
    }

    private async attach_debug_serialized(generation: number) {
        this.attachStage = "lsp_attach";
        this.clearReconnectTimer();
        await this.stop_lsp(generation);
        if (!this.is_current_generation(generation)) {
            return;
        }
        this.port = DEBUG_HTTP_PORT;
        this.lsp_port = DEBUG_LSP_PORT;
        this.project_id = "";
        this.daemon_auth_token = "";
        this.openedProjects.clear();
        console.log(`RUST debug is set, don't start the rust binary. Will attempt HTTP port ${DEBUG_HTTP_PORT}, LSP port ${DEBUG_LSP_PORT}`);
        console.log("Also, will try to read caps. If that fails, things like lists of available models will be empty.");
        await this.start_lsp_socket(generation);
    }

    private async attach_daemon_serialized(generation: number, automatic = false, heldIssue: RefactConnectionIssue | null = null) {
        this.clearReconnectTimer();
        await this.stop_lsp(generation);
        if (!this.is_current_generation(generation)) {
            return;
        }

        const daemonPort = this.daemon_port();
        const explicitDaemonPort = this.explicit_daemon_port();
        const roots = this.workspace_roots();
        const rootSelection = refactDaemon.selectPrimaryWorkspaceRoot(roots);
        if (!rootSelection.primary) {
            this.reset_daemon_state();
            throw new WorkspaceRequiredError();
        }
        this.warn_about_ignored_roots(rootSelection);

        const runtimeVersion = this.runtime_requirement_version();
        this.attachStage = "engine_resolution";
        const localResolved = await refactBinary.resolveLocalRefactBinaryDetailedOrNull({
            explicitPath: vscode.workspace.getConfiguration().get<string>("refactai.binaryPath")?.trim(),
            bundledDir: this.asset_path,
            minVersion: runtimeVersion,
            pinnedVersion: runtimeVersion,
            cacheDir: this.binary_cache_path,
        });
        if (!this.is_current_generation(generation)) { return; }
        this.runtimeVersions.requestedVersion = runtimeVersion;
        this.runtimeVersions.selected = localResolved ? observedVersion("local", localResolved.version) : null;
        const expectedExecutableSha256 = localResolved ? await refactDaemon.sha256OfFile(localResolved.binPath) : undefined;
        if (!this.is_current_generation(generation)) { return; }
        const expectedEngineVersion = localResolved?.version ?? runtimeVersion;
        let daemon = await refactDaemon.findExistingDaemon({ port: daemonPort, pluginVersion: expectedEngineVersion, expectedExecutableSha256 });
        if (!this.is_current_generation(generation)) {
            return;
        }
        this.set_attach_state(attachStateForDaemonOpenProject(), heldIssue);
        if (daemon) {
            const sharedResolved = await refactBinary.resolveCompatibleSharedRefactBinaryOrNull(os.homedir(), runtimeVersion);
            if (!this.is_current_generation(generation)) { return; }
            if (sharedResolved) {
                this.maybe_register_shared_refact_path(sharedResolved.binPath);
            }
        }
        if (!daemon) {
            // Background recovery must not download binaries or replace another IDE's daemon.
            // Only an explicit launch/settings action may run ensureDaemon's upgrade path.
            if (automatic) {
                this.attachStage = "daemon_start";
                throw new Error("Refact daemon is unavailable or incompatible; retry explicitly.");
            }
            const configuredBinary = vscode.workspace.getConfiguration().get<string>("refactai.binaryPath")?.trim();
            const resolved = await refactBinary.resolveRefactBinaryDetailed({
                explicitPath: configuredBinary,
                bundledDir: this.asset_path,
                minVersion: runtimeVersion,
                pinnedVersion: runtimeVersion,
                cacheDir: this.binary_cache_path,
                onDownloadStart: () => {
                    if (this.is_current_generation(generation)) {
                        this.set_attach_state("installing");
                    }
                },
                onFallbackVersion: (pinned, chosen) => {
                    if (this.is_current_generation(generation)) { this.warn_engine_version_fallback(pinned, chosen); }
                },
            });
            if (!this.is_current_generation(generation)) {
                return;
            }
            this.runtimeVersions.selected = observedVersion("local", resolved.version);
            this.maybe_register_shared_refact_path(resolved.binPath);
            this.attachStage = "daemon_start";
            daemon = await refactDaemon.ensureDaemon(resolved.binPath, {
                port: daemonPort,
                pluginVersion: resolved.version ?? runtimeVersion,
            }, explicitDaemonPort);
        }
        if (!this.is_current_generation(generation)) {
            return;
        }

        const daemonPortForGeneration = daemon.port;
        this.runtimeVersions.daemon = typeof daemon.version === "string" && daemon.version.trim() ? observedVersion("daemon", daemon.version) : null;
        if (this.port !== daemonPortForGeneration) { this.runtimeVersions.worker = null; }
        this.controlPort = daemonPortForGeneration;
        this.attachStage = "project_open";
        const daemonAuthTokenForGeneration = this.auth_token_for_port(daemonPortForGeneration, daemon.authToken);
        const projectResponse = await this.open_primary_project_response(
            rootSelection.primary,
            daemonPortForGeneration,
            daemonAuthTokenForGeneration,
        );
        if (!this.is_current_generation(generation)) {
            return;
        }
        this.port = daemonPortForGeneration;
        this.daemon_auth_token = this.auth_token_for_port(daemonPortForGeneration, daemonAuthTokenForGeneration);
        this.openedProjects.clear();
        this.openedProjects.set(rootSelection.primary, projectResponse.response);
        if (this.project_id !== projectResponse.response.project_id) { this.runtimeVersions.worker = null; }
        this.project_id = projectResponse.response.project_id;
        this.lsp_port = projectResponse.lspPort;
        this.attachStage = "lsp_attach";
        await this.start_lsp_socket(generation);
    }

    public async stop_lsp(generation: number = this.lifecycleGeneration) {
        if (this.is_current_generation(generation)) {
            this.stop_bus();
            this.reconnectGeneration = undefined;
            this.clearReconnectTimer();
        }
        const my_lsp_client_copy = this.lsp_client;
        if (my_lsp_client_copy) {
            console.log("RUST STOP");
            const ts = Date.now();
            let stopTimer: NodeJS.Timeout | undefined;
            try {
                await Promise.race([
                    my_lsp_client_copy.stop(),
                    new Promise<void>(resolve => { stopTimer = setTimeout(resolve, lspClientStopTimeoutMs); }),
                ]);
                console.log(`RUST /STOP completed in ${Date.now() - ts}ms`);
            } catch (e) {
                console.log(`RUST STOP ERROR e=${e}`);
            } finally {
                if (stopTimer) { clearTimeout(stopTimer); }
                console.log("RUST STOP FINALLY");
            }
        }
        if (this.is_current_generation(generation)) {
            this.lsp_dispose();
        }
    }

    public lsp_dispose() {
        this.stop_bus();
        this.dispose_lsp_client();
    }

    private dispose_lsp_client() {
        if (this.lsp_disposable) {
            this.lsp_disposable.dispose();
            this.lsp_disposable = undefined;
        }
        const socket = this.lsp_socket;
        this.lsp_client = undefined;
        this.lsp_socket = undefined;
        if (socket && !socket.destroyed) {
            socket.destroy();
        }
    }

    public async terminate() {
        this.busGeneration = -1;
        this.busOwner.dispose();
        this.clientState.dispose();
        this.lifecycleGeneration++;
        this.runtimeVersions = emptyRuntimeVersions(this.plugin_metadata_version());
        this.reconnectGeneration = undefined;
        this.clearReconnectTimer();
        await this.stop_lsp(this.lifecycleGeneration);
        await refactDaemon.detach();
        await fetchH2.disconnectAll();
        global.have_caps = false;
        global.status_bar.choose_color();
        this.reset_daemon_state();
        this.set_attach_state("connecting");
    }

    public async fetch_project_proxy(
        addthis: string,
        init: ProjectProxyRequestInit,
        fetchInit?: Partial<fetchH2.FetchInit>,
    ): Promise<fetchH2.Response> {
        if (this.x_debug()) {
            return this.fetch_project_proxy_once(addthis, init, fetchInit);
        }
        return refactDaemon.projectProxyFetchWithRetry(
            () => this.fetch_project_proxy_once(addthis, init, fetchInit),
            async () => {
                console.log(["project proxy unavailable, reopening project", addthis]);
                await this.reopen_primary_project();
            },
            response => response.status,
        );
    }

    public project_proxy_url(addthis: string): string {
        let url = this.rust_url();
        if (!url) {
            return "";
        }
        while (url.endsWith("/")) {
            url = url.slice(0, -1);
        }
        const suffix = addthis.startsWith("/") ? addthis : `/${addthis}`;
        return url + suffix;
    }

    private async fetch_project_proxy_once(
        addthis: string,
        init: ProjectProxyRequestInit,
        fetchInit?: Partial<fetchH2.FetchInit>,
    ): Promise<fetchH2.Response> {
        const url = this.project_proxy_url(addthis);
        if (!url) {
            return Promise.reject("No rust binary working");
        }
        return this.fetch_project_proxy_url(url, this.x_debug() ? "" : this.daemon_auth_token, init, fetchInit);
    }

    private fetch_project_proxy_url(
        url: string,
        authToken: string,
        init: ProjectProxyRequestInit,
        fetchInit?: Partial<fetchH2.FetchInit>,
    ): Promise<fetchH2.Response> {
        const request = new fetchH2.Request(url, {
            ...init,
            headers: refactDaemon.daemonRequestHeaders(authToken, init.headers),
        });
        return fetchH2.fetch(request, fetchInit);
    }

    private async reopen_primary_project(): Promise<void> {
        const rootSelection = refactDaemon.selectPrimaryWorkspaceRoot(this.workspace_roots());
        if (!rootSelection.primary) {
            this.reset_daemon_state();
            throw new WorkspaceRequiredError();
        }
        this.warn_about_ignored_roots(rootSelection);
        await this.open_primary_project(rootSelection.primary);
    }

    private async open_primary_project_response(
        root: string,
        port: number,
        authToken: string,
    ): Promise<OpenPrimaryProjectResult> {
        const response = await refactDaemon.openProject(root, {
            port,
            authToken,
            clientKind: "vscode",
            settings: this.project_settings(),
        });
        const lspPort = response.worker?.lsp_port;
        if (!lspPort) {
            throw new Error(`Refact daemon opened project ${response.project_id} without an LSP port.`);
        }
        return { response, lspPort };
    }

    private async open_primary_project(root: string): Promise<void> {
        if (!this.port) {
            throw new Error("Refact daemon port is not available.");
        }
        const generation = this.lifecycleGeneration;
        const port = this.port;
        const projectResponse = await this.open_primary_project_response(root, port, this.daemon_auth_token);
        if (!this.is_current_generation(generation) || this.port !== port) { return; }
        const authToken = this.auth_token_for_port(this.port, this.daemon_auth_token);
        const workerChanged = this.project_id !== projectResponse.response.project_id ||
            this.lsp_port !== projectResponse.lspPort || this.daemon_auth_token !== authToken ||
            this.openedProjects.values().next().value?.worker?.pid !== projectResponse.response.worker?.pid;
        if (workerChanged) { this.stop_bus(); }
        this.daemon_auth_token = authToken;
        this.openedProjects.clear();
        this.openedProjects.set(root, projectResponse.response);
        if (this.project_id !== projectResponse.response.project_id) { this.runtimeVersions.worker = null; }
        this.project_id = projectResponse.response.project_id;
        this.lsp_port = projectResponse.lspPort;
        if (workerChanged && this.attachState === "ready") { this.start_bus(generation); }
    }

    private auth_token_for_port(port: number, fallback?: string | null): string {
        const endpoint = refactDaemon.daemonEndpoints({ port }).find(candidate => candidate.port === port && candidate.authToken);
        return endpoint?.authToken ?? fallback ?? "";
    }

    private warn_about_ignored_roots(selection: refactDaemon.PrimaryWorkspaceRootSelection): void {
        if (!selection.warning) {
            return;
        }
        console.log(selection.warning);
        void vscode.window.showWarningMessage(selection.warning);
    }

    private reset_daemon_state(): void {
        this.stop_bus();
        this.project_id = "";
        this.lsp_port = 0;
        this.port = 0;
        this.daemon_auth_token = "";
        this.openedProjects.clear();
    }

    private async wait_lsp_client_ready(client: lspClient.LanguageClient): Promise<void> {
        let readyTimer: NodeJS.Timeout | undefined;
        try {
            await Promise.race([
                client.onReady(),
                new Promise<void>((_resolve, reject) => {
                    readyTimer = setTimeout(() => {
                        reject(new Error(`RUST LSP client onReady timed out after ${lspClientReadyTimeoutMs}ms`));
                    }, lspClientReadyTimeoutMs);
                }),
            ]);
        } finally {
            if (readyTimer) {
                clearTimeout(readyTimer);
            }
        }
    }

    public async start_lsp_socket(generation: number = this.lifecycleGeneration) {
        if (!this.is_current_generation(generation)) {
            return;
        }
        const lspPort = this.x_debug() ? DEBUG_LSP_PORT : this.lsp_port;
        if (!lspPort) {
            throw new Error("Refact LSP port is not available.");
        }
        console.log(`RUST start_lsp_socket ${lspPort}`);
        this.reconnectGeneration = this.x_debug() ? undefined : generation;

        await new Promise<void>((resolve, reject) => {
            let settled = false;
            let clientReady = false;
            let connectTimer: NodeJS.Timeout | undefined;
            const finish = (error?: Error) => {
                if (settled) {
                    return;
                }
                settled = true;
                if (connectTimer) {
                    clearTimeout(connectTimer);
                    connectTimer = undefined;
                }
                if (error) {
                    reject(error);
                    return;
                }
                resolve();
            };
            const fail_or_reconnect = (socket: net.Socket, error: Error) => {
                this.dispose_lsp_resources(socket);
                if (!this.is_current_generation(generation)) {
                    finish();
                    return;
                }
                this.mark_lsp_disconnected();
                if (this.x_debug()) {
                    finish(error);
                    return;
                }
                this.set_attach_state("failed", { code: "engine_start_failed", stage: "lsp_attach" });
                this.schedule_lsp_reconnect(generation);
                finish();
            };
            const socket = new net.Socket();
            this.lsp_socket = socket;
            socket.on('error', (error) => {
                console.log("RUST socket error");
                console.log(error);
                console.log("RUST /error");
            });
            socket.on('close', () => {
                console.log("RUST socket closed");
                const closedBeforeReady = !clientReady;
                const action = lspSocketCloseAction({
                    generation,
                    currentGeneration: this.lifecycleGeneration,
                    reconnectGeneration: this.reconnectGeneration,
                    socketIsCurrent: this.lsp_socket === socket,
                    debug: Boolean(this.x_debug()),
                });
                if (action === "ignore") {
                    finish();
                    return;
                }
                this.dispose_lsp_resources(socket);
                this.mark_lsp_disconnected();
                if (action === "reconnect") {
                    if (closedBeforeReady) {
                        this.set_attach_state("failed", { code: "engine_start_failed", stage: "lsp_attach" });
                    }
                    this.schedule_lsp_reconnect(generation);
                }
                if (action === "disconnect" && this.x_debug() && closedBeforeReady) {
                    finish(new Error("RUST LSP socket closed before ready"));
                    return;
                }
                finish();
            });
            socket.on('connect', async () => {
                if (connectTimer) {
                    clearTimeout(connectTimer);
                    connectTimer = undefined;
                }
                if (!this.is_current_generation(generation)) {
                    socket.destroy();
                    finish();
                    return;
                }
                console.log("RUST LSP socket connected");
                const client = new lspClient.LanguageClient(
                    'Custom rust LSP server',
                    async () => {
                        if (this.lsp_socket !== socket || !this.is_current_generation(generation)) {
                            return Promise.reject("RUST LSP socket was superseded");
                        }
                        return Promise.resolve({
                            reader: socket,
                            writer: socket,
                        });
                    },
                    this.lsp_client_options
                );
                this.lsp_client = client;
                const disposable = client.start();
                this.lsp_disposable = disposable;
                console.log(`RUST START`);
                try {
                    await this.wait_lsp_client_ready(client);
                    if (!this.is_current_generation(generation) || this.lsp_socket !== socket) {
                        this.dispose_lsp_resources(socket, client, disposable);
                        finish();
                        return;
                    }
                    clientReady = true;
                    this.mark_lsp_ready(generation);
                    console.log(`RUST /START`);
                } catch (e) {
                    const error = e instanceof Error ? e : new Error(String(e));
                    console.log(`RUST START PROBLEM e=${error.message}`);
                    this.dispose_lsp_resources(socket, client, disposable);
                    if (!this.is_current_generation(generation)) {
                        finish();
                        return;
                    }
                    this.mark_lsp_disconnected();
                    if (this.x_debug()) {
                        finish(error);
                        return;
                    }
                    this.set_attach_state("failed", { code: "engine_start_failed", stage: "lsp_attach" });
                    this.schedule_lsp_reconnect(generation);
                }
                finish();
            });
            connectTimer = setTimeout(() => {
                if (!settled) {
                    console.log("RUST LSP socket connect timeout");
                    fail_or_reconnect(socket, new Error(`RUST LSP socket connect timed out after ${lspSocketConnectTimeoutMs}ms`));
                }
            }, lspSocketConnectTimeoutMs);
            socket.connect(lspPort, "127.0.0.1");
        });
    }

    private schedule_lsp_reconnect(generation: number, workspaceBusy = false) {
        if (this.reconnectTimer || !this.is_current_generation(generation)) {
            return;
        }
        const root = this.primaryWorkspaceRoot;
        const delay = Math.max(workspaceBusy ? 5000 : 0, Math.min(30000, 1000 * Math.pow(2, this.reconnectAttempts++)));
        console.log(`RUST scheduling daemon LSP reconnect in ${delay}ms`);
        const timer = setTimeout(() => {
            if (this.reconnectTimer !== timer) { return; }
            this.reconnectTimer = undefined;
            if (!this.is_current_generation(generation) || this.reconnectGeneration !== generation) {
                return;
            }
            if (workspaceBusy && (this.x_debug() || !root || this.workspace_roots()[0] !== root)) { return; }
            void this.enqueueLifecycle(async (nextGeneration) => this.settings_changed_serialized(nextGeneration, true), true);
        }, delay);
        this.reconnectTimer = timer;
    }

    private clearReconnectTimer() {
        if (this.reconnectTimer) {
            clearTimeout(this.reconnectTimer);
            this.reconnectTimer = undefined;
        }
    }

    private daemon_port(): number {
        const port = vscode.workspace.getConfiguration().get<number>("refactai.daemonPort");
        return refactDaemon.normalizeDaemonSpawnPort(port) ?? refactDaemon.DEFAULT_DAEMON_PORT;
    }

    private explicit_daemon_port(): number | undefined {
        const configuration = vscode.workspace.getConfiguration();
        const inspected = configuration.inspect<number>("refactai.daemonPort");
        if (!inspected || (inspected.globalValue === undefined
            && inspected.workspaceValue === undefined
            && inspected.workspaceFolderValue === undefined)) {
            return undefined;
        }
        return refactDaemon.normalizeDaemonSpawnPort(configuration.get<number>("refactai.daemonPort"));
    }

    private maybe_register_shared_refact_path(binPath: string): void {
        // Only register the canonical IDE-managed / shared binary
        // (~/.refact/bin/refact[.exe]). Never register explicit, bundled, or
        // arbitrary PATH binaries. Failures must never abort attach.
        const homeDir = os.homedir();
        if (!refactBinary.isSharedRefactBinaryPath(binPath, homeDir)) {
            return;
        }
        void registerSharedRefactPath({ homeDir })
            .then(result => {
                if (result.outcome === "warning") {
                    console.warn(`Refact PATH registration skipped: ${result.message ?? "unknown reason"}`);
                }
            })
            .catch(error => {
                console.warn(`Refact PATH registration failed: ${error instanceof Error ? error.message : String(error)}`);
            });
    }

    private runtime_requirement_version(): string {
        const metadata = vscode.extensions.getExtension("smallcloud.codify")?.packageJSON;
        if (!metadata || !Object.prototype.hasOwnProperty.call(metadata, "refactRuntimeVersion")) {
            return this.plugin_metadata_version() ?? "0.0.0";
        }
        const version: unknown = metadata.refactRuntimeVersion;
        const numeric = "(?:0|[1-9][0-9]*)";
        const prerelease = `(?:${numeric}|[0-9]*[A-Za-z-][0-9A-Za-z-]*)`;
        const semver = new RegExp(`^${numeric}\\.${numeric}\\.${numeric}(?:-${prerelease}(?:\\.${prerelease})*)?(?:\\+[0-9A-Za-z-]+(?:\\.[0-9A-Za-z-]+)*)?$`);
        if (typeof version !== "string" || version.trim() !== version || !semver.test(version)) {
            throw new Error("Invalid packageJSON.refactRuntimeVersion: expected an exact SemVer runtime version.");
        }
        return version;
    }

    private plugin_metadata_version(): string | undefined {
        return vscode.extensions.getExtension("smallcloud.codify")?.packageJSON?.version;
    }

    private warn_engine_version_fallback(pinned: string, chosen: string): void {
        const key = `${pinned}->${chosen}`;
        if (this.warned_engine_fallbacks.has(key)) {
            return;
        }
        this.warned_engine_fallbacks.add(key);
        const message = `Refact engine v${pinned} is not published on GitHub releases; using the latest published engine v${chosen} instead.`;
        console.log(message);
        void vscode.window.showWarningMessage(message);
    }

    private workspace_roots(): string[] {
        return (vscode.workspace.workspaceFolders ?? [])
            .filter(folder => folder.uri.scheme === "file")
            .map(folder => folder.uri.fsPath);
    }

    private project_settings(): refactDaemon.ProjectSettings {
        const config = vscode.workspace.getConfiguration();
        return {
            ast: config.get<boolean>("refactai.ast") ?? true,
            codegraph: config.get<boolean>("refactai.codegraph") ?? true,
            ast_max_files: config.get<number>("refactai.astFileLimit") ?? 35000,
            codegraph_max_files: config.get<number>("refactai.codegraphFileLimit") ?? 35000,
        };
    }
}

export type ChatMessageFromLsp = {
    role: string;
    content: string;
};

export type ToolboxCommand = {
    description: string;
    messages: ChatMessageFromLsp[];
    selection_needed: number[];
    selection_unwanted: boolean;
    insert_at_cursor: boolean;
};

export type SystemPrompt = {
    description: string;
    text: string;
};

export type ToolboxConfig = {
    system_prompts: Record<string, SystemPrompt>;
    toolbox_commands: Record<string, ToolboxCommand>;
};
