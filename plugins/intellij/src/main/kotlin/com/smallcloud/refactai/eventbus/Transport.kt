package com.smallcloud.refactai.eventbus

import java.io.ByteArrayOutputStream
import java.io.IOException
import java.io.InputStream
import java.net.URI
import java.net.http.HttpClient
import java.net.http.HttpRequest
import java.net.http.HttpResponse
import java.time.Duration
import java.util.concurrent.CancellationException
import java.util.concurrent.CompletionException
import java.util.concurrent.Executor
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference

const val BUS_HEADERS_TIMEOUT_MS = 10_000L
const val BUS_CONTROL_TIMEOUT_MS = 10_000L
private const val MAX_CONTROL_RESPONSE_BYTES = 64 * 1024

/** Where one attachment's bus lives. The token is a Bearer credential and never appears in a URL, a body or a log. */
data class BusEndpoint(
    val streamUrl: URI,
    val controlUrl: URI,
    val authToken: String?,
    val expect: Expect,
) {
    enum class Expect { PROJECT, DAEMON }

    override fun toString(): String = "BusEndpoint($streamUrl, expect=$expect)"

    companion object {
        fun project(baseUrl: URI, authToken: String?) = BusEndpoint(
            baseUrl.resolve(BUS_STREAM_PATH),
            baseUrl.resolve(BUS_CONTROL_PATH),
            authToken?.trim()?.takeIf { it.isNotEmpty() },
            Expect.PROJECT,
        )

        fun daemon(baseUrl: URI, authToken: String?) = BusEndpoint(
            baseUrl.resolve(DAEMON_BUS_STREAM_PATH),
            baseUrl.resolve(DAEMON_BUS_CONTROL_PATH),
            authToken?.trim()?.takeIf { it.isNotEmpty() },
            Expect.DAEMON,
        )
    }
}

fun interface Cancellable {
    fun cancel()
}

/** Receives one event stream. Every method may be called on any thread; the owner serializes them. */
interface StreamSink {
    fun message(data: String)
    fun activity()
    fun failed(error: Throwable)
    fun ended()
}

interface ControlSink {
    fun response(status: Int, body: String)
    fun failed(error: Throwable)
}

interface BusTransport {
    fun openStream(endpoint: BusEndpoint, sink: StreamSink): Cancellable
    fun postControl(endpoint: BusEndpoint, body: String, sink: ControlSink): Cancellable
}

class BusHttpException(val status: Int) : IOException("Event bus returned HTTP $status")

class BusUnsupportedException(message: String) : IOException(message)

enum class BusStatusClass { AUTH, UNSUPPORTED, REJECTED, RETRY }

fun classifyBusStatus(status: Int): BusStatusClass = when (status) {
    401, 403 -> BusStatusClass.AUTH
    404, 405, 410, 501 -> BusStatusClass.UNSUPPORTED
    400, 409, 413, 422 -> BusStatusClass.REJECTED
    else -> BusStatusClass.RETRY
}

private fun unwrap(error: Throwable): Throwable =
    if ((error is CompletionException || error is java.util.concurrent.ExecutionException) && error.cause != null) error.cause!! else error

/**
 * Streams the event bus with Bearer auth over HTTP/1.1; never follows redirects, so credentials stay on
 * one origin. Blocking reads run on [readers]; nothing is polled.
 */
