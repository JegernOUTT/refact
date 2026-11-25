package com.smallcloud.refactai.panes.sharedchat

import com.intellij.testFramework.LightPlatform4TestCase
import com.smallcloud.refactai.eventbus.Harness
import com.smallcloud.refactai.eventbus.ViewRelay
import com.smallcloud.refactai.eventbus.json
import com.smallcloud.refactai.panes.sharedchat.browser.ChatBusPageBridge
import com.smallcloud.refactai.panes.sharedchat.browser.ChatStartupMode
import com.smallcloud.refactai.panes.sharedchat.browser.buildChatBridgeScript
import com.smallcloud.refactai.panes.sharedchat.browser.buildBusDocumentScript
import com.smallcloud.refactai.panes.sharedchat.browser.canonicalizeDaemonGuiUrl
import com.smallcloud.refactai.panes.sharedchat.browser.daemonRelayBootstrapProject
import com.smallcloud.refactai.panes.sharedchat.browser.daemonRelayNavigationUrl
import com.smallcloud.refactai.panes.sharedchat.browser.isDaemonGuiUrl
import com.smallcloud.refactai.panes.sharedchat.browser.selectChatStartupMode
import com.smallcloud.refactai.panes.sharedchat.browser.shouldNavigateToDaemonGui
import org.junit.Test
import org.junit.Assert
import org.mozilla.javascript.Context
import org.mozilla.javascript.Scriptable

/** Tests daemon URL validation and navigation policy used by ChatWebView. */
class ChatWebViewTest: LightPlatform4TestCase() {

    @Test
    fun acceptsLoopbackProjectScopedUrls() {
        Assert.assertEquals(
            "http://127.0.0.1:8488/p/project-123/",
            canonicalizeDaemonGuiUrl("http://127.0.0.1:8488/p/project-123/")
        )
        Assert.assertEquals(
            "http://127.0.0.1:8488/p/project-123/",
            canonicalizeDaemonGuiUrl("http://127.0.0.1:8488/p/project-123")
        )
        Assert.assertEquals(
            "http://localhost:8488/p/abc/?daemon_token=xyz",
            canonicalizeDaemonGuiUrl("http://localhost:8488/p/abc/?daemon_token=xyz")
        )
        Assert.assertEquals(
            "https://127.0.0.1:1234/p/id/",
            canonicalizeDaemonGuiUrl("https://127.0.0.1:1234/p/id")
        )
        Assert.assertTrue(isDaemonGuiUrl("http://127.0.0.1:8488/p/project-123/"))
    }

    @Test
    fun rejectsNonLoopbackOrMalformedUrls() {
        val rejected = listOf(
            null,
            "",
            "   ",
            "http://refactai/index.html",
            "http://192.168.1.10:8488/p/project-123/",
            "http://example.com:8488/p/project-123/",
            "ftp://127.0.0.1:8488/p/project-123/",
            "http://127.0.0.1/p/project-123/",
            "http://127.0.0.1:0/p/project-123/",
            "http://127.0.0.1:8488/",
            "http://127.0.0.1:8488/p/",
            "http://127.0.0.1:8488/x/project-123/",
            "http://127.0.0.1:8488/p/project-123/v1/",
            "http://user@127.0.0.1:8488/p/project-123/",
            "http://127.0.0.1:8488/p/project-123/#fragment",
            "not a url"
        )
        rejected.forEach { url ->
            Assert.assertNull("Should reject: $url", canonicalizeDaemonGuiUrl(url))
            Assert.assertFalse("Should not be daemon gui: $url", isDaemonGuiUrl(url))
        }
    }

    @Test
    fun selectsStartupModeFromUrl() {
        Assert.assertEquals(
            ChatStartupMode.DAEMON_GUI,
            selectChatStartupMode("http://127.0.0.1:8488/p/project-123/")
        )
        Assert.assertEquals(
            ChatStartupMode.DAEMON_GUI,
            selectChatStartupMode("http://127.0.0.1:8488/p/project-123/#/settings/privacy")
        )
        Assert.assertEquals(ChatStartupMode.BOOTSTRAP, selectChatStartupMode(null))
        Assert.assertEquals(ChatStartupMode.BOOTSTRAP, selectChatStartupMode("http://refactai/index.html"))
        Assert.assertEquals(ChatStartupMode.BOOTSTRAP, selectChatStartupMode("http://example.com/p/x/"))
    }

