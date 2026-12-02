package com.smallcloud.refactai.status_bar

import com.intellij.ide.ui.UISettings.Companion.setupAntialiasing
import com.intellij.openapi.util.IconLoader
import com.intellij.openapi.wm.impl.status.TextPanel
import com.intellij.ui.scale.JBUIScale
import java.awt.Dimension
import java.awt.Graphics
import java.awt.Graphics2D
import javax.swing.Icon

class StatusBarComponent: TextPanel {
    companion object {
        private val GAP = JBUIScale.scale(3)
    }

    var icon: Icon? = null

    constructor() : super(null) {
        isOpaque = false
    }

    override fun paintComponent(g: Graphics) {
        g as Graphics2D
        setupAntialiasing(g)
        super.paintComponent(g)
        val icon = if (icon == null || isEnabled) icon else IconLoader.getDisabledIcon(icon!!)
        icon?.paintIcon(this, g, getIconX(g), height / 2 - icon.iconHeight / 2)
    }

    override fun getPreferredSize(): Dimension {
        val preferredSize = super.getPreferredSize()
        return if (icon == null) {
            preferredSize
        } else {
            Dimension(preferredSize.width + icon!!.iconWidth + GAP, preferredSize.height)
        }
    }

    override fun getTextX(g: Graphics): Int {
        val x = super.getTextX(g)
        return when {
            icon == null || alignment == RIGHT_ALIGNMENT -> x
            alignment == CENTER_ALIGNMENT -> x + (icon!!.iconWidth + GAP) / 2
            alignment == LEFT_ALIGNMENT -> x + icon!!.iconWidth + GAP
            else -> x
        }
    }

    private fun getIconX(g: Graphics): Int {
        val x = super.getTextX(g)
        return when {
            icon == null || text == null || alignment == LEFT_ALIGNMENT -> x
            alignment == CENTER_ALIGNMENT -> x - (icon!!.iconWidth + GAP) / 2
            alignment == RIGHT_ALIGNMENT -> x - icon!!.iconWidth - GAP
            else -> x
        }
    }

    fun hasIcon(): Boolean = icon != null
}
