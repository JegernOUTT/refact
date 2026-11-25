package com.smallcloud.refactai.lsp

import com.google.gson.JsonElement
import com.google.gson.JsonObject

data class IndexingClientState(
    val counts: CodeGraphCounts?,
    val queued: Long,
    val crossFileEdges: Long?,
    val crossFileReady: Boolean,
    val throughputFilesPerMin: Double,
    val etaSeconds: Long?,
    val state: String,
    val parseFailures: Long?,
)

private fun JsonElement.number() = asJsonPrimitive.also { require(it.isNumber) }
private fun JsonElement.count() = number().asString.toLong().also { require(it >= 0) }
private fun JsonElement.text() = asJsonPrimitive.also { require(it.isString) }.asString

/** Strict decoding of the engine's indexing projection; any violation throws and the caller resyncs. */
internal fun decodeIndexingClientState(value: JsonElement): IndexingClientState? {
    if (value.isJsonNull) return null
    val json = value as? JsonObject ?: throw IllegalArgumentException("indexing metadata must be an object")
    val counts = json.get("counts").takeUnless { it.isJsonNull }?.asJsonObject
    val state = json.get("state").text()
    require(state in setOf("turned_off", "indexing", "working", "error"))
    return IndexingClientState(
        counts = counts?.let {
            CodeGraphCounts(it.get("nodes").count(), it.get("edges").count(), it.get("files").count(), it.get("fts_docs").count())
        },
        queued = json.get("queued").count(),
        crossFileEdges = json.get("cross_file_edges").takeUnless { it.isJsonNull }?.count(),
        crossFileReady = json.get("cross_file_ready").asJsonPrimitive.also { require(it.isBoolean) }.asBoolean,
        throughputFilesPerMin = json.get("throughput_files_per_min").number().asDouble.also { require(it.isFinite() && it >= 0) },
        etaSeconds = json.get("eta_seconds").takeUnless { it.isJsonNull }?.count(),
        state = state,
        parseFailures = json.get("parse_failures").takeUnless { it.isJsonNull }?.count(),
    )
}
