package com.smallcloud.refactai.lsp

import com.google.gson.Gson
import com.google.gson.annotations.SerializedName
import com.intellij.execution.configurations.GeneralCommandLine
import com.intellij.openapi.diagnostic.Logger
import com.intellij.openapi.util.SystemInfo
import com.intellij.util.concurrency.AppExecutorUtil
import com.smallcloud.refactai.Resources
import com.smallcloud.refactai.eventbus.BusDaemonProbe
import com.smallcloud.refactai.eventbus.BusEndpoint
import com.smallcloud.refactai.eventbus.DaemonHandshake
import com.smallcloud.refactai.eventbus.DaemonProbe
import com.smallcloud.refactai.eventbus.HttpBusTransport
import com.smallcloud.refactai.eventbus.SystemBusClock
import com.smallcloud.refactai.io.InferenceGlobalContext.Companion.instance as InferenceGlobalContext
import java.io.File
import java.io.IOException
import java.net.HttpURLConnection
import java.net.URI
import java.net.URLEncoder
import java.nio.charset.StandardCharsets
import java.nio.file.ClosedWatchServiceException
import java.nio.file.FileSystems
import java.nio.file.StandardWatchEventKinds
import java.security.SecureRandom
import java.util.concurrent.CompletableFuture
import java.util.concurrent.TimeUnit
import kotlin.concurrent.thread

const val DEFAULT_REFACT_DAEMON_PORT = 8488
const val REFACT_DAEMON_DIR_ENV = "REFACT_DAEMON_DIR"
const val REFACT_DAEMON_DIR_PROPERTY = "refact.daemon.dir"
const val REFACT_DAEMON_LAUNCH_NONCE_ENV = "REFACT_DAEMON_LAUNCH_NONCE"
private const val DAEMON_STARTUP_HEALTH_TIMEOUT_SECONDS = 30L
private const val DAEMON_SHUTDOWN_TIMEOUT_SECONDS = 15L
private const val DAEMON_CONNECT_TIMEOUT_MS = 2_000
private const val DAEMON_READ_TIMEOUT_MS = 5_000
private const val DAEMON_HANDSHAKE_TIMEOUT_MS = 2_000L
private const val DAEMON_OPEN_PROJECT_READ_TIMEOUT_MS = 130_000
private const val DAEMON_SPAWN_EXIT_LOG_WAIT_MS = 500L

interface RefactDaemonClient {
    fun status(): DaemonStatus
    fun ensureDaemon(binPath: String): DaemonStatus = ensureDaemon(binPath, null)
    fun ensureDaemon(binPath: String, requiredVersion: String?): DaemonStatus
    fun openProject(root: String, settings: LSPConfig, daemon: DaemonStatus): DaemonProject
    fun detachProject(project: DaemonProject)
}

data class DaemonStatus(
    val pid: Int = 0,
    val version: String = "",
    val port: Int = DEFAULT_REFACT_DAEMON_PORT,
    val executableSha256: String? = null,
    @SerializedName("started_at_ms") val startedAtMs: Long = 0,
    @SerializedName("uptime_secs") val uptimeSecs: Long = 0,
    val workers: Long = 0,
    val authToken: String? = null,
    val launchNonce: String? = null,
)

data class DaemonProject(
    val projectId: String,
    val baseUrl: URI,
    val daemon: DaemonStatus,
)

internal enum class DaemonSpawnOs {
    Windows,
    Linux,
    Other,
}

internal data class DaemonSpawnCommand(val argv: List<String>)

