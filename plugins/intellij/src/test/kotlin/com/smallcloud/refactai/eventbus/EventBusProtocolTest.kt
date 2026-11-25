package com.smallcloud.refactai.eventbus

import com.google.gson.JsonObject
import com.google.gson.JsonParser
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Assert.fail
import org.junit.Test
import java.io.ByteArrayInputStream
import java.io.InputStream
import java.util.Base64

class EventBusProtocolTest {
    private fun rejects(text: String): Boolean = try {
        parseWireRecord(text)
        false
    } catch (_: BusProtocolException) {
        true
    }

    @Test
    fun everyFrozenRecordParsesStrictlyAndRoundTrips() {
        val records = Fixtures.corpus.getAsJsonArray("records")
        assertTrue(records.size() >= 30)
        for (item in records) {
            val original = item.asJsonObject
            val parsed = parseWireRecord(original.toString())
            assertEquals("${original.get("topic")} ${original.get("type")}", original, parsed.toJson())
        }
    }

    @Test
    fun frozenControlRequestsValidateAndRebuildIdenticalBodies() {
        for (item in Fixtures.corpus.getAsJsonArray("controls")) {
            val control = item.asJsonObject
            val connectionId = control.get("connection_id").asString
            val message = parseControlMessage(control.deepCopy().also { it.remove("connection_id") })
            val rebuilt = buildControlBody(connectionId, message.requestId, message.replace, message.reset)
            assertEquals(control, JsonParser.parseString(rebuilt))
        }
    }

    @Test
    fun strictDecodingRejectsWhatAConformingEngineNeverSends() {
        val hello = Fixtures.record("_bus", "hello")
        val snapshot = Fixtures.record("workspace.roots", "snapshot")
        fun with(base: JsonObject, edit: (JsonObject) -> Unit) = base.deepCopy().also(edit).toString()
        assertTrue(rejects("not json"))
        assertTrue(rejects("{\"v\":1,"))
        assertTrue(rejects("[]"))
        assertTrue(rejects(with(snapshot) { it.addProperty("v", 2) }))
        assertTrue(rejects(with(snapshot) { it.addProperty("seq", "01") }))
        assertTrue(rejects(with(snapshot) { it.addProperty("seq", "-1") }))
        assertTrue(rejects(with(snapshot) { it.addProperty("seq", "18446744073709551616") }))
        assertFalse(rejects(with(snapshot) { it.addProperty("seq", "18446744073709551615") }))
        assertTrue(rejects(with(snapshot) { it.addProperty("seq", 3) }))
        assertTrue(rejects(with(snapshot) { it.addProperty("type", "patch") }))
        assertTrue(rejects(with(snapshot) { it.remove("payload") }))
        assertTrue(rejects(with(snapshot) { it.addProperty("subscription_revision", -1) }))
        assertTrue(rejects(with(snapshot) { it.addProperty("subscription_revision", 1.5) }))
        assertTrue(rejects(with(snapshot) { it.addProperty("epoch", "") }))
        assertTrue(rejects(with(snapshot) { it.getAsJsonObject("scope").addProperty("surprise", "x") }))
        assertTrue(rejects(with(snapshot) { it.getAsJsonObject("scope").addProperty("kind", "global") }))
        assertTrue(rejects(with(hello) { it.getAsJsonObject("payload").remove("identity") }))
        assertTrue(rejects(with(hello) { it.getAsJsonObject("payload").getAsJsonObject("identity").addProperty("kind", "daemon-ish") }))
        assertTrue(rejects(with(hello) { it.getAsJsonObject("payload").addProperty("heartbeat_deadline_ms", 10) }))
        assertTrue(rejects(with(hello) { it.addProperty("type", "welcome") }))
        assertTrue(rejects("""{"v":1,"topic":"_bus","type":"heartbeat","payload":[]}"""))
        assertTrue(rejects("""{"v":1,"topic":"_bus","type":"closing","payload":{"code":"melted"}}"""))
        assertTrue(rejects("""{"v":1,"topic":"_bus","type":"subscription_ack","payload":{"request_id":0,"subscription_revision":1}}"""))
        assertTrue(rejects("x".repeat(MAX_RECORD_BYTES + 1)))
    }

