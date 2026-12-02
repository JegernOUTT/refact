package com.smallcloud.refactai.panes.sharedchat.browser

/** EDT-confined choice of the chat's first page: while held, the bundled page waits for the daemon GUI. */
internal class FirstPageHold(private val load: (String) -> Unit) {
    @Volatile
    var held = false
        private set

    @Volatile
    var requested = false
        private set

    private var onFirstRequest: (() -> Unit)? = null

    fun hold() {
        if (!requested) held = true
    }

    /** The first request ends the hold and runs the first-request listener, even if loading throws. */
    fun request(url: String) {
        held = false
        try {
            load(url)
        } finally {
            if (!requested) {
                requested = true
                val listener = onFirstRequest
                onFirstRequest = null
                listener?.invoke()
            }
        }
    }

    /** Loads the bundled page only while it is still held back. */
    fun release(): Boolean {
        if (!held) return false
        request(REFACT_BOOTSTRAP_URL)
        return true
    }

    fun whenRequested(listener: () -> Unit) {
        if (requested) listener() else onFirstRequest = listener
    }

    fun clear() {
        held = false
        onFirstRequest = null
    }
}
