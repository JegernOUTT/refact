package com.smallcloud.refactai.acp

import com.intellij.execution.ExecutionException
import com.intellij.openapi.util.SystemInfo
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import java.nio.file.Path

class AcpSetupTest {
    @get:Rule
    val temp = TemporaryFolder()

    private val binary = Path.of("/opt/refact")
    private val commands = mutableListOf<List<String>>()

    private fun answering(exitCode: Int?, stdout: String) = AcpSetup {
        commands += it
        AcpCommandOutput(exitCode, stdout)
    }

    private fun done(status: String, command: String = "/opt/refact") =
        """{"ok":true,"status":"$status","file":"/home/me/.jetbrains/acp.json","command":"$command"}"""

    @Test
    fun eachOperationRunsTheMatchingCommand() {
        val setup = answering(0, done("unchanged"))
        setup.check(binary)
        setup.add(binary)
        setup.add(binary, replace = true)
        setup.remove(binary)

        val run = binary.toString()
        val prefix = listOf(run, "acp", "setup", "--client", "jetbrains")
        assertEquals(
            listOf(
                prefix + listOf("--command", run, "--check", "--json"),
                prefix + listOf("--command", run, "--json"),
                prefix + listOf("--command", run, "--replace", "--json"),
                prefix + listOf("--remove", "--json"),
            ),
            commands,
        )
    }

    @Test
    fun readsTheStatusOfASuccessfulCommand() {
        val file = "/home/me/.jetbrains/acp.json"
        assertEquals(
            AcpSetupResult.Done(AcpSetupStatus.ADDED, file, "/opt/refact"),
            answering(0, done("added") + "\n").add(binary),
        )
        assertEquals(
            AcpSetupResult.Done(AcpSetupStatus.REMOVED, file, null),
            answering(0, """{"ok":true,"status":"removed","file":"$file","later":1}""").remove(binary),
        )
        assertEquals(
            AcpSetupResult.Done(AcpSetupStatus.ABSENT, file, "/opt/refact"),
            answering(0, done("absent")).check(binary),
        )
    }

    @Test
    fun conflictIsReportedWithEitherExitCode() {
        val conflict = AcpSetupResult.Done(AcpSetupStatus.CONFLICT, "/home/me/.jetbrains/acp.json", "/usr/bin/other")
        assertEquals(conflict, answering(0, done("conflict", "/usr/bin/other")).check(binary))
        assertEquals(conflict, answering(1, done("conflict", "/usr/bin/other")).add(binary))
    }

    @Test
    fun unreadableAnswersAreNeverASuccess() {
        val answers = listOf(
            0 to "",
            0 to "Refact was added",
            0 to "null",
            0 to "[]",
            0 to done("added") + done("added"),
            0 to """{"ok":"true","status":"added","file":"/f"}""",
            0 to """{"ok":true,"status":"done","file":"/f"}""",
            0 to """{"ok":true,"status":"added"}""",
            0 to """{"status":"added","file":"/f"}""",
            0 to """{"ok":false}""",
            1 to done("added"),
            0 to done("removed"),
            0 to done("absent"),
            null to done("added"),
        )
        for ((exitCode, stdout) in answers) {
            assertEquals("$exitCode $stdout", AcpSetupResult.Unknown, answering(exitCode, stdout).add(binary))
        }
    }

    @Test
    fun refusalsKeepTheReason() {
        val refused = """{"ok":false,"error":"acp.json is read-only","kind":"not_writable","exit_code":1}"""
        assertEquals(AcpSetupResult.Failed("acp.json is read-only"), answering(1, refused).add(binary))

        val gone = AcpSetup { throw ExecutionException("No such file") }
        assertEquals(AcpSetupResult.Failed("No such file"), gone.check(binary))
    }

    @Test
    fun olderBinaryIsRecognised() {
        assertEquals(AcpSetupResult.TooOld, answering(2, "").check(binary))
        val usage = """{"ok":false,"error":"unknown subcommand `acp`","kind":"usage","exit_code":2}"""
        assertEquals(AcpSetupResult.TooOld, answering(2, usage).add(binary))
    }

    @Test
    fun onlyOurEntryWithAMissingProgramNeedsRepair() {
        val present = temp.newFile("refact").path
        val missing = temp.root.resolve("old/refact").path
        fun result(status: AcpSetupStatus, command: String?) = AcpSetupResult.Done(status, "/f", command)

        assertEquals(missing, result(AcpSetupStatus.UPDATED, missing).missingCommand())
        assertNull(result(AcpSetupStatus.UPDATED, present).missingCommand())
        assertNull(result(AcpSetupStatus.UPDATED, null).missingCommand())
        assertNull(result(AcpSetupStatus.CONFLICT, missing).missingCommand())
        assertNull(result(AcpSetupStatus.ABSENT, missing).missingCommand())
        assertNull(AcpSetupResult.Unknown.missingCommand())
    }

    /**
     * An editor finds a bare name through PATH. On Windows, an agent inside WSL is written with its Linux path and
     * `"execution_environment": {"type": "wsl"}`. This system cannot tell whether either of them exists.
     */
    @Test
    fun aCommandThatIsNoPathOfThisSystemIsNotCalledMissing() {
        val command = if (SystemInfo.isWindows) "/home/me/.refact/bin/refact" else "refact"
        val entry = answering(0, done("updated", command)).check(binary)

        assertNull(entry.missingCommand())
    }
}
