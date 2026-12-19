package com.smallcloud.refactai.utils

import org.junit.Assert.assertEquals
import org.junit.Test
import java.awt.event.HierarchyEvent
import javax.swing.JPanel

class OSRRendererTest {
    private class Host : JPanel() {
        var shown = false

        override fun isShowing() = shown

        fun hierarchyChanged(showing: Boolean, flags: Long = HierarchyEvent.SHOWING_CHANGED.toLong()) {
            shown = showing
            dispatchEvent(HierarchyEvent(this, HierarchyEvent.HIERARCHY_CHANGED, this, parent, flags))
        }
    }

    @Test
    fun throttlesFrameRateWhileHiddenAndRestoresTargetWhenShown() {
        val rates = mutableListOf<Int>()
        val host = Host()
        OSRRenderer(targetFps = 120) { rates += it }.attach(host)

        host.hierarchyChanged(showing = true)
        host.hierarchyChanged(showing = false)
        host.hierarchyChanged(showing = true)

        assertEquals(listOf(HIDDEN_OSR_FPS, 120, HIDDEN_OSR_FPS, 120), rates)
    }

    @Test
    fun capsVisibleFrameRateAtSixtyWithoutGoingBelowHidden() {
        assertEquals(60, visibleOsrFps(120))
        assertEquals(60, visibleOsrFps(60))
        assertEquals(30, visibleOsrFps(30))
        assertEquals(HIDDEN_OSR_FPS, visibleOsrFps(0))
    }

    @Test
    fun ignoresRepeatedAndUnrelatedChangesAndStopsAfterCleanup() {
        val rates = mutableListOf<Int>()
        val host = Host().apply { shown = true }
        val renderer = OSRRenderer(targetFps = 30) { rates += it }
        renderer.attach(host)

        host.hierarchyChanged(showing = true)
        host.hierarchyChanged(showing = false, flags = HierarchyEvent.PARENT_CHANGED.toLong())
        renderer.cleanup()
        host.hierarchyChanged(showing = false)

        assertEquals(listOf(30), rates)
    }
}
