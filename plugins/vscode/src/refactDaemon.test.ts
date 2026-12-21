/* eslint-disable @typescript-eslint/naming-convention */
import * as assert from "assert";
import * as crypto from "crypto";
import * as fs from "fs";
import * as http from "http";
import type { AddressInfo, Socket } from "net";
import * as os from "os";
import * as path from "path";
import { runRustBinaryBlobLifecycleTests } from "./launchRustLifecycle.test";
import { FakeBusTransport, FakeClock, flush as flushEvents } from "./eventBus/testSupport";
import {
    DAEMON_HANDSHAKE_TIMEOUT_MS,
    DAEMON_LAUNCH_NONCE_ENV,
    DAEMON_OPEN_PROJECT_TIMEOUT_MS,
    DAEMON_READY_TIMEOUT_MS,
    DAEMON_SHUTDOWN_TIMEOUT_MS,
    browserProjectUrl,
    browserProjectUrlForConfiguredHost,
    compareVersions,
    configuredBrowserHost,
    daemonRequestHeaders,
    daemonEndpoints,
    daemonJsonPath as resolveDaemonJsonPath,
    daemonHandshake,
    daemonOpenProjectUrl,
    daemonSpawnCommand,
    daemonExecutableMatchesExpected,
    ensureBundledRefactPath,
    ensureDaemon,
    findExistingDaemon,
    isPluginNewerThanDaemon,
    missingBundledRefactError,
    normalizeDaemonSpawnPort,
    openProject,
    readDaemonInfo,
    WorkspaceBusyError,
    workspaceBusyIssue,
    projectProxyFetchWithRetry,
    projectProxyBaseUrl,
    resolveBundledRefactPath,
    selectPrimaryWorkspaceRoot,
    sha256OfFile,
    shouldRetryProjectProxyStatus,
    type DaemonSignals,
    type DaemonStatus,
} from "./refactDaemon";
import {
    DownloadHttpError,
    INSTALL_LOCK_STALE_MS,
    extractRefactArchive,
    extractRefactVersion,
    parsePublishedEngineVersions,
    refactReleaseAsset,
    resolveCompatibleSharedRefactBinaryOrNull,
    resolveRefactBinary,
    resolveRefactBinaryDetailed,
    isIdeOwnedRefact,
    isSharedRefactBinaryPath,
    sharedRefactBinaryPath,
    sharedRefactBinaryDir,
} from "./refactBinaryResolver";
import {
    REFACT_PATH_MARKER_BEGIN,
    REFACT_PATH_MARKER_END,
    classifyWindowsPathUpdateOutput,
    chooseUnixProfile,
    refactPathBlock,
    registerSharedRefactPath,
    upsertRefactPathBlock,
    windowsPathUpdateScript,
} from "./refactPathRegistration";
import {
    backendConfigForStatus,
    effectiveLspPortForStatus,
    WorkspaceRequiredError,
} from "./backendStatus";
import {
    attachStateForDaemonOpenProject,
    browserUrlForBackendStatus,
    connectionIssueForAttachError,
    lspSocketCloseAction,
    shouldRunLifecycleGeneration,
} from "./launchRustLifecycle";

export async function runRefactDaemonTests() {
    const originalDir = process.env.REFACT_DAEMON_DIR;
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), "refact-daemon-discovery-"));
    process.env.REFACT_DAEMON_DIR = dir;
    try {
        await runIsolatedDaemonTests();
    } finally {
        if (originalDir === undefined) {
            delete process.env.REFACT_DAEMON_DIR;
        } else {
            process.env.REFACT_DAEMON_DIR = originalDir;
        }
        fs.rmSync(dir, { recursive: true, force: true });
    }
}

async function runIsolatedDaemonTests() {
    assert.strictEqual(
        daemonOpenProjectUrl(8488),
        "http://127.0.0.1:8488/daemon/v1/projects/open",
    );
    assert.strictEqual(
        projectProxyBaseUrl(8488, "abc/123"),
        "http://127.0.0.1:8488/p/abc%2F123/",
    );
    assert.strictEqual(
        browserProjectUrl("machine.local", 8488, "abc"),
        "http://machine.local:8488/p/abc/",
    );
    assert.strictEqual(
        browserProjectUrl("machine.local", 8488, "abc", "token with/slash"),
        "http://machine.local:8488/p/abc/?daemon_token=token%20with%2Fslash",
    );
    assert.strictEqual(configuredBrowserHost(undefined), undefined);
    assert.strictEqual(configuredBrowserHost(""), undefined);
    assert.strictEqual(configuredBrowserHost(" 0.0.0.0 "), undefined);
    assert.strictEqual(configuredBrowserHost(" machine.local "), "machine.local");
    assert.strictEqual(
        browserProjectUrlForConfiguredHost(undefined, 8488, "abc"),
        "http://127.0.0.1:8488/p/abc/",
    );
    assert.strictEqual(
        browserProjectUrlForConfiguredHost("", 8488, "abc"),
        "http://127.0.0.1:8488/p/abc/",
    );
    assert.strictEqual(
        browserProjectUrlForConfiguredHost("0.0.0.0", 8488, "abc"),
        "http://127.0.0.1:8488/p/abc/",
    );
    assert.strictEqual(
        browserProjectUrlForConfiguredHost("machine.local", 8488, "abc", "token with/slash"),
        "http://machine.local:8488/p/abc/?daemon_token=token%20with%2Fslash",
    );
    assert.deepStrictEqual(
        daemonRequestHeaders(" secret-token ", Object.fromEntries([["Content-Type", "application/json"]])),
        Object.fromEntries([["Content-Type", "application/json"], ["Authorization", "Bearer secret-token"]]),
    );
    assert.deepStrictEqual(
        daemonRequestHeaders("", Object.fromEntries([["Accept", "application/json"]])),
        Object.fromEntries([["Accept", "application/json"]]),
    );
    assert.deepStrictEqual(selectPrimaryWorkspaceRoot(["/repo"]), { primary: "/repo", ignored: [] });
    assert.deepStrictEqual(selectPrimaryWorkspaceRoot([]), { primary: undefined, ignored: [] });
    const multiRootSelection = selectPrimaryWorkspaceRoot(["/repo", "/other", "/third"]);
    assert.strictEqual(multiRootSelection.primary, "/repo");
    assert.deepStrictEqual(multiRootSelection.ignored, ["/other", "/third"]);
    assert.strictEqual(multiRootSelection.warning?.includes("only the primary VS Code workspace folder"), true);
    assert.strictEqual(shouldRetryProjectProxyStatus(502), true);
    assert.strictEqual(shouldRetryProjectProxyStatus(503), true);
    assert.strictEqual(shouldRetryProjectProxyStatus(504), true);
    assert.strictEqual(shouldRetryProjectProxyStatus(500), false);

    assert.strictEqual(compareVersions("8.2.0", "8.1.9"), 1);
    assert.strictEqual(compareVersions("8.1.0", "8.1.0-alpha.1"), 1);
    assert.strictEqual(compareVersions("8.1.0-alpha.2", "8.1.0-alpha.10"), -1);
    assert.strictEqual(compareVersions("8.1.0-alpha.1", "8.1.0-beta.1"), -1);
    assert.strictEqual(compareVersions("8.1.0", "8.1.1"), -1);
    assert.strictEqual(compareVersions("8.10", "8.2"), 1);
    assert.strictEqual(compareVersions("8", "8.0.0"), 0);
    assert.strictEqual(compareVersions("8.1", "8.1.0"), 0);
    assert.strictEqual(compareVersions("8.1.1", "8.1"), 1);
    assert.strictEqual(compareVersions("8.1.0-main-4053-d8e6abb9", "8.1.0"), -1);
    assert.strictEqual(compareVersions("8.1.0", "8.1.0-main-4053-d8e6abb9"), 1);
    assert.strictEqual(compareVersions("refact 8.1.0", "8.1.0"), 0);
    assert.strictEqual(compareVersions("8.1.x", "8.1"), 0);
    assert.strictEqual(compareVersions("unparseable", "0.0.0"), 0);
    assert.strictEqual(compareVersions("v8.1.0+build.1", "8.1.0"), 0);
    assert.strictEqual(isPluginNewerThanDaemon("8.2.0", "8.1.9"), true);
    assert.strictEqual(isPluginNewerThanDaemon("8.1.0", "8.1.0-alpha.1"), true);
    assert.strictEqual(isPluginNewerThanDaemon("8.1.0", "8.1.0-main-4053-d8e6abb9"), true);
    assert.strictEqual(isPluginNewerThanDaemon("8.1.0", "8.1.0"), false);
    assert.strictEqual(daemonExecutableMatchesExpected(daemonStatus("8.2.0", 8488, undefined, "actual"), "8.1.0", "expected"), true);
    assert.strictEqual(daemonExecutableMatchesExpected(daemonStatus("8.0.0", 8488, undefined, "actual"), "8.1.0", "actual"), false);
    assert.strictEqual(daemonExecutableMatchesExpected(daemonStatus("8.1.0", 8488, undefined, "actual"), "8.1.0", "actual"), true);
    assert.strictEqual(daemonExecutableMatchesExpected(daemonStatus("8.1.0", 8488, undefined, "actual"), "8.1.0", "expected"), false);
    assert.strictEqual(daemonExecutableMatchesExpected(daemonStatus("8.1.0"), "8.1.0", "expected"), true);
    assert.strictEqual(daemonExecutableMatchesExpected(daemonStatus("8.1.0", 8488, undefined, "actual"), "8.1.0", undefined), true);
    assert.strictEqual(DAEMON_READY_TIMEOUT_MS, 30000);
    assert.strictEqual(DAEMON_HANDSHAKE_TIMEOUT_MS, 2000);
    assert.strictEqual(DAEMON_LAUNCH_NONCE_ENV, "REFACT_DAEMON_LAUNCH_NONCE");
    assert.ok(!("daemonStatusUrl" in require("./refactDaemon")), "the status route is retired");
    assert.strictEqual(DAEMON_SHUTDOWN_TIMEOUT_MS, 15000);
    assert.strictEqual(DAEMON_OPEN_PROJECT_TIMEOUT_MS, 130000);
    assert.strictEqual(INSTALL_LOCK_STALE_MS, 900000);

    runBackendStatusTests();
    await runRustBinaryBlobLifecycleTests();
    await runWorkspaceBusyTests();
    runLaunchRustLifecycleTests();

    await runBundledRefactSpawnTests();
    await runStandaloneResolutionTests();
    await runFallbackVersionResolutionTests();
    await runPreReceiptSharedInstallUpgradeTests();
    await runArchiveTraversalRejectedTest();
    await runDaemonUpgradeWaitsForExitTest();
    await runDaemonExecutableHashMismatchUpgradeTest();
    await runDaemonReadinessRejectsWrongHashReplacementTest();
    await runDaemonExecutableHashMatchReuseTest();
    await runDaemonUpgradeShutdownFailureTest();
    await runDaemonUpgradeTimeoutTest();
    await runDaemonReadinessEventDrivenTest();
    await runDaemonSpawnExitAndNonceTest();
    await runDaemonHandshakeTest();
    await runSha256OfFileCacheTest();
    await runCompatibleDaemonSkipsMissingBinaryTest();
    await runPrereleaseRuntimeDaemonRequirementTest();
    await runDaemonJsonDiscoveryTest();
    await runDaemonLifecycleOverHttpTest();
    await runDaemonAuthHeaderTest();
    runDaemonSpawnPortTests();
    runDaemonJsonPathOverrideTest();
    await runOpenProjectStaleTokenRetryTest();
    await runShutdownTokenRotationTest();
    await runDiskPortTokenMismatchRecoveryTest();
    await runProjectProxyRetryTest();
    await runSpawnFailureSurfacesLogTest();
    runSharedRefactPathMatchingTests();
    runRefactPathRegistrationPolicyTests();
    await runRefactPathUnixBlockTests();
}

function runDaemonSpawnPortTests() {
    assert.deepStrictEqual(daemonSpawnCommand("/bin/refact"), { command: "/bin/refact", args: ["daemon"] });
    assert.deepStrictEqual(daemonSpawnCommand("/bin/refact", 9000), {
        command: "/bin/refact",
        args: ["daemon", "--port", "9000"],
    });
    assert.deepStrictEqual(daemonSpawnCommand("/bin/refact", 9000.7), {
        command: "/bin/refact",
        args: ["daemon", "--port", "9000"],
    });
    for (const invalid of [0, -1, 65536, 70000, Number.NaN, Number.POSITIVE_INFINITY]) {
        assert.deepStrictEqual(daemonSpawnCommand("/bin/refact", invalid), {
            command: "/bin/refact",
            args: ["daemon"],
        });
    }
    assert.strictEqual(normalizeDaemonSpawnPort(1), 1);
    assert.strictEqual(normalizeDaemonSpawnPort(65535), 65535);
    assert.strictEqual(normalizeDaemonSpawnPort(undefined), undefined);
}

function runDaemonJsonPathOverrideTest() {
    const originalDaemonDir = process.env.REFACT_DAEMON_DIR;
    try {
        const override = path.join(os.tmpdir(), "refact-daemon-dir-override");
        process.env.REFACT_DAEMON_DIR = override;
        assert.strictEqual(resolveDaemonJsonPath(), path.join(override, "daemon.json"));
        delete process.env.REFACT_DAEMON_DIR;
        assert.strictEqual(
            resolveDaemonJsonPath("/home/test"),
            path.join("/home/test", ".cache", "refact", "daemon", "daemon.json"),
        );
    } finally {
        if (originalDaemonDir === undefined) {
            delete process.env.REFACT_DAEMON_DIR;
        } else {
            process.env.REFACT_DAEMON_DIR = originalDaemonDir;
        }
    }
}

