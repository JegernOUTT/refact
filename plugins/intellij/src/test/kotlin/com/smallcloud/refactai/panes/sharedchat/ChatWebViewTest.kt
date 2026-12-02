package com.smallcloud.refactai.panes.sharedchat

import com.intellij.testFramework.LightPlatform4TestCase
import com.google.gson.JsonObject
import com.smallcloud.refactai.eventbus.Harness
import com.smallcloud.refactai.eventbus.busRecord
import com.smallcloud.refactai.eventbus.ViewRelay
import com.smallcloud.refactai.eventbus.json
import com.smallcloud.refactai.panes.sharedchat.browser.BusQueryOutcome
import com.smallcloud.refactai.panes.sharedchat.browser.ChatBusPageBridge
import com.smallcloud.refactai.panes.sharedchat.browser.ChatStartupMode
import com.smallcloud.refactai.panes.sharedchat.browser.buildChatBridgeScript
import com.smallcloud.refactai.panes.sharedchat.browser.buildBusDocumentScript
import com.smallcloud.refactai.panes.sharedchat.browser.completeBusQuery
import com.smallcloud.refactai.panes.sharedchat.browser.canonicalizeDaemonGuiUrl
import com.smallcloud.refactai.panes.sharedchat.browser.daemonRelayBootstrapProject
import com.smallcloud.refactai.panes.sharedchat.browser.daemonRelayNavigationUrl
import com.smallcloud.refactai.panes.sharedchat.browser.isDaemonGuiUrl
import com.smallcloud.refactai.panes.sharedchat.browser.selectChatStartupMode
import com.smallcloud.refactai.panes.sharedchat.browser.shouldNavigateToDaemonGui
import com.smallcloud.refactai.panes.sharedchat.browser.shouldRetryAbortedDaemonGui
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
    fun relayDeliversEveryFrameThroughOneShotListensAndFencesReplacement() = withJavaScript { js ->
        val engine = Harness()
        val physical = engine.connect()
        val bridge = ChatBusPageBridge({ post -> ViewRelay(engine.owner, post) })
        try {
            val pageA = ScriptPage(js, bridge, "main", requireNotNull(bridge.navigate("main")))
            Assert.assertEquals(listOf(BusQueryOutcome.PENDING), pageA.outcomes)
            Assert.assertEquals(BusQueryOutcome.ACKNOWLEDGED, pageA.send("{type:'eventBus/ready',openId:1}"))
            Assert.assertEquals("eventBus/opened,eventBus/frame", pageA.eval("received.map(function(x) { return x.type; }).join(',')"))
            Assert.assertEquals("hello", pageA.eval("received[1].payload.type"))
            Assert.assertEquals("one listen stays armed after every batch", 1, pageA.pendingListens())
            val staleReady = pageA.request("window.refactIntellijEventBusV1.send({type:'eventBus/ready',openId:2})")

            val pageB = ScriptPage(js, bridge, "main", requireNotNull(bridge.navigate("main")))
            Assert.assertEquals(BusQueryOutcome.REJECTED, bridge.handleQuery("sibling", 900, pageB.request("window.refactIntellijEventBusV1.send({type:'eventBus/ready',openId:9})"), pageB.document, { true }) {})
            Assert.assertEquals(BusQueryOutcome.REJECTED, bridge.handleQuery("main", 901, staleReady, pageA.document, { true }) {})
            Assert.assertEquals(0, (pageB.eval("received.length") as Number).toInt())
            Assert.assertEquals(BusQueryOutcome.ACKNOWLEDGED, pageB.send("{type:'eventBus/ready',openId:1}"))
            Assert.assertEquals("eventBus/opened,eventBus/frame", pageB.eval("received.map(function(x) { return x.type; }).join(',')"))
            bridge.cancelQuery(pageA.lastListenId())
            pageB.eval("window.postMessage({type:'eventBus/frame',payload:{type:'hello'}})")
            Assert.assertEquals("only the native callback delivers frames", 2, (pageB.eval("received.length") as Number).toInt())
            val ordinary = pageB.eval("window.postMessage({type:'other/message',payload:'unchanged'}); messages[0]")
            Assert.assertEquals("unchanged", json(Context.toString(ordinary)).get("payload").asString)

            Assert.assertEquals(BusQueryOutcome.ACKNOWLEDGED, pageB.send("""Object.assign({}, received[0], {
                type:'eventBus/control', connectionId:'${physical.connectionId}', payload:{request_id:1,
                replace:[{topic:'workspace.indexing',scope:{kind:'project',project_id:'project-fixture'}}]}})"""))
            Assert.assertEquals(1, engine.transport.controls.size)
            Assert.assertEquals("subscription_ack", pageB.eval("received[2].payload.type"))
            bridge.cancelQuery(pageB.lastListenId())
            Assert.assertEquals("only the owned port was detached", 2, engine.transport.controls.size)
            Assert.assertEquals(1, engine.transport.streams.size)
        } finally {
            bridge.dispose()
            engine.owner.dispose()
        }
    }

    @Test
    fun listenSurvivesADetachedWorkerAndOnlyAttachmentNoticesCrossIt() = withJavaScript { js ->
        val engine = Harness()
        engine.connect()
        var approved = true
        val bridge = ChatBusPageBridge({ post -> ViewRelay(engine.owner, post) })
        try {
            val page = ScriptPage(js, bridge, "main", requireNotNull(bridge.navigate("main"))) { approved }
            Assert.assertEquals(BusQueryOutcome.ACKNOWLEDGED, page.send("{type:'eventBus/ready',openId:1}"))
            Assert.assertEquals(2, (page.eval("received.length") as Number).toInt())

            approved = false
            engine.owner.detach()
            Assert.assertEquals("eventBus/attachment", page.eval("received[received.length - 1].type"))
            Assert.assertEquals("the listen chain stays armed while the worker restarts", 1, page.pendingListens())
            Assert.assertEquals(BusQueryOutcome.REJECTED, page.send("{type:'eventBus/ready',openId:2}"))

            approved = true
            engine.owner.attach(engine.endpoint)
            engine.transport.hello(engine.transport.streams.last(), projectId = "second")
            Assert.assertEquals(BusQueryOutcome.ACKNOWLEDGED, page.send("{type:'eventBus/ready',openId:3}"))
            Assert.assertEquals("hello", page.eval("received[received.length - 1].payload.type"))
            Assert.assertEquals("eventBus/opened", page.eval("received[received.length - 2].type"))

            val foreign = ScriptPage(js, bridge, "main", requireNotNull(bridge.navigate("main")), "https://example.invalid/") { false }
            Assert.assertEquals("an unapproved document never starts listening", listOf(BusQueryOutcome.REJECTED), foreign.outcomes)
        } finally {
            bridge.dispose()
            engine.owner.dispose()
        }
    }

    @Test
    fun aPageThatStopsDrainingIsDroppedInsteadOfBufferedForever() = withJavaScript { js ->
        val engine = Harness()
        val physical = engine.connect()
        val bridge = ChatBusPageBridge({ post -> ViewRelay(engine.owner, post) }, outboxLimitChars = 4096)
        try {
            val page = ScriptPage(js, bridge, "main", requireNotNull(bridge.navigate("main")), autoPump = false)
            Assert.assertEquals(listOf(BusQueryOutcome.PENDING), page.pump())
            Assert.assertEquals(BusQueryOutcome.ACKNOWLEDGED, page.send("{type:'eventBus/ready',openId:1}"))
            Assert.assertEquals("eventBus/opened,eventBus/frame", page.eval("received.map(function(x) { return x.type; }).join(',')"))

            repeat(100) { physical.stream.push(busRecord("heartbeat", JsonObject())) }
            Assert.assertEquals("the armed listen took only the first heartbeat", 3, (page.eval("received.length") as Number).toInt())
            Assert.assertEquals(listOf(BusQueryOutcome.PENDING), page.pump())
            Assert.assertEquals("the overflowed session was dropped, not replayed", 3, (page.eval("received.length") as Number).toInt())

            Assert.assertEquals(BusQueryOutcome.ACKNOWLEDGED, page.send("{type:'eventBus/ready',openId:2}"))
            Assert.assertEquals("eventBus/opened", page.eval("received[received.length - 2].type"))
            Assert.assertEquals("hello", page.eval("received[received.length - 1].payload.type"))
        } finally {
            bridge.dispose()
            engine.owner.dispose()
        }
    }

    @Test
    fun anUnapprovedDocumentReceivesOnlyAttachmentNoticesWhileItsSessionIsAlive() = withJavaScript { js ->
        val engine = Harness()
        val physical = engine.connect()
        var approved = true
        val bridge = ChatBusPageBridge({ post -> ViewRelay(engine.owner, post) })
        try {
            val page = ScriptPage(js, bridge, "main", requireNotNull(bridge.navigate("main"))) { approved }
            Assert.assertEquals(BusQueryOutcome.ACKNOWLEDGED, page.send("{type:'eventBus/ready',openId:1}"))
            Assert.assertEquals(listOf("eventBus/opened", "eventBus/frame"), page.receivedTypes())

            approved = false
            repeat(3) { physical.stream.push(busRecord("heartbeat", JsonObject())) }
            repeat(3) { page.pump() }
            Assert.assertEquals("live frames are withheld from an unapproved document", 2, page.receivedTypes().size)

            engine.owner.detach()
            repeat(3) { page.pump() }
            Assert.assertEquals(listOf("eventBus/opened", "eventBus/frame", "eventBus/attachment"), page.receivedTypes())
        } finally {
            bridge.dispose()
            engine.owner.dispose()
        }
    }

    @Test
    fun aRouteChangeDoesNotEndTheListenChainOfADetachedDocument() = withJavaScript { js ->
        val engine = Harness()
        engine.connect()
        var approved = true
        val bridge = ChatBusPageBridge({ post -> ViewRelay(engine.owner, post) })
        try {
            val project = "http://127.0.0.1:8488/p/project-fixture/"
            val page = ScriptPage(js, bridge, "main", requireNotNull(bridge.navigate("main")), "$project?refact_ide_bus=1") { approved }
            Assert.assertEquals(BusQueryOutcome.ACKNOWLEDGED, page.send("{type:'eventBus/ready',openId:1}"))

            page.document = "$project#/settings/privacy"
            approved = false
            engine.owner.detach()
            Assert.assertEquals("eventBus/attachment", page.receivedTypes().last())
            Assert.assertEquals("the same document keeps listening after a route change", listOf(BusQueryOutcome.PENDING), page.pump())

            approved = true
            engine.owner.attach(engine.endpoint)
            engine.transport.hello(engine.transport.streams.last(), projectId = "second")
            Assert.assertEquals(BusQueryOutcome.ACKNOWLEDGED, page.send("{type:'eventBus/ready',openId:2}"))
            Assert.assertEquals("hello", page.eval("received[received.length - 1].payload.type"))

            page.document = "http://127.0.0.1:8488/p/other-project/"
            approved = false
            engine.owner.detach()
            Assert.assertEquals("another document is not trusted", listOf(BusQueryOutcome.REJECTED), page.pump())
        } finally {
            bridge.dispose()
            engine.owner.dispose()
        }
    }

    @Test
    fun aDocumentReloadedWhileTheWorkerIsDetachedResumesOnTheNextAttachment() = withJavaScript { js ->
        val engine = Harness()
        engine.connect()
        var approved = true
        val bridge = ChatBusPageBridge({ post -> ViewRelay(engine.owner, post) })
        try {
            val document = "http://127.0.0.1:8488/p/project-fixture/?refact_ide_bus=1"
            val first = ScriptPage(js, bridge, "main", requireNotNull(bridge.navigate("main")), document) { approved }
            Assert.assertEquals(BusQueryOutcome.ACKNOWLEDGED, first.send("{type:'eventBus/ready',openId:1}"))
            approved = false
            engine.owner.detach()

            val reloaded = ScriptPage(js, bridge, "main", requireNotNull(bridge.navigate("main")), document) { approved }
            Assert.assertEquals(listOf(BusQueryOutcome.PENDING), reloaded.outcomes)
            Assert.assertEquals(BusQueryOutcome.REJECTED, reloaded.send("{type:'eventBus/ready',openId:1}", pump = false))

            approved = true
            engine.owner.attach(engine.endpoint)
            engine.transport.hello(engine.transport.streams.last(), projectId = "second")
            reloaded.pump()
            Assert.assertEquals(BusQueryOutcome.ACKNOWLEDGED, reloaded.send("{type:'eventBus/ready',openId:2}"))
            Assert.assertEquals("hello", reloaded.eval("received[received.length - 1].payload.type"))

            val foreign = ScriptPage(js, bridge, "main", requireNotNull(bridge.navigate("main")), "https://example.invalid/") { false }
            Assert.assertEquals(listOf(BusQueryOutcome.REJECTED), foreign.outcomes)
        } finally {
            bridge.dispose()
            engine.owner.dispose()
        }
    }

    @Test
    fun aRejectedListenRetriesWithCappedBackoffAndASendRearmsIt() = withJavaScript { js ->
        val engine = Harness()
        engine.connect()
        var approved = false
        val bridge = ChatBusPageBridge({ post -> ViewRelay(engine.owner, post) })
        try {
            val page = ScriptPage(js, bridge, "main", requireNotNull(bridge.navigate("main")), "http://127.0.0.1:8488/p/project-fixture/") { approved }
            Assert.assertEquals(listOf(BusQueryOutcome.REJECTED), page.outcomes)
            Assert.assertEquals(listOf(250), page.fireTimers())
            Assert.assertEquals(listOf(500), page.fireTimers())
            Assert.assertEquals(listOf(BusQueryOutcome.REJECTED, BusQueryOutcome.REJECTED, BusQueryOutcome.REJECTED), page.outcomes)
            repeat(5) { page.fireTimers() }
            Assert.assertEquals("the retry delay is capped", listOf(5000), page.fireTimers())

            approved = true
            Assert.assertEquals(BusQueryOutcome.ACKNOWLEDGED, page.send("{type:'eventBus/ready',openId:1}"))
            Assert.assertEquals(listOf("eventBus/opened", "eventBus/frame"), page.receivedTypes())
            Assert.assertEquals(1, page.pendingListens())
            Assert.assertEquals(listOf(5000), page.fireTimers())
            Assert.assertEquals("a stale retry does not start a second listen chain", 1, page.pendingListens())
            Assert.assertTrue(page.fireTimers().isEmpty())
        } finally {
            bridge.dispose()
            engine.owner.dispose()
        }
    }

    @Test
    fun onlyATrustedDaemonDocumentCanBootstrapWhileTheWorkerIsDetached() {
        val scope = "http://127.0.0.1:8488/p/project-fixture/"
        val embedded = daemonRelayNavigationUrl(scope)
        Assert.assertEquals("project-fixture", daemonRelayBootstrapProject(true, embedded, null, "project", trusted = true))
        Assert.assertEquals("project-fixture", daemonRelayBootstrapProject(true, "$scope#/daemon", null, "project", trusted = true))
        Assert.assertNull(daemonRelayBootstrapProject(true, embedded, null, "project"))
        Assert.assertNull(daemonRelayBootstrapProject(false, embedded, null, "project", trusted = true))
        Assert.assertNull(daemonRelayBootstrapProject(true, embedded, null, "{\"type\":\"eventBus/control\"}", trusted = true))
        Assert.assertNull(daemonRelayBootstrapProject(true, "http://refactai/index.html", null, "project", trusted = true))
        Assert.assertNull(daemonRelayBootstrapProject(true, "http://example.invalid/p/project-fixture/", null, "project", trusted = true))
    }

    @Test
    fun aDocumentTheIdeNavigatedToMayListenBeforeItsFirstApproval() = withJavaScript { js ->
        val engine = Harness()
        engine.connect()
        var approved = false
        val bridge = ChatBusPageBridge({ post -> ViewRelay(engine.owner, post) })
        try {
            val scope = "http://127.0.0.1:8488/p/project-fixture/"
            Assert.assertFalse(bridge.isTrusted(scope))
            bridge.trust(scope)
            Assert.assertTrue(bridge.isTrusted("$scope?refact_ide_bus=1#/settings"))
            Assert.assertFalse(bridge.isTrusted("http://127.0.0.1:8488/p/other-project/"))
            Assert.assertFalse(bridge.isTrusted("http://127.0.0.1:8489/p/project-fixture/"))

            val page = ScriptPage(js, bridge, "main", requireNotNull(bridge.navigate("main")), daemonRelayNavigationUrl(scope)) { approved }
            Assert.assertEquals(listOf(BusQueryOutcome.PENDING), page.outcomes)
            Assert.assertEquals(BusQueryOutcome.REJECTED, page.send("{type:'eventBus/ready',openId:1}", pump = false))

            approved = true
            Assert.assertEquals(BusQueryOutcome.ACKNOWLEDGED, page.send("{type:'eventBus/ready',openId:2}"))
            Assert.assertEquals("hello", page.eval("received[received.length - 1].payload.type"))

            bridge.dispose()
            Assert.assertFalse(bridge.isTrusted(scope))
        } finally {
            bridge.dispose()
            engine.owner.dispose()
        }
    }

    @Test
    fun anAbortedDaemonGuiNavigationIsRetriedOncePerTarget() {
        val target = "http://127.0.0.1:8488/p/project-fixture/?daemon_token=fixture"
        val aborted = daemonRelayNavigationUrl(target)
        Assert.assertTrue(shouldRetryAbortedDaemonGui(target, aborted, null))
        Assert.assertTrue("a retry of a different target is still allowed", shouldRetryAbortedDaemonGui(target, aborted, "http://127.0.0.1:8488/p/other/"))
        Assert.assertFalse("the same target is retried only once", shouldRetryAbortedDaemonGui(target, aborted, target))
        Assert.assertFalse(shouldRetryAbortedDaemonGui(null, aborted, null))
        Assert.assertFalse(shouldRetryAbortedDaemonGui(target, "http://refactai/index.html", null))
        Assert.assertFalse(shouldRetryAbortedDaemonGui(target, "http://127.0.0.1:8488/p/other/", null))
        Assert.assertFalse(shouldRetryAbortedDaemonGui(target, "http://127.0.0.1:8489/p/project-fixture/", null))
    }

    @Test
    fun aThrowingResponderRequeuesItsBatchAndACancelledListenCanRelisten() {
        val engine = Harness()
        engine.connect()
        val bridge = ChatBusPageBridge({ post -> ViewRelay(engine.owner, post) })
        try {
            val generation = requireNotNull(bridge.navigate("main"))
            val document = "http://refactai/index.html"
            fun request(type: String, extra: String = "") = "{\"type\":\"$type\"$extra,\"viewGeneration\":\"$generation\"}"
            val delivered = ArrayList<String>()
            Assert.assertEquals(BusQueryOutcome.PENDING, bridge.handleQuery("main", 1, request("listen"), document, { true }) { throw IllegalStateException("callback gone") })
            Assert.assertEquals(BusQueryOutcome.ACKNOWLEDGED, bridge.handleQuery("main", 2, request("eventBus/ready", ",\"openId\":1"), document, { true }) {})
            Assert.assertEquals(BusQueryOutcome.ANSWERED, bridge.handleQuery("main", 3, request("listen"), document, { true }) { delivered.add(it) })
            Assert.assertTrue("the batch the failed callback could not take is delivered next", delivered.single().contains("\"eventBus/opened\""))

            Assert.assertEquals(BusQueryOutcome.PENDING, bridge.handleQuery("main", 4, request("listen"), document, { true }) { delivered.add(it) })
            bridge.cancelQuery(4)
            Assert.assertEquals(BusQueryOutcome.PENDING, bridge.handleQuery("main", 5, request("listen"), document, { true }) { delivered.add(it) })
            Assert.assertEquals("a cancelled listen leaves a usable relay", BusQueryOutcome.ACKNOWLEDGED,
                bridge.handleQuery("main", 6, request("eventBus/ready", ",\"openId\":2"), document, { true }) {})
            Assert.assertTrue(delivered.last().contains("\"eventBus/opened\""))
        } finally {
            bridge.dispose()
            engine.owner.dispose()
        }
    }

    @Test
    fun aMalformedBatchStartsTheRetryInsteadOfStoppingTheChain() = withJavaScript { js ->
        val engine = Harness()
        engine.connect()
        val bridge = ChatBusPageBridge({ post -> ViewRelay(engine.owner, post) })
        try {
            val page = ScriptPage(js, bridge, "main", requireNotNull(bridge.navigate("main")))
            Assert.assertEquals(listOf(BusQueryOutcome.PENDING), page.outcomes)
            bridge.cancelQuery(page.lastListenId())
            page.eval("var q = queries.filter(function(x) { return !x.answered; })[0]; q.answered = true; q.onSuccess('not a batch');")
            Assert.assertEquals(listOf(250), page.fireTimers())
            Assert.assertEquals(1, page.pendingListens())
            Assert.assertEquals(BusQueryOutcome.ACKNOWLEDGED, page.send("{type:'eventBus/ready',openId:1}"))
            Assert.assertEquals(listOf("eventBus/opened", "eventBus/frame"), page.receivedTypes())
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

    private class ScriptPage(
        private val js: Context,
        private val bridge: ChatBusPageBridge,
        private val frame: String,
        generation: Long,
        var document: String = "http://refactai/index.html",
        private val autoPump: Boolean = true,
        private val approved: () -> Boolean = { true },
    ) {
        private val scope: Scriptable = js.initStandardObjects()
        private val handled = HashSet<Int>()
        private val ids = HashMap<Int, Long>()
        val outcomes = ArrayList<BusQueryOutcome>()

        init {
            eval("""
                var messages = [], queries = [], received = [], captures = [], timers = [], bridgeReady = false;
                function Event(type) { this.type = type; }
                function setTimeout(callback, delay) { timers.push({callback: callback, delay: delay}); return timers.length; }
                var window = {
                    busQuery: function(query) { query.answered = false; queries.push(query); },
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
            if (autoPump) pump()
        }

        fun eval(script: String): Any? = js.evaluateString(scope, script, "chat-bridge-test", 1, null)

        private fun count(): Int = (eval("queries.length") as Number).toInt()

        private fun isListen(index: Int): Boolean = Context.toString(eval("JSON.parse(queries[$index].request).type")) == "listen"

        fun request(script: String): String {
            eval(script)
            val index = count() - 1
            handled.add(index)
            return Context.toString(eval("queries[$index].request"))
        }

        fun send(message: String, pump: Boolean = true): BusQueryOutcome {
            val before = count()
            eval("window.refactIntellijEventBusV1.send($message)")
            for (index in before until count() - 1) if (index !in handled) submit(index)
            val outcome = submit(count() - 1)
            if (pump) pump()
            return outcome
        }

        fun receivedTypes(): List<String> =
            Context.toString(eval("received.map(function(x) { return x.type; }).join(',')")).split(',').filter { it.isNotEmpty() }

        /** Runs the timers the page has scheduled so far and submits what they queue; returns their delays. */
        fun fireTimers(): List<Int> {
            val delays = Context.toString(eval("timers.map(function(t) { return t.delay; }).join(',')"))
                .split(',').filter { it.isNotEmpty() }.map { it.toInt() }
            eval("var due = timers; timers = []; due.forEach(function(t) { t.callback(); });")
            pump()
            return delays
        }

        fun pump(): List<BusQueryOutcome> {
            val result = ArrayList<BusQueryOutcome>()
            var index = 0
            while (index < count()) {
                if (index !in handled && isListen(index)) result.add(submit(index))
                index++
            }
            return result
        }

        fun pendingListens(): Int = (eval(
            "queries.filter(function(q) { return !q.answered && JSON.parse(q.request).type === 'listen'; }).length"
        ) as Number).toInt()

        fun lastListenId(): Long = ids.filterKeys { isListen(it) }.maxBy { it.key }.value

        private fun submit(index: Int): BusQueryOutcome {
            handled.add(index)
            val id = nextQueryId++
            ids[index] = id
            Assert.assertFalse("JCEF query callbacks never use persistent mode", Context.toBoolean(eval("!!queries[$index].persistent")))
            val outcome = bridge.handleQuery(frame, id, Context.toString(eval("queries[$index].request")), document, approved) { raw ->
                answer(index, raw)
            }
            outcomes.add(outcome)
            completeBusQuery(outcome, { answer(index, it) }) { code, message ->
                eval("queries[$index].answered = true; queries[$index].onFailure($code, ${com.google.gson.Gson().toJson(message)});")
            }
            return outcome
        }

        private fun answer(index: Int, raw: String) {
            Assert.assertFalse("a JCEF query callback answers at most once", Context.toBoolean(eval("queries[$index].answered")))
            eval("queries[$index].answered = true; queries[$index].onSuccess(${com.google.gson.Gson().toJson(raw)});")
        }

        private companion object {
            var nextQueryId = 1L
        }
    }
}
