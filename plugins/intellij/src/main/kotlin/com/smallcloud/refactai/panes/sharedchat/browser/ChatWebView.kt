package com.smallcloud.refactai.panes.sharedchat.browser

import com.google.gson.Gson
import com.google.gson.JsonObject
import com.google.gson.JsonPrimitive
import com.intellij.ide.BrowserUtil
import com.intellij.openapi.Disposable
import com.intellij.openapi.actionSystem.DataContext
import com.intellij.openapi.application.ApplicationManager
import com.intellij.openapi.application.ModalityState
import com.intellij.openapi.diagnostic.Logger
import com.intellij.openapi.fileChooser.FileChooser
import com.intellij.openapi.fileChooser.FileChooserDescriptor
import com.intellij.openapi.fileEditor.FileEditorManager
import com.intellij.openapi.keymap.Keymap
import com.intellij.openapi.keymap.KeymapManager
import com.intellij.openapi.keymap.KeymapUtil
import com.intellij.openapi.project.Project
import com.intellij.openapi.util.SystemInfo
import com.intellij.openapi.util.registry.Registry
import com.intellij.ui.jcef.JBCefBrowser
import com.intellij.ui.jcef.JBCefBrowserBase
import com.intellij.ui.jcef.JBCefClient
import com.intellij.ui.jcef.JBCefJSQuery
import com.smallcloud.refactai.eventbus.BUS_ATTACHMENT_MESSAGE
import com.smallcloud.refactai.eventbus.BusProtocolException
import com.smallcloud.refactai.eventbus.ViewRelay
import com.smallcloud.refactai.eventbus.parseStrictJson
import com.smallcloud.refactai.eventbus.isBusRequest
import com.smallcloud.refactai.lsp.LSPBackendConnectionStatus
import com.smallcloud.refactai.lsp.LSPConnectionIssue
import com.smallcloud.refactai.lsp.LSPProcessHolder
import com.smallcloud.refactai.modes.ModeProvider
import com.smallcloud.refactai.panes.sharedchat.Editor
import com.smallcloud.refactai.panes.sharedchat.Events
import com.intellij.ide.ui.LafManager
import com.intellij.util.ui.UIUtil
import com.smallcloud.refactai.utils.CefLifecycleManager
import com.smallcloud.refactai.utils.JSQueryManager
import com.smallcloud.refactai.utils.AsyncMessageHandler
import com.smallcloud.refactai.utils.OSRRenderer
import com.smallcloud.refactai.utils.visibleOsrFps
import com.smallcloud.refactai.utils.JavaScriptExecutor
import com.smallcloud.refactai.utils.JavaScriptTemplate
import com.intellij.ide.util.PropertiesComponent
import com.intellij.ui.jcef.JBCefApp
import org.cef.CefApp
import org.cef.CefSettings
import org.cef.browser.CefBrowser
import org.cef.browser.CefFrame
import org.cef.browser.CefMessageRouter
import org.cef.callback.CefQueryCallback
import org.cef.handler.*
import org.cef.network.CefRequest
import java.awt.event.FocusAdapter
import java.awt.event.FocusEvent
import java.net.URI
import java.util.*
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicLong
import java.util.concurrent.atomic.AtomicReference
import javax.swing.JComponent
import javax.swing.Timer


fun getActionKeybinding(actionId: String): String {
    val keymapManager = KeymapManager.getInstance()
    val shortcuts = keymapManager.activeKeymap.getShortcuts(actionId)
    return if (shortcuts.isNotEmpty()) KeymapUtil.getShortcutText(shortcuts[0]) else ""
}

internal const val REFACT_BOOTSTRAP_URL = "http://refactai/index.html"
private const val DAEMON_RELAY_HINT = "refact_ide_bus=1"
private const val BUS_DOCUMENT_QUERY = "refactIntellijEventBusQueryV1"
private const val DAEMON_RELAY_BOOTSTRAP_QUERY = "refactIntellijBusBootstrapV1"
private val daemonProjectDocumentPath = Regex("^/p/([A-Za-z0-9_-]+)/$")

internal enum class ChatStartupMode {
    BOOTSTRAP,
    DAEMON_GUI,
}

private const val OSR_FRAME_RATE_REGISTRY_KEY = "ide.browser.jcef.osr.framerate"
private const val DEFAULT_OSR_FRAME_RATE = 120

internal fun canonicalizeDaemonGuiUrl(rawUrl: String?): String? {
    if (rawUrl.isNullOrBlank()) return null
    val uri = runCatching { java.net.URI(rawUrl.trim()) }.getOrNull() ?: return null
    if (uri.rawUserInfo != null || uri.rawFragment != null) return null

    val scheme = uri.scheme?.lowercase() ?: return null
    if (scheme != "http" && scheme != "https") return null

    val host = uri.host?.lowercase() ?: return null
    val isLoopbackHost = host == "127.0.0.1" || host == "localhost" || host == "[::1]" || host == "::1"
    if (!isLoopbackHost) return null

    val port = uri.port
    if (port <= 0) return null

    val path = uri.rawPath ?: return null
    val segments = path.split("/").filter { it.isNotEmpty() }
    if (segments.size != 2 || segments[0] != "p" || segments[1].isEmpty()) return null

    val normalizedPath = if (path.endsWith("/")) path else "$path/"
    val query = uri.rawQuery?.takeIf { it.isNotEmpty() }
    val canonicalHost = if (host == "::1" || host == "[::1]") "[::1]" else host

    val base = "$scheme://$canonicalHost:$port$normalizedPath"
    return if (query != null) "$base?$query" else base
}

internal fun isDaemonGuiUrl(rawUrl: String?): Boolean = canonicalizeDaemonGuiUrl(rawUrl) != null

private fun daemonGuiDocumentUrl(rawUrl: String?): String? = canonicalizeDaemonGuiUrl(rawUrl?.substringBefore('#'))

internal fun selectChatStartupMode(documentUrl: String?): ChatStartupMode {
    return if (daemonGuiDocumentUrl(documentUrl) != null) ChatStartupMode.DAEMON_GUI else ChatStartupMode.BOOTSTRAP
}

internal const val BOOTSTRAP_DEFERRAL_MS = 5_000L

internal enum class StartupPage { DAEMON_GUI, HOLD, BOOTSTRAP }

/** While a clean attach is in flight the bundled page is held back, so the daemon GUI can be the only boot. */
internal fun startupPageFor(
    daemonGuiUrl: String?,
    status: LSPBackendConnectionStatus?,
    issue: LSPConnectionIssue?,
): StartupPage = when {
    canonicalizeDaemonGuiUrl(daemonGuiUrl) != null -> StartupPage.DAEMON_GUI
    issue == null && (status == LSPBackendConnectionStatus.CONNECTING || status == LSPBackendConnectionStatus.STARTING) -> StartupPage.HOLD
    else -> StartupPage.BOOTSTRAP
}

/** The daemon rejected the project GUI document (stale project or token); it can never boot, so the bundled page takes over. */
internal fun isRejectedDaemonGuiDocument(documentUrl: String?, httpStatusCode: Int): Boolean =
    httpStatusCode in 400..499 && selectChatStartupMode(documentUrl) == ChatStartupMode.DAEMON_GUI

internal fun shouldNavigateToDaemonGui(currentUrl: String?, targetDaemonGuiUrl: String?): Boolean {
    val canonicalTarget = canonicalizeDaemonGuiUrl(targetDaemonGuiUrl) ?: return false
    val canonicalCurrent = daemonGuiDocumentUrl(currentUrl)
    return daemonGuiIdentity(canonicalCurrent) != daemonGuiIdentity(canonicalTarget)
}

private fun daemonGuiIdentity(canonicalUrl: String?): String? {
    val uri = canonicalUrl?.let { runCatching { java.net.URI(it) }.getOrNull() } ?: return null
    return java.net.URI(uri.scheme, null, uri.host, uri.port, uri.path, null, null).toString()
}

/** An aborted navigation to the pending daemon GUI is retried once per target until a daemon GUI page loads. */
internal fun shouldRetryAbortedDaemonGui(pending: String?, failedUrl: String?, alreadyRetried: String?): Boolean {
    if (pending == null || pending == alreadyRetried) return false
    val failed = daemonGuiIdentity(daemonGuiDocumentUrl(failedUrl)) ?: return false
    return failed == daemonGuiIdentity(pending)
}

internal fun daemonRelayNavigationUrl(canonicalUrl: String): String =
    canonicalUrl + (if ('?' in canonicalUrl) "&" else "?") + DAEMON_RELAY_HINT