function runBackendStatusTests() {
    assert.deepStrictEqual(backendConfigForStatus("connecting"), {
        backendReady: false,
        connectionStatus: "connecting",
        connectionIssue: null,
    });
    assert.deepStrictEqual(backendConfigForStatus("ready"), {
        backendReady: true,
        connectionStatus: "ready",
        connectionIssue: null,
    });
    assert.strictEqual(effectiveLspPortForStatus(8001, "connecting"), 0);
    assert.strictEqual(effectiveLspPortForStatus(8001, "ready"), 8001);
}

function runLaunchRustLifecycleTests() {
    assert.deepStrictEqual(connectionIssueForAttachError(new WorkspaceRequiredError()), { code: "workspace_required" });
    assert.strictEqual(connectionIssueForAttachError(new Error("Open a workspace folder before starting Refact.")), null);
    assert.strictEqual(connectionIssueForAttachError(new Error("workspace_busy secret path")), null);
    assert.deepStrictEqual(connectionIssueForAttachError(new Error("raw token private/path"), "engine_resolution"), { code: "engine_start_failed", stage: "engine_resolution" });
    assert.strictEqual(attachStateForDaemonOpenProject(), "starting");
    assert.strictEqual(browserUrlForBackendStatus({
        status: "connecting",
        debug: false,
        debugHttpPort: 8001,
        port: 8488,
        projectId: "abc",
        configuredHost: "machine.local",
        authToken: "token",
    }), "");
    assert.strictEqual(browserUrlForBackendStatus({
        status: "starting",
        debug: true,
        debugHttpPort: 8001,
        port: 0,
        projectId: "",
        configuredHost: "machine.local",
    }), "");
    assert.strictEqual(browserUrlForBackendStatus({
        status: "ready",
        debug: true,
        debugHttpPort: 8001,
        port: 0,
        projectId: "",
        configuredHost: "machine.local",
    }), "http://machine.local:8001/");
    assert.strictEqual(browserUrlForBackendStatus({
        status: "ready",
        debug: false,
        debugHttpPort: 8001,
        port: 8488,
        projectId: "abc",
        configuredHost: "machine.local",
        authToken: "token with/slash",
    }), "http://machine.local:8488/p/abc/?daemon_token=token%20with%2Fslash");
    assert.strictEqual(shouldRunLifecycleGeneration(2, 2), true);
    assert.strictEqual(shouldRunLifecycleGeneration(1, 2), false);
    assert.strictEqual(lspSocketCloseAction({
        generation: 1,
        currentGeneration: 2,
        reconnectGeneration: 1,
        socketIsCurrent: true,
        debug: false,
    }), "ignore");
    assert.strictEqual(lspSocketCloseAction({
        generation: 2,
        currentGeneration: 2,
        reconnectGeneration: 2,
        socketIsCurrent: false,
        debug: false,
    }), "ignore");
    assert.strictEqual(lspSocketCloseAction({
        generation: 2,
        currentGeneration: 2,
        reconnectGeneration: 2,
        socketIsCurrent: true,
        debug: false,
    }), "reconnect");
    assert.strictEqual(lspSocketCloseAction({
        generation: 2,
        currentGeneration: 2,
        reconnectGeneration: undefined,
        socketIsCurrent: true,
        debug: false,
    }), "disconnect");
    assert.strictEqual(lspSocketCloseAction({
        generation: 2,
        currentGeneration: 2,
        reconnectGeneration: 2,
        socketIsCurrent: true,
        debug: true,
    }), "disconnect");
}

async function runWorkspaceBusyTests() {
    /* eslint-disable @typescript-eslint/naming-convention */
    const busy = { project_id: "test", holder: "private holder", root: "/private/path", lease_path: "/private/lease", observed_at_ms: 1, holder_pid: 4082485, holder_http_port: 8005 };
    const body = JSON.stringify({ error: "private raw error", workspace_busy: busy });
    const expected = { code: "workspace_busy", holderPid: 4082485, holderHttpPort: 8005 };
    assert.deepStrictEqual(workspaceBusyIssue(409, body), expected);
    assert.strictEqual(workspaceBusyIssue(500, body), null);
    for (const invalid of ["not json", "{}", '{"workspace_busy":null}', '{"workspace_busy":[]}', '{"workspace_busy":{}}']) {
        assert.strictEqual(workspaceBusyIssue(409, invalid), null);
    }
    for (const invalid of [0, -1, 1.5, "8005", 4294967296]) {
        assert.deepStrictEqual(workspaceBusyIssue(409, JSON.stringify({ workspace_busy: { ...busy, holder_pid: invalid, holder_http_port: invalid } })), { code: "workspace_busy" });
    }
    assert.deepStrictEqual(workspaceBusyIssue(409, JSON.stringify({ workspace_busy: { ...busy, holder_http_port: 65536 } })), { code: "workspace_busy", holderPid: 4082485 });
    const requests: string[] = [];
    const sockets = new Set<Socket>();
    const server = http.createServer((request, response) => {
        requests.push(`${request.method} ${request.url}`);
        response.setHeader("Connection", "close");
        response.statusCode = 409;
        response.end(body);
    });
    server.on("connection", socket => {
        sockets.add(socket);
        socket.once("close", () => sockets.delete(socket));
    });
    await new Promise<void>(resolve => server.listen(0, "127.0.0.1", resolve));
    try {
        await assert.rejects(openProject("/test", { port: (server.address() as AddressInfo).port, authToken: "test-only", timeoutMs: 1000 }), error => {
            assert.ok(error instanceof WorkspaceBusyError);
            assert.deepStrictEqual(connectionIssueForAttachError(error), expected);
            assert.strictEqual(error.message.includes("private"), false);
            return true;
        });
        assert.deepStrictEqual(requests, ["POST /daemon/v1/projects/open"], "busy does not retry auth, shutdown, unlock, or adopt the holder");
    } finally {
        for (const socket of sockets) {
            socket.destroy();
        }
        await new Promise<void>(resolve => server.close(() => resolve()));
    }
}

async function runBundledRefactSpawnTests() {
    const assetPath = fs.mkdtempSync(path.join(os.tmpdir(), "refact-daemon-test-"));
    try {
        const refactPath = resolveBundledRefactPath(assetPath);
        writeExecutable(refactPath, "");

        assert.strictEqual(ensureBundledRefactPath(assetPath), refactPath);

        const spawned: string[] = [];
        let spawnedDaemon = false;
        const status = await spawnAndReturnStatus(refactPath, spawned, () => spawnedDaemon = true);

        await ensureDaemon(refactPath, {
            timeoutMs: 1,
            spawnDaemon: binPath => {
                spawned.push(binPath);
                spawnedDaemon = true;
            },
            readDaemonInfo: async () => spawnedDaemon ? status : undefined,
        });

        assert.deepStrictEqual(spawned, [refactPath]);

        fs.unlinkSync(refactPath);
        let readAttempts = 0;
        let ensureError: Error | undefined;
        try {
            await ensureDaemon(refactPath, {
                timeoutMs: 1,
                spawnDaemon: binPath => { spawned.push(binPath); },
                readDaemonInfo: async () => {
                    readAttempts++;
                    return undefined;
                },
            });
        } catch (error) {
            ensureError = error instanceof Error ? error : new Error(String(error));
        }

        assert.strictEqual(ensureError?.message, `refact binary not found at ${refactPath}`);
        assert.strictEqual(readAttempts, 1);
        assert.deepStrictEqual(spawned, [refactPath]);

        assert.strictEqual(missingBundledRefactError(assetPath), `refact binary not found in ${assetPath} — reinstall the extension`);
    } finally {
        fs.rmSync(assetPath, { recursive: true, force: true });
    }
}

async function runFallbackVersionResolutionTests() {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "refact-binary-fallback-test-"));
    try {
        const binaryName = "refact";
        const fallbackDownloadFile = async (url: string, destPath: string) => {
            if (url.includes("engine/v8.1.0/")) {
                throw new DownloadHttpError(404, `download failed 404 ${url}`);
            }
            fs.mkdirSync(path.dirname(destPath), { recursive: true });
            if (url.endsWith(".sha256")) {
                fs.writeFileSync(destPath, `${sha256FileSync(destPath.slice(0, -".sha256".length))}  archive\n`);
            } else {
                fs.writeFileSync(destPath, "archive");
            }
        };

        const fallbackHome = path.join(root, "fallback-home");
        const fallbackShared = path.join(fallbackHome, ".refact", "bin", binaryName);
        fs.mkdirSync(path.dirname(fallbackShared), { recursive: true });
        fs.writeFileSync(fallbackShared, "refact 7.9.0");
        recordIdeInstall(fallbackShared);
        const fallbackEvents: string[] = [];
        const fallbackDownloads: string[] = [];
        const fallbackResolved = await resolveRefactBinaryDetailed({
            minVersion: "8.1.0",
            pinnedVersion: "8.1.0",
            cacheDir: path.join(root, "fallback-cache"),
            pathEnv: "",
            homeDir: fallbackHome,
            platform: "linux",
            arch: "x64",
            runVersion: async binPath => fs.existsSync(binPath) ? fs.readFileSync(binPath, "utf8") : undefined,
            downloadFile: async (url, destPath) => {
                fallbackDownloads.push(url);
                await fallbackDownloadFile(url, destPath);
            },
            extractArchive: async (_archivePath, destDir) => {
                fs.writeFileSync(path.join(destDir, binaryName), "refact 8.0.5");
            },
            chmod: async () => undefined,
            listPublishedEngineVersions: async () => ["8.0.1", "8.0.5", "7.5.0"],
            onFallbackVersion: (pinned, chosen) => fallbackEvents.push(`${pinned}->${chosen}`),
        });
        assert.strictEqual(fallbackResolved.binPath, fallbackShared);
        assert.strictEqual(fallbackResolved.version, "8.0.5");
        assert.strictEqual(fallbackResolved.fallbackFromVersion, "8.1.0");
        assert.deepStrictEqual(fallbackEvents, ["8.1.0->8.0.5"]);
        assert.strictEqual(fs.readFileSync(fallbackShared, "utf8"), "refact 8.0.5");
        assert.strictEqual(fallbackDownloads[0].includes("engine/v8.1.0/"), true);
        assert.strictEqual(fallbackDownloads[fallbackDownloads.length - 1].includes("engine/v8.0.5/"), true);

        const reuseHome = path.join(root, "reuse-home");
        const reuseShared = path.join(reuseHome, ".refact", "bin", binaryName);
        fs.mkdirSync(path.dirname(reuseShared), { recursive: true });
        fs.writeFileSync(reuseShared, "refact 8.0.5");
        recordIdeInstall(reuseShared);
        const reuseDownloads: string[] = [];
        const reuseResolved = await resolveRefactBinaryDetailed({
            minVersion: "8.1.0",
            pinnedVersion: "8.1.0",
            cacheDir: path.join(root, "reuse-cache"),
            pathEnv: "",
            homeDir: reuseHome,
            platform: "linux",
            arch: "x64",
            runVersion: async binPath => fs.existsSync(binPath) ? fs.readFileSync(binPath, "utf8") : undefined,
            downloadFile: async url => {
                reuseDownloads.push(url);
                throw new DownloadHttpError(404, `download failed 404 ${url}`);
            },
            listPublishedEngineVersions: async () => ["8.0.5"],
        });
        assert.strictEqual(reuseResolved.binPath, reuseShared);
        assert.strictEqual(reuseResolved.version, "8.0.5");
        assert.strictEqual(reuseResolved.fallbackFromVersion, "8.1.0");
        assert.strictEqual(reuseDownloads.length, 1);
        assert.strictEqual(fs.readFileSync(reuseShared, "utf8"), "refact 8.0.5");

        let onlyPinnedError: Error | undefined;
        try {
            await resolveRefactBinaryDetailed({
                minVersion: "8.1.0",
                pinnedVersion: "8.1.0",
                cacheDir: path.join(root, "only-pinned-cache"),
                pathEnv: "",
                homeDir: path.join(root, "only-pinned-home"),
                platform: "linux",
                arch: "x64",
                runVersion: async binPath => fs.existsSync(binPath) ? fs.readFileSync(binPath, "utf8") : undefined,
                downloadFile: async url => {
                    throw new DownloadHttpError(404, `download failed 404 ${url}`);
                },
                listPublishedEngineVersions: async () => ["8.1.0"],
            });
        } catch (error) {
            onlyPinnedError = error instanceof Error ? error : new Error(String(error));
        }
        assert.strictEqual(onlyPinnedError?.message.includes("no published engine release could be used instead"), true);
        assert.strictEqual(onlyPinnedError?.message.includes("download failed 404"), true);

        let browsed = false;
        let serverError: Error | undefined;
        try {
            await resolveRefactBinaryDetailed({
                minVersion: "8.1.0",
                pinnedVersion: "8.1.0",
                cacheDir: path.join(root, "http-error-cache"),
                pathEnv: "",
                homeDir: path.join(root, "http-error-home"),
                platform: "linux",
                arch: "x64",
                runVersion: async binPath => fs.existsSync(binPath) ? fs.readFileSync(binPath, "utf8") : undefined,
                downloadFile: async url => {
                    throw new DownloadHttpError(503, `download failed 503 ${url}`);
                },
                listPublishedEngineVersions: async () => {
                    browsed = true;
                    return ["8.0.5"];
                },
            });
        } catch (error) {
            serverError = error instanceof Error ? error : new Error(String(error));
        }
        assert.strictEqual(browsed, false);
        assert.strictEqual(serverError?.message.includes("download failed 503"), true);

        const prereleaseHome = path.join(root, "prerelease-home");
        const prereleaseDownloads: string[] = [];
        const prereleaseResolved = await resolveRefactBinaryDetailed({
            minVersion: "8.1.0",
            pinnedVersion: "8.1.0",
            cacheDir: path.join(root, "prerelease-cache"),
            pathEnv: "",
            homeDir: prereleaseHome,
            platform: "linux",
            arch: "x64",
            runVersion: async binPath => fs.existsSync(binPath) ? fs.readFileSync(binPath, "utf8") : undefined,
            downloadFile: async (url, destPath) => {
                prereleaseDownloads.push(url);
                await fallbackDownloadFile(url, destPath);
            },
            extractArchive: async (_archivePath, destDir) => {
                fs.writeFileSync(path.join(destDir, binaryName), "refact 8.0.5");
            },
            chmod: async () => undefined,
            listPublishedEngineVersions: async () => ["8.0.5-rc-abc", "8.0.1"],
        });
        assert.strictEqual(prereleaseResolved.version, "8.0.5");
        assert.strictEqual(prereleaseResolved.fallbackFromVersion, "8.1.0");
        assert.strictEqual(prereleaseDownloads.some(url => url.includes("engine/v8.0.5-rc-abc/")), true);

        assert.deepStrictEqual(parsePublishedEngineVersions(`[
            {"tag_name": "release/v8.2.3"},
            {"tag_name": "engine/v8.2.3"},
            {"tag_name": "engine/v8.2.4-foo-abc", "prerelease": true},
            {"tag_name": "v8.2.3-build-tag"},
            {"name": "no tag"},
            {"tag_name": "engine/v"}
        ]`), ["8.2.3", "8.2.4-foo-abc"]);
        assert.deepStrictEqual(parsePublishedEngineVersions("not json"), []);
        assert.deepStrictEqual(parsePublishedEngineVersions("{\"tag_name\": \"engine/v1\"}"), []);
    } finally {
        fs.rmSync(root, { recursive: true, force: true });
    }
}

