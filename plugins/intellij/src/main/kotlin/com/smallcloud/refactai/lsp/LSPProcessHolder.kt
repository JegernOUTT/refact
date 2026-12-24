package com.smallcloud.refactai.lsp

import com.google.gson.JsonObject
import com.intellij.openapi.Disposable
import com.intellij.openapi.application.ApplicationManager
import com.intellij.openapi.application.PathManager
import com.intellij.openapi.components.service
import com.intellij.openapi.diagnostic.Logger
import com.intellij.openapi.project.Project
import com.intellij.openapi.util.Disposer
import com.intellij.util.concurrency.AppExecutorUtil
import com.intellij.util.messages.MessageBus
import com.intellij.util.messages.Topic
import com.smallcloud.refactai.Resources
import com.smallcloud.refactai.eventbus.BusClock
import com.smallcloud.refactai.eventbus.BusEndpoint
import com.smallcloud.refactai.eventbus.BusFailure
import com.smallcloud.refactai.eventbus.BusLifecycle
import com.smallcloud.refactai.eventbus.BusLost
import com.smallcloud.refactai.eventbus.BusNotification
import com.smallcloud.refactai.eventbus.BusOwner
import com.smallcloud.refactai.eventbus.BusOwnerOptions
import com.smallcloud.refactai.eventbus.BusTransport
import com.smallcloud.refactai.eventbus.ControlRecord
import com.smallcloud.refactai.eventbus.EngineIdentity
import com.smallcloud.refactai.eventbus.HttpBusTransport
import com.smallcloud.refactai.eventbus.NativeBusState
import com.smallcloud.refactai.eventbus.SystemBusClock
import com.smallcloud.refactai.eventbus.ViewRelay
import com.smallcloud.refactai.eventbus.WorkerHealth
import com.smallcloud.refactai.eventbus.WorkerState
import com.smallcloud.refactai.getThisPlugin
import com.smallcloud.refactai.io.InferenceGlobalContextChangedNotifier
import com.smallcloud.refactai.notifications.emitError
import com.smallcloud.refactai.notifications.emitWarning
import java.io.IOException
import java.net.URI
import java.net.URLEncoder
import java.nio.charset.StandardCharsets
import java.nio.file.Files
import java.nio.file.Path
import java.util.concurrent.CompletableFuture
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.Executor
import java.util.concurrent.ExecutorService
import java.util.concurrent.RejectedExecutionException
import java.util.concurrent.ScheduledFuture
import java.util.concurrent.TimeUnit
import java.util.concurrent.TimeoutException
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong
import java.util.concurrent.atomic.AtomicReference
import com.smallcloud.refactai.io.InferenceGlobalContext.Companion.instance as InferenceGlobalContext

interface LSPProcessHolderChangedNotifier {
    fun capabilitiesChanged(newCaps: LSPCapabilities) {}
    fun lspIsActive(isActive: Boolean) {}
    fun backendConnectionStatusChanged(newStatus: LSPBackendConnectionStatus) {}
    fun indexingStatusChanged(status: IndexingClientState?) {}

    companion object {
        val TOPIC = Topic.create(
            "Refact.ai LSP Process Notifier", LSPProcessHolderChangedNotifier::class.java
        )
    }
}

enum class LSPBackendConnectionStatus(val wireName: String) {
    CONNECTING("connecting"),
    STARTING("starting"),
    INSTALLING("installing"),
    READY("ready"),
    FAILED("failed")
}

enum class LSPConnectionIssueCode(val wireName: String) {
    WORKSPACE_REQUIRED("workspace_required"),
    WORKSPACE_BUSY("workspace_busy"),
    ENGINE_START_FAILED("engine_start_failed"),
}

enum class LSPStartupStage(val wireName: String) {
    ENGINE_RESOLUTION("engine_resolution"),
    DAEMON_START("daemon_start"),
    PROJECT_OPEN("project_open"),
    LSP_ATTACH("lsp_attach"),
    HEALTH_CHECK("health_check"),
}

data class LSPConnectionIssue(
    val code: LSPConnectionIssueCode,
    val holderPid: Int? = null,
    val holderHttpPort: Int? = null,
    val stage: LSPStartupStage? = null,
)

private data class BinaryResolutionFailure(
    val message: String,
    val failedAtMs: Long,
    val retryAfterMs: Long,
)

private data class KnownDaemonPort(val generation: Long, val port: Int)

private const val STARTUP_RETRY_BASE_MS = 1_000L
private const val STARTUP_RETRY_MAX_MS = 30_000L
private const val WORKSPACE_BUSY_RETRY_BASE_MS = 5_000L
private const val WORKSPACE_BUSY_RETRY_MAX_MS = 60_000L
private const val CUSTOMIZATION_WAIT_MS = 10_000L
private const val RECOVERY_QUIET_ATTEMPTS = 4

enum class IndexingRefreshResult { CHECKED, UNAVAILABLE, FAILED }

open class LSPProcessHolder(val project: Project) : Disposable {
    @Volatile
    private var isDisposed = false
    private var lastConfig: LSPConfig? = null
    private val messageBus: MessageBus = ApplicationManager.getApplication().messageBus
    @Volatile
    private var isWorking_ = false
    @Volatile
    var indexingStatus: IndexingClientState? = null
        private set
    @Volatile
    private var createdBusExecutor: Executor? = null
    private val busStarted = AtomicBoolean(false)
    @Volatile
    private var busGeneration = -1L
    @Volatile
    private var busAttachment: DaemonProject? = null
    private val notificationListeners = CopyOnWriteArrayList<(BusNotification) -> Unit>()
    private val customizationWaiters = CopyOnWriteArrayList<CompletableFuture<JsonObject>>()
    private val startupRetry = AtomicReference<ScheduledFuture<*>?>(null)
    private val bus: BusOwner by lazy {
        val executor = busExecutor().also { createdBusExecutor = it }
        BusOwner(busTransport(), BusWatcher(), BusOwnerOptions(log = { logger.debug(it) }), executor, busClock())
    }
    private val nativeState: NativeBusState by lazy { NativeBusState(bus, NativeSink()) { logger.debug(it) } }

    protected open fun runOnUiThread(block: () -> Unit) {
        ApplicationManager.getApplication().invokeLater(block, com.intellij.openapi.application.ModalityState.any())
    }

    protected open fun busExecutor(): Executor = AppExecutorUtil.createBoundedApplicationPoolExecutor("RefactEventBus", 1)

    protected open fun busTransport(): BusTransport = HttpBusTransport(AppExecutorUtil.getAppExecutorService())

    protected open fun busClock(): BusClock = SystemBusClock(AppExecutorUtil.getAppScheduledExecutorService())

