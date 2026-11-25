package com.smallcloud.refactai.eventbus

import com.google.gson.JsonArray
import com.google.gson.JsonElement
import com.google.gson.JsonObject
import com.google.gson.JsonPrimitive
import com.smallcloud.refactai.lsp.IndexingClientState
import com.smallcloud.refactai.lsp.IndexingRefreshResult
import com.smallcloud.refactai.lsp.LSPCapabilities
import com.smallcloud.refactai.lsp.LSPModelInfo
import com.smallcloud.refactai.lsp.decodeIndexingClientState

data class EngineIdentity(val instanceId: String, val projectId: String, val version: String)

enum class WorkerState(val wire: String) {
    STARTING("starting"),
    READY("ready"),
    DRAINING("draining"),
    OFFLINE("offline");

    companion object {
        fun fromWire(value: String): WorkerState? = values().firstOrNull { it.wire == value }
    }
}

data class WorkerHealth(val state: WorkerState, val instanceId: String?)

/** A notification the engine publishes on the project's notifications topic. */
sealed class BusNotification {
    abstract val chatId: String
    abstract val toolCallId: String
    internal abstract val identity: String

    data class TaskDone(
        override val chatId: String,
        override val toolCallId: String,
        val summary: String?,
        val knowledgePath: String?,
    ) : BusNotification() {
        override val identity: String get() = "task_done\u001f$chatId\u001f$toolCallId\u001f${summary.orEmpty()}"
    }

    /** [wire] is the notification exactly as the engine published it (snake_case fields). */
    data class AskQuestions(
        override val chatId: String,
        override val toolCallId: String,
        val askedAtMs: Long?,
        val wire: JsonObject,
    ) : BusNotification() {
        override val identity: String get() = "ask_questions\u001f$chatId\u001f$toolCallId\u001f${askedAtMs ?: ""}"
    }
}

val NATIVE_TOPICS: List<String> = listOf(
    Topics.ENGINE_IDENTITY,
    Topics.WORKER_HEALTH,
    Topics.WORKSPACE_INDEXING,
    Topics.CATALOG_CAPS,
    Topics.CATALOG_CUSTOMIZATION,
    Topics.NOTIFICATIONS,
)

private const val MAX_SEEN_NOTIFICATIONS = 512

private fun JsonElement?.requireObject(what: String): JsonObject = this as? JsonObject ?: throw BusProtocolException("$what must be an object")

private fun JsonElement?.requireString(what: String): String {
    val primitive = this as? JsonPrimitive
    if (primitive == null || !primitive.isString) throw BusProtocolException("$what must be a string")
    return primitive.asString
}

/** Unwraps a client-state projection: a one-section snapshot, or a single section change. */
internal fun decodeClientStateSection(payload: JsonElement, section: String): JsonElement {
    val envelope = payload.requireObject("client state")
    if ((envelope.get("schema_version") as? JsonPrimitive)?.takeIf { it.isNumber }?.asInt != 1) {
        throw BusProtocolException("Unsupported client state schema")
    }
    if (envelope.has("sections")) {
        val sections = envelope.get("sections").requireObject("client state sections")
        return sections.get(section) ?: throw BusProtocolException("Client state snapshot has no $section section")
    }
    if (envelope.get("section")?.let { (it as? JsonPrimitive)?.takeIf { p -> p.isString }?.asString } != section || !envelope.has("value")) {
        throw BusProtocolException("Client state change is not for $section")
    }
    return envelope.get("value")
}

internal fun decodeCaps(value: JsonElement): LSPCapabilities? {
    if (value.isJsonNull) return null
    val caps = value.requireObject("caps")
    val models = caps.get("chat_models").requireObject("caps.chat_models")
    val default = caps.get("chat_default_model").requireString("caps.chat_default_model")
    return LSPCapabilities(
        codeChatDefaultModel = default,
        codeChatModels = models.keySet().associateWith { LSPModelInfo("", 0, emptyList(), emptyMap(), false, null) },
    )
}

internal fun decodeCustomization(value: JsonElement): JsonObject {
    val custom = value.requireObject("customization")
    for (field in listOf("system_prompts", "toolbox_commands", "code_lens")) {
        custom.get(field).requireObject("customization.$field")
    }
    return custom
}

internal fun decodeEngineIdentity(value: JsonElement): EngineIdentity {
    val identity = value.requireObject("engine identity")
    if (identity.get("kind").requireString("identity.kind") != "worker") throw BusProtocolException("Invalid engine identity")
    return EngineIdentity(
        instanceId = identity.get("instance_id").requireString("identity.instance_id"),
        projectId = identity.get("project_id").requireString("identity.project_id"),
        version = identity.get("version").requireString("identity.version"),
    )
}