async function runStandaloneResolutionTests() {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "refact-binary-resolver-test-"));
    try {
        const explicit = path.join(root, "custom", process.platform === "win32" ? "refact.exe" : "refact");
        const explicitBundleDir = path.join(root, "explicit-assets");
        const explicitBundledRefact = resolveBundledRefactPath(explicitBundleDir);
        fs.mkdirSync(path.dirname(explicitBundledRefact), { recursive: true });
        fs.writeFileSync(explicitBundledRefact, "refact 9.0.0");
        let shortcutDownloadStarts = 0;
        assert.strictEqual(await resolveRefactBinary({
            explicitPath: explicit,
            bundledDir: explicitBundleDir,
            minVersion: "9.0.0",
            pinnedVersion: "9.0.0",
            cacheDir: path.join(root, "cache"),
            pathEnv: "",
            homeDir: path.join(root, "home"),
            runVersion: async () => {
                throw new Error("explicit path should skip bundled version checks");
            },
            onDownloadStart: () => { shortcutDownloadStarts++; },
        }), path.resolve(explicit));
        assert.strictEqual(shortcutDownloadStarts, 0);

        const binaryName = "refact";
        const pathDir = path.join(root, "path-bin");
        const homeDir = path.join(root, "home");
        const cacheDir = path.join(root, "cache");
        const bundledDir = path.join(root, "assets");
        const pathRefact = path.join(pathDir, binaryName);
        const homeRefact = path.join(homeDir, ".refact", "bin", binaryName);
        const bundledRefact = resolveBundledRefactPath(bundledDir);
        fs.mkdirSync(path.dirname(pathRefact), { recursive: true });
        fs.mkdirSync(path.dirname(homeRefact), { recursive: true });
        fs.mkdirSync(path.dirname(bundledRefact), { recursive: true });
        fs.writeFileSync(pathRefact, "refact 8.1.0");
        fs.writeFileSync(homeRefact, "refact 8.1.0");
        fs.writeFileSync(bundledRefact, "refact 8.1.0");

        const bundledVersionChecks: string[] = [];
        const bundledPreferred = await resolveRefactBinary({
            bundledDir,
            minVersion: "8.1.0",
            pinnedVersion: "8.1.0",
            cacheDir,
            pathEnv: pathDir,
            homeDir,
            platform: "linux",
            arch: "x64",
            runVersion: async binPath => {
                bundledVersionChecks.push(binPath);
                return fs.readFileSync(binPath, "utf8");
            },
            downloadFile: async () => {
                throw new Error("download should be skipped when bundled refact is compatible");
            },
            onDownloadStart: () => { shortcutDownloadStarts++; },
        });
        assert.strictEqual(bundledPreferred, homeRefact);
        assert.deepStrictEqual(bundledVersionChecks, [homeRefact]);
        assert.strictEqual(shortcutDownloadStarts, 0);

        const compatibleSharedAlongsideBundle = await resolveCompatibleSharedRefactBinaryOrNull(
            homeDir,
            "8.1.0",
            "linux",
            async binPath => fs.readFileSync(binPath, "utf8"),
        );
        assert.strictEqual(compatibleSharedAlongsideBundle?.binPath, homeRefact);

        const versionChecks: string[] = [];
        const sharedPreferred = await resolveRefactBinary({
            minVersion: "8.1.0",
            pinnedVersion: "8.1.0",
            cacheDir,
            pathEnv: pathDir,
            homeDir,
            platform: "linux",
            arch: "x64",
            runVersion: async binPath => {
                versionChecks.push(binPath);
                return "refact 8.1.0";
            },
            downloadFile: async () => {
                throw new Error("download should be skipped when shared refact is compatible");
            },
            onDownloadStart: () => { shortcutDownloadStarts++; },
        });
        assert.strictEqual(sharedPreferred, homeRefact);
        assert.deepStrictEqual(versionChecks, [homeRefact]);
        assert.strictEqual(shortcutDownloadStarts, 0);

        fs.writeFileSync(homeRefact, "refact 7.9.0");
        const incompatibleSharedSkipped = await resolveRefactBinary({
            minVersion: "8.1.0",
            pinnedVersion: "8.1.0",
            cacheDir,
            pathEnv: pathDir,
            homeDir,
            platform: "linux",
            arch: "x64",
            runVersion: async binPath => fs.readFileSync(binPath, "utf8"),
            downloadFile: async () => {
                throw new Error("download should be skipped when PATH refact is compatible");
            },
            onDownloadStart: () => { shortcutDownloadStarts++; },
        });
        assert.strictEqual(incompatibleSharedSkipped, pathRefact);
        assert.strictEqual(fs.readFileSync(homeRefact, "utf8"), "refact 7.9.0");
        assert.strictEqual(shortcutDownloadStarts, 0);

        const downloads: string[] = [];
        const downloadEvents: string[] = [];
        fs.rmSync(pathRefact);
        recordIdeInstall(homeRefact);
        let downloadStarts = 0;
        const extracted = await resolveRefactBinary({
            minVersion: "8.1.0",
            pinnedVersion: "8.1.0",
            cacheDir,
            bundledDir: path.join(root, "missing-assets"),
            pathEnv: pathDir,
            homeDir,
            platform: "linux",
            arch: "x64",
            runVersion: async binPath => fs.readFileSync(binPath, "utf8"),
            onDownloadStart: () => {
                downloadStarts++;
                downloadEvents.push("start");
            },
            downloadFile: async (url, destPath) => {
                downloadEvents.push(url);
                downloads.push(url);
                fs.mkdirSync(path.dirname(destPath), { recursive: true });
                if (url.endsWith(".sha256")) {
                    fs.writeFileSync(destPath, `${sha256FileSync(path.join(path.dirname(destPath), "refact-8.1.0-x86_64-unknown-linux-gnu.tar.gz"))}  archive\n`);
                } else {
                    fs.writeFileSync(destPath, "archive");
                }
            },
            extractArchive: async (_archivePath, destDir) => {
                fs.writeFileSync(path.join(destDir, "refact"), "refact 8.1.0");
            },
            chmod: async () => undefined,
        });
        assert.strictEqual(extracted, homeRefact);
        assert.notStrictEqual(extracted, path.join(cacheDir, "8.1.0", "x86_64-unknown-linux-gnu", "refact"));
        assert.strictEqual(downloadStarts, 1);
        assert.deepStrictEqual(downloads, [
            "https://github.com/JegernOUTT/refact/releases/download/engine/v8.1.0/refact-8.1.0-x86_64-unknown-linux-gnu.tar.gz",
            "https://github.com/JegernOUTT/refact/releases/download/engine/v8.1.0/refact-8.1.0-x86_64-unknown-linux-gnu.tar.gz.sha256",
        ]);
        assert.deepStrictEqual(downloadEvents, [
            "start",
            "https://github.com/JegernOUTT/refact/releases/download/engine/v8.1.0/refact-8.1.0-x86_64-unknown-linux-gnu.tar.gz",
            "https://github.com/JegernOUTT/refact/releases/download/engine/v8.1.0/refact-8.1.0-x86_64-unknown-linux-gnu.tar.gz.sha256",
        ]);

        const failedHomeDir = path.join(root, "failed-home");
        const failedCacheDir = path.join(root, "failed-cache");
        let failedDownloads = 0;
        let failedResolutionError: Error | undefined;
        try {
            await resolveRefactBinary({
                minVersion: "8.2.0",
                pinnedVersion: "8.2.0",
                cacheDir: failedCacheDir,
                bundledDir: path.join(root, "failed-missing-assets"),
                pathEnv: "",
                homeDir: failedHomeDir,
                platform: "linux",
                arch: "x64",
                runVersion: async binPath => fs.existsSync(binPath) ? fs.readFileSync(binPath, "utf8") : undefined,
                downloadFile: async url => {
                    failedDownloads++;
                    throw new Error(`download offline: ${url}`);
                },
            });
        } catch (error) {
            failedResolutionError = error instanceof Error ? error : new Error(String(error));
        }
        assert.strictEqual(failedDownloads, 1);
        assert.strictEqual(failedResolutionError?.message.includes("Refact engine release 8.2.0 is unavailable or failed to download"), true);
        assert.strictEqual(failedResolutionError?.message.includes("refactai.binaryPath"), true);
        assert.strictEqual(failedResolutionError?.message.includes("download offline"), true);

        const lockHomeDir = path.join(root, "lock-home");
        const lockCacheDir = path.join(root, "lock-cache");
        const lockRefact = path.join(lockHomeDir, ".refact", "bin", binaryName);
        const lockPath = path.join(path.dirname(lockRefact), ".install.lock");
        fs.mkdirSync(path.dirname(lockRefact), { recursive: true });
        fs.writeFileSync(lockRefact, "refact 7.9.0");
        recordIdeInstall(lockRefact);
        fs.writeFileSync(lockPath, "held");
        let markPreLockChecksDone: (() => void) | undefined;
        const preLockChecksDone = new Promise<void>(resolve => { markPreLockChecksDone = resolve; });
        let lockDownloads = 0;
        let lockVersionReads = 0;
        const lockedResolve = resolveRefactBinary({
            minVersion: "8.1.0",
            pinnedVersion: "8.1.0",
            cacheDir: lockCacheDir,
            pathEnv: "",
            homeDir: lockHomeDir,
            platform: "linux",
            arch: "x64",
            installLockRetryMs: 5,
            installLockTimeoutMs: 2000,
            runVersion: async binPath => {
                assert.strictEqual(binPath, lockRefact);
                lockVersionReads++;
                if (lockVersionReads === 2) {
                    markPreLockChecksDone?.();
                }
                return fs.readFileSync(binPath, "utf8");
            },
            downloadFile: async () => {
                lockDownloads++;
                throw new Error("download should be skipped after install lock re-check");
            },
            extractArchive: async () => undefined,
            chmod: async () => undefined,
        });
        await preLockChecksDone;
        fs.writeFileSync(lockRefact, "refact 8.1.0");
        fs.rmSync(lockPath, { force: true });
        assert.strictEqual(await lockedResolve, lockRefact);
        assert.strictEqual(lockDownloads, 0);
        assert.strictEqual(lockVersionReads >= 3, true);

        const staleLockHomeDir = path.join(root, "stale-lock-home");
        const staleLockCacheDir = path.join(root, "stale-lock-cache");
        const staleLockRefact = path.join(staleLockHomeDir, ".refact", "bin", binaryName);
        const staleLockPath = path.join(path.dirname(staleLockRefact), ".install.lock");
        const staleLockSnapshots: string[] = [];
        const staleDownloads: string[] = [];
        fs.mkdirSync(path.dirname(staleLockRefact), { recursive: true });
        fs.writeFileSync(staleLockPath, "pid=9223372036854775807\ntimestamp_ms=1000\n");
        const staleResolved = await resolveRefactBinary({
            minVersion: "8.1.0",
            pinnedVersion: "8.1.0",
            cacheDir: staleLockCacheDir,
            pathEnv: "",
            homeDir: staleLockHomeDir,
            platform: "linux",
            arch: "x64",
            installLockRetryMs: 5,
            installLockTimeoutMs: 500,
            installLockStaleMs: 100,
            installLockNowMs: () => 10000,
            runVersion: async binPath => fs.existsSync(binPath) ? fs.readFileSync(binPath, "utf8") : undefined,
            downloadFile: async (url, destPath) => {
                staleDownloads.push(url);
                staleLockSnapshots.push(fs.readFileSync(staleLockPath, "utf8"));
                fs.mkdirSync(path.dirname(destPath), { recursive: true });
                if (url.endsWith(".sha256")) {
                    fs.writeFileSync(destPath, `${sha256FileSync(path.join(path.dirname(destPath), "refact-8.1.0-x86_64-unknown-linux-gnu.tar.gz"))}  archive\n`);
                } else {
                    fs.writeFileSync(destPath, "archive");
                }
            },
            extractArchive: async (_archivePath, destDir) => {
                fs.writeFileSync(path.join(destDir, "refact"), "refact 8.1.0");
            },
            chmod: async () => undefined,
        });
        assert.strictEqual(staleResolved, staleLockRefact);
        assert.strictEqual(fs.readFileSync(staleLockRefact, "utf8"), "refact 8.1.0");
        assert.strictEqual(staleDownloads.length, 2);
        assert.strictEqual(staleLockSnapshots.some(text => text.includes(`pid=${process.pid}`) && text.includes("timestamp_ms=10000")), true);
        assert.strictEqual(fs.existsSync(staleLockPath), false);
    } finally {
        fs.rmSync(root, { recursive: true, force: true });
    }

    assert.strictEqual(extractRefactVersion("refact 8.1.0\n"), "8.1.0");
    assert.deepStrictEqual(refactReleaseAsset("8.1.0", "aarch64-pc-windows-msvc", "win32"), {
        target: "aarch64-pc-windows-msvc",
        archiveName: "refact-8.1.0-aarch64-pc-windows-msvc.zip",
        archiveUrl: "https://github.com/JegernOUTT/refact/releases/download/engine/v8.1.0/refact-8.1.0-aarch64-pc-windows-msvc.zip",
        sha256Url: "https://github.com/JegernOUTT/refact/releases/download/engine/v8.1.0/refact-8.1.0-aarch64-pc-windows-msvc.zip.sha256",
    });
}

