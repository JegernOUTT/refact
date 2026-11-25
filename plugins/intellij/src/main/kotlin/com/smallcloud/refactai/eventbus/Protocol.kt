package com.smallcloud.refactai.eventbus

import com.google.gson.Gson
import com.google.gson.JsonArray
import com.google.gson.JsonElement
import com.google.gson.JsonNull
import com.google.gson.JsonObject
import com.google.gson.JsonPrimitive
import com.google.gson.stream.JsonReader
import com.google.gson.stream.JsonToken
import java.io.BufferedReader
import java.io.FilterInputStream
import java.io.InputStream
import java.io.InputStreamReader
import java.io.StringReader
import java.util.Base64

const val BUS_VERSION = 1
const val MAX_TOPICS = 128
const val MAX_CONTROL_BYTES = 32 * 1024
const val MAX_RECORD_BYTES = 256 * 1024 + 4096
const val MAX_SNAPSHOT_BYTES = 64 * 1024 * 1024
const val MAX_SSE_EVENT_BYTES = 512 * 1024
const val MAX_SAFE_INTEGER = (1L shl 53) - 1
const val BUS_STREAM_PATH = "v1/event-bus"
const val BUS_CONTROL_PATH = "v1/event-bus/control"
const val DAEMON_BUS_STREAM_PATH = "daemon/v1/event-bus"
const val DAEMON_BUS_CONTROL_PATH = "daemon/v1/event-bus/control"

object Topics {
    const val ENGINE_IDENTITY = "engine.identity"
    const val WORKER_HEALTH = "worker.health"
    const val WORKSPACE_ROOTS = "workspace.roots"
    const val WORKSPACE_INDEXING = "workspace.indexing"
    const val CATALOG_CAPS = "catalog.caps"
    const val CATALOG_MODES = "catalog.modes"
    const val CATALOG_CUSTOMIZATION = "catalog.customization"
    const val NOTIFICATIONS = "notifications"
    const val DAEMON_IDENTITY = "daemon.identity"
}

class BusProtocolException(message: String) : Exception(message)

private fun fail(message: String): Nothing = throw BusProtocolException(message)

sealed class Scope {
    object Daemon : Scope() {
        override fun toString() = "daemon"
    }

    data class Project(
        val projectId: String,
        val chatId: String? = null,
        val resourceId: String? = null,
        val variant: String? = null,
    ) : Scope()

    fun toJson(): JsonObject = JsonObject().also { json ->
        when (this) {
            is Daemon -> json.addProperty("kind", "daemon")
            is Project -> {
                json.addProperty("kind", "project")
                json.addProperty("project_id", projectId)
                chatId?.let { json.addProperty("chat_id", it) }
                resourceId?.let { json.addProperty("resource_id", it) }
                variant?.let { json.addProperty("variant", it) }
            }
        }
    }
}

data class TopicKey(val topic: String, val scope: Scope) {
    fun toJson(): JsonObject = JsonObject().also {
        it.addProperty("topic", topic)
        it.add("scope", scope.toJson())
    }
}

data class Cursor(val epoch: String, val seq: ULong) {
    fun toJson(): JsonObject = JsonObject().also {
        it.addProperty("epoch", epoch)
        it.addProperty("seq", seq.toString())
    }
}

data class Interest(val key: TopicKey, val cursor: Cursor? = null) {
    fun toJson(): JsonObject = key.toJson().also { json -> cursor?.let { json.add("cursor", it.toJson()) } }
}

enum class DataType(val wire: String) {
    SNAPSHOT("snapshot"),
    SNAPSHOT_BEGIN("snapshot_begin"),
    SNAPSHOT_CHUNK("snapshot_chunk"),
    SNAPSHOT_END("snapshot_end"),
    DELTA("delta"),
    UNAVAILABLE("unavailable"),
    GAP("gap");

    companion object {
        fun fromWire(value: String): DataType? = values().firstOrNull { it.wire == value }
    }
}

