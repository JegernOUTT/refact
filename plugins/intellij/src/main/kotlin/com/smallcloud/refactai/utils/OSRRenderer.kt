package com.smallcloud.refactai.utils

import com.intellij.openapi.diagnostic.Logger
import java.awt.event.ComponentAdapter
import java.awt.event.ComponentEvent
import java.awt.event.HierarchyEvent
import java.awt.event.HierarchyListener
import javax.swing.JComponent

const val HIDDEN_OSR_FPS = 1
const val MAX_VISIBLE_OSR_FPS = 60

fun visibleOsrFps(configured: Int): Int = configured.coerceIn(HIDDEN_OSR_FPS, MAX_VISIBLE_OSR_FPS)

/**
 * OSR (Off-Screen Rendering) utilities for Linux systems.
 * Since JBCef handles OSR internally when setOffScreenRendering(true) is called,
 * this class provides additional optimizations and monitoring.
 */
class OSRRenderer(
    private val targetFps: Int = 30,
    private val setFrameRate: (Int) -> Unit = {},
) {
    private val logger = Logger.getInstance(OSRRenderer::class.java)
    private val frameInterval = 1000L / targetFps
    private var lastOptimizationTime = 0L
    private var hostComponent: JComponent? = null
    private var componentListener: ComponentAdapter? = null
    private var hierarchyListener: HierarchyListener? = null
    private var appliedFps = 0

    fun attach(host: JComponent) {
        this.hostComponent = host
        logger.info("OSR optimizations attached (target ${targetFps}fps)")

        componentListener = object : ComponentAdapter() {
            override fun componentResized(e: ComponentEvent) {
                optimizeForResize()
            }
        }
        host.addComponentListener(componentListener)

        hierarchyListener = HierarchyListener { event ->
            if (event.changeFlags and HierarchyEvent.SHOWING_CHANGED.toLong() != 0L) {
                applyFrameRate()
            }
        }
        host.addHierarchyListener(hierarchyListener)
        applyFrameRate()
    }

    private fun applyFrameRate() {
        val host = hostComponent ?: return
        val fps = if (host.isShowing) targetFps else HIDDEN_OSR_FPS
        if (fps == appliedFps) return
        appliedFps = fps
        setFrameRate(fps)
    }

    private fun optimizeForResize() {
        val host = hostComponent ?: return
        val currentTime = System.currentTimeMillis()
        if (currentTime - lastOptimizationTime < frameInterval) {
            return
        }
        lastOptimizationTime = currentTime
        logger.debug("OSR resize optimization applied: ${host.width}x${host.height}")
        host.repaint()
    }

    fun cleanup() {
        logger.info("Cleaning up OSR renderer optimizations")

        componentListener?.let { listener ->
            hostComponent?.removeComponentListener(listener)
        }
        hierarchyListener?.let { listener ->
            hostComponent?.removeHierarchyListener(listener)
        }
        componentListener = null
        hierarchyListener = null
        hostComponent = null
        lastOptimizationTime = 0L
        appliedFps = 0

        logger.info("OSR renderer cleanup completed")
    }
}
