package com.smallcloud.refactai.acp

import com.intellij.ide.util.PropertiesComponent
import com.intellij.notification.Notification
import com.intellij.notification.Notifications
import com.intellij.openapi.actionSystem.ActionManager
import com.intellij.testFramework.PlatformTestUtil
import com.intellij.testFramework.fixtures.BasePlatformTestCase
import com.smallcloud.refactai.panes.sharedchat.OpenChatByLinkAction
import org.junit.Test
import java.nio.file.Files
import java.nio.file.Path

class AirSetupTest : BasePlatformTestCase() {
    private val file = "/home/me/.jetbrains/acp.json"

    override fun tearDown() {
        try {
            PropertiesComponent.getInstance().unsetValue(REPAIR_OFFERED_KEY)
        } finally {
            super.tearDown()
        }
    }

    private fun done(status: AcpSetupStatus, command: String? = "/opt/refact") = AcpSetupResult.Done(status, file, command)

    @Test
    fun testActionsAreRegisteredAndVisibleWithoutAir() {
        val actions = ActionManager.getInstance()
        assertInstanceOf(actions.getAction("RefactAI.AddToAir"), AddToAirAction::class.java)
        assertInstanceOf(actions.getAction("RefactAI.RemoveFromAir"), RemoveFromAirAction::class.java)
        assertInstanceOf(actions.getAction("RefactAI.OpenChatByLink"), OpenChatByLinkAction::class.java)
        assertFalse(isAirPresent())
    }

    @Test
    fun testOnlyAnAddMayDownloadRefact() {
        val downloads = mutableMapOf<AirOperation, Boolean>()
        for (operation in AirOperation.entries) {
            val setup = AirSetup(AcpSetup { error("no binary, so nothing may run") }) { download ->
                downloads[operation] = download
                null
            }
            assertEquals(AcpSetupResult.NoBinary, setup.perform(operation))
        }
        assertEquals(
            mapOf(
                AirOperation.CHECK to false,
                AirOperation.ADD to true,
                AirOperation.REPLACE to true,
                AirOperation.REMOVE to false,
            ),
            downloads,
        )
    }

    @Test
    fun testRowOffersWhatFitsTheState() {
        val existing = Files.createTempFile("refact", "").toString()
        try {
            fun offered(result: AcpSetupResult) = airRowState(AirOperation.CHECK, result).let { it.actionText to it.removable }
            assertEquals("Add" to false, offered(done(AcpSetupStatus.ABSENT)))
            assertEquals("" to true, offered(done(AcpSetupStatus.UNCHANGED)))
            assertEquals("Repair" to true, offered(done(AcpSetupStatus.UPDATED, "$existing.gone")))
            assertEquals("Use This Refact" to true, offered(done(AcpSetupStatus.UPDATED, existing)))
            assertEquals("Replace\u2026" to false, offered(done(AcpSetupStatus.CONFLICT)))
            assertEquals("Check Again" to false, offered(AcpSetupResult.Unknown))
            assertEquals("Check Again" to false, offered(AcpSetupResult.TooOld))
        } finally {
            Files.delete(Path.of(existing))
        }
    }

    @Test
    fun testWithoutAUsableRefactTheUserLearnsHowToRemoveTheEntryByHand() {
        fun explains(operation: AirOperation, result: AcpSetupResult) = "\"agent_servers\"" in airMessage(operation, result)
        for (result in listOf(AcpSetupResult.NoBinary, AcpSetupResult.TooOld)) {
            assertTrue(explains(AirOperation.REMOVE, result))
            assertTrue(explains(AirOperation.CHECK, result))
            assertFalse(explains(AirOperation.ADD, result))
        }
        assertTrue(explains(AirOperation.REMOVE, AcpSetupResult.Failed("cannot run")))
        assertFalse(explains(AirOperation.REMOVE, done(AcpSetupStatus.REMOVED)))
    }

    @Test
    fun testRowRunsTheOfferedOperationAndShowsItsResult() {
        val asked = mutableListOf<AirOperation>()
        val row = AirSettingsRow(
            perform = { operation ->
                asked += operation
                when (operation) {
                    AirOperation.CHECK -> done(AcpSetupStatus.ABSENT)
                    AirOperation.ADD -> AcpSetupResult.Unknown
                    else -> error("unexpected $operation")
                }
            },
            inBackground = { it() },
            onEdt = { it() },
            airPresent = true,
        )
        assertEquals(listOf(AirOperation.CHECK), asked)
        assertEquals("Add", row.actionButton.text)
        assertFalse(row.removeButton.isVisible)

        row.actionButton.doClick()
        assertEquals(listOf(AirOperation.CHECK, AirOperation.ADD), asked)
        val shown = row.status.document.run { getText(0, length) }
        assertTrue(shown, shown.contains("did not report a result"))
        assertEquals("Check Again", row.actionButton.text)
    }

    @Test
    fun testALongPathWithoutSpacesDoesNotWidenThePage() {
        fun sizeWith(command: String) = AirSettingsRow(
            perform = { done(AcpSetupStatus.UPDATED, command) },
            inBackground = { it() },
            onEdt = { it() },
            airPresent = true,
        ).component.preferredSize
        val path = "/home/ada/" + "folder_with_a_long_name/".repeat(5) + "refact"
        val (long, usual) = sizeWith(path) to sizeWith(path.replace('_', ' '))
        assertEquals(usual.width, long.width)
        assertTrue("$long", long.height >= usual.height)
    }

    @Test
    fun testRepairIsOfferedOncePerMissingProgramAndWritesNothing() {
        val shown = mutableListOf<Notification>()
        project.messageBus.connect(testRootDisposable).subscribe(Notifications.TOPIC, object : Notifications {
            override fun notify(notification: Notification) {
                shown += notification
            }
        })
        var entryCommand = "/gone/refact"
        val commands = mutableListOf<List<String>>()
        val setup = AirSetup(AcpSetup {
            commands += it
            AcpCommandOutput(0, """{"ok":true,"status":"updated","file":"$file","command":"$entryCommand"}""")
        }) { Path.of("/opt/refact") }
        var repairs = 0
        fun startIde() {
            offerAirRepair(project, setup) { repairs++ }
            PlatformTestUtil.dispatchAllInvocationEventsInIdeEventQueue()
        }

        startIde()
        startIde()
        assertEquals(1, shown.size)
        assertTrue(shown.single().content, shown.single().content.contains("/gone/refact"))
        assertTrue(commands.all { "--check" in it })
        assertEquals(0, repairs)

        entryCommand = "/also-gone/refact"
        startIde()
        assertEquals(2, shown.size)
    }
}