enum class ErrorCode(val wire: String) {
    UNAUTHORIZED("unauthorized"),
    UNSUPPORTED_TOPIC("unsupported_topic"),
    INVALID_SCOPE("invalid_scope"),
    INVALID_CONTROL("invalid_control"),
    STALE_REQUEST("stale_request"),
    NOT_FOUND("not_found"),
    UNAVAILABLE("unavailable"),
    SLOW_CONSUMER("slow_consumer"),
    REVOKED("revoked"),
    SHUTDOWN("shutdown");

    companion object {
        fun fromWire(value: String): ErrorCode? = values().firstOrNull { it.wire == value }
    }
}

data class Identity(
    val kind: String,
    val instanceId: String,
    val projectId: String? = null,
    val launchNonce: String? = null,
) {
    fun toJson(): JsonObject = JsonObject().also {
        it.addProperty("kind", kind)
        it.addProperty("instance_id", instanceId)
        projectId?.let { id -> it.addProperty("project_id", id) }
        launchNonce?.let { nonce -> it.addProperty("launch_nonce", nonce) }
    }
}

sealed interface WireRecord {
    fun toJson(): JsonObject
}

class DataEnvelope(
    val topic: String,
    val scope: Scope,
    val epoch: String,
    val seq: String,
    val subscriptionRevision: Long,
    val type: DataType,
    val payload: JsonElement,
) : WireRecord {
    val key: TopicKey get() = TopicKey(topic, scope)
    val seqValue: ULong get() = seq.toULong()

    fun copy(
        type: DataType = this.type,
        payload: JsonElement = this.payload,
        subscriptionRevision: Long = this.subscriptionRevision,
    ) = DataEnvelope(topic, scope, epoch, seq, subscriptionRevision, type, payload)

    override fun toJson(): JsonObject = JsonObject().also {
        it.addProperty("v", BUS_VERSION)
        it.addProperty("topic", topic)
        it.add("scope", scope.toJson())
        it.addProperty("epoch", epoch)
        it.addProperty("seq", seq)
        it.addProperty("subscription_revision", subscriptionRevision)
        it.addProperty("type", type.wire)
        it.add("payload", payload)
    }
}

sealed class ControlRecord : WireRecord {
    abstract val type: String
    protected abstract fun payloadJson(): JsonElement

    override fun toJson(): JsonObject = JsonObject().also {
        it.addProperty("v", BUS_VERSION)
        it.addProperty("topic", "_bus")
        it.addProperty("type", type)
        it.add("payload", payloadJson())
    }

    data class Hello(
        val connectionId: String,
        val identity: Identity,
        val heartbeatIntervalMs: Long,
        val heartbeatDeadlineMs: Long,
    ) : ControlRecord() {
        override val type get() = "hello"
        override fun payloadJson(): JsonElement = JsonObject().also {
            it.addProperty("connection_id", connectionId)
            it.add("identity", identity.toJson())
            it.addProperty("heartbeat_interval_ms", heartbeatIntervalMs)
            it.addProperty("heartbeat_deadline_ms", heartbeatDeadlineMs)
        }
    }

    object Heartbeat : ControlRecord() {
        override val type get() = "heartbeat"
        override fun payloadJson(): JsonElement = JsonObject()
    }

    data class SubscriptionAck(val requestId: Long, val subscriptionRevision: Long) : ControlRecord() {
        override val type get() = "subscription_ack"
        override fun payloadJson(): JsonElement = JsonObject().also {
            it.addProperty("request_id", requestId)
            it.addProperty("subscription_revision", subscriptionRevision)
        }
    }

    data class TopicError(
        val topic: String,
        val scope: Scope,
        val code: ErrorCode,
        val requestId: Long? = null,
    ) : ControlRecord() {
        override val type get() = "topic_error"
        val key: TopicKey get() = TopicKey(topic, scope)
        override fun payloadJson(): JsonElement = JsonObject().also {
            it.addProperty("topic", topic)
            it.add("scope", scope.toJson())
            it.addProperty("code", code.wire)
            requestId?.let { id -> it.addProperty("request_id", id) }
        }
    }

    data class Closing(val code: ErrorCode) : ControlRecord() {
        override val type get() = "closing"
        override fun payloadJson(): JsonElement = JsonObject().also { it.addProperty("code", code.wire) }
    }
}

