package com.smallcloud.refactai.acp

import com.google.gson.JsonObject
import com.google.gson.JsonParseException
import com.google.gson.JsonParser
import com.intellij.execution.ExecutionException
import com.intellij.execution.configurations.GeneralCommandLine
import com.intellij.execution.process.CapturingProcessHandler
import java.nio.file.Files
import java.nio.file.InvalidPathException
import java.nio.file.Path

private const val SETUP_TIMEOUT_MS = 20_000
private const val USAGE_ERROR_EXIT_CODE = 2

internal enum class AcpSetupStatus { ADDED, UPDATED, UNCHANGED, REMOVED, ABSENT, CONFLICT }

internal sealed interface AcpSetupResult {
    /** [command] is what the entry runs now, or what an add would write when there is no entry. */
    data class Done(val status: AcpSetupStatus, val file: String, val command: String?) : AcpSetupResult

    data class Failed(val message: String) : AcpSetupResult

    /** The binary does not know `refact acp`. */
    data object TooOld : AcpSetupResult

    /** The command timed out or its answer is unreadable, so the file may or may not have changed. */
    data object Unknown : AcpSetupResult

    data object NoBinary : AcpSetupResult
}

/** [exitCode] is null when the command was stopped by the timeout. */
internal data class AcpCommandOutput(val exitCode: Int?, val stdout: String)

/** Adds Refact to `acp.json` through `refact acp setup`, which owns all rules about editing that file. */
internal class AcpSetup(private val run: (List<String>) -> AcpCommandOutput = ::runSetupCommand) {

    fun check(binary: Path): AcpSetupResult = setup(
        binary,
        listOf("--command", binary.toString(), "--check"),
        setOf(AcpSetupStatus.UNCHANGED, AcpSetupStatus.UPDATED, AcpSetupStatus.ABSENT),
    )

    fun add(binary: Path, replace: Boolean = false): AcpSetupResult = setup(
        binary,
        listOf("--command", binary.toString()) + if (replace) listOf("--replace") else emptyList(),
        setOf(AcpSetupStatus.ADDED, AcpSetupStatus.UPDATED, AcpSetupStatus.UNCHANGED),
    )

    fun remove(binary: Path): AcpSetupResult =
        setup(binary, listOf("--remove"), setOf(AcpSetupStatus.REMOVED, AcpSetupStatus.ABSENT))

    private fun setup(binary: Path, options: List<String>, successes: Set<AcpSetupStatus>): AcpSetupResult {
        val command = listOf(binary.toString(), "acp", "setup", "--client", "jetbrains") + options + "--json"
        val output = try {
            run(command)
        } catch (e: ExecutionException) {
            return AcpSetupResult.Failed(e.message ?: "Cannot run $binary")
        }
        return readSetupResult(output, successes)
    }
}

internal fun readSetupResult(output: AcpCommandOutput, successes: Set<AcpSetupStatus>): AcpSetupResult {
    if (output.exitCode == null) return AcpSetupResult.Unknown
    if (output.exitCode == USAGE_ERROR_EXIT_CODE) return AcpSetupResult.TooOld
    val answer = try {
        JsonParser.parseString(output.stdout) as? JsonObject
    } catch (_: JsonParseException) {
        null
    } ?: return AcpSetupResult.Unknown

    return when (answer.boolean("ok")) {
        false -> answer.text("error")?.let { AcpSetupResult.Failed(it) }
        true -> {
            val status = AcpSetupStatus.entries.find { it.name.lowercase() == answer.text("status") }
            val file = answer.text("file")
            val believable = status == AcpSetupStatus.CONFLICT || (status in successes && output.exitCode == 0)
            if (status != null && file != null && believable) {
                AcpSetupResult.Done(status, file, answer.text("command"))
            } else {
                null
            }
        }
        null -> null
    } ?: AcpSetupResult.Unknown
}

/**
 * Our entry exists, but the program it starts is gone. Only an absolute path of this system can tell: an editor finds a
 * bare name through PATH, and a Linux path on Windows belongs to WSL.
 */
internal fun AcpSetupResult.missingCommand(): String? {
    if (this !is AcpSetupResult.Done || status != AcpSetupStatus.UPDATED || command == null) return null
    return try {
        command.takeIf { Path.of(it).isAbsolute && Files.notExists(Path.of(it)) }
    } catch (_: InvalidPathException) {
        null
    }
}

private fun JsonObject.boolean(name: String): Boolean? =
    get(name)?.takeIf { it.isJsonPrimitive && it.asJsonPrimitive.isBoolean }?.asBoolean

private fun JsonObject.text(name: String): String? =
    get(name)?.takeIf { it.isJsonPrimitive && it.asJsonPrimitive.isString }?.asString?.takeIf { it.isNotBlank() }

private fun runSetupCommand(command: List<String>): AcpCommandOutput {
    val output = CapturingProcessHandler(GeneralCommandLine(command).withCharset(Charsets.UTF_8)).runProcess(SETUP_TIMEOUT_MS)
    return AcpCommandOutput(output.exitCode.takeUnless { output.isTimeout || output.isCancelled }, output.stdout)
}