    @Test
    fun controlMessagesFromAPageCarryOnlyProtocolFields() {
        fun bad(text: String) = try {
            parseControlMessage(JsonParser.parseString(text))
            false
        } catch (_: BusProtocolException) {
            true
        }
        assertFalse(bad("""{"request_id":1,"replace":[]}"""))
        assertTrue(bad("""{"request_id":1}"""))
        assertTrue(bad("""{"request_id":0,"replace":[]}"""))
        assertTrue(bad("""{"request_id":1.5,"replace":[]}"""))
        assertTrue(bad("""{"request_id":1,"replace":[],"token":"x"}"""))
        assertTrue(bad("""{"request_id":1,"replace":[{"topic":"workspace.roots","scope":{"kind":"project","project_id":"p"},"url":"http://x"}]}"""))
        assertTrue(bad("""{"request_id":1,"replace":[{"topic":"workspace.roots","scope":{"kind":"project","project_id":"p"},"cursor":{"epoch":"a","seq":"007"}}]}"""))
        assertTrue(bad("""{"request_id":1,"replace":"all"}"""))
        val many = (0..MAX_TOPICS).joinToString(",") { """{"topic":"workspace.roots","scope":{"kind":"project","project_id":"p$it"}}""" }
        assertTrue(bad("""{"request_id":1,"replace":[$many]}"""))
    }

    private class Trickle(private val bytes: ByteArray, private val sizes: List<Int>) : InputStream() {
        private var position = 0
        private var next = 0
        override fun read(): Int = if (position < bytes.size) bytes[position++].toInt() and 0xff else -1
        override fun read(buffer: ByteArray, offset: Int, length: Int): Int {
            if (position >= bytes.size) return -1
            val take = minOf(length, sizes[next++ % sizes.size], bytes.size - position)
            System.arraycopy(bytes, position, buffer, offset, take)
            position += take
            return take
        }
    }

    @Test
    fun sseReaderHandlesFragmentedUtf8LineEndingsCommentsAndForeignEvents() {
        val text = ": keepalive\r\n\r\n" +
            "data: {\"a\":\"caf\u00e9 \uD83E\uDD8E\"}\r\n\r\n" +
            "event: change\ndata: ignored\n\n" +
            "event: message\rdata: first\rdata: second\r\r" +
            "data:no-space\n\n" +
            "data: partial without blank line"
        val messages = ArrayList<String>()
        var activity = 0
        readSseMessages(Trickle(text.toByteArray(Charsets.UTF_8), listOf(1, 2, 3, 5, 7)), { messages.add(it) }, { activity++ })
        assertEquals(listOf("{\"a\":\"caf\u00e9 \uD83E\uDD8E\"}", "first\nsecond", "no-space"), messages)
        assertTrue("every byte is liveness", activity > 20)
    }

    @Test
    fun sseReaderRefusesMessagesBeyondItsBound() {
        val huge = "data: " + "x".repeat(MAX_SSE_EVENT_BYTES + 10) + "\n\n"
        try {
            readSseMessages(ByteArrayInputStream(huge.toByteArray()), { fail("no message expected") })
            fail("an oversized line must be refused")
        } catch (_: BusProtocolException) {
        }
        val lines = (1..200).joinToString("") { "data: " + "y".repeat(4096) + "\n" } + "\n"
        try {
            readSseMessages(ByteArrayInputStream(lines.toByteArray()), { fail("no message expected") })
            fail("an oversized message must be refused")
        } catch (_: BusProtocolException) {
        }
    }

    private fun chunked(epoch: String, seq: String, parts: List<String>, byteLength: Int): List<DataEnvelope> {
        fun envelope(type: String, payload: JsonObject) =
            parseWireRecord(frame(ROOTS, type, seq, 1, payload, epoch).toString()) as DataEnvelope
        val begin = envelope("snapshot_begin", json("""{"encoding":"base64-json","byte_length":$byteLength,"chunk_count":${parts.size}}"""))
        val chunks = parts.mapIndexed { index, data -> envelope("snapshot_chunk", json("""{"index":$index,"data":"$data"}""")) }
        val end = envelope("snapshot_end", json("""{"chunk_count":${parts.size}}"""))
        return listOf(begin) + chunks + listOf(end)
    }

    private fun encode(text: String, split: Int): Pair<List<String>, Int> {
        val bytes = text.toByteArray(Charsets.UTF_8)
        val encoder = Base64.getEncoder()
        return listOf(encoder.encodeToString(bytes.copyOfRange(0, split)), encoder.encodeToString(bytes.copyOfRange(split, bytes.size))) to bytes.size
    }