async function runPreReceiptSharedInstallUpgradeTests() {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "refact-pre-receipt-upgrade-test-"));
    try {
        const readVersion = async (binPath: string) => fs.existsSync(binPath) ? fs.readFileSync(binPath, "utf8") : undefined;
        const upgradeFrom = async (name: string, installed: string, linkIntoPath: boolean) => {
            const homeDir = path.join(root, name);
            const shared = path.join(homeDir, ".refact", "bin", "refact");
            fs.mkdirSync(path.dirname(shared), { recursive: true });
            fs.writeFileSync(shared, installed);
            const pathDir = path.join(homeDir, ".local", "bin");
            if (linkIntoPath) {
                fs.mkdirSync(pathDir, { recursive: true });
                fs.symlinkSync(shared, path.join(pathDir, "refact"));
            }
            const downloads: string[] = [];
            const resolved = await resolveRefactBinaryDetailed({
                minVersion: "8.9.0",
                pinnedVersion: "8.9.0",
                cacheDir: path.join(homeDir, "cache"),
                pathEnv: linkIntoPath ? pathDir : "",
                homeDir,
                platform: "linux",
                arch: "x64",
                runVersion: readVersion,
                downloadFile: async (url, destPath) => {
                    downloads.push(url);
                    fs.mkdirSync(path.dirname(destPath), { recursive: true });
                    fs.writeFileSync(destPath, url.endsWith(".sha256")
                        ? `${sha256FileSync(destPath.slice(0, -".sha256".length))}  archive\n`
                        : "archive");
                },
                extractArchive: async (_archivePath, destDir) => {
                    fs.writeFileSync(path.join(destDir, "refact"), "refact 8.9.0");
                },
                chmod: async () => undefined,
            });
            return { shared, resolved, downloads };
        };

        const plain = await upgradeFrom("plain", "refact 8.6.4", false);
        assert.deepStrictEqual(plain.resolved, { binPath: plain.shared, version: "8.9.0" });
        assert.strictEqual(fs.readFileSync(plain.shared, "utf8"), "refact 8.9.0");
        assert.strictEqual(plain.downloads.length, 2);
        assert.strictEqual(await isIdeOwnedRefact(plain.shared), true);

        if (process.platform !== "win32") {
            const linked = await upgradeFrom("linked", "refact 8.7.1-main-298-86d0dde2", true);
            assert.deepStrictEqual(linked.resolved, { binPath: linked.shared, version: "8.9.0" });
            assert.strictEqual(fs.readFileSync(linked.shared, "utf8"), "refact 8.9.0");
        }

        const currentHome = path.join(root, "current-external");
        const currentShared = path.join(currentHome, ".refact", "bin", "refact");
        fs.mkdirSync(path.dirname(currentShared), { recursive: true });
        fs.writeFileSync(currentShared, "refact 8.9.0");
        const kept = await resolveRefactBinaryDetailed({
            minVersion: "9.0.0",
            pinnedVersion: "9.0.0",
            cacheDir: path.join(currentHome, "cache"),
            pathEnv: "",
            homeDir: currentHome,
            platform: "linux",
            arch: "x64",
            runVersion: readVersion,
            downloadFile: async () => {
                throw new Error("an external install from the receipt era must not be replaced");
            },
        });
        assert.deepStrictEqual(kept, { binPath: currentShared, version: "8.9.0" });
        assert.strictEqual(fs.readFileSync(currentShared, "utf8"), "refact 8.9.0");
    } finally {
        fs.rmSync(root, { recursive: true, force: true });
    }
}

function sha256FileSync(filePath: string): string {
    return crypto.createHash("sha256").update(fs.readFileSync(filePath)).digest("hex");
}

function recordIdeInstall(filePath: string) {
    const stat = fs.statSync(filePath);
    fs.writeFileSync(path.join(path.dirname(filePath), ".ide-engine-owner"), `${stat.size}:${Math.floor(stat.mtimeMs)}:${sha256FileSync(filePath)}\n`);
}

async function runArchiveTraversalRejectedTest() {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "refact-archive-slip-test-"));
    try {
        const archivePath = path.join(root, "evil.zip");
        const destDir = path.join(root, "dest");
        fs.mkdirSync(destDir);
        fs.writeFileSync(archivePath, zipStoredEntry("../evil", Buffer.from("oops")));

        let error: Error | undefined;
        try {
            await extractRefactArchive(archivePath, destDir);
        } catch (caught) {
            error = caught instanceof Error ? caught : new Error(String(caught));
        }

        assert.strictEqual(error?.message, "archive entry escapes target directory: ../evil");
        assert.strictEqual(fs.existsSync(path.join(root, "evil")), false);
    } finally {
        fs.rmSync(root, { recursive: true, force: true });
    }
}

function zipStoredEntry(name: string, data: Buffer): Buffer {
    const nameBytes = Buffer.from(name, "utf8");
    const crc = crc32(data);
    const local = Buffer.alloc(30 + nameBytes.length);
    local.writeUInt32LE(0x04034b50, 0);
    local.writeUInt16LE(20, 4);
    local.writeUInt16LE(0x800, 6);
    local.writeUInt16LE(0, 8);
    local.writeUInt32LE(crc, 14);
    local.writeUInt32LE(data.length, 18);
    local.writeUInt32LE(data.length, 22);
    local.writeUInt16LE(nameBytes.length, 26);
    nameBytes.copy(local, 30);

    const central = Buffer.alloc(46 + nameBytes.length);
    central.writeUInt32LE(0x02014b50, 0);
    central.writeUInt16LE(20, 4);
    central.writeUInt16LE(20, 6);
    central.writeUInt16LE(0x800, 8);
    central.writeUInt16LE(0, 10);
    central.writeUInt32LE(crc, 16);
    central.writeUInt32LE(data.length, 20);
    central.writeUInt32LE(data.length, 24);
    central.writeUInt16LE(nameBytes.length, 28);
    nameBytes.copy(central, 46);

    const eocd = Buffer.alloc(22);
    eocd.writeUInt32LE(0x06054b50, 0);
    eocd.writeUInt16LE(1, 8);
    eocd.writeUInt16LE(1, 10);
    eocd.writeUInt32LE(central.length, 12);
    eocd.writeUInt32LE(local.length + data.length, 16);

    return Buffer.concat([local, data, central, eocd]);
}

function crc32(data: Buffer): number {
    let crc = 0xffffffff;
    for (const byte of data) {
        crc ^= byte;
        for (let i = 0; i < 8; i++) {
            crc = (crc >>> 1) ^ (0xedb88320 & -(crc & 1));
        }
    }
    return (crc ^ 0xffffffff) >>> 0;
}

async function spawnAndReturnStatus(
    refactPath: string,
    spawned: string[],
    onSpawn: () => void,
): Promise<DaemonStatus> {
    return ensureDaemon(refactPath, {
        timeoutMs: 1,
        spawnDaemon: binPath => {
            spawned.push(binPath);
            onSpawn();
        },
        readDaemonInfo: async () => spawned.length > 0 ? daemonStatus() : undefined,
    });
}

async function runDaemonUpgradeWaitsForExitTest() {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "refact-daemon-upgrade-wait-"));
    try {
        const refactPath = resolveBundledRefactPath(root);
        writeExecutable(refactPath, "");
        const daemonJsonPath = path.join(root, "daemon.json");
        writeDaemonInfo(daemonJsonPath, { port: 8488, pid: 4242, version: "8.1.0", started_at_ms: 7, auth_token: "t" });
        const signals = new FakeDaemonSignals();
        const order: string[] = [];
        const shutdowns = new Counter();
        let spawned = false;
        let reads = 0;
        const done = ensureDaemon(refactPath, {
            pluginVersion: "8.2.0",
            daemonJsonPath,
            signals,
            timeoutMs: 1000,
            shutdownTimeoutMs: 1000,
            readDaemonInfo: async () => {
                reads++;
                return spawned ? daemonStatus("8.2.0", 8488, "t", undefined, 5151) : daemonStatus("8.1.0", 8488, "t", undefined, 4242);
            },
            shutdownDaemon: async (port, reason) => {
                assert.strictEqual(port, 8488);
                assert.strictEqual(reason, "upgrade");
                order.push("shutdown");
                shutdowns.increment();
            },
            isProcessRunning: pid => {
                assert.strictEqual(pid, 4242);
                return fs.existsSync(daemonJsonPath);
            },
            spawnDaemon: binPath => {
                assert.strictEqual(binPath, refactPath);
                order.push("spawn");
                spawned = true;
            },
        });
        await shutdowns.reached(1);
        await flushEvents();
        await flushEvents();
        assert.deepStrictEqual(order, ["shutdown"], "the replacement waits for the old daemon to go away");
        assert.strictEqual(signals.watchers, 1);
        assert.deepStrictEqual(signals.deadlines(), [1000], "one deadline, no polling interval");
        assert.strictEqual(reads, 1, "only discovery read the daemon; the exit wait never reads status");
        await flushEvents();
        assert.deepStrictEqual(order, ["shutdown"], "without an event nothing re-evaluates");

        fs.rmSync(daemonJsonPath);
        signals.signal();
        const status = await done;
        assert.strictEqual(status.version, "8.2.0");
        assert.deepStrictEqual(order, ["shutdown", "spawn"]);
        assert.strictEqual(signals.closed, signals.watchers, "every watcher is closed");
        assert.strictEqual(signals.timers.size, 0, "every deadline is cleared");
        assert.ok(signals.dirs.every(dir => dir === root));
    } finally {
        fs.rmSync(root, { recursive: true, force: true });
    }
}

async function runDaemonExecutableHashMismatchUpgradeTest() {
    const assetPath = fs.mkdtempSync(path.join(os.tmpdir(), "refact-daemon-hash-mismatch-"));
    try {
        const refactPath = resolveBundledRefactPath(assetPath);
        writeExecutable(refactPath, "expected executable bytes");

        let shutdownReason: string | undefined;
        let spawned = false;
        const status = await ensureDaemon(refactPath, {
            pluginVersion: "8.1.0",
            timeoutMs: 1000,
            shutdownTimeoutMs: 1000,
            readDaemonInfo: async () => spawned
                ? daemonStatus("8.1.0", 8488, undefined, await sha256OfFile(refactPath))
                : daemonStatus("8.1.0", 8488, undefined, "different-sha256"),
            shutdownDaemon: async (_port, reason) => {
                shutdownReason = reason;
            },
            spawnDaemon: binPath => {
                assert.strictEqual(binPath, refactPath);
                spawned = true;
            },
            isProcessRunning: () => false,
        });

        assert.strictEqual(status.executable_sha256, await sha256OfFile(refactPath));
        assert.strictEqual(shutdownReason, "upgrade");
        assert.strictEqual(spawned, true);
    } finally {
        fs.rmSync(assetPath, { recursive: true, force: true });
    }
}