internal fun daemonCommandCandidates(binPath: String, os: DaemonSpawnOs, port: Int? = null): List<DaemonSpawnCommand> {
    val daemonArgs = if (port != null && port in 1..65535) {
        listOf("daemon", "--port", port.toString())
    } else {
        listOf("daemon")
    }
    return when (os) {
        DaemonSpawnOs.Windows -> listOf(
            DaemonSpawnCommand(listOf(binPath) + daemonArgs),
        )
        DaemonSpawnOs.Linux -> listOf(
            DaemonSpawnCommand(listOf("setsid", binPath) + daemonArgs),
            DaemonSpawnCommand(listOf("nohup", binPath) + daemonArgs),
            DaemonSpawnCommand(listOf(binPath) + daemonArgs),
        )
        DaemonSpawnOs.Other -> listOf(
            DaemonSpawnCommand(listOf("nohup", binPath) + daemonArgs),
            DaemonSpawnCommand(listOf(binPath) + daemonArgs),
        )
    }
}

internal fun currentDaemonSpawnOs(): DaemonSpawnOs {
    return when {
        SystemInfo.isWindows -> DaemonSpawnOs.Windows
        SystemInfo.isLinux -> DaemonSpawnOs.Linux
        else -> DaemonSpawnOs.Other
    }
}

internal fun spawnDaemonCandidateUntilHealthy(
    commands: List<DaemonSpawnCommand>,
    spawnCandidate: (DaemonSpawnCommand) -> Unit,
    pollCandidate: () -> DaemonStatus,
): DaemonStatus {
    var lastError: Throwable? = null
    for (command in commands) {
        try {
            spawnCandidate(command)
            return pollCandidate()
        } catch (error: Throwable) {
            lastError = error
        }
    }
    throw IOException("failed to spawn refact daemon", lastError)
}

internal fun ensureDaemonWithHealthGate(
    status: () -> DaemonStatus,
    expectedVersion: String,
    expectedExecutableSha256: String?,
    commands: List<DaemonSpawnCommand>,
    spawnCandidate: (DaemonSpawnCommand) -> Unit,
    pollCandidate: (String, Int?, String?) -> DaemonStatus,
    shutdown: (DaemonStatus, String) -> Unit,
    waitUntilDown: (DaemonStatus, String, String?) -> DaemonStatus?,
): DaemonStatus {
    val current = runCatching { status() }.getOrNull()
    if (current != null) {
        if (daemonStatusMatchesExpected(current, expectedVersion, expectedExecutableSha256)) {
            return current
        }
        shutdown(current, "upgrade")
        val compatible = waitUntilDown(current, expectedVersion, expectedExecutableSha256)
        if (compatible != null) return compatible
    }
    return spawnDaemonCandidateUntilHealthy(commands, spawnCandidate) {
        pollCandidate(expectedVersion, current?.pid, expectedExecutableSha256)
    }
}

internal fun spawnedDaemonStatusAccepted(
    status: DaemonStatus,
    expectedVersion: String,
    rejectedPid: Int?,
    expectedExecutableSha256: String?,
): Boolean {
    if (!daemonStatusMatchesExpected(status, expectedVersion, expectedExecutableSha256)) return false
    if (rejectedPid != null && status.pid == rejectedPid) return false
    return true
}

internal fun daemonStatusMatchesExpected(
    status: DaemonStatus,
    expectedVersion: String,
    expectedExecutableSha256: String?,
): Boolean {
    if (versionIsOlder(status.version, expectedVersion)) return false
    if (status.version.trim() != expectedVersion.trim()) return true
    val expected = expectedExecutableSha256?.trim()?.takeIf { it.isNotEmpty() } ?: return true
    val actual = status.executableSha256?.trim()?.takeIf { it.isNotEmpty() } ?: return true
    return actual == expected
}

internal fun shouldVerifyDaemonExecutableHash(status: DaemonStatus, expectedVersion: String): Boolean {
    return status.version.trim() == expectedVersion.trim() && !status.executableSha256.isNullOrBlank()
}

internal object RefactBinaryHashCache {
    private data class Entry(val size: Long, val mtimeMs: Long, val sha256: String)

    private val entries = java.util.concurrent.ConcurrentHashMap<String, Entry>()

