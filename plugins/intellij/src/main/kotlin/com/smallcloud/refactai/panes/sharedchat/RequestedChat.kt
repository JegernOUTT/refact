package com.smallcloud.refactai.panes.sharedchat

private val STARTUP_PAGES = setOf("login page", "history")

/**
 * The chat the user asked for, until the panel has shown it. While Refact starts, the page that got the request can be
 * replaced by the daemon's page, which knows nothing about it. EDT only.
 */
internal class RequestedChat {
    var chatId: String? = null
        private set
    private var isSent = false

    fun ask(chatId: String) {
        this.chatId = chatId
        isSent = false
    }

    fun sent(chatId: String) {
        if (this.chatId == chatId) isSent = true
    }

    /** A new page is ready. Returns the chat that an earlier page got and did not open. */
    fun onNewPage(): String? = chatId?.takeIf { isSent }

    /**
     * The page moves through [STARTUP_PAGES] by itself. Any other page is the chat, or where the user went instead. The
     * chat on the bundled page does not count, because the daemon's page still replaces it.
     */
    fun onPageShown(page: String, isDaemonPage: Boolean) {
        if (page in STARTUP_PAGES || page == "chat" && !isDaemonPage) return
        if (isSent) forget()
    }

    fun forget() {
        chatId = null
        isSent = false
    }
}
