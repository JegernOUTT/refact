package com.smallcloud.refactai.eventbus

import com.google.gson.JsonArray
import com.google.gson.JsonElement
import com.google.gson.JsonObject
import com.google.gson.JsonParser
import java.net.URI
import java.nio.file.Files
import java.nio.file.Path
import java.util.concurrent.Executor

object Fixtures {
    val corpus: JsonObject by lazy {
        val path = Path.of("../../refact-agent/engine/crates/refact-runtime-api/fixtures/event-bus-v1.json")
            .toAbsolutePath().normalize()
        check(Files.isRegularFile(path)) { "Missing authoritative engine event-bus fixture: $path" }
        Files.newBufferedReader(path).use { JsonParser.parseReader(it).asJsonObject }
    }

    fun record(topic: String, type: String, seq: String? = null): JsonObject =
        corpus.getAsJsonArray("records").map { it.asJsonObject }
            .first { it.get("topic").asString == topic && it.get("type").asString == type && (seq == null || it.get("seq")?.asString == seq) }
            .deepCopy()
}

fun json(text: String): JsonObject = JsonParser.parseString(text).asJsonObject

fun key(topic: String, chat: String? = null, project: String = "project-fixture"): TopicKey =
    TopicKey(topic, Scope.Project(project, chatId = chat))

val ROOTS = key("workspace.roots")
val THREAD = key("chat.thread", "chat-fixture")
val SKILLS = key("chat.skills", "chat-fixture")
val ROOTS_VALUE: JsonObject = json("""{"workspace_roots":["/fixture"],"project_root":"/fixture"}""")

fun frame(topic: TopicKey, type: String, seq: String, revision: Long, payload: JsonElement, epoch: String = "a"): JsonObject =
    JsonObject().also {
        it.addProperty("v", 1)
        it.addProperty("topic", topic.topic)
        it.add("scope", topic.scope.toJson())
        it.addProperty("epoch", epoch)
        it.addProperty("seq", seq)
        it.addProperty("subscription_revision", revision)
        it.addProperty("type", type)
        it.add("payload", payload)
    }

fun busRecord(type: String, payload: JsonObject): JsonObject = JsonObject().also {
    it.addProperty("v", 1)
    it.addProperty("topic", "_bus")
    it.addProperty("type", type)
    it.add("payload", payload)
}

fun topicError(topic: TopicKey, code: String, requestId: Long? = null): JsonObject =
    busRecord("topic_error", JsonObject().also {
        it.addProperty("topic", topic.topic)
        it.add("scope", topic.scope.toJson())
        it.addProperty("code", code)
        requestId?.let { id -> it.addProperty("request_id", id) }
    })

fun closing(code: String): JsonObject = busRecord("closing", JsonObject().also { it.addProperty("code", code) })

class ManualClock : BusClock {
    var time = 0L
    var randomValue = 1.0
    private var nextId = 0L

    private class Timer(val id: Long, val at: Long, val task: Runnable)

    private val timers = ArrayList<Timer>()

    override fun now() = time
    override fun random() = randomValue
    override fun schedule(delayMs: Long, task: Runnable): Cancellable {
        val timer = Timer(++nextId, time + delayMs, task)
        timers.add(timer)
        return Cancellable { timers.remove(timer) }
    }

    fun pending() = timers.size
    fun delays(): List<Long> = timers.map { it.at - time }.sorted()

    fun advance(ms: Long) {
        val target = time + ms
        while (true) {
            val due = timers.filter { it.at <= target }.minWithOrNull(compareBy({ it.at }, { it.id })) ?: break
            timers.remove(due)
            time = maxOf(time, due.at)
            due.task.run()
        }
        time = target
    }
}

class FakeStream(val index: Int, private val sink: StreamSink) : Cancellable {
    var closed = false

    fun push(vararg records: JsonObject) = records.forEach { sink.message(it.toString()) }
    fun pushRaw(data: String) = sink.message(data)
    fun end() = sink.ended()
    fun fail(error: Throwable) = sink.failed(error)
    override fun cancel() {
        closed = true
    }
}

class FakeControl(val body: String, private val sink: ControlSink) : Cancellable {
    val request: JsonObject = json(body)
    var cancelled = false

