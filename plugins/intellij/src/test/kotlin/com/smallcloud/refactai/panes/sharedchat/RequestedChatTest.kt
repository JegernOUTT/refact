package com.smallcloud.refactai.panes.sharedchat

import com.intellij.ide.ui.LafManager
import com.intellij.openapi.application.ApplicationManager
import com.intellij.openapi.util.Disposer
import com.intellij.testFramework.PlatformTestUtil
import com.intellij.testFramework.fixtures.BasePlatformTestCase
import com.intellij.testFramework.replaceService
import com.intellij.ui.jcef.JBCefBrowser
import com.smallcloud.refactai.panes.sharedchat.browser.ChatWebView
import org.junit.Test
import org.mockito.Answers
import org.mockito.kotlin.any
import org.mockito.kotlin.doAnswer
import org.mockito.kotlin.doReturn
import org.mockito.kotlin.mock

/** The bundled page is replaced by the daemon's page once Refact has started. */
class RequestedChatTest : BasePlatformTestCase() {
    private val opened = mutableListOf<String>()
    private var pageIsReady = false
    private var isDaemonPage = true
    private lateinit var fromPage: (Events.FromChat) -> Unit
    private lateinit var pane: SharedChatPane

    override fun setUp() {
        super.setUp()
        // The panel sends the theme with its settings, and a headless IDE has none.
        ApplicationManager.getApplication()
            .replaceService(LafManager::class.java, mock(defaultAnswer = Answers.RETURNS_DEEP_STUBS), testRootDisposable)
        val webView = mock<JBCefBrowser>(defaultAnswer = Answers.RETURNS_DEEP_STUBS)
        val browser = mock<ChatWebView> {
            on { this.webView } doReturn webView
            on { isReady() } doAnswer { pageIsReady }
            on { isBrowserHealthy() } doReturn true
            on { isDaemonGuiMode() } doAnswer { isDaemonPage }
            on { notifyReactReadyFromApp() } doAnswer { pageIsReady = true }
            on { postMessage(any()) } doAnswer { call ->
                val payload = call.getArgument<Events.ToChat<*>>(0).payload
                if (payload is Events.SwitchToThreadPayload) opened += payload.chatId
                true
            }
        }
        pane = SharedChatPane(project) { _, _, _, handler ->
            fromPage = handler
            browser
        }
        Disposer.register(testRootDisposable, pane)
        assertSame(browser, pane.chatWebView)
    }

    private fun page(event: Events.FromChat) {
        fromPage(event)
        PlatformTestUtil.dispatchAllInvocationEventsInIdeEventQueue()
    }

    private fun newPageIsReady() = page(Events.IsChatReady(true))

    private fun pageIsBeingReplaced() {
        pageIsReady = false
    }

    @Test
    fun testTheNextPageGetsAChatThatTheReplacedPageDidNotOpen() {
        pane.switchToThread("chat-1")
        newPageIsReady()
        assertEquals(listOf("chat-1"), opened)
        page(Events.ChatPageChange("history"))

        pageIsBeingReplaced()
        page(Events.ChatPageChange("chat"))
        newPageIsReady()
        assertEquals(listOf("chat-1", "chat-1"), opened)
    }

    /** Refact can attach while the bundled page still mounts. That page then opens the chat just before it is replaced. */
    @Test
    fun testAChatShownByTheBundledPageIsAskedForAgain() {
        isDaemonPage = false
        pane.switchToThread("chat-1")
        newPageIsReady()
        page(Events.ChatPageChange("chat"))

        pageIsBeingReplaced()
        isDaemonPage = true
        newPageIsReady()
        assertEquals(listOf("chat-1", "chat-1"), opened)
        page(Events.ChatPageChange("chat"))
        assertNull(pane.unopenedChatId())
    }

    @Test
    fun testALaterPageDoesNotJumpBackToAnOpenedChat() {
        pane.switchToThread("chat-1")
        newPageIsReady()
        page(Events.ChatPageChange("chat"))
        assertNull(pane.unopenedChatId())

        pageIsBeingReplaced()
        newPageIsReady()
        assertEquals(listOf("chat-1"), opened)
    }

    @Test
    fun testALaterPageDoesNotJumpBackAfterTheUserStartedANewChat() {
        pane.switchToThread("chat-1")
        newPageIsReady()
        pane.newChat()

        pageIsBeingReplaced()
        newPageIsReady()
        assertEquals(listOf("chat-1"), opened)
    }

    @Test
    fun testOnlyTheLastRequestedChatIsAskedForAgain() {
        pane.switchToThread("chat-1")
        newPageIsReady()
        pageIsBeingReplaced()
        pane.switchToThread("chat-2")
        newPageIsReady()
        assertEquals(listOf("chat-1", "chat-2"), opened)
    }
}