internal fun daemonRelayBootstrapProject(
    isMain: Boolean,
    documentUrl: String?,
    attachedProjectUrl: String?,
    request: String,
    trusted: Boolean = false,
): String? {
    if (!isMain || request != "project") return null
    val docUrl = documentUrl?.substringBefore('#') ?: return null
    val document = canonicalizeDaemonGuiUrl(docUrl) ?: return null
    if (!trusted) {
        val approved = canonicalizeDaemonGuiUrl(attachedProjectUrl)?.let(::URI) ?: return null
        val uri = URI(document)
        if (uri.scheme != approved.scheme || uri.rawAuthority != approved.rawAuthority || uri.rawPath != approved.rawPath) {
            return null
        }
    }
    return daemonProjectDocumentPath.matchEntire(URI(docUrl).rawPath)?.groupValues?.get(1)
}

internal const val JCEF_UNRESPONSIVE_PONG_TIMEOUT_MS = 20_000L
internal const val JCEF_HEALTHY_PONG_WINDOW_MS = 10_000L
internal const val JCEF_HEALTH_CHECK_INTERVAL_MS = 10_000

internal fun isJcefRendererUnresponsive(nowMs: Long, lastPongAtMs: Long): Boolean {
    return nowMs - lastPongAtMs > JCEF_UNRESPONSIVE_PONG_TIMEOUT_MS
}

internal fun hasRecentJcefPong(nowMs: Long, lastPongAtMs: Long): Boolean {
    return nowMs - lastPongAtMs < JCEF_HEALTHY_PONG_WINDOW_MS
}

internal fun hasTimedOutOutstandingPing(
    nowMs: Long,
    lastPingSentAtMs: Long,
    pingInFlight: Boolean,
): Boolean {
    return pingInFlight && nowMs - lastPingSentAtMs > JCEF_UNRESPONSIVE_PONG_TIMEOUT_MS
}

internal const val BUS_PAGE_OUTBOX_LIMIT_CHARS = 32L * 1024 * 1024
internal const val BUS_PAGE_BATCH_LIMIT_CHARS = 2L * 1024 * 1024

internal enum class BusQueryOutcome { ACKNOWLEDGED, PENDING, ANSWERED, REJECTED }

internal fun completeBusQuery(outcome: BusQueryOutcome, success: (String) -> Unit, failure: (Int, String) -> Unit) {
    when (outcome) {
        BusQueryOutcome.ACKNOWLEDGED -> success("")
        BusQueryOutcome.PENDING, BusQueryOutcome.ANSWERED -> Unit
        BusQueryOutcome.REJECTED -> failure(1, "Unsupported event-bus document or query")
    }
}

/** Scheme, authority and path of a page; same-document route, hash and query changes keep it. */
internal fun busDocumentIdentity(url: String?): String? {
    val uri = url?.let { runCatching { URI(it.trim()) }.getOrNull() } ?: return null
    val scheme = uri.scheme?.lowercase() ?: return null
    val authority = uri.rawAuthority?.lowercase() ?: return null
    return "$scheme://$authority${uri.rawPath.orEmpty()}"
}

internal class ChatBusPageBridge(
    private val open: ((String) -> Boolean) -> ViewRelay,
    private val outboxLimitChars: Long = BUS_PAGE_OUTBOX_LIMIT_CHARS,
    private val batchLimitChars: Long = BUS_PAGE_BATCH_LIMIT_CHARS,
) {
    private class Waiter(val queryId: Long, val approved: () -> Boolean, val respond: (String) -> Unit)

    private var relay: ViewRelay? = null
    private var waiter: Waiter? = null
    private var listening = false
    private var trustedDocument: String? = null
    private val outbox = ArrayDeque<String>()
    private var outboxChars = 0L
    @Volatile private var generation = 0L
    private var documentFrame: String? = null
    private var disposed = false

    @Synchronized
    fun navigate(frame: String): Long? {
        if (disposed) return null
        val page = ++generation
        documentFrame = frame
        stopListening()
        relay?.dispose()
        relay = openRelay(page)
        return page
    }

    fun currentGeneration(): Long = generation

    /** Trusts a document the IDE chose itself; while detached it may only bootstrap and hear attachment notices. */
    @Synchronized
    fun trust(url: String?) {
        if (disposed) return
        busDocumentIdentity(url)?.let { trustedDocument = it }
    }

    @Synchronized
    fun isTrusted(url: String?): Boolean = !disposed && busDocumentIdentity(url)?.let { it == trustedDocument } == true

    @Synchronized
    fun handleQuery(
        frame: String,
        queryId: Long,
        request: String,
        document: String?,
        approved: () -> Boolean,
        respond: (String) -> Unit,
    ): BusQueryOutcome {
        if (disposed || documentFrame != frame || request.length >= 64 * 1024) return BusQueryOutcome.REJECTED
        val envelope = try { parseStrictJson(request) as? JsonObject } catch (_: BusProtocolException) { null }
            ?: return BusQueryOutcome.REJECTED
        if (envelope.get("viewGeneration") != JsonPrimitive(generation.toString())) return BusQueryOutcome.REJECTED
        val approvedNow = approved()
        if (envelope.get("type") == JsonPrimitive("listen")) {
            if (waiter != null) return BusQueryOutcome.REJECTED
            val identity = busDocumentIdentity(document)
            if (!approvedNow && (identity == null || identity != trustedDocument)) return BusQueryOutcome.REJECTED
            if (approvedNow) trustedDocument = identity
            listening = true
            val listener = Waiter(queryId, approved, respond)
            if (outbox.isNotEmpty()) {
                answer(listener)
                return BusQueryOutcome.ANSWERED
            }
            waiter = listener
            return BusQueryOutcome.PENDING
        }
        if (!approvedNow || !listening) return BusQueryOutcome.REJECTED
        return if (relay?.handleMessage(request) == true) BusQueryOutcome.ACKNOWLEDGED else BusQueryOutcome.REJECTED
    }

    @Synchronized
    fun cancelQuery(queryId: Long) {
        if (waiter?.queryId != queryId) return
        stopListening()
        relay?.dispose()
        relay = if (disposed) null else openRelay(generation)
    }

    @Synchronized
    private fun deliver(page: Long, message: String): Boolean {
        if (disposed || page != generation || !listening) return false
        if (outboxChars + message.length > outboxLimitChars) {
            outbox.clear()
            outboxChars = 0
            relay?.dispose()
            relay = openRelay(page)
            return false
        }
        outbox.addLast(message)
        outboxChars += message.length
        val pending = waiter ?: return true
        waiter = null
        answer(pending)
        return true
    }

    private fun answer(listener: Waiter) {
        val batch = drain()
        try {
            val deliverable = if (listener.approved()) batch else batch.filter(::isBusAttachmentMessage)
            listener.respond(busBatchJson(deliverable))
        } catch (_: Exception) {
            for (index in batch.indices.reversed()) outbox.addFirst(batch[index])
            outboxChars += batch.sumOf { it.length.toLong() }
        }
    }

    private fun openRelay(page: Long): ViewRelay = open { message -> deliver(page, message) }

    private fun drain(): List<String> {
        val batch = ArrayList<String>()
        var bytes = 0L
        while (outbox.isNotEmpty()) {
            val next = outbox.first()
            if (batch.isNotEmpty() && bytes + next.length > batchLimitChars) break
            outbox.removeFirst()
            bytes += next.length
            batch.add(next)
        }
        outboxChars -= bytes
        return batch
    }

    private fun stopListening() {
        waiter = null
        listening = false
        outbox.clear()
        outboxChars = 0
    }

    @Synchronized
    fun dispose() {
        disposed = true
        ++generation
        stopListening()
        trustedDocument = null
        relay?.dispose()
        relay = null
    }
}

internal fun busBatchJson(batch: List<String>): String = batch.joinToString(",", "[", "]")

internal fun isBusAttachmentMessage(message: String): Boolean =
    message.startsWith("{\"type\":\"$BUS_ATTACHMENT_MESSAGE\",")