    @Test
    fun chunkedSnapshotsAssembleAtomicallyAndRejectEveryViolation() {
        val (parts, length) = encode("""{"workspace_roots":["/chunked"],"project_root":null}""", 9)
        val frames = chunked("a", "3", parts, length)
        val assembler = SnapshotAssembler()
        assembler.begin(frames[0])
        assertTrue(assembler.active())
        assembler.chunk(frames[1])
        assembler.chunk(frames[2])
        val value = assembler.end(frames[3]) as JsonObject
        assertEquals("/chunked", value.getAsJsonArray("workspace_roots")[0].asString)
        assertFalse(assembler.active())

        fun violation(mutate: (SnapshotAssembler, List<DataEnvelope>) -> Unit): Boolean = try {
            val fresh = SnapshotAssembler()
            fresh.begin(frames[0])
            mutate(fresh, frames)
            false
        } catch (_: BusProtocolException) {
            true
        }
        assertTrue("out of order", violation { a, f -> a.chunk(f[2]) })
        assertTrue("end without all chunks", violation { a, f -> a.chunk(f[1]); a.end(f[3]) })
        assertTrue("foreign cut", violation { a, _ -> a.chunk(chunked("b", "3", parts, length)[1]) })
        val shortDeclared = chunked("a", "3", parts, length - 5)
        val strict = SnapshotAssembler()
        strict.begin(shortDeclared[0])
        strict.chunk(shortDeclared[1])
        try {
            strict.chunk(shortDeclared[2])
            fail("a snapshot longer than its declared length must be refused")
        } catch (_: BusProtocolException) {
        }
        assertTrue("not base64", violation { a, _ -> a.chunk(chunked("a", "3", listOf("***=", parts[1]), length)[1]) })
        val badUtf8 = chunked("a", "3", listOf(Base64.getEncoder().encodeToString(byteArrayOf(0x7b, 0xc3.toByte())), Base64.getEncoder().encodeToString(byteArrayOf(0x7d))), 3)
        val assembler2 = SnapshotAssembler()
        assembler2.begin(badUtf8[0])
        assembler2.chunk(badUtf8[1])
        assembler2.chunk(badUtf8[2])
        try {
            assembler2.end(badUtf8[3])
            fail("invalid UTF-8 JSON must be refused")
        } catch (_: BusProtocolException) {
        }
    }

    @Test
    fun theFrozenChunkedSnapshotAssemblesToTheIndexedValue() {
        val records = Fixtures.corpus.getAsJsonArray("records").map { it.asJsonObject }
            .filter { it.get("topic").asString == "workspace.roots" && it.get("type").asString.startsWith("snapshot_") }
            .map { parseWireRecord(it.toString()) as DataEnvelope }
        val assembler = SnapshotAssembler()
        assembler.begin(records.first { it.type == DataType.SNAPSHOT_BEGIN })
        records.filter { it.type == DataType.SNAPSHOT_CHUNK }.forEach { assembler.chunk(it) }
        val value = assembler.end(records.first { it.type == DataType.SNAPSHOT_END }) as JsonObject
        assertEquals(0, value.getAsJsonArray("workspace_roots").size())
        assertTrue(value.get("project_root").isJsonNull)
    }

    @Test
    fun clientStateProjectionsDecodeStrictlyAndKeepOnlyWhatTheIdeNeeds() {
        val indexing = Fixtures.record("workspace.indexing", "snapshot").get("payload")
        val state = decodeIndexingClientStateFrom(indexing)
        assertEquals(4L, state?.queued)
        assertNull(state?.counts)
        val caps = decodeCaps(decodeClientStateSection(Fixtures.record("catalog.caps", "snapshot").get("payload"), "caps"))
        assertEquals("", caps?.codeChatDefaultModel)
        assertTrue(caps?.codeChatModels.orEmpty().isEmpty())
        val customization = decodeCustomization(Fixtures.record("catalog.customization", "snapshot").get("payload"))
        assertTrue(customization.has("code_lens"))
        val identity = decodeEngineIdentity(Fixtures.record("engine.identity", "snapshot").get("payload"))
        assertEquals("project-fixture", identity.projectId)
        val health = decodeWorkerHealth(Fixtures.record("worker.health", "snapshot").get("payload"))
        assertEquals(WorkerState.READY, health.state)
        val daemon = decodeDaemonIdentity(Fixtures.record("daemon.identity", "snapshot").get("payload"))
        assertEquals("0.1.0", daemon?.version)
        for (bad in listOf("""{"schema_version":2,"sections":{}}""", """{"schema_version":1,"sections":{"caps":null}}""", """{"schema_version":1,"section":"caps","value":null}""")) {
            try {
                decodeClientStateSection(JsonParser.parseString(bad), "indexing")
                fail("must not decode: $bad")
            } catch (_: BusProtocolException) {
            }
        }
    }

    private fun decodeIndexingClientStateFrom(payload: com.google.gson.JsonElement) =
        com.smallcloud.refactai.lsp.decodeIndexingClientState(decodeClientStateSection(payload, "indexing"))

    @Test
    fun theFrozenNotificationsDecode() {
        val snapshot = Fixtures.record("notifications", "snapshot").get("payload").asJsonObject
        val events = snapshot.getAsJsonArray("notifications").mapNotNull { decodeNotification(it) }
        assertTrue(events.any { it is BusNotification.TaskDone })
        val delta = decodeNotification(Fixtures.record("notifications", "delta").get("payload"))
        assertTrue(delta is BusNotification.AskQuestions)
        assertEquals("call-question", delta?.toolCallId)
    }
}
