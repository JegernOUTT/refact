package com.smallcloud.refactai.eventbus

import com.google.gson.JsonObject
import com.smallcloud.refactai.lsp.IndexingRefreshResult
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import java.io.IOException
import java.net.URI

class EventBusOwnerTest {
    private val heartbeat = busRecord("heartbeat", JsonObject())

    @Test
    fun oneSubscriptionAfterHelloWithBearerOnBothRequests() {
        val h = Harness()
        NativeBusState(h.owner, RecordingSink())
        val c = h.connect()
        assertEquals(1, h.transport.streams.size)
        assertEquals(1, h.transport.controls.size)
        val control = h.transport.controls[0]
        assertEquals(NATIVE_TOPICS, control.replacedTopics)
        assertEquals(c.connectionId, control.connectionId)
        assertNull(control.request.get("reset"))
        assertEquals("daemon-token", h.transport.streamEndpoints[0].authToken)
        assertEquals("daemon-token", h.transport.controlEndpoints[0].authToken)
        assertEquals(URI("http://127.0.0.1:8488/p/project-fixture/v1/event-bus"), h.transport.streamEndpoints[0].streamUrl)
        assertEquals(URI("http://127.0.0.1:8488/p/project-fixture/v1/event-bus/control"), h.transport.controlEndpoints[0].controlUrl)
        assertEquals(listOf("connected"), h.events)
    }

    @Test
    fun repeatingAnInterestWhileItsFirstCommitIsPendingDoesNotReversePageAcks() {
        val h = Harness()
        val view = TestView(h.owner)
        val c = h.connect()
        view.ready()
        h.transport.ackMode = AckMode.OFF
        view.replace(listOf(ROOTS), 1)
        view.replace(listOf(ROOTS), 2)
        view.replace(listOf(ROOTS), 2)
        assertTrue(view.acks().isEmpty())
        h.transport.ack(h.transport.controls.single())
        assertEquals(listOf(1L to 1L, 2L to 2L), view.acks())
        c.stream.push(frame(ROOTS, "snapshot", "0", 1, ROOTS_VALUE))
        assertEquals(listOf(2L), view.revisions())
    }

    @Test
    fun rejectingAnOversizedUnionDoesNotDisturbNativeOrOtherViews() {
        val keyLimit = (1..123).map { key("fixture.$it") }
        val byteLimit = (1..40).map { TopicKey("fixture.$it", Scope.Project("project-fixture", resourceId = "x".repeat(900))) }
        for (requested in listOf(keyLimit, byteLimit)) {
            val h = Harness()
            NativeBusState(h.owner, RecordingSink())
            val incumbent = TestView(h.owner)
            val newcomer = TestView(h.owner)
            val c = h.connect()
            incumbent.ready()
            newcomer.ready()
            incumbent.replace(listOf(ROOTS))
            newcomer.replace(requested)
            assertEquals(listOf("connected"), h.events)
            assertEquals(2, h.transport.controls.size)
            val error = newcomer.bus("topic_error").single().getAsJsonObject("payload")
            assertEquals("invalid_control", error.get("code").asString)
            assertEquals(1L, error.get("request_id").asLong)
            assertTrue(newcomer.acks().isEmpty())
            c.stream.push(frame(ROOTS, "snapshot", "0", h.transport.revisionOf(c.connectionId), ROOTS_VALUE))
            assertEquals(listOf("snapshot"), incumbent.types())
            newcomer.replace(listOf(THREAD))
            assertEquals(2L, newcomer.acks().single().first)
            assertEquals(1, h.transport.streams.size)
        }
    }

    @Test
    fun aViewCannotExhaustTheNativeBudget() {
        val h = Harness()
        NativeBusState(h.owner, RecordingSink())
        val view = TestView(h.owner)
        h.connect()
        view.ready()
        view.replace((1..123).map { key("fixture.$it") })
        assertEquals("invalid_control", view.bus("topic_error").single().getAsJsonObject("payload").get("code").asString)
        assertEquals(NATIVE_TOPICS, h.transport.controls.single().replacedTopics)
        assertEquals(listOf("connected"), h.events)
    }

    @Test
    fun atomicBudgetIncludesTheWorstCaseResetList() {
        val h = Harness()
        val view = TestView(h.owner)
        h.connect()
        view.ready()
        val wide = (1..78).map { key("chat.thread", it.toString().padStart(128, 'x')) }
        view.replace(wide)
        assertEquals("invalid_control", view.bus("topic_error").single().getAsJsonObject("payload").get("code").asString)
        assertTrue(h.transport.controls.isEmpty())
        view.replace(wide.take(12))
        assertEquals(2L, view.acks().single().first)
    }

    @Test
    fun aRefusalCannotAcknowledgePipelinedReplacementsDependingOnTheRefusedKey() {
        val h = Harness()
        val v = TestView(h.owner)
        val c = h.connect()
        v.ready()
        h.transport.ackMode = AckMode.OFF
        v.replace(listOf(ROOTS, THREAD), 1)
        v.replace(listOf(ROOTS, THREAD), 2)
        val request = h.transport.controls.single()
        c.stream.push(topicError(THREAD, "not_found", request.requestId))
        request.respond(404, json("""{"code":"not_found"}"""))
        assertTrue(v.acks().isEmpty())
        assertEquals(listOf(1L, 2L), v.bus("topic_error").map { it.getAsJsonObject("payload").get("request_id").asLong })
        assertEquals(listOf("connected"), h.events)
    }

