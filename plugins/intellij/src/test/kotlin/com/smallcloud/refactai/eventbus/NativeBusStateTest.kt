package com.smallcloud.refactai.eventbus

import com.google.gson.JsonObject
import com.smallcloud.refactai.lsp.IndexingClientState
import com.smallcloud.refactai.lsp.IndexingRefreshResult
import com.smallcloud.refactai.lsp.LSPCapabilities
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class RecordingSink : NativeBusState.Sink {
    val indexing = ArrayList<IndexingClientState?>()
    val caps = ArrayList<LSPCapabilities?>()
    val customization = ArrayList<JsonObject?>()
    val identity = ArrayList<EngineIdentity?>()
    val health = ArrayList<WorkerHealth?>()
    val notifications = ArrayList<BusNotification>()

    override fun indexing(value: IndexingClientState?) {
        indexing.add(value)
    }

    override fun caps(value: LSPCapabilities?) {
        caps.add(value)
    }

    override fun customization(value: JsonObject?) {
        customization.add(value)
    }

    override fun identity(value: EngineIdentity?) {
        identity.add(value)
    }

    override fun health(value: WorkerHealth?) {
        health.add(value)
    }

    override fun notification(event: BusNotification) {
        notifications.add(event)
    }
}

class NativeBusStateTest {
    private fun indexingKey() = key("workspace.indexing")

    private fun corpus(topic: String, type: String, revision: Long, edit: (JsonObject) -> Unit = {}): JsonObject =
        Fixtures.record(topic, type).also {
            it.addProperty("subscription_revision", revision)
            edit(it)
        }

    @Test
    fun everyNativeTopicDecodesFromTheFrozenSnapshots() {
        val h = Harness()
        val seen = RecordingSink()
        NativeBusState(h.owner, seen)
        val c = h.connect()
        for (topic in listOf("engine.identity", "worker.health", "workspace.indexing", "catalog.caps", "catalog.customization")) {
            c.stream.push(corpus(topic, "snapshot", 1))
        }
        assertEquals("project-fixture", seen.identity.single()?.projectId)
        assertEquals(WorkerState.READY, seen.health.single()?.state)
        assertEquals(4L, seen.indexing.single()?.queued)
        assertEquals("", seen.caps.single()?.codeChatDefaultModel)
        assertTrue(seen.customization.single()!!.has("code_lens"))
    }

    @Test
    fun decodeFailuresResetOncePerKeyUnavailableClearsAndRefreshIsACoalescedTargetedReset() {
        val h = Harness()
        val seen = RecordingSink()
        val state = NativeBusState(h.owner, seen) { h.logs.add(it) }
        val early = ArrayList<IndexingRefreshResult>()
        state.refreshIndexing { early.add(it) }
        assertEquals("nothing to refresh before the feed has told us its project", listOf(IndexingRefreshResult.UNAVAILABLE), early)
        val c = h.connect()
        c.stream.push(corpus("workspace.indexing", "snapshot", 1) {
            it.add("payload", json("""{"schema_version":1,"sections":{"indexing":{"queued":-1}}}"""))
        })
        assertEquals(0, seen.indexing.size)
        assertEquals(1, h.logs.size)
        assertEquals(listOf(indexingKey().toJson()), h.transport.controls[1].reset)
        c.stream.push(corpus("workspace.indexing", "snapshot", 1) {
            it.addProperty("seq", "1")
            it.addProperty("type", "delta")
            it.add("payload", json("""{"schema_version":1,"section":"indexing","value":{"queued":-2}}"""))
        })
        assertEquals("no second reset while one is outstanding", 2, h.transport.controls.size)
        val revision = h.transport.revisionOf(c.connectionId)
        c.stream.push(corpus("workspace.indexing", "snapshot", revision) { it.addProperty("seq", "2") })
        assertEquals(4L, seen.indexing.first()?.queued)
        c.stream.push(corpus("workspace.indexing", "snapshot", revision) {
            it.addProperty("seq", "3")
            it.addProperty("type", "unavailable")
            it.add("payload", json("""{"code":"unavailable"}"""))
        })
        assertNull("an unavailable projection clears the status", seen.indexing.last())

        val results = ArrayList<IndexingRefreshResult>()
        h.transport.ackMode = AckMode.OFF
        state.refreshIndexing { results.add(it) }
        state.refreshIndexing { results.add(it) }
        assertTrue(results.isEmpty())
        val refresh = h.transport.controls.last()
        assertEquals(3, h.transport.controls.size)
        assertEquals(listOf(indexingKey().toJson()), refresh.reset)
        assertNull("no dedicated route and no status read", refresh.request.get("replace"))

        h.transport.ack(refresh)
        assertEquals("a refresh while one is pending is coalesced", listOf(IndexingRefreshResult.CHECKED), results)
        state.refreshIndexing { results.add(it) }
        val pending = h.transport.controls.last()
        c.stream.push(topicError(indexingKey(), "unavailable", pending.requestId))
        assertEquals(listOf(IndexingRefreshResult.CHECKED, IndexingRefreshResult.FAILED), results)
        c.stream.push(corpus("catalog.caps", "snapshot", h.transport.revisionOf(c.connectionId)))
        assertNotNull(seen.caps.last())
        state.detached()
        assertNull("detaching clears what had been published", seen.caps.last())
        assertNull(seen.identity.lastOrNull())
        val before = seen.indexing.size
        state.detached()
        assertEquals("a second detach publishes nothing new", before, seen.indexing.size)
        val after = ArrayList<IndexingRefreshResult>()
        state.refreshIndexing { after.add(it) }
        assertEquals(listOf(IndexingRefreshResult.UNAVAILABLE), after)
    }

