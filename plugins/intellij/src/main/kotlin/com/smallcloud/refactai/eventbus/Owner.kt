package com.smallcloud.refactai.eventbus

import com.google.gson.JsonObject
import com.google.gson.JsonParser
import java.util.concurrent.ConcurrentLinkedQueue
import java.util.concurrent.Executor
import java.util.concurrent.RejectedExecutionException
import java.util.concurrent.ScheduledExecutorService
import java.util.concurrent.ThreadLocalRandom
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong

const val RECONNECT_BASE_MS = 1_000L
const val RECONNECT_CAP_MS = 30_000L
const val RECONNECT_ESCALATE_AFTER = 3
const val HELLO_TIMEOUT_MS = 10_000L
const val REJECTION_GRACE_MS = 2_000L
private const val MAX_HELD_FRAMES = 8192
private val MAX_WIRE_CURSOR = Cursor("x".repeat(128), ULong.MAX_VALUE)
private val RESUMABLE_EPOCH = Regex("[a-zA-Z0-9_.:=~/-]{1,128}")
private val PROJECT_ID_RESERVE = "x".repeat(64)
private val PROJECT_SCOPE_BYTES = utf8Length(Scope.Project(PROJECT_ID_RESERVE).toJson().toString())

interface BusClock {
    fun now(): Long
    fun random(): Double
    fun schedule(delayMs: Long, task: Runnable): Cancellable
}

class SystemBusClock(private val scheduler: ScheduledExecutorService) : BusClock {
    override fun now(): Long = TimeUnit.NANOSECONDS.toMillis(System.nanoTime())
    override fun random(): Double = ThreadLocalRandom.current().nextDouble()
    override fun schedule(delayMs: Long, task: Runnable): Cancellable {
        val future = scheduler.schedule(task, delayMs, TimeUnit.MILLISECONDS)
        return Cancellable { future.cancel(false) }
    }
}

/** Runs tasks one at a time, in order, on [delegate]; with a direct delegate it is a re-entrancy-safe task queue. */
class SerialExecutor(private val delegate: Executor, private val onError: (Throwable) -> Unit = {}) : Executor {
    private val queue = ConcurrentLinkedQueue<Runnable>()
    private val running = AtomicBoolean(false)

    override fun execute(command: Runnable) {
        queue.add(command)
        schedule()
    }

    private fun schedule() {
        if (!running.compareAndSet(false, true)) return
        try {
            delegate.execute { drain() }
        } catch (e: RejectedExecutionException) {
            running.set(false)
            queue.clear()
        }
    }

    private fun drain() {
        try {
            while (true) {
                val task = queue.poll() ?: break
                try {
                    task.run()
                } catch (t: Throwable) {
                    onError(t)
                }
            }
        } finally {
            running.set(false)
            if (queue.isNotEmpty()) schedule()
        }
    }
}

enum class BusFailureKind { AUTH, UNSUPPORTED, IDENTITY_MISMATCH, PROTOCOL, CONTROL_REJECTED, UNREACHABLE }

data class BusFailure(val kind: BusFailureKind, val detail: String, val status: Int? = null, val authorityClosing: Boolean = false)

enum class BusLossReason { CLOSED, ERROR, LIVENESS, CLOSING, CONTROL }

data class BusLost(val reason: BusLossReason, val code: ErrorCode? = null, val willRetry: Boolean = true)

enum class BusState { IDLE, CONNECTING, LIVE, BACKOFF, FAILED, DISPOSED }

/** Lifecycle callbacks run on the owner's serial executor; they must not block. */
interface BusLifecycle {
    fun connected(hello: ControlRecord.Hello) {}
    fun lost(event: BusLost) {}
    fun failed(failure: BusFailure) {}

    companion object {
        val NONE = object : BusLifecycle {}
    }
}

class BusOwnerOptions(
    val reconnectBaseMs: Long = RECONNECT_BASE_MS,
    val reconnectCapMs: Long = RECONNECT_CAP_MS,
    val escalateAfter: Int = RECONNECT_ESCALATE_AFTER,
    val helloTimeoutMs: Long = HELLO_TIMEOUT_MS,
    val rejectionGraceMs: Long = REJECTION_GRACE_MS,
    val log: (String) -> Unit = {},
)

internal class PortKey {
    var gate: Long? = null
    var awaitingSnapshot = true
    var waiting = true
    var requestId: Long? = null
    var sequenceRevision: Long? = null
}

private class KeyState(val key: TopicKey) {
    val ports = LinkedHashMap<BusPort, PortKey>()
    var cursor: Cursor? = null
    val assembler = SnapshotAssembler()
    var physGate = 0L
    var awaitingSnapshot = false
    var freshSnapshot = false
}

private class InFlight(
    val id: Long,
    val desired: Set<TopicKey>,
    val replaces: Boolean,
    val added: Set<TopicKey>,
    val resumed: Set<TopicKey>,
    val resets: Set<TopicKey>,
    val cancel: Cancellable,
)

private class Rejection(val requestId: Long, val status: Int, var timer: Cancellable?, val token: Any = Any())

private class Connection(val generation: Long, val endpoint: BusEndpoint, var deadlineMs: Long, @Volatile var lastActivity: Long) {
    var stream: Cancellable? = null
    var live = false
    var hello: ControlRecord.Hello? = null
    var closing: ErrorCode? = null
    var timer: Cancellable? = null
    var timerToken: Any? = null
    var nextRequestId = 0L
    var lastCommittedId = 0L
    var committed: Set<TopicKey> = emptySet()
    var inFlight: InFlight? = null
    var rejection: Rejection? = null
    val erroredRequests = HashSet<Long>()
    var held = ArrayList<DataEnvelope>()
}