    @Test
    fun aRefusedKeyRemovedByTheNextRequestStillFailsOnlyItsDependentRequest() {
        val h = Harness()
        val v = TestView(h.owner)
        val c = h.connect()
        v.ready()
        h.transport.ackMode = AckMode.OFF
        v.replace(listOf(ROOTS, THREAD), 1)
        v.replace(listOf(ROOTS), 2)
        val first = h.transport.controls.single()
        first.respond(404, json("""{"code":"not_found"}"""))
        c.stream.push(topicError(THREAD, "not_found", first.requestId))
        assertTrue(v.acks().isEmpty())
        val error = v.bus("topic_error").single().getAsJsonObject("payload")
        assertEquals(1L, error.get("request_id").asLong)
        val retry = h.transport.controls.last()
        assertEquals(listOf("workspace.roots"), retry.replacedTopics)
        h.transport.ack(retry)
        assertEquals(listOf(2L to 2L), v.acks())
        assertEquals(listOf("connected"), h.events)
    }

    @Test
    fun aKeyRefusalOnRemovalOnlyReplaceKeepsTheFeed() {
        for (errorFirst in listOf(true, false)) {
            val h = Harness()
            val v = TestView(h.owner)
            val c = h.connect()
            v.ready()
            v.replace(listOf(ROOTS, THREAD), 1)
            h.transport.ackMode = AckMode.OFF
            v.replace(listOf(THREAD), 2)
            val request = h.transport.controls.last()
            val error = topicError(THREAD, "not_found", request.requestId)
            if (errorFirst) c.stream.push(error)
            request.respond(404, json("""{"code":"not_found"}"""))
            if (!errorFirst) c.stream.push(error)
            assertEquals(listOf("connected"), h.events)
            assertEquals(emptyList<String>(), h.transport.controls.last().replacedTopics)
            h.transport.ack(h.transport.controls.last())
            assertEquals(listOf(1L), v.acks().map { it.first })
            assertEquals(2L, v.bus("topic_error").single().getAsJsonObject("payload").get("request_id").asLong)
        }
    }

    @Test
    fun keyOnlyRevocationSettlesAWaitingNativeRefreshAsFailedWithoutClosing() {
        val h = Harness()
        val state = NativeBusState(h.owner, RecordingSink())
        val c = h.connect()
        h.transport.ackMode = AckMode.OFF
        val results = mutableListOf<IndexingRefreshResult>()
        state.refreshIndexing { results.add(it) }
        val reset = h.transport.controls.last()
        c.stream.push(topicError(key("workspace.indexing"), "revoked"))
        h.transport.ack(reset)
        assertEquals(listOf(IndexingRefreshResult.FAILED), results)
        assertEquals(listOf("connected"), h.events)
        assertEquals(1, h.transport.streams.size)
    }

    @Test
    fun theEndpointNeverPutsTheTokenInAUrlOrAString() {
        val endpoint = BusEndpoint.project(URI("http://127.0.0.1:8488/p/project-fixture/?daemon_token=leak"), "  secret  ")
        assertEquals("secret", endpoint.authToken)
        assertFalse(endpoint.streamUrl.toString().contains("secret"))
        assertFalse(endpoint.streamUrl.toString().contains("leak"))
        assertFalse(endpoint.toString().contains("secret"))
        assertNull(BusEndpoint.project(URI("http://127.0.0.1:8488/"), "   ").authToken)
    }

    @Test
    fun idleBusKeepsExactlyOneStreamAndNothingIsRequestedAgain() {
        val h = Harness()
        NativeBusState(h.owner, RecordingSink())
        val c = h.connect()
        repeat(8) {
            h.clock.advance(15_000)
            c.stream.push(heartbeat)
        }
        assertEquals(1, h.transport.streams.size)
        assertEquals(1, h.transport.controls.size)
        assertEquals(listOf("connected"), h.events)
    }

    @Test
    fun silenceLosesTheConnectionOnceThenRetriesWithBackoffThenEscalatesOnce() {
        val h = Harness()
        h.connect()
        h.clock.advance(44_999)
        assertEquals(listOf("connected"), h.events)
        h.clock.advance(1)
        assertEquals(listOf("connected", "lost:liveness"), h.events)
        assertEquals(listOf(1_000L), h.clock.delays())
        h.clock.advance(100_000)
        assertEquals(listOf("connected", "lost:liveness", "failed:unreachable"), h.events)
        assertEquals("one stream per attempt, then no more", 4, h.transport.streams.size)
        assertEquals(0, h.clock.pending())
        h.clock.advance(600_000)
        assertEquals(4, h.transport.streams.size)
        assertEquals(BusState.FAILED, h.owner.status())
    }

    @Test
    fun theDeadlineFollowsTheServerHelloAndIsRenewedByAnyTraffic() {
        val h = Harness()
        h.owner.attach(h.endpoint)
        val stream = h.transport.streams[0]
        h.transport.hello(stream, deadlineMs = 5_000)
        h.clock.advance(4_000)
        stream.push(heartbeat)
        h.clock.advance(4_000)
        assertEquals("traffic renewed the deadline", listOf("connected"), h.events)
        h.clock.advance(1_001)
        assertEquals(listOf("connected", "lost:liveness"), h.events)
    }

    @Test
    fun reconnectBackoffDoublesToTheCapAndIsJitteredWithinHalfToFull() {
        val h = Harness(escalateAfter = 99)
        h.transport.openError = { BusHttpException(503) }
        h.owner.attach(h.endpoint)
        val delays = ArrayList<Long>()
        repeat(8) {
            val delay = h.clock.delays().single()
            delays.add(delay)
            h.clock.advance(delay)
        }
        assertEquals(listOf(1_000L, 2_000L, 4_000L, 8_000L, 16_000L, 30_000L, 30_000L, 30_000L), delays)
        assertEquals(emptyList<String>(), h.events)
        val half = Harness(escalateAfter = 99)
        half.clock.randomValue = 0.0
        half.transport.openError = { BusHttpException(503) }
        half.owner.attach(half.endpoint)
        assertEquals(listOf(500L), half.clock.delays())
    }

