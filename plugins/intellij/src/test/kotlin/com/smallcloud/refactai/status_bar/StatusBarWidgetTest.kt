@file:OptIn(okhttp3.ExperimentalOkHttpApi::class)

package com.smallcloud.refactai.status_bar

import com.intellij.openapi.application.ApplicationManager
import com.intellij.testFramework.fixtures.BasePlatformTestCase
import com.smallcloud.refactai.eventbus.AckMode
import com.smallcloud.refactai.eventbus.key
import com.smallcloud.refactai.eventbus.topicError
import com.smallcloud.refactai.lsp.CodeGraphCounts
import com.smallcloud.refactai.lsp.IndexingClientState
import com.smallcloud.refactai.lsp.IndexingRefreshResult
import com.smallcloud.refactai.lsp.LSPProcessHolderTest.FakeDaemonClient
import com.smallcloud.refactai.lsp.LSPProcessHolderTest.TestLspProcessHolder
import mockwebserver3.MockWebServer
import org.junit.Assert.*
import org.junit.Test
import java.util.concurrent.TimeUnit

class StatusBarWidgetTest {
    @Test
    fun warningsAreDerivedFromLatestPayload() {
        val error = statusBarStateFromIndexing(indexing.copy(state = "error"), codegraphFileLimit = 100)
        assertEquals("CodeGraph indexing error", error.codegraphWarning)

        val healthy = statusBarStateFromIndexing(indexing, codegraphFileLimit = 100)
        assertEquals("", healthy.codegraphWarning)
        assertSame(indexing, healthy.indexing)
    }

    @Test
    fun limitRequiresMeasuredFilesAndClearsOnUnavailableOrTurnedOff() {
        val measured = indexing.copy(counts = CodeGraphCounts(1, 2, 100, 4))
        assertTrue(statusBarStateFromIndexing(measured, codegraphFileLimit = 100).codegraphLimitHit)
        assertFalse(statusBarStateFromIndexing(measured.copy(state = "turned_off"), codegraphFileLimit = 100).codegraphLimitHit)
        assertFalse(statusBarStateFromIndexing(indexing, codegraphFileLimit = 100).codegraphLimitHit)
        assertEquals(StatusBarState(), statusBarStateFromIndexing(null, codegraphFileLimit = 100))
    }

    @Test
    fun unknownCountsAndUnavailableAreDistinct() {
        val tooltip = indexingTooltip(indexing)
        assertTrue(tooltip.contains("CodeGraph counts not measured yet"))
        assertTrue(tooltip.contains("Cross-file edges: not measured yet"))
        assertFalse(tooltip.contains("Codegraph files: 0"))
        assertEquals("Indexing status unavailable", indexingTooltip(null))
    }

    private val indexing = IndexingClientState(null, 3, null, false, 0.0, null, "indexing", 0)
}

class StatusBarRefreshTest : BasePlatformTestCase() {
    fun testRefreshBeforeAttachDoesNotDeliverUnavailableAfterAttach() = withHolder { holder, server ->
        val results = mutableListOf<IndexingRefreshResult>()
        requireNotNull(holder.refreshIndexingStatus { results.add(it) })
        assertTrue(holder.bus.controls.isEmpty())
        assertEquals(0, server.requestCount)

        start(holder)
        holder.helloFromWorker()
        holder.deliverUiCallbacks()
        assertTrue("the pre-attachment result must not reach the new attachment", results.isEmpty())
        assertEquals(1, holder.bus.controls.size)
    }

    fun testInFlightRefreshIsKeptAcrossTransportResync() = withHolder { holder, server ->
        start(holder)
        val old = holder.bus.streams.single()
        holder.helloFromWorker(old)
        val results = mutableListOf<IndexingRefreshResult>()
        holder.bus.ackMode = AckMode.OFF
        requireNotNull(holder.refreshIndexingStatus { results.add(it) })
        val initialReset = holder.bus.controls.last()
        old.end()
        holder.deliverUiCallbacks()
        assertTrue(results.isEmpty())

        holder.busClockFake.advance(1_000)
        val connection = holder.helloFromWorker()
        val replay = holder.bus.controls.last()
        assertNotSame(initialReset, replay)
        assertEquals(connection, replay.connectionId)
        val indexing = requireNotNull(replay.replace).single { it.get("topic").asString == "workspace.indexing" }
        assertEquals(key("workspace.indexing").toJson(), indexing)
        holder.refreshIndexingStatus { fail("The refresh is still pending across resync") }
        assertSame(replay, holder.bus.controls.last())
        holder.deliverUiCallbacks()
        assertTrue("a reconnect is not a successful refresh until its replacement is acknowledged", results.isEmpty())
        holder.bus.ack(replay)
        holder.deliverUiCallbacks()
        assertEquals(listOf(IndexingRefreshResult.CHECKED), results)
        assertEquals(0, server.requestCount)
    }