    private val lifecycleScheduler = AppExecutorUtil.createBoundedScheduledExecutorService(
        "SMCLSPLifecycleScheduler", 1
    )
    private val lifecycleWorkerRunning = AtomicBoolean(false)
    private val lifecycleStartRequested = AtomicBoolean(false)
    private val lifecycleRestartRequested = AtomicBoolean(false)
    private val lifecycleRecovery = AtomicReference<Pair<Long, DaemonProject?>?>(null)
    private val recoveryAttempted = AtomicBoolean(false)
    @Volatile
    private var quietRecoveryAttempts = 0
    private val lifecycleReason = AtomicReference("initial")
    private val processStartLock = Any()
    @Volatile
    private var customizationCache: JsonObject? = null
    @Volatile
    private var startupInProgress = false
    @Volatile
    private var retryBackoffMs = 1_000L
    @Volatile
    private var binaryResolutionFailure: BinaryResolutionFailure? = null
    @Volatile
    private var backendConnectionStatus: LSPBackendConnectionStatus = LSPBackendConnectionStatus.CONNECTING
    @Volatile
    private var attachedProject: DaemonProject? = null
    @Volatile
    private var connectionIssue: LSPConnectionIssue? = null
    @Volatile
    private var startupRetryAfterMs: Long? = null
    @Volatile
    private var startupFailureCount = 0
    private val daemonIdentityGeneration = AtomicLong(0)
    private val versions = AtomicReference(initialRuntimeVersions())
    @Volatile
    private var workerVersionIdentity: Pair<String, URI>? = null
    @Volatile
    private var knownDaemonPort: KnownDaemonPort? = null
    @Volatile
    private var attachedIdentityGeneration = -1L
    @Volatile
    private var attachedConfiguredPort: Int? = null
    private val initialProvisioningPending = AtomicBoolean(true)
    private val monotonicOriginNanos = System.nanoTime()
    protected open val daemonClient: RefactDaemonClient = HttpRefactDaemonClient()

    private val exitThread: Thread = Thread {
        closeAttachedProject()
        terminate()
    }

    open var isWorking: Boolean
        get() = isWorking_
        set(newValue) {
            if (isWorking_ == newValue) return
            isWorking_ = newValue
            if (!newValue) stopEventBus()
            if (!project.isDisposed) {
                project.messageBus.syncPublisher(LSPProcessHolderChangedNotifier.TOPIC).lspIsActive(newValue)
            }
        }

    open fun backendConnectionStatus(): LSPBackendConnectionStatus {
        return backendConnectionStatus
    }

    fun backendReady(): Boolean {
        return backendConnectionStatus() == LSPBackendConnectionStatus.READY
    }

    open fun connectionIssue(): LSPConnectionIssue? {
        return connectionIssue
    }

    fun runtimeVersions(): RuntimeVersions = versions.get()

    private fun initialRuntimeVersions() = initialRuntimeVersions(Resources.observedVersion, Resources.version)

    private fun versionOwnerIsCurrent(generation: Long, attachment: DaemonProject?): Boolean =
        !shouldAbortLifecycleWork() && !identityIsStale(generation) && attachedProject === attachment

    private fun observeDaemon(status: DaemonStatus) {
        versions.updateAndGet { it.copy(daemon = runtimeVersionString(status.version)?.let { version ->
            RuntimeVersionObservation(version = version, source = "daemon")
        }) }
    }

    open fun daemonPort(): Int {
        val generation = daemonIdentityGeneration.get()
        val attached = attachedProject?.daemon?.port?.takeIf { attachedIdentityGeneration == generation }
        val known = attached ?: knownDaemonPort?.takeIf { it.generation == generation }?.port
        if (known != null && known in 1..65535) return known
        val configured = InferenceGlobalContext.xDebugLSPPort
        return if (configured != null && configured in 1..65535) configured else DEFAULT_REFACT_DAEMON_PORT
    }

    private fun rememberDaemonPort(status: DaemonStatus, generation: Long) {
        if (status.port !in 1..65535) return
        if (generation != daemonIdentityGeneration.get()) return
        knownDaemonPort = KnownDaemonPort(generation, status.port)
    }

    private fun invalidateDaemonIdentity() {
        daemonIdentityGeneration.incrementAndGet()
        stopEventBus()
        knownDaemonPort = null
        versions.set(initialRuntimeVersions())
        workerVersionIdentity = null
    }

    private fun identityIsStale(generation: Long): Boolean {
        return generation != daemonIdentityGeneration.get()
    }

    private fun discardStaleAttachment(opened: DaemonProject) {
        if (attachedProject === opened) {
            isWorking = false
            attachedProject = null
        }
        try {
            daemonClient.detachProject(opened)
        } catch (e: Exception) {
            logger.warn("LSP daemon stale project close failed: ${e.message}")
        }
    }

    private fun discardStaleInstalledAttachment(generation: Long) {
        val installed = attachedProject ?: return
        if (attachedIdentityGeneration == generation) discardStaleAttachment(installed)
    }

    private fun setBackendConnectionStatus(newStatus: LSPBackendConnectionStatus, preserveBusy: Boolean = false) {
        if (newStatus != LSPBackendConnectionStatus.READY) versions.updateAndGet { it.lastObserved() }
        val keepBusy = preserveBusy &&
            newStatus != LSPBackendConnectionStatus.READY &&
            connectionIssue?.code == LSPConnectionIssueCode.WORKSPACE_BUSY
        if (newStatus != LSPBackendConnectionStatus.FAILED && !keepBusy) {
            connectionIssue = null
        }
        if (backendConnectionStatus == newStatus) return
        backendConnectionStatus = newStatus
        if (!project.isDisposed) {
            project.messageBus.syncPublisher(LSPProcessHolderChangedNotifier.TOPIC).backendConnectionStatusChanged(newStatus)
        }
    }

    private fun publishFailed(issue: LSPConnectionIssue?) {
        versions.updateAndGet { it.lastObserved() }
        val issueChanged = connectionIssue != issue
        connectionIssue = issue
        if (backendConnectionStatus == LSPBackendConnectionStatus.FAILED) {
            if (issueChanged && !project.isDisposed) {
                project.messageBus.syncPublisher(LSPProcessHolderChangedNotifier.TOPIC)
                    .backendConnectionStatusChanged(LSPBackendConnectionStatus.FAILED)
            }
            return
        }
        setBackendConnectionStatus(LSPBackendConnectionStatus.FAILED)
    }

    private fun startupRetryHeld(nowMs: Long = clockMs()): Boolean {
        val retryAfterMs = startupRetryAfterMs ?: return false
        if (nowMs >= retryAfterMs) return false
        logger.debug("Holding LSP startup retry until $retryAfterMs")
        return true
    }

