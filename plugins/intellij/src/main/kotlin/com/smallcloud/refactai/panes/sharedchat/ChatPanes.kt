package com.smallcloud.refactai.panes.sharedchat

import com.intellij.notification.NotificationGroupManager
import com.intellij.notification.NotificationType
import com.intellij.openapi.Disposable
import com.intellij.openapi.application.invokeLater
import com.intellij.openapi.diagnostic.Logger
import com.intellij.openapi.project.Project
import com.intellij.openapi.util.Disposer
import com.intellij.openapi.wm.ToolWindowManager
import com.intellij.ui.components.JBLoadingPanel
import com.smallcloud.refactai.RefactAIBundle
import com.smallcloud.refactai.struct.ChatMessage
import java.awt.BorderLayout
import java.util.concurrent.atomic.AtomicBoolean
import javax.swing.JComponent
import javax.swing.JPanel

class ChatPanes internal constructor(
    val project: Project,
    private val createPane: (Project) -> SharedChatPane,
) : Disposable {
    constructor(project: Project) : this(project, ::SharedChatPane)

    private val logger = Logger.getInstance(ChatPanes::class.java)
    private var component: JComponent? = null
    private var pane: SharedChatPane? = null
    private val holder = JPanel().also {
        it.layout = BorderLayout()
    }
    private val isRecreating = AtomicBoolean(false)
    private var pendingDaemonDiagnostics = false
    private var pendingChatId: String? = null
    private var focusOnMount = false

    private fun setupPanes() {
        invokeLater {
            holder.removeAll()
            try {
                pane = createPane(project).also { Disposer.register(this, it) }
                pane?.let { mount(it) }

                // Set up mode switch callback for dynamic crash recovery
                pane?.chatWebView?.setModeSwitchCallback {
                    recreateWithOsrMode()
                }
                if (pendingDaemonDiagnostics) {
                    pendingDaemonDiagnostics = false
                    pane?.openDaemonDiagnostics()
                }
                pendingChatId?.let { switchToThread(it) }

                holder.revalidate()
                holder.repaint()
                logger.info("Chat pane setup completed successfully")
            } catch (e: Exception) {
                logger.error("Failed to setup chat pane", e)
                showErrorPanel(e.message ?: "Unknown error")
            }
        }
    }

    @Suppress("DialogTitleCapitalization")
    private fun recreateWithOsrMode() {
        if (!isRecreating.compareAndSet(false, true)) {
            logger.info("Already recreating pane, skipping")
            return
        }

        logger.warn("Recreating chat pane with OSR mode due to rendering issues")

        invokeLater {
            try {
                NotificationGroupManager.getInstance()
                    .getNotificationGroup("Refact AI Notification Group")
                    ?.createNotification(
                        "Refact Panel Recovery",
                        "Detected rendering issues. Switching to software rendering mode for stability.",
                        NotificationType.WARNING
                    )
                    ?.notify(project)

                pendingChatId = pane?.unopenedChatId()
                pane?.let { Disposer.dispose(it) }
                pane = null
                component = null
                holder.removeAll()

                pane = createPane(project).also { Disposer.register(this, it) }
                pane?.let { mount(it) }

                pane?.chatWebView?.setModeSwitchCallback {
                    logger.warn("Mode switch requested but already switched, attempting reload")
                    pane?.let { p ->
                        if (!p.webView.isDisposed) {
                            p.webView.cefBrowser.reload()
                        }
                    }
                }
                pendingChatId?.let { switchToThread(it) }

                holder.revalidate()
                holder.repaint()

                logger.info("Chat pane recreated successfully with OSR mode")
            } catch (e: Exception) {
                logger.error("Failed to recreate chat pane", e)
                showErrorPanel("Recovery failed: ${e.message}")
            } finally {
                isRecreating.set(false)
            }
        }
    }

    /** Shows a native loading indicator until the webview issues its first page load. */
    private fun mount(mounted: SharedChatPane) {
        val browserComponent = mounted.webView.component
        component = browserComponent
        mounted.attachMountedComponent(browserComponent)
        if (mounted.chatWebView.isPageRequested()) {
            holder.add(browserComponent)
            return
        }
        val loading = JBLoadingPanel(BorderLayout(), mounted).apply {
            setLoadingText(RefactAIBundle.message("chat.connecting"))
            startLoading()
        }
        holder.add(loading)
        mounted.chatWebView.whenPageRequested {
            if (pane !== mounted) return@whenPageRequested
            loading.stopLoading()
            holder.remove(loading)
            holder.add(browserComponent)
            holder.revalidate()
            holder.repaint()
            if (focusOnMount) {
                focusOnMount = false
                if (ToolWindowManager.getInstance(project).getToolWindow("Refact")?.isActive == true) browserComponent.requestFocus()
            }
        }
    }

    private fun showErrorPanel(message: String) {
        holder.removeAll()
        val errorText = buildString {
            appendLine("⚠️ Refact Panel Error")
            appendLine()
            appendLine(message)
            appendLine()
            appendLine("Try restarting the IDE or adding VM options:")
            appendLine("-Drefact.jcef.linux-osr=true")
        }
        val textArea = javax.swing.JTextArea(errorText).apply {
            isEditable = false
            lineWrap = true
            wrapStyleWord = true
            border = javax.swing.BorderFactory.createEmptyBorder(20, 20, 20, 20)
        }
        holder.add(textArea, BorderLayout.CENTER)
        holder.revalidate()
        holder.repaint()
    }

    init {
        setupPanes()
    }

    fun getComponent(): JComponent {
        return holder
    }

    fun executeCodeLensCommand(messages: Array<ChatMessage>, sendImmediately: Boolean, openNewTab: Boolean) {
        pane?.executeCodeLensCommand(messages, sendImmediately, openNewTab)
    }

    fun requestFocus() {
        val target = component ?: return
        if (target.parent == null) focusOnMount = true else target.requestFocus()
    }

    fun newChat() {
        pane?.newChat()
    }

    fun switchToThread(chatId: String) {
        val current = pane
        pendingChatId = if (current == null) chatId else null
        current?.switchToThread(chatId)
    }

    fun openDaemonDiagnostics() {
        val current = pane
        if (current == null) pendingDaemonDiagnostics = true else current.openDaemonDiagnostics()
    }

    override fun dispose() {
        pane?.let { Disposer.dispose(it) }
    }
}