    @Test
    fun aRecoveredConnectionResetsTheBackoffAndTheFailureCount() {
        val h = Harness()
        h.transport.openError = { index -> if (index < 2) BusHttpException(503) else null }
        h.owner.attach(h.endpoint)
        assertEquals(listOf(1_000L), h.clock.delays())
        h.clock.advance(1_000)
        assertEquals(listOf(2_000L), h.clock.delays())
        h.clock.advance(2_000)
        val live = h.transport.streams[2]
        h.transport.hello(live)
        assertEquals(listOf("connected"), h.events)
        live.end()
        assertEquals(listOf("connected", "lost:closed"), h.events)
        assertEquals("the delay starts over", listOf(1_000L), h.clock.delays())
    }

    @Test
    fun reconnectResumesWithPerTopicCursorsAndAnInterruptedSnapshotRestartsFresh() {
        val h = Harness()
        val seen = RecordingSink()
        NativeBusState(h.owner, seen)
        val c = h.connect()
        c.stream.push(Fixtures.record("workspace.indexing", "snapshot"))
        c.stream.push(Fixtures.record("workspace.indexing", "snapshot").also {
            it.addProperty("seq", "1")
            it.addProperty("type", "delta")
            it.add("payload", json("""{"schema_version":1,"section":"indexing","value":null}"""))
        })
        assertNull(seen.indexing.last())
        val begin = frame(key("catalog.caps"), "snapshot_begin", "9", 1, json("""{"encoding":"base64-json","byte_length":10,"chunk_count":2}"""))
        c.stream.push(begin)
        c.stream.end()
        assertEquals(listOf("connected", "lost:closed"), h.events)
        h.clock.advance(1_000)
        val again = h.transport.streams[1]
        h.transport.hello(again)
        val control = h.transport.controls.last()
        assertEquals("request IDs restart on each physical connection", 1L, control.requestId)
        assertEquals("a", control.cursorOf("workspace.indexing")?.get("epoch")?.asString)
        assertEquals("1", control.cursorOf("workspace.indexing")?.get("seq")?.asString)
        assertNull("an interrupted chunked snapshot has no cursor to resume from", control.cursorOf("catalog.caps"))
        assertNull(control.cursorOf("engine.identity"))
    }

    @Test
    fun aSequenceGapRequestsExactlyOneResyncAndDropsDeltasUntilTheSnapshot() {
        val h = Harness()
        val seen = RecordingSink()
        NativeBusState(h.owner, seen)
        val c = h.connect()
        val roots = key("workspace.indexing")
        val snapshot = Fixtures.record("workspace.indexing", "snapshot")
        c.stream.push(snapshot)
        assertEquals(1, seen.indexing.size)
        fun delta(seq: String) = Fixtures.record("workspace.indexing", "snapshot").also {
            it.addProperty("seq", seq)
            it.addProperty("type", "delta")
            it.add("payload", json("""{"schema_version":1,"section":"indexing","value":null}"""))
        }
        c.stream.push(delta("3"))
        assertEquals(2, h.transport.controls.size)
        val reset = h.transport.controls.last()
        assertEquals(listOf(roots.toJson()), reset.reset)
        assertNull(reset.request.get("replace"))
        c.stream.push(delta("4"))
        assertEquals("no second resync while one is outstanding", 2, h.transport.controls.size)
        assertEquals("nothing is applied before the snapshot", 1, seen.indexing.size)
        c.stream.push(snapshot.deepCopy().also {
            it.addProperty("seq", "5")
            it.addProperty("subscription_revision", h.transport.revisionOf(c.connectionId))
        })
        assertEquals(2, seen.indexing.size)
    }

    @Test
    fun serverGapRecordsClearTheCursorAndTheNextSnapshotContinuesContiguously() {
        val h = Harness()
        val seen = RecordingSink()
        NativeBusState(h.owner, seen)
        val c = h.connect()
        c.stream.push(Fixtures.record("workspace.indexing", "snapshot"))
        c.stream.push(frame(key("workspace.indexing"), "gap", "1", 1, json("""{"reason":"replay_expired"}""")))
        val after = Fixtures.record("workspace.indexing", "snapshot").also { it.addProperty("seq", "2") }
        c.stream.push(after)
        assertEquals(2, seen.indexing.size)
        c.stream.push(Fixtures.record("workspace.indexing", "snapshot").also {
            it.addProperty("seq", "3")
            it.addProperty("type", "delta")
            it.add("payload", json("""{"schema_version":1,"section":"indexing","value":null}"""))
        })
        assertEquals(3, seen.indexing.size)
        assertEquals("a gap alone does not make the client ask again", 1, h.transport.controls.size)
    }

    @Test
    fun aSupersededAttachmentCannotTouchTheNewOne() {
        val h = Harness()
        val first = h.owner.attach(h.endpoint)
        val old = h.transport.streams[0]
        val second = h.owner.attach(h.endpoint)
        assertTrue(second > first)
        assertEquals(second, h.owner.attachmentGeneration())
        assertEquals(2, h.transport.streams.size)
        assertTrue("the superseded stream is closed", old.closed)
        h.transport.hello(old)
        old.end()
        assertEquals("nothing from the superseded stream is observed", emptyList<String>(), h.events)
        h.transport.hello(h.transport.streams[1])
        assertEquals(listOf("connected"), h.events)
    }