    fun sha256OrNull(binPath: java.nio.file.Path): String? {
        return runCatching {
            val normalized = binPath.toAbsolutePath().normalize()
            val attributes = java.nio.file.Files.readAttributes(
                normalized,
                java.nio.file.attribute.BasicFileAttributes::class.java,
            )
            val key = normalized.toString()
            val size = attributes.size()
            val mtimeMs = attributes.lastModifiedTime().toMillis()
            val cached = entries[key]
            if (cached != null && cached.size == size && cached.mtimeMs == mtimeMs) {
                cached.sha256
            } else {
                sha256File(normalized).also { entries[key] = Entry(size, mtimeMs, it) }
            }
        }.getOrNull()
    }
}

internal fun daemonUpgradeWaitSatisfied(
    oldDaemon: DaemonStatus,
    discovered: DaemonStatus?,
    expectedVersion: String,
    expectedExecutableSha256: String?,
): Boolean {
    if (discovered == null) return false
    if (!daemonStatusMatchesExpected(discovered, expectedVersion, expectedExecutableSha256)) return false
    return discovered.pid != oldDaemon.pid || discovered.port != oldDaemon.port
}

internal fun daemonUpgradeWaitFinished(
    oldDaemon: DaemonStatus,
    discovered: DaemonStatus?,
    oldEndpointStatus: DaemonStatus?,
    expectedVersion: String,
    expectedExecutableSha256: String?,
): Boolean {
    if (daemonUpgradeWaitSatisfied(oldDaemon, discovered, expectedVersion, expectedExecutableSha256)) return true
    return oldEndpointStatus == null || oldEndpointStatus.pid != oldDaemon.pid
}

internal data class DaemonEndpoint(
    val port: Int,
    val authToken: String? = null,
)

internal fun daemonDirOverridePath(): File? {
    val fromProperty = System.getProperty(REFACT_DAEMON_DIR_PROPERTY)?.trim()?.takeIf { it.isNotEmpty() }
    val fromEnv = System.getenv(REFACT_DAEMON_DIR_ENV)?.trim()?.takeIf { it.isNotEmpty() }
    return (fromProperty ?: fromEnv)?.let { File(it) }
}

internal fun daemonDir(): File {
    return daemonDirOverridePath() ?: File(System.getProperty("user.home"), ".cache/refact/daemon")
}

internal fun daemonJsonFile(): File = File(daemonDir(), "daemon.json")

internal fun daemonEndpointCandidatesFor(
    preferredPort: Int,
    diskPort: Int?,
    diskToken: String?,
    isolatedDaemonDir: Boolean,
): List<DaemonEndpoint> {
    val endpoints = mutableListOf<DaemonEndpoint>()
    val includePreferred = !isolatedDaemonDir || preferredPort != DEFAULT_REFACT_DAEMON_PORT
    if (includePreferred) {
        endpoints.add(DaemonEndpoint(preferredPort, if (diskPort == preferredPort) diskToken else null))
    }
    if (diskPort != null && (diskPort != preferredPort || !includePreferred)) {
        endpoints.add(DaemonEndpoint(diskPort, diskToken))
    }
    return endpoints
}

private data class DaemonRequestTimeouts(
    val connectTimeoutMs: Int = DAEMON_CONNECT_TIMEOUT_MS,
    val readTimeoutMs: Int = DAEMON_READ_TIMEOUT_MS,
)

private data class DaemonResponse(
    val body: String,
    val authToken: String?,
)

internal class DaemonHttpStatusException(
    val statusCode: Int,
    val responseBody: String,
    val uri: URI,
    val method: String,
) : IOException("$method $uri failed with HTTP $statusCode: $responseBody")

data class WorkspaceBusyConflict(
    val holderPid: Int? = null,
    val holderHttpPort: Int? = null,
)

class DaemonWorkspaceBusyException(val conflict: WorkspaceBusyConflict) :
    IOException("daemon workspace busy")

private const val MAX_WORKSPACE_BUSY_BODY_CHARS = 64 * 1024

