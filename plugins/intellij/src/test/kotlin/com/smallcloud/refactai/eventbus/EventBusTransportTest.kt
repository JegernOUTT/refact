package com.smallcloud.refactai.eventbus

import com.google.gson.JsonObject
import com.sun.net.httpserver.HttpExchange
import com.sun.net.httpserver.HttpServer
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertTrue
import org.junit.Test
import java.net.InetSocketAddress
import java.net.URI
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.ScheduledThreadPoolExecutor
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger

/** A real HTTP server speaking the bus: one held-open stream, a control route and a request log. */
private class LoopbackBus(private val base: String, private val daemon: Boolean = false) {
    class Seen(val method: String, val path: String, val query: String?, val headers: Map<String, String>, val body: String)

    val requests = CopyOnWriteArrayList<Seen>()
    val streamClosed = CountDownLatch(1)
    private val outbound = LinkedBlockingQueue<String>()
    private val executor = Executors.newCachedThreadPool()
    private val connectionId = "loopback-connection"
    private val revision = AtomicInteger(0)

    @Volatile
    var streamStatus = 200

    @Volatile
    var contentType = "text/event-stream"

    @Volatile
    var location: String? = null

    @Volatile
    var onControl: (JsonObject) -> List<JsonObject> = { emptyList() }

    private val server: HttpServer = HttpServer.create(InetSocketAddress("127.0.0.1", 0), 0).also {
        it.executor = executor
        it.createContext("/$base/event-bus/control") { exchange -> control(exchange) }
        it.createContext("/$base/event-bus") { exchange -> stream(exchange) }
        it.start()
    }

    val port: Int get() = server.address.port

    private fun record(exchange: HttpExchange, body: String = "") {
        val headers = exchange.requestHeaders.entries.associate { (name, values) -> name.lowercase() to values.joinToString(",") }
        requests.add(Seen(exchange.requestMethod, exchange.requestURI.path, exchange.requestURI.query, headers, body))
    }

    private fun stream(exchange: HttpExchange) {
        record(exchange)
        if (streamStatus != 200) {
            exchange.responseHeaders.add("Content-Type", "application/json")
            location?.let { exchange.responseHeaders.add("Location", it) }
            exchange.sendResponseHeaders(streamStatus, -1)
            exchange.close()
            return
        }
        exchange.responseHeaders.add("Content-Type", contentType)
        exchange.sendResponseHeaders(200, 0)
        try {
            exchange.responseBody.use { out ->
                val identity = if (daemon) {
                    """{"kind":"daemon","instance_id":"daemon-loopback","launch_nonce":"nonce-1"}"""
                } else {
                    """{"kind":"worker","instance_id":"worker-loopback","project_id":"project-fixture"}"""
                }
                val hello = """{"v":1,"topic":"_bus","type":"hello","payload":{"connection_id":"$connectionId","identity":$identity,"heartbeat_interval_ms":15000,"heartbeat_deadline_ms":45000}}"""
                out.write("data: $hello\n\n".toByteArray())
                out.flush()
                while (true) {
                    val next = outbound.poll(50, TimeUnit.MILLISECONDS)
                    out.write((next?.let { "data: $it\n\n" } ?: ": ping\n\n").toByteArray())
                    out.flush()
                }
            }
        } catch (_: Exception) {
        } finally {
            streamClosed.countDown()
        }
    }

    private fun control(exchange: HttpExchange) {
        val body = exchange.requestBody.readBytes().toString(Charsets.UTF_8)
        record(exchange, body)
        val request = json(body)
        val ack = JsonObject().also {
            it.addProperty("request_id", request.get("request_id").asLong)
            it.addProperty("subscription_revision", revision.incrementAndGet())
        }
        outbound.add(busRecord("subscription_ack", ack).toString())
        onControl(request).forEach { outbound.add(it.toString()) }
        val bytes = ack.toString().toByteArray()
        exchange.responseHeaders.add("Content-Type", "application/json")
        exchange.sendResponseHeaders(200, bytes.size.toLong())
        exchange.responseBody.use { it.write(bytes) }
    }

    fun push(record: JsonObject) = outbound.add(record.toString())

    fun stop() {
        server.stop(0)
        executor.shutdownNow()
    }
}

class EventBusTransportTest {
    private val stoppers = ArrayList<() -> Unit>()
    private val readers = Executors.newCachedThreadPool()
    private val scheduler = ScheduledThreadPoolExecutor(1)