    @Test
    fun theFirstNotificationsSnapshotIsTheBaselineAndOnlyUnseenEventsAreAnnouncedAfterwards() {
        val h = Harness()
        val seen = RecordingSink()
        NativeBusState(h.owner, seen)
        val c = h.connect()
        c.stream.push(corpus("notifications", "snapshot", 1))
        assertEquals("what the engine already retained is not announced again", 0, seen.notifications.size)
        c.stream.push(corpus("notifications", "delta", 1))
        assertEquals(1, seen.notifications.size)
        val ask = seen.notifications.single() as BusNotification.AskQuestions
        assertEquals("call-question", ask.toolCallId)
        assertEquals("the engine's own record reaches the decision registry untouched", "ask_questions", ask.wire.get("type").asString)
        c.stream.push(corpus("notifications", "delta", 1) { it.addProperty("seq", "2") })
        assertEquals("the same notification is announced once", 1, seen.notifications.size)

        val retained = Fixtures.record("notifications", "snapshot").getAsJsonObject("payload").getAsJsonArray("notifications")
        val grown = retained.deepCopy().also {
            it.add(Fixtures.record("notifications", "delta").get("payload"))
            it.add(json("""{"type":"task_done","chat_id":"chat-2","tool_call_id":"call-new","summary":"all done"}"""))
        }
        c.stream.push(corpus("notifications", "snapshot", 1) {
            it.addProperty("type", "gap")
            it.addProperty("seq", "3")
            it.add("payload", json("""{"reason":"replay_expired"}"""))
        })
        c.stream.push(corpus("notifications", "snapshot", 1) {
            it.addProperty("seq", "4")
            it.add("payload", JsonObject().also { payload -> payload.add("notifications", grown) })
        })
        val done = seen.notifications.filterIsInstance<BusNotification.TaskDone>()
        assertEquals("a snapshot after a gap announces what was missed", listOf("call-new"), done.map { it.toolCallId }.filter { it == "call-new" })
        assertEquals("all done", done.last().summary)
        assertEquals(done.size + 1, seen.notifications.size)
    }

    @Test
    fun aNewAttachmentStartsAnotherBaselineAndDropsWhatWasPublished() {
        val h = Harness()
        val seen = RecordingSink()
        val state = NativeBusState(h.owner, seen)
        val c = h.connect()
        c.stream.push(corpus("notifications", "snapshot", 1), corpus("worker.health", "snapshot", 1))
        state.detached()
        assertNull(seen.health.last())
        val again = h.connect()
        again.stream.push(corpus("notifications", "snapshot", h.transport.revisionOf(again.connectionId)))
        assertEquals("the new attachment's first snapshot is a baseline again", 0, seen.notifications.size)
    }
}