internal fun parseWorkspaceBusyConflict(statusCode: Int, body: String): WorkspaceBusyConflict? {
    if (statusCode != HttpURLConnection.HTTP_CONFLICT) return null
    if (body.isBlank() || body.length > MAX_WORKSPACE_BUSY_BODY_CHARS) return null
    val root = runCatching { com.google.gson.JsonParser.parseString(body) }.getOrNull() ?: return null
    if (!root.isJsonObject) return null
    val busy = root.asJsonObject.get("workspace_busy") ?: return null
    if (!busy.isJsonObject) return null
    val fields = busy.asJsonObject
    fun boundedInt(name: String, range: IntRange): Int? {
        val element = fields.get(name) ?: return null
        if (!element.isJsonPrimitive || !element.asJsonPrimitive.isNumber) return null
        val value = runCatching { element.asBigDecimal.longValueExact() }.getOrNull() ?: return null
        return value.takeIf { it in range.first.toLong()..range.last.toLong() }?.toInt()
    }
    return WorkspaceBusyConflict(
        holderPid = boundedInt("holder_pid", 1..Int.MAX_VALUE),
        holderHttpPort = boundedInt("holder_http_port", 1..65535),
    )
}

/** Event sources of the daemon directory; tests substitute their own. */
interface DaemonSignals {
    fun watch(dir: File, onSignal: () -> Unit): AutoCloseable
}

/** Watches the daemon directory for file events; nothing here wakes on a timer. */
internal object FileWatchSignals : DaemonSignals {
    override fun watch(dir: File, onSignal: () -> Unit): AutoCloseable {
        dir.mkdirs()
        val service = FileSystems.getDefault().newWatchService()
        try {
            dir.toPath().register(
                service,
                StandardWatchEventKinds.ENTRY_CREATE,
                StandardWatchEventKinds.ENTRY_MODIFY,
                StandardWatchEventKinds.ENTRY_DELETE,
            )
        } catch (e: Exception) {
            runCatching { service.close() }
            throw e
        }
        val reader = Thread({
            try {
                while (true) {
                    val key = service.take()
                    key.pollEvents()
                    onSignal()
                    if (!key.reset()) break
                }
            } catch (_: ClosedWatchServiceException) {
            } catch (_: InterruptedException) {
            }
        }, "refact-daemon-watch").apply { isDaemon = true }
        reader.start()
        return AutoCloseable {
            runCatching { service.close() }
            reader.interrupt()
        }
    }
}

/**
 * Evaluates [check] at the start, whenever the daemon directory changes or a process exits, and once more at a
 * single deadline. A failing [exited] ends the wait early (after one last look at the state it left behind).
 */
internal fun <T : Any> awaitDaemonEvent(
    check: () -> T?,
    signals: DaemonSignals,
    dir: File,
    timeoutMs: Long,
    timeoutError: () -> Exception,
    exited: CompletableFuture<Throwable?>? = null,
    watchProcesses: List<CompletableFuture<*>> = emptyList(),
    log: (String) -> Unit = {},
): T {
    val lock = Object()
    var pending = true
    fun wake() = synchronized(lock) {
        pending = true
        lock.notifyAll()
    }
    val watcher = try {
        signals.watch(dir) { wake() }
    } catch (e: Exception) {
        log("daemon directory watch unavailable: ${e.message}")
        null
    }
    exited?.whenComplete { _, _ -> wake() }
    watchProcesses.forEach { it.whenComplete { _, _ -> wake() } }
    val deadline = System.nanoTime() + TimeUnit.MILLISECONDS.toNanos(timeoutMs)
    try {
        while (true) {
            synchronized(lock) { pending = false }
            check()?.let { return it }
            val failure = exited?.takeIf { it.isDone }?.getNow(null)
            if (failure != null) throw (failure as? Exception ?: IOException(failure))
            val remainingNanos = deadline - System.nanoTime()
            if (remainingNanos <= 0) throw timeoutError()
            synchronized(lock) {
                if (!pending) TimeUnit.NANOSECONDS.timedWait(lock, remainingNanos)
            }
        }
    } finally {
        watcher?.close()
    }
}