internal class PendingAck(val requestId: Long, val revision: Long, val keys: Set<TopicKey>, val added: List<TopicKey>, val removed: List<TopicKey>)

/** One participant (native consumer or embedded webview) of the shared bus connection. */
class BusPort internal constructor(
    private val owner: BusOwner,
    val name: String,
    val view: Boolean,
    private val sink: (WireRecord) -> Unit,
) {
    internal var interests = LinkedHashMap<TopicKey, Interest>()
    internal val keyStates = LinkedHashMap<TopicKey, PortKey>()
    internal var revision = 0L
    internal var ackedRevision = 0L
    internal var lastRequestId = 0L
    internal var lastAck: ControlRecord.SubscriptionAck? = null
    internal val waiting = ArrayList<PendingAck>()
    internal var ready: Boolean = !view

    @Volatile
    private var disposed = false

    fun isDisposed(): Boolean = disposed

    /** Applies a validated control message (the same shape as the HTTP control body minus the connection id). */
    fun control(message: ControlMessage) {
        if (!disposed) owner.post { owner.portControl(this, message) }
    }

    /** Marks the view's listeners as installed; the current hello is replayed every time. */
    fun markReady() {
        if (!disposed) owner.post { owner.portReady(this) }
    }

    /** Drops this view's interests, pending acknowledgements and request-id fence; the view must signal ready again. */
    fun clear() {
        if (!disposed) owner.post { owner.portClear(this) }
    }

    fun dispose() {
        if (disposed) return
        disposed = true
        owner.post { owner.portDispose(this) }
    }

    internal fun deliver(frame: WireRecord) {
        if (disposed) return
        try {
            sink(frame)
        } catch (e: Throwable) {
            owner.logMessage("bus port $name failed to handle a frame: ${e.message}")
        }
    }
}

private fun parseErrorBodyCode(body: String): ErrorCode? = try {
    val json = JsonParser.parseString(body)
    ((json as? JsonObject)?.get("code") as? com.google.gson.JsonPrimitive)?.takeIf { it.isString }?.asString?.let { ErrorCode.fromWire(it) }
} catch (_: Exception) {
    null
}

private val KEY_LEVEL_STATUSES = setOf(400, 403, 404)
private val KEY_LEVEL_CODES = setOf(
    ErrorCode.UNAUTHORIZED, ErrorCode.UNSUPPORTED_TOPIC, ErrorCode.INVALID_SCOPE, ErrorCode.NOT_FOUND, ErrorCode.REVOKED,
)

/** A refusal in the engine's error shape ({"code": ...}) that can name a single topic key. */
private fun isKeyLevelRejection(status: Int, body: String): Boolean =
    status in KEY_LEVEL_STATUSES && parseErrorBodyCode(body) in KEY_LEVEL_CODES

/**
 * The single physical event-bus connection of one attachment and the multiplexer in front of it: a
 * ref-counted union of the interests of every [BusPort] (native consumers and embedded views).
 * All state is confined to [executor]; callbacks into ports and the lifecycle run there too.
 */