    private fun recordStartupFailure(issue: LSPConnectionIssue, cause: Throwable? = null) {
        val busy = issue.code == LSPConnectionIssueCode.WORKSPACE_BUSY
        val base = if (busy) WORKSPACE_BUSY_RETRY_BASE_MS else STARTUP_RETRY_BASE_MS
        val cap = if (busy) WORKSPACE_BUSY_RETRY_MAX_MS else STARTUP_RETRY_MAX_MS
        val delayMs = (base shl startupFailureCount.coerceIn(0, 6)).coerceAtMost(cap)
        startupFailureCount += 1
        val retryAfterMs = clockMs() + delayMs
        startupRetryAfterMs = retryAfterMs
        scheduleStartupRetry(delayMs)
        if (quietRecoveryAttempts > 0 && issue.code == LSPConnectionIssueCode.ENGINE_START_FAILED && isRecoverableHttpStatus(cause)) {
            quietRecoveryAttempts -= 1
            logger.info("Worker is restarting; retrying the attach in ${delayMs}ms")
            setBackendConnectionStatus(LSPBackendConnectionStatus.CONNECTING)
            return
        }
        quietRecoveryAttempts = 0
        publishFailed(issue)
    }

    private fun clearStartupRetryHold() {
        startupRetryAfterMs = null
        startupFailureCount = 0
        quietRecoveryAttempts = 0
    }

    private fun startupFailureIssue(error: Exception, stage: LSPStartupStage): LSPConnectionIssue {
        val busy = error as? DaemonWorkspaceBusyException
            ?: return LSPConnectionIssue(LSPConnectionIssueCode.ENGINE_START_FAILED, stage = stage)
        return LSPConnectionIssue(
            LSPConnectionIssueCode.WORKSPACE_BUSY,
            holderPid = busy.conflict.holderPid,
            holderHttpPort = busy.conflict.holderHttpPort,
        )
    }

    private fun automaticProvisioningRefusedIssue(): LSPConnectionIssue {
        val stage = if (binaryResolutionFailure != null) LSPStartupStage.ENGINE_RESOLUTION else LSPStartupStage.DAEMON_START
        return LSPConnectionIssue(LSPConnectionIssueCode.ENGINE_START_FAILED, stage = stage)
    }

    private fun logIfBlockingOperationOnEdt(operation: String) {
        if (ApplicationManager.getApplication().isDispatchThread) {
            logger.error("LSP blocking operation '$operation' called on EDT")
        }
    }

    open fun browserUrlOrNull(): URI? {
        val base = baseUrlOrNull() ?: return null
        val configuredHost = InferenceGlobalContext.browserHost.trim()
        val host = if (configuredHost.isNotEmpty() && configuredHost != "0.0.0.0") {
            configuredHost
        } else {
            base.host ?: "127.0.0.1"
        }
        return browserUrl(base, host, attachedProject?.daemon?.authToken)
    }

    /** The daemon's id of this project, as in its `/p/{id}/` address, or null while not attached. */
    open fun daemonProjectId(): String? = attachedProject?.projectId

    open fun embeddedBrowserUrlOrNull(): URI? {
        if (!backendReady()) return null
        val base = baseUrlOrNull() ?: return null
        return browserUrl(base, base.host ?: "127.0.0.1", attachedProject?.daemon?.authToken)
    }

    private fun browserUrl(base: URI, host: String, authToken: String?): URI {
        val scheme = base.scheme?.takeIf { it.isNotBlank() } ?: "http"
        val path = base.rawPath?.takeIf { it.isNotEmpty() } ?: "/"
        val token = authToken?.trim()?.takeIf { it.isNotEmpty() }
        val query = token?.let {
            "?daemon_token=${URLEncoder.encode(it, StandardCharsets.UTF_8).replace("+", "%20")}"
        }.orEmpty()
        return URI("$scheme://$host:${base.port}$path$query")
    }

    private fun shouldAbortLifecycleWork(): Boolean {
        return isDisposed || project.isDisposed
    }

    private fun retrySuppressedByBinaryResolutionFailure(nowMs: Long = clockMs()): Boolean {
        val failure = binaryResolutionFailure ?: return false
        if (nowMs >= failure.retryAfterMs) return false
        logger.debug("Suppressing binary resolution retry until ${failure.retryAfterMs}; failedAt=${failure.failedAtMs}: ${failure.message}")
        setBackendConnectionStatus(LSPBackendConnectionStatus.FAILED)
        return true
    }

    private fun recordBinaryResolutionFailure(message: String) {
        val nowMs = clockMs()
        val delayMs = retryBackoffMs
        binaryResolutionFailure = BinaryResolutionFailure(message, nowMs, nowMs + delayMs)
        retryBackoffMs = (retryBackoffMs * 2).coerceAtMost(30_000L)
        scheduleStartupRetry(delayMs)
        publishFailed(LSPConnectionIssue(LSPConnectionIssueCode.ENGINE_START_FAILED, stage = LSPStartupStage.ENGINE_RESOLUTION))
    }

    /** One-shot retry of a failed attach at the end of its hold; there is no periodic health loop. */
    protected open fun scheduleStartupRetry(delayMs: Long) {
        if (isDisposed || project.isDisposed) return
        val task = try {
            lifecycleScheduler.schedule({
                if (!shouldAbortLifecycleWork()) ensureStartedAsync("startup-retry")
            }, delayMs.coerceAtLeast(0), TimeUnit.MILLISECONDS)
        } catch (_: RejectedExecutionException) {
            return
        }
        startupRetry.getAndSet(task)?.cancel(false)
    }

    private fun clearBinaryResolutionFailure() {
        binaryResolutionFailure = null
    }

    private fun requestLifecycleWork(reason: String, restart: Boolean) {
        try {
            if (isDisposed || project.isDisposed) {
                logger.info("Skipping lifecycle work for disposed LSPProcessHolder or project")
                return
            }

            if (restart) {
                clearBinaryResolutionFailure()
                recoveryAttempted.set(false)
                invalidateDaemonIdentity()
                setBackendConnectionStatus(LSPBackendConnectionStatus.CONNECTING)
            } else if (retrySuppressedByBinaryResolutionFailure() || startupRetryHeld()) {
                return
            }
            lifecycleStartRequested.set(true)
            if (restart) {
                lifecycleRestartRequested.set(true)
            }
            lifecycleReason.set(reason)
            scheduleLifecycleWorkerIfNeeded()
        } catch (e: RejectedExecutionException) {
            if (e.message?.contains("Already shutdown") == true) {
                logger.info("Ignoring RejectedExecutionException during lifecycle scheduling: ${e.message}")
            } else {
                throw e
            }
        }
    }

    private fun scheduleLifecycleWorkerIfNeeded() {
        if (!lifecycleWorkerRunning.compareAndSet(false, true)) return

        try {
            lifecycleScheduler.submit {
                runLifecycleWorker()
            }
        } catch (e: RejectedExecutionException) {
            lifecycleWorkerRunning.set(false)
            if (e.message?.contains("Already shutdown") == true) {
                logger.info("Ignoring RejectedExecutionException during lifecycle startup: ${e.message}")
            } else {
                throw e
            }
        }
    }

