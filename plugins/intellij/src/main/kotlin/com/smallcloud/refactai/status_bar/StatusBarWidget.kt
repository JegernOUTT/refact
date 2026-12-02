package com.smallcloud.refactai.status_bar

import com.intellij.icons.AllIcons
import com.intellij.ide.DataManager
import com.intellij.ide.actions.ShowSettingsUtilImpl
import com.intellij.openapi.actionSystem.ActionUpdateThread
import com.intellij.openapi.actionSystem.AnAction
import com.intellij.openapi.actionSystem.AnActionEvent
import com.intellij.openapi.actionSystem.DefaultActionGroup
import com.intellij.notification.NotificationGroupManager
import com.intellij.notification.NotificationType
import com.intellij.openapi.application.ApplicationManager
import com.intellij.openapi.application.ModalityState
import com.intellij.openapi.diagnostic.Logger
import com.intellij.openapi.editor.Editor
import com.intellij.openapi.fileEditor.FileDocumentManager
import com.intellij.openapi.project.DumbAwareAction
import com.intellij.openapi.project.Project
import com.intellij.openapi.ui.popup.JBPopupFactory
import com.intellij.openapi.vfs.VirtualFile
import com.intellij.openapi.wm.CustomStatusBarWidget
import com.intellij.openapi.wm.StatusBarWidget.WidgetPresentation
import com.intellij.openapi.wm.ToolWindowManager
import com.intellij.openapi.wm.WindowManager
import com.intellij.openapi.wm.impl.status.EditorBasedWidget
import com.intellij.ui.AnimatedIcon
import com.intellij.ui.awt.RelativePoint
import com.intellij.util.Consumer
import com.intellij.util.concurrency.AppExecutorUtil
import com.smallcloud.refactai.ExtraInfoChangedNotifier
import com.smallcloud.refactai.RefactAIBundle
import com.smallcloud.refactai.Resources.Icons.LOGO_RED_16x16
import com.smallcloud.refactai.Resources.refactAIAdvancedSettingsID
import com.smallcloud.refactai.Resources.refactAIRootSettingsID
import com.smallcloud.refactai.Resources.titleStr
import com.smallcloud.refactai.io.ConnectionChangedNotifier
import com.smallcloud.refactai.io.ConnectionStatus
import com.smallcloud.refactai.io.InferenceGlobalContextChangedNotifier
import com.smallcloud.refactai.listeners.SelectionChangedNotifier
import com.smallcloud.refactai.lsp.IndexingClientState
import com.smallcloud.refactai.lsp.IndexingRefreshResult
import com.smallcloud.refactai.lsp.LSPProcessHolder
import com.smallcloud.refactai.lsp.LSPProcessHolderChangedNotifier
import com.smallcloud.refactai.panes.RefactAIToolboxPaneFactory
import java.awt.Point
import java.awt.event.MouseAdapter
import java.awt.event.MouseEvent
import java.net.URI
import java.util.*
import java.util.concurrent.Future
import java.util.concurrent.atomic.AtomicReference
import javax.swing.Icon
import javax.swing.JComponent
import com.smallcloud.refactai.io.InferenceGlobalContext.Companion.instance as InferenceGlobalContext

data class StatusBarState(
    val codegraphLimitHit: Boolean = false,
    val codegraphWarning: String = "",
    val indexing: IndexingClientState? = null
)

private fun escapeHtml(text: String): String {
    return text.replace("&", "&amp;")
        .replace("<", "&lt;")
        .replace(">", "&gt;")
        .replace("\"", "&quot;")
}

internal fun statusBarStateFromIndexing(status: IndexingClientState?, codegraphFileLimit: Int): StatusBarState {
    val files = status?.counts?.files
    return StatusBarState(
        codegraphLimitHit = status?.state != "turned_off" && files != null && files >= codegraphFileLimit,
        codegraphWarning = if (status?.state == "error") "CodeGraph indexing error" else "",
        indexing = status,
    )
}

