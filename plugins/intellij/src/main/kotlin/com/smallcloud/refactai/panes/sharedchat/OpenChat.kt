package com.smallcloud.refactai.panes.sharedchat

import com.intellij.ide.BrowserUtil
import com.intellij.openapi.actionSystem.ActionUpdateThread
import com.intellij.openapi.actionSystem.AnAction
import com.intellij.openapi.actionSystem.AnActionEvent
import com.intellij.openapi.project.Project
import com.intellij.openapi.project.ProjectManager
import com.intellij.openapi.ui.InputValidatorEx
import com.intellij.openapi.ui.Messages
import com.intellij.openapi.wm.ToolWindowManager
import com.intellij.openapi.wm.WindowManager
import com.smallcloud.refactai.RefactAIBundle
import com.smallcloud.refactai.lsp.LSPProcessHolder
import com.smallcloud.refactai.panes.RefactAIToolboxPaneFactory

/**
 * Shows [chatId], or just the panel when it is null, in the Refact panel of [project].
 * Returns false when the project has no such panel. [isCurrent] is asked again once the panel is open.
 */
fun openChat(project: Project, chatId: String?, isCurrent: () -> Boolean = { true }): Boolean {
    val toolWindow = ToolWindowManager.getInstance(project).getToolWindow("Refact") ?: return false
    toolWindow.activate {
        if (!isCurrent()) return@activate
        val panes = RefactAIToolboxPaneFactory.chatForProject(project) ?: return@activate
        panes.requestFocus()
        if (chatId != null) panes.switchToThread(chatId)
    }
    return true
}

/** The open project a link belongs to: the one it names, or [current] when it names none. */
internal fun <P> linkedProject(link: ChatLink, current: P, open: List<P>, daemonProjectId: (P) -> String?): P? {
    if (link.projectId == null || daemonProjectId(current) == link.projectId) return current
    return open.firstOrNull { daemonProjectId(it) == link.projectId }
}

class OpenChatByLinkAction : AnAction() {
    override fun getActionUpdateThread() = ActionUpdateThread.BGT

    override fun update(e: AnActionEvent) {
        e.presentation.isEnabled = e.project != null
    }

    override fun actionPerformed(e: AnActionEvent) {
        val project = e.project ?: return
        val text = Messages.showInputDialog(
            project,
            RefactAIBundle.message("chatLink.prompt"),
            RefactAIBundle.message("chatLink.title"),
            null,
            null,
            ChatLinkValidator,
        ) ?: return
        openChatLink(project, parseChatLink(text) ?: return)
    }

    private fun openChatLink(current: Project, link: ChatLink) {
        val open = ProjectManager.getInstance().openProjects.toList()
        val project = linkedProject(link, current, open) { LSPProcessHolder.getInstance(it).daemonProjectId() }
        if (project != null && openChat(project, link.chatId)) {
            if (project != current) WindowManager.getInstance().getFrame(project)?.toFront()
            return
        }
        val reason = when {
            project != null -> "chatLink.noPanel"
            LSPProcessHolder.getInstance(current).daemonProjectId() == null -> "chatLink.notConnectedBrowser"
            else -> "chatLink.otherProject"
        }
        offerBrowser(current, link, reason)
    }

    private fun offerBrowser(project: Project, link: ChatLink, reason: String) {
        val title = RefactAIBundle.message("chatLink.title")
        val holder = LSPProcessHolder.getInstance(project)
        val projectId = link.projectId ?: holder.daemonProjectId()
        val base = holder.browserUrlOrNull()
        val url = link.url ?: if (base != null && projectId != null) chatBrowserUrl(base, projectId, link.chatId) else null
        if (url == null) {
            Messages.showInfoMessage(project, RefactAIBundle.message("chatLink.notConnected"), title)
            return
        }
        val answer = Messages.showYesNoDialog(project, RefactAIBundle.message(reason), title, Messages.getQuestionIcon())
        if (answer == Messages.YES) BrowserUtil.browse(url)
    }

    private object ChatLinkValidator : InputValidatorEx {
        override fun getErrorText(inputString: String): String? =
            RefactAIBundle.message("chatLink.invalid").takeIf { inputString.isNotBlank() && !canClose(inputString) }

        override fun checkInput(inputString: String) = canClose(inputString)

        override fun canClose(inputString: String) = parseChatLink(inputString) != null
    }
}