internal fun decodeWorkerHealth(value: JsonElement): WorkerHealth {
    val health = value.requireObject("worker health")
    val state = WorkerState.fromWire(health.get("state").requireString("worker health state"))
        ?: throw BusProtocolException("Invalid worker health state")
    val instance = health.get("instance_id")
    val instanceId = when {
        instance == null || instance.isJsonNull -> null
        else -> instance.requireString("worker health instance")
    }
    return WorkerHealth(state, instanceId)
}

internal fun decodeNotification(value: JsonElement): BusNotification? {
    val json = value.requireObject("notification")
    return when (json.get("type").requireString("notification.type")) {
        "task_done" -> BusNotification.TaskDone(
            chatId = json.get("chat_id").requireString("notification.chat_id"),
            toolCallId = json.get("tool_call_id").requireString("notification.tool_call_id"),
            summary = json.get("summary")?.takeIf { !it.isJsonNull }?.requireString("notification.summary"),
            knowledgePath = json.get("knowledge_path")?.takeIf { !it.isJsonNull }?.requireString("notification.knowledge_path"),
        )
        "ask_questions" -> BusNotification.AskQuestions(
            chatId = json.get("chat_id").requireString("notification.chat_id"),
            toolCallId = json.get("tool_call_id").requireString("notification.tool_call_id"),
            askedAtMs = json.get("asked_at_ms")?.takeIf { !it.isJsonNull }?.let { (it as? JsonPrimitive)?.takeIf { p -> p.isNumber }?.asLong },
            wire = json,
        )
        else -> null
    }
}

/**
 * The native side of the engine's state: identity, worker health, indexing, caps, customization and
 * notifications, read through the shared bus connection instead of per-route requests. All mutation runs on
 * the owner's serial executor; the getters are safe from any thread.
 */
