package com.smallcloud.refactai.panes.sharedchat

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test
import java.net.URI

class ChatLinkTest {
    private val id = "4c1f8a52-77d0-4f7e-9d2a-0b1c2d3e4f50"

    @Test
    fun acceptsIdsAndWebAddresses() {
        assertEquals(ChatLink(id), parseChatLink("  $id\n"))
        assertEquals(ChatLink(id, "proj1"), parseChatLink("/p/proj1/?chat=$id"))
        assertEquals(ChatLink(id, "proj1"), parseChatLink("/p/proj1#/chat/$id"))
        assertEquals(ChatLink(id), parseChatLink("#/chat/$id"))
        for (link in listOf(
            "http://127.0.0.1:8488/p/proj1/?chat=$id",
            "https://refact.example/p/proj1/#/chat/$id",
            "http://127.0.0.1:8488/p/proj1/?daemon_token=t&chat=%20$id#/chat/$id",
        )) {
            assertEquals(link, ChatLink(id, "proj1", URI(link)), parseChatLink(link))
        }
    }

    @Test
    fun rejectsEverythingElse() {
        for (text in listOf(
            "",
            "two words",
            "a".repeat(129),
            "../$id",
            "/p/proj1/",
            "/p/proj1/?chat=",
            "/p/proj1/?chat=a/b",
            "/p/proj1/?chat=a#/chat/b",
            "/p/proj1/?chat=a&chat=b",
            "/p/proj1/v1/chats?chat=$id",
            "/p/proj1/?chat=$id#/task/1",
            "#/chat/$id/extra",
            "//evil.example/p/proj1/?chat=$id",
            "file:///p/proj1/?chat=$id",
            "javascript:alert(1)",
            "http:///p/proj1/?chat=$id",
            "http://user:secret@127.0.0.1/p/proj1/?chat=$id",
            "http://127.0.0.1:8488/%zz?chat=$id",
        )) {
            assertNull(text, parseChatLink(text))
        }
    }

    @Test
    fun picksTheOpenProjectTheLinkNames() {
        val ids = mapOf("current" to "p1", "other" to "p2", "starting" to null)
        fun choose(projectId: String?) = linkedProject(ChatLink(id, projectId), "current", ids.keys.toList(), ids::get)

        assertEquals("current", choose(null))
        assertEquals("current", choose("p1"))
        assertEquals("other", choose("p2"))
        assertNull(choose("p3"))
    }

    @Test
    fun browserAddressPointsToTheChatsOwnProject() {
        assertEquals(
            URI("http://127.0.0.1:8488/p/p2/?chat=$id&daemon_token=a%26b"),
            chatBrowserUrl(URI("http://127.0.0.1:8488/p/p1/?daemon_token=a%26b"), "p2", id),
        )
        assertEquals(URI("http://[::1]:8488/p/p2/?chat=$id"), chatBrowserUrl(URI("http://[::1]:8488/p/p1/"), "p2", id))
    }
}
