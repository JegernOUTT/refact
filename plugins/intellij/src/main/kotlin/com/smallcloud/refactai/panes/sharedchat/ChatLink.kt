package com.smallcloud.refactai.panes.sharedchat

import java.net.URI
import java.net.URISyntaxException
import java.net.URLDecoder

private val CHAT_ID = Regex("[A-Za-z0-9_-]{1,128}")
private val PROJECT_PATH = Regex("/p/([A-Za-z0-9_-]+)/?")

/** A chat the user named by its id or by an address of Refact's web UI. */
internal data class ChatLink(val chatId: String, val projectId: String? = null, val url: URI? = null)

/** Accepts `{id}`, `/p/{project}/?chat={id}` and `#/chat/{id}`, the last two with or without a server. */
internal fun parseChatLink(text: String): ChatLink? {
    val trimmed = text.trim()
    if (CHAT_ID.matches(trimmed)) return ChatLink(trimmed)

    val uri = try {
        URI(trimmed)
    } catch (_: URISyntaxException) {
        return null
    }
    if (uri.isOpaque || uri.rawUserInfo != null) return null
    val isWebAddress = uri.scheme?.lowercase() in setOf("http", "https") && uri.host != null
    if (!isWebAddress && (uri.scheme != null || uri.rawAuthority != null)) return null

    val path = uri.rawPath.orEmpty()
    val projectId = PROJECT_PATH.matchEntire(path)?.groupValues?.get(1)
    if (projectId == null && path != "" && path != "/") return null

    val fragment = uri.fragment.orEmpty()
    if (fragment.isNotEmpty() && !fragment.startsWith("/chat/")) return null
    val named = queryValues(uri.rawQuery, "chat") + listOfNotNull(fragment.removePrefix("/chat/").ifEmpty { null })
    val chatId = named.distinct().singleOrNull()?.takeIf { CHAT_ID.matches(it) } ?: return null
    return ChatLink(chatId, projectId, uri.takeIf { isWebAddress })
}

private fun queryValues(rawQuery: String?, name: String): List<String> =
    rawQuery.orEmpty().split('&')
        .map { it.substringBefore('=') to it.substringAfter('=', "") }
        .filter { (key, _) -> key == name }
        .mapNotNull { (_, value) ->
            try {
                URLDecoder.decode(value, Charsets.UTF_8).trim()
            } catch (_: IllegalArgumentException) {
                null
            }
        }

/** The address of a chat of [projectId] on the server of [base], which is some project's browser address. */
internal fun chatBrowserUrl(base: URI, projectId: String, chatId: String): URI {
    val query = listOfNotNull("chat=$chatId", base.rawQuery?.ifEmpty { null }).joinToString("&")
    return URI("${base.scheme}://${base.rawAuthority}/p/$projectId/?$query")
}