async function runDaemonReadinessRejectsWrongHashReplacementTest() {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "refact-daemon-ready-wrong-hash-"));
    try {
        const refactPath = resolveBundledRefactPath(root);
        writeExecutable(refactPath, "readiness gate executable bytes");
        const expected = await sha256OfFile(refactPath);
        const signals = new FakeDaemonSignals();
        const evaluated = new Counter();
        let spawned = false;
        let evaluations = 0;
        const done = ensureDaemon(refactPath, {
            pluginVersion: "8.1.0",
            daemonJsonPath: path.join(root, "daemon.json"),
            signals,
            timeoutMs: 1000,
            shutdownTimeoutMs: 1000,
            readDaemonInfo: async () => {
                if (!spawned) { return daemonStatus("8.1.0", 8488, undefined, "stale-sha256"); }
                evaluations += 1;
                queueMicrotask(() => evaluated.increment());
                return evaluations <= 2
                    ? daemonStatus("8.1.0", 8488, undefined, "foreign-sha256")
                    : daemonStatus("8.1.0", 8488, undefined, expected);
            },
            shutdownDaemon: async () => undefined,
            spawnDaemon: () => { spawned = true; },
            isProcessRunning: () => false,
        });
        await evaluated.reached(1);
        assert.strictEqual(evaluations, 1, "readiness is evaluated once at the start");
        signals.signal();
        await evaluated.reached(2);
        assert.strictEqual(evaluations, 2, "and again for each daemon event, never on a timer");
        signals.signal();
        const status = await done;
        assert.strictEqual(status.executable_sha256, expected);
        assert.strictEqual(evaluations, 3, "wrong-hash replacements are rejected until the right executable answers");
    } finally {
        fs.rmSync(root, { recursive: true, force: true });
    }
}

async function runDaemonExecutableHashMatchReuseTest() {
    const assetPath = fs.mkdtempSync(path.join(os.tmpdir(), "refact-daemon-hash-match-"));
    try {
        const refactPath = resolveBundledRefactPath(assetPath);
        writeExecutable(refactPath, "matching executable bytes");
        const executableSha256 = await sha256OfFile(refactPath);
        let shutdownCalled = false;
        let spawned = false;

        const status = await ensureDaemon(refactPath, {
            pluginVersion: "8.1.0",
            readDaemonInfo: async () => daemonStatus("8.1.0", 8488, undefined, executableSha256),
            shutdownDaemon: async () => { shutdownCalled = true; },
            spawnDaemon: () => { spawned = true; },
        });

        assert.strictEqual(status.executable_sha256, executableSha256);
        assert.strictEqual(shutdownCalled, false);
        assert.strictEqual(spawned, false);
    } finally {
        fs.rmSync(assetPath, { recursive: true, force: true });
    }
}

async function runDaemonUpgradeTimeoutTest() {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "refact-daemon-upgrade-timeout-"));
    try {
        const refactPath = resolveBundledRefactPath(root);
        writeExecutable(refactPath, "");
        const daemonJsonPath = path.join(root, "daemon.json");
        writeDaemonInfo(daemonJsonPath, { port: 8488, pid: 1, version: "8.1.0", auth_token: "t" });
        const signals = new FakeDaemonSignals();
        const shutdowns = new Counter();
        let spawnCount = 0;
        let shutdownCount = 0;
        const outcome = rejection(ensureDaemon(refactPath, {
            pluginVersion: "8.2.0",
            daemonJsonPath,
            signals,
            shutdownTimeoutMs: 600,
            spawnDaemon: () => { spawnCount++; },
            shutdownDaemon: async () => { shutdownCount++; shutdowns.increment(); },
            readDaemonInfo: async () => daemonStatus("8.1.0"),
            isProcessRunning: () => true,
        }));
        await shutdowns.reached(1);
        await flushEvents();
        await flushEvents();
        assert.deepStrictEqual(signals.deadlines(), [600]);
        signals.expire();
        const error = await outcome;
        assert.strictEqual(spawnCount, 0);
        assert.strictEqual(shutdownCount, 1);
        assert.strictEqual(
            error.message,
            "Refact daemon on port 8488 did not exit within 1s after shutdown. Retry shortly, or stop process 1 before retrying.",
        );
        assert.strictEqual(signals.closed, signals.watchers);
        assert.strictEqual(signals.timers.size, 0);
    } finally {
        fs.rmSync(root, { recursive: true, force: true });
    }
}

async function runDaemonUpgradeShutdownFailureTest() {
    const assetPath = fs.mkdtempSync(path.join(os.tmpdir(), "refact-daemon-upgrade-shutdown-fail-"));
    try {
        const refactPath = resolveBundledRefactPath(assetPath);
        writeExecutable(refactPath, "");
        let spawnCount = 0;
        let ensureError: Error | undefined;

        try {
            await ensureDaemon(refactPath, {
                pluginVersion: "8.2.0",
                spawnDaemon: () => { spawnCount++; },
                shutdownDaemon: async () => {
                    throw new Error("401 stale token");
                },
                readDaemonInfo: async () => daemonStatus("8.1.0"),
                isProcessRunning: () => false,
            });
        } catch (error) {
            ensureError = error instanceof Error ? error : new Error(String(error));
        }

        assert.strictEqual(spawnCount, 0);
        assert.strictEqual(
            ensureError?.message,
            "Refact daemon shutdown failed before upgrade on port 8488: 401 stale token",
        );
    } finally {
        fs.rmSync(assetPath, { recursive: true, force: true });
    }
}

async function runDaemonReadinessEventDrivenTest() {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "refact-daemon-ready-events-"));
    try {
        const refactPath = resolveBundledRefactPath(root);
        writeExecutable(refactPath, "");
        const daemonJsonPath = path.join(root, "daemon.json");
        const logPath = path.join(root, "logs", "daemon.log");
        fs.mkdirSync(path.dirname(logPath), { recursive: true });
        fs.writeFileSync(logPath, "daemon boot log line\n");
        type RunState = { up: boolean; reads: number; counter: Counter };
        const run = (signals: FakeDaemonSignals, state: RunState, watchFails = false) => {
            if (watchFails) { signals.watch = () => { throw new Error("ENOSPC"); }; }
            return ensureDaemon(refactPath, {
                pluginVersion: "8.1.0", daemonJsonPath, signals, timeoutMs: 30000,
                readDaemonInfo: async () => { state.reads++; queueMicrotask(() => state.counter.increment()); return state.up ? daemonStatus("8.1.0") : undefined; },
                spawnDaemon: () => undefined,
            });
        };

        const signals = new FakeDaemonSignals();
        const state: RunState = { up: false, reads: 0, counter: new Counter() };
        const done = run(signals, state);
        await state.counter.reached(2);
        assert.strictEqual(state.reads, 2, "one discovery read and one initial readiness check");
        for (let turn = 0; turn < 25; turn++) { await flushEvents(); }
        assert.strictEqual(state.reads, 2, "an idle wait performs no status request at all");
        assert.deepStrictEqual(signals.deadlines(), [30000]);
        state.up = true;
        signals.signal();
        assert.strictEqual((await done).version, "8.1.0");
        assert.strictEqual(state.reads, 3);
        assert.strictEqual(signals.closed, signals.watchers);
        assert.strictEqual(signals.timers.size, 0);

        const expiring = new FakeDaemonSignals();
        const lateState: RunState = { up: false, reads: 0, counter: new Counter() };
        const late = rejection(run(expiring, lateState));
        await lateState.counter.reached(2);
        expiring.expire();
        const error = await late;
        assert.ok(error.message.startsWith("Refact daemon did not become ready on port 8488"), error.message);
        assert.ok(error.message.includes("daemon boot log line"), "the startup failure carries the daemon log tail");
        assert.strictEqual(lateState.reads, 3, "the deadline performs one final check");
        assert.strictEqual(expiring.closed, expiring.watchers);

        const unwatched = new FakeDaemonSignals();
        const unwatchedState: RunState = { up: false, reads: 0, counter: new Counter() };
        const resolved = run(unwatched, unwatchedState, true);
        await unwatchedState.counter.reached(2);
        unwatchedState.up = true;
        unwatched.expire();
        assert.strictEqual((await resolved).version, "8.1.0", "without a directory watch the deadline check still finds a running daemon");
    } finally {
        fs.rmSync(root, { recursive: true, force: true });
    }
}

async function runDaemonSpawnExitAndNonceTest() {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "refact-daemon-spawn-exit-"));
    try {
        const refactPath = resolveBundledRefactPath(root);
        writeExecutable(refactPath, "");
        const daemonJsonPath = path.join(root, "daemon.json");
        const nonces: string[] = [];
        const attempt = (exit: Promise<{ code: number | null; signal: string | null }>, winnerNonce?: string) => {
            const signals = new FakeDaemonSignals();
            const state = { status: undefined as DaemonStatus | undefined, reads: new Counter(), expectedNonce: undefined as string | undefined };
            const outcome = ensureDaemon(refactPath, {
                pluginVersion: "8.1.0", daemonJsonPath, signals, timeoutMs: 30000,
                readDaemonInfo: async () => { queueMicrotask(() => state.reads.increment()); return state.status; },
                spawnDaemon: (_bin, _options, _port, nonce) => {
                    nonces.push(String(nonce));
                    state.expectedNonce = nonce;
                    return { pid: 123, exit: exit.then(value => {
                        if (winnerNonce) { state.status = { ...daemonStatus("8.1.0"), launchNonce: winnerNonce }; }
                        return value;
                    }) };
                },
            }).then(status => status.version, (error: unknown) => (error as Error).message);
            return { signals, outcome, state };
        };

        const crashed = attempt(Promise.resolve({ code: 3, signal: null }));
        const failure = await crashed.outcome;
        assert.ok(failure.startsWith("Refact daemon process exited with exit code 3 before it became ready"), failure);
        assert.strictEqual(crashed.signals.closed, crashed.signals.watchers, "an early exit ends the wait immediately");
        const killed = await attempt(Promise.resolve({ code: null, signal: "SIGKILL" }), "other-launch").outcome;
        assert.ok(killed.includes("signal SIGKILL"), killed);
        const adopted = await attempt(Promise.resolve({ code: 1, signal: null }), "other-launch").outcome;
        assert.strictEqual(adopted, "8.1.0", "a launcher that lost the lock race still finds the winner's daemon");
        let exitDaemonizing!: (value: { code: number | null; signal: string | null }) => void;
        const daemonizing = attempt(new Promise(resolve => { exitDaemonizing = resolve; }), "other-launch");
        await daemonizing.state.reads.reached(2);
        exitDaemonizing({ code: 0, signal: null });
        for (let turn = 0; turn < 10; turn++) { await flushEvents(); }
        daemonizing.signals.signal();
        await daemonizing.state.reads.reached(3);
        assert.strictEqual(daemonizing.signals.closed, 0, "an unrelated daemon after clean exit does not prove our launch is ready");
        daemonizing.state.status = daemonStatus("8.1.0");
        daemonizing.signals.signal();
        await daemonizing.state.reads.reached(4);
        assert.strictEqual(daemonizing.signals.closed, 0, "a daemon with no nonce does not prove our launch is ready");
        daemonizing.state.status.launchNonce = daemonizing.state.expectedNonce;
        daemonizing.signals.signal();
        assert.strictEqual(await daemonizing.outcome, "8.1.0", "a clean launcher exit is not a failure: the daemon it started is awaited");
        assert.strictEqual(new Set(nonces).size, nonces.length, "every launch has a fresh nonce");
        assert.ok(nonces.every(nonce => /^[0-9a-f]{32}$/.test(nonce)));

        if (process.platform !== "win32") {
            const nonceFile = path.join(root, "nonce.txt");
            writeExecutable(refactPath, `#!/bin/sh\nprintf '%s' "$${DAEMON_LAUNCH_NONCE_ENV}" > "${nonceFile}"\nexit 0\n`);
            const status = await ensureDaemon(refactPath, {
                pluginVersion: "8.1.0", daemonJsonPath, timeoutMs: 20000,
                readDaemonInfo: async () => {
                    if (!fs.existsSync(nonceFile)) { return undefined; }
                    const written = fs.readFileSync(nonceFile, "utf8");
                    if (!written) { return undefined; }
                    const found = daemonStatus("8.1.0");
                    found.launchNonce = written;
                    return found;
                },
            });
            assert.ok(/^[0-9a-f]{32}$/.test(status.launchNonce ?? ""), "the spawned process received REFACT_DAEMON_LAUNCH_NONCE");
        }
    } finally {
        fs.rmSync(root, { recursive: true, force: true });
    }
}

