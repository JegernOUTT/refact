package com.smallcloud.refactai

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class UpdateCheckerTest {
    private val response = """[{"id":1163919,"pluginId":20647,"version":"8.10.0","pluginXmlId":"com.smallcloud.codify"},""" +
        """{"id":7,"pluginId":7,"version":"99.0.0","pluginXmlId":"other.plugin"}]"""

    @Test
    fun selectsOurPluginByXmlIdAndComparesVersionsNumerically() {
        assertEquals("8.10.0", newerCompatibleVersion(response, "com.smallcloud.codify", "8.9.0"))
    }

    @Test
    fun ignoresEqualOrOlderVersionsAndOtherPlugins() {
        assertNull(newerCompatibleVersion(response, "com.smallcloud.codify", "8.10.0"))
        assertNull(newerCompatibleVersion(response, "com.smallcloud.codify", "8.11.0"))
        assertNull(newerCompatibleVersion(response, "missing.plugin", "1.0.0"))
        assertNull(newerCompatibleVersion("[]", "com.smallcloud.codify", "8.9.0"))
    }
}
