import * as assert from "assert";
import * as fs from "fs";
import * as os from "os";
import * as path from "path";
import * as resolver from "./refactBinaryResolver";
import { resolveBundledRefactPath } from "./refactDaemon";
import { runRustBinaryBlobHealthTests } from "./launchRustLifecycle.test";

/* eslint-disable @typescript-eslint/naming-convention */
async function runtimeMetadataSelectsBundledPrerelease() {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "refact-runtime-metadata-"));
    const moduleLoader = require("module") as { _load: (request: string, parent: { filename?: string } | undefined, isMain: boolean) => unknown };
    const originalLoad = moduleLoader._load;
    const modulePath = require.resolve("./launchRust");
    const previousModule = require.cache[modulePath];
    const originalBar = global.status_bar;
    const originalPanel = global.side_panel;
    const originalTabs = global.open_chat_tabs;
    const originalCaps = global.have_caps;
    const runtimeVersion = "8.7.0-main-4053-d8e6abb9";
    let daemonVersion = runtimeVersion;
    let metadata: Record<string, unknown> = { version: "8.7.0", refactRuntimeVersion: runtimeVersion };
    let existing = true;
    let localMissing = false;
    let uncheckedVersion = false;
    const requirements: string[] = [];
    const versionChecks: string[] = [];
    let resolutionCalls = 0;
    const bundledDir = path.join(root, "assets");
    const bundledPath = resolveBundledRefactPath(bundledDir);
    const homeDir = path.join(root, "home");
    const sharedPath = resolver.sharedRefactBinaryPath(homeDir, "linux");
    const pathDir = path.join(root, "path");
    const pathBinary = path.join(pathDir, "refact");
    let unexpectedNetworkCalls = 0;
    const unexpected = async (): Promise<never> => {
        unexpectedNetworkCalls++;
        throw new Error("downloads/releases must not be called");
    };
    const resolveOptions = (options: resolver.RefactBinaryResolverOptions): resolver.RefactBinaryResolverOptions => ({
        ...options, homeDir, pathEnv: pathDir, platform: "linux", arch: "x64",
        runVersion: async binPath => { versionChecks.push(binPath); return fs.readFileSync(binPath, "utf8"); },
        downloadFile: unexpected, listPublishedEngineVersions: unexpected,
        onDownloadStart: () => { throw new Error("download must not start"); },
    });
    const daemon = {
        ...require("./refactDaemon") as typeof import("./refactDaemon"),
        daemonEndpoints: () => [],
        sha256OfFile: async () => "test-hash",
        findExistingDaemon: async (options: { pluginVersion: string }) => {
            requirements.push(options.pluginVersion);
            return existing ? { port: 9234, version: daemonVersion } : undefined;
        },
        ensureDaemon: async (_binPath: string, options: { pluginVersion: string }) => {
            requirements.push(options.pluginVersion);
            return { port: 9234, version: daemonVersion };
        },
        openProject: async () => ({ project_id: "test", worker: { lsp_port: 9001 } }),
    };
    const mocks: Record<string, unknown> = {
        vscode: {
            workspace: {
                workspaceFolders: [{ uri: { scheme: "file", fsPath: root } }],
                getConfiguration: () => ({ get: () => undefined, inspect: () => undefined }),
            },
            window: { createOutputChannel: () => ({}) },
            extensions: { getExtension: () => ({ packageJSON: metadata }) },
        },
        "vscode-languageclient/node": { RevealOutputChannelOn: { Error: 1 } },
        "./fetchAPI": {}, "./rconsoleCommands": {}, "./quickProvider": {},
        "./refactPathRegistration": {}, "./refactDaemon": daemon,
        "./refactBinaryResolver": {
            ...resolver,
            resolveLocalRefactBinaryDetailedOrNull: async (options: resolver.RefactBinaryResolverOptions) => {
                resolutionCalls++;
                assert.strictEqual(options.minVersion, options.pinnedVersion);
                if (localMissing) { return undefined; }
                const result = await resolver.resolveLocalRefactBinaryDetailedOrNull(resolveOptions(options));
                return uncheckedVersion && result ? { binPath: result.binPath } : result;
            },
            resolveRefactBinaryDetailed: async (options: resolver.RefactBinaryResolverOptions) => {
                assert.strictEqual(options.minVersion, options.pinnedVersion);
                const result = await resolver.resolveRefactBinaryDetailed(resolveOptions(options));
                return uncheckedVersion ? { binPath: result.binPath } : result;
            },
            resolveCompatibleSharedRefactBinaryOrNull: async (_home: string, minVersion: string) => {
                requirements.push(minVersion);
                return resolver.resolveCompatibleSharedRefactBinaryOrNull(homeDir, minVersion, "linux",
                    async binPath => fs.readFileSync(binPath, "utf8"));
            },
        },
    };
    try {
        for (const candidate of [bundledPath, sharedPath, pathBinary]) {
            fs.mkdirSync(path.dirname(candidate), { recursive: true });
            fs.writeFileSync(candidate, `refact ${candidate === bundledPath ? runtimeVersion : "8.7.0"}`);
        }
        moduleLoader._load = function(request, parent, isMain) {
            return parent?.filename === modulePath && request in mocks ? mocks[request] : originalLoad.call(this, request, parent, isMain);
        };
        global.status_bar = { choose_color() {}, set_socket_error() {} } as unknown as typeof global.status_bar;
        global.side_panel = undefined;
        global.open_chat_tabs = [];
        delete require.cache[modulePath];
        const { RustBinaryBlob } = require("./launchRust") as typeof import("./launchRust");
        const blob = new RustBinaryBlob(bundledDir, path.join(root, "cache"));
        blob.stop_lsp = async () => undefined;
        blob.start_lsp_socket = async () => undefined;
        await blob.launch();
        assert.strictEqual(blob.connection_issue(), null);
        assert.deepStrictEqual(versionChecks, [bundledPath], "matching prerelease must win before shared/PATH stable versions");
        assert.strictEqual(blob.runtime_versions().plugin?.version, "8.7.0");
        assert.strictEqual(blob.runtime_versions().requestedVersion, runtimeVersion);
        assert.strictEqual(blob.runtime_versions().selected?.version, runtimeVersion);
        assert.deepStrictEqual(requirements, [runtimeVersion, runtimeVersion]);

        existing = false;
        localMissing = true;
        uncheckedVersion = true;
        requirements.length = 0;
        versionChecks.length = 0;
        await blob.settings_changed();
        assert.strictEqual(blob.connection_issue(), null);
        assert.deepStrictEqual(versionChecks, [bundledPath]);
        assert.deepStrictEqual(requirements, [runtimeVersion, runtimeVersion], "find and ensure must fall back to runtime requirement, not IDE version");

        const unrelatedRuntimeVersion = "9.2.1-rc.2";
        metadata = { version: "8.7.0", refactRuntimeVersion: unrelatedRuntimeVersion };
        daemonVersion = unrelatedRuntimeVersion;
        existing = true;
        localMissing = false;
        uncheckedVersion = false;
        fs.writeFileSync(bundledPath, `refact ${unrelatedRuntimeVersion}`);
        requirements.length = 0;
        versionChecks.length = 0;
        await blob.settings_changed();
        assert.strictEqual(blob.connection_issue(), null);
        assert.strictEqual(blob.runtime_versions().plugin?.version, "8.7.0");
        assert.strictEqual(blob.runtime_versions().requestedVersion, unrelatedRuntimeVersion);
        assert.strictEqual(blob.runtime_versions().selected?.version, unrelatedRuntimeVersion);
        assert.strictEqual(blob.runtime_versions().daemon?.version, unrelatedRuntimeVersion);
        assert.deepStrictEqual(versionChecks, [bundledPath]);
        assert.deepStrictEqual(requirements, [unrelatedRuntimeVersion, unrelatedRuntimeVersion]);

        for (const invalid of [undefined, null, "", "8.7", "v8.7.0", " 8.7.0", "8.7.0\n", "8.7.0-main_abc", "8.7.0-01", "08.7.0", "8.7.0/../../x", 870, {}, []]) {
            metadata = { version: "8.7.0", refactRuntimeVersion: invalid };
            const before = resolutionCalls;
            requirements.length = 0;
            await blob.settings_changed();
            assert.deepStrictEqual(blob.connection_issue(), { code: "engine_start_failed", stage: "engine_resolution" });
            assert.strictEqual(resolutionCalls, before, "invalid present metadata must fail before binary discovery");
            assert.deepStrictEqual(requirements, []);
            assert.strictEqual(blob.get_port(), 0);
        }

        metadata = { version: "8.7.0" };
        daemonVersion = "8.7.0";
        fs.writeFileSync(bundledPath, `refact ${runtimeVersion}`);
        existing = true;
        localMissing = false;
        uncheckedVersion = false;
        requirements.length = 0;
        versionChecks.length = 0;
        await blob.settings_changed();
        assert.strictEqual(blob.connection_issue(), null);
        assert.strictEqual(blob.runtime_versions().plugin?.version, "8.7.0");
        assert.strictEqual(blob.runtime_versions().requestedVersion, "8.7.0");
        assert.strictEqual(blob.runtime_versions().selected?.version, "8.7.0");
        assert.strictEqual(blob.runtime_versions().daemon?.version, "8.7.0");
        assert.deepStrictEqual(requirements, ["8.7.0", "8.7.0"]);
        assert.deepStrictEqual(versionChecks, [bundledPath, sharedPath], "absent metadata retains legacy strict prerelease rejection");
        assert.strictEqual(unexpectedNetworkCalls, 0);
        console.log("Runtime metadata: bundled prerelease, daemon requirement, invalid-present failure and absent legacy behavior passed");
    } finally {
        moduleLoader._load = originalLoad;
        global.status_bar = originalBar;
        global.side_panel = originalPanel;
        global.open_chat_tabs = originalTabs;
        global.have_caps = originalCaps;
        if (previousModule) { require.cache[modulePath] = previousModule; } else { delete require.cache[modulePath]; }
        fs.rmSync(root, { recursive: true, force: true });
    }
}