    private fun runLifecycleWorker() {
        try {
            while (!isDisposed && !project.isDisposed) {
                lifecycleRecovery.getAndSet(null)?.let { (generation, attachment) -> recoverWorkerNow(generation, attachment) }
                val shouldRestart = lifecycleRestartRequested.getAndSet(false)
                val shouldStart = lifecycleStartRequested.getAndSet(false)
                if (!shouldRestart && !shouldStart) {
                    if (lifecycleRecovery.get() != null) continue
                    break
                }

                val reason = lifecycleReason.getAndSet("coalesced")
                logger.debug("Lifecycle worker run: restart=$shouldRestart start=$shouldStart reason=$reason")
                if (shouldRestart) {
                    applySettingsChangeBlocking(reason)
                } else {
                    ensureStartedBlocking(reason)
                }
            }
        } catch (e: Exception) {
            logger.warn("Exception during lifecycle worker: ${e.message}")
        } finally {
            lifecycleWorkerRunning.set(false)
            if (!isDisposed && !project.isDisposed &&
                (lifecycleStartRequested.get() || lifecycleRestartRequested.get() || lifecycleRecovery.get() != null)
            ) {
                scheduleLifecycleWorkerIfNeeded()
            }
        }
    }

    private fun applySettingsChangeBlocking(reason: String) {
        if (shouldAbortLifecycleWork()) {
            logger.info("Skipping settings change for disposed LSPProcessHolder or project")
            return
        }

        initialize()
        logger.info("Applying LSP settings change: $reason")
        customizationCache = null

        synchronized(processStartLock) {
            runStartProcess(explicit = true)
        }
    }

    protected open fun ensureStartedBlocking(reason: String) {
        if (shouldAbortLifecycleWork()) {
            logger.info("Skipping ensure-started for disposed LSPProcessHolder or project")
            return
        }
        if (retrySuppressedByBinaryResolutionFailure() || startupRetryHeld()) return

        initialize()
        logger.debug("Ensuring LSP is attached through daemon: $reason")

        synchronized(processStartLock) {
            if (startupRetryHeld()) return
            if (!isWorking || attachedProject == null || lastConfig == null) {
                startProcess()
            }
        }
    }

    open fun ensureStartedAsync(reason: String = "external-request") {
        requestLifecycleWork(reason, restart = false)
    }

    fun hasPendingLifecycleWork(): Boolean {
        return lifecycleStartRequested.get() || lifecycleRestartRequested.get() || lifecycleRecovery.get() != null || lifecycleWorkerRunning.get()
    }

    fun ensureStartedIfNeeded(reason: String = "external-request") {
        val app = ApplicationManager.getApplication()
        if (app.isDispatchThread) {
            ensureStartedAsync(reason)
        } else {
            ensureStartedBlocking(reason)
        }
    }

    init {
        messageBus.connect(this)
            .subscribe(InferenceGlobalContextChangedNotifier.TOPIC, object : InferenceGlobalContextChangedNotifier {
                override fun userInferenceUriChanged(newUrl: String?) {
                    settingsChanged("inference-uri-changed")
                }

                override fun refactBinaryPathChanged(newPath: String?) {
                    resetBinaryResolution()
                    settingsChanged("refact-binary-path-changed")
                }

                override fun astFlagChanged(newValue: Boolean) {
                    settingsChanged("ast-flag-changed")
                }

                override fun astFileLimitChanged(newValue: Int) {
                    settingsChanged("ast-file-limit-changed")
                }

                override fun codegraphFlagChanged(newValue: Boolean) {
                    settingsChanged("codegraph-flag-changed")
                }

                override fun codegraphFileLimitChanged(newValue: Int) {
                    settingsChanged("codegraph-file-limit-changed")
                }

                override fun xDebugLSPPortChanged(newPort: Int?) {
                    settingsChanged("daemon-port-changed")
                }

                override fun insecureSSLChanged(newValue: Boolean) {
                    settingsChanged("insecure-ssl-changed")
                }

                override fun experimentalLspFlagEnabledChanged(newValue: Boolean) {
                    settingsChanged("experimental-flag-changed")
                }

                override fun httpHostChanged(newValue: String) {
                    settingsChanged("http-host-changed")
                }
            })

        Runtime.getRuntime().addShutdownHook(exitThread)
    }

    open fun settingsChanged(reason: String = "settings-changed") {
        resetBinaryResolutionFailureForSettingsChange()
        requestLifecycleWork(reason, restart = true)
    }

    open var capabilities: LSPCapabilities = LSPCapabilities()
        set(newValue) {
            if (newValue == field) return
            field = newValue
            if (!project.isDisposed) {
                project.messageBus.syncPublisher(LSPProcessHolderChangedNotifier.TOPIC).capabilitiesChanged(field)
            }
        }

    private fun currentConfig(): LSPConfig {
        return LSPConfig(
            ast = InferenceGlobalContext.astIsEnabled,
            astFileLimit = InferenceGlobalContext.astFileLimit,
            codegraph = InferenceGlobalContext.codegraphIsEnabled,
            codegraphFileLimit = InferenceGlobalContext.codegraphFileLimit,
            insecureSSL = InferenceGlobalContext.insecureSSL,
            experimental = InferenceGlobalContext.experimentalLspFlagEnabled,
            httpHost = InferenceGlobalContext.httpHost.trim().ifEmpty { "0.0.0.0" },
        )
    }

    open fun startProcess() {
        runStartProcess(explicit = false)
    }

