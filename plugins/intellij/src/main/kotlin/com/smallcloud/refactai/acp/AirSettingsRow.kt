package com.smallcloud.refactai.acp

import com.intellij.openapi.application.ApplicationManager
import com.intellij.openapi.application.ModalityState
import com.intellij.openapi.util.text.HtmlChunk
import com.intellij.ui.components.JBLabel
import com.intellij.util.ui.HTMLEditorKitBuilder
import com.intellij.util.ui.JBFont
import com.intellij.util.ui.JBUI
import com.intellij.util.ui.UIUtil
import com.smallcloud.refactai.RefactAIBundle
import java.awt.BorderLayout
import java.awt.FlowLayout
import javax.swing.JButton
import javax.swing.JEditorPane
import javax.swing.JPanel

private const val TEXT_WIDTH = 340

internal data class AirRowState(
    val text: String,
    val action: AirOperation?,
    val actionText: String,
    val removable: Boolean,
)

internal fun airRowState(operation: AirOperation, result: AcpSetupResult): AirRowState {
    val status = (result as? AcpSetupResult.Done)?.status
    val (action, label) = when {
        result.missingCommand() != null && operation == AirOperation.CHECK -> AirOperation.ADD to "air.repair"
        status == AcpSetupStatus.UPDATED && operation == AirOperation.CHECK -> AirOperation.ADD to "air.useThis"
        status == AcpSetupStatus.ABSENT || status == AcpSetupStatus.REMOVED -> AirOperation.ADD to "air.add"
        status == AcpSetupStatus.CONFLICT -> AirOperation.REPLACE to "air.replace"
        result is AcpSetupResult.NoBinary && operation == AirOperation.CHECK -> AirOperation.ADD to "air.add"
        status == null -> AirOperation.CHECK to "air.checkAgain"
        else -> null to null
    }
    return AirRowState(
        text = airMessage(operation, result),
        action = action,
        actionText = label?.let { RefactAIBundle.message(it) }.orEmpty(),
        removable = status == AcpSetupStatus.ADDED || status == AcpSetupStatus.UPDATED || status == AcpSetupStatus.UNCHANGED,
    )
}

/** Acts at once, like the other buttons on the page. Apply and Reset do not concern it. */
internal class AirSettingsRow(
    private val perform: (AirOperation) -> AcpSetupResult = { AirSetup().perform(it) },
    private val inBackground: (() -> Unit) -> Unit = { ApplicationManager.getApplication().executeOnPooledThread(it) },
    private val onEdt: (() -> Unit) -> Unit = { ApplicationManager.getApplication().invokeLater(it, ModalityState.any()) },
    private val airPresent: Boolean = isAirPresent(),
) {
    /** Can be copied like a label, but breaks a path that has no spaces. */
    val status = JEditorPane().apply {
        editorKit = HTMLEditorKitBuilder().withWordWrapViewFactory().build()
        putClientProperty(JEditorPane.HONOR_DISPLAY_PROPERTIES, true)
        font = JBFont.label()
        foreground = UIUtil.getLabelForeground()
        border = JBUI.Borders.empty()
        isEditable = false
        isOpaque = false
    }
    val actionButton = JButton()
    val removeButton = JButton(RefactAIBundle.message("air.remove"))
    private var result: AcpSetupResult? = null
    private var nextAction: AirOperation? = null

    val component = JPanel(BorderLayout()).apply {
        add(status, BorderLayout.NORTH)
        add(JPanel(FlowLayout(FlowLayout.LEFT, 0, 0)).apply {
            add(actionButton)
            add(removeButton)
        }, BorderLayout.WEST)
        if (!airPresent) {
            val hint = RefactAIBundle.message("air.notInThisIde")
            add(JBLabel(hint, UIUtil.ComponentStyle.SMALL, UIUtil.FontColor.BRIGHTER), BorderLayout.SOUTH)
        }
    }

    init {
        actionButton.addActionListener { nextAction?.let { start(it) } }
        removeButton.addActionListener { start(AirOperation.REMOVE) }
        launch(AirOperation.CHECK)
    }

    private fun start(operation: AirOperation) {
        val file = (result as? AcpSetupResult.Done)?.file
        if (operation == AirOperation.REPLACE && file != null && !confirmReplace(null, component, file)) return
        launch(operation)
    }

    private fun launch(operation: AirOperation) {
        actionButton.isVisible = false
        removeButton.isVisible = false
        status.text = wrapped(RefactAIBundle.message("air.working"))
        inBackground {
            val answer = perform(operation)
            onEdt { show(operation, answer) }
        }
    }

    private fun show(operation: AirOperation, answer: AcpSetupResult) {
        result = answer
        val state = airRowState(operation, answer)
        nextAction = state.action
        status.text = wrapped(state.text)
        actionButton.text = state.actionText
        actionButton.isVisible = state.action != null
        removeButton.isVisible = state.removable
    }
}

/** The page is as wide as its longest line, which would push the end of a path out of the dialog. */
private fun wrapped(text: String): String =
    HtmlChunk.div("width: ${JBUI.scale(TEXT_WIDTH)}px").addText(text).wrapWith(HtmlChunk.html()).toString()
