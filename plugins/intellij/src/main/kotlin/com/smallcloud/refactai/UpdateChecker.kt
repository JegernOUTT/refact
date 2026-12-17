package com.smallcloud.refactai

import com.google.gson.Gson
import com.intellij.notification.Notification
import com.intellij.notification.NotificationAction
import com.intellij.notification.NotificationGroupManager
import com.intellij.notification.NotificationType
import com.intellij.openapi.Disposable
import com.intellij.openapi.application.ApplicationInfo
import com.intellij.openapi.application.ApplicationManager
import com.intellij.openapi.options.ShowSettingsUtil
import com.intellij.util.Urls
import com.intellij.util.concurrency.AppExecutorUtil
import com.intellij.util.io.HttpRequests
import com.intellij.util.text.VersionComparatorUtil
import com.smallcloud.refactai.utils.getLastUsedProject
import java.util.concurrent.Future
import java.util.concurrent.TimeUnit

class UpdateChecker : Disposable {
    private val scheduler = AppExecutorUtil.createBoundedScheduledExecutorService(
        "SMCUpdateCheckerScheduler", 1
    )
    private var task: Future<*>? = null
    private var notification: Notification? = null
    // ApplicationInfoImpl.DEFAULT_PLUGINS_HOST
    private var DEFAULT_PLUGINS_HOST: String = "https://plugins.jetbrains.com"

    init {
        task = scheduler.schedule({
            checkNewVersion()
        }, 1, TimeUnit.MINUTES)
    }

    private fun checkNewVersion() {
        val data = Gson().toJson(
            mapOf(
                "build" to ApplicationInfo.getInstance().build.asString(),
                "pluginXMLIds" to listOf(Resources.pluginId.idString)
            )
        )

        val thisPlugin = getThisPlugin() ?: return

        try {
            val response = HttpRequests
                .post(
                    Urls.newFromEncoded("${DEFAULT_PLUGINS_HOST}/api/search/compatibleUpdates").toExternalForm(),
                    HttpRequests.JSON_CONTENT_TYPE
                )
                .productNameAsUserAgent()
                .throwStatusCodeException(false)
                .connect {
                    it.write(data)
                    it.readString()
                }
            newerCompatibleVersion(response, Resources.pluginId.idString, thisPlugin.version)?.let(::emitUpdate)
        } catch (_: Exception) {
            // do nothing
        }
    }

    private fun emitUpdate(newVersion: String) {
        notification?.apply {
            expire()
            hideBalloon()
        }

        val project = getLastUsedProject()
        val notification = NotificationGroupManager
            .getInstance()
            .getNotificationGroup("Refact AI Notification Group")
            .createNotification(
                Resources.titleStr,
                RefactAIBundle.message("updateChecker.newVersionIsAvailable", newVersion),
                NotificationType.INFORMATION
            )
        notification.icon = Resources.Icons.LOGO_RED_16x16

        notification.addAction(NotificationAction.createSimple(
            RefactAIBundle.message("updateChecker.update")
        ) {
            ShowSettingsUtil.getInstance().showSettingsDialog(
                project,
                "Plugins"
            )
            notification.expire()
        })
        notification.notify(project)
        this.notification = notification
    }


    companion object {
        @JvmStatic
        val instance: UpdateChecker
            get() = ApplicationManager.getApplication().getService(UpdateChecker::class.java)
    }

    override fun dispose() {
        task?.cancel(true)
        scheduler.shutdown()
    }
}

private data class CompatibleUpdate(val pluginXmlId: String? = null, val version: String? = null)

internal fun newerCompatibleVersion(response: String, pluginXmlId: String, currentVersion: String): String? {
    val updates = Gson().fromJson(response, Array<CompatibleUpdate>::class.java) ?: return null
    val version = updates.firstOrNull { it.pluginXmlId == pluginXmlId }?.version ?: return null
    return version.takeIf { VersionComparatorUtil.compare(it, currentVersion) > 0 }
}