    private fun runStartProcess(explicit: Boolean) {
        logIfBlockingOperationOnEdt("startProcess")
        val startedAt = System.currentTimeMillis()
        if (shouldAbortLifecycleWork()) return
        val newConfig = currentConfig()
        if (retrySuppressedByBinaryResolutionFailure()) return
        val generation = daemonIdentityGeneration.get()
        val configuredPort = InferenceGlobalContext.xDebugLSPPort

        if (newConfig.sameRuntimeSettings(lastConfig) && attachedProject != null && isWorking &&
            configuredPort == attachedConfiguredPort
        ) {
            attachedIdentityGeneration = generation
            setBackendConnectionStatus(LSPBackendConnectionStatus.READY)
            attachedProject?.let { attachBus(generation, it) }
            return
        }

        startupInProgress = true
        var stage = LSPStartupStage.DAEMON_START
        try {
            if (explicit) connectionIssue = null
            capabilities = LSPCapabilities()
            closeAttachedProject()
            if (!newConfig.isValid) {
                terminate(LSPBackendConnectionStatus.FAILED)
                recordStartupFailure(LSPConnectionIssue(LSPConnectionIssueCode.ENGINE_START_FAILED))
                return
            }
            lastConfig = newConfig
            terminate(LSPBackendConnectionStatus.STARTING, preserveConfig = true, preserveBusy = !explicit)
            // The daemon validates the submitted spelling before resolving its operational root.
            val root = project.basePath
            if (root == null) {
                logger.warn("LSP daemon attach project root is null")
                recordStartupFailure(LSPConnectionIssue(LSPConnectionIssueCode.WORKSPACE_REQUIRED))
                return
            }
            val firstAttempt = initialProvisioningPending.getAndSet(false)
            val allowProvisioning = explicit || firstAttempt
            val resolutionOwner = attachedProject
            val compatibleDaemonStatus = compatibleDaemonStatusOrNull(generation)
            if (!versionOwnerIsCurrent(generation, resolutionOwner)) return
            val daemonStatus = if (compatibleDaemonStatus == null) {
                if (!allowProvisioning) {
                    logger.info("No compatible running daemon; automatic recovery does not download or replace the shared runtime")
                    recordStartupFailure(automaticProvisioningRefusedIssue())
                    return
                }
                val bin = resolveBinaryPathForDaemon {
                    if (versionOwnerIsCurrent(generation, resolutionOwner)) {
                        setBackendConnectionStatus(LSPBackendConnectionStatus.INSTALLING, preserveBusy = !explicit)
                    }
                } ?: run {
                    if (!versionOwnerIsCurrent(generation, resolutionOwner)) return
                    recordBinaryResolutionFailure(binaryResolutionFailureMessage())
                    return
                }
                if (!versionOwnerIsCurrent(generation, resolutionOwner)) return
                val resolutionAttachment = attachedProject
                val selectedVersion = selectedBinaryVersion(bin)
                if (!versionOwnerIsCurrent(generation, resolutionAttachment)) return
                versions.updateAndGet { it.copy(selected = RuntimeVersionObservation(
                    version = runtimeVersionString(selectedVersion), source = "local",
                )) }
                clearBinaryResolutionFailure()
                logger.debug("LSP daemon spawn/upgrade $bin ${newConfig.toSafeLogString()}")
                daemonClient.ensureDaemon(bin, selectedVersion ?: requiredDaemonVersion())
            } else {
                clearBinaryResolutionFailure()
                compatibleSharedBinaryPathOrNull(requiredDaemonVersion())?.let(::registerSharedBinaryPathForTerminal)
                logger.debug("LSP daemon attach existing pid=${compatibleDaemonStatus.pid} version=${compatibleDaemonStatus.version} ${newConfig.toSafeLogString()}")
                compatibleDaemonStatus
            }
            if (!versionOwnerIsCurrent(generation, resolutionOwner)) return
            observeDaemon(daemonStatus)
            rememberDaemonPort(daemonStatus, generation)
            stage = LSPStartupStage.PROJECT_OPEN
            val openedProject = daemonClient.openProject(root, newConfig, daemonStatus)
            if (!versionOwnerIsCurrent(generation, resolutionOwner)) {
                discardStaleAttachment(openedProject)
                return
            }
            stage = LSPStartupStage.LSP_ATTACH
            stopEventBus()
            prepareWorkerVersionIdentity(openedProject)
            attachedProject = openedProject
            attachedIdentityGeneration = generation
            attachedConfiguredPort = configuredPort
            isWorking = true
            if (attachedProject !== openedProject || !isWorking) return
            if (identityIsStale(generation)) {
                discardStaleAttachment(openedProject)
                return
            }
            if (shouldAbortLifecycleWork()) {
                closeAttachedProject()
                terminate()
                return
            }
            initializeAttachedProject()
            if (identityIsStale(generation)) {
                discardStaleAttachment(openedProject)
                return
            }
            if (attachedProject !== openedProject || !isWorking) return
            setBackendConnectionStatus(LSPBackendConnectionStatus.READY)
            attachBus(generation, openedProject)
            clearBinaryResolutionFailure()
            clearStartupRetryHold()
            resetRetryBackoff()
            logger.info("LSP daemon attach finished in ${System.currentTimeMillis() - startedAt}ms (working=$isWorking)")
        } catch (e: Exception) {
            logger.warn("LSP daemon attach failed: ${e.message}", e)
            if (identityIsStale(generation)) {
                discardStaleInstalledAttachment(generation)
                return
            }
            clearAttachedProjectState(preserveConfig = true, detach = true)
            recordStartupFailure(startupFailureIssue(e, stage), e)
        } finally {
            startupInProgress = false
        }
    }

    private fun compatibleDaemonStatusOrNull(generation: Long): DaemonStatus? {
        val attachment = attachedProject
        val status = runCatching { daemonClient.status() }
            .onFailure { logger.debug("LSP daemon status probe failed: ${it.message}") }
            .getOrNull()
            ?: return null
        if (!versionOwnerIsCurrent(generation, attachment)) return null
        observeDaemon(status)
        rememberDaemonPort(status, generation)
        val requiredVersion = requiredDaemonVersion()
        if (versionIsOlder(status.version, requiredVersion)) {
            logger.info("LSP daemon version ${status.version} is older than plugin $requiredVersion")
            return null
        }
        val expectedExecutableSha256 = if (shouldVerifyDaemonExecutableHash(status, requiredVersion)) {
            localBinaryExecutableSha256OrNull(requiredVersion)
        } else {
            null
        }
        if (!versionOwnerIsCurrent(generation, attachment)) return null
        if (!daemonStatusMatchesExpected(status, requiredVersion, expectedExecutableSha256)) {
            logger.info(
                "LSP daemon version ${status.version} runs executable ${status.executableSha256} " +
                    "but the local binary is $expectedExecutableSha256; forcing daemon upgrade",
            )
            return null
        }
        return status
    }

    protected open fun localBinaryExecutableSha256OrNull(requiredVersion: String): String? {
        val localBinary = localBinaryPathOrNull(requiredVersion) ?: return null
        return RefactBinaryHashCache.sha256OrNull(java.nio.file.Path.of(localBinary))
    }

    protected open fun localBinaryPathOrNull(requiredVersion: String): String? {
        return runCatching {
            RefactBinaryResolver.resolveLocalOrNull(
                RefactBinaryResolverOptions(
                    explicitPath = InferenceGlobalContext.refactBinaryPath,
                    bundledDir = getThisPlugin()?.pluginPath,
                    minVersion = requiredVersion,
                    pinnedVersion = requiredVersion,
                    cacheDir = BIN_CACHE_DIR,
                ),
            )
        }.getOrNull()
    }

    protected open fun compatibleSharedBinaryPathOrNull(requiredVersion: String): String? {
        return runCatching {
            RefactBinaryResolver.resolveCompatibleSharedOrNull(
                RefactBinaryResolverOptions(
                    minVersion = requiredVersion,
                    pinnedVersion = requiredVersion,
                    cacheDir = BIN_CACHE_DIR,
                ),
            )?.path
        }.getOrNull()
    }

    protected open fun registerSharedBinaryPathForTerminal(resolvedPath: String) {
        registerSharedBinaryPathIfCanonical(resolvedPath)
    }

    protected open fun requiredDaemonVersion(): String {
        return RESOLVED_ENGINE_VERSION ?: Resources.version
    }