    @Test
    fun aQueuedHelloCannotConnectAfterASuccessorGenerationIsIssued() {
        val tasks = ArrayDeque<Runnable>()
        val h = Harness(executor = java.util.concurrent.Executor { tasks.addLast(it) })
        h.owner.attach(h.endpoint)
        tasks.removeFirst().run()
        h.transport.hello(h.transport.streams.single())
        h.owner.attach(h.endpoint)
        while (tasks.isNotEmpty()) tasks.removeFirst().run()
        assertTrue(h.events.isEmpty())
        h.transport.hello(h.transport.streams.last())
        while (tasks.isNotEmpty()) tasks.removeFirst().run()
        assertEquals(listOf("connected"), h.events)
    }

    @Test
    fun disposeAndDetachStopTheFeedWithNothingLeftToRestart() {
        val h = Harness()
        NativeBusState(h.owner, RecordingSink())
        val c = h.connect()
        h.owner.detach()
        assertTrue(c.stream.closed)
        assertEquals(0, h.clock.pending())
        assertEquals(BusState.IDLE, h.owner.status())
        h.clock.advance(600_000)
        assertEquals(1, h.transport.streams.size)
        h.owner.attach(h.endpoint)
        assertEquals("a detached owner attaches again", 2, h.transport.streams.size)
        h.owner.dispose()
        assertEquals(BusState.DISPOSED, h.owner.status())
        assertTrue(h.transport.streams[1].closed)
        assertEquals(0, h.clock.pending())
        h.owner.attach(h.endpoint)
        assertEquals("a disposed owner never opens a feed", 2, h.transport.streams.size)
    }

    @Test
    fun terminalProtocolFailuresAreVisibleAndNeverRetried() {
        val cases = listOf<Pair<Throwable, String>>(
            BusHttpException(401) to "auth", BusHttpException(403) to "auth", BusHttpException(404) to "unsupported",
            BusHttpException(405) to "unsupported", BusHttpException(410) to "unsupported", BusHttpException(501) to "unsupported",
            BusUnsupportedException("text/html") to "unsupported",
        )
        for ((error, kind) in cases) {
            val h = Harness()
            h.transport.openError = { error }
            h.owner.attach(h.endpoint)
            assertEquals(error.message, listOf("failed:$kind"), h.events)
            assertEquals(0, h.clock.pending())
            h.clock.advance(60_000)
            assertEquals("no dual path and no retry", 1, h.transport.streams.size)
        }
        val transient = Harness()
        transient.transport.openError = { BusHttpException(503) }
        transient.owner.attach(transient.endpoint)
        assertEquals(emptyList<String>(), transient.events)
        assertEquals("5xx is retried with backoff", listOf(1_000L), transient.clock.delays())
    }

    @Test
    fun helloIdentityAndFirstRecordAreChecked() {
        val wrongKind = Harness()
        wrongKind.owner.attach(BusEndpoint.daemon(URI("http://127.0.0.1:8488/"), "t"))
        wrongKind.transport.hello(wrongKind.transport.streams[0], kind = "worker")
        assertEquals(listOf("failed:identity_mismatch"), wrongKind.events)

        val projectless = Harness()
        projectless.owner.attach(projectless.endpoint)
        projectless.transport.hello(projectless.transport.streams[0], kind = "daemon", projectId = null)
        assertEquals("a project feed must name its project", listOf("failed:identity_mismatch"), projectless.events)

        val daemonServed = Harness()
        daemonServed.owner.attach(daemonServed.endpoint)
        daemonServed.transport.hello(daemonServed.transport.streams[0], kind = "daemon", projectId = "project-fixture", nonce = "launch-fixture")
        assertEquals("a daemon-served project feed is accepted", listOf("connected"), daemonServed.events)

        val notHello = Harness()
        notHello.owner.attach(notHello.endpoint)
        notHello.transport.streams[0].push(heartbeat)
        assertEquals(listOf("failed:protocol"), notHello.events)

        val malformed = Harness()
        malformed.connect()
        malformed.transport.streams[0].pushRaw("{\"v\":1,")
        assertEquals(listOf("connected", "failed:protocol"), malformed.events)
    }

    @Test
    fun shutdownReconnectsButAnAuthorityClosingIsTerminalWithoutAnotherOpen() {
        for (code in listOf("revoked", "shutdown", "unauthorized")) {
            val h = Harness()
            val c = h.connect()
            val view = TestView(h.owner)
            view.ready()
            c.stream.push(closing(code))
            c.stream.end()
            assertEquals(code, view.bus("closing").single().getAsJsonObject("payload").get("code").asString)
            if (code == "shutdown") {
                assertEquals(listOf("connected", "lost:closing"), h.events)
                assertEquals(listOf(1_000L), h.clock.delays())
            } else {
                assertEquals(code, listOf("connected", "failed:auth"), h.events)
                assertEquals(emptyList<Long>(), h.clock.delays())
                h.clock.advance(120_000)
                assertEquals(1, h.transport.streams.size)
            }
        }
    }

    @Test
    fun controlFailuresReconnectOrFailByStatus() {
        val transport = Harness()
        transport.transport.ackMode = AckMode.OFF
        NativeBusState(transport.owner, RecordingSink())
        transport.connect()
        transport.transport.controls[0].failWith(IOException("socket hang up"))
        assertEquals(listOf("connected", "lost:control"), transport.events)
        assertEquals(listOf(1_000L), transport.clock.delays())

        for ((status, expected) in listOf(503 to "lost:control", 429 to "lost:control", 401 to "failed:auth", 403 to "failed:auth", 404 to "failed:unsupported", 422 to "failed:control_rejected")) {
            val h = Harness()
            h.transport.ackMode = AckMode.OFF
            NativeBusState(h.owner, RecordingSink())
            h.connect()
            h.transport.controls[0].respondRaw(status, "{}")
            assertEquals(status.toString(), listOf("connected", expected), h.events)
        }
        val malformed = Harness()
        malformed.transport.ackMode = AckMode.OFF
        NativeBusState(malformed.owner, RecordingSink())
        malformed.connect()
        malformed.transport.controls[0].respondRaw(200, """{"request_id":99,"subscription_revision":1}""")
        assertEquals("a response must echo its request", listOf("connected", "failed:protocol"), malformed.events)
    }