private fun newLaunchNonce(): String {
    val bytes = ByteArray(16)
    SecureRandom().nextBytes(bytes)
    return bytes.joinToString("") { "%02x".format(it) }
}

private fun processAlive(pid: Int): Boolean {
    if (pid <= 0) return false
    return ProcessHandle.of(pid.toLong()).map { it.isAlive }.orElse(false)
}

class HttpRefactDaemonClient(
    private val portProvider: () -> Int = { InferenceGlobalContext.xDebugLSPPort?.takeIf { it > 0 } ?: DEFAULT_REFACT_DAEMON_PORT },
    private val pluginVersionProvider: () -> String = { Resources.version },
    private val spawnPortProvider: () -> Int? = { InferenceGlobalContext.xDebugLSPPort?.takeIf { it > 0 } },
    probe: DaemonProbe? = null,
    private val signals: DaemonSignals = FileWatchSignals,
    private val launchProcess: ((List<String>, String) -> Process)? = null,
) : RefactDaemonClient {
    private val gson = Gson()
    private val logger = Logger.getInstance(HttpRefactDaemonClient::class.java)
    private val probe: DaemonProbe by lazy {
        probe ?: BusDaemonProbe(
            HttpBusTransport(AppExecutorUtil.getAppExecutorService()),
            SystemBusClock(AppExecutorUtil.getAppScheduledExecutorService()),
            { logger.debug(it) },
        )
    }

    override fun status(): DaemonStatus {
        return statusWithDeadline(null)
    }

    private fun statusWithDeadline(deadlineNanos: Long?): DaemonStatus {
        val pluginVersion = pluginVersionProvider()
        var olderStatus: DaemonStatus? = null
        for (endpoint in daemonEndpointCandidates()) {
            val timeoutMs = handshakeTimeoutMs(deadlineNanos) ?: break
            val status = statusForEndpoint(endpoint, timeoutMs) ?: continue
            if (!versionIsOlder(status.version, pluginVersion)) return status
            if (olderStatus == null) olderStatus = status
        }
        return olderStatus ?: throw IOException("daemon status request failed")
    }

    override fun ensureDaemon(binPath: String, requiredVersion: String?): DaemonStatus {
        val expectedVersion = requiredVersion?.trim()?.takeIf { it.isNotEmpty() } ?: pluginVersionProvider()
        val expectedExecutableSha256 = RefactBinaryHashCache.sha256OrNull(java.nio.file.Path.of(binPath))
        val nonce = newLaunchNonce()
        var spawned: Process? = null
        return ensureDaemonWithHealthGate(
            status = { status() },
            expectedVersion = expectedVersion,
            expectedExecutableSha256 = expectedExecutableSha256,
            commands = daemonCommandCandidates(binPath, currentDaemonSpawnOs(), spawnPortProvider()),
            spawnCandidate = { spawned = launchProcess?.invoke(it.argv, nonce) ?: spawnDaemonProcess(it, nonce) },
            pollCandidate = { version, rejectedPid, expectedHash ->
                awaitDaemonReady(version, rejectedPid, expectedHash, spawned, nonce)
            },
            shutdown = { current, reason -> shutdown(current, reason) },
            waitUntilDown = { current, version, expectedHash ->
                awaitOldDaemonExit(current, version, expectedHash)
            },
        )
    }

    override fun openProject(root: String, settings: LSPConfig, daemon: DaemonStatus): DaemonProject {
        val payload = gson.toJson(
            mapOf(
                "root" to root,
                "client_kind" to "jetbrains",
                "settings" to settings.toOpenProjectSettings(),
            )
        )
        val response = try {
            authenticatedRequest(
                URI("http://127.0.0.1:${daemon.port}/daemon/v1/projects/open"),
                "POST",
                payload,
                daemon.port,
                daemon.authToken,
                DaemonRequestTimeouts(readTimeoutMs = DAEMON_OPEN_PROJECT_READ_TIMEOUT_MS),
            )
        } catch (error: DaemonHttpStatusException) {
            val conflict = parseWorkspaceBusyConflict(error.statusCode, error.responseBody) ?: throw error
            throw DaemonWorkspaceBusyException(conflict)
        }
        val parsed = gson.fromJson(response.body, OpenProjectResponseWire::class.java)
        val projectId = parsed.projectId ?: throw IOException("daemon project open response missing project_id")
        val encodedProjectId = encodePathSegment(projectId)
        return DaemonProject(
            projectId = projectId,
            baseUrl = URI("http://127.0.0.1:${daemon.port}/p/$encodedProjectId/"),
            daemon = daemon.copy(authToken = response.authToken),
        )
    }

    override fun detachProject(project: DaemonProject) {}

    /**
     * Waits for the spawned daemon to introduce itself on its bus: file events, process exit, one deadline.
     * While the child this client launched is still running only a daemon carrying its launch nonce is accepted;
     * once that child has exited, with an error or with 0 because another daemon already holds the lock,
     * a compatible running daemon is adopted.
     */
    private fun awaitDaemonReady(
        expectedVersion: String,
        rejectedPid: Int?,
        expectedExecutableSha256: String?,
        spawned: Process?,
        launchNonce: String,
    ): DaemonStatus {
        val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(DAEMON_STARTUP_HEALTH_TIMEOUT_SECONDS)
        var lastError: Throwable? = null
        val exited = spawned?.onExit()?.thenApply<Throwable?> { process ->
            val code = process.exitValue()
            if (code == 0) null else IOException("refact daemon process exited with code $code before it became ready")
        }
        return awaitDaemonEvent(
            check = {
                runCatching { statusWithDeadline(deadline) }
                    .onFailure { lastError = it }
                    .getOrNull()
                    ?.takeIf { spawnedDaemonStatusAccepted(it, expectedVersion, rejectedPid, expectedExecutableSha256) }
                    ?.takeIf { spawned == null || exited?.isDone == true || it.launchNonce == launchNonce }
            },
            signals = signals,
            dir = daemonDir(),
            timeoutMs = TimeUnit.SECONDS.toMillis(DAEMON_STARTUP_HEALTH_TIMEOUT_SECONDS),
            timeoutError = { IOException("daemon did not become ready before timeout", lastError) },
            exited = exited,
            log = { logger.info(it) },
        )
    }

    /** Waits for the old daemon to go away (or for its replacement to appear) without sampling anything. */
    private fun awaitOldDaemonExit(
        oldDaemon: DaemonStatus,
        expectedVersion: String,
        expectedExecutableSha256: String?,
    ): DaemonStatus? {
        val oldEndpoint = DaemonEndpoint(oldDaemon.port, oldDaemon.authToken)
        val outcome = awaitDaemonEvent(
            check = {
                val discovered = runCatching { statusWithDeadline(null) }.getOrNull()
                if (daemonUpgradeWaitSatisfied(oldDaemon, discovered, expectedVersion, expectedExecutableSha256)) {
                    ExitOutcome(discovered)
                } else {
                    val oldStatus = statusForEndpoint(oldEndpoint, DAEMON_HANDSHAKE_TIMEOUT_MS)
                    if (daemonUpgradeWaitFinished(oldDaemon, discovered, oldStatus, expectedVersion, expectedExecutableSha256)) {
                        ExitOutcome(null)
                    } else {
                        null
                    }
                }
            },
            signals = signals,
            dir = daemonDir(),
            timeoutMs = TimeUnit.SECONDS.toMillis(DAEMON_SHUTDOWN_TIMEOUT_SECONDS),
            timeoutError = { IOException("daemon pid=${oldDaemon.pid} on port ${oldDaemon.port} did not shut down before timeout") },
            watchProcesses = ProcessHandle.of(oldDaemon.pid.toLong()).map { listOf<CompletableFuture<*>>(it.onExit()) }.orElse(emptyList()),
            log = { logger.info(it) },
        )
        return outcome.value
    }

    private class ExitOutcome(val value: DaemonStatus?)

    private fun shutdown(status: DaemonStatus, reason: String) {
        authenticatedRequest(
            URI("http://127.0.0.1:${status.port}/daemon/v1/shutdown"),
            "POST",
            gson.toJson(mapOf("reason" to reason)),
            status.port,
            status.authToken,
        )
    }

    private fun spawnDaemonProcess(command: DaemonSpawnCommand, nonce: String): Process {
        val process = GeneralCommandLine(command.argv)
            .withEnvironment(REFACT_DAEMON_LAUNCH_NONCE_ENV, nonce)
            .createProcess()
        runCatching { process.outputStream.close() }
        pipeProcessOutput(command, "stdout", process.inputStream)
        pipeProcessOutput(command, "stderr", process.errorStream)
        if (process.waitFor(DAEMON_SPAWN_EXIT_LOG_WAIT_MS, TimeUnit.MILLISECONDS)) {
            val exitCode = process.exitValue()
            logger.warn("Refact daemon command exited during startup argv=${command.argv} exit=$exitCode")
            if (exitCode != 0) throw IOException("refact daemon command exited with code $exitCode")
        }
        return process
    }

    private fun pipeProcessOutput(command: DaemonSpawnCommand, streamName: String, stream: java.io.InputStream) {
        thread(start = true, isDaemon = true, name = "refact-daemon-$streamName") {
            runCatching {
                stream.bufferedReader(StandardCharsets.UTF_8).useLines { lines ->
                    lines.forEach { line ->
                        logger.warn("Refact daemon $streamName argv=${command.argv}: $line")
                    }
                }
            }
        }
    }

    private fun daemonEndpointCandidates(): List<DaemonEndpoint> {
        val preferredPort = normalizeDaemonPort(portProvider())
        val diskInfo = readDaemonInfoFromDisk()
        val diskPort = diskInfo?.port?.takeIf { it > 0 }
        val diskToken = diskInfo?.authToken?.trim()?.takeIf { it.isNotEmpty() }
        return daemonEndpointCandidatesFor(
            preferredPort = preferredPort,
            diskPort = diskPort,
            diskToken = diskToken,
            isolatedDaemonDir = daemonDirOverridePath() != null,
        )
    }

    /** Requires bus identity and binds it to any daemon.json for the probed port. */
    private fun statusForEndpoint(endpoint: DaemonEndpoint, timeoutMs: Long): DaemonStatus? {
        val disk = readDaemonInfoFromDisk()?.takeIf { it.port == endpoint.port }
        val busEndpoint = BusEndpoint.daemon(URI("http://127.0.0.1:${endpoint.port}/"), endpoint.authToken)
        val identity = (probe.handshake(busEndpoint, timeoutMs) as? DaemonHandshake.Identified)?.identity ?: return null
        if (disk != null) {
            val version = disk.version?.trim()?.takeIf { it.isNotEmpty() }
            if (version != null && version != identity.version.trim()) return null
            if (disk.instanceId != null && disk.instanceId != identity.instanceId) return null
            if (disk.launchNonce?.takeIf { it.isNotEmpty() } != identity.launchNonce) return null
        }
        return DaemonStatus(
            pid = disk?.pid?.takeIf { it > 0 } ?: 0,
            version = identity.version,
            port = endpoint.port,
            executableSha256 = disk?.executableSha256?.takeIf { it.isNotEmpty() },
            startedAtMs = disk?.startedAtMs ?: 0,
            authToken = endpoint.authToken,
            launchNonce = identity.launchNonce,
        )
    }

    private fun authenticatedRequest(
        uri: URI,
        method: String,
        body: String?,
        daemonPort: Int,
        token: String?,
        timeouts: DaemonRequestTimeouts = DaemonRequestTimeouts(),
    ): DaemonResponse {
        try {
            return DaemonResponse(request(uri, method, body, token, timeouts), token)
        } catch (error: DaemonHttpStatusException) {
            if (error.statusCode != HttpURLConnection.HTTP_UNAUTHORIZED) throw error
            val refreshedToken = readAuthTokenForPort(daemonPort) ?: throw error
            return DaemonResponse(request(uri, method, body, refreshedToken, timeouts), refreshedToken)
        }
    }

    private fun request(
        uri: URI,
        method: String,
        body: String?,
        token: String?,
        timeouts: DaemonRequestTimeouts = DaemonRequestTimeouts(),
    ): String {
        val connection = uri.toURL().openConnection() as HttpURLConnection
        try {
            connection.requestMethod = method
            connection.connectTimeout = timeouts.connectTimeoutMs
            connection.readTimeout = timeouts.readTimeoutMs
            connection.setRequestProperty("Accept", "application/json")
            if (!token.isNullOrBlank()) {
                connection.setRequestProperty("Authorization", "Bearer $token")
            }
            if (body != null) {
                connection.doOutput = true
                connection.setRequestProperty("Content-Type", "application/json")
                val bytes = body.toByteArray(StandardCharsets.UTF_8)
                connection.setRequestProperty("Content-Length", bytes.size.toString())
                connection.outputStream.use { it.write(bytes) }
            }
            val statusCode = connection.responseCode
            return if (statusCode in 200..299) {
                connection.inputStream.use { it.readBytes().toString(StandardCharsets.UTF_8) }
            } else {
                val errorBody = connection.errorStream?.use { it.readBytes().toString(StandardCharsets.UTF_8) }.orEmpty()
                throw DaemonHttpStatusException(statusCode, errorBody, uri, method)
            }
        } finally {
            connection.disconnect()
        }
    }

    private fun readAuthTokenForPort(port: Int): String? {
        val diskInfo = readDaemonInfoFromDisk() ?: return null
        if (diskInfo.port != port) return null
        return diskInfo.authToken?.trim()?.takeIf { it.isNotEmpty() }
    }

    private fun readDaemonInfoFromDisk(): DaemonInfoWire? {
        val path = daemonJsonFile()
        if (!path.isFile) return null
        return runCatching {
            gson.fromJson(path.readText(), DaemonInfoWire::class.java)
        }.getOrNull()
    }
}