internal fun indexingTooltip(status: IndexingClientState?): String {
    if (status == null) return "Indexing status unavailable"
    if (status.state == "turned_off") return RefactAIBundle.message("statusBar.codegraphTurnedOff")
    val counts = status.counts?.let {
        RefactAIBundle.message("statusBar.codegraphStatus", it.files, it.nodes, it.edges, it.ftsDocs)
    } ?: "CodeGraph counts not measured yet"
    return listOf(
        counts,
        RefactAIBundle.message("statusBar.codegraphProgress", status.queued),
        "Cross-file edges: ${status.crossFileEdges ?: "not measured yet"}",
        "Files failed to parse: ${status.parseFailures ?: "not measured yet"}",
    ).joinToString("<br>")
}

class SMCStatusBarWidget(project: Project) : EditorBasedWidget(project), CustomStatusBarWidget, WidgetPresentation {
    private var component: StatusBarComponent? = null
    private var logger: Logger = Logger.getInstance(javaClass)
    private val spinIcon = AnimatedIcon.Default.INSTANCE

    private fun getVirtualFile(editor: Editor): VirtualFile? {
        return FileDocumentManager.getInstance().getFile(editor.document)
    }

    private val statusbarStateRef: AtomicReference<StatusBarState> = AtomicReference(StatusBarState())
    private var lspSyncTask: Future<*>? = null
    private val cancelRefresh = AtomicReference<(() -> Unit)?>(null)
    @Volatile
    private var disposed = false

    override fun dispose() {
        disposed = true
        cancelRefresh.getAndSet(null)?.invoke()
        lspSyncTask?.cancel(true)
    }

    private fun syncIndexingStatus(holder: LSPProcessHolder) {
        synchronized(statusbarStateRef) {
            statusbarStateRef.set(statusBarStateFromIndexing(holder.indexingStatus, InferenceGlobalContext.codegraphFileLimit))
        }
        update(null)
    }

    init {
        ApplicationManager.getApplication()
            .messageBus
            .connect(this)
            .subscribe(InferenceGlobalContextChangedNotifier.TOPIC, object : InferenceGlobalContextChangedNotifier {
                override fun inferenceUriChanged(newUrl: URI?) {
                    update(null)
                }

                override fun userInferenceUriChanged(newUrl: String?) {
                    update(null)
                }

                override fun temperatureChanged(newTemp: Float?) {
                    update(null)
                }
            })
        ApplicationManager.getApplication()
            .messageBus
            .connect(this)
            .subscribe(ExtraInfoChangedNotifier.TOPIC, object : ExtraInfoChangedNotifier {
                override fun tooltipMessageChanged(newMsg: String?) {
                    update(null)
                }

                override fun inferenceMessageChanged(newMsg: String?) {
                    update(newMsg)
                }
            })
        ApplicationManager.getApplication()
            .messageBus
            .connect(this)
            .subscribe(ConnectionChangedNotifier.TOPIC, object : ConnectionChangedNotifier {
                override fun statusChanged(newStatus: ConnectionStatus) {
                    update(null)
                }

                override fun lastErrorMsgChanged(newMsg: String?) {
                    update(newMsg)
                }
            })
        ApplicationManager.getApplication()
            .messageBus
            .connect(this)
            .subscribe(SelectionChangedNotifier.TOPIC, object : SelectionChangedNotifier {
                override fun isEditorChanged(editor: Editor?) {
                    update(null)
                }

            })

        project
            .messageBus
            .connect(this)
            .subscribe(LSPProcessHolderChangedNotifier.TOPIC, object : LSPProcessHolderChangedNotifier {
                override fun lspIsActive(isActive: Boolean) {
                    update(null)
                }

                override fun indexingStatusChanged(status: IndexingClientState?) {
                    LSPProcessHolder.getInstance(project)?.let(::syncIndexingStatus)
                }
            })
        lspSyncTask = AppExecutorUtil.getAppExecutorService().submit {
            try {
                val lsp = LSPProcessHolder.getInstance(project) ?: return@submit
                if (lsp.baseUrlOrNull() == null) {
                    lsp.ensureStartedAsync("statusbar-initial-sync")
                }
                syncIndexingStatus(lsp)
            } catch (e: Exception) {
                logger.error("Failed to update status bar", e)
            }
        }
    }