    val requestId: Long get() = request.get("request_id").asLong
    val connectionId: String get() = request.get("connection_id").asString
    val replace: List<JsonObject>? get() = request.getAsJsonArray("replace")?.map { it.asJsonObject }
    val reset: List<JsonObject>? get() = request.getAsJsonArray("reset")?.map { it.asJsonObject }
    val replacedTopics: List<String> get() = replace.orEmpty().map { it.get("topic").asString }

    fun cursorOf(topic: String): JsonObject? = replace.orEmpty().first { it.get("topic").asString == topic }.getAsJsonObject("cursor")

    fun respond(status: Int, body: JsonElement) = sink.response(status, body.toString())
    fun respondRaw(status: Int, body: String) = sink.response(status, body)
    fun failWith(error: Throwable) = sink.failed(error)
    override fun cancel() {
        cancelled = true
    }
}

enum class AckMode { STREAM_FIRST, HTTP_FIRST, OFF }

/** Stands in for the engine: records every stream and control request and acknowledges controls like the hub. */
class FakeBusTransport : BusTransport {
    val streams = ArrayList<FakeStream>()
    val controls = ArrayList<FakeControl>()
    var ackMode = AckMode.STREAM_FIRST
    var openError: ((Int) -> Throwable?)? = null
    val revisions = HashMap<String, Long>()
    private val connections = HashMap<String, FakeStream>()
    var streamEndpoints = ArrayList<BusEndpoint>()
    var controlEndpoints = ArrayList<BusEndpoint>()

    override fun openStream(endpoint: BusEndpoint, sink: StreamSink): Cancellable {
        val stream = FakeStream(streams.size, sink)
        streams.add(stream)
        streamEndpoints.add(endpoint)
        openError?.invoke(stream.index)?.let { sink.failed(it) }
        return stream
    }

    override fun postControl(endpoint: BusEndpoint, body: String, sink: ControlSink): Cancellable {
        val control = FakeControl(body, sink)
        controls.add(control)
        controlEndpoints.add(endpoint)
        if (ackMode != AckMode.OFF) ack(control)
        return control
    }

    fun hello(
        stream: FakeStream,
        kind: String = "worker",
        projectId: String? = if (kind == "worker") "project-fixture" else null,
        nonce: String? = null,
        deadlineMs: Long = 45_000,
        connectionId: String = "00000000-0000-4000-8000-${(stream.index + 1).toString().padStart(12, '0')}",
    ): String {
        connections[connectionId] = stream
        val identity = JsonObject().also {
            it.addProperty("kind", kind)
            it.addProperty("instance_id", "instance-fixture")
            projectId?.let { id -> it.addProperty("project_id", id) }
            nonce?.let { value -> it.addProperty("launch_nonce", value) }
        }
        stream.push(
            busRecord("hello", JsonObject().also {
                it.addProperty("connection_id", connectionId)
                it.add("identity", identity)
                it.addProperty("heartbeat_interval_ms", 15_000)
                it.addProperty("heartbeat_deadline_ms", deadlineMs)
            }),
        )
        return connectionId
    }

    fun ack(control: FakeControl) {
        val id = control.connectionId
        val revision = (revisions[id] ?: 0L) + 1
        revisions[id] = revision
        val ack = JsonObject().also {
            it.addProperty("request_id", control.requestId)
            it.addProperty("subscription_revision", revision)
        }
        val record = busRecord("subscription_ack", ack)
        if (ackMode == AckMode.HTTP_FIRST) {
            control.respond(200, ack)
            connections[id]?.push(record)
        } else {
            connections[id]?.push(record)
            control.respond(200, ack)
        }
    }

    fun revisionOf(connectionId: String) = revisions[connectionId] ?: 0L
}