async function runDaemonHandshakeTest() {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "refact-daemon-handshake-"));
    const sockets = new Set<Socket>();
    const requests: Array<{ method: string; url: string; authorization?: string; accept?: string }> = [];
    const bus: FakeDaemonBus = { token: "secret", version: () => "8.1.0", connections: 0 };
    let busStatus = 0;
    const server = http.createServer((request, response) => {
        requests.push({ method: request.method ?? "", url: request.url ?? "", authorization: request.headers.authorization, accept: request.headers.accept });
        if (busStatus && request.url?.startsWith("/daemon/v1/event-bus")) { response.statusCode = busStatus; response.end("{}"); return; }
        if (!handleDaemonBus(request, response, bus)) { response.statusCode = 404; response.end("{}"); }
    });
    server.on("connection", socket => { sockets.add(socket); socket.once("close", () => sockets.delete(socket)); });
    await new Promise<void>(resolve => server.listen(0, "127.0.0.1", resolve));
    try {
        const port = (server.address() as AddressInfo).port;
        const daemonJsonPath = path.join(root, "daemon.json");
        const status = await readDaemonInfo(port, "secret", undefined, { daemonJsonPath });
        assert.deepStrictEqual(requests.map(request => `${request.method} ${request.url}`), ["GET /daemon/v1/event-bus", "POST /daemon/v1/event-bus/control"],
            "a handshake is one stream and one subscription, never a status route");
        assert.ok(requests.every(request => request.authorization === "Bearer secret"));
        assert.strictEqual(requests[0].accept, "text/event-stream");
        assert.strictEqual(status?.version, "8.1.0");
        assert.strictEqual(status?.port, port);
        assert.strictEqual(status?.authToken, "secret");
        assert.strictEqual(status?.pid, 0, "without daemon.json the process id is unknown");

        requests.length = 0;
        assert.strictEqual(await readDaemonInfo(port, "wrong", undefined, { daemonJsonPath }), undefined, "no credentials, no daemon");
        assert.strictEqual(requests.length, 1);

        const disk = { port, pid: 4321, version: "8.1.0", executable_sha256: "abc", started_at_ms: 99, auth_token: "secret" };
        writeDaemonInfo(daemonJsonPath, disk);
        const confirmed = await readDaemonInfo(port, "secret", undefined, { daemonJsonPath });
        assert.deepStrictEqual([confirmed?.pid, confirmed?.executable_sha256, confirmed?.started_at_ms], [4321, "abc", 99]);

        writeDaemonInfo(daemonJsonPath, { ...disk, instance_id: "different-daemon" });
        assert.strictEqual(await readDaemonInfo(port, "secret", undefined, { daemonJsonPath }), undefined, "matching versions do not bind the disk record to this bus instance");
        writeDaemonInfo(daemonJsonPath, { ...disk, instance_id: "daemon-test" });
        assert.strictEqual((await readDaemonInfo(port, "secret", undefined, { daemonJsonPath }))?.pid, 4321);
        writeDaemonInfo(daemonJsonPath, { ...disk, port: port === 1 ? 2 : 1, instance_id: "different-daemon" });
        assert.strictEqual((await readDaemonInfo(port, "secret", undefined, { daemonJsonPath }))?.pid, 0, "another port's record does not disqualify a confirmed bus identity");

        writeDaemonInfo(daemonJsonPath, { ...disk, version: "9.9.9" });
        assert.strictEqual(await readDaemonInfo(port, "secret", undefined, { daemonJsonPath }), undefined, "daemon.json and the bus must describe the same daemon");

        writeDaemonInfo(daemonJsonPath, { ...disk, launch_nonce: "file-nonce" });
        bus.nonce = () => "other-nonce";
        assert.strictEqual(await readDaemonInfo(port, "secret", undefined, { daemonJsonPath }), undefined, "a launch nonce mismatch is not the same process");
        bus.nonce = () => "file-nonce";
        assert.strictEqual((await readDaemonInfo(port, "secret", undefined, { daemonJsonPath }))?.launchNonce, "file-nonce");
        bus.snapshotNonce = () => undefined;
        assert.strictEqual(await readDaemonInfo(port, "secret", undefined, { daemonJsonPath }), undefined, "the snapshot must echo the hello nonce");
        bus.snapshotNonce = () => "different-from-hello";
        assert.strictEqual(await readDaemonInfo(port, "secret", undefined, { daemonJsonPath }), undefined, "a different snapshot nonce does not prove identity");
        bus.snapshotNonce = undefined;
        bus.snapshotInstance = "other-daemon";
        assert.strictEqual(await readDaemonInfo(port, "secret", undefined, { daemonJsonPath }), undefined, "hello and snapshot must describe the same daemon instance");
        bus.snapshotInstance = undefined;
        bus.nonce = undefined;
        assert.strictEqual(await readDaemonInfo(port, "secret", undefined, { daemonJsonPath }), undefined, "a disk nonce is never substituted for a missing bus nonce");

        bus.kind = "worker";
        assert.strictEqual(await readDaemonInfo(port, "secret", undefined, { daemonJsonPath }), undefined, "only a daemon identity answers a daemon handshake");
        bus.kind = undefined;

        busStatus = 404;
        assert.strictEqual(await readDaemonInfo(port, "secret", undefined, { daemonJsonPath }), undefined, "an unsupported bus cannot authenticate a claimed nonce");
        writeDaemonInfo(daemonJsonPath, disk);
        assert.strictEqual(await readDaemonInfo(port, "secret", undefined, { daemonJsonPath }), undefined, "without a supported bus, daemon.json cannot establish liveness or identity");
        assert.strictEqual(await findExistingDaemon({ port, pluginVersion: disk.version, daemonJsonPath }), undefined, "discovery never reuses disk metadata alone");
        fs.rmSync(daemonJsonPath);
        assert.strictEqual(await readDaemonInfo(port, "secret", undefined, { daemonJsonPath }), undefined);
        busStatus = 401;
        writeDaemonInfo(daemonJsonPath, disk);
        assert.strictEqual(await readDaemonInfo(port, "secret", undefined, { daemonJsonPath }), undefined, "an authorization failure is never replaced by daemon.json");
        busStatus = 0;
    } finally {
        for (const socket of sockets) { socket.destroy(); }
        await new Promise<void>(resolve => server.close(() => resolve()));
        fs.rmSync(root, { recursive: true, force: true });
    }

    const unreachable = await readDaemonInfo(1, "t", undefined, { daemonJsonPath: path.join(root, "none.json") });
    assert.strictEqual(unreachable, undefined, "a closed port is not a daemon");

    const clock = new FakeClock();
    const transport = new FakeBusTransport();
    transport.ackMode = "off";
    const pending = daemonHandshake({ port: 8488, authToken: "t" }, DAEMON_HANDSHAKE_TIMEOUT_MS, { busTransport: transport, busClock: clock });
    await flushEvents();
    assert.strictEqual(transport.streams.length, 1);
    await clock.advance(DAEMON_HANDSHAKE_TIMEOUT_MS);
    assert.deepStrictEqual(await pending, { kind: "unreachable" });
    assert.ok(transport.streams[0].closed, "an unanswered handshake closes its stream at its single deadline");
    assert.strictEqual(clock.pending(), 0);
}

async function runCompatibleDaemonSkipsMissingBinaryTest() {
    const missingPath = path.join(os.tmpdir(), `missing-refact-${Date.now()}`);
    let reads = 0;
    let spawned = false;
    const status = await ensureDaemon(missingPath, {
        pluginVersion: "8.1.0",
        spawnDaemon: () => {
            spawned = true;
        },
        readDaemonInfo: async (port, authToken) => {
            reads++;
            assert.strictEqual(port, 8488);
            assert.strictEqual(authToken, undefined);
            return daemonStatus("8.1.0");
        },
    });

    assert.strictEqual(status.version, "8.1.0");
    assert.strictEqual(reads, 1);
    assert.strictEqual(spawned, false);
}

async function runPrereleaseRuntimeDaemonRequirementTest() {
    const runtimeVersion = "8.7.0-main-4053-d8e6abb9";
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "refact-runtime-daemon-"));
    try {
        const options = {
            daemonJsonPath: path.join(root, "missing-daemon.json"),
            readDaemonInfo: async () => daemonStatus(runtimeVersion),
        };
        assert.strictEqual(await findExistingDaemon({ ...options, pluginVersion: "8.7.0" }), undefined,
            "numeric IDE version must continue to reject an older prerelease");
        const found = await findExistingDaemon({ ...options, pluginVersion: runtimeVersion });
        assert.strictEqual(found?.version, runtimeVersion);
        const reused = await ensureDaemon(path.join(root, "missing-refact"), {
            ...options,
            pluginVersion: runtimeVersion,
            spawnDaemon: () => { throw new Error("matching runtime daemon must not spawn"); },
            shutdownDaemon: async () => { throw new Error("matching runtime daemon must not shut down"); },
        });
        assert.strictEqual(reused.version, runtimeVersion);
    } finally {
        fs.rmSync(root, { recursive: true, force: true });
    }
}

async function runSha256OfFileCacheTest() {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "refact-sha256-cache-"));
    try {
        const filePath = path.join(root, "refact");
        fs.writeFileSync(filePath, "first");
        const first = await sha256OfFile(filePath);
        const second = await sha256OfFile(filePath);
        assert.strictEqual(first, second);
        assert.strictEqual(first, sha256FileSync(filePath));

        fs.writeFileSync(filePath, "second content");
        const changedTime = new Date(Date.now() + 1000);
        fs.utimesSync(filePath, changedTime, changedTime);
        const third = await sha256OfFile(filePath);
        assert.strictEqual(third, sha256FileSync(filePath));
        assert.notStrictEqual(third, first);

        assert.strictEqual(await sha256OfFile(path.join(root, "missing")), undefined);
    } finally {
        fs.rmSync(root, { recursive: true, force: true });
    }
}

async function runDaemonJsonDiscoveryTest() {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "refact-daemon-json-"));
    try {
        const daemonJsonPath = path.join(root, "daemon.json");
        fs.writeFileSync(daemonJsonPath, daemonJson(9234, "disk-token"));

        assert.deepStrictEqual(daemonEndpoints({ port: 8488, daemonJsonPath }), [
            { port: 8488 },
            { port: 9234, authToken: "disk-token" },
        ]);

        const probes: Array<[number, string | undefined]> = [];
        const status = await findExistingDaemon({
            port: 8488,
            pluginVersion: "8.1.0",
            daemonJsonPath,
            readDaemonInfo: async (port, authToken) => {
                probes.push([port, authToken]);
                return port === 9234 ? daemonStatus("8.1.0", port) : undefined;
            },
        });

        assert.strictEqual(status?.port, 9234);
        assert.strictEqual(status?.authToken, "disk-token");
        assert.deepStrictEqual(probes, [[8488, undefined], [9234, "disk-token"]]);
    } finally {
        fs.rmSync(root, { recursive: true, force: true });
    }
}

async function runDaemonLifecycleOverHttpTest() {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "refact-daemon-lifecycle-http-"));
    const sockets = new Set<Socket>();
    const requests: Array<{ method: string; url: string; authorization?: string }> = [];
    const authToken = "lifecycle-token";
    let spawned = false;
    const bus: FakeDaemonBus = { token: authToken, version: () => (spawned ? "8.2.0" : "8.1.0"), connections: 0 };
    const server = http.createServer((request, response) => {
        requests.push({ method: request.method ?? "", url: request.url ?? "", authorization: request.headers.authorization });
        if (handleDaemonBus(request, response, bus)) { return; }
        response.setHeader("Connection", "close");
        response.setHeader("Content-Type", "application/json");
        if (request.headers.authorization !== `Bearer ${authToken}`) {
            response.statusCode = 401;
            response.end(JSON.stringify({ error: "missing auth" }));
            return;
        }
        if (request.url === "/daemon/v1/projects/open") {
            response.end(openProjectResponse("project-lifecycle", root));
            return;
        }
        if (request.url === "/daemon/v1/shutdown") {
            response.end(JSON.stringify({ ok: true }));
            return;
        }
        response.statusCode = 404;
        response.end(JSON.stringify({ error: "not found" }));
    });
    server.on("connection", socket => {
        sockets.add(socket);
        socket.once("close", () => sockets.delete(socket));
    });
    server.keepAliveTimeout = 1;
    server.headersTimeout = 1000;
    await new Promise<void>(resolve => server.listen(0, "127.0.0.1", resolve));
    try {
        const port = (server.address() as AddressInfo).port;
        const daemonJsonPath = path.join(root, "daemon.json");
        fs.writeFileSync(daemonJsonPath, daemonJson(port, authToken));

        const status = await findExistingDaemon({ port, pluginVersion: "8.1.0", daemonJsonPath });
        assert.strictEqual(status?.port, port);
        assert.strictEqual(status?.authToken, authToken);

        const opened = await openProject(root, { port: status?.port, authToken: status?.authToken, daemonJsonPath });
        assert.strictEqual(opened["project_id"], "project-lifecycle");
        const refactPath = path.join(root, "refact");
        writeExecutable(refactPath, "");
        const ensured = await ensureDaemon(refactPath, {
            port,
            pluginVersion: "8.1.0",
            daemonJsonPath,
            spawnDaemon: () => { spawned = true; },
        });
        assert.strictEqual(ensured.port, port);
        assert.strictEqual(spawned, false);

        const upgraded = await ensureDaemon(refactPath, {
            port,
            pluginVersion: "8.2.0",
            daemonJsonPath,
            timeoutMs: 1000,
            shutdownTimeoutMs: 1000,
            spawnDaemon: () => { spawned = true; },
            isProcessRunning: () => false,
        });
        assert.strictEqual(upgraded.port, port);
        assert.strictEqual(upgraded.version, "8.2.0");
        assert.ok(requests.every(request => request.authorization === `Bearer ${authToken}`));
        assert.deepStrictEqual(requests.map(request => `${request.method} ${request.url}`), [
            "GET /daemon/v1/event-bus", "POST /daemon/v1/event-bus/control",
            "POST /daemon/v1/projects/open",
            "GET /daemon/v1/event-bus", "POST /daemon/v1/event-bus/control",
            "GET /daemon/v1/event-bus", "POST /daemon/v1/event-bus/control",
            "POST /daemon/v1/shutdown",
            "GET /daemon/v1/event-bus", "POST /daemon/v1/event-bus/control",
        ], "discovery and upgrade use only bus handshakes plus the open and shutdown commands; the old daemon exit and the new daemon readiness need no request");
    } finally {
        for (const socket of sockets) {
            socket.destroy();
        }
        await new Promise<void>(resolve => server.close(() => resolve()));
        fs.rmSync(root, { recursive: true, force: true });
    }
}