private fun handshakeTimeoutMs(deadlineNanos: Long?): Long? {
    if (deadlineNanos == null) return DAEMON_HANDSHAKE_TIMEOUT_MS
    val remaining = remainingMillis(deadlineNanos)
    if (remaining <= 0) return null
    return minOf(DAEMON_HANDSHAKE_TIMEOUT_MS, remaining)
}

private fun remainingMillis(deadlineNanos: Long): Long {
    val remainingNanos = deadlineNanos - System.nanoTime()
    if (remainingNanos <= 0) return 0
    return TimeUnit.NANOSECONDS.toMillis(remainingNanos).coerceAtLeast(1)
}

private fun encodePathSegment(value: String): String {
    return URLEncoder.encode(value, StandardCharsets.UTF_8).replace("+", "%20")
}

private fun normalizeDaemonPort(port: Int): Int {
    return if (port > 0) port else DEFAULT_REFACT_DAEMON_PORT
}

private data class DaemonInfoWire(
    val port: Int = DEFAULT_REFACT_DAEMON_PORT,
    @SerializedName("auth_token") val authToken: String? = null,
    val pid: Int? = null,
    val version: String? = null,
    @SerializedName("executable_sha256") val executableSha256: String? = null,
    @SerializedName("started_at_ms") val startedAtMs: Long? = null,
    @SerializedName("launch_nonce") val launchNonce: String? = null,
    @SerializedName("instance_id") val instanceId: String? = null,
)

private data class OpenProjectResponseWire(
    @SerializedName("project_id") val projectId: String? = null,
)

fun versionIsOlder(current: String, mine: String): Boolean {
    if (current.isBlank() || mine.isBlank()) return false
    return compareRefactVersions(current, mine) < 0
}