private fun JsonElement?.obj(what: String): JsonObject =
    if (this is JsonObject) this else fail("$what must be an object")

private fun JsonElement?.string(what: String, max: Int = 4096): String {
    val primitive = this as? JsonPrimitive
    if (primitive == null || !primitive.isString) fail("$what must be a non-empty string")
    val value = primitive.asString
    if (value.isEmpty() || value.length > max) fail("$what must be a non-empty string")
    return value
}

private fun JsonElement?.optionalString(what: String, max: Int = 4096): String? {
    if (this == null) return null
    val primitive = this as? JsonPrimitive
    if (primitive == null || !primitive.isString || primitive.asString.length > max) fail("$what must be a string")
    return primitive.asString
}

private fun JsonElement?.safeInt(what: String, min: Long): Long {
    val primitive = this as? JsonPrimitive
    if (primitive == null || !primitive.isNumber) fail("$what must be an integer >= $min")
    val value = try {
        primitive.asBigDecimal.longValueExact()
    } catch (_: ArithmeticException) {
        fail("$what must be an integer >= $min")
    } catch (_: NumberFormatException) {
        fail("$what must be an integer >= $min")
    }
    if (value < min || value > MAX_SAFE_INTEGER) fail("$what must be an integer >= $min")
    return value
}

private fun JsonObject.exactKeys(allowed: Set<String>, what: String) {
    for (name in keySet()) {
        if (name !in allowed) fail("$what has unknown field $name")
    }
}

private val SEQ_PATTERN = Regex("^(0|[1-9][0-9]{0,19})$")

fun isSeq(value: String): Boolean = SEQ_PATTERN.matches(value) && value.toULongOrNull() != null

private fun JsonElement?.seq(what: String): String {
    val primitive = this as? JsonPrimitive
    if (primitive == null || !primitive.isString || !isSeq(primitive.asString)) fail("$what must be a canonical decimal u64")
    return primitive.asString
}

fun parseScope(value: JsonElement?): Scope {
    val record = value.obj("scope")
    return when (record.get("kind")?.let { (it as? JsonPrimitive)?.takeIf { p -> p.isString }?.asString }) {
        "daemon" -> {
            record.exactKeys(setOf("kind"), "daemon scope")
            Scope.Daemon
        }
        "project" -> {
            record.exactKeys(setOf("kind", "project_id", "chat_id", "resource_id", "variant"), "project scope")
            Scope.Project(
                projectId = record.get("project_id").string("scope.project_id", 512),
                chatId = record.get("chat_id").optionalString("scope.chat_id", 512),
                resourceId = record.get("resource_id").optionalString("scope.resource_id", 1024),
                variant = record.get("variant").optionalString("scope.variant", 1024),
            )
        }
        else -> fail("scope kind must be daemon or project")
    }
}

fun parseTopicKey(value: JsonElement?, what: String = "topic key"): TopicKey {
    val record = value.obj(what)
    record.exactKeys(setOf("topic", "scope"), what)
    return TopicKey(record.get("topic").string("$what.topic", 128), parseScope(record.get("scope")))
}

fun parseCursor(value: JsonElement?): Cursor {
    val record = value.obj("cursor")
    record.exactKeys(setOf("epoch", "seq"), "cursor")
    return Cursor(record.get("epoch").string("cursor.epoch", 256), record.get("seq").seq("cursor.seq").toULong())
}

fun parseInterest(value: JsonElement?): Interest {
    val record = value.obj("interest")
    record.exactKeys(setOf("topic", "scope", "cursor"), "interest")
    val key = TopicKey(record.get("topic").string("interest.topic", 128), parseScope(record.get("scope")))
    return Interest(key, record.get("cursor")?.let { parseCursor(it) })
}

/** A control message as a view sends it over the bridge: the request id and nothing but protocol fields. */
class ControlMessage(val requestId: Long, val replace: List<Interest>?, val reset: List<TopicKey>?)

