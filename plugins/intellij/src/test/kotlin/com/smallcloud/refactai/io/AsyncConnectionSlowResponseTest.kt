package com.smallcloud.refactai.io

import com.intellij.testFramework.fixtures.BasePlatformTestCase
import org.apache.hc.core5.http.ContentType
import org.apache.hc.core5.http.EntityDetails
import org.apache.hc.core5.http.HttpRequest
import org.apache.hc.core5.http.Message
import org.apache.hc.core5.http.URIScheme
import org.apache.hc.core5.http.nio.AsyncRequestConsumer
import org.apache.hc.core5.http.nio.AsyncServerRequestHandler
import org.apache.hc.core5.http.nio.entity.StringAsyncEntityConsumer
import org.apache.hc.core5.http.nio.support.AsyncResponseBuilder
import org.apache.hc.core5.http.nio.support.BasicRequestConsumer
import org.apache.hc.core5.http.protocol.HttpContext
import org.apache.hc.core5.http2.HttpVersionPolicy
import org.apache.hc.core5.http2.impl.nio.bootstrap.H2ServerBootstrap
import org.apache.hc.core5.io.CloseMode
import org.apache.hc.core5.reactor.IOReactorConfig
import org.apache.hc.core5.util.Timeout
import java.net.InetSocketAddress
import java.net.URI
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import com.smallcloud.refactai.io.InferenceGlobalContext.Companion.instance as InferenceGlobalContext

class AsyncConnectionSlowResponseTest : BasePlatformTestCase() {
    fun testResponseSlowerThanTheIdleWindowStillCompletes() {
        val previousStatus = InferenceGlobalContext.status
        val previousError = InferenceGlobalContext.lastErrorMsg
        val scheduler = Executors.newSingleThreadScheduledExecutor()
        // Like the engine's hyper server, this server aborts in-flight client streams when the client sends GOAWAY.
        val server = H2ServerBootstrap.bootstrap()
            .setVersionPolicy(HttpVersionPolicy.FORCE_HTTP_2)
            .setIOReactorConfig(IOReactorConfig.custom().setSoTimeout(Timeout.ofMinutes(1)).build())
            .register("*", object : AsyncServerRequestHandler<Message<HttpRequest, String>> {
                override fun prepare(
                    request: HttpRequest,
                    entityDetails: EntityDetails?,
                    context: HttpContext,
                ): AsyncRequestConsumer<Message<HttpRequest, String>> = BasicRequestConsumer(StringAsyncEntityConsumer())

                override fun handle(
                    message: Message<HttpRequest, String>,
                    responseTrigger: AsyncServerRequestHandler.ResponseTrigger,
                    context: HttpContext,
                ) {
                    scheduler.schedule({
                        responseTrigger.submitResponse(
                            AsyncResponseBuilder.create(200).setEntity(RESPONSE, ContentType.APPLICATION_JSON).build(),
                            context,
                        )
                    }, SLOW_RESPONSE_MS, TimeUnit.MILLISECONDS)
                }
            })
            .create()
        var connection: AsyncConnection? = null
        try {
            server.start()
            val endpoint = server.listen(InetSocketAddress("127.0.0.1", 0), URIScheme.HTTP).get(10, TimeUnit.SECONDS)
            val port = (endpoint.address as InetSocketAddress).port
            connection = AsyncConnection()

            val body = connection.post(URI("http://127.0.0.1:$port/v1/lsp-initialize"), "{}")
                .get(10, TimeUnit.SECONDS)
                .get(SLOW_RESPONSE_MS + 20_000, TimeUnit.MILLISECONDS)

            assertEquals(RESPONSE, body)
        } finally {
            connection?.dispose()
            server.close(CloseMode.IMMEDIATE)
            scheduler.shutdownNow()
            InferenceGlobalContext.status = previousStatus
            InferenceGlobalContext.lastErrorMsg = previousError
        }
    }

    private companion object {
        const val RESPONSE = "{\"ok\":true}"
        const val SLOW_RESPONSE_MS = 22_000L
    }
}