    @Test
    fun aCommitIsIdempotentWhicheverOfTheResponseOrTheStreamAckComesFirst() {
        for (mode in listOf(AckMode.STREAM_FIRST, AckMode.HTTP_FIRST)) {
            val h = Harness()
            h.transport.ackMode = mode
            val v = TestView(h.owner)
            h.connect()
            v.ready()
            v.replace(listOf(ROOTS))
            assertEquals(mode.name, listOf(1L to 1L), v.acks())
            assertEquals(1, h.transport.controls.size)
        }
    }

    @Test
    fun oneConnectionServesTheNativeConsumerAndEveryView() {
        val h = Harness()
        val seen = RecordingSink()
        NativeBusState(h.owner, seen)
        val a = TestView(h.owner, "a")
        val b = TestView(h.owner, "b")
        val c = h.connect()
        a.ready()
        b.ready()
        assertEquals(1, a.bus("hello").size)
        a.replace(listOf(ROOTS, THREAD))
        b.replace(listOf(THREAD))
        val topics = h.transport.controls.flatMap { it.replacedTopics }.toSet()
        assertTrue(topics.containsAll(NATIVE_TOPICS + listOf("workspace.roots", "chat.thread")))
        assertEquals("no stream beyond the single physical one", 1, h.transport.streams.size)
        c.stream.push(Fixtures.record("workspace.indexing", "snapshot").also { it.addProperty("subscription_revision", h.transport.revisionOf(c.connectionId)) })
        assertEquals("native consumer sees its own topic", 1, seen.indexing.size)
        assertEquals("a view only sees what it subscribed to", emptyList<JsonObject>(), a.data("workspace.indexing"))
    }

    @Test
    fun aViewCanSubscribeToNewTopicsAndReceivesOpaquePayloadsAtItsAcknowledgedRevision() {
        val h = Harness()
        val view = TestView(h.owner)
        val other = TestView(h.owner, "other")
        val buddy = key("buddy.state")
        val mcp = key("mcp.status")
        val c = h.connect()
        assertTrue(view.ready())
        assertTrue(other.ready())
        assertTrue(view.replace(listOf(buddy, mcp), id = 37))
        val replace = h.transport.controls.last()
        assertEquals(setOf(buddy.toJson(), mcp.toJson()), replace.replace!!.toSet())
        assertEquals(37L, view.acks().single().first)
        val viewRevision = view.acks().single().second

        // Advance the engine's revision without changing the first view's interests.
        assertTrue(other.replace(listOf(ROOTS)))
        val engineRevision = h.transport.revisionOf(c.connectionId)
        assertTrue(engineRevision > viewRevision)
        val records = listOf(
            frame(buddy, "snapshot", "0", engineRevision, json("""{"unknown":[3,null,false]}""")),
            frame(mcp, "snapshot", "0", engineRevision, com.google.gson.JsonParser.parseString("""["mcp",{"x":4}]""")),
            frame(mcp, "delta", "1", engineRevision, com.google.gson.JsonPrimitive("opaque payload")),
        )
        c.stream.push(*records.toTypedArray())
        assertEquals(records.map { it.deepCopy().apply { addProperty("subscription_revision", viewRevision) } }, view.data())
        assertTrue("uninterested pages do not receive new topics", other.data().isEmpty())
        assertTrue(view.reset(listOf(mcp), id = 38))
        assertEquals(listOf(mcp.toJson()), h.transport.controls.last().reset)
        assertEquals(38L, view.acks().last().first)
    }

    @Test
    fun everyForwardedFrameCarriesTheViewsCurrentlyAcknowledgedRevision() {
        val h = Harness()
        val v = TestView(h.owner)
        val c = h.connect()
        v.ready()
        v.replace(listOf(ROOTS))
        c.stream.push(frame(ROOTS, "snapshot", "0", h.transport.revisionOf(c.connectionId), ROOTS_VALUE))
        assertEquals(listOf(1L), v.revisions("workspace.roots"))
        v.replace(listOf(ROOTS, THREAD))
        assertEquals(listOf(1L to 1L, 2L to 2L), v.acks())
        c.stream.push(frame(ROOTS, "delta", "1", h.transport.revisionOf(c.connectionId), ROOTS_VALUE))
        assertEquals("A's frames carry the revision of the request that added B", listOf(1L, 2L), v.revisions("workspace.roots"))
        assertEquals(listOf("snapshot", "delta"), v.types("workspace.roots"))
    }

    @Test
    fun disposeThenReadyThenReplaceWithRequestIdOneWorksOnTheSamePhysicalConnection() {
        val h = Harness()
        val v = TestView(h.owner)
        val c = h.connect()
        v.ready()
        v.replace(listOf(ROOTS), id = 1)
        assertEquals(listOf(1L), v.acks().map { it.first })
        c.stream.push(frame(ROOTS, "snapshot", "0", h.transport.revisionOf(c.connectionId), ROOTS_VALUE))
        assertEquals(1, v.data("workspace.roots").size)
        v.dispose()
        v.posted.clear()
        assertTrue("a late frame of the disposed page goes nowhere", c.stream.run { push(frame(ROOTS, "delta", "1", h.transport.revisionOf(c.connectionId), ROOTS_VALUE)); true })
        assertEquals(emptyList<JsonObject>(), v.posted)
        assertTrue("replace before ready is ignored", v.replace(listOf(ROOTS), id = 1))
        assertEquals(emptyList<JsonObject>(), v.bus("subscription_ack"))
        v.ready()
        assertEquals("ready replays the current hello on the existing connection", 1, v.bus("hello").size)
        v.replace(listOf(ROOTS), id = 1)
        assertEquals("request ids restart at 1", 1L, v.acks().last().first)
        assertEquals("no other physical stream was opened", 1, h.transport.streams.size)
        c.stream.push(frame(ROOTS, "snapshot", "2", h.transport.revisionOf(c.connectionId), ROOTS_VALUE))
        assertEquals(listOf("snapshot"), v.types("workspace.roots"))
        v.repeatReady()
        assertEquals("a duplicate ready cannot reset its port", 1, v.bus("hello").size)
    }