    @After
    fun tearDown() {
        stoppers.reversed().forEach { runCatching { it() } }
        readers.shutdownNow()
        scheduler.shutdownNow()
    }

    private fun server(daemon: Boolean = false, base: String = if (daemon) "daemon/v1" else "p/project-fixture/v1"): LoopbackBus =
        LoopbackBus(base, daemon).also { stoppers.add { it.stop() } }

    private fun owner(events: MutableList<String>): BusOwner {
        val owner = BusOwner(
            HttpBusTransport(readers),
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
            BusOwnerOptions(),
            executor = Executors.newSingleThreadExecutor().also { executor -> stoppers.add { executor.shutdownNow() } },
            clock = SystemBusClock(scheduler),
        )
        stoppers.add { owner.dispose() }
        return owner
    }

    private fun await(timeoutMs: Long = 5_000, condition: () -> Boolean) {
        val deadline = System.nanoTime() + TimeUnit.MILLISECONDS.toNanos(timeoutMs)
        while (!condition()) {
            if (System.nanoTime() > deadline) throw AssertionError("condition not reached within ${timeoutMs}ms")
            Thread.sleep(10)
        }
    }

    @Test
    fun bearerOnBothRequestsOneStreamAndNoOtherRequestEver() {
        val server = server()
        val events = CopyOnWriteArrayList<String>()
        val seen = RecordingSink()
        val owner = owner(events)
        NativeBusState(owner, seen)
        owner.attach(BusEndpoint.project(URI("http://127.0.0.1:${server.port}/p/project-fixture/"), "loopback-token"))
        await { events.contains("connected") && server.requests.any { it.method == "POST" } }
        server.push(Fixtures.record("workspace.indexing", "snapshot"))
        await { seen.indexing.isNotEmpty() }
        assertEquals(4L, seen.indexing.first()?.queued)
        Thread.sleep(300)
        val gets = server.requests.filter { it.method == "GET" }
        val posts = server.requests.filter { it.method == "POST" }
        assertEquals("one stream", 1, gets.size)
        assertEquals("one control request, none repeated on a timer", 1, posts.size)
        assertEquals(2, server.requests.size)
        for (request in server.requests) {
            assertEquals("Bearer loopback-token", request.headers["authorization"])
            assertEquals(null, request.query)
            assertFalse("no credential cookie or origin is invented", request.headers.containsKey("cookie") || request.headers.containsKey("origin"))
        }
        assertTrue(gets.single().headers["accept"]!!.contains("text/event-stream"))
        assertEquals("/p/project-fixture/v1/event-bus", gets.single().path)
        assertEquals("/p/project-fixture/v1/event-bus/control", posts.single().path)
        assertTrue(posts.single().headers["content-type"]!!.startsWith("application/json"))
        val body = json(posts.single().body)
        assertEquals("loopback-connection", body.get("connection_id").asString)
        assertEquals(1, body.get("request_id").asInt)
        owner.dispose()
        assertTrue("disposing the owner closes the feed", server.streamClosed.await(5, TimeUnit.SECONDS))
    }

    @Test
    fun cancellingAControlAfterHeadersUnblocksTheBodyReader() {
        val entered = CountDownLatch(1)
        val readFinished = CountDownLatch(1)
        val releaseServer = CountDownLatch(1)
        val server = HttpServer.create(InetSocketAddress("127.0.0.1", 0), 0)
        val executor = Executors.newSingleThreadExecutor()
        server.executor = executor
        server.createContext("/v1/event-bus/control") { exchange ->
            try {
                exchange.requestBody.readBytes()
                exchange.sendResponseHeaders(200, 100)
                exchange.responseBody.write('{'.code)
                exchange.responseBody.flush()
                releaseServer.await(15, TimeUnit.SECONDS)
            } finally {
                exchange.close()
            }
        }
        server.start()
        stoppers.add { executor.shutdownNow() }
        stoppers.add { server.stop(0) }
        stoppers.add { releaseServer.countDown() }
        val transport = HttpBusTransport(readers = { task ->
            readers.execute {
                entered.countDown()
                try {
                    task.run()
                } finally {
                    readFinished.countDown()
                }
            }
        })
        val responses = CopyOnWriteArrayList<String>()
        val handle = transport.postControl(
            BusEndpoint.project(URI("http://127.0.0.1:${server.address.port}/"), null), "{}",
            object : ControlSink {
                override fun response(status: Int, body: String) { responses.add(body) }
                override fun failed(error: Throwable) { responses.add(error.toString()) }
            },
        )
        assertTrue(entered.await(5, TimeUnit.SECONDS))
        assertFalse(readFinished.await(100, TimeUnit.MILLISECONDS))
        handle.cancel()
        assertTrue("cancellation must end the read before the server finishes writing", readFinished.await(3, TimeUnit.SECONDS))
        assertTrue(responses.isEmpty())
    }