    fun testExplicitRefreshCoalescesIntoOneTargetedResetAndReportsBusOutcome() = withHolder { holder, server ->
        val results = mutableListOf<IndexingRefreshResult>()
        requireNotNull(holder.refreshIndexingStatus { results.add(it) })
        holder.deliverUiCallbacks()
        assertEquals(listOf(IndexingRefreshResult.UNAVAILABLE), results)
        assertTrue(holder.bus.controls.isEmpty())

        start(holder)
        val stream = holder.bus.streams.single()
        val connection = holder.helloFromWorker(stream)
        holder.bus.ackMode = AckMode.OFF
        requireNotNull(holder.refreshIndexingStatus { results.add(it) })
        holder.refreshIndexingStatus { fail("A coalesced refresh must not report a second result") }
        assertEquals(2, holder.bus.controls.size)
        val reset = holder.bus.controls.last()
        assertEquals(connection, reset.connectionId)
        assertEquals(listOf(key("workspace.indexing").toJson()), reset.reset)
        assertNull(reset.replace)
        assertEquals(0, server.requestCount)
        holder.bus.ack(reset)
        holder.deliverUiCallbacks()
        assertEquals(listOf(IndexingRefreshResult.UNAVAILABLE, IndexingRefreshResult.CHECKED), results)

        requireNotNull(holder.refreshIndexingStatus { results.add(it) })
        val refused = holder.bus.controls.last()
        stream.push(topicError(key("workspace.indexing"), "unavailable", refused.requestId))
        holder.deliverUiCallbacks()
        assertEquals(listOf(IndexingRefreshResult.UNAVAILABLE, IndexingRefreshResult.CHECKED, IndexingRefreshResult.FAILED), results)
        assertEquals(0, server.requestCount)
    }

    fun testRefreshDropsAnAlreadyQueuedCompletionWhenTheSameRouteIsReattached() = withHolder { holder, _ ->
        start(holder)
        val old = holder.bus.streams.single()
        holder.helloFromWorker(old)
        val results = mutableListOf<IndexingRefreshResult>()
        requireNotNull(holder.refreshIndexingStatus { results.add(it) })
        assertNotNull(holder.bus.controls.last().reset)
        assertTrue("the acknowledged result is still queued on the EDT", results.isEmpty())

        assertTrue(offEdt { holder.wakeWorkerForRetry("reattach-same-route") })
        assertTrue(old.closed)
        assertEquals(1, holder.bus.streamEndpoints.distinct().size)
        holder.helloFromWorker()
        holder.bus.ackMode = AckMode.OFF
        requireNotNull(holder.refreshIndexingStatus { results.add(it) })
        val current = holder.bus.controls.last()
        holder.deliverUiCallbacks()
        assertTrue("the first attachment's queued ACK must not be delivered", results.isEmpty())
        holder.bus.ack(current)
        holder.deliverUiCallbacks()
        assertEquals(listOf(IndexingRefreshResult.CHECKED), results)
    }

    fun testRefreshCancellationSuppressesItsCallbackWithoutStoppingTheSharedFeed() = withHolder { holder, _ ->
        start(holder)
        val stream = holder.bus.streams.single()
        holder.helloFromWorker(stream)
        val results = mutableListOf<IndexingRefreshResult>()
        holder.bus.ackMode = AckMode.OFF
        requireNotNull(holder.refreshIndexingStatus { results.add(it) }).invoke()
        val cancelled = holder.bus.controls.last()
        holder.bus.ack(cancelled)
        holder.deliverUiCallbacks()
        assertTrue(results.isEmpty())
        assertFalse(stream.closed)

        requireNotNull(holder.refreshIndexingStatus { results.add(it) })
        val next = holder.bus.controls.last()
        assertNotSame(cancelled, next)
        holder.bus.ack(next)
        holder.deliverUiCallbacks()
        assertEquals(listOf(IndexingRefreshResult.CHECKED), results)
    }

    private fun start(holder: TestLspProcessHolder) = offEdt { holder.ensureStartedBlockingForTest("status-bar") }

    private fun <T> offEdt(block: () -> T): T =
        ApplicationManager.getApplication().executeOnPooledThread<T> { block() }.get(5, TimeUnit.SECONDS)

    private fun withHolder(block: (TestLspProcessHolder, MockWebServer) -> Unit) {
        MockWebServer().use { server ->
            server.start()
            val fake = FakeDaemonClient().apply { baseUrlOverride = server.url("/p/project-fixture/").toUri() }
            val holder = TestLspProcessHolder(project, fake)
            try {
                block(holder, server)
            } finally {
                holder.dispose()
            }
        }
    }
}
