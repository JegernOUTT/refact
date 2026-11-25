package com.smallcloud.refactai.lsp

import com.google.gson.JsonNull
import com.google.gson.JsonParser
import com.smallcloud.refactai.eventbus.Fixtures
import com.smallcloud.refactai.eventbus.Harness
import com.smallcloud.refactai.eventbus.NativeBusState
import com.smallcloud.refactai.eventbus.RecordingSink
import com.smallcloud.refactai.eventbus.frame
import com.smallcloud.refactai.eventbus.json
import com.smallcloud.refactai.eventbus.key
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Test

class IndexingClientStateTest {
    private fun golden() = Fixtures.record("workspace.indexing", "snapshot")
        .getAsJsonObject("payload").getAsJsonObject("sections").getAsJsonObject("indexing")

    @Test
    fun decodesTheGoldenProjectionIncludingUnknownMeasurements() {
        assertEquals(
            IndexingClientState(null, 4, null, false, 0.0, null, "indexing", null),
            decodeIndexingClientState(golden()),
        )
        assertNull(decodeIndexingClientState(JsonNull.INSTANCE))
    }

    @Test
    fun measuredZeroIsNotUnknownAndEveryFieldIsDecoded() {
        val zero = golden().apply {
            add("counts", json("""{"nodes":0,"edges":0,"files":0,"fts_docs":0}"""))
            addProperty("cross_file_edges", 0)
            addProperty("eta_seconds", 0)
            addProperty("parse_failures", 0)
        }
        assertEquals(IndexingClientState(CodeGraphCounts(0, 0, 0, 0), 4, 0, false, 0.0, 0, "indexing", 0),
            decodeIndexingClientState(zero))
        val measured = zero.deepCopy().apply {
            add("counts", json("""{"nodes":3000000001,"edges":17,"files":3,"fts_docs":5}"""))
            addProperty("queued", 8)
            addProperty("cross_file_edges", 14)
            addProperty("cross_file_ready", true)
            addProperty("throughput_files_per_min", 12.75)
            addProperty("eta_seconds", 42)
            addProperty("state", "working")
            addProperty("parse_failures", 2)
        }
        assertEquals(IndexingClientState(CodeGraphCounts(3000000001, 17, 3, 5), 8, 14, true, 12.75, 42, "working", 2),
            decodeIndexingClientState(measured))
    }

    @Test
    fun rejectsMissingFieldsAndMalformedValuesRatherThanCoercingThem() {
        for (field in golden().keySet()) {
            assertThrows("missing $field", RuntimeException::class.java) {
                decodeIndexingClientState(golden().apply { remove(field) })
            }
        }
        for ((field, values) in mapOf(
            "counts" to listOf("[]", "{}", """{"nodes":1,"edges":2,"files":-1,"fts_docs":4}"""),
            "queued" to listOf("-1", "1.5", "9223372036854775808", "null", "\"4\""),
            "cross_file_edges" to listOf("false", "-1"),
            "cross_file_ready" to listOf("1", "\"true\""),
            "throughput_files_per_min" to listOf("1e400", "-0.1", "\"12.75\""),
            "eta_seconds" to listOf("0.5", "-1"),
            "state" to listOf("0", "\"ready\""),
            "parse_failures" to listOf("\"0\"", "-1"),
        )) {
            for (value in values) {
                assertThrows("$field=$value", RuntimeException::class.java) {
                    decodeIndexingClientState(golden().apply { add(field, JsonParser.parseString(value)) })
                }
            }
        }
        assertThrows(IllegalArgumentException::class.java) {
            decodeIndexingClientState(JsonParser.parseString("[]"))
        }
    }

    @Test
    fun unrelatedRecordsDoNotChangeIndexingAndANullDeltaClearsIt() {
        val h = Harness()
        val seen = RecordingSink()
        NativeBusState(h.owner, seen)
        val c = h.connect()
        val topic = key("workspace.indexing")
        c.stream.push(Fixtures.record("workspace.indexing", "snapshot"))
        c.stream.push(Fixtures.record("catalog.caps", "snapshot"))
        assertEquals(listOf(4L), seen.indexing.map { it?.queued })
        c.stream.push(frame(topic, "delta", "1", 1, json("""{"schema_version":1,"section":"indexing","value":null}""")))
        assertEquals(listOf(4L, null), seen.indexing.map { it?.queued })
        assertEquals("a valid but irrelevant delta must not trigger resync", 1, h.transport.controls.size)
    }
}