    override fun ID(): String {
        return javaClass.name
    }

    // Compatability implementation. DO NOT ADD @Override.
    override fun getComponent(): JComponent {
        component?.let { return it }
        val newComponent = StatusBarComponent()
        newComponent.icon = getIcon()
        newComponent.text = getText()
        newComponent.toolTipText = titleStr
        newComponent.addMouseListener(
            object : MouseAdapter() {
                override fun mouseClicked(e: MouseEvent) {
                    Objects.requireNonNull(getClickConsumer())?.consume(e)
                }
            })
        this.component = newComponent
        return newComponent
    }

    private fun statusBarActions(): DefaultActionGroup {
        val group = DefaultActionGroup()
        if (statusbarStateRef.get().codegraphLimitHit) {
            group.add(statusBarAction(RefactAIBundle.message("statusBar.actionCodegraphLimit"), AllIcons.General.Warning) {
                showSettings(refactAIAdvancedSettingsID)
            })
            group.addSeparator()
        }
        group.add(statusBarAction(RefactAIBundle.message("statusBar.actionOpenChat"), LOGO_RED_16x16) {
            openRefactToolWindow()
        })
        group.add(statusBarAction(RefactAIBundle.message("statusBar.refreshIndexing"), AllIcons.Actions.Refresh) {
            refreshIndexingStatus()
        })
        group.add(statusBarAction(RefactAIBundle.message("statusBar.actionDiagnostics"), AllIcons.General.ShowInfos) {
            openRefactToolWindow { RefactAIToolboxPaneFactory.chatForProject(project)?.openDaemonDiagnostics() }
        })
        group.addSeparator()
        group.add(statusBarAction(RefactAIBundle.message("statusBar.actionSettings"), AllIcons.General.Settings) {
            showSettings(refactAIRootSettingsID)
        })
        return group
    }

    private fun statusBarAction(text: String, icon: Icon?, perform: () -> Unit): AnAction =
        object : DumbAwareAction(text, null, icon) {
            override fun getActionUpdateThread() = ActionUpdateThread.BGT
            override fun actionPerformed(e: AnActionEvent) = perform()
        }

    private fun showActionsPopup(e: MouseEvent) {
        val source = e.component ?: return
        val popup = JBPopupFactory.getInstance().createActionGroupPopup(
            titleStr,
            statusBarActions(),
            DataManager.getInstance().getDataContext(source),
            JBPopupFactory.ActionSelectionAid.SPEEDSEARCH,
            false,
        )
        val size = popup.content.preferredSize
        popup.show(RelativePoint(source, Point(0, -size.height)))
    }

    private fun openRefactToolWindow(then: (() -> Unit)? = null) {
        val toolWindow = ToolWindowManager.getInstance(project).getToolWindow("Refact") ?: return
        toolWindow.activate({ then?.invoke() }, true)
    }

    private fun showSettings(settingsId: String) {
        ApplicationManager.getApplication().invokeLater({
            if (!project.isDisposed) ShowSettingsUtilImpl.showSettingsDialog(project, settingsId, null)
        }, ModalityState.defaultModalityState())
    }

    private fun refreshIndexingStatus() {
        if (disposed || project.isDisposed) return
        val cancel = LSPProcessHolder.getInstance(project).refreshIndexingStatus(::reportIndexingRefresh) ?: return
        cancelRefresh.set(cancel)
        if (disposed || project.isDisposed) cancelRefresh.getAndSet(null)?.invoke()
    }