class Harness(
    reconnectBaseMs: Long = RECONNECT_BASE_MS,
    reconnectCapMs: Long = RECONNECT_CAP_MS,
    escalateAfter: Int = RECONNECT_ESCALATE_AFTER,
    executor: Executor = Executor { it.run() },
) {
    val clock = ManualClock()
    val transport = FakeBusTransport()
    val events = ArrayList<String>()
    val logs = ArrayList<String>()
    val endpoint = BusEndpoint.project(URI("http://127.0.0.1:8488/p/project-fixture/"), "daemon-token")
    val owner = BusOwner(
        transport,
        object : BusLifecycle {
            override fun connected(hello: ControlRecord.Hello) {
                events.add("connected")
            }

            override fun lost(event: BusLost) {
                events.add("lost:${event.reason.name.lowercase()}")
            }

            override fun failed(failure: BusFailure) {
                events.add("failed:${failure.kind.name.lowercase()}")
            }
        },
        BusOwnerOptions(reconnectBaseMs, reconnectCapMs, escalateAfter, log = { logs.add(it) }),
        executor = executor,
        clock = clock,
    )

    class Connected(val stream: FakeStream, val connectionId: String)

    fun connect(kind: String = "worker", nonce: String? = null): Connected {
        owner.attach(endpoint)
        val stream = transport.streams.last()
        val id = transport.hello(stream, kind = kind, nonce = nonce)
        return Connected(stream, id)
    }
}

/** One embedded page as the IDE bridge sees it. */
class TestView(owner: BusOwner, name: String = "view") {
    val posted = ArrayList<JsonObject>()
    val logs = ArrayList<String>()
    private var openId = 0L
    private var tuple: JsonObject? = null
    private var connectionId: String? = null
    val relay = ViewRelay(owner, { raw ->
        val message = json(raw)
        when (message.get("type").asString) {
            BUS_OPENED_MESSAGE -> tuple = message
            BUS_ATTACHMENT_MESSAGE -> { tuple = null; connectionId = null }
            BUS_FRAME_MESSAGE -> {
                val payload = message.getAsJsonObject("payload")
                if (payload.get("type").asString == "hello") connectionId = payload.getAsJsonObject("payload").get("connection_id").asString
                posted.add(payload)
            }
        }
        true
    }, { logs.add(it) }, name)
    private var nextId = 1L

    private fun interestsJson(keys: List<TopicKey>, cursors: Map<TopicKey, Cursor> = emptyMap()) =
        JsonArray().also { array -> keys.forEach { array.add(Interest(it, cursors[it]).toJson()) } }

    private fun control(id: Long, replace: JsonArray? = null, reset: JsonArray? = null): String =
        (tuple?.deepCopy() ?: JsonObject()).also { message ->
            message.addProperty("type", BUS_CONTROL_MESSAGE)
            message.addProperty("openId", openId)
            message.addProperty("connectionId", connectionId)
            message.add("payload", JsonObject().also {
                it.addProperty("request_id", id)
                replace?.let { value -> it.add("replace", value) }
                reset?.let { value -> it.add("reset", value) }
            })
        }.toString()

    fun ready() = relay.handleMessage("""{"type":"eventBus/ready","openId":${++openId}}""")
    fun repeatReady() = relay.handleMessage("""{"type":"eventBus/ready","openId":$openId}""")
    fun dispose() = relay.handleMessage((tuple?.deepCopy() ?: JsonObject()).also {
        it.addProperty("type", BUS_DISPOSE_MESSAGE)
    }.toString()).also { tuple = null; connectionId = null }
    fun rawControl(payload: String) = relay.handleMessage((tuple?.deepCopy() ?: JsonObject()).also {
        it.addProperty("type", BUS_CONTROL_MESSAGE)
        it.addProperty("connectionId", connectionId)
        it.add("payload", json(payload))
    }.toString())
    fun replace(keys: List<TopicKey>, id: Long = nextId++, cursors: Map<TopicKey, Cursor> = emptyMap()) =
        relay.handleMessage(control(id, replace = interestsJson(keys, cursors)))

    fun reset(keys: List<TopicKey>, id: Long = nextId++) =
        relay.handleMessage(control(id, reset = JsonArray().also { array -> keys.forEach { array.add(it.toJson()) } }))

    fun bus(type: String) = posted.filter { it.get("topic").asString == "_bus" && it.get("type").asString == type }
    fun data(topic: String? = null) = posted.filter { it.get("topic").asString != "_bus" && (topic == null || it.get("topic").asString == topic) }
    fun revisions(topic: String? = null) = data(topic).map { it.get("subscription_revision").asLong }
    fun types(topic: String? = null) = data(topic).map { it.get("type").asString }
    fun acks() = bus("subscription_ack").map { it.getAsJsonObject("payload").let { p -> p.get("request_id").asLong to p.get("subscription_revision").asLong } }
}