    @Test
    fun avoidsReloadWhenAlreadyAtCanonicalUrl() {
        Assert.assertFalse(
            shouldNavigateToDaemonGui(
                "http://127.0.0.1:8488/p/project-123/",
                "http://127.0.0.1:8488/p/project-123/?daemon_token=rotated"
            )
        )
        Assert.assertFalse(
            shouldNavigateToDaemonGui(
                "http://127.0.0.1:8488/p/project-123/#/settings/privacy",
                "http://127.0.0.1:8488/p/project-123/?daemon_token=rotated"
            )
        )
        Assert.assertFalse(
            shouldNavigateToDaemonGui(
                "http://refactai/index.html",
                "http://127.0.0.1:8488/p/project-123/#/settings/privacy"
            )
        )
        Assert.assertTrue(
            shouldNavigateToDaemonGui(
                "http://refactai/index.html",
                "http://127.0.0.1:8488/p/project-123/"
            )
        )
        Assert.assertTrue(
            shouldNavigateToDaemonGui(
                "http://127.0.0.1:8488/p/old/",
                "http://127.0.0.1:8488/p/new/"
            )
        )
        Assert.assertFalse(
            shouldNavigateToDaemonGui(
                "http://127.0.0.1:8488/p/project-123/",
                "http://refactai/index.html"
            )
        )
    }
}

class ChatWebViewBusBridgeTest {
    @Test
    fun bootstrapIdentifiesOnlyTheCurrentApprovedMainDocumentAndDoesNotAcceptCommands() {
        val scope = "http://127.0.0.1:8488/p/project-fixture/"
        Assert.assertEquals("$scope?daemon_token=fixture&refact_ide_bus=1", daemonRelayNavigationUrl("$scope?daemon_token=fixture"))
        val embedded = daemonRelayNavigationUrl(scope)
        Assert.assertEquals("$scope?refact_ide_bus=1", embedded)
        Assert.assertEquals("project-fixture", daemonRelayBootstrapProject(true, embedded, scope, "project"))
        Assert.assertNull(daemonRelayBootstrapProject(false, embedded, scope, "project"))
        Assert.assertNull(daemonRelayBootstrapProject(true, embedded, null, "project"))
        Assert.assertNull(daemonRelayBootstrapProject(true, embedded, scope.replace("project-fixture", "replacement"), "project"))
        Assert.assertNull(daemonRelayBootstrapProject(true, embedded.replace(":8488", ":8489"), scope, "project"))
        Assert.assertNull(daemonRelayBootstrapProject(true, embedded.replace("127.0.0.1", "localhost"), scope, "project"))
        Assert.assertNull(daemonRelayBootstrapProject(true, embedded.replace("http:", "https:"), scope, "project"))
        Assert.assertNull(daemonRelayBootstrapProject(true, embedded.replace("project-fixture/", "project-fixture"), scope, "project"))
        Assert.assertNull(daemonRelayBootstrapProject(true, embedded, scope, "{\"type\":\"ide/openFile\"}"))
        Assert.assertNull(daemonRelayBootstrapProject(true, embedded, scope, "{\"type\":\"eventBus/control\"}"))
    }

    @Test
    fun bootstrapUsesTheApprovedMainDocumentWithoutAnyQueryMarker() {
        val scope = "http://127.0.0.1:8488/p/project-fixture/"
        val reloaded = "$scope#/settings/privacy"
        Assert.assertEquals("project-fixture", daemonRelayBootstrapProject(true, reloaded, scope, "project"))
        Assert.assertNull(daemonRelayBootstrapProject(true, reloaded, null, "project"))
        Assert.assertNull(daemonRelayBootstrapProject(false, reloaded, scope, "project"))
        Assert.assertNull(daemonRelayBootstrapProject(true, reloaded, scope.replace(":8488", ":8489"), "project"))
        Assert.assertNull(daemonRelayBootstrapProject(true, reloaded, scope, "{\"type\":\"ide/openFile\"}"))
    }