fun parseControlMessage(value: JsonElement?): ControlMessage {
    val record = value.obj("control")
    record.exactKeys(setOf("request_id", "replace", "reset"), "control")
    val requestId = record.get("request_id").safeInt("request_id", 1)
    val replace = record.get("replace")?.let { element ->
        val array = element as? JsonArray ?: fail("replace must be an array of at most $MAX_TOPICS interests")
        if (array.size() > MAX_TOPICS) fail("replace must be an array of at most $MAX_TOPICS interests")
        array.map { parseInterest(it) }
    }
    val reset = record.get("reset")?.let { element ->
        val array = element as? JsonArray ?: fail("reset must be an array of at most $MAX_TOPICS keys")
        if (array.size() > MAX_TOPICS) fail("reset must be an array of at most $MAX_TOPICS keys")
        array.map { parseTopicKey(it, "reset key") }
    }
    if (replace == null && reset == null) fail("control needs replace or reset")
    return ControlMessage(requestId, replace, reset)
}

fun buildControlBody(connectionId: String, requestId: Long, replace: List<Interest>?, reset: List<TopicKey>?): String {
    if ((replace?.size ?: 0) > MAX_TOPICS || (reset?.size ?: 0) > MAX_TOPICS) fail("control request exceeds $MAX_TOPICS topics")
    val body = JsonObject().also { json ->
        json.addProperty("connection_id", connectionId)
        json.addProperty("request_id", requestId)
        replace?.let { items -> json.add("replace", JsonArray().also { array -> items.forEach { array.add(it.toJson()) } }) }
        reset?.let { items -> json.add("reset", JsonArray().also { array -> items.forEach { array.add(it.toJson()) } }) }
    }.toString()
    if (utf8Length(body) > MAX_CONTROL_BYTES) fail("control request exceeds 32 KiB")
    return body
}

fun utf8Length(text: String): Int {
    var bytes = 0
    var index = 0
    while (index < text.length) {
        val c = text[index]
        bytes += when {
            c.code < 0x80 -> 1
            c.code < 0x800 -> 2
            Character.isHighSurrogate(c) && index + 1 < text.length && Character.isLowSurrogate(text[index + 1]) -> {
                index++
                4
            }
            else -> 3
        }
        index++
    }
    return bytes
}

private val STRICT_JSON = Gson().getAdapter(JsonElement::class.java)

/** Strict JSON: no comments, unquoted names, NaN, or trailing content. */
fun parseStrictJson(text: String): JsonElement {
    try {
        val reader = JsonReader(StringReader(text))
        reader.isLenient = false
        val value = STRICT_JSON.read(reader)
        if (reader.peek() != JsonToken.END_DOCUMENT) fail("record has trailing content")
        return value ?: JsonNull.INSTANCE
    } catch (e: BusProtocolException) {
        throw e
    } catch (e: Exception) {
        fail("record is not valid JSON")
    }
}

private fun parseHello(payload: JsonElement?): ControlRecord.Hello {
    val record = payload.obj("hello")
    val identity = record.get("identity").obj("hello.identity")
    val kind = identity.get("kind").optionalString("identity.kind", 32)
    val parsed = when (kind) {
        "daemon" -> Identity(
            kind = "daemon",
            instanceId = identity.get("instance_id").string("identity.instance_id", 512),
            projectId = identity.get("project_id").optionalString("identity.project_id", 512)?.takeIf { it.isNotEmpty() },
            launchNonce = identity.get("launch_nonce").optionalString("identity.launch_nonce", 512),
        )
        "worker" -> Identity(
            kind = "worker",
            instanceId = identity.get("instance_id").string("identity.instance_id", 512),
            projectId = identity.get("project_id").string("identity.project_id", 512),
        )
        else -> fail("identity.kind must be daemon or worker")
    }
    return ControlRecord.Hello(
        connectionId = record.get("connection_id").string("hello.connection_id", 512),
        identity = parsed,
        heartbeatIntervalMs = record.get("heartbeat_interval_ms").safeInt("heartbeat_interval_ms", 1),
        heartbeatDeadlineMs = record.get("heartbeat_deadline_ms").safeInt("heartbeat_deadline_ms", 1000),
    )
}