class BusOwner(
    private val transport: BusTransport,
    private val lifecycle: BusLifecycle = BusLifecycle.NONE,
    private val options: BusOwnerOptions = BusOwnerOptions(),
    executor: Executor,
    private val clock: BusClock,
) {
    private val serial = SerialExecutor(executor) { logMessage("bus task failed: ${it.message}") }

    @Volatile
    private var state = BusState.IDLE
    private val generation = AtomicLong(0)
    private var endpoint: BusEndpoint? = null
    private var conn: Connection? = null
    private val keys = LinkedHashMap<TopicKey, KeyState>()
    private val ports = LinkedHashSet<BusPort>()
    private val attachmentListeners = LinkedHashSet<(Long) -> Unit>()
    private var appliedGeneration = 0L
    private var terminalFrame: ControlRecord.Closing? = null
    private val pendingResets = LinkedHashSet<TopicKey>()
    private var reconnectTimer: Cancellable? = null
    private var reconnectToken: Any? = null
    private var retries = 0
    private var failedAttempts = 0
    private var flushScheduled = false

    fun status(): BusState = state

    fun attachmentGeneration(): Long = generation.get()

    internal fun onAttachmentChanged(listener: (Long) -> Unit): () -> Unit {
        post { if (state != BusState.DISPOSED) attachmentListeners.add(listener) }
        return { post { attachmentListeners.remove(listener) } }
    }

    internal fun viewGeneration(): Long? = appliedGeneration.takeIf {
        it == generation.get() && state != BusState.DISPOSED
    }

    internal fun currentViewConnectionId(): String? =
        conn?.takeIf { it.live && isCurrent(it) }?.hello?.connectionId

    private fun invalidateViews(next: Long) {
        terminalFrame = null
        for (port in ports.filter { it.view }) {
            port.dispose()
            portDispose(port)
        }
        appliedGeneration = next
        for (listener in attachmentListeners.toList()) notify { listener(next) }
    }

    internal fun post(task: () -> Unit) {
        serial.execute { task() }
    }

    internal fun logMessage(message: String) {
        options.log(message)
    }

    /** Starts a fresh attachment: any previous stream, timers and cursors are discarded first. */
    fun attach(endpoint: BusEndpoint): Long {
        if (state == BusState.DISPOSED) return generation.get()
        val attached = generation.incrementAndGet()
        post {
            if (state == BusState.DISPOSED || generation.get() != attached) return@post
            stopConnection()
            invalidateViews(attached)
            this.endpoint = endpoint
            retries = 0
            failedAttempts = 0
            resetPhysical(keepCursors = false)
            open(attached)
        }
        return attached
    }

    /** Stops the feed without notifying the lifecycle; only native memberships survive an attachment. */
    fun detach() {
        if (state == BusState.DISPOSED) return
        val detached = generation.incrementAndGet()
        post {
            if (state == BusState.DISPOSED || generation.get() != detached) return@post
            stopConnection()
            invalidateViews(detached)
            this.endpoint = null
            resetPhysical(keepCursors = false)
            state = BusState.IDLE
        }
    }

    fun dispose() {
        if (state == BusState.DISPOSED) return
        generation.incrementAndGet()
        state = BusState.DISPOSED
        post {
            stopConnection()
            endpoint = null
            invalidateViews(generation.get())
            attachmentListeners.clear()
            for (port in ports.toList()) port.dispose()
            ports.clear()
            keys.clear()
            pendingResets.clear()
        }
    }

    fun openPort(name: String, view: Boolean, onFrame: (WireRecord) -> Unit): BusPort {
        val port = BusPort(this, name, view, onFrame)
        post {
            if (state == BusState.DISPOSED) return@post
            ports.add(port)
            if (!view) {
                val hello = conn?.takeIf { it.live && isCurrent(it) }?.hello
                if (hello != null && !port.isDisposed()) port.deliver(hello)
            }
        }
        return port
    }

    internal fun portReady(port: BusPort) {
        port.ready = true
        val hello = conn?.takeIf { it.live && isCurrent(it) }?.hello
        if (hello != null) port.deliver(hello)
        else terminalFrame?.let(port::deliver)
    }

    internal fun requireFreshSnapshot(key: TopicKey) {
        keys[key]?.freshSnapshot = true
    }

    internal fun portDispose(port: BusPort) {
        for (key in port.keyStates.keys.toList()) releaseKey(port, key)
        ports.remove(port)
        scheduleFlush()
    }

    internal fun portClear(port: BusPort) {
        port.waiting.clear()
        port.lastAck = null
        port.lastRequestId = 0
        port.ready = !port.view
        for (key in port.keyStates.keys.toList()) releaseKey(port, key)
        port.interests.clear()
        scheduleFlush()
    }

    internal fun portControl(port: BusPort, message: ControlMessage) {
        if (message.requestId <= port.lastRequestId) {
            port.lastAck?.takeIf { message.requestId == port.lastRequestId && it.requestId == message.requestId }
                ?.let { sendAck(port, it) }
            return
        }
        port.lastRequestId = message.requestId
        if (port.view && !fitsPhysicalControl(port, message)) return
        val revision = ++port.revision
        val waitKeys = ArrayList<TopicKey>()
        val addedKeys = ArrayList<TopicKey>()
        val removedKeys = ArrayList<TopicKey>()
        val replace = message.replace
        if (replace != null) {
            val next = LinkedHashMap<TopicKey, Interest>()
            for (interest in replace) next[interest.key] = interest
            for (key in port.interests.keys.toList()) {
                if (key !in next) {
                    releaseKey(port, key)
                    if (key !in keys) removedKeys.add(key)
                }
            }
            for ((key, interest) in next) {
                if (key !in port.interests) acquireKey(port, key, interest, waitKeys, addedKeys)
            }
            port.interests = next
        }
        for (reset in message.reset.orEmpty()) {
            val state = keys[reset] ?: continue
            val portKey = port.keyStates[reset] ?: continue
            portKey.awaitingSnapshot = true
            if (!portKey.waiting) {
                portKey.waiting = true
                portKey.requestId = null
            }
            requestSnapshot(state)
            if (reset !in waitKeys) waitKeys.add(reset)
        }
        val dependencies = waitKeys.toMutableSet()
        replace?.forEach { dependencies.add(it.key) }
        port.waiting.add(PendingAck(message.requestId, revision, dependencies, addedKeys, removedKeys))
        drainAcks(port)
        scheduleFlush()
    }

    private fun fitsPhysicalControl(port: BusPort, message: ControlMessage): Boolean {
        val replaced = message.replace ?: return true
        if (replaced.isEmpty()) return true
        val connectionId = "\u0000".repeat(512)
        val union = LinkedHashSet<TopicKey>()
        for ((key, state) in keys) if (state.ports.keys.any { it !== port && it.view }) union.add(key)
        val blamed = replaced.firstOrNull { it.key !in port.interests } ?: return true
        val project = conn?.hello?.identity?.projectId
        val reservedProject = project?.takeIf { utf8Length(Scope.Project(it).toJson().toString()) > PROJECT_SCOPE_BYTES }
            ?: PROJECT_ID_RESERVE
        val nativeReserve = if (ports.any { !it.view }) NATIVE_TOPICS.map { TopicKey(it, Scope.Project(reservedProject)) } else emptyList()
        for (interest in replaced) union.add(interest.key)
        val total = union.toList() + nativeReserve
        return try {
            buildControlBody(connectionId, MAX_SAFE_INTEGER, total.map { Interest(it, MAX_WIRE_CURSOR) }, total)
            true
        } catch (_: BusProtocolException) {
            port.deliver(ControlRecord.TopicError(blamed.key.topic, blamed.key.scope, ErrorCode.INVALID_CONTROL, message.requestId))
            false
        }
    }

    private fun acquireKey(port: BusPort, key: TopicKey, interest: Interest, waitKeys: MutableList<TopicKey>, addedKeys: MutableList<TopicKey>) {
        val state = keys.getOrPut(key) { KeyState(key) }
        val connection = conn
        val portKey = PortKey()
        val established = connection != null && connection.live && key in connection.committed
        val ownCursor = state.cursor
        val continuous = established && !state.awaitingSnapshot && !state.assembler.active() && ownCursor != null &&
            interest.cursor != null && interest.cursor.epoch == ownCursor.epoch && interest.cursor.seq == ownCursor.seq
        state.ports[port] = portKey
        port.keyStates[key] = portKey
        addedKeys.add(key)
        if (continuous) {
            portKey.awaitingSnapshot = false
            portKey.waiting = false
            return
        }
        if (established || connection?.inFlight?.added?.contains(key) == true || connection?.inFlight?.resets?.contains(key) == true) {
            pendingResets.add(key)
        } else if (state.ports.size > 1 || state.cursor != null) {
            state.freshSnapshot = true
        }
        waitKeys.add(key)
    }

    private fun releaseKey(port: BusPort, key: TopicKey) {
        val state = keys[key]
        port.interests.remove(key)
        port.keyStates.remove(key)
        if (state != null) {
            state.ports.remove(port)
            if (state.ports.isEmpty()) {
                keys.remove(key)
                pendingResets.remove(key)
            }
        }
        drainAcks(port)
    }

    private fun requestSnapshot(state: KeyState) {
        val connection = conn
        if (connection != null && connection.live && state.key in connection.committed) {
            pendingResets.add(state.key)
        } else {
            state.freshSnapshot = true
        }
    }

    private fun sendAck(port: BusPort, ack: ControlRecord.SubscriptionAck) {
        port.lastAck = ack
        port.ackedRevision = ack.subscriptionRevision
        port.deliver(ack)
    }

    private fun drainAcks(port: BusPort) {
        while (port.waiting.isNotEmpty()) {
            val next = port.waiting[0]
            if (next.keys.any { port.keyStates[it]?.waiting == true }) return
            val connection = conn?.takeIf { isCurrent(it) }
            if (next.removed.any { it !in keys && connection != null && (it in connection.committed || it in connection.inFlight?.desired.orEmpty()) }) return
            port.waiting.removeAt(0)
            sendAck(port, ControlRecord.SubscriptionAck(next.requestId, next.revision))
        }
    }

    private fun drainAllAcks() {
        for (port in ports.toList()) drainAcks(port)
    }

    private fun scheduleFlush() {
        if (flushScheduled) return
        flushScheduled = true
        post { flush() }
    }

    private class Composition(val all: LinkedHashMap<TopicKey, Interest>, val added: Set<TopicKey>, val resumed: Set<TopicKey>)

    private fun composeInterests(connection: Connection): Composition {
        val all = LinkedHashMap<TopicKey, Interest>()
        val added = LinkedHashSet<TopicKey>()
        val resumed = LinkedHashSet<TopicKey>()
        for ((key, state) in keys) {
            if (state.ports.isEmpty()) continue
            val isAdded = key !in connection.committed
            if (isAdded) added.add(key)
            val cursor = state.cursor
            val resumable = cursor != null && RESUMABLE_EPOCH.matches(cursor.epoch) && !state.freshSnapshot && !state.awaitingSnapshot &&
                !state.assembler.active() && key !in pendingResets
            all[key] = Interest(key, if (resumable) cursor else null)
            if (resumable && isAdded) resumed.add(key)
        }
        return Composition(all, added, resumed)
    }

    private fun flush() {
        flushScheduled = false
        val connection = conn ?: return
        val hello = connection.hello
        if (!connection.live || connection.inFlight != null || connection.rejection != null || hello == null || !isCurrent(connection)) return
        val composition = composeInterests(connection)
        val all = composition.all
        val added = composition.added
        val resumed = composition.resumed
        val membershipChanged = added.isNotEmpty() || connection.committed.any { it !in all }
        val resets = pendingResets.filter { it in all && it !in added && it in connection.committed }
        pendingResets.removeAll { it !in all || it in added }
        if (!membershipChanged && resets.isEmpty()) {
            drainAllAcks()
            return
        }
        val requestId = ++connection.nextRequestId
        val body = try {
            buildControlBody(hello.connectionId, requestId, if (membershipChanged) all.values.toList() else null, resets.takeIf { it.isNotEmpty() })
        } catch (e: BusProtocolException) {
            fail(connection, BusFailure(BusFailureKind.PROTOCOL, e.message ?: "invalid control request"))
            return
        }
        pendingResets.removeAll(resets.toSet())
        for (key in added + resets) {
            val state = keys[key] ?: continue
            for (portKey in state.ports.values) {
                if (portKey.waiting && portKey.requestId == null) portKey.requestId = requestId
            }
        }
        val handle = try {
            transport.postControl(connection.endpoint, body, object : ControlSink {
                override fun response(status: Int, body: String) = post { onControlResponse(connection, requestId, status, body) }

                override fun failed(error: Throwable) = post {
                    if (isCurrent(connection) && connection.inFlight?.id == requestId) {
                        logMessage("bus control failed: ${error.message}")
                        lose(connection, BusLossReason.CONTROL)
                    }
                }
            })
        } catch (e: Exception) {
            logMessage("bus control could not be sent: ${e.message}")
            lose(connection, BusLossReason.CONTROL)
            return
        }
        connection.inFlight = InFlight(requestId, all.keys.toSet(), membershipChanged, added, resumed, resets.toSet(), handle)
    }

    private fun onControlResponse(connection: Connection, requestId: Long, status: Int, body: String) {
        if (!isCurrent(connection) || connection.inFlight?.id != requestId) return
        if (status in 200..299) {
            val ack = try {
                parseStrictJson(body) as? JsonObject
            } catch (_: BusProtocolException) {
                null
            }
            if (ack == null) {
                fail(connection, BusFailure(BusFailureKind.PROTOCOL, "control response is not JSON"))
                return
            }
            val echoed = ack.get("request_id")?.takeIf { it.isJsonPrimitive && it.asJsonPrimitive.isNumber }?.asBigDecimal
            val revision = ack.get("subscription_revision")?.takeIf { it.isJsonPrimitive && it.asJsonPrimitive.isNumber }?.asBigDecimal
            val revisionValue = runCatching { revision?.longValueExact() }.getOrNull()
            if (echoed == null || runCatching { echoed.longValueExact() }.getOrNull() != requestId || revisionValue == null || revisionValue < 0) {
                fail(connection, BusFailure(BusFailureKind.PROTOCOL, "control response does not echo the request"))
                return
            }
            onCommitted(connection, requestId, revisionValue)
            return
        }
        val inflight = connection.inFlight
        if (inflight != null && (inflight.replaces || inflight.resets.isNotEmpty()) && isKeyLevelRejection(status, body)) {
            deferRejection(connection, requestId, status)
            return
        }
        failControl(connection, requestId, status, settled = false)
    }

    private fun failControl(connection: Connection, requestId: Long, status: Int, settled: Boolean) {
        when (classifyBusStatus(status)) {
            BusStatusClass.AUTH -> fail(connection, BusFailure(BusFailureKind.AUTH, "control returned HTTP $status", status))
            BusStatusClass.UNSUPPORTED -> fail(connection, BusFailure(BusFailureKind.UNSUPPORTED, "control returned HTTP $status", status))
            BusStatusClass.REJECTED ->
                if (settled) {
                    fail(connection, BusFailure(BusFailureKind.CONTROL_REJECTED, "control rejected with HTTP $status", status))
                } else {
                    onRejected(connection, requestId, status)
                }
            BusStatusClass.RETRY -> lose(connection, BusLossReason.CONTROL)
        }
    }

    /**
     * A refused key refuses the whole control request atomically. The engine names the offending key in a
     * topic_error carrying the request id, so the request stays unresolved until that record (possibly
     * already seen) arrives; without it the refusal is a failure of the control channel.
     */
    private fun deferRejection(connection: Connection, requestId: Long, status: Int) {
        val inflight = connection.inFlight ?: return
        connection.inFlight = null
        for (key in inflight.resets) {
            if (key in keys) pendingResets.add(key)
        }
        if (connection.erroredRequests.remove(requestId)) {
            releaseRequestFences(requestId)
            scheduleFlush()
            return
        }
        val rejection = Rejection(requestId, status, null)
        rejection.timer = clock.schedule(options.rejectionGraceMs) {
            post {
                if (!isCurrent(connection) || connection.rejection?.token !== rejection.token) return@post
                connection.rejection = null
                failControl(connection, requestId, status, settled = true)
            }
        }
        connection.rejection = rejection
    }

    private fun releaseRequestFences(requestId: Long) {
        for (state in keys.values) {
            for (portKey in state.ports.values) {
                if (portKey.requestId == requestId) portKey.requestId = null
            }
        }
    }

    private fun onRejected(connection: Connection, requestId: Long, status: Int) {
        val inflight = connection.inFlight ?: return
        connection.inFlight = null
        for (key in inflight.resets) {
            if (key in keys) pendingResets.add(key)
        }
        for (state in keys.values) {
            for (portKey in state.ports.values) {
                if (portKey.requestId == requestId) portKey.requestId = null
            }
        }
        val all = composeInterests(connection).all
        if (all.keys == inflight.desired && inflight.resets.isEmpty()) {
            fail(connection, BusFailure(BusFailureKind.CONTROL_REJECTED, "control rejected with HTTP $status", status))
            return
        }
        scheduleFlush()
    }

    private fun onCommitted(connection: Connection, requestId: Long, revision: Long) {
        if (requestId <= connection.lastCommittedId) return
        val inflight = connection.inFlight
        if (inflight == null || inflight.id != requestId) return
        connection.lastCommittedId = requestId
        connection.inFlight = null
        inflight.cancel.cancel()
        connection.erroredRequests.remove(requestId)
        connection.committed = inflight.desired
        for (key in inflight.added + inflight.resets) {
            val state = keys[key] ?: continue
            state.physGate = maxOf(state.physGate, revision)
            state.freshSnapshot = false
            state.awaitingSnapshot = key !in inflight.resumed
            for (portKey in state.ports.values) {
                if (portKey.waiting && portKey.requestId == requestId) {
                    portKey.waiting = false
                    portKey.gate = revision
                    portKey.requestId = null
                }
            }
        }
        drainAllAcks()
        val held = connection.held
        connection.held = ArrayList()
        for (frame in held) onData(connection, frame)
        scheduleFlush()
    }

    private fun open(attachmentGeneration: Long) {
        val target = endpoint ?: return
        if (state == BusState.DISPOSED || generation.get() != attachmentGeneration) return
        state = BusState.CONNECTING
        val connection = Connection(attachmentGeneration, target, options.helloTimeoutMs, clock.now())
        conn = connection
        scheduleDeadline(connection, options.helloTimeoutMs)
        try {
            connection.stream = transport.openStream(target, object : StreamSink {
                override fun message(data: String) = post { onMessage(connection, data) }

                override fun activity() {
                    connection.lastActivity = clock.now()
                }

                override fun failed(error: Throwable) = post { onStreamFailed(connection, error) }

                override fun ended() = post {
                    if (isCurrent(connection)) {
                        lose(connection, if (connection.closing != null) BusLossReason.CLOSING else BusLossReason.CLOSED, connection.closing)
                    }
                }
            })
        } catch (e: Exception) {
            logMessage("bus stream could not be opened: ${e.message}")
            onStreamFailed(connection, e)
        }
    }

    private fun onStreamFailed(connection: Connection, error: Throwable) {
        if (!isCurrent(connection)) return
        when {
            error is BusProtocolException -> fail(connection, BusFailure(BusFailureKind.PROTOCOL, error.message ?: "protocol violation"))
            error is BusHttpException -> when (classifyBusStatus(error.status)) {
                BusStatusClass.AUTH -> fail(connection, BusFailure(BusFailureKind.AUTH, "event bus returned HTTP ${error.status}", error.status))
                BusStatusClass.UNSUPPORTED, BusStatusClass.REJECTED ->
                    fail(connection, BusFailure(BusFailureKind.UNSUPPORTED, "event bus returned HTTP ${error.status}", error.status))
                BusStatusClass.RETRY -> {
                    logMessage("bus stream failed to open: ${error.message}")
                    lose(connection, BusLossReason.ERROR)
                }
            }
            error is BusUnsupportedException -> fail(connection, BusFailure(BusFailureKind.UNSUPPORTED, error.message ?: "unsupported event bus"))
            else -> {
                logMessage("bus stream failed: ${error.message}")
                lose(connection, BusLossReason.ERROR)
            }
        }
    }

    private fun onMessage(connection: Connection, data: String) {
        if (!isCurrent(connection)) return
        connection.lastActivity = clock.now()
        try {
            val record = parseWireRecord(data)
            if (!connection.live) {
                if (record !is ControlRecord.Hello) throw BusProtocolException("the first record must be hello")
                onHello(connection, record)
                return
            }
            when (record) {
                is ControlRecord -> onControlRecord(connection, record)
                is DataEnvelope -> onData(connection, record)
            }
        } catch (e: BusProtocolException) {
            fail(connection, BusFailure(BusFailureKind.PROTOCOL, e.message ?: "protocol violation"))
        }
    }

    private fun onHello(connection: Connection, record: ControlRecord.Hello) {
        val identity = record.identity
        val matches = if (connection.endpoint.expect == BusEndpoint.Expect.DAEMON) identity.kind == "daemon" else !identity.projectId.isNullOrEmpty()
        if (!matches) {
            fail(connection, BusFailure(BusFailureKind.IDENTITY_MISMATCH, "expected a ${connection.endpoint.expect.name.lowercase()} event bus, got ${identity.kind}"))
            return
        }
        connection.hello = record
        connection.live = true
        state = BusState.LIVE
        retries = 0
        failedAttempts = 0
        connection.deadlineMs = record.heartbeatDeadlineMs
        connection.lastActivity = clock.now()
        scheduleDeadline(connection, connection.deadlineMs)
        for (port in ports.toList()) {
            if (port.ready) port.deliver(record)
        }
        notify { lifecycle.connected(record) }
        scheduleFlush()
    }

    private fun onControlRecord(connection: Connection, record: ControlRecord) {
        when (record) {
            is ControlRecord.Hello -> throw BusProtocolException("hello may only open a connection")
            is ControlRecord.Heartbeat -> broadcast(record, viewsOnly = true)
            is ControlRecord.SubscriptionAck -> onCommitted(connection, record.requestId, record.subscriptionRevision)
            is ControlRecord.TopicError -> onTopicError(record)
            is ControlRecord.Closing -> {
                if (record.code == ErrorCode.UNAUTHORIZED || record.code == ErrorCode.REVOKED) {
                    fail(connection, BusFailure(BusFailureKind.AUTH, "event bus closed: ${record.code.wire}", authorityClosing = true), record.code)
                } else {
                    connection.closing = record.code
                    broadcast(record, viewsOnly = true)
                }
            }
        }
    }

    private fun broadcast(record: ControlRecord, viewsOnly: Boolean) {
        for (port in ports.toList()) {
            if (port.ready && (!viewsOnly || port.view)) port.deliver(record)
        }
    }

    private fun onTopicError(error: ControlRecord.TopicError) {
        val connection = conn
        val refused = error.requestId?.takeIf { id ->
            connection != null && (connection.inFlight?.id == id || connection.rejection?.requestId == id)
        }
        if (connection != null && refused != null) connection.erroredRequests.add(refused)
        applyTopicError(error, correlatedRefusal = refused != null)
        val rejection = connection?.rejection
        if (connection != null && refused != null && rejection != null && rejection.requestId == refused) {
            rejection.timer?.cancel()
            connection.rejection = null
            connection.erroredRequests.remove(refused)
            releaseRequestFences(refused)
            scheduleFlush()
        }
    }

    private fun applyTopicError(error: ControlRecord.TopicError, correlatedRefusal: Boolean) {
        val key = error.key
        val state = keys[key]
        val terminal = error.code != ErrorCode.UNAVAILABLE && error.code != ErrorCode.SLOW_CONSUMER
        val currentPorts = state?.ports?.toMap().orEmpty()
        val voided = LinkedHashMap<BusPort, Set<Long>>()
        val affected = if (terminal && correlatedRefusal) ports.toList() else currentPorts.keys.toList()
        for (port in affected) {
            val dependencies = port.waiting.filter { key in it.keys }
            val portKey = currentPorts[port]
            if (portKey == null && dependencies.isEmpty()) continue
            val correlated = error.requestId != null && portKey?.waiting == true && portKey.requestId == error.requestId
            val requests = if (terminal) dependencies else if (correlated) dependencies.take(1) else emptyList()
            if (terminal && requests.isNotEmpty()) voided[port] = requests.map { it.requestId }.toSet()
            if (port.ready) {
                if (requests.isEmpty()) port.deliver(ControlRecord.TopicError(error.topic, error.scope, error.code, null))
                for (request in requests) port.deliver(ControlRecord.TopicError(error.topic, error.scope, error.code, request.requestId))
            }
        }
        if (terminal) voidRequests(voided)
        if (error.code == ErrorCode.UNAVAILABLE) return
        if (error.code == ErrorCode.SLOW_CONSUMER) {
            state?.let(::resync)
            return
        }
        for (port in currentPorts.keys) releaseKey(port, key)
        drainAllAcks()
        scheduleFlush()
    }

    /**
     * A view's request that names a refused key is void as a whole: it is never acknowledged, and the keys it
     * newly added are released so the view's next request acquires them afresh (snapshots follow its ack).
     */
    private fun voidRequests(voided: Map<BusPort, Set<Long>>) {
        for ((port, requestIds) in voided) {
            val rejected = port.waiting.filter { it.requestId in requestIds }
            port.waiting.removeAll(rejected.toSet())
            if (!port.view) continue
            for (entry in rejected) for (added in entry.added) {
                if (port.waiting.none { it.requestId > entry.requestId && added in it.keys }) releaseKey(port, added)
            }
        }
    }

    private fun onData(connection: Connection, frame: DataEnvelope) {
        val key = frame.key
        val state = keys[key] ?: return
        val inflight = connection.inFlight
        if (inflight != null && (key in inflight.added || key in inflight.resets)) {
            if (connection.held.size >= MAX_HELD_FRAMES) throw BusProtocolException("too many frames arrived before the control commit")
            connection.held.add(frame)
            return
        }
        if (frame.subscriptionRevision < state.physGate) return
        when (frame.type) {
            DataType.SNAPSHOT_BEGIN -> {
                state.assembler.begin(frame)
                fanOut(state, frame, null)
            }
            DataType.SNAPSHOT_CHUNK -> {
                state.assembler.chunk(frame)
                fanOut(state, frame, null)
            }
            DataType.SNAPSHOT_END -> {
                val value = state.assembler.end(frame)
                state.cursor = Cursor(frame.epoch, frame.seqValue)
                state.awaitingSnapshot = false
                fanOut(state, frame, frame.copy(type = DataType.SNAPSHOT, payload = value))
            }
            DataType.SNAPSHOT -> {
                state.assembler.reset()
                state.cursor = Cursor(frame.epoch, frame.seqValue)
                state.awaitingSnapshot = false
                fanOut(state, frame, null)
            }
            DataType.GAP -> {
                state.assembler.reset()
                state.cursor = null
                state.awaitingSnapshot = true
                fanOut(state, frame, null)
            }
            DataType.UNAVAILABLE -> {
                state.assembler.reset()
                state.cursor = Cursor(frame.epoch, frame.seqValue)
                state.awaitingSnapshot = false
                fanOut(state, frame, null)
            }
            DataType.DELTA -> {
                if (state.awaitingSnapshot) return
                val seq = frame.seqValue
                val cursor = state.cursor
                if (cursor != null && cursor.epoch == frame.epoch && seq <= cursor.seq) return
                if (cursor == null || cursor.epoch != frame.epoch || seq != cursor.seq + 1UL || state.assembler.active()) {
                    resync(state)
                    return
                }
                state.cursor = Cursor(frame.epoch, seq)
                fanOut(state, frame, null)
            }
        }
    }

    private fun resync(state: KeyState) {
        state.assembler.reset()
        state.cursor = null
        state.awaitingSnapshot = true
        for (portKey in state.ports.values) portKey.awaitingSnapshot = true
        requestSnapshot(state)
        scheduleFlush()
    }

    private fun fanOut(state: KeyState, frame: DataEnvelope, assembled: DataEnvelope?) {
        for ((port, portKey) in state.ports.entries.toList()) {
            if (!port.ready || portKey.waiting) continue
            val gate = portKey.gate
            if (gate != null && frame.subscriptionRevision < gate) continue
            val out: DataEnvelope? = when {
                port.view -> frame
                frame.type == DataType.SNAPSHOT || frame.type == DataType.DELTA || frame.type == DataType.UNAVAILABLE || frame.type == DataType.GAP -> frame
                frame.type == DataType.SNAPSHOT_END -> assembled
                else -> null
            }
            if (out == null) continue
            val inSequence = out.type == DataType.SNAPSHOT_CHUNK || out.type == DataType.SNAPSHOT_END
            if (inSequence) {
                val sequenceRevision = portKey.sequenceRevision ?: continue
                if (sequenceRevision != port.ackedRevision) {
                    portKey.sequenceRevision = null
                    portKey.awaitingSnapshot = true
                    requestSnapshot(state)
                    scheduleFlush()
                    continue
                }
            }
            if (portKey.awaitingSnapshot && out.type != DataType.GAP) {
                val startsState = out.type == DataType.SNAPSHOT || out.type == DataType.UNAVAILABLE ||
                    (port.view && out.type == DataType.SNAPSHOT_BEGIN)
                if (!startsState) continue
                portKey.awaitingSnapshot = false
            }
            if (out.type == DataType.GAP) {
                portKey.awaitingSnapshot = true
                portKey.sequenceRevision = null
            }
            if (out.type == DataType.SNAPSHOT_BEGIN) portKey.sequenceRevision = port.ackedRevision
            if (out.type == DataType.SNAPSHOT_END) portKey.sequenceRevision = null
            port.deliver(out.copy(subscriptionRevision = port.ackedRevision))
        }
    }

    private fun isCurrent(connection: Connection): Boolean =
        conn === connection && connection.generation == generation.get() &&
            state != BusState.DISPOSED && state != BusState.FAILED && state != BusState.IDLE

    private fun scheduleDeadline(connection: Connection, delayMs: Long) {
        connection.timer?.cancel()
        val token = Any()
        connection.timerToken = token
        connection.timer = clock.schedule(delayMs) {
            post {
                if (connection.timerToken !== token) return@post
                connection.timer = null
                connection.timerToken = null
                if (!isCurrent(connection)) return@post
                val idle = clock.now() - connection.lastActivity
                if (idle >= connection.deadlineMs) {
                    lose(connection, BusLossReason.LIVENESS)
                } else {
                    scheduleDeadline(connection, connection.deadlineMs - idle)
                }
            }
        }
    }

    private fun teardown(connection: Connection) {
        connection.timer?.cancel()
        connection.timer = null
        connection.timerToken = null
        connection.inFlight?.cancel?.cancel()
        connection.inFlight = null
        connection.rejection?.timer?.cancel()
        connection.rejection = null
        connection.erroredRequests.clear()
        connection.held = ArrayList()
        connection.stream?.cancel()
        connection.stream = null
    }

    private fun stopConnection() {
        reconnectTimer?.cancel()
        reconnectTimer = null
        reconnectToken = null
        val connection = conn
        conn = null
        if (connection != null) teardown(connection)
    }

    /** Keeps cursors for a transport-level reconnect; a key with an open snapshot restarts without one. */
    private fun resetPhysical(keepCursors: Boolean) {
        pendingResets.clear()
        flushScheduled = false
        for (state in keys.values) {
            state.freshSnapshot = state.freshSnapshot || state.awaitingSnapshot || state.assembler.active() ||
                state.ports.values.any { it.awaitingSnapshot }
            state.assembler.reset()
            state.physGate = 0
            state.awaitingSnapshot = false
            if (!keepCursors) state.cursor = null
            for (portKey in state.ports.values) {
                portKey.gate = null
                if (portKey.waiting) portKey.requestId = null
            }
        }
    }

    private fun lose(connection: Connection, reason: BusLossReason, code: ErrorCode? = null) {
        if (!isCurrent(connection)) return
        val wasLive = connection.live
        val announced = connection.closing != null
        teardown(connection)
        conn = null
        resetPhysical(keepCursors = true)
        if (wasLive) {
            failedAttempts = 0
            if (!announced) broadcast(ControlRecord.Closing(code ?: ErrorCode.UNAVAILABLE), viewsOnly = true)
            state = BusState.BACKOFF
            notify { lifecycle.lost(BusLost(reason, code, willRetry = true)) }
        } else {
            failedAttempts += 1
        }
        if (conn != null || (state != BusState.BACKOFF && state != BusState.CONNECTING)) return
        scheduleReconnect(connection.generation)
    }

    private fun scheduleReconnect(attachmentGeneration: Long) {
        if (attachmentGeneration != generation.get()) return
        if (failedAttempts >= options.escalateAfter) {
            fail(null, BusFailure(BusFailureKind.UNREACHABLE, "event bus unreachable after $failedAttempts attempts"))
            return
        }
        val ceiling = minOf(options.reconnectCapMs.toDouble(), options.reconnectBaseMs * Math.pow(2.0, retries.toDouble()))
        retries += 1
        val delay = maxOf(1L, Math.round(ceiling * (0.5 + 0.5 * clock.random())))
        state = BusState.BACKOFF
        val token = Any()
        reconnectToken = token
        reconnectTimer = clock.schedule(delay) {
            post {
                if (reconnectToken !== token || generation.get() != attachmentGeneration) return@post
                reconnectTimer = null
                reconnectToken = null
                if (state == BusState.BACKOFF) open(attachmentGeneration)
            }
        }
    }

    private fun fail(connection: Connection?, failure: BusFailure, closingCode: ErrorCode? = null) {
        if (connection != null && !isCurrent(connection)) return
        if (state == BusState.FAILED || state == BusState.DISPOSED) return
        stopConnection()
        state = BusState.FAILED
        val code = closingCode ?: if (failure.kind == BusFailureKind.AUTH) ErrorCode.UNAUTHORIZED else ErrorCode.UNAVAILABLE
        val closing = ControlRecord.Closing(code)
        terminalFrame = closing
        broadcast(closing, viewsOnly = true)
        notify { lifecycle.failed(failure) }
    }

    private fun notify(callback: () -> Unit) {
        try {
            callback()
        } catch (e: Throwable) {
            logMessage("bus lifecycle callback failed: ${e.message}")
        }
    }
}