/* eslint-enable @typescript-eslint/naming-convention */

function sourceFiles(dir: string): string[] {
    return fs.readdirSync(dir, { withFileTypes: true }).flatMap(entry => {
        const full = path.join(dir, entry.name);
        if (entry.isDirectory()) { return sourceFiles(full); }
        return entry.name.endsWith(".ts") && !entry.name.endsWith(".test.ts") && entry.name !== "testSupport.ts" ? [full] : [];
    });
}

function retiredProbesAreGone() {
    assert.ok(!fs.existsSync(path.resolve(__dirname, "..", "src", "launchRustHealth.ts")), "the recurring build_info probe module is deleted");
    const retired = [
        "WorkerHealthProbe", "/v1/build_info", "/v1/ping", "/v1/caps", "/v1/customization", "/v1/tools", "/v1/client-state", "/v1/sidebar/subscribe",
        "/v1/rag-status", "/v1/ast-status", "/v1/codegraph-status", "/v1/file-index-status", "/v1/chats/activity", "/v1/trajectories",
        ...["status", "workers", "projects", "settings", "update/status", "events", "logs/stream", "engines", "runtime/status"]
            .map(route => new RegExp(`/daemon/v1/${route}['\"\x60]`)),
        "setInterval", "get_prompt_customization", "read_caps", "fetch_toolbox_config", "open_indexing_stream", "workerBuildObservation",
    ];
    const root = path.resolve(__dirname, "..", "src");
    for (const file of sourceFiles(root)) {
        const text = fs.readFileSync(file, "utf8").split("\n").filter(line => !line.trim().startsWith("//")).join("\n");
        for (const word of retired) {
            assert.ok(!(typeof word === "string" ? text.includes(word) : word.test(text)), `${path.relative(root, file)} still references ${word}`);
        }
    }
}

export async function runLaunchRustHealthTests() {
    retiredProbesAreGone();
    await runtimeMetadataSelectsBundledPrerelease();
    await runRustBinaryBlobHealthTests();
}

runLaunchRustHealthTests().catch(error => {
    console.error(error);
    process.exitCode = 1;
});