internal fun buildBusDocumentScript(generation: Long, query: String = BUS_DOCUMENT_QUERY) = """
    if (window === window.top && !window.refactIntellijEventBusV1) {
        (function() {
            const call = window.$query;
            if (typeof call !== 'function') return;
            const viewGeneration = '$generation';
            const request = function(message) {
                return JSON.stringify(Object.assign({}, message, {viewGeneration: viewGeneration}));
            };
            let receiver;
            let listening = false;
            let retryDelay = 0;
            let retryTimer;
            const retry = function() {
                listening = false;
                if (!receiver || retryTimer !== undefined) return;
                retryDelay = Math.min(retryDelay ? retryDelay * 2 : 250, 5000);
                retryTimer = setTimeout(function() { retryTimer = undefined; arm(); }, retryDelay);
            };
            const listen = function() {
                call({request: request({type: 'listen'}), persistent: false,
                    onSuccess: function(raw) {
                        let batch = null;
                        try { batch = JSON.parse(raw); } catch (_) {}
                        if (!Array.isArray(batch)) { retry(); return; }
                        retryDelay = 0;
                        listen();
                        for (let i = 0; i < batch.length; i++) {
                            try { if (receiver) receiver(batch[i]); } catch (_) {}
                        }
                    },
                    onFailure: function() { retry(); }});
            };
            const arm = function() {
                if (listening || !receiver) return;
                listening = true;
                listen();
            };
            window.refactIntellijEventBusV1 = Object.freeze({
                subscribe: function(receive) {
                    receiver = receive;
                    arm();
                    return function() { if (receiver === receive) receiver = undefined; };
                },
                send: function(message) {
                    arm();
                    call({request: request(message), persistent: false, onSuccess: function() {}, onFailure: function() {}});
                }
            });
        })();
    }
""".trimIndent()

internal fun buildChatBridgeScript(injectMessage: (String) -> String, injectLink: (String) -> String): String {
    return """
        if (!window.__REFACT_MESSAGE_LISTENER__) {
            window.__REFACT_MESSAGE_LISTENER__ = true;
            const forwardToIntellij = function(message) {
                try {
                    let messageData;
                    if (typeof message === 'string') {
                        messageData = message;
                        try { message = JSON.parse(message); } catch (_) {}
                    }
                    if (message && typeof message.type === 'string' && message.type.indexOf('eventBus/') === 0) return;
                    if (messageData === undefined) {
                        messageData = JSON.stringify(message);
                    }
                    ${injectMessage("messageData")};
                } catch (e) {
                    console.error('Error posting message:', e);
                }
            };
            window.postIntellijMessage = forwardToIntellij;
            window.ideMessageHandler = forwardToIntellij;
            window.ideLinkHandler = function(href) {
                ${injectLink("href")};
            };
            window.addEventListener('message', function(event) {
                const message = event.data;
                if (event.source === window && message && typeof message === 'object' && typeof message.type === 'string') {
                    forwardToIntellij(message);
                }
            }, true);
            window.dispatchEvent(new Event('refact:intellij-bridge-ready'));
        }
    """.trimIndent()
}