    @Test
    fun establishedKeysKeepTheirCursorsInEveryReplaceSoTheEngineDoesNotResnapshotThem() {
        val h = Harness()
        val v = TestView(h.owner)
        val c = h.connect()
        v.ready()
        v.replace(listOf(ROOTS), 1)
        c.stream.push(frame(ROOTS, "snapshot", "0", 1, ROOTS_VALUE), frame(ROOTS, "delta", "1", 1, ROOTS_VALUE))
        v.replace(listOf(ROOTS, THREAD), 2)
        val request = h.transport.controls.last()
        assertEquals(listOf("workspace.roots", "chat.thread"), request.replacedTopics)
        assertEquals("1", request.cursorOf("workspace.roots")?.get("seq")?.asString)
        assertNull(request.cursorOf("chat.thread"))
        assertNull(request.request.get("reset"))
        v.reset(listOf(ROOTS), 3)
        assertEquals(listOf(ROOTS.toJson()), h.transport.controls.last().reset)
        v.replace(listOf(ROOTS, THREAD, SKILLS), 4)
        assertNull("a key still owed its snapshot has no cursor to resume from", h.transport.controls.last().cursorOf("workspace.roots"))
    }

    @Test
    fun aViewJoiningAnEstablishedKeyTriggersOneTargetedResetAndGatesStaleFrames() {
        val h = Harness()
        val a = TestView(h.owner, "a")
        val b = TestView(h.owner, "b")
        val c = h.connect()
        a.ready()
        b.ready()
        a.replace(listOf(ROOTS), 1)
        c.stream.push(frame(ROOTS, "snapshot", "0", 1, ROOTS_VALUE))
        assertEquals(1, a.data("workspace.roots").size)
        b.replace(listOf(ROOTS), 1)
        val reset = h.transport.controls.last()
        assertNull("membership is unchanged; only a resync is requested", reset.request.get("replace"))
        assertEquals(listOf(ROOTS.toJson()), reset.reset)
        assertEquals(listOf(1L to 1L), b.acks())
        val committed = h.transport.revisionOf(c.connectionId)
        c.stream.push(frame(ROOTS, "delta", "1", committed - 1, ROOTS_VALUE), frame(ROOTS, "delta", "1", committed, ROOTS_VALUE))
        assertEquals("no delta reaches a joiner before its snapshot", 0, b.data("workspace.roots").size)
        assertEquals("frames of the superseded incarnation are dropped for everyone", 1, a.data("workspace.roots").size)
        c.stream.push(frame(ROOTS, "snapshot", "2", committed, ROOTS_VALUE))
        assertEquals(listOf("snapshot"), b.types("workspace.roots"))
        assertEquals("the existing view is resynced too", listOf("snapshot", "snapshot"), a.types("workspace.roots"))
        c.stream.push(frame(ROOTS, "delta", "3", committed, ROOTS_VALUE))
        assertEquals(2, b.data("workspace.roots").size)
    }

    @Test
    fun aChunkSequenceStartedUnderAnOlderRevisionIsNeverMixedIntoTheNewGeneration() {
        val h = Harness()
        val a = TestView(h.owner, "a")
        val c = h.connect()
        a.ready()
        a.replace(listOf(ROOTS), 1)
        c.stream.push(frame(ROOTS, "snapshot_begin", "4", 1, json("""{"encoding":"base64-json","byte_length":4,"chunk_count":2}""")))
        assertEquals(listOf("snapshot_begin"), a.types("workspace.roots"))
        a.replace(listOf(ROOTS, THREAD), 2)
        c.stream.push(frame(ROOTS, "snapshot_chunk", "4", h.transport.revisionOf(c.connectionId), json("""{"index":0,"data":"AAAA"}""")))
        assertEquals("the stray chunk of the older generation is not forwarded", listOf("snapshot_begin"), a.types("workspace.roots"))
        assertTrue("and the key is resynced instead", h.transport.controls.last().reset.orEmpty().isNotEmpty())
    }

    @Test
    fun framesThatBeatTheirAcknowledgementAreHeldThenDeliveredAfterTheAck() {
        val h = Harness()
        h.transport.ackMode = AckMode.OFF
        val v = TestView(h.owner)
        val c = h.connect()
        v.ready()
        v.replace(listOf(ROOTS), 1)
        c.stream.push(frame(ROOTS, "snapshot", "0", 1, ROOTS_VALUE))
        assertEquals(emptyList<JsonObject>(), v.data("workspace.roots"))
        h.transport.ack(h.transport.controls[0])
        assertEquals(listOf(1L to 1L), v.acks())
        assertEquals("the held snapshot follows the acknowledgement", listOf("snapshot"), v.types("workspace.roots"))
        assertTrue("ack first, frame second", v.posted.indexOfFirst { it.get("type").asString == "subscription_ack" } < v.posted.indexOfFirst { it.get("type").asString == "snapshot" })
    }

