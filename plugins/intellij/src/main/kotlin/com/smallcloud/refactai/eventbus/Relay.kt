package com.smallcloud.refactai.eventbus

import com.google.gson.JsonObject
import com.google.gson.JsonPrimitive
import java.util.concurrent.atomic.AtomicLong

const val BUS_READY_MESSAGE = "eventBus/ready"
const val BUS_CANCEL_OPEN_MESSAGE = "eventBus/cancelOpen"
const val BUS_DISPOSE_MESSAGE = "eventBus/dispose"
const val BUS_CONTROL_MESSAGE = "eventBus/control"
const val BUS_OPENED_MESSAGE = "eventBus/opened"
const val BUS_FRAME_MESSAGE = "eventBus/frame"
const val BUS_ATTACHMENT_MESSAGE = "eventBus/attachment"

internal fun isBusRequest(type: String?): Boolean = type == BUS_READY_MESSAGE || type == BUS_CANCEL_OPEN_MESSAGE ||
    type == BUS_DISPOSE_MESSAGE || type == BUS_CONTROL_MESSAGE

private fun JsonObject.id(name: String): Long? {
    val number = (get(name) as? JsonPrimitive)?.takeIf { it.isNumber } ?: return null
    return runCatching { number.asBigDecimal.longValueExact() }.getOrNull()?.takeIf { it in 1..MAX_SAFE_INTEGER }
}

/** One document on the native owner's serial executor. Opening a view never opens a physical feed. */
class ViewRelay(
    private val owner: BusOwner,
    private val post: (String) -> Boolean,
    private val log: (String) -> Unit = {},
    private val name: String = "webview",
) {
    private class Session(val openId: Long, val sessionId: Long, val generation: Long) {
        var port: BusPort? = null
        var connectionId: String? = null

        fun envelope(type: String) = JsonObject().also {
            it.addProperty("type", type)
            it.addProperty("openId", openId)
            it.addProperty("sessionId", sessionId)
            it.addProperty("attachmentGeneration", generation)
        }
    }

    private var current: Session? = null
    private var highestOpenId = 0L
    private val cancelled = HashSet<Long>()
    @Volatile private var disposed = false
    private val unsubscribe = owner.onAttachmentChanged { generation ->
        retire()
        send(JsonObject().also {
            it.addProperty("type", BUS_ATTACHMENT_MESSAGE)
            it.addProperty("attachmentGeneration", generation)
        })
    }

    fun handleMessage(raw: String): Boolean {
        if (!raw.contains("\"eventBus/") || raw.length >= 64 * 1024) return false
        val message = try { parseStrictJson(raw) as? JsonObject } catch (_: BusProtocolException) { null } ?: return false
        val type = (message.get("type") as? JsonPrimitive)?.takeIf { it.isString }?.asString
        if (!isBusRequest(type)) return false
        owner.post { if (!disposed) handle(type, message) }
        return true
    }

    private fun handle(type: String?, message: JsonObject) {
        val openId = message.id("openId") ?: return
        if (type == BUS_CANCEL_OPEN_MESSAGE) {
            if (openId > highestOpenId) cancelled.add(openId)
            if (current?.openId == openId) retire()
            return
        }
        if (type == BUS_READY_MESSAGE) {
            val generation = owner.viewGeneration() ?: return
            if (openId <= highestOpenId || openId in cancelled) return
            highestOpenId = openId
            cancelled.removeAll { it <= openId }
            retire()
            val active = Session(openId, nextSessionId.incrementAndGet(), generation)
            current = active
            send(active.envelope(BUS_OPENED_MESSAGE))
            openPort(active, replay = true)
            return
        }
        val active = current ?: return
        if (active.openId != openId || message.id("sessionId") != active.sessionId ||
            message.get("attachmentGeneration") != JsonPrimitive(active.generation) ||
            owner.viewGeneration() != active.generation) return
        if (type == BUS_DISPOSE_MESSAGE) {
            retire()
            return
        }
        if (active.connectionId == null || message.get("connectionId") != JsonPrimitive(active.connectionId) ||
            owner.currentViewConnectionId() != active.connectionId) return
        try {
            active.port?.let { owner.portControl(it, parseControlMessage(message.get("payload"))) }
        } catch (e: BusProtocolException) {
            log("event bus control from the page was rejected: ${e.message}")
        }
    }

    private fun openPort(active: Session, replay: Boolean) {
        lateinit var port: BusPort
        port = owner.openPort(name, true) { frame ->
            if (current === active && active.port === port && owner.viewGeneration() == active.generation) {
                if (frame is ControlRecord.Hello) {
                    if (active.connectionId != null && active.connectionId != frame.connectionId) {
                        port.dispose()
                        openPort(active, replay = false)
                    }
                    active.connectionId = frame.connectionId
                }
                send(active.envelope(BUS_FRAME_MESSAGE).also { it.add("payload", frame.toJson()) })
            }
        }
        active.port = port
        if (replay) port.markReady()
        else port.ready = true
    }

    private fun retire() {
        val active = current
        current = null
        active?.port?.dispose()
    }

    fun dispose() {
        if (disposed) return
        disposed = true
        unsubscribe()
        owner.post { retire() }
    }

    private fun send(message: JsonObject) {
        if (disposed) return
        try {
            if (!post(message.toString())) log("event bus message could not be posted to the page")
        } catch (e: Exception) {
            log("event bus message could not be posted: ${e.message}")
        }
    }

    private companion object {
        val nextSessionId = AtomicLong()
    }
}