class ChatWebView(
    val editor: Editor,
    initialDaemonGuiUrl: String? = null,
    deferBootstrapMs: Long? = null,
    val messageHandler: (event: Events.FromChat) -> Unit,
) : Disposable {
    private val logger = Logger.getInstance(ChatWebView::class.java)

    // 0=not loaded, 1=page loaded, 2=setup in progress, 3=React ready
    private val initializationState = AtomicInteger(0)
    private val browserHealthy = AtomicBoolean(true)
    private val disposing = AtomicBoolean(false)
    private var healthCheckTimer: Timer? = null
    private var setupDelayTimer: Timer? = null
    private var setupTimeoutTimer: Timer? = null
    // lastPingSentAt: updated when a health ping is queued for the renderer
    // lastPongAt:     updated when the JS→Kotlin pong callback fires
    private val lastPingSentAt = AtomicLong(System.currentTimeMillis())
    private val lastPongAt = AtomicLong(System.currentTimeMillis())
    private val pingInFlight = AtomicBoolean(false)
    private val firstPage = FirstPageHold { url ->
        initializationState.set(0)
        jbcefBrowser.loadURL(url)
    }
    private var bootstrapFallbackTimer: Timer? = null
    private val busBridge = ChatBusPageBridge(open = { post -> LSPProcessHolder.getInstance(editor.project).openBusView(post) })
    private lateinit var pingQuery: JBCefJSQuery
    private lateinit var readyQuery: JBCefJSQuery

    companion object {
        private val schemeHandlerRegistered = AtomicBoolean(false)
        private val companionLogger = Logger.getInstance(ChatWebView::class.java)

        private const val JS_QUERY_POOL_SIZE = 512
        private const val PREF_KEY_RENDERING_MODE = "refact.jcef.rendering.mode"
        private const val PREF_KEY_CRASH_COUNT = "refact.jcef.crash.count"
        private const val PREF_KEY_LAST_CRASH_TIME = "refact.jcef.last.crash.time"
        private const val CRASH_THRESHOLD = 3
        private const val CRASH_WINDOW_MS = 3600000L

        private val lastInitError = AtomicReference<String?>(null)
        private val sessionCrashCount = AtomicInteger(0)
        private val osrFallbackTriggered = AtomicBoolean(false)

        fun isSupported(): Boolean = com.smallcloud.refactai.utils.JcefSupport.isAvailable()

        fun getLastInitError(): String? = lastInitError.get()
        fun clearLastInitError() = lastInitError.set(null)

        fun reportCrash(): Boolean {
            val props = PropertiesComponent.getInstance()
            val now = System.currentTimeMillis()

            val lastCrashTime = props.getLong(PREF_KEY_LAST_CRASH_TIME, 0L)
            if (now - lastCrashTime > CRASH_WINDOW_MS) {
                props.setValue(PREF_KEY_CRASH_COUNT, "0")
            }

            val crashCount = props.getInt(PREF_KEY_CRASH_COUNT, 0) + 1
            props.setValue(PREF_KEY_CRASH_COUNT, crashCount.toString())
            props.setValue(PREF_KEY_LAST_CRASH_TIME, now.toString())
            sessionCrashCount.incrementAndGet()

            companionLogger.warn("JCEF crash detected (session: ${sessionCrashCount.get()}, total: $crashCount)")

            if (crashCount >= CRASH_THRESHOLD && !osrFallbackTriggered.get()) {
                companionLogger.warn("Crash threshold exceeded ($crashCount >= $CRASH_THRESHOLD), switching to OSR mode")
                props.setValue(PREF_KEY_RENDERING_MODE, "osr")
                osrFallbackTriggered.set(true)
                return true
            }

            return false
        }

        fun reportStable() {
            val props = PropertiesComponent.getInstance()
            val crashCount = props.getInt(PREF_KEY_CRASH_COUNT, 0)
            if (crashCount > 0) {
                props.setValue(PREF_KEY_CRASH_COUNT, (crashCount - 1).coerceAtLeast(0).toString())
            }
        }

        fun resetRenderingPreferences() {
            val props = PropertiesComponent.getInstance()
            props.setValue(PREF_KEY_RENDERING_MODE, "auto")
            props.setValue(PREF_KEY_CRASH_COUNT, "0")
            sessionCrashCount.set(0)
            osrFallbackTriggered.set(false)
            companionLogger.info("Rendering preferences reset to auto")
        }

        fun isOsrFallbackTriggered(): Boolean = osrFallbackTriggered.get()

        fun getRenderingModePreference(): String {
            return PropertiesComponent.getInstance().getValue(PREF_KEY_RENDERING_MODE, "auto")
        }

        private fun registerSchemeHandlerOnce() {
            if (!schemeHandlerRegistered.compareAndSet(false, true)) return
            try {
                CefApp.getInstance().registerSchemeHandlerFactory("http", "refactai", RequestHandlerFactory())
                companionLogger.info("Registered scheme handler for http://refactai/")
            } catch (e: Exception) {
                companionLogger.warn("Failed to register scheme handler", e)
                schemeHandlerRegistered.set(false)
            }
        }

        fun determineRenderingMode(): Boolean {
            if (System.getProperty("refact.jcef.force-osr") == "true" ||
                System.getenv("REFACT_FORCE_OSR") == "1") {
                companionLogger.info("OSR forced via system property/env")
                return true
            }
            if (System.getProperty("refact.jcef.force-native") == "true" ||
                System.getenv("REFACT_FORCE_NATIVE") == "1") {
                companionLogger.info("Native rendering forced via system property/env")
                return false
            }

            val savedMode = PropertiesComponent.getInstance().getValue(PREF_KEY_RENDERING_MODE, "auto")
            if (savedMode == "osr") {
                companionLogger.info("Using OSR mode (saved preference)")
                return true
            }
            if (savedMode == "native") {
                companionLogger.info("Using native mode (saved preference)")
                return false
            }

            if (SystemInfo.isWindows || SystemInfo.isMac) {
                companionLogger.info("Using native rendering on Windows/Mac (auto)")
                return false
            }

            companionLogger.info("Using OSR mode (Linux default)")
            return true
        }
    }

    private lateinit var jsQueryManager: JSQueryManager
    private lateinit var asyncMessageHandler: AsyncMessageHandler<Events.FromChat>
    private lateinit var jsExecutor: JavaScriptExecutor
    private var osrRenderer: OSRRenderer? = null

    private lateinit var mainQuery: JBCefJSQuery
    private lateinit var linkQuery: JBCefJSQuery
    private var daemonRelayBootstrapRouter: CefMessageRouter? = null
    private var busDocumentRouter: CefMessageRouter? = null

    private lateinit var cefBrowser: CefBrowser
    private lateinit var jbcefBrowser: JBCefBrowser
    private lateinit var component: JComponent
    private val useOffscreenRendering: Boolean = determineRenderingMode()
    private lateinit var postMessageTemplate: JavaScriptTemplate
    private val syntheticResizeInFlight = AtomicBoolean(false)
    private val currentLoadedUrl = AtomicReference<String>(REFACT_BOOTSTRAP_URL)
    private val pendingDaemonGuiUrl = AtomicReference<String?>(null)
    private val abortedDaemonGuiUrl = AtomicReference<String?>(null)
    private val retriedDaemonGuiUrl = AtomicReference<String?>(null)
    private val pendingDaemonDiagnostics = AtomicBoolean(false)
    private val bootstrapDaemonDiagnostics = AtomicBoolean(false)
    private val daemonGuiMode = AtomicBoolean(false)

    private fun dispatchCefVisibilitySignals() {
        if (!::cefBrowser.isInitialized || !::component.isInitialized) return

        runCatching {
            cefBrowser.setWindowVisibility(component.isShowing)
        }
        runCatching {
            cefBrowser.notifyScreenInfoChanged()
        }

        val width = component.width
        val height = component.height
        if (width > 1 && height > 1) {
            runCatching {
                cefBrowser.wasResized(width, height)
            }
        }
    }

    private fun nudgeComponentSize() {
        if (!::component.isInitialized) return
        if (!syntheticResizeInFlight.compareAndSet(false, true)) return

        ApplicationManager.getApplication().invokeLater {
            try {
                if (disposing.get() || !::component.isInitialized) return@invokeLater

                val width = component.width
                val height = component.height
                if (width <= 1 || height <= 1) return@invokeLater

                component.setSize(width + 1, height)
                component.revalidate()
                component.repaint()
                dispatchCefVisibilitySignals()

                ApplicationManager.getApplication().invokeLater {
                    try {
                        if (disposing.get() || !::component.isInitialized) return@invokeLater

                        component.setSize(width, height)
                        component.revalidate()
                        component.repaint()
                        dispatchCefVisibilitySignals()
                    } finally {
                        syntheticResizeInFlight.set(false)
                    }
                }
            } catch (_: Exception) {
                syntheticResizeInFlight.set(false)
            }
        }
    }

    fun setStyle() {
        try {
            val lafManager = LafManager.getInstance()
            val theme = lafManager?.currentUIThemeLookAndFeel
            val isDarkMode = theme?.isDark ?: false

            val mode = if (isDarkMode) "dark" else "light"
            val bodyClass = if (isDarkMode) "vscode-dark" else "vscode-light"

            val backgroundColour = UIUtil.getPanelBackground()
            val red = backgroundColour.red
            val green = backgroundColour.green
            val blue = backgroundColour.blue

            logger.info("Setting style: bodyClass=$bodyClass, mode=$mode")

            jsExecutor.executeAsync(
                """
                document.body.style.setProperty("background-color", "rgb($red, $green, $blue)");
                document.body.className = "$bodyClass $mode";
                """.trimIndent(),
                "set-style"
            )
        } catch (e: Exception) {
            logger.warn("Error setting style: ${e.message}", e)
        }
    }

    fun showFileChooserDialog(project: Project?, title: String?, filters: Vector<String>): String {
        val filePath: AtomicReference<String> = AtomicReference("")
        val action = Runnable {
            var fileChooserDescriptor =
                FileChooserDescriptor(true, false, false, false, false, false)
            fileChooserDescriptor.title = if (title.isNullOrEmpty() || title.isBlank()) "Choose File" else title
            fileChooserDescriptor =
                fileChooserDescriptor.withFileFilter { file -> filters.any { filter -> file.name.endsWith(filter) } }
            val file = FileChooser.chooseFile(fileChooserDescriptor, project, null)
            if (file != null) {
                filePath.set(file.canonicalPath)
            }
        }
        val app = ApplicationManager.getApplication()
        if (app.isDispatchThread) {
            action.run()
        } else {
            app.invokeAndWait(action)
        }
        return filePath.get()
    }

    init {
        logger.info("Initializing ChatWebView: OSR=$useOffscreenRendering, platform=${SystemInfo.OS_NAME}, " +
                "JBCefSupported=${JBCefApp.isSupported()}")

        try {
            clearLastInitError()

            logger.info("Creating JBCefBrowser with OSR=$useOffscreenRendering")
            jbcefBrowser = JBCefBrowser.createBuilder()
                .setEnableOpenDevToolsMenuItem(true)
                .setOffScreenRendering(useOffscreenRendering)
                .build()

            cefBrowser = jbcefBrowser.cefBrowser
            CefLifecycleManager.registerBrowser(cefBrowser)
            logger.info("JBCefBrowser created successfully, cefBrowser=${cefBrowser.javaClass.simpleName}")

            jbcefBrowser.jbCefClient.setProperty(JBCefClient.Properties.JS_QUERY_POOL_SIZE, JS_QUERY_POOL_SIZE)

            jsQueryManager = JSQueryManager(jbcefBrowser)
            asyncMessageHandler = AsyncMessageHandler(Events::parse, messageHandler)
            jsExecutor = JavaScriptExecutor(jbcefBrowser, timeoutMs = 5000L, poolSize = 3)
            postMessageTemplate = jsExecutor.createTemplate("window.postMessage(%s, '*');")

            component = setupPlatformSpecificFeatures()
            setupJavaScriptQueries()
            // CEF binds this query at V8 context creation, before any document script runs.
            setupDaemonRelayBootstrap()
            runCatching { setupBusDocumentRouter() }.onFailure { logger.warn("Could not register event-bus document query", it) }
            setupLoadHandler()
            registerSchemeHandlerOnce()
            jbcefBrowser.createImmediately()
            val initialDaemonGui = canonicalizeDaemonGuiUrl(initialDaemonGuiUrl)?.takeIf { pendingDaemonGuiUrl.compareAndSet(null, it) }
            initialDaemonGui?.let(busBridge::trust)
            when {
                initialDaemonGui != null -> requestPage(daemonRelayNavigationUrl(initialDaemonGui))
                deferBootstrapMs != null -> deferBootstrap(deferBootstrapMs)
                else -> requestPage(REFACT_BOOTSTRAP_URL)
            }

            logger.info("ChatWebView initialization completed successfully")

        } catch (e: Exception) {
            val errorMsg = buildJcefErrorMessage(e)
            lastInitError.set(errorMsg)
            logger.error("Failed to initialize ChatWebView: $errorMsg", e)
            dispose()
            throw e
        }
    }

    private fun buildJcefErrorMessage(e: Exception): String {
        val cause = e.cause?.message ?: e.message ?: "Unknown error"
        return when {
            cause.contains("GPU", ignoreCase = true) ||
            cause.contains("SIGSEGV", ignoreCase = true) ||
            cause.contains("crash", ignoreCase = true) ->
                "JCEF browser crashed (GPU/rendering issue). " +
                "Try adding -Drefact.jcef.linux-osr=true to VM options, or " +
                "-Djcef.disable-gpu=true"

            cause.contains("disposed", ignoreCase = true) ->
                "Browser was disposed unexpectedly. Please restart the IDE."

            cause.contains("not supported", ignoreCase = true) ->
                "JCEF is not supported on this platform. " +
                "The Refact panel requires a JetBrains Runtime with JCEF support."

            else -> "JCEF initialization failed: $cause"
        }
    }

    private fun setupPlatformSpecificFeatures(): JComponent {
        val resultComponent = if (useOffscreenRendering) {
            osrRenderer = OSRRenderer(targetFps = visibleOsrFps(Registry.intValue(OSR_FRAME_RATE_REGISTRY_KEY, DEFAULT_OSR_FRAME_RATE))) { fps ->
                runCatching { cefBrowser.setWindowlessFrameRate(fps) }
                    .onFailure { logger.warn("Could not set OSR frame rate to $fps", it) }
            }
            val browserComponent = jbcefBrowser.component
            osrRenderer!!.attach(browserComponent)
            browserComponent
        } else {
            setupNativeRenderingFeatures()
            jbcefBrowser.component
        }

        setupCommonBrowserFeatures(resultComponent)
        return resultComponent
    }

    private fun setupNativeRenderingFeatures() {
        val onTabHandler: CefKeyboardHandler = object : CefKeyboardHandlerAdapter() {
            override fun onKeyEvent(browser: CefBrowser?, event: CefKeyboardHandler.CefKeyEvent?): Boolean {
                val wasTabPressed = event?.type == CefKeyboardHandler.CefKeyEvent.EventType.KEYEVENT_KEYUP &&
                                   event.modifiers == 0 && event.character == '\t'
                val currentEditor = FileEditorManager.getInstance(editor.project).selectedTextEditor
                val diffProvider = currentEditor?.let { ModeProvider.findModeProvider(it) }

                if (wasTabPressed && currentEditor != null && diffProvider?.isDiffMode() == true) {
                    ApplicationManager.getApplication().invokeLater {
                        diffProvider.onTabPressed(currentEditor, null, DataContext.EMPTY_CONTEXT)
                    }
                    return false
                }
                return super.onKeyEvent(browser, event)
            }
        }

        jbcefBrowser.jbCefClient.addKeyboardHandler(onTabHandler, cefBrowser)
    }

    private fun setupCommonBrowserFeatures(browserComponent: JComponent) {
        if (System.getenv("REFACT_DEBUG") != "1") {
            jbcefBrowser.setProperty(JBCefBrowserBase.Properties.NO_CONTEXT_MENU, true)
        }

        jbcefBrowser.jbCefClient.addDisplayHandler(object : CefDisplayHandlerAdapter() {
            override fun onAddressChange(browser: CefBrowser?, frame: CefFrame?, url: String?) {
                if (frame != null && !frame.isMain) return
                val loadedUrl = url ?: return
                currentLoadedUrl.set(loadedUrl)
                daemonGuiMode.set(selectChatStartupMode(loadedUrl) == ChatStartupMode.DAEMON_GUI)
                val pending = pendingDaemonGuiUrl.get()
                if (daemonGuiMode.get() && pending != null &&
                    daemonGuiIdentity(daemonGuiDocumentUrl(loadedUrl)) == daemonGuiIdentity(pending) &&
                    pendingDaemonGuiUrl.compareAndSet(pending, null)
                ) {
                    retriedDaemonGuiUrl.set(null)
                }
            }

            override fun onConsoleMessage(
                browser: CefBrowser?,
                level: CefSettings.LogSeverity?,
                message: String?,
                source: String?,
                line: Int
            ): Boolean {
                if (System.getenv("REFACT_DEBUG") == "1" || logger.isDebugEnabled) {
                    val levelStr = when (level) {
                        CefSettings.LogSeverity.LOGSEVERITY_ERROR, CefSettings.LogSeverity.LOGSEVERITY_FATAL -> "ERROR"
                        CefSettings.LogSeverity.LOGSEVERITY_WARNING -> "WARNING"
                        else -> "DEBUG"
                    }
                    logger.debug("BROWSER_CONSOLE[$levelStr]: $message ($source:$line)")
                }
                return super.onConsoleMessage(browser, level, message, source, line)
            }

            override fun onCursorChange(browser: CefBrowser?, cursorType: Int): Boolean {
                return super.onCursorChange(browser, cursorType)
            }
        }, cefBrowser)

        if (SystemInfo.isLinux) {
            jbcefBrowser.jbCefClient.addDialogHandler({ _, _, title, _, filters, callback ->
                val filePath = showFileChooserDialog(
                    editor.project,
                    title,
                    filters
                )
                if (filePath.isNotEmpty()) {
                    callback.Continue(Vector(listOf(filePath)))
                } else {
                    callback.Cancel()
                }
                true
            }, cefBrowser)
        }

        setupRenderProcessHandler()
        setupFocusRecovery(browserComponent)
        setupHealthCheck()
    }

    private fun setupRenderProcessHandler() {
        jbcefBrowser.jbCefClient.addRequestHandler(object : CefRequestHandlerAdapter() {
            override fun onRenderProcessTerminated(
                browser: CefBrowser?,
                status: CefRequestHandler.TerminationStatus?
            ) {
                if (disposing.get()) return
                logger.warn("Render process terminated: $status")
                browserHealthy.set(false)
                stableRunCount.set(0)

                val shouldSwitch = reportCrash()
                ApplicationManager.getApplication().invokeLater {
                    if (disposing.get() || jbcefBrowser.isDisposed) return@invokeLater
                    if (shouldSwitch && modeSwitchCallback != null) {
                        logger.warn("Render crash triggered mode switch")
                        recoveryInProgress.set(false)
                        modeSwitchCallback?.invoke()
                    } else if (recoveryInProgress.compareAndSet(false, true)) {
                        logger.info("Reloading browser after render process crash")
                        initializationState.set(0)
                        resetHealthTracking()
                        recoveryAttempts.set(0)
                        jbcefBrowser.cefBrowser.reload()
                        // recoveryInProgress is cleared by onLoadingStateChange
                    } else {
                        logger.info("Render process terminated but recovery already in progress")
                    }
                }
            }
        }, cefBrowser)
    }

    private fun setupFocusRecovery(browserComponent: JComponent) {
        browserComponent.addFocusListener(object : FocusAdapter() {
            override fun focusGained(e: FocusEvent?) {
                checkBrowserHealth()
            }
        })
    }

    private val unhealthyCount = AtomicInteger(0)
    private val maxUnhealthyBeforeRecovery = 3
    private val recoveryAttempts = AtomicInteger(0)
    private val maxRecoveryAttempts = 2
    private val stableRunCount = AtomicInteger(0)
    private val stableThreshold = 10
    private val recoveryInProgress = AtomicBoolean(false)
    private var modeSwitchCallback: (() -> Unit)? = null

    fun setModeSwitchCallback(callback: () -> Unit) {
        modeSwitchCallback = callback
    }

    private fun resetHealthTracking(now: Long = System.currentTimeMillis()) {
        lastPingSentAt.set(now)
        lastPongAt.set(now)
        pingInFlight.set(false)
        browserHealthy.set(true)
        unhealthyCount.set(0)
        stableRunCount.set(0)
    }

    private fun markRendererResponsive(now: Long = System.currentTimeMillis()) {
        lastPongAt.set(now)
        pingInFlight.set(false)
        browserHealthy.set(true)
        unhealthyCount.set(0)
        recoveryAttempts.set(0)

        val stableCount = stableRunCount.incrementAndGet()
        if (stableCount == stableThreshold) {
            logger.info("Browser stable for $stableThreshold successful pings, reporting stable")
            reportStable()
        }
    }

    private fun dispatchHealthPing(now: Long) {
        if (!pingInFlight.compareAndSet(false, true)) return

        lastPingSentAt.set(now)

        try {
            val pingFuture = jsExecutor.executeJavaScript(
                "try { ${pingQuery.inject("'pong'")} } catch(e) { console.error('ping failed', e); }",
                "health-ping"
            )
            pingFuture.whenComplete { _, ex ->
                if (ex != null) {
                    pingInFlight.set(false)
                    stableRunCount.set(0)
                    logger.warn("Health check: ping dispatch failed", ex)
                }
            }
        } catch (e: Exception) {
            pingInFlight.set(false)
            stableRunCount.set(0)
            logger.warn("Health check: ping dispatch failed", e)
        }
    }

    private fun setupHealthCheck() {
        healthCheckTimer = Timer(JCEF_HEALTH_CHECK_INTERVAL_MS, null).apply {
            isRepeats = true
            addActionListener {
                if (initializationState.get() >= 3 && !jbcefBrowser.isDisposed) {
                    checkBrowserHealth()
                }
            }
            start()
        }
    }

    private fun checkBrowserHealth() {
        if (disposing.get() || jbcefBrowser.isDisposed) return
        if (!::pingQuery.isInitialized) return
        if (initializationState.get() < 3) return
        if (recoveryInProgress.get()) return

        val now = System.currentTimeMillis()
        val timeSincePingSent = now - lastPingSentAt.get()
        val lastPongAtMs = lastPongAt.get()
        val timeSincePong = now - lastPongAtMs
        val pingTimedOut = hasTimedOutOutstandingPing(
            nowMs = now,
            lastPingSentAtMs = lastPingSentAt.get(),
            pingInFlight = pingInFlight.get(),
        )

        if (pingTimedOut) {
            val count = unhealthyCount.incrementAndGet()
            browserHealthy.set(false)
            stableRunCount.set(0)
            pingInFlight.set(false)
            logger.warn("Browser ping timed out: lastPong=${timeSincePong}ms, lastPing=${timeSincePingSent}ms (count: $count)")

            if (count >= maxUnhealthyBeforeRecovery) {
                attemptRecovery()
                return
            }
        }

        if (pingInFlight.get()) {
            return
        }

        dispatchHealthPing(now)
    }

    private fun attemptRecovery() {
        if (disposing.get()) return
        if (!recoveryInProgress.compareAndSet(false, true)) {
            logger.info("Recovery already in progress, skipping")
            return
        }

        val attempts = recoveryAttempts.incrementAndGet()
        logger.warn("Attempting browser recovery (attempt $attempts/$maxRecoveryAttempts)")
        unhealthyCount.set(0)

        val shouldSwitchMode = attempts > maxRecoveryAttempts

        if (shouldSwitchMode || attempts > maxRecoveryAttempts) {
            logger.warn("Recovery failed repeatedly or crash threshold exceeded, recommending mode switch")
            lastInitError.set(
                "Browser repeatedly became unresponsive. " +
                if (!useOffscreenRendering) "Switching to OSR mode may help." else "There may be a graphics driver issue."
            )

            if (modeSwitchCallback != null) {
                logger.info("Triggering mode switch callback")
                PropertiesComponent.getInstance().setValue(PREF_KEY_RENDERING_MODE, "osr")
                osrFallbackTriggered.set(true)
                ApplicationManager.getApplication().invokeLater {
                    recoveryInProgress.set(false)
                    modeSwitchCallback?.invoke()
                }
                return
            }
        }

        try {
            ApplicationManager.getApplication().invokeLater {
                if (disposing.get() || jbcefBrowser.isDisposed) {
                    recoveryInProgress.set(false)
                    return@invokeLater
                }
                logger.info("Reloading browser to recover from unhealthy state")
                initializationState.set(0)
                resetHealthTracking()
                jbcefBrowser.cefBrowser.reload()
            }
        } catch (e: Exception) {
            recoveryInProgress.set(false)
            logger.error("Recovery attempt failed", e)
        }
    }

    fun isBrowserHealthy(): Boolean = browserHealthy.get()

    private fun setupJavaScriptQueries() {
        mainQuery = jsQueryManager.createStringQuery { message ->
            if (message.contains("\"eventBus/")) {
                val envelope = runCatching { parseStrictJson(message) as? JsonObject }.getOrNull()
                if (isBusRequest((envelope?.get("type") as? JsonPrimitive)?.takeIf { it.isString }?.asString)) return@createStringQuery
            }
            if (!asyncMessageHandler.offerMessage(message)) {
                logger.warn("Failed to queue message")
            }
        }

        linkQuery = jsQueryManager.createStringQuery { href ->
            if (href.isNotEmpty() && !href.contains("#") && href != "http://refactai/index.html") {
                val uri = runCatching { java.net.URI(href) }.getOrNull()
                if (uri?.scheme?.lowercase() in listOf("http", "https")) {
                    ApplicationManager.getApplication().invokeLater {
                        BrowserUtil.browse(href)
                    }
                }
            }
        }

        pingQuery = jsQueryManager.createStringQuery {
            markRendererResponsive()
        }

        readyQuery = jsQueryManager.createStringQuery { message ->
            if (message == "ready") {
                notifyReactReadyFromApp()
            } else if (message == "failed") {
                resetReactSetup("React application setup reported failure")
            }
        }
    }

    private fun setupDaemonRelayBootstrap() {
        try {
            val router = JBCefApp.getInstance().createMessageRouter(CefMessageRouter.CefMessageRouterConfig(
                DAEMON_RELAY_BOOTSTRAP_QUERY, "refactIntellijBusBootstrapCancelV1",
            ))
            daemonRelayBootstrapRouter = router
            router.addHandler(object : CefMessageRouterHandlerAdapter() {
                override fun onQuery(
                    browser: CefBrowser?, frame: CefFrame?, queryId: Long, request: String?,
                    persistent: Boolean, callback: CefQueryCallback?,
                ): Boolean {
                    val projectId = if (!disposing.get() && browser === cefBrowser && frame?.isMain == true &&
                        request != null && !persistent && !editor.project.isDisposed
                    ) daemonRelayBootstrapProject(
                        isMain = frame.isMain,
                        documentUrl = frame.url,
                        attachedProjectUrl = LSPProcessHolder.getInstance(editor.project).embeddedBrowserUrlOrNull()?.toString(),
                        request = request,
                        trusted = busBridge.isTrusted(frame.url),
                    ) else null
                    if (projectId != null) callback?.success(projectId)
                    else callback?.failure(1, "Unsupported event-bus bootstrap document")
                    return true
                }
            }, true)
            cefBrowser.client.addMessageRouter(router)
        } catch (e: Exception) {
            logger.warn("Could not register daemon event-bus bootstrap query", e)
        }
    }

    private fun setupBusDocumentRouter() {
        val router = JBCefApp.getInstance().createMessageRouter(CefMessageRouter.CefMessageRouterConfig(
            BUS_DOCUMENT_QUERY, "refactIntellijEventBusCancelV1",
        ))
        busDocumentRouter = router
        router.addHandler(object : CefMessageRouterHandlerAdapter() {
            override fun onQuery(
                browser: CefBrowser?, frame: CefFrame?, queryId: Long, request: String?,
                persistent: Boolean, callback: CefQueryCallback?,
            ): Boolean {
                val documentUrl = frame?.url
                val outcome = if (browser === cefBrowser && frame?.isMain == true && request != null && callback != null && !persistent) {
                    busBridge.handleQuery(frame.identifier, queryId, request, documentUrl, { isBusDocumentApproved(documentUrl) }) { batch ->
                        callback.success(batch)
                    }
                } else BusQueryOutcome.REJECTED
                completeBusQuery(outcome, { callback?.success(it) }) { code, message -> callback?.failure(code, message) }
                return true
            }

            override fun onQueryCanceled(browser: CefBrowser?, frame: CefFrame?, queryId: Long) {
                if (browser === cefBrowser && frame?.isMain == true) busBridge.cancelQuery(queryId)
            }
        }, true)
        cefBrowser.client.addMessageRouter(router)
    }

    private fun isBusDocumentApproved(documentUrl: String?): Boolean =
        !disposing.get() && !editor.project.isDisposed && (documentUrl?.substringBefore('#') == REFACT_BOOTSTRAP_URL ||
            daemonRelayBootstrapProject(
                isMain = true,
                documentUrl = documentUrl,
                attachedProjectUrl = LSPProcessHolder.getInstance(editor.project).baseUrlOrNull()?.toString(),
                request = "project",
            ) != null)

    private fun buildDaemonReadyProbeScript(): String {
        return """
            if (!window.__REFACT_DAEMON_READY_PROBE__) {
                window.__REFACT_DAEMON_READY_PROBE__ = true;
                const signalReady = function() {
                    try { ${readyQuery.inject("'ready'")} } catch (e) { console.error('Ready signal failed', e); }
                };
                const waitForReactRoot = function() {
                    const root = document.getElementById('refact-chat');
                    if (root && root.childElementCount > 0) {
                        window.setTimeout(signalReady, 100);
                        return;
                    }
                    window.requestAnimationFrame(waitForReactRoot);
                };
                waitForReactRoot();
            }
        """.trimIndent()
    }

    private fun injectBridgeEarly(frame: CefFrame, generation: Long) {
        if (disposing.get() || !frame.isMain) return
        try {
            val script = buildBusDocumentScript(generation) + "\n" + buildChatBridgeScript(mainQuery::inject, linkQuery::inject)
            frame.executeJavaScript(script, "refact://bridge", 0)
        } catch (e: Exception) {
            logger.warn("Failed to inject IDE bridge early", e)
        }
    }

    private fun setupDaemonGuiReady() {
        if (disposing.get()) return
        if (!initializationState.compareAndSet(1, 2)) return
        try {
            jsExecutor.executeJavaScript(buildDaemonReadyProbeScript(), "daemon-gui-setup")
        } catch (e: Exception) {
            logger.warn("Failed to set up IDE bridge for daemon GUI", e)
        }
        setupTimeoutTimer?.stop()
        setupTimeoutTimer = Timer(15_000, null).apply {
            isRepeats = false
            addActionListener {
                if (!disposing.get() && initializationState.get() == 2) {
                    resetReactSetup("Daemon GUI did not signal ready; reloading with the IDE bridge")
                }
            }
            start()
        }
    }

    private fun setupLoadHandler() {
        jbcefBrowser.jbCefClient.addLoadHandler(object : CefLoadHandlerAdapter() {
            override fun onLoadStart(
                browser: CefBrowser?,
                frame: CefFrame?,
                transitionType: CefRequest.TransitionType?
            ) {
                if (disposing.get() || browser !== cefBrowser || frame?.isMain != true) return
                val generation = busBridge.navigate(frame.identifier.toString()) ?: return
                injectBridgeEarly(frame, generation)
            }

            override fun onLoadingStateChange(
                browser: CefBrowser,
                isLoading: Boolean,
                canGoBack: Boolean,
                canGoForward: Boolean
            ) {
                if (isLoading) {
                    val previousState = initializationState.getAndSet(0)
                    if (previousState > 0) {
                        logger.info("Page reload detected, resetting initialization state from $previousState to 0")
                    }
                    recoveryInProgress.set(false)
                    pingInFlight.set(false)
                    setupDelayTimer?.stop()
                    setupDelayTimer = null
                    return
                }

                logger.info("Page loading completed, current state: ${initializationState.get()}")

                if (initializationState.compareAndSet(0, 1)) {
                    logger.info("Page loaded, scheduling startup")
                    setupDelayTimer?.stop()
                    setupDelayTimer = Timer(100, null).apply {
                        isRepeats = false
                        addActionListener {
                            if (initializationState.get() == 1) {
                                runStartupForCurrentMode()
                            }
                        }
                        start()
                    }
                }

                ApplicationManager.getApplication().invokeLater {
                    setStyle()
                }
            }

            override fun onLoadEnd(browser: CefBrowser?, frame: CefFrame?, httpStatusCode: Int) {
                if (browser === cefBrowser && frame?.isMain == true) {
                    injectBridgeEarly(frame, busBridge.currentGeneration())
                    val aborted = abortedDaemonGuiUrl.getAndSet(null)
                    if (aborted != null && !disposing.get() && loadDaemonGuiUrl(aborted)) {
                        logger.info("Retrying the daemon project GUI navigation that an earlier load aborted")
                        return
                    }
                    if (isRejectedDaemonGuiDocument(frame.url, httpStatusCode)) {
                        logger.warn("Daemon project GUI answered HTTP $httpStatusCode; showing the bundled startup page")
                        fallBackFromDaemonGui(frame.url)
                        return
                    }
                }
                logger.info("Load end event - HTTP status: $httpStatusCode, state: ${initializationState.get()}")
                if (!disposing.get() && initializationState.get() == 1) {
                    runStartupForCurrentMode()
                }
            }

            override fun onLoadError(
                browser: CefBrowser?,
                frame: CefFrame?,
                errorCode: CefLoadHandler.ErrorCode?,
                errorText: String?,
                failedUrl: String?
            ) {
                if (errorCode == CefLoadHandler.ErrorCode.ERR_ABORTED) {
                    logger.debug("Load aborted (normal during navigation): $failedUrl")
                    val pending = pendingDaemonGuiUrl.get()
                    if (frame?.isMain == true && pending != null &&
                        daemonGuiIdentity(daemonGuiDocumentUrl(failedUrl)) == daemonGuiIdentity(pending) &&
                        pendingDaemonGuiUrl.compareAndSet(pending, null) &&
                        shouldRetryAbortedDaemonGui(pending, failedUrl, retriedDaemonGuiUrl.get())
                    ) {
                        retriedDaemonGuiUrl.set(pending)
                        abortedDaemonGuiUrl.set(pending)
                    }
                    return
                }

                if (errorCode == CefLoadHandler.ErrorCode.ERR_UNKNOWN_URL_SCHEME) {
                    logger.debug("Unknown URL scheme (e.g. mailto:, tel:) — ignored: $failedUrl")
                    return
                }

                logger.error("JCEF load error: code=$errorCode, text=$errorText, url=$failedUrl")

                if (frame?.isMain == true && selectChatStartupMode(failedUrl) == ChatStartupMode.DAEMON_GUI) {
                    fallBackFromDaemonGui(failedUrl)
                }

                val errorMsg = "Browser load failed: $errorText (code: $errorCode, url: $failedUrl)"
                lastInitError.set(errorMsg)
                browserHealthy.set(false)

                val isRenderingError = errorCode == CefLoadHandler.ErrorCode.ERR_FAILED ||
                        errorText?.contains("crash", ignoreCase = true) == true ||
                        errorText?.contains("GPU", ignoreCase = true) == true

                if (isRenderingError) {
                    val shouldSwitch = reportCrash()
                    if (shouldSwitch) {
                        logger.warn("Load error triggered mode switch recommendation")
                        modeSwitchCallback?.let {
                            ApplicationManager.getApplication().invokeLater { it() }
                        }
                    }
                }
            }
        }, cefBrowser)
    }

    private fun fallBackFromDaemonGui(failedUrl: String?) {
        val pending = pendingDaemonGuiUrl.get()
        if (pending != null && daemonGuiIdentity(daemonGuiDocumentUrl(failedUrl)) == daemonGuiIdentity(pending)) {
            pendingDaemonGuiUrl.compareAndSet(pending, null)
        }
        daemonGuiMode.set(false)
        initializationState.set(0)
        currentLoadedUrl.set(REFACT_BOOTSTRAP_URL)
        ApplicationManager.getApplication().invokeLater {
            if (!disposing.get() && !jbcefBrowser.isDisposed && pendingDaemonGuiUrl.get() == null && !daemonGuiMode.get()) {
                jbcefBrowser.loadURL(REFACT_BOOTSTRAP_URL)
            }
        }
    }

    private fun runStartupForCurrentMode() {
        if (disposing.get() || !firstPage.requested) return
        if (daemonGuiMode.get()) {
            logger.info("Setting up daemon project GUI (self-rendering)")
            setupDaemonGuiReady()
        } else {
            logger.info("Setting up React application")
            setupReactApplication()
        }
    }

    private fun setupReactApplication() {
        if (disposing.get()) return
        if (!initializationState.compareAndSet(1, 2)) {
            logger.debug("React setup skipped - already in progress or completed (state: ${initializationState.get()})")
            return
        }
        logger.info("Starting React application setup")

        try {
            val gson = Gson()
            val config = editor.getUserConfig()
            val configJson = gson.toJson(config)
            val currentProject = gson.toJson(editor.getCurrentProject())

            logger.debug("User config prepared")

            editor.getActiveFileInfo { file ->
                val fileJson = gson.toJson(file)

                editor.getSelectedSnippet { snippet ->
                    if (disposing.get()) return@getSelectedSnippet
                    val snippetJson = if (snippet != null) gson.toJson(snippet) else "undefined"

                    val scripts = try { listOf(
                        """
                        if (!window.__REFACT_BRIDGE_INSTALLED__) {
                            window.__REFACT_BRIDGE_INSTALLED__ = true;
                            const config = $configJson;
                            const active_file = $fileJson;
                            const selected_snippet = $snippetJson;
                            const current_project = $currentProject;
                            window.__INITIAL_STATE__ = { config, active_file, selected_snippet, current_project };
                        }
                        """.trimIndent(),

                        """
                        if (window.__REFACT_BRIDGE_INSTALLED__) {
                            const config = window.__INITIAL_STATE__?.config || {};
                            if (config.themeProps && config.themeProps.appearance === "dark") {
                                document.body.className = "vscode-dark dark";
                            } else if (config.themeProps && config.themeProps.appearance === "light") {
                                document.body.className = "vscode-light light";
                            }
                        }
                        """.trimIndent(),

                        """
                        function loadChatJs() {
                            const element = document.getElementById("refact-chat");
                            const config = window.__INITIAL_STATE__?.config;
                            if (typeof RefactChat !== 'undefined' && config) {
                                RefactChat.render(element, config);
                                console.log('RefactChat initialized successfully');
                            } else {
                                console.error('RefactChat not available or config missing', typeof RefactChat, config);
                                try { ${readyQuery.inject("'failed'")} } catch(e) { console.error('Ready failure signal failed', e); }
                            }
                        }

                        const script = document.createElement("script");
                        script.onload = loadChatJs;
                        script.onerror = function(e) {
                            console.error('Failed to load chat script:', e);
                            try { ${readyQuery.inject("'failed'")} } catch(err) { console.error('Ready failure signal failed', err); }
                        };
                        script.src = "http://refactai/dist/chat/index.umd.cjs";
                        document.head.appendChild(script);
                        """.trimIndent()
                    ) } catch (e: IllegalStateException) {
                        logger.warn("Skipping React setup: JS queries already disposed", e)
                        return@getSelectedSnippet
                    }

                    jsExecutor.executeBatch(scripts, "react-setup").exceptionally { throwable ->
                        logger.error("Failed to setup React application", throwable)
                        setupTimeoutTimer?.stop()
                        setupTimeoutTimer = null
                        initializationState.set(1)
                        null
                    }
                    setupTimeoutTimer?.stop()
                    setupTimeoutTimer = Timer(15_000, null).apply {
                        isRepeats = false
                        addActionListener {
                            if (!disposing.get() && initializationState.get() == 2) {
                                resetReactSetup("React setup timed out before ready signal; scheduling retry")
                            }
                        }
                        start()
                    }
                }
            }
        } catch (e: Exception) {
            logger.error("Error in setupReactApplication", e)
        }
    }

    fun getComponent(): JComponent {
        return component
    }

    fun refreshAfterVisibilityChange() {
        if (disposing.get()) return

        ApplicationManager.getApplication().invokeLater {
            if (disposing.get()) return@invokeLater
            if (!::component.isInitialized) return@invokeLater

            component.revalidate()
            component.repaint()
            dispatchCefVisibilitySignals()
            nudgeComponentSize()
        }

        if (!::jsExecutor.isInitialized) return
        if (!::jbcefBrowser.isInitialized || jbcefBrowser.isDisposed) return
        if (initializationState.get() < 3) return

        jsExecutor.executeAsync(
            """
            window.dispatchEvent(new Event('resize'));
            requestAnimationFrame(() => {
                window.dispatchEvent(new Event('resize'));
            });
            """.trimIndent(),
            "visibility-refresh",
        )
    }

    fun isReady(): Boolean = initializationState.get() >= 3 && !jbcefBrowser.isDisposed

    fun openDaemonDiagnostics() {
        if (disposing.get()) return
        pendingDaemonDiagnostics.set(true)
        if (isReady()) flushDaemonDiagnostics()
    }

    private fun flushDaemonDiagnostics() {
        if (disposing.get() || !::postMessageTemplate.isInitialized || !pendingDaemonDiagnostics.getAndSet(false)) return
        bootstrapDaemonDiagnostics.set(!daemonGuiMode.get())
        postMessageString(Events.stringify(Events.OpenDaemonDiagnostics))
    }

    fun currentUrlForTest(): String = currentLoadedUrl.get()

    fun isDaemonGuiMode(): Boolean = daemonGuiMode.get()

    private fun requestPage(url: String) = firstPage.request(url)

    fun isPageRequested(): Boolean = firstPage.requested

    /** EDT only: runs [listener] once the first page load is issued. */
    fun whenPageRequested(listener: () -> Unit) = firstPage.whenRequested(listener)

    private fun deferBootstrap(delayMs: Long) {
        firstPage.hold()
        logger.info("Holding the bundled startup page for up to ${delayMs}ms while the engine attaches")
        bootstrapFallbackTimer = Timer(delayMs.toInt()) { loadBootstrapIfDeferred("the engine is still attaching after ${delayMs}ms") }.apply {
            isRepeats = false
            start()
        }
    }

    /** Loads the bundled startup page if it is still held back for a fast attach. */
    fun loadBootstrapIfDeferred(reason: String) {
        if (disposing.get() || !firstPage.held) return
        ApplicationManager.getApplication().invokeLater({
            if (disposing.get() || jbcefBrowser.isDisposed || !firstPage.held) return@invokeLater
            logger.info("Loading the bundled startup page: $reason")
            runCatching { firstPage.release() }.onFailure { logger.warn("Failed to load the bundled startup page", it) }
        }, ModalityState.any())
    }

    fun loadDaemonGuiUrl(rawUrl: String?): Boolean {
        if (disposing.get()) return false
        val canonical = canonicalizeDaemonGuiUrl(rawUrl) ?: return false
        if (!shouldNavigateToDaemonGui(currentLoadedUrl.get(), canonical)) return false
        if (!pendingDaemonGuiUrl.compareAndSet(null, canonical)) return false

        initializationState.set(0)

        ApplicationManager.getApplication().invokeLater({
            if (disposing.get() || jbcefBrowser.isDisposed) {
                pendingDaemonGuiUrl.compareAndSet(canonical, null)
                return@invokeLater
            }
            val first = !firstPage.requested
            logger.info(if (first) "Opening the daemon project GUI as the first page" else "Navigating chat webview to daemon project GUI")
            if (bootstrapDaemonDiagnostics.getAndSet(false)) pendingDaemonDiagnostics.set(true)
            try {
                busBridge.trust(canonical)
                requestPage(daemonRelayNavigationUrl(canonical))
            } catch (e: Exception) {
                pendingDaemonGuiUrl.compareAndSet(canonical, null)
                logger.warn("Failed to navigate chat webview to daemon project GUI", e)
                if (first) runCatching { requestPage(REFACT_BOOTSTRAP_URL) }.onFailure { logger.warn("Failed to load the bundled startup page", it) }
            }
        }, ModalityState.any())
        return true
    }

    val webView: JBCefBrowser
        get() = jbcefBrowser

    fun postMessage(message: Events.ToChat<*>?): Boolean {
        if (message == null) return true

        if (initializationState.get() < 3) {
            logger.warn("Attempted to post message before browser initialization complete")
            return false
        }

        if (jbcefBrowser.isDisposed) {
            logger.warn("Attempted to post message to disposed browser")
            return false
        }

        val json = Events.stringify(message)
        postMessageString(json)
        return true
    }

    fun notifyReactReadyFromApp() {
        val previousState = initializationState.getAndSet(3)
        if (previousState < 3) {
            logger.info("React application signaled ready")
        }
        setupTimeoutTimer?.stop()
        setupTimeoutTimer = null
        browserHealthy.set(true)
        markRendererResponsive()
        refreshAfterVisibilityChange()
        flushDaemonDiagnostics()
    }

    private fun resetReactSetup(reason: String) {
        logger.warn(reason)
        setupTimeoutTimer?.stop()
        setupTimeoutTimer = null
        browserHealthy.set(false)
        if (daemonGuiMode.get()) {
            initializationState.set(0)
            setupDelayTimer?.stop()
            setupDelayTimer = null
            ApplicationManager.getApplication().invokeLater {
                if (!disposing.get() && !jbcefBrowser.isDisposed) {
                    jbcefBrowser.cefBrowser.reload()
                }
            }
            return
        }
        initializationState.set(1)
        setupDelayTimer?.stop()
        setupDelayTimer = Timer(1_000, null).apply {
            isRepeats = false
            addActionListener {
                if (!disposing.get() && initializationState.get() == 1) {
                    runStartupForCurrentMode()
                }
            }
            start()
        }
    }

    private fun postMessageString(message: String) {
        postMessageTemplate.execute(message, description = "post-message")
    }

    override fun dispose() {
        disposing.set(true)
        logger.info("Disposing ChatWebView")
        bootstrapFallbackTimer?.stop()
        bootstrapFallbackTimer = null
        firstPage.clear()

        try {
            busBridge.dispose()
            healthCheckTimer?.stop()
            healthCheckTimer = null
            setupDelayTimer?.stop()
            setupDelayTimer = null
            setupTimeoutTimer?.stop()
            setupTimeoutTimer = null

            osrRenderer?.cleanup()
            osrRenderer = null

            if (::asyncMessageHandler.isInitialized) asyncMessageHandler.dispose()
            if (::jsQueryManager.isInitialized) jsQueryManager.dispose()
            listOfNotNull(daemonRelayBootstrapRouter, busDocumentRouter).forEach { router ->
                try {
                    cefBrowser.client.removeMessageRouter(router)
                    router.dispose()
                } catch (e: Exception) {
                    logger.warn("Could not dispose an event-bus query", e)
                }
            }

            val app = ApplicationManager.getApplication()
            if (app.isDispatchThread) {
                app.executeOnPooledThread { disposeJsExecutorAndBrowser() }
            } else {
                disposeJsExecutorAndBrowser()
            }

            logger.info("ChatWebView disposal initiated")

        } catch (e: Exception) {
            logger.error("Error during ChatWebView disposal", e)
        }
    }

    private fun disposeJsExecutorAndBrowser() {
        try {
            if (::jsExecutor.isInitialized) jsExecutor.dispose()

            if (::cefBrowser.isInitialized) {
                try {
                    CefLifecycleManager.releaseBrowser(cefBrowser)
                } catch (e: Exception) {
                    logger.warn("Failed to release browser through lifecycle manager", e)
                    if (::jbcefBrowser.isInitialized && !jbcefBrowser.isDisposed) {
                        jbcefBrowser.dispose()
                    }
                }
            }

            logger.info("ChatWebView disposal completed")
        } catch (e: Exception) {
            logger.error("Error in background disposal", e)
        }
    }
}