private fun parseErrorCode(value: JsonElement?, what: String): ErrorCode {
    val text = (value as? JsonPrimitive)?.takeIf { it.isString }?.asString
    return text?.let { ErrorCode.fromWire(it) } ?: fail("$what is not a known error code")
}

private fun parseControlRecord(record: JsonObject): ControlRecord {
    val payload = record.get("payload")
    return when ((record.get("type") as? JsonPrimitive)?.takeIf { it.isString }?.asString) {
        "hello" -> parseHello(payload)
        "heartbeat" -> {
            payload.obj("heartbeat")
            ControlRecord.Heartbeat
        }
        "subscription_ack" -> {
            val ack = payload.obj("subscription_ack")
            ControlRecord.SubscriptionAck(
                ack.get("request_id").safeInt("request_id", 1),
                ack.get("subscription_revision").safeInt("subscription_revision", 0),
            )
        }
        "topic_error" -> {
            val error = payload.obj("topic_error")
            ControlRecord.TopicError(
                topic = error.get("topic").string("topic_error.topic", 128),
                scope = parseScope(error.get("scope")),
                code = parseErrorCode(error.get("code"), "topic_error.code"),
                requestId = error.get("request_id")?.takeIf { !it.isJsonNull }?.safeInt("request_id", 1),
            )
        }
        "closing" -> ControlRecord.Closing(parseErrorCode(payload.obj("closing").get("code"), "closing.code"))
        else -> fail("unknown control record type")
    }
}

fun parseWireRecord(text: String): WireRecord {
    if (text.length > MAX_RECORD_BYTES || utf8Length(text) > MAX_RECORD_BYTES) fail("record exceeds the maximum size")
    val record = parseStrictJson(text).obj("record")
    val version = record.get("v") as? JsonPrimitive
    if (version == null || !version.isNumber || version.asBigDecimal.compareTo(java.math.BigDecimal(BUS_VERSION)) != 0) {
        fail("unsupported event bus version")
    }
    val topic = (record.get("topic") as? JsonPrimitive)?.takeIf { it.isString }?.asString
    if (topic == "_bus") return parseControlRecord(record)
    val type = (record.get("type") as? JsonPrimitive)?.takeIf { it.isString }?.asString?.let { DataType.fromWire(it) }
        ?: fail("unknown data record type")
    val seq = record.get("seq").seq("seq")
    if (!record.has("payload")) fail("data record has no payload")
    return DataEnvelope(
        topic = record.get("topic").string("topic", 128),
        scope = parseScope(record.get("scope")),
        epoch = record.get("epoch").string("epoch", 256),
        seq = seq,
        subscriptionRevision = record.get("subscription_revision").safeInt("subscription_revision", 0),
        type = type,
        payload = record.get("payload"),
    )
}

private class ActivityInputStream(input: InputStream, private val activity: () -> Unit) : FilterInputStream(input) {
    override fun read(): Int = super.read().also { if (it >= 0) activity() }

    override fun read(bytes: ByteArray, offset: Int, length: Int): Int =
        super.read(bytes, offset, length).also { if (it > 0) activity() }
}

private fun readBoundedLine(reader: BufferedReader, limit: Int): String? {
    val line = StringBuilder()
    var any = false
    while (true) {
        val next = reader.read()
        if (next < 0) return if (any) line.toString() else null
        any = true
        if (next == '\n'.code) return line.toString()
        if (next == '\r'.code) {
            reader.mark(1)
            if (reader.read() != '\n'.code) reader.reset()
            return line.toString()
        }
        if (line.length >= limit) fail("event stream message too large")
        line.append(next.toChar())
    }
}

/**
 * Server-sent-events reader for the bus stream. Every byte is activity (liveness); each completed
 * message event yields its data lines joined by LF. Comment lines count as activity only.
 */