class HttpBusTransport(
    private val readers: Executor,
    private val client: HttpClient = defaultClient(),
) : BusTransport {
    override fun openStream(endpoint: BusEndpoint, sink: StreamSink): Cancellable {
        val closed = AtomicBoolean(false)
        val body = AtomicReference<InputStream?>(null)
        val request = HttpRequest.newBuilder(endpoint.streamUrl)
            .header("Accept", "text/event-stream")
            .header("Cache-Control", "no-store")
            .timeout(Duration.ofMillis(BUS_HEADERS_TIMEOUT_MS))
        endpoint.authToken?.let { request.header("Authorization", "Bearer $it") }
        val future = client.sendAsync(request.build(), HttpResponse.BodyHandlers.ofInputStream())
        future.whenComplete { response, error ->
            if (error != null) {
                if (!closed.get() && error !is CancellationException) sink.failed(unwrap(error))
                return@whenComplete
            }
            val stream = response.body()
            body.set(stream)
            if (closed.get()) {
                body.getAndSet(null)?.let { runCatching { it.close() } }
                return@whenComplete
            }
            val status = response.statusCode()
            val contentType = response.headers().firstValue("Content-Type").orElse("").substringBefore(';').trim().lowercase()
            val problem: Throwable? = when {
                status != 200 -> BusHttpException(status)
                contentType != "text/event-stream" -> BusUnsupportedException("Event bus stream returned an unexpected content type")
                else -> null
            }
            if (problem != null) {
                runCatching { stream.close() }
                sink.failed(problem)
                return@whenComplete
            }
            try {
                readers.execute {
                    try {
                        readSseMessages(stream, sink::message, sink::activity)
                        if (!closed.get()) sink.ended()
                    } catch (e: Exception) {
                        if (!closed.get()) sink.failed(e)
                    } finally {
                        runCatching { stream.close() }
                    }
                }
            } catch (e: Exception) {
                runCatching { stream.close() }
                if (!closed.get()) sink.failed(e)
            }
        }
        return Cancellable {
            if (closed.compareAndSet(false, true)) {
                future.cancel(true)
                body.getAndSet(null)?.let { runCatching { it.close() } }
            }
        }
    }

    override fun postControl(endpoint: BusEndpoint, body: String, sink: ControlSink): Cancellable {
        val closed = AtomicBoolean(false)
        val responseBody = AtomicReference<InputStream?>(null)
        val request = HttpRequest.newBuilder(endpoint.controlUrl)
            .header("Accept", "application/json")
            .header("Content-Type", "application/json")
            .timeout(Duration.ofMillis(BUS_CONTROL_TIMEOUT_MS))
            .POST(HttpRequest.BodyPublishers.ofString(body, Charsets.UTF_8))
        endpoint.authToken?.let { request.header("Authorization", "Bearer $it") }
        val future = client.sendAsync(request.build(), HttpResponse.BodyHandlers.ofInputStream())
        future.whenComplete { response, error ->
            if (error != null) {
                if (!closed.get() && error !is CancellationException) sink.failed(unwrap(error))
                return@whenComplete
            }
            val stream = response.body()
            responseBody.set(stream)
            if (closed.get()) {
                responseBody.getAndSet(null)?.let { runCatching { it.close() } }
                return@whenComplete
            }
            try {
                readers.execute {
                    try {
                        val text = stream.use { readBounded(it) }
                        if (!closed.get()) sink.response(response.statusCode(), text)
                    } catch (e: Exception) {
                        if (!closed.get()) sink.failed(e)
                    } finally {
                        responseBody.compareAndSet(stream, null)
                    }
                }
            } catch (e: Exception) {
                runCatching { stream.close() }
                if (!closed.get()) sink.failed(e)
            }
        }
        return Cancellable {
            if (closed.compareAndSet(false, true)) {
                future.cancel(true)
                responseBody.getAndSet(null)?.let { runCatching { it.close() } }
            }
        }
    }

    private fun readBounded(input: InputStream): String {
        val out = ByteArrayOutputStream()
        val buffer = ByteArray(4096)
        while (true) {
            val read = input.read(buffer)
            if (read < 0) break
            if (out.size() + read > MAX_CONTROL_RESPONSE_BYTES) throw IOException("Event bus control response too large")
            out.write(buffer, 0, read)
        }
        return out.toString(Charsets.UTF_8)
    }

    companion object {
        fun defaultClient(): HttpClient = HttpClient.newBuilder()
            .version(HttpClient.Version.HTTP_1_1)
            .connectTimeout(Duration.ofMillis(BUS_HEADERS_TIMEOUT_MS))
            .followRedirects(HttpClient.Redirect.NEVER)
            .proxy(HttpClient.Builder.NO_PROXY)
            .build()
    }
}