    private fun reportIndexingRefresh(result: IndexingRefreshResult) {
        cancelRefresh.set(null)
        if (disposed || project.isDisposed) return
        val message = when (result) {
            IndexingRefreshResult.CHECKED -> return
            IndexingRefreshResult.UNAVAILABLE -> RefactAIBundle.message("statusBar.refreshIndexingUnavailable")
            IndexingRefreshResult.FAILED -> RefactAIBundle.message("statusBar.refreshIndexingFailed")
        }
        NotificationGroupManager.getInstance().getNotificationGroup("Refact AI Notification Group")
            .createNotification(titleStr, message, NotificationType.WARNING).notify(project)
    }

    private fun getIcon(): Icon {
        val state = statusbarStateRef.get()
        if (state.codegraphLimitHit || state.codegraphWarning.isNotEmpty()) {
            return AllIcons.General.Warning
        }

        if (state.indexing?.state == "indexing") return spinIcon

        return when (InferenceGlobalContext.status) {
            ConnectionStatus.DISCONNECTED -> AllIcons.Debugger.ThreadStates.Socket
            ConnectionStatus.ERROR -> AllIcons.General.Warning
            ConnectionStatus.CONNECTED -> LOGO_RED_16x16
            ConnectionStatus.PENDING -> spinIcon
        }
    }

    // Compatability implementation. DO NOT ADD @Override.
    override fun getPresentation(): WidgetPresentation {
        return this
    }

    override fun getTooltipText(): String? {
        val state = statusbarStateRef.get()

        if (state.codegraphWarning.isNotEmpty()) {
            return escapeHtml(state.codegraphWarning)
        }

        if (state.codegraphLimitHit) {
            return RefactAIBundle.message("statusBar.tooltipClickToMakeChanges")
        }

        val lastErrorMsg = InferenceGlobalContext.lastErrorMsg
        if (InferenceGlobalContext.status == ConnectionStatus.ERROR && lastErrorMsg != null) {
            val safeMsg = escapeHtml(lastErrorMsg)
            return if (lastErrorMsg.indexOf("no model") != -1) {
                RefactAIBundle.message("statusBar.noModelWarning", safeMsg)
            } else {
                RefactAIBundle.message("statusBar.errorWarning", safeMsg)
            }
        }
        val lsp = LSPProcessHolder.getInstance(project) ?: return titleStr
        if (lsp.baseUrlOrNull() == null) {
            lsp.ensureStartedAsync("statusbar-tooltip")
            return titleStr
        }
        val msg = RefactAIBundle.message("statusBar.communicatingWith", escapeHtml(lsp.attempingToReach()))
        return "$msg<br><br>${indexingTooltip(state.indexing)}"
    }

    override fun getClickConsumer(): Consumer<MouseEvent> {
        return Consumer { e: MouseEvent ->
            if (!e.isPopupTrigger && MouseEvent.BUTTON1 == e.button) showActionsPopup(e)
        }
    }

    private fun getText(): String {
        val state = statusbarStateRef.get()

        if (state.codegraphLimitHit) {
            return RefactAIBundle.message("statusBar.tooltipIfCodegraphLimitHit")
        }
        val indexing = state.indexing
        if (indexing?.state == "indexing") {
            return RefactAIBundle.message("statusBar.codegraphProgress", indexing.queued)
        }
        return "Refact.ai"
    }

    private fun update(newMsg: String?) {
        AppExecutorUtil.getAppExecutorService().submit {
            try {
                val indexing = statusbarStateRef.get()
                val icon = getIcon()
                val tooltip = getTooltipText()
                val text = getText()
                ApplicationManager.getApplication()
                    .invokeLater(
                        {
                            if (project.isDisposed || myStatusBar == null || indexing !== statusbarStateRef.get()) {
                                return@invokeLater
                            }
                            val comp = component ?: return@invokeLater
                            comp.icon = icon
                            comp.text = text
                            comp.toolTipText = newMsg ?: tooltip
                            myStatusBar?.updateWidget(ID())
                        },
                        ModalityState.any()
                    )
            } catch (e: Exception) {
                logger.error("Failed to update status bar", e)
            }
        }
    }
}