    @Test
    fun relayInputIsValidatedAndFencedByPageReadiness() {
        val h = Harness()
        val v = TestView(h.owner)
        val c = h.connect()
        assertFalse("unrelated messages are not the bridge's", v.relay.handleMessage("""{"type":"ide/openFile","payload":{}}"""))
        assertFalse(v.relay.handleMessage("not json mentioning \"eventBus/control\""))
        assertTrue(v.replace(listOf(ROOTS), 1))
        assertEquals("control before ready is ignored", 0, h.transport.controls.size)
        v.ready()
        assertTrue(v.rawControl("""{"request_id":1,"replace":[],"token":"stolen"}"""))
        assertTrue(v.logs.any { it.contains("rejected") })
        assertTrue(v.rawControl("""{"request_id":0,"replace":[]}"""))
        assertEquals("invalid controls never reach the connection", 0, h.transport.controls.size)
        assertTrue(v.relay.handleMessage("""{"type":"eventBus/frame","payload":{}}""").not())
        v.replace(listOf(ROOTS), 1)
        assertEquals(listOf(1L to 1L), v.acks())
        c.stream.end()
        assertEquals("a lost connection is announced to the page so it restarts its session", 1, v.bus("closing").size)
        v.relay.dispose()
        v.posted.clear()
        c.stream.push(heartbeat)
        assertEquals(emptyList<JsonObject>(), v.posted)
    }

    @Test
    fun aRefusedKeyVoidsTheViewsRequestNoAckAndTheNextRequestIsAcknowledged() {
        for (errorFirst in listOf(true, false)) {
            val h = Harness()
            h.transport.ackMode = AckMode.OFF
            val a = TestView(h.owner, "a")
            val c = h.connect()
            a.ready()
            a.replace(listOf(ROOTS, THREAD), 4)
            val first = h.transport.controls[0]
            assertEquals(listOf("workspace.roots", "chat.thread"), first.replacedTopics)
            val error = topicError(THREAD, "not_found", first.requestId)
            if (errorFirst) {
                c.stream.push(error)
                first.respond(404, json("""{"code":"not_found"}"""))
            } else {
                first.respond(404, json("""{"code":"not_found"}"""))
                assertEquals("nothing is re-sent before the refused key is known", 1, h.transport.controls.size)
                c.stream.push(error)
            }
            assertEquals(errorFirst.toString(), listOf("connected"), h.events)
            val errors = a.bus("topic_error").map { it.getAsJsonObject("payload") }
            assertEquals(1, errors.size)
            assertEquals(4L, errors[0].get("request_id").asLong)
            assertEquals("not_found", errors[0].get("code").asString)
            assertEquals("a refused request is never acknowledged", emptyList<JsonObject>(), a.bus("subscription_ack"))
            assertEquals("the keys the void request added left the union; nothing is re-sent", 1, h.transport.controls.size)
            a.replace(listOf(ROOTS), 5)
            val retry = h.transport.controls[1]
            assertEquals(listOf("workspace.roots"), retry.replacedTopics)
            assertTrue(retry.requestId > first.requestId)
            c.stream.push(frame(ROOTS, "snapshot", "0", 1, ROOTS_VALUE))
            assertEquals("no frame reaches the view before its acknowledgement", 0, a.data("workspace.roots").size)
            h.transport.ack(retry)
            assertEquals(listOf(5L to 2L), a.acks())
            assertEquals(listOf(2L), a.revisions("workspace.roots"))
            assertEquals("only the liveness deadline remains", 1, h.clock.pending())
        }
    }

    @Test
    fun oneUnsupportedNativeKeyDoesNotVoidTheOtherStartupSubscriptions() {
        for (errorFirst in listOf(true, false)) {
            val h = Harness()
            val seen = RecordingSink()
            NativeBusState(h.owner, seen)
            h.transport.ackMode = AckMode.OFF
            val c = h.connect()
            val first = h.transport.controls.single()
            val refused = topicError(key("catalog.caps"), "unsupported_topic", first.requestId)
            val response = json("""{"code":"unsupported_topic"}""")
            if (errorFirst) c.stream.push(refused)
            first.respond(404, response)
            if (!errorFirst) c.stream.push(refused)
            assertEquals(2, h.transport.controls.size)
            val retry = h.transport.controls.last()
            assertEquals(NATIVE_TOPICS.filterNot { it == "catalog.caps" }, retry.replacedTopics)
            h.transport.ack(retry)
            c.stream.push(Fixtures.record("workspace.indexing", "snapshot").also {
                it.addProperty("subscription_revision", h.transport.revisionOf(c.connectionId))
            })
            assertEquals(4L, seen.indexing.single()?.queued)
            assertEquals(listOf("connected"), h.events)
        }
    }

    @Test
    fun aRefusalThatNamesNoKeyIsAControlFailureAfterOneGracePeriod() {
        for ((status, code, expected) in listOf(Triple(404, "not_found", "failed:unsupported"), Triple(403, "unauthorized", "failed:auth"), Triple(400, "invalid_scope", "failed:control_rejected"))) {
            val h = Harness()
            h.transport.ackMode = AckMode.OFF
            val a = TestView(h.owner)
            h.connect()
            a.ready()
            a.replace(listOf(THREAD), 1)
            h.transport.controls[0].respond(status, json("""{"code":"$code"}"""))
            assertEquals("the grace period is a deadline, not a poll", listOf("connected"), h.events)
            h.clock.advance(REJECTION_GRACE_MS - 1)
            assertEquals(listOf("connected"), h.events)
            assertEquals("nothing is retried while waiting", 1, h.transport.controls.size)
            h.clock.advance(2)
            assertEquals(status.toString(), listOf("connected", expected), h.events)
        }
    }

