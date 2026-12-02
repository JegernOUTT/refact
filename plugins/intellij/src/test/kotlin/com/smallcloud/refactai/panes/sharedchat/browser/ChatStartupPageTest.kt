package com.smallcloud.refactai.panes.sharedchat.browser

import com.smallcloud.refactai.lsp.LSPBackendConnectionStatus
import com.smallcloud.refactai.lsp.LSPConnectionIssue
import com.smallcloud.refactai.lsp.LSPConnectionIssueCode
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class ChatStartupPageTest {
    private val daemonGui = "http://127.0.0.1:8488/p/project-123/?daemon_token=t"

    @Test
    fun attachedEngineOpensDaemonGuiFirst() {
        assertEquals(StartupPage.DAEMON_GUI, startupPageFor(daemonGui, LSPBackendConnectionStatus.READY, null))
    }

    @Test
    fun onlyACleanAttachInFlightHoldsTheBundledPage() {
        val held = LSPBackendConnectionStatus.entries.filter { startupPageFor(null, it, null) == StartupPage.HOLD }

        assertEquals(listOf(LSPBackendConnectionStatus.CONNECTING, LSPBackendConnectionStatus.STARTING), held)
    }

    @Test
    fun installingFailedOrGuiLessEngineShowsBundledPageNow() {
        for (status in listOf(LSPBackendConnectionStatus.INSTALLING, LSPBackendConnectionStatus.FAILED, LSPBackendConnectionStatus.READY, null)) {
            assertEquals("status=$status", StartupPage.BOOTSTRAP, startupPageFor(null, status, null))
        }
    }

    @Test
    fun workspaceAndStartupIssuesShowBundledPageNow() {
        for (code in LSPConnectionIssueCode.entries) {
            val issue = LSPConnectionIssue(code)
            assertEquals("$code while starting", StartupPage.BOOTSTRAP, startupPageFor(null, LSPBackendConnectionStatus.STARTING, issue))
            assertEquals("$code while connecting", StartupPage.BOOTSTRAP, startupPageFor(null, LSPBackendConnectionStatus.CONNECTING, issue))
        }
    }

    @Test
    fun nonDaemonUrlsDoNotCountAsAProjectGui() {
        for (url in listOf(REFACT_BOOTSTRAP_URL, "http://example.com/p/x/", "http://127.0.0.1:8488/", "")) {
            assertEquals(url, StartupPage.HOLD, startupPageFor(url, LSPBackendConnectionStatus.CONNECTING, null))
        }
    }

    @Test
    fun rejectedDaemonGuiDocumentsFallBackWhileServerErrorsKeepRetrying() {
        for (status in listOf(400, 401, 404)) assertTrue("status=$status", isRejectedDaemonGuiDocument(daemonGui, status))
        for (status in listOf(200, 304, 503)) assertFalse("status=$status", isRejectedDaemonGuiDocument(daemonGui, status))
        assertFalse(isRejectedDaemonGuiDocument(REFACT_BOOTSTRAP_URL, 404))
        assertFalse(isRejectedDaemonGuiDocument(null, 404))
    }

    @Test
    fun holdIsBoundedToAFastAttach() {
        assertTrue(BOOTSTRAP_DEFERRAL_MS in 1L..5_000L)
    }
}
