package com.smallcloud.refactai.panes.sharedchat

import com.intellij.notification.Notification
import com.intellij.notification.Notifications
import com.intellij.openapi.actionSystem.CommonDataKeys
import com.intellij.openapi.ui.Messages
import com.intellij.openapi.ui.TestDialog
import com.intellij.openapi.ui.TestDialogManager
import com.intellij.openapi.ui.TestInputDialog
import com.intellij.openapi.util.Disposer
import com.intellij.openapi.wm.ToolWindow
import com.intellij.openapi.wm.ToolWindowManager
import com.intellij.testFramework.PlatformTestUtil
import com.intellij.testFramework.TestActionEvent
import com.intellij.testFramework.fixtures.BasePlatformTestCase
import com.intellij.testFramework.replaceService
import com.intellij.ui.content.Content
import com.intellij.ui.content.ContentManager
import com.intellij.ui.jcef.JBCefBrowser
import com.smallcloud.refactai.RefactAIBundle
import com.smallcloud.refactai.lsp.LSPProcessHolder
import com.smallcloud.refactai.notifications.emitChat
import com.smallcloud.refactai.panes.RefactAIToolboxPaneFactory
import com.smallcloud.refactai.panes.sharedchat.browser.ChatWebView
import org.junit.Test
import org.mockito.kotlin.any
import org.mockito.kotlin.argumentCaptor
import org.mockito.kotlin.doReturn
import org.mockito.kotlin.inOrder
import org.mockito.kotlin.mock
import org.mockito.kotlin.never
import org.mockito.kotlin.times
import org.mockito.kotlin.verify
import org.mockito.kotlin.whenever
import javax.swing.JPanel

class OpenChatTest : BasePlatformTestCase() {
    private fun installPanel(panes: ChatPanes): ToolWindow {
        val content = mock<Content> { on { getUserData(RefactAIToolboxPaneFactory.panesKey) } doReturn panes }
        val contents = mock<ContentManager> { on { this.contents } doReturn arrayOf(content) }
        val toolWindow = mock<ToolWindow> { on { contentManager } doReturn contents }
        whenever(toolWindow.activate(any())).then { it.getArgument<Runnable>(0).run() }
        val manager = mock<ToolWindowManager> { on { getToolWindow("Refact") } doReturn toolWindow }
        project.replaceService(ToolWindowManager::class.java, manager, testRootDisposable)
        return toolWindow
    }

    private fun mockPane(): SharedChatPane {
        val browser = mock<JBCefBrowser> { on { component } doReturn JPanel() }
        val chatWebView = mock<ChatWebView> { on { isPageRequested() } doReturn true }
        return mock {
            on { webView } doReturn browser
            on { this.chatWebView } doReturn chatWebView
        }
    }

    @Test
    fun testRequestMadeWhileThePaneIsBeingCreatedIsDeliveredOnce() {
        val pane = mockPane()
        val panes = ChatPanes(project) { pane }
        Disposer.register(testRootDisposable, panes)

        panes.switchToThread("first")
        panes.switchToThread("second")
        verify(pane, never()).switchToThread(any())

        PlatformTestUtil.dispatchAllInvocationEventsInIdeEventQueue()
        verify(pane, times(1)).switchToThread("second")
        verify(pane, never()).switchToThread("first")

        panes.switchToThread("third")
        inOrder(pane) {
            verify(pane).switchToThread("second")
            verify(pane).switchToThread("third")
        }
    }

    @Test
    fun testAChatNotOpenedYetMovesToThePaneThatReplacesACrashedOne() {
        val crashed = mockPane()
        whenever(crashed.unopenedChatId()).thenReturn("chat-1")
        val replacement = mockPane()
        val created = ArrayDeque(listOf(crashed, replacement))
        val panes = ChatPanes(project) { created.removeFirst() }
        Disposer.register(testRootDisposable, panes)
        PlatformTestUtil.dispatchAllInvocationEventsInIdeEventQueue()

        val recreate = argumentCaptor<() -> Unit>()
        verify(crashed.chatWebView).setModeSwitchCallback(recreate.capture())
        recreate.firstValue()
        PlatformTestUtil.dispatchAllInvocationEventsInIdeEventQueue()

        verify(replacement).switchToThread("chat-1")
    }

    @Test
    fun testOpenChatChecksAgainOnceThePanelIsOpen() {
        val panes = mock<ChatPanes>()
        val toolWindow = installPanel(panes)

        assertTrue(openChat(project, "chat-1") { false })
        verify(toolWindow).activate(any())
        verify(panes, never()).switchToThread(any())

        assertTrue(openChat(project, "chat-1"))
        verify(panes).switchToThread("chat-1")
    }

    @Test
    fun testOpenChatReportsAMissingPanel() {
        project.replaceService(ToolWindowManager::class.java, mock(), testRootDisposable)
        assertFalse(openChat(project, "chat-1"))
    }

    @Test
    fun testNotificationOpensTheChatInItsOwnProject() {
        val panes = mock<ChatPanes>()
        installPanel(panes)
        val shown = mutableListOf<Notification>()
        project.messageBus.connect(testRootDisposable).subscribe(Notifications.TOPIC, object : Notifications {
            override fun notify(notification: Notification) {
                shown += notification
            }
        })

        emitChat(project, "Task completed", "chat-1")
        val notification = shown.single()
        Notification.fire(notification, notification.actions.single(), null)
        verify(panes).switchToThread("chat-1")
    }

    private fun saidAbout(link: String): List<String> {
        val said = mutableListOf<String>()
        TestDialogManager.setTestInputDialog(TestInputDialog { link })
        TestDialogManager.setTestDialog(TestDialog { message -> said += message; Messages.NO })
        try {
            val event = TestActionEvent.createTestEvent { id -> if (CommonDataKeys.PROJECT.`is`(id)) project else null }
            OpenChatByLinkAction().actionPerformed(event)
        } finally {
            TestDialogManager.setTestInputDialog(TestInputDialog.DEFAULT)
            TestDialogManager.setTestDialog(TestDialog.DEFAULT)
        }
        return said
    }

    /** Before Refact is connected the plugin does not know the project's id, so it cannot say that the project is not open. */
    @Test
    fun testALinkIsNotBlamedOnAnotherProjectBeforeRefactIsConnected() {
        assertNull(LSPProcessHolder.getInstance(project).daemonProjectId())
        assertEquals(
            listOf(RefactAIBundle.message("chatLink.notConnected")),
            saidAbout("/p/project-1/?chat=chat-1"),
        )
        assertEquals(
            listOf(RefactAIBundle.message("chatLink.notConnectedBrowser")),
            saidAbout("http://127.0.0.1:8488/p/project-1/?chat=chat-1"),
        )
    }
}