    @Test
    fun terminalStatusesStopAtOneRequestAndKeepCredentialsOnOneOrigin() {
        for ((status, kind) in listOf(401 to "auth", 403 to "auth", 404 to "unsupported", 405 to "unsupported")) {
            val server = server()
            server.streamStatus = status
            val events = CopyOnWriteArrayList<String>()
            val owner = owner(events)
            owner.attach(BusEndpoint.project(URI("http://127.0.0.1:${server.port}/p/project-fixture/"), "t"))
            await { events.isNotEmpty() }
            assertEquals(status.toString(), listOf("failed:$kind"), events.toList())
            Thread.sleep(200)
            assertEquals("no retry on a terminal status", 1, server.requests.size)
        }
        val other = server()
        val redirecting = server()
        redirecting.streamStatus = 302
        redirecting.location = "http://127.0.0.1:${other.port}/p/project-fixture/v1/event-bus"
        val events = CopyOnWriteArrayList<String>()
        val owner = owner(events)
        owner.attach(BusEndpoint.project(URI("http://127.0.0.1:${redirecting.port}/p/project-fixture/"), "secret"))
        await { redirecting.requests.isNotEmpty() }
        Thread.sleep(150)
        assertEquals("a redirect is never followed", 0, other.requests.size)
        assertEquals(1, redirecting.requests.size)
    }

    @Test
    fun aStreamThatIsNotAnEventStreamIsUnsupportedNotRetried() {
        val server = server()
        server.contentType = "text/html"
        val events = CopyOnWriteArrayList<String>()
        val owner = owner(events)
        owner.attach(BusEndpoint.project(URI("http://127.0.0.1:${server.port}/p/project-fixture/"), "t"))
        await { events.isNotEmpty() }
        assertEquals(listOf("failed:unsupported"), events.toList())
    }

    @Test
    fun theDaemonProbeIdentifiesALiveDaemonThroughItsBus() {
        val server = server(daemon = true)
        server.onControl = {
            listOf(
                frame(TopicKey("daemon.identity", Scope.Daemon), "snapshot", "0", 1, json("""{"kind":"daemon","instance_id":"daemon-loopback","version":"9.9.9","launch_nonce":"nonce-1"}""")),
            )
        }
        val probe = BusDaemonProbe(HttpBusTransport(readers), SystemBusClock(scheduler))
        val handshake = probe.handshake(BusEndpoint.daemon(URI("http://127.0.0.1:${server.port}/"), "daemon-token"), 5_000)
        val identified = handshake as DaemonHandshake.Identified
        assertEquals("9.9.9", identified.identity.version)
        assertEquals("nonce-1", identified.identity.launchNonce)
        assertEquals(listOf("/daemon/v1/event-bus", "/daemon/v1/event-bus/control"), server.requests.map { it.path })
        assertTrue(server.streamClosed.await(5, TimeUnit.SECONDS))
    }

    @Test
    fun theDaemonProbeSeparatesAnOldDaemonFromAnUnreachableOne() {
        val old = server(daemon = true)
        old.streamStatus = 404
        val probe = BusDaemonProbe(HttpBusTransport(readers), SystemBusClock(scheduler))
        assertEquals(DaemonHandshake.Unsupported, probe.handshake(BusEndpoint.daemon(URI("http://127.0.0.1:${old.port}/"), "t"), 5_000))
        val dead = server(daemon = true)
        val deadPort = dead.port
        dead.stop()
        assertEquals(DaemonHandshake.Unreachable, probe.handshake(BusEndpoint.daemon(URI("http://127.0.0.1:$deadPort/"), "t"), 5_000))
        val silent = server(daemon = true)
        val started = System.nanoTime()
        assertEquals("a daemon that never introduces itself ends at the deadline", DaemonHandshake.Unreachable, probe.handshake(BusEndpoint.daemon(URI("http://127.0.0.1:${silent.port}/"), "t"), 400))
        assertTrue(TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - started) < 4_000)
        assertNotNull(silent.requests.firstOrNull())
    }
}