    @Test
    fun topicErrorsReachOnlyTheInterestedViewsAndRevokedKeysLeaveTheUnion() {
        val h = Harness()
        h.transport.ackMode = AckMode.OFF
        val a = TestView(h.owner, "a")
        val b = TestView(h.owner, "b")
        val c = h.connect()
        a.ready()
        b.ready()
        a.replace(listOf(SKILLS), 7)
        b.replace(listOf(ROOTS), 3)
        val control = h.transport.controls[0]
        c.stream.push(topicError(SKILLS, "invalid_scope", control.requestId))
        val error = a.bus("topic_error").single().getAsJsonObject("payload")
        assertEquals("the physical request id is mapped back to the view's own", 7L, error.get("request_id").asLong)
        assertEquals(0, b.bus("topic_error").size)
        h.transport.ack(control)
        val next = h.transport.controls.last()
        assertFalse("a rejected key is not re-sent", next.replacedTopics.contains("chat.skills"))
        assertTrue(next.replacedTopics.contains("workspace.roots"))
        h.transport.ack(next)
        assertEquals("the view whose keys were accepted is acknowledged", listOf(3L), b.acks().map { it.first }.take(1))
        c.stream.push(topicError(ROOTS, "slow_consumer"))
        assertEquals("a slow consumer is resynced, not dropped", listOf(ROOTS.toJson()), h.transport.controls.last().reset)
    }

    @Test
    fun unavailableStartsAKeysStateLikeASnapshotAndALaterSnapshotContinuesFromIt() {
        val h = Harness()
        val a = TestView(h.owner)
        val c = h.connect()
        a.ready()
        a.replace(listOf(ROOTS), 1)
        c.stream.push(frame(ROOTS, "unavailable", "0", 1, json("""{"code":"unavailable"}""")))
        assertEquals(listOf("unavailable"), a.types("workspace.roots"))
        c.stream.push(frame(ROOTS, "snapshot", "1", 1, ROOTS_VALUE), frame(ROOTS, "delta", "2", 1, ROOTS_VALUE))
        assertEquals(listOf("unavailable", "snapshot", "delta"), a.types("workspace.roots"))
        a.replace(listOf(ROOTS, THREAD), 2)
        assertEquals("2", h.transport.controls.last().cursorOf("workspace.roots")?.get("seq")?.asString)
    }

    @Test
    fun theHelloIsReplayedToEveryReadyViewOnEachNewConnectionButNotToUnreadyOnes() {
        val h = Harness()
        val ready = TestView(h.owner, "ready")
        val cold = TestView(h.owner, "cold")
        val c = h.connect()
        ready.ready()
        assertEquals(1, ready.bus("hello").size)
        assertEquals(0, cold.bus("hello").size)
        c.stream.end()
        h.clock.advance(1_000)
        h.transport.hello(h.transport.streams[1])
        assertEquals(2, ready.bus("hello").size)
        assertEquals(0, cold.bus("hello").size)
        assertNotNull(ready.bus("closing").firstOrNull())
    }
    @Test
    fun documentSessionHandoffRevokesOwnershipAndAdmitsRequestOneOnNextAttachment() {
        val h = Harness()
        val first = h.connect()
        val native = h.owner.openPort("indexer", false) {}
        val nativeTopic = key("workspace.indexing")
        native.control(ControlMessage(1, listOf(Interest(nativeTopic)), null))
        val posted = ArrayList<JsonObject>()
        val relay = ViewRelay(h.owner, { posted.add(json(it)) })
        fun ready(openId: Int) = relay.handleMessage("""{"type":"eventBus/ready","openId":$openId}""")
        fun opened() = posted.last { it.get("type").asString == BUS_OPENED_MESSAGE }
        fun control(session: JsonObject, connectionId: String, key: TopicKey, request: Long) {
            relay.handleMessage(session.deepCopy().also {
                it.addProperty("type", BUS_CONTROL_MESSAGE)
                it.addProperty("connectionId", connectionId)
                it.add("payload", json("""{"request_id":$request,"replace":[${Interest(key).toJson()}]}"""))
            }.toString())
        }
        ready(2)
        val a = opened()
        relay.handleMessage("""{"type":"eventBus/cancelOpen","openId":3}""")
        ready(1); ready(2); ready(3)
        assertTrue(a === opened())
        h.transport.ackMode = AckMode.OFF
        control(a, first.connectionId, ROOTS, 5)
        val old = h.transport.controls.last()
        assertTrue(ROOTS.topic in old.replacedTopics)
        h.owner.detach()
        assertTrue(old.cancelled)
        assertEquals(BUS_ATTACHMENT_MESSAGE, posted.last().get("type").asString)
        h.owner.attach(h.endpoint)
        val second = h.transport.hello(h.transport.streams[1], projectId = "second")
        val nativeRebind = h.transport.controls.last()
        assertEquals(listOf(nativeTopic.topic), nativeRebind.replacedTopics)
        ready(4)
        val b = opened()
        assertTrue(a.get("sessionId") != b.get("sessionId"))
        assertEquals(listOf(BUS_OPENED_MESSAGE, BUS_FRAME_MESSAGE), posted.takeLast(2).map { it.get("type").asString })
        relay.handleMessage(a.deepCopy().also { it.addProperty("type", BUS_DISPOSE_MESSAGE) }.toString())
        control(a, first.connectionId, ROOTS, 6)
        old.respondRaw(503, "late")
        h.transport.ack(nativeRebind)
        control(b, second, key(ROOTS.topic, project = "second"), 1)
        val next = h.transport.controls.last()
        assertEquals(second, next.connectionId)
        assertEquals(listOf(nativeTopic.topic, ROOTS.topic), next.replacedTopics)
        h.transport.ack(next)
        val ack = posted.last().getAsJsonObject("payload").getAsJsonObject("payload")
        assertEquals(1L, ack.get("request_id").asLong)
        assertEquals(b.get("sessionId"), posted.last().get("sessionId"))
        assertEquals(2, h.transport.streams.size)
        relay.dispose()
        h.owner.dispose()
    }

}