class NativeBusState(
    private val owner: BusOwner,
    private val sink: Sink,
    private val log: (String) -> Unit = {},
) {
    interface Sink {
        fun identity(value: EngineIdentity?) {}
        fun health(value: WorkerHealth?) {}
        fun indexing(value: IndexingClientState?) {}
        fun caps(value: LSPCapabilities?) {}
        fun customization(value: JsonObject?) {}
        fun notification(event: BusNotification) {}
    }

    private val port: BusPort = owner.openPort("native", false) { frame -> onFrame(frame) }

    @Volatile
    private var latestIndexing: IndexingClientState? = null

    @Volatile
    private var latestCaps: LSPCapabilities? = null

    @Volatile
    private var latestCustomization: JsonObject? = null

    @Volatile
    private var latestIdentity: EngineIdentity? = null

    @Volatile
    private var latestHealth: WorkerHealth? = null

    private var projectId: String? = null
    private var requestId = 0L
    private var refreshPending: Pair<Long, (IndexingRefreshResult) -> Unit>? = null
    private val resetRequested = HashSet<TopicKey>()
    private var notificationsBaselined = false
    private val seenNotifications = LinkedHashSet<String>()

    fun indexing(): IndexingClientState? = latestIndexing
    fun caps(): LSPCapabilities? = latestCaps
    fun customization(): JsonObject? = latestCustomization
    fun identity(): EngineIdentity? = latestIdentity
    fun health(): WorkerHealth? = latestHealth

    /** Explicit Refresh: a targeted resync that republishes the cached indexing projection. */
    fun refreshIndexing(report: (IndexingRefreshResult) -> Unit) {
        owner.post {
            if (refreshPending != null) return@post
            val project = projectId
            val key = project?.let { TopicKey(Topics.WORKSPACE_INDEXING, Scope.Project(it)) }
            if (key == null || owner.status() != BusState.LIVE || key !in port.interests) {
                report(IndexingRefreshResult.UNAVAILABLE)
                return@post
            }
            val id = ++requestId
            refreshPending = id to report
            port.control(ControlMessage(id, null, listOf(key)))
        }
    }

    fun connectionLost() {
        val generation = owner.attachmentGeneration()
        owner.post {
            if (owner.attachmentGeneration() != generation) return@post
            projectId?.let { owner.requireFreshSnapshot(TopicKey(Topics.WORKSPACE_INDEXING, Scope.Project(it))) }
            unavailable(Topics.WORKSPACE_INDEXING)
        }
    }

    /** Forgets cached projections; the next hello subscribes again. */
    fun detached() {
        owner.post {
            projectId = null
            refreshPending?.second?.invoke(IndexingRefreshResult.UNAVAILABLE)
            refreshPending = null
            resetRequested.clear()
            notificationsBaselined = false
            seenNotifications.clear()
            publishAll()
        }
    }

    fun dispose() {
        owner.post { refreshPending = null }
        port.dispose()
    }

    private fun publishAll() {
        val hadIndexing = latestIndexing != null
        val hadCaps = latestCaps != null
        val hadCustomization = latestCustomization != null
        val hadIdentity = latestIdentity != null
        val hadHealth = latestHealth != null
        latestIndexing = null
        latestCaps = null
        latestCustomization = null
        latestIdentity = null
        latestHealth = null
        if (hadIndexing) sink.indexing(null)
        if (hadCaps) sink.caps(null)
        if (hadCustomization) sink.customization(null)
        if (hadIdentity) sink.identity(null)
        if (hadHealth) sink.health(null)
    }

    private fun onFrame(frame: WireRecord) {
        when (frame) {
            is ControlRecord -> onControl(frame)
            is DataEnvelope -> try {
                onData(frame)
            } catch (e: RuntimeException) {
                log("client state ${frame.topic} could not be applied: ${e.message}")
                resync(frame)
            } catch (e: BusProtocolException) {
                log("client state ${frame.topic} could not be applied: ${e.message}")
                resync(frame)
            }
        }
    }

    private fun onControl(frame: ControlRecord) {
        when (frame) {
            is ControlRecord.Hello -> {
                val project = frame.identity.projectId ?: return
                if (projectId != project) {
                    projectId = project
                    port.control(
                        ControlMessage(
                            ++requestId,
                            NATIVE_TOPICS.map { Interest(TopicKey(it, Scope.Project(project))) },
                            null,
                        ),
                    )
                }
            }
            is ControlRecord.SubscriptionAck -> {
                val pending = refreshPending
                if (pending != null && pending.first == frame.requestId) {
                    refreshPending = null
                    pending.second(IndexingRefreshResult.CHECKED)
                }
            }
            is ControlRecord.TopicError -> {
                val pending = refreshPending
                if (pending != null && frame.requestId == pending.first) {
                    refreshPending = null
                    pending.second(IndexingRefreshResult.FAILED)
                }
                unavailable(frame.topic)
            }
            else -> Unit
        }
    }

    private fun onData(frame: DataEnvelope) {
        when (frame.type) {
            DataType.GAP -> return
            DataType.UNAVAILABLE -> {
                unavailable(frame.topic)
                return
            }
            DataType.SNAPSHOT, DataType.DELTA -> Unit
            else -> return
        }
        val snapshot = frame.type == DataType.SNAPSHOT
        when (frame.topic) {
            Topics.WORKSPACE_INDEXING -> {
                latestIndexing = decodeIndexingClientState(decodeClientStateSection(frame.payload, "indexing"))
                sink.indexing(latestIndexing)
            }
            Topics.CATALOG_CAPS -> {
                latestCaps = decodeCaps(decodeClientStateSection(frame.payload, "caps"))
                sink.caps(latestCaps)
            }
            Topics.CATALOG_CUSTOMIZATION -> {
                latestCustomization = decodeCustomization(frame.payload)
                sink.customization(latestCustomization)
            }
            Topics.ENGINE_IDENTITY -> {
                latestIdentity = decodeEngineIdentity(frame.payload)
                sink.identity(latestIdentity)
            }
            Topics.WORKER_HEALTH -> {
                latestHealth = decodeWorkerHealth(frame.payload)
                sink.health(latestHealth)
            }
            Topics.NOTIFICATIONS -> applyNotifications(frame.payload, snapshot)
            else -> return
        }
        resetRequested.remove(frame.key)
    }

    /**
     * The first snapshot of an attachment is the baseline: what the engine already retained is not announced
     * again. Later snapshots (after a gap) and every delta announce what has not been seen yet.
     */
    private fun applyNotifications(payload: JsonElement, snapshot: Boolean) {
        val events = if (snapshot) {
            val list = payload.requireObject("notifications").get("notifications") as? JsonArray
                ?: throw BusProtocolException("notifications snapshot has no list")
            list.mapNotNull { decodeNotification(it) }
        } else {
            listOfNotNull(decodeNotification(payload))
        }
        val announce = !snapshot || notificationsBaselined
        for (event in events) {
            if (!seenNotifications.add(event.identity)) continue
            while (seenNotifications.size > MAX_SEEN_NOTIFICATIONS) seenNotifications.remove(seenNotifications.first())
            if (announce) sink.notification(event)
        }
        if (snapshot) notificationsBaselined = true
    }

    private fun unavailable(topic: String) {
        when (topic) {
            Topics.WORKSPACE_INDEXING -> if (latestIndexing != null) { latestIndexing = null; sink.indexing(null) }
            Topics.CATALOG_CAPS -> if (latestCaps != null) { latestCaps = null; sink.caps(null) }
            Topics.CATALOG_CUSTOMIZATION -> if (latestCustomization != null) { latestCustomization = null; sink.customization(null) }
            Topics.ENGINE_IDENTITY -> if (latestIdentity != null) { latestIdentity = null; sink.identity(null) }
            Topics.WORKER_HEALTH -> if (latestHealth != null) { latestHealth = null; sink.health(null) }
        }
    }

    /** One targeted reset per key until a payload decodes again; there is no polling fallback. */
    private fun resync(frame: DataEnvelope) {
        val key = frame.key
        if (!resetRequested.add(key)) return
        port.control(ControlMessage(++requestId, null, listOf(key)))
    }
}