    private fun prepareWorkerVersionIdentity(openedProject: DaemonProject) {
        val identity = openedProject.projectId to openedProject.baseUrl
        if (workerVersionIdentity != null && workerVersionIdentity != identity) {
            versions.updateAndGet { it.copy(worker = null) }
        }
        workerVersionIdentity = identity
    }

    protected open fun initializeAttachedProject() {
        lspProjectInitialize(this, project)
    }

    /** The latest customization the engine published on the bus, waiting (bounded) for the first one. */
    open fun fetchCustomization(): JsonObject? {
        logIfBlockingOperationOnEdt("fetchCustomization")
        customizationCache?.let { return it }
        if (baseUrlOrNull() == null) {
            ensureStartedIfNeeded("fetch-customization")
        }
        return awaitCustomization()
    }

    fun getCachedCustomization(): JsonObject? {
        return customizationCache
    }

    private fun awaitCustomization(): JsonObject? {
        val waiter = CompletableFuture<JsonObject>()
        customizationWaiters.add(waiter)
        try {
            customizationCache?.let { return it }
            return waiter.get(CUSTOMIZATION_WAIT_MS, TimeUnit.MILLISECONDS)
        } catch (_: TimeoutException) {
            return null
        } catch (_: java.util.concurrent.ExecutionException) {
            return null
        } catch (_: InterruptedException) {
            Thread.currentThread().interrupt()
            return null
        } finally {
            customizationWaiters.remove(waiter)
        }
    }

    fun wakeWorkerForRetry(reason: String): Boolean {
        if (startupRetryHeld()) return false
        val root = project.basePath ?: run {
            clearAttachedProjectState(preserveConfig = true, detach = false)
            recordStartupFailure(LSPConnectionIssue(LSPConnectionIssueCode.WORKSPACE_REQUIRED))
            return false
        }
        val config = lastConfig ?: currentConfig()
        if (!config.isValid) {
            clearAttachedProjectState(preserveConfig = false, detach = false)
            recordStartupFailure(LSPConnectionIssue(LSPConnectionIssueCode.ENGINE_START_FAILED))
            return false
        }
        if (retrySuppressedByBinaryResolutionFailure()) return false
        val generation = daemonIdentityGeneration.get()
        val configuredPort = InferenceGlobalContext.xDebugLSPPort
        var stage = LSPStartupStage.DAEMON_START
        val wakeOwner = attachedProject
        return try {
            logger.debug("LSP daemon wake retry: $reason")
            setBackendConnectionStatus(LSPBackendConnectionStatus.STARTING, preserveBusy = true)
            val compatibleDaemonStatus = compatibleDaemonStatusOrNull(generation)
            if (!versionOwnerIsCurrent(generation, wakeOwner)) return false
            val daemonStatus = compatibleDaemonStatus ?: run {
                logger.info("LSP wake retry found no compatible running daemon; not provisioning automatically")
                clearAttachedProjectState(preserveConfig = true, detach = false)
                recordStartupFailure(automaticProvisioningRefusedIssue())
                return false
            }
            compatibleSharedBinaryPathOrNull(requiredDaemonVersion())?.let(::registerSharedBinaryPathForTerminal)
            rememberDaemonPort(daemonStatus, generation)
            if (!versionOwnerIsCurrent(generation, wakeOwner)) return false
            stage = LSPStartupStage.PROJECT_OPEN
            val openedProject = daemonClient.openProject(root, config, daemonStatus)
            if (!versionOwnerIsCurrent(generation, wakeOwner)) {
                discardStaleAttachment(openedProject)
                return false
            }
            stopEventBus()
            prepareWorkerVersionIdentity(openedProject)
            attachedProject = openedProject
            attachedIdentityGeneration = generation
            attachedConfiguredPort = configuredPort
            stage = LSPStartupStage.LSP_ATTACH
            lastConfig = config
            isWorking = true
            if (attachedProject !== openedProject || !isWorking) return false
            if (identityIsStale(generation)) {
                discardStaleAttachment(openedProject)
                return false
            }
            initializeAttachedProject()
            if (identityIsStale(generation)) {
                discardStaleAttachment(openedProject)
                return false
            }
            if (attachedProject !== openedProject || !isWorking) return false
            setBackendConnectionStatus(LSPBackendConnectionStatus.READY)
            attachBus(generation, openedProject)
            clearBinaryResolutionFailure()
            clearStartupRetryHold()
            resetRetryBackoff()
            true
        } catch (e: Exception) {
            logger.warn("LSP wake retry failed: ${e.message}")
            if (identityIsStale(generation)) {
                discardStaleInstalledAttachment(generation)
                return false
            }
            clearAttachedProjectState(preserveConfig = true, detach = true)
            recordStartupFailure(startupFailureIssue(e, stage), e)
            false
        }
    }

    /** Explicit Refresh: a targeted resync of the indexing projection; nothing is requested from the index. */
    internal fun refreshIndexingStatus(report: (IndexingRefreshResult) -> Unit): (() -> Unit)? {
        if (shouldAbortLifecycleWork()) return null
        val cancelled = AtomicBoolean(false)
        val generation = busGeneration
        val attachment = busAttachment
        val deliver = { result: IndexingRefreshResult ->
            runOnUiThread {
                val superseded = busGeneration != generation || busAttachment !== attachment
                if (!cancelled.get() && !superseded) report(result)
            }
        }
        if (!busStarted.get() || !backendReady()) {
            deliver(IndexingRefreshResult.UNAVAILABLE)
            return { cancelled.set(true) }
        }
        nativeState.refreshIndexing(deliver)
        return { cancelled.set(true) }
    }

    /** The project's single event-bus feed; its state arrives asynchronously and never gates readiness. */
    private fun attachBus(generation: Long, attachment: DaemonProject) {
        if (busAttachment === attachment && busGeneration == generation && bus.status() != com.smallcloud.refactai.eventbus.BusState.FAILED &&
            bus.status() != com.smallcloud.refactai.eventbus.BusState.IDLE
        ) return
        busGeneration = generation
        busAttachment = attachment
        busStarted.set(true)
        nativeState
        bus.attach(BusEndpoint.project(attachment.baseUrl, attachment.daemon.authToken))
    }

    private fun stopEventBus() {
        if (!busStarted.get()) return
        busGeneration = -1L
        busAttachment = null
        customizationCache = null
        bus.detach()
        nativeState.detached()
    }

    /** Opens one embedded page's view of the project bus; the page never opens a feed of its own. */
    fun openBusView(post: (String) -> Boolean, name: String = "webview"): ViewRelay {
        nativeState
        return ViewRelay(bus, post, { logger.debug(it) }, name)
    }

    fun addNotificationListener(parent: Disposable, listener: (BusNotification) -> Unit) {
        notificationListeners.add(listener)
        Disposer.register(parent, Disposable { notificationListeners.remove(listener) })
    }

