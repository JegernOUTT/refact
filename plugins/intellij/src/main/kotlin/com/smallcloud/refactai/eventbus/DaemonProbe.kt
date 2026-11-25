package com.smallcloud.refactai.eventbus

import com.google.gson.JsonObject
import com.google.gson.JsonPrimitive
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executor
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicReference

/** What a daemon's event bus says about itself. */
data class DaemonIdentity(val instanceId: String, val version: String, val launchNonce: String? = null)

sealed class DaemonHandshake {
    data class Identified(val identity: DaemonIdentity) : DaemonHandshake()

    /** The endpoint answers, but not with an event bus (a daemon that predates it). */
    object Unsupported : DaemonHandshake()

    object Unreachable : DaemonHandshake()
}

fun interface DaemonProbe {
    fun handshake(endpoint: BusEndpoint, timeoutMs: Long): DaemonHandshake
}

/**
 * Confirms a daemon through its event bus: a hello with a daemon identity, then the daemon.identity snapshot.
 * The connection is closed right away; it only proves liveness, version and identity, and the wait ends at
 * the first of the identity, a terminal failure, or the single deadline.
 */
class BusDaemonProbe(
    private val transport: BusTransport,
    private val clock: BusClock,
    private val log: (String) -> Unit = {},
) : DaemonProbe {
    override fun handshake(endpoint: BusEndpoint, timeoutMs: Long): DaemonHandshake {
        val outcome = AtomicReference<DaemonHandshake?>(null)
        val done = CountDownLatch(1)
        fun finish(value: DaemonHandshake) {
            if (outcome.compareAndSet(null, value)) done.countDown()
        }
        val owner = BusOwner(
            transport,
            object : BusLifecycle {
                override fun lost(event: BusLost) = finish(DaemonHandshake.Unreachable)

                override fun failed(failure: BusFailure) =
                    finish(if (failure.kind == BusFailureKind.UNSUPPORTED) DaemonHandshake.Unsupported else DaemonHandshake.Unreachable)
            },
            BusOwnerOptions(escalateAfter = 1, helloTimeoutMs = timeoutMs, log = log),
            Executor { it.run() },
            clock,
        )
        var requestId = 0L
        var hello: Identity? = null
        lateinit var port: BusPort
        port = owner.openPort("daemon-handshake", false) { frame ->
            when (frame) {
                is ControlRecord.Hello -> if (frame.identity.kind == "daemon") {
                    hello = frame.identity
                    port.control(
                        ControlMessage(++requestId, listOf(Interest(TopicKey(Topics.DAEMON_IDENTITY, Scope.Daemon))), null),
                    )
                }
                is ControlRecord.TopicError -> finish(DaemonHandshake.Unreachable)
                is DataEnvelope -> if (frame.topic == Topics.DAEMON_IDENTITY && frame.type == DataType.SNAPSHOT) {
                    val identity = decodeDaemonIdentity(frame.payload)
                    val introduced = hello
                    val bound = identity != null && introduced != null &&
                        introduced.instanceId == identity.instanceId && introduced.launchNonce == identity.launchNonce
                    finish(if (bound && identity != null) DaemonHandshake.Identified(identity) else DaemonHandshake.Unreachable)
                }
                else -> Unit
            }
        }
        try {
            owner.attach(endpoint)
            done.await(timeoutMs, TimeUnit.MILLISECONDS)
        } catch (e: InterruptedException) {
            Thread.currentThread().interrupt()
        } finally {
            owner.dispose()
        }
        return outcome.get() ?: DaemonHandshake.Unreachable
    }
}

internal fun decodeDaemonIdentity(payload: com.google.gson.JsonElement): DaemonIdentity? {
    val json = payload as? JsonObject ?: return null
    fun string(name: String): String? = (json.get(name) as? JsonPrimitive)?.takeIf { it.isString }?.asString
    if (string("kind") != "daemon") return null
    val instance = string("instance_id")?.takeIf { it.isNotEmpty() } ?: return null
    val version = string("version")?.trim()?.takeIf { it.isNotEmpty() } ?: return null
    return DaemonIdentity(instance, version, string("launch_nonce")?.takeIf { it.isNotEmpty() })
}
