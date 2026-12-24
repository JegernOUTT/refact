package com.smallcloud.refactai.acp

import com.intellij.openapi.actionSystem.AnAction
import com.intellij.openapi.actionSystem.AnActionEvent
import com.intellij.openapi.progress.ProgressIndicator
import com.intellij.openapi.progress.Task
import com.intellij.openapi.project.Project
import com.smallcloud.refactai.RefactAIBundle

internal class AddToAirAction : AnAction() {
    override fun actionPerformed(e: AnActionEvent) = runAirOperation(e.project, AirOperation.ADD)
}

internal class RemoveFromAirAction : AnAction() {
    override fun actionPerformed(e: AnActionEvent) = runAirOperation(e.project, AirOperation.REMOVE)
}

internal fun runAirOperation(project: Project?, operation: AirOperation) {
    object : Task.Backgroundable(project, RefactAIBundle.message("air.progress"), false) {
        private lateinit var result: AcpSetupResult

        override fun run(indicator: ProgressIndicator) {
            result = AirSetup().perform(operation)
        }

        override fun onSuccess() {
            val conflict = (result as? AcpSetupResult.Done)?.takeIf { isConflict(it) }
            if (operation == AirOperation.ADD && conflict != null) {
                if (confirmReplace(project, null, conflict.file)) runAirOperation(project, AirOperation.REPLACE)
            } else {
                showAirResult(project, operation, result)
            }
        }
    }.queue()
}
