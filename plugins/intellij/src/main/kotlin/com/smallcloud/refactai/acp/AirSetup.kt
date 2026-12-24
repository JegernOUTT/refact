package com.smallcloud.refactai.acp

import com.intellij.ide.util.PropertiesComponent
import com.intellij.notification.Notification
import com.intellij.notification.NotificationAction
import com.intellij.notification.NotificationGroupManager
import com.intellij.notification.NotificationType
import com.intellij.openapi.application.ApplicationManager
import com.intellij.openapi.project.Project
import com.intellij.openapi.ui.Messages
import com.intellij.openapi.util.text.StringUtil
import com.smallcloud.refactai.RefactAIBundle
import com.smallcloud.refactai.Resources
import com.smallcloud.refactai.lsp.LSPProcessHolder
import java.awt.Component
import java.nio.file.Path

internal const val REPAIR_OFFERED_KEY = "refact.acp.repairOfferedFor"

internal enum class AirOperation { CHECK, ADD, REPLACE, REMOVE }

/** Blocking: runs `refact`, and may download it for an add. Call it off the EDT. */
internal class AirSetup(
    private val setup: AcpSetup = AcpSetup(),
    private val findBinary: (download: Boolean) -> Path? = LSPProcessHolder::binaryPathForEditors,
) {
    fun perform(operation: AirOperation): AcpSetupResult {
        val adds = operation == AirOperation.ADD || operation == AirOperation.REPLACE
        val binary = findBinary(adds) ?: return AcpSetupResult.NoBinary
        return when (operation) {
            AirOperation.CHECK -> setup.check(binary)
            AirOperation.ADD -> setup.add(binary)
            AirOperation.REPLACE -> setup.add(binary, replace = true)
            AirOperation.REMOVE -> setup.remove(binary)
        }
    }
}

internal fun airMessage(operation: AirOperation, result: AcpSetupResult): String {
    val unusable = result == AcpSetupResult.NoBinary || result == AcpSetupResult.TooOld
    val cannotRemove = operation == AirOperation.REMOVE && (unusable || result is AcpSetupResult.Failed)
    val text = resultText(operation, result)
    return if (cannotRemove || operation == AirOperation.CHECK && unusable) {
        text + " " + RefactAIBundle.message("air.removeByHand")
    } else {
        text
    }
}

private fun resultText(operation: AirOperation, result: AcpSetupResult): String = when (result) {
    is AcpSetupResult.Done -> when (result.status) {
        AcpSetupStatus.ADDED -> RefactAIBundle.message("air.added")
        AcpSetupStatus.UNCHANGED -> RefactAIBundle.message("air.present")
        AcpSetupStatus.UPDATED -> when {
            operation != AirOperation.CHECK -> RefactAIBundle.message("air.updated")
            result.missingCommand() != null -> RefactAIBundle.message("air.missingCommand", result.command.orEmpty())
            else -> RefactAIBundle.message("air.otherCommand", result.command.orEmpty())
        }
        AcpSetupStatus.REMOVED -> RefactAIBundle.message("air.removed")
        AcpSetupStatus.ABSENT -> RefactAIBundle.message("air.absent")
        AcpSetupStatus.CONFLICT -> RefactAIBundle.message("air.conflict", result.file)
    }
    is AcpSetupResult.Failed -> RefactAIBundle.message("air.failed", result.message)
    AcpSetupResult.TooOld -> RefactAIBundle.message("air.tooOld")
    AcpSetupResult.NoBinary -> RefactAIBundle.message("air.noBinary")
    AcpSetupResult.Unknown ->
        RefactAIBundle.message(if (operation == AirOperation.CHECK) "air.checkUnknown" else "air.changeUnknown")
}

internal fun confirmReplace(project: Project?, parent: Component?, file: String): Boolean {
    val title = RefactAIBundle.message("air.title")
    val question = RefactAIBundle.message("air.replaceQuestion", file)
    val answer = if (parent != null) {
        Messages.showYesNoDialog(parent, question, title, Messages.getQuestionIcon())
    } else {
        Messages.showYesNoDialog(project, question, title, Messages.getQuestionIcon())
    }
    return answer == Messages.YES
}

internal fun isConflict(result: AcpSetupResult): Boolean =
    result is AcpSetupResult.Done && result.status == AcpSetupStatus.CONFLICT

internal fun showAirResult(project: Project?, operation: AirOperation, result: AcpSetupResult) {
    val adds = operation == AirOperation.ADD || operation == AirOperation.REPLACE
    val done = result is AcpSetupResult.Done && !isConflict(result)
    val message = airMessage(operation, result) +
        if (done && adds && !isAirPresent()) " " + RefactAIBundle.message("air.notInThisIde") else ""
    notification(message, if (done) NotificationType.INFORMATION else NotificationType.WARNING).notify(project)
}

/** Offers a repair once per missing program. Nothing is written until the user asks for it. */
internal fun offerAirRepair(
    project: Project,
    setup: AirSetup = AirSetup(),
    repair: () -> Unit = { runAirOperation(project, AirOperation.ADD) },
) {
    val missing = setup.perform(AirOperation.CHECK).missingCommand() ?: return
    ApplicationManager.getApplication().invokeLater {
        val offered = PropertiesComponent.getInstance()
        if (project.isDisposed || offered.getValue(REPAIR_OFFERED_KEY) == missing) return@invokeLater
        offered.setValue(REPAIR_OFFERED_KEY, missing)
        val notification =
            notification(RefactAIBundle.message("air.missingCommand", missing), NotificationType.WARNING)
        notification.addAction(NotificationAction.createSimpleExpiring(RefactAIBundle.message("air.repair"), repair))
        notification.notify(project)
    }
}

private fun notification(message: String, type: NotificationType): Notification =
    NotificationGroupManager.getInstance().getNotificationGroup("Refact AI Notification Group")
        .createNotification(RefactAIBundle.message("air.title"), StringUtil.escapeXmlEntities(message), type)
        .setIcon(Resources.Icons.LOGO_RED_16x16)