async function runDaemonAuthHeaderTest() {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "refact-daemon-auth-"));
    const sockets = new Set<Socket>();
    const requests: Array<{ method: string; url: string; authorization?: string }> = [];
    let spawned = false;
    const bus: FakeDaemonBus = { token: "secret-token", version: () => (spawned ? "8.1.0" : "8.0.0"), connections: 0 };
    const server = http.createServer((request, response) => {
        requests.push({
            method: request.method ?? "",
            url: request.url ?? "",
            authorization: request.headers.authorization,
        });
        if (handleDaemonBus(request, response, bus)) { return; }
        response.setHeader("Connection", "close");
        response.setHeader("Content-Type", "application/json");
        if (request.headers.authorization !== "Bearer secret-token") {
            response.statusCode = 401;
            response.end(JSON.stringify({ error: "missing auth" }));
            return;
        }
        if (request.url === "/daemon/v1/projects/open") {
            response.end(openProjectResponse("project-auth", root));
            return;
        }
        if (request.url === "/daemon/v1/shutdown") {
            response.end(JSON.stringify({ ok: true }));
            return;
        }
        response.statusCode = 404;
        response.end(JSON.stringify({ error: "not found" }));
    });
    server.on("connection", socket => {
        sockets.add(socket);
        socket.once("close", () => sockets.delete(socket));
    });
    server.keepAliveTimeout = 1;
    server.headersTimeout = 1000;
    await new Promise<void>(resolve => server.listen(0, "127.0.0.1", resolve));
    try {
        const port = (server.address() as AddressInfo).port;
        const daemonJsonPath = path.join(root, "daemon.json");
        fs.writeFileSync(daemonJsonPath, daemonJson(port, "secret-token"));
        const refactPath = path.join(root, "refact");
        writeExecutable(refactPath, "");

        const status = await findExistingDaemon({ port, pluginVersion: "8.1.0", daemonJsonPath });
        assert.strictEqual(status, undefined);
        await openProject(root, { port, daemonJsonPath });
        const upgraded = await ensureDaemon(refactPath, {
            port,
            pluginVersion: "8.1.0",
            daemonJsonPath,
            timeoutMs: 1000,
            shutdownTimeoutMs: 1000,
            spawnDaemon: () => { spawned = true; },
            isProcessRunning: () => false,
        });

        assert.strictEqual(upgraded.version, "8.1.0");
        assert.strictEqual(spawned, true);
        assert.deepStrictEqual(requests.slice(0, 6).map(request => request.authorization), Array(6).fill("Bearer secret-token"));
        assert.deepStrictEqual(requests.slice(0, 6).map(request => [request.method, request.url]), [
            ["GET", "/daemon/v1/event-bus"],
            ["POST", "/daemon/v1/event-bus/control"],
            ["POST", "/daemon/v1/projects/open"],
            ["GET", "/daemon/v1/event-bus"],
            ["POST", "/daemon/v1/event-bus/control"],
            ["POST", "/daemon/v1/shutdown"],
        ]);
    } finally {
        for (const socket of sockets) {
            socket.destroy();
        }
        await new Promise<void>(resolve => server.close(() => resolve()));
        fs.rmSync(root, { recursive: true, force: true });
    }
}

async function runOpenProjectStaleTokenRetryTest() {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "refact-open-stale-token-"));
    const daemonJsonPath = path.join(root, "daemon.json");
    const sockets = new Set<Socket>();
    const requests: Array<{ method: string; url: string; authorization?: string }> = [];
    let openAttempts = 0;
    fs.writeFileSync(daemonJsonPath, daemonJson(1, "stale-token"));
    const bus: FakeDaemonBus = { version: () => "8.1.0", connections: 0 };
    const server = http.createServer((request, response) => {
        requests.push({
            method: request.method ?? "",
            url: request.url ?? "",
            authorization: request.headers.authorization,
        });
        if (handleDaemonBus(request, response, bus)) { return; }
        response.setHeader("Connection", "close");
        response.setHeader("Content-Type", "application/json");
        if (request.url === "/daemon/v1/projects/open") {
            openAttempts++;
            if (request.headers.authorization === "Bearer stale-token") {
                fs.writeFileSync(daemonJsonPath, daemonJson((server.address() as AddressInfo).port, "fresh-token"));
                response.statusCode = 401;
                response.end(JSON.stringify({ error: "stale token" }));
                return;
            }
            if (request.headers.authorization === "Bearer fresh-token") {
                response.end(openProjectResponse("project-fresh", root));
                return;
            }
        }
        response.statusCode = 401;
        response.end(JSON.stringify({ error: "missing auth" }));
    });
    server.on("connection", socket => {
        sockets.add(socket);
        socket.once("close", () => sockets.delete(socket));
    });
    await new Promise<void>(resolve => server.listen(0, "127.0.0.1", resolve));
    try {
        const port = (server.address() as AddressInfo).port;
        fs.writeFileSync(daemonJsonPath, daemonJson(port, "stale-token"));
        const status = await findExistingDaemon({ port, daemonJsonPath, pluginVersion: "8.1.0" });
        assert.strictEqual(status?.authToken, "stale-token");

        const opened = await openProject(root, { port, authToken: status?.authToken, daemonJsonPath, timeoutMs: 1000 });

        assert.strictEqual(opened["project_id"], "project-fresh");
        assert.strictEqual(openAttempts, 2);
        assert.deepStrictEqual(requests.map(request => [request.method, request.url, request.authorization]), [
            ["GET", "/daemon/v1/event-bus", "Bearer stale-token"],
            ["POST", "/daemon/v1/event-bus/control", "Bearer stale-token"],
            ["POST", "/daemon/v1/projects/open", "Bearer stale-token"],
            ["POST", "/daemon/v1/projects/open", "Bearer fresh-token"],
        ]);
    } finally {
        for (const socket of sockets) {
            socket.destroy();
        }
        await new Promise<void>(resolve => server.close(() => resolve()));
        fs.rmSync(root, { recursive: true, force: true });
    }
}

async function runShutdownTokenRotationTest() {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "refact-shutdown-token-"));
    const daemonJsonPath = path.join(root, "daemon.json");
    const refactPath = path.join(root, "refact");
    const sockets = new Set<Socket>();
    const requests: Array<{ method: string; url: string; authorization?: string }> = [];
    let spawned = false;
    fs.writeFileSync(daemonJsonPath, daemonJson(1, "stale-token"));
    writeExecutable(refactPath, "");
    const bus: FakeDaemonBus = { version: () => (spawned ? "8.1.0" : "8.0.0"), connections: 0 };
    const server = http.createServer((request, response) => {
        requests.push({
            method: request.method ?? "",
            url: request.url ?? "",
            authorization: request.headers.authorization,
        });
        if (handleDaemonBus(request, response, bus)) { return; }
        response.setHeader("Connection", "close");
        response.setHeader("Content-Type", "application/json");
        if (request.url === "/daemon/v1/shutdown") {
            if (request.headers.authorization === "Bearer stale-token") {
                fs.writeFileSync(daemonJsonPath, daemonJson((server.address() as AddressInfo).port, "fresh-token"));
                response.statusCode = 401;
                response.end(JSON.stringify({ error: "stale token" }));
                return;
            }
            if (request.headers.authorization === "Bearer fresh-token") {
                response.end(JSON.stringify({ ok: true }));
                return;
            }
        }
        response.statusCode = 401;
        response.end(JSON.stringify({ error: "missing auth" }));
    });
    server.on("connection", socket => {
        sockets.add(socket);
        socket.once("close", () => sockets.delete(socket));
    });
    await new Promise<void>(resolve => server.listen(0, "127.0.0.1", resolve));
    try {
        const port = (server.address() as AddressInfo).port;
        fs.writeFileSync(daemonJsonPath, daemonJson(port, "stale-token"));
        const upgraded = await ensureDaemon(refactPath, {
            port,
            daemonJsonPath,
            pluginVersion: "8.1.0",
            timeoutMs: 1000,
            shutdownTimeoutMs: 1000,
            spawnDaemon: () => { spawned = true; },
            isProcessRunning: () => false,
        });

        assert.strictEqual(upgraded.version, "8.1.0");
        assert.deepStrictEqual(
            requests
                .filter(request => request.url === "/daemon/v1/shutdown")
                .map(request => request.authorization),
            ["Bearer stale-token", "Bearer fresh-token"],
        );
    } finally {
        for (const socket of sockets) {
            socket.destroy();
        }
        await new Promise<void>(resolve => server.close(() => resolve()));
        fs.rmSync(root, { recursive: true, force: true });
    }
}

async function runDiskPortTokenMismatchRecoveryTest() {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "refact-port-token-mismatch-"));
    const daemonJsonPath = path.join(root, "daemon.json");
    const sockets = new Set<Socket>();
    const requests: Array<{ method: string; url: string; authorization?: string }> = [];
    const bus: FakeDaemonBus = { token: "daemon-credential", version: () => "8.1.0", connections: 0 };
    const server = http.createServer((request, response) => {
        requests.push({
            method: request.method ?? "",
            url: request.url ?? "",
            authorization: request.headers.authorization,
        });
        if (handleDaemonBus(request, response, bus)) { return; }
        response.setHeader("Connection", "close");
        response.setHeader("Content-Type", "application/json");
        if (request.url === "/daemon/v1/projects/open") {
            if (request.headers.authorization === undefined) {
                fs.writeFileSync(daemonJsonPath, daemonJson((server.address() as AddressInfo).port, "active-token"));
                response.statusCode = 401;
                response.end(JSON.stringify({ error: "missing auth" }));
                return;
            }
            if (request.headers.authorization === "Bearer active-token") {
                response.end(openProjectResponse("project-active", root));
                return;
            }
        }
        response.statusCode = 401;
        response.end(JSON.stringify({ error: "wrong token" }));
    });
    server.on("connection", socket => {
        sockets.add(socket);
        socket.once("close", () => sockets.delete(socket));
    });
    await new Promise<void>(resolve => server.listen(0, "127.0.0.1", resolve));
    try {
        const port = (server.address() as AddressInfo).port;
        fs.writeFileSync(daemonJsonPath, daemonJson(port + 1, "wrong-port-token"));
        const status = await findExistingDaemon({ port, daemonJsonPath, pluginVersion: "8.1.0" });
        assert.strictEqual(status, undefined, "the preferred port has no credentials of its own and the disk port has no daemon");

        const opened = await openProject(root, { port, authToken: undefined, daemonJsonPath, timeoutMs: 1000 });

        assert.strictEqual(opened["project_id"], "project-active");
        assert.deepStrictEqual(requests.map(request => [request.method, request.url, request.authorization]), [
            ["GET", "/daemon/v1/event-bus", undefined],
            ["POST", "/daemon/v1/projects/open", undefined],
            ["POST", "/daemon/v1/projects/open", "Bearer active-token"],
        ], "a credential-less probe is refused; the stale disk token is never sent to the wrong port");
    } finally {
        for (const socket of sockets) {
            socket.destroy();
        }
        await new Promise<void>(resolve => server.close(() => resolve()));
        fs.rmSync(root, { recursive: true, force: true });
    }
}

async function runProjectProxyRetryTest() {
    const statuses = [503, 200];
    let reopenCount = 0;
    const result = await projectProxyFetchWithRetry(
        async () => ({ status: statuses.shift() ?? 200 }),
        async () => { reopenCount++; },
        response => response.status,
    );

    assert.strictEqual(result.status, 200);
    assert.strictEqual(reopenCount, 1);

    const noRetryResult = await projectProxyFetchWithRetry(
        async () => ({ status: 500 }),
        async () => { reopenCount++; },
        response => response.status,
    );

    assert.strictEqual(noRetryResult.status, 500);
    assert.strictEqual(reopenCount, 1);
}

async function runSpawnFailureSurfacesLogTest() {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "refact-spawn-error-"));
    try {
        const daemonJsonPath = path.join(root, "daemon.json");
        const refactPath = path.join(root, "refact");
        writeExecutable(refactPath, "#!/definitely/missing/refact-interpreter\n");
        const logPath = path.join(root, "logs", "daemon.log");
        fs.mkdirSync(path.dirname(logPath), { recursive: true });
        fs.writeFileSync(logPath, "startup explosion from daemon.log\n");
        let ensureError: Error | undefined;

        try {
            await ensureDaemon(refactPath, {
                daemonJsonPath,
                timeoutMs: 1000,
                readDaemonInfo: async () => undefined,
            });
        } catch (error) {
            ensureError = error instanceof Error ? error : new Error(String(error));
        }

        assert.strictEqual(ensureError instanceof Error, true);
        assert.strictEqual(ensureError?.message.includes("Failed to start Refact daemon"), true);
        assert.strictEqual(ensureError?.message.includes(refactPath), true);
        assert.strictEqual(ensureError?.message.includes(logPath), true);
        assert.strictEqual(ensureError?.message.includes("startup explosion from daemon.log"), true);
    } finally {
        fs.rmSync(root, { recursive: true, force: true });
    }
}

function runSharedRefactPathMatchingTests() {
    // POSIX: case-sensitive matching of the canonical shared path.
    const posixHome = "/home/tester";
    const posixShared = sharedRefactBinaryPath(posixHome, "linux");
    assert.strictEqual(isSharedRefactBinaryPath(posixShared, posixHome, "linux"), true);
    assert.strictEqual(isSharedRefactBinaryPath(`${posixShared} `, posixHome, "linux"), true);
    assert.strictEqual(isSharedRefactBinaryPath(posixShared.toUpperCase(), posixHome, "linux"), false);
    assert.strictEqual(isSharedRefactBinaryPath("/usr/local/bin/refact", posixHome, "linux"), false);
    assert.strictEqual(isSharedRefactBinaryPath(undefined, posixHome, "linux"), false);
    assert.strictEqual(isSharedRefactBinaryPath("", posixHome, "linux"), false);
    assert.strictEqual(sharedRefactBinaryDir(posixHome), path.resolve("/home/tester/.refact/bin"));

    // Windows: case-insensitive matching of the canonical shared path.
    const winHome = "C:\\Users\\Tester";
    const winShared = sharedRefactBinaryPath(winHome, "win32");
    assert.strictEqual(isSharedRefactBinaryPath(winShared, winHome, "win32"), true);
    assert.strictEqual(isSharedRefactBinaryPath(winShared.toLowerCase(), winHome, "win32"), true);
    assert.strictEqual(isSharedRefactBinaryPath(winShared.toUpperCase(), winHome, "win32"), true);
    assert.strictEqual(isSharedRefactBinaryPath("C:\\other\\refact.exe", winHome, "win32"), false);
}