    /** One automatic recovery per failure episode: a feed that never came up after it stays visibly failed. */
    private fun recoverUnhealthyWorker(generation: Long, attachment: DaemonProject?) {
        if (!recoveryAttempted.compareAndSet(false, true)) {
            if (versionOwnerIsCurrent(generation, attachment)) {
                logger.warn("Attached worker is still unhealthy after a recovery; not restarting it again")
                publishFailed(LSPConnectionIssue(LSPConnectionIssueCode.ENGINE_START_FAILED, stage = LSPStartupStage.HEALTH_CHECK))
            }
            return
        }
        lifecycleRecovery.set(generation to attachment)
        scheduleLifecycleWorkerIfNeeded()
    }

    /** Runs on the lifecycle worker, so it is serialized with every other attach and restart. */
    private fun recoverWorkerNow(generation: Long, attachment: DaemonProject?) {
        if (!versionOwnerIsCurrent(generation, attachment)) return
        logger.warn("Attached worker is unhealthy; restarting")
        clearAttachedProjectState(preserveConfig = true, detach = true)
        quietRecoveryAttempts = RECOVERY_QUIET_ATTEMPTS
        setBackendConnectionStatus(LSPBackendConnectionStatus.CONNECTING)
        lifecycleReason.set("event-bus-worker-unhealthy")
        lifecycleStartRequested.set(true)
    }

    /** Liveness is the bus connection itself: a lost feed retries on its own, an abandoned one restarts the worker. */
    private inner class BusWatcher : BusLifecycle {
        override fun connected(hello: ControlRecord.Hello) {
            if (versionOwnerIsCurrent(busGeneration, busAttachment)) recoveryAttempted.set(false)
        }

        override fun lost(event: BusLost) {
            if (!versionOwnerIsCurrent(busGeneration, busAttachment)) return
            logger.info("Event bus connection lost: ${event.reason}")
            versions.updateAndGet { it.lastObserved() }
            nativeState.connectionLost()
        }

        override fun failed(failure: BusFailure) {
            val generation = busGeneration
            val attachment = busAttachment
            if (!versionOwnerIsCurrent(generation, attachment)) return
            logger.warn("Event bus failed: ${failure.kind} ${failure.detail}")
            nativeState.connectionLost()
            if (failure.authorityClosing) {
                publishFailed(LSPConnectionIssue(LSPConnectionIssueCode.ENGINE_START_FAILED, stage = LSPStartupStage.HEALTH_CHECK))
            } else {
                recoverUnhealthyWorker(generation, attachment)
            }
        }
    }

    private inner class NativeSink : NativeBusState.Sink {
        private fun current() = versionOwnerIsCurrent(busGeneration, busAttachment)

        override fun identity(value: EngineIdentity?) {
            if (value == null || !current()) return
            val info = JsonObject().also { it.addProperty("version", value.version) }.toString()
            buildInfo = info
            versions.updateAndGet { it.copy(worker = workerVersionObservation(info)) }
            logger.info("LSP engine identity $info")
        }

        override fun health(value: WorkerHealth?) {
            if (value?.state == WorkerState.OFFLINE && current()) recoverUnhealthyWorker(busGeneration, busAttachment)
        }

        override fun indexing(value: IndexingClientState?) {
            if (value != null && !current()) return
            indexingStatus = value
            if (!isDisposed && !project.isDisposed) {
                project.messageBus.syncPublisher(LSPProcessHolderChangedNotifier.TOPIC).indexingStatusChanged(value)
            }
        }

        override fun caps(value: LSPCapabilities?) {
            if (value != null && !current()) return
            capabilities = value ?: LSPCapabilities()
        }

        override fun customization(value: JsonObject?) {
            if (value == null) {
                customizationCache = null
                return
            }
            if (!current()) return
            customizationCache = value
            customizationWaiters.forEach { it.complete(value) }
        }

        override fun notification(event: BusNotification) {
            if (!current()) return
            notificationListeners.forEach { listener ->
                try {
                    listener(event)
                } catch (e: Exception) {
                    logger.warn("Bus notification listener failed: ${e.message}")
                }
            }
        }
    }

    private fun closeAttachedProject() {
        stopEventBus()
        val projectToClose = attachedProject ?: return
        try {
            daemonClient.detachProject(projectToClose)
        } catch (e: Exception) {
            logger.warn("LSP daemon project close failed: ${e.message}")
        }
    }

    private fun clearAttachedProjectState(preserveConfig: Boolean, detach: Boolean) {
        if (detach) {
            closeAttachedProject()
        }
        isWorking = false
        attachedProject = null
        if (!preserveConfig) {
            lastConfig = null
        }
    }