    @Test
    fun dedicatedMainDocumentChannelKeepsOrdinaryMessagesAndFencesReplacement() = withJavaScript { js ->
        val engine = Harness()
        val physical = engine.connect()
        val bridge = ChatBusPageBridge { post -> ViewRelay(engine.owner, post) }
        try {
            val pageA = ScriptPage(js, requireNotNull(bridge.navigate("main")))
            Assert.assertTrue(bridge.handleQuery("main", 1, pageA.query(0), true, pageA::deliver))
            val pendingA = pageA.message("window.refactIntellijEventBusV1.send({type:'eventBus/ready',openId:1})")
            Assert.assertTrue(bridge.handleQuery("main", 2, pendingA, false, pageA::deliver))
            Assert.assertEquals("eventBus/opened,eventBus/frame", pageA.eval("received.map(function(x) { return x.type; }).join(',')"))
            Assert.assertEquals("hello", pageA.eval("received[1].payload.type"))

            val pageB = ScriptPage(js, requireNotNull(bridge.navigate("main")))
            Assert.assertFalse(bridge.handleQuery("sibling", 3, pageB.query(0), true, pageB::deliver))
            Assert.assertTrue(bridge.handleQuery("main", 3, pageB.query(0), true, pageB::deliver))
            Assert.assertFalse(bridge.handleQuery("main", 4, pendingA, false, pageB::deliver))
            Assert.assertEquals(0, (pageB.eval("received.length") as Number).toInt())
            val readyB = pageB.message("window.refactIntellijEventBusV1.send({type:'eventBus/ready',openId:1})")
            Assert.assertTrue(bridge.handleQuery("main", 5, readyB, false, pageB::deliver))
            bridge.cancelQuery(1)
            pageB.eval("window.postMessage({type:'eventBus/frame',payload:{type:'hello'}})")
            Assert.assertEquals("only the native callback delivers frames", 2, (pageB.eval("received.length") as Number).toInt())
            val ordinary = pageB.eval("window.postMessage({type:'other/message',payload:'unchanged'}); messages[0]")
            Assert.assertEquals("unchanged", json(Context.toString(ordinary)).get("payload").asString)

            val control = pageB.message("""window.refactIntellijEventBusV1.send(Object.assign({}, received[0], {
                type:'eventBus/control', connectionId:'${physical.connectionId}', payload:{request_id:1,
                replace:[{topic:'workspace.indexing',scope:{kind:'project',project_id:'project-fixture'}}]}}))""")
            Assert.assertTrue(bridge.handleQuery("main", 6, control, false, pageB::deliver))
            Assert.assertEquals(1, engine.transport.controls.size)
            Assert.assertEquals("subscription_ack", pageB.eval("received[2].payload.type"))
            bridge.cancelQuery(3)
            Assert.assertEquals("only the owned port was detached", 2, engine.transport.controls.size)
            Assert.assertEquals(1, engine.transport.streams.size)
        } finally {
            bridge.dispose()
            engine.owner.dispose()
        }
    }

    private fun withJavaScript(block: (Context) -> Unit) {
        val js = Context.enter()
        try {
            js.languageVersion = Context.VERSION_ES6
            block(js)
        } finally {
            Context.exit()
        }
    }

    private class ScriptPage(private val js: Context, generation: Long) {
        private val scope: Scriptable = js.initStandardObjects()

        init {
            eval("""
                var messages = [], queries = [], received = [], captures = [], bridgeReady = false;
                function Event(type) { this.type = type; }
                var window = {
                    busQuery: function(query) { queries.push(query); },
                    dispatchEvent: function(event) {
                        if (event.type === 'refact:intellij-bridge-ready') {
                            bridgeReady = typeof window.postIntellijMessage === 'function' && !!window.refactIntellijEventBusV1;
                        }
                    },
                    addEventListener: function(type, listener) { captures.push(listener); },
                    postMessage: function(data) {
                        captures.forEach(function(listener) { listener({data: data, source: window}); });
                    }
                };
                window.top = window;
            """.trimIndent())
            eval(buildBusDocumentScript(generation, "busQuery"))
            eval(buildChatBridgeScript({ "messages.push($it)" }, { "void($it)" }))
            Assert.assertEquals("bridge is usable before it announces readiness", true, eval("bridgeReady"))
            eval("window.refactIntellijEventBusV1.subscribe(function(data) { received.push(data); });")
        }

        fun eval(script: String): Any? = js.evaluateString(scope, script, "chat-bridge-test", 1, null)
        fun query(index: Int): String = Context.toString(eval("queries[$index].request"))
        fun message(script: String): String {
            eval(script)
            return Context.toString(eval("queries[queries.length - 1].request"))
        }
        fun deliver(raw: String) { eval("queries[0].onSuccess(${com.google.gson.Gson().toJson(raw)});") }
    }
}