function runRefactPathRegistrationPolicyTests() {
    // Profile selection follows the Codex-style layout.
    assert.deepStrictEqual(
        chooseUnixProfile("/home/t", "darwin", "/bin/zsh", {}),
        { file: path.join("/home/t", ".zprofile"), family: "zsh" },
    );
    assert.deepStrictEqual(
        chooseUnixProfile("/home/t", "darwin", "/bin/bash", {}),
        { file: path.join("/home/t", ".bash_profile"), family: "bash" },
    );
    assert.deepStrictEqual(
        chooseUnixProfile("/home/t", "linux", "/usr/bin/zsh", {}),
        { file: path.join("/home/t", ".zshrc"), family: "zsh" },
    );
    assert.deepStrictEqual(
        chooseUnixProfile("/home/t", "linux", "/bin/bash", {}),
        { file: path.join("/home/t", ".bashrc"), family: "bash" },
    );
    assert.deepStrictEqual(
        chooseUnixProfile("/home/t", "linux", "/usr/bin/fish", {}),
        { file: path.join("/home/t", ".config", "fish", "config.fish"), family: "fish" },
    );
    assert.deepStrictEqual(
        chooseUnixProfile("/home/t", "linux", "/usr/bin/fish", Object.fromEntries([["XDG_CONFIG_HOME", "/cfg"]])),
        { file: path.join("/cfg", "fish", "config.fish"), family: "fish" },
    );
    assert.deepStrictEqual(
        chooseUnixProfile("/home/t", "linux", "/bin/dash", {}),
        { file: path.join("/home/t", ".profile"), family: "sh" },
    );

    // Windows PowerShell script is idempotent and case-insensitive by design.
    const script = windowsPathUpdateScript();
    assert.strictEqual(script.includes("-ieq"), true);
    assert.strictEqual(script.includes("SetEnvironmentVariable('Path'"), true);
    assert.strictEqual(script.includes("'User'"), true);
    assert.strictEqual(script.includes("[Console]::In.ReadToEnd()"), true);
    assert.strictEqual(script.includes("FromBase64String"), true);
    assert.strictEqual(script.includes("C:\\Users"), false);
}

async function runRefactPathUnixBlockTests() {
    const dir = "/home/tester/.refact/bin";
    const block = refactPathBlock(dir, "bash");
    assert.strictEqual(block.startsWith(REFACT_PATH_MARKER_BEGIN), true);
    assert.strictEqual(block.trimEnd().endsWith(REFACT_PATH_MARKER_END), true);
    assert.strictEqual(block.includes('export PATH="$HOME/.refact/bin:$PATH"'), true);

    // Add into empty content.
    const added = upsertRefactPathBlock(undefined, dir, "bash");
    assert.strictEqual(added.outcome, "added");
    assert.strictEqual(added.content?.includes(block), true);

    // Add into existing content without markers preserves prior content.
    const withExisting = upsertRefactPathBlock("# existing profile\n", dir, "bash");
    assert.strictEqual(withExisting.outcome, "added");
    assert.strictEqual(withExisting.content?.startsWith("# existing profile\n"), true);
    assert.strictEqual(withExisting.content?.includes(block), true);

    // Idempotent no-op when the block is already current.
    const current = added.content ?? "";
    const unchanged = upsertRefactPathBlock(current, dir, "bash");
    assert.strictEqual(unchanged.outcome, "unchanged");
    assert.strictEqual(unchanged.content, undefined);

    // Update replaces a stale owned body while keeping surrounding content.
    const stale = `header\n${REFACT_PATH_MARKER_BEGIN}\nexport PATH="/old/path:$PATH"\n${REFACT_PATH_MARKER_END}\nfooter\n`;
    const updated = upsertRefactPathBlock(stale, dir, "bash");
    assert.strictEqual(updated.outcome, "updated");
    assert.strictEqual(updated.content?.startsWith("header\n"), true);
    assert.strictEqual(updated.content?.trimEnd().endsWith("footer"), true);
    assert.strictEqual(updated.content?.includes('export PATH="$HOME/.refact/bin:$PATH"'), true);
    assert.strictEqual(updated.content?.includes("/old/path"), false);
    // Only one owned block should remain after update.
    assert.strictEqual((updated.content?.match(new RegExp(escapeRegExp(REFACT_PATH_MARKER_BEGIN), "g")) ?? []).length, 1);

    // Malformed markers -> warning, no mutation.
    const malformed = upsertRefactPathBlock(`${REFACT_PATH_MARKER_BEGIN}\nbody\n`, dir, "bash");
    assert.strictEqual(malformed.outcome, "warning");
    assert.strictEqual(malformed.content, undefined);
    const doubled = upsertRefactPathBlock(
        `${REFACT_PATH_MARKER_BEGIN}\na\n${REFACT_PATH_MARKER_END}\n${REFACT_PATH_MARKER_BEGIN}\nb\n${REFACT_PATH_MARKER_END}\n`,
        dir,
        "bash",
    );
    assert.strictEqual(doubled.outcome, "warning");

    // registerSharedRefactPath integration through injected seams (Unix).
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "refact-path-reg-"));
    try {
        const home = path.join(root, "home");
        const files = new Map<string, string>();
        const options = {
            homeDir: home,
            platform: "linux",
            shell: "/bin/bash",
            env: {},
            mkdir: () => undefined,
            readFile: (p: string) => files.get(p),
            writeFile: (p: string, c: string) => { files.set(p, c); },
        };
        const first = await registerSharedRefactPath(options);
        assert.strictEqual(first.outcome, "added");
        assert.strictEqual(first.file, path.join(home, ".bashrc"));
        const second = await registerSharedRefactPath(options);
        assert.strictEqual(second.outcome, "unchanged");

        // Malformed existing profile yields a non-throwing warning.
        files.set(path.join(home, ".bashrc"), `${REFACT_PATH_MARKER_BEGIN}\nonly begin\n`);
        const malformedResult = await registerSharedRefactPath(options);
        assert.strictEqual(malformedResult.outcome, "warning");

        // I/O failure surfaces as a warning rather than throwing.
        const ioResult = await registerSharedRefactPath({
            ...options,
            readFile: () => undefined,
            writeFile: () => { throw new Error("disk full"); },
        });
        assert.strictEqual(ioResult.outcome, "warning");
        assert.strictEqual(ioResult.message?.includes("disk full"), true);

        // Windows path uses the injected PowerShell runner and never throws.
        const winAdded = await registerSharedRefactPath({
            homeDir: "C:\\Users\\Tester",
            platform: "win32",
            runWindowsPathUpdate: async () => ({ outcome: "added" as const }),
        });
        assert.strictEqual(winAdded.outcome, "added");
        assert.strictEqual(classifyWindowsPathUpdateOutput("UNCHANGED").outcome, "unchanged");
        assert.strictEqual(classifyWindowsPathUpdateOutput("ADDED").outcome, "added");
        const winFailure = await registerSharedRefactPath({
            homeDir: "C:\\Users\\Tester",
            platform: "win32",
            runWindowsPathUpdate: async () => { throw new Error("powershell missing"); },
        });
        assert.strictEqual(winFailure.outcome, "warning");
        assert.strictEqual(winFailure.message?.includes("powershell missing"), true);
    } finally {
        fs.rmSync(root, { recursive: true, force: true });
    }
}

function escapeRegExp(value: string): string {
    return value.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

function writeExecutable(filePath: string, contents: string): void {
    fs.writeFileSync(filePath, contents, { mode: 0o755 });
    if (process.platform !== "win32") {
        fs.chmodSync(filePath, 0o755);
    }
}

function daemonJson(port: number, authToken: string): string {
    return JSON.stringify({ port, ["auth_token"]: authToken });
}

class Counter {
    count = 0;
    private readonly waiters: Array<{ target: number; resolve: () => void }> = [];

    increment(): void {
        this.count++;
        for (const waiter of [...this.waiters]) {
            if (this.count >= waiter.target) {
                waiter.resolve();
                this.waiters.splice(this.waiters.indexOf(waiter), 1);
            }
        }
    }
    reached(target: number): Promise<void> {
        return this.count >= target ? Promise.resolve() : new Promise<void>(resolve => { this.waiters.push({ target, resolve }); });
    }
}

async function rejection(promise: Promise<unknown>): Promise<Error> {
    try {
        await promise;
    } catch (error) {
        return error as Error;
    }
    throw new Error("expected the operation to fail");
}

function writeDaemonInfo(file: string, info: Record<string, unknown>): void {
    fs.writeFileSync(file, JSON.stringify(info));
}

class FakeDaemonSignals implements DaemonSignals {
    watchers = 0;
    closed = 0;
    readonly dirs: string[] = [];
    readonly timers = new Map<number, { callback: () => void; delayMs: number }>();
    private readonly listeners = new Set<() => void>();
    private nextId = 1;

    watch(dir: string, onSignal: () => void): { close(): void } {
        this.watchers++;
        this.dirs.push(dir);
        this.listeners.add(onSignal);
        return { close: () => { this.closed++; this.listeners.delete(onSignal); } };
    }
    setTimeout(callback: () => void, delayMs: number): unknown {
        const id = this.nextId++;
        this.timers.set(id, { callback, delayMs });
        return id;
    }
    clearTimeout(handle: unknown): void { this.timers.delete(handle as number); }
    signal(): void { for (const listener of [...this.listeners]) { listener(); } }
    deadlines(): number[] { return [...this.timers.values()].map(timer => timer.delayMs); }
    expire(): void {
        const first = [...this.timers.entries()][0];
        assert.ok(first, "a deadline is armed");
        this.timers.delete(first[0]);
        first[1].callback();
    }
}

type FakeDaemonBus = {
    token?: string;
    version: () => string;
    nonce?: () => string | undefined;
    snapshotNonce?: () => string | undefined;
    snapshotInstance?: string;
    kind?: "daemon" | "worker";
    connections: number;
    stream?: http.ServerResponse;
};

const sseLine = (record: unknown): string => `data: ${JSON.stringify(record)}\n\n`;

/** The daemon-wide bus as the engine serves it: hello, then the daemon.identity snapshot after the subscription. */
function handleDaemonBus(request: http.IncomingMessage, response: http.ServerResponse, bus: FakeDaemonBus): boolean {
    const refused = () => bus.token !== undefined && request.headers.authorization !== `Bearer ${bus.token}`;
    if (request.method === "GET" && request.url === "/daemon/v1/event-bus") {
        if (refused()) { response.statusCode = 401; response.end("{}"); return true; }
        bus.connections++;
        response.writeHead(200, { "content-type": "text/event-stream" });
        const identity: Record<string, unknown> = { kind: bus.kind ?? "daemon", instance_id: "daemon-test" };
        if (bus.kind === "worker") { identity.project_id = "p"; }
        else if (bus.nonce) { identity.launch_nonce = bus.nonce(); }
        response.write(sseLine({
            v: 1, topic: "_bus", type: "hello",
            payload: { connection_id: `daemon-bus-${bus.connections}`, identity, heartbeat_interval_ms: 15000, heartbeat_deadline_ms: 45000 },
        }));
        bus.stream = response;
        return true;
    }
    if (request.method === "POST" && request.url === "/daemon/v1/event-bus/control") {
        if (refused()) { response.statusCode = 401; response.end("{}"); return true; }
        let body = "";
        request.on("data", chunk => { body += String(chunk); });
        request.on("end", () => {
            const ack = { request_id: (JSON.parse(body) as { request_id: number }).request_id, subscription_revision: 1 };
            const payload: Record<string, unknown> = { kind: "daemon", instance_id: bus.snapshotInstance ?? "daemon-test", version: bus.version() };
            const nonce = (bus.snapshotNonce ?? bus.nonce)?.();
            if (nonce) { payload.launch_nonce = nonce; }
            bus.stream?.write(sseLine({ v: 1, topic: "_bus", type: "subscription_ack", payload: ack }));
            bus.stream?.write(sseLine({
                v: 1, topic: "daemon.identity", scope: { kind: "daemon" }, epoch: "a", seq: "0", subscription_revision: 1, type: "snapshot", payload,
            }));
            response.setHeader("content-type", "application/json");
            response.end(JSON.stringify(ack));
        });
        return true;
    }
    return false;
}

function openProjectResponse(projectId: string, root: string): string {
    return JSON.stringify({ ["project_id"]: projectId, slug: projectId, root, pinned: false });
}

function daemonStatus(version = "8.1.0", port = 8488, authToken?: string, executableSha256?: string, pid = 1): DaemonStatus {
    const status = {} as DaemonStatus;
    status.pid = pid;
    status.version = version;
    status.executable_sha256 = executableSha256;
    status.port = port;
    status.started_at_ms = 0;
    status.authToken = authToken;
    return status;
}

runRefactDaemonTests().catch(error => {
    console.error(error);
    process.exitCode = 1;
});