fun readSseMessages(input: InputStream, onMessage: (String) -> Unit, onActivity: () -> Unit = {}) {
    val reader = BufferedReader(InputStreamReader(ActivityInputStream(input, onActivity), Charsets.UTF_8), 16 * 1024)
    var event = ""
    val data = StringBuilder()
    var hasData = false
    while (true) {
        val line = readBoundedLine(reader, MAX_SSE_EVENT_BYTES - data.length) ?: return
        if (line.isEmpty()) {
            if (hasData && (event.isEmpty() || event == "message")) onMessage(data.toString())
            event = ""
            data.setLength(0)
            hasData = false
        } else if (!line.startsWith(":")) {
            val colon = line.indexOf(':')
            val name = if (colon < 0) line else line.substring(0, colon)
            val value = if (colon < 0) "" else line.substring(colon + 1).removePrefix(" ")
            if (name == "event") event = value
            if (name == "data") {
                if (hasData) data.append('\n')
                data.append(value)
                hasData = true
                if (data.length > MAX_SSE_EVENT_BYTES) fail("event stream message too large")
            }
        }
    }
}

/** Reassembles one chunked snapshot (base64-json) so it commits atomically at snapshot_end. */
class SnapshotAssembler {
    private class Begun(val epoch: String, val seq: String, val byteLength: Int, val chunkCount: Int)

    private var begun: Begun? = null
    private val parts = ArrayList<ByteArray>()
    private var bytes = 0

    fun active() = begun != null

    fun reset() {
        begun = null
        parts.clear()
        bytes = 0
    }

    fun begin(frame: DataEnvelope) {
        val payload = frame.payload.obj("snapshot_begin")
        val encoding = (payload.get("encoding") as? JsonPrimitive)?.takeIf { it.isString }?.asString
        if (encoding != "base64-json") fail("unsupported snapshot encoding")
        val byteLength = payload.get("byte_length").safeInt("byte_length", 0)
        val chunkCount = payload.get("chunk_count").safeInt("chunk_count", 1)
        if (byteLength > MAX_SNAPSHOT_BYTES) fail("snapshot is too large")
        reset()
        begun = Begun(frame.epoch, frame.seq, byteLength.toInt(), chunkCount.toInt())
    }

    fun chunk(frame: DataEnvelope) {
        val open = begun
        if (open == null || open.epoch != frame.epoch || open.seq != frame.seq) fail("snapshot chunk does not belong to the open snapshot")
        val payload = frame.payload.obj("snapshot_chunk")
        val index = payload.get("index").safeInt("index", 0)
        if (index != parts.size.toLong() || parts.size >= open.chunkCount) fail("snapshot chunk out of order")
        val data = (payload.get("data") as? JsonPrimitive)?.takeIf { it.isString }?.asString ?: fail("snapshot chunk is not base64")
        val decoded = try {
            Base64.getDecoder().decode(data)
        } catch (_: IllegalArgumentException) {
            fail("snapshot chunk is not base64")
        }
        bytes += decoded.size
        if (bytes > open.byteLength) fail("snapshot exceeds its declared length")
        parts.add(decoded)
    }

    fun end(frame: DataEnvelope): JsonElement {
        val open = begun
        if (open == null || open.epoch != frame.epoch || open.seq != frame.seq) fail("snapshot_end does not belong to the open snapshot")
        val payload = frame.payload.obj("snapshot_end")
        if (payload.get("chunk_count").safeInt("chunk_count", 1) != open.chunkCount.toLong() || parts.size != open.chunkCount) {
            fail("snapshot chunk count mismatch")
        }
        if (bytes != open.byteLength) fail("snapshot length mismatch")
        val all = ByteArray(bytes)
        var offset = 0
        for (part in parts) {
            System.arraycopy(part, 0, all, offset, part.size)
            offset += part.size
        }
        reset()
        val text = try {
            Charsets.UTF_8.newDecoder()
                .onMalformedInput(java.nio.charset.CodingErrorAction.REPORT)
                .onUnmappableCharacter(java.nio.charset.CodingErrorAction.REPORT)
                .decode(java.nio.ByteBuffer.wrap(all)).toString()
        } catch (_: java.nio.charset.CharacterCodingException) {
            fail("snapshot is not valid UTF-8 JSON")
        }
        return parseStrictJson(text)
    }
}