    protected open fun clockMs(): Long {
        return TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - monotonicOriginNanos)
    }

    protected open fun resolveBinaryPathForDaemon(onDownloadStart: () -> Unit): String? {
        return binaryPathForDaemon(getThisPlugin()?.pluginPath, onDownloadStart)
    }

    protected open fun selectedBinaryVersion(path: String): String? = runCatching {
        RefactBinaryResolver.resolveLocalDetailedOrNull(RefactBinaryResolverOptions(
            explicitPath = path,
            minVersion = Resources.version,
            pinnedVersion = Resources.version,
            cacheDir = BIN_CACHE_DIR,
        ))?.version
    }.getOrNull()

    protected open fun binaryResolutionFailureMessage(): String {
        return lastBinaryResolutionErrorMessage()
    }

    private fun resetRetryBackoff() {
        retryBackoffMs = 1_000L
    }

    protected fun resetBinaryResolutionFailureForSettingsChange() {
        clearBinaryResolutionFailure()
        clearStartupRetryHold()
        retryBackoffMs = 1_000L
    }

    private fun terminate(
        newStatus: LSPBackendConnectionStatus = LSPBackendConnectionStatus.CONNECTING,
        preserveConfig: Boolean = false,
        preserveBusy: Boolean = false,
    ) {
        if (!isDisposed) {
            logIfBlockingOperationOnEdt("terminate")
        }
        setBackendConnectionStatus(newStatus, preserveBusy)
        clearAttachedProjectState(preserveConfig = preserveConfig, detach = false)
    }

    override fun dispose() {
        isDisposed = true

        try {
            closeAttachedProject()
            terminate()
            startupRetry.getAndSet(null)?.cancel(false)
            if (busStarted.get()) {
                nativeState.dispose()
                bus.dispose()
            }
            (createdBusExecutor as? ExecutorService)?.shutdown()
            lifecycleScheduler.shutdown()
            Runtime.getRuntime().removeShutdownHook(exitThread)
        } catch (e: Exception) {
            logger.warn("Exception during LSPProcessHolder disposal: ${e.message}")
        }
    }

    open val url: URI
        get() {
            val base = baseUrlOrNull() ?: return URI("")
            return base
        }

    open fun baseUrlOrNull(): URI? {
        if (!isWorking) return null
        return attachedProject?.baseUrl
    }

    fun attempingToReach(): String {
        val port = InferenceGlobalContext.xDebugLSPPort ?: DEFAULT_REFACT_DAEMON_PORT
        return "Refact daemon on port $port"
    }

    companion object {
        @Volatile
        var BIN_PATH: String? = null
        @Volatile
        private var LAST_BINARY_RESOLUTION_ERROR: String? = null
        @Volatile
        var RESOLVED_ENGINE_VERSION: String? = null
            private set
        private val WARNED_ENGINE_FALLBACKS: MutableSet<String> = java.util.concurrent.ConcurrentHashMap.newKeySet()
        private var BIN_CACHE_DIR: Path = Path.of(PathManager.getSystemPath(), "refactai", "bin")

        @JvmStatic
        fun getInstance(project: Project): LSPProcessHolder = project.service()

        var buildInfo: String = ""
        private val initialized = AtomicBoolean(false)
        private val logger = Logger.getInstance("LSPProcessHolder")

        fun setBinaryCacheDirForTest(path: Path) {
            BIN_CACHE_DIR = path
            initialized.set(false)
            BIN_PATH = null
            RESOLVED_ENGINE_VERSION = null
            LAST_BINARY_RESOLUTION_ERROR = null
        }

        fun resetBinaryResolution() {
            initialized.set(false)
            BIN_PATH = null
            RESOLVED_ENGINE_VERSION = null
            LAST_BINARY_RESOLUTION_ERROR = null
        }

        fun lastBinaryResolutionErrorMessage(): String {
            return LAST_BINARY_RESOLUTION_ERROR
                ?: "Failed to download the Refact engine (version ${Resources.version}) from GitHub releases. " +
                    "Check network/proxy settings or set refactai.binaryPath to a compatible refact executable."
        }

        @Synchronized
        fun binaryPathForDaemon(bundledDir: Path? = null, onDownloadStart: () -> Unit = {}): String? {
            if (ApplicationManager.getApplication().isUnitTestMode && BIN_PATH != null) {
                return BIN_PATH
            }
            BIN_PATH?.let { return it }
            val resolved = try {
                RefactBinaryResolver.resolveDetailed(
                    RefactBinaryResolverOptions(
                        explicitPath = InferenceGlobalContext.refactBinaryPath,
                        bundledDir = bundledDir,
                        minVersion = Resources.version,
                        pinnedVersion = Resources.version,
                        cacheDir = BIN_CACHE_DIR,
                        onDownloadStart = onDownloadStart,
                        onFallbackVersion = { pinned, chosen -> warnAboutEngineVersionFallback(pinned, chosen) },
                    )
                )
            } catch (e: Exception) {
                val message = "Failed to download the Refact engine (version ${Resources.version}) from GitHub releases, " +
                    "and no published engine release could be used instead. " +
                    "Check network/proxy settings or set refactai.binaryPath to a compatible refact executable. ${e.message}"
                LAST_BINARY_RESOLUTION_ERROR = message
                emitError(message)
                logger.warn("LSP binary resolution failed: ${e.message}", e)
                return null
            }
            BIN_PATH = resolved.path
            RESOLVED_ENGINE_VERSION = resolved.version
            LAST_BINARY_RESOLUTION_ERROR = null
            logger.warn(
                "LSP initialize BIN_PATH=$BIN_PATH engineVersion=${resolved.version}" +
                    (resolved.fallbackFromVersion?.let { " fallbackFrom=v$it" } ?: "")
            )
            registerSharedBinaryPathIfCanonical(resolved.path)
            return resolved.path
        }

        /**
         * The `refact` that other programs may keep a reference to, or null when there is none.
         * Prefers the shared install: the plugin's own folder is replaced on every plugin update.
         */
        @Synchronized
        fun binaryPathForEditors(download: Boolean): Path? {
            if (BIN_PATH?.let { Files.notExists(Path.of(it)) } == true) resetBinaryResolution()
            val pluginDir = getThisPlugin()?.pluginPath
            val options = RefactBinaryResolverOptions(
                explicitPath = InferenceGlobalContext.refactBinaryPath,
                bundledDir = pluginDir,
                minVersion = Resources.version,
                pinnedVersion = Resources.version,
                cacheDir = BIN_CACHE_DIR,
            )
            val resolved = when {
                BIN_PATH != null -> BIN_PATH
                download -> binaryPathForDaemon(pluginDir)
                else -> try {
                    RefactBinaryResolver.resolveLocalOrNull(options)
                } catch (e: IOException) {
                    logger.warn("Cannot use the installed Refact: ${e.message}")
                    null
                }
            } ?: return null
            return preferSharedBinary(Path.of(resolved), pluginDir) {
                RefactBinaryResolver.resolveCompatibleSharedOrNull(options)?.path?.let(Path::of)
            }
        }

        /**
         * Registers `<home>/.refact/bin` on the user's PATH, but only when [resolvedPath] is exactly
         * the canonical shared binary location. Bundled/explicit/PATH binaries are never registered.
         * Registration is best-effort: outcomes are logged but never surfaced as IDE notifications and
         * never fail binary resolution.
         */
        private fun registerSharedBinaryPathIfCanonical(resolvedPath: String) {
            try {
                val homeProp = System.getProperty("user.home") ?: return
                val home = Path.of(homeProp)
                val osName = System.getProperty("os.name")
                val canonical = sharedRefactBinaryPath(home, osName).toString()
                val resolvedNormalized = runCatching {
                    Path.of(resolvedPath).toAbsolutePath().normalize().toString()
                }.getOrDefault(resolvedPath)
                val isWindows = osName.lowercase().contains("win")
                val matches = if (isWindows) {
                    resolvedNormalized.equals(canonical, ignoreCase = true)
                } else {
                    resolvedNormalized == canonical
                }
                if (!matches) {
                    logger.info("Skipping PATH registration; resolved binary is not the shared install")
                    return
                }
                AppExecutorUtil.getAppExecutorService().execute {
                    when (val result = RefactPathRegistrar.register(home, osName)) {
                        is RegistrationResult.Changed -> logger.info("Refact PATH registration: ${result.detail}")
                        is RegistrationResult.Unchanged -> logger.info("Refact PATH registration: ${result.detail}")
                        is RegistrationResult.Skipped -> logger.info("Refact PATH registration skipped: ${result.detail}")
                        is RegistrationResult.Warning -> logger.warn("Refact PATH registration: ${result.message}")
                    }
                }
            } catch (e: Exception) {
                logger.warn("Refact PATH registration failed unexpectedly: ${e.message}")
            }
        }

        private fun warnAboutEngineVersionFallback(pinned: String, chosen: String) {
            if (!WARNED_ENGINE_FALLBACKS.add("$pinned->$chosen")) return
            val message = "Refact engine v$pinned is not published on GitHub releases; " +
                "using the latest published engine v$chosen instead."
            logger.warn(message)
            runCatching { emitWarning(message) }
        }

        @Synchronized
        fun initialize() {
            if (!initialized.compareAndSet(false, true)) return
            logger.info("LSP initialize")
        }

        fun cleanup() {
        }

    }
}
