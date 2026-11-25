package com.smallcloud.refactai.notifications

import com.intellij.openapi.Disposable
import com.intellij.openapi.diagnostic.Logger
import com.intellij.openapi.project.Project
import com.smallcloud.refactai.eventbus.BusNotification
import com.smallcloud.refactai.lsp.LSPProcessHolder
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Turns the project's notifications topic into IDE balloons. It rides the project's single event-bus
 * connection; it never opens a feed of its own.
 */
class BusNotificationClient(private val project: Project) : Disposable {
    private val logger = Logger.getInstance(BusNotificationClient::class.java)
    private val started = AtomicBoolean(false)

    @Volatile
    private var disposed = false

    fun start() {
        if (!started.compareAndSet(false, true)) return
        LSPProcessHolder.getInstance(project).addNotificationListener(this) { event -> onNotification(event) }
    }

    private fun onNotification(event: BusNotification) {
        if (disposed || project.isDisposed) return
        try {
            val decisions = ProjectDecisionNotifications.getInstance(project)
            val scope = decisions.currentScope() ?: return
            when (event) {
                is BusNotification.TaskDone -> emitChat(project, escapeHtml(event.summary ?: "Task completed"), event.chatId)
                is BusNotification.AskQuestions -> {
                    val payload = DecisionWire.ask(DecisionWire.nativePayload(event.wire)) ?: return
                    decisions.ask(payload, scope) { !disposed }
                }
            }
        } catch (e: Exception) {
            logger.debug("Failed to handle a bus notification: ${e.message}")
        }
    }

    private fun escapeHtml(text: String): String {
        return text
            .replace("&", "&amp;")
            .replace("<", "&lt;")
            .replace(">", "&gt;")
    }

    override fun dispose() {
        disposed = true
    }
}
