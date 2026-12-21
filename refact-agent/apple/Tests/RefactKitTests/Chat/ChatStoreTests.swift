import Foundation
import Testing

@testable import RefactKit

@MainActor
@Suite struct ChatStoreTests {
  typealias F = ChatFixture
  typealias Reply = ChatStubProtocol.Reply

  @Test func latestAssistantTracksNonTailDeltasAndReplacement() {
    let h = ChatHarness()
    let messages = [F.assistant("a", "result"), F.user("u", "question")]
    h.store.handle(F.snapshot(seq: 1, messages: "[" + messages.joined(separator: ",") + "]"))
    #expect(h.store.lastAssistant["message_id"].string == "a")
    h.store.handle(F.delta(2, "stream_delta",
      #""message_id":"a","ops":[{"op":"set_tool_calls","tool_calls":[{"id":"srvtoolu_1"}]}]"#))
    #expect(ComposerState.serverTools(h.store.lastAssistant))
    h.store.handle(F.snapshot(seq: 3))
    #expect(h.store.lastAssistant == .null)
  }

  @Test func onlyAnAcceptedSnapshotCanRefreshSettings() {
    let h = ChatHarness()
    h.store.handle(F.snapshot(seq: 1))
    #expect(h.store.snapshotNumber == 1)
    h.store.handle(F.delta(2, "pause_cleared"))
    h.store.handle(ChatFrame(type: "snapshot", payload: .null))
    #expect(h.store.snapshotNumber == 1)
    h.store.handle(F.snapshot(seq: 3))
    #expect(h.store.snapshotNumber == 2)
  }

  @Test func questionRetryRequiresAnExplicitCheckAndAnAuthoritativeEmptyQueue() async throws {
    let h = ChatHarness()
    let composer = ComposerController(post: { _ in (200, .null) })
    h.store.composer = composer
    let extra = #","pending_questions":[{"tool_call_id":"ask","asked_at_ms":1,"status":"pending","response_protocol_version":2,"questions":[{"id":"q","type":"free_text","text":"Why?"}]}]"#
    h.store.handle(F.snapshot(seq: 1, extra: extra))
    let raw = try #require(h.store.pendingQuestions.first)
    let set = try #require(QuestionResponseSet(raw))
    let url = try #require(URL(string: "http://localhost:8001/"))
    let key = QuestionResponses.instance(baseURL: url, chatID: h.store.chatID, set: set)
    let model = h.store.questionRegistry.model(key)
    model.newID = { "attempt" }
    model.drafts = ["q": .init(value: .text("keep"))]
    model.comments = "context"
    model.submit(set: set) { _ in .object(["status": .string("queued")]) }
    #expect(await h.until { model.submission.sent != nil })
    h.store.handle(F.snapshot(seq: 2, extra: extra))
    #expect(model.disabled)
    h.store.checkQuestionStatus(model)
    #expect(h.refreshes == [false] && model.disabled)
    h.store.handle(F.delta(3, "queue_updated", #""queued_items":[]"#))
    #expect(model.disabled)
    let queued = #"{"queued_items":[{"client_request_id":"attempt"}]}"#
    h.store.handle(F.snapshot(seq: 4, runtime: queued, extra: extra))
    #expect(model.disabled && model.submission.checkSequence == nil)
    h.store.handle(F.snapshot(seq: 5, extra: extra))
    #expect(model.disabled)
    h.store.checkQuestionStatus(model)
    h.store.handle(ChatFrame(type: "snapshot", payload: .null))
    #expect(model.disabled && !h.store.authoritative)

    let next = ChatHarness()
    next.store.composer = composer
    #expect(next.store.questionRegistry.model(key) === model)
    h.store.handle(F.snapshot(seq: 6)) // A superseded store cannot withdraw the set.
    #expect(model.disabled && model.pending)
    next.store.handle(F.snapshot(seq: 7, extra: extra))
    #expect(!model.disabled && model.submission.sent == nil)
    #expect(model.drafts["q"]?.value == .text("keep") && model.comments == "context")
    model.newID = { "unexpected" }
    model.submit(set: set) { _ in .object(["client_request_id": .string("wrong")]) }
    #expect(await next.until { model.submission.needsCheck })
    #expect(model.submission.requestID == "attempt")
    next.store.checkQuestionStatus(model)
    next.store.handle(F.snapshot(seq: 8))
    #expect(!model.pending && next.store.questionRegistry.existing(key) == nil)
    model.submit(set: set) { _ in .null }
    #expect(model.submission.requestID == nil && !model.submission.sending)
  }

  @Test func onlyConfirmedQueueCancellationReleasesQuestion() async throws {
    let mode = ChatCounter()
    let h = ChatHarness { request in
      guard request.method == "DELETE", request.path == "/v1/chats/chat-1/queue/attempt" else {
        return Reply(status: 400)
      }
      switch mode.value {
      case 1: return Reply(body: chatJSON(#"{"status":"cancelled","client_request_id":"other"}"#))
      case 2: return Reply(body: chatJSON(#"{"status":"cancelled"}"#))
      default: return Reply(body: .object([:]))
      }
    }
    let model = h.store.questionRegistry.model("pending")
    model.newID = { "attempt" }
    let set = try QuestionResponseTests.yesSet()
    model.drafts = ["yes": .init(skipped: true)]
    model.submit(set: set) { _ in .null }
    #expect(await h.until { model.submission.sent != nil })
    for invalid in [0, 1] {
      mode.set(invalid)
      await #expect(throws: ChatIssue.unconfirmedSend) { try await h.store.cancelQueued("attempt") }
      #expect(model.disabled && model.submission.requestID == "attempt")
    }
    mode.set(2)
    try await h.store.cancelQueued("attempt")
    #expect(!model.disabled && model.submission.requestID == nil)
  }

  @Test func transientUnavailableKeepsStreamAndSnapshotRecovers() async {
    let h = ChatHarness()
    h.start()
    await h.send(ChatFrame(type: "unavailable", payload: chatJSON(#"{"code":"unavailable","message":"Engine is starting."}"#)))
    #expect(await h.until { h.store.error == "Engine is starting." })
    #expect(!h.store.ready)
    await h.send(F.snapshot(seq: 1, messages: "[\(F.user("u1", "hello"))]"))
    #expect(await h.until { h.store.ready })
    #expect(h.store.error == nil && h.store.runtime["stale"].bool == false)
    #expect(h.store.messages.first?["_id"].string == "u1")
    await h.send(F.delta(2, "stream_started", #""message_id":"a1""#))
    await h.send(F.delta(3, "stream_delta", #""message_id":"a1","ops":[{"op":"append_content","text":"Hi"}]"#))
    #expect(await h.until { h.store.messages.last?["content"].string == "Hi" })
    #expect(h.store.busy && h.store.messages.last?["_streaming"].bool == true)
    await h.send(F.delta(5, "pause_cleared"))  // gap
    #expect(h.refreshes == [false] && h.store.runtime["stale"].bool == true)
    await h.stop()
  }

  @Test func notFoundOpensChatThenRefreshesAfterOpen() async {
    let incarnation = String(repeating: "b", count: 32)
    let h = ChatHarness { seen in
      guard seen.method == "POST", seen.path == "/v1/chats/chat-1/commands",
        seen.body?["type"].string == "open_chat", let id = seen.body?["client_request_id"].string
      else { return Reply(status: 400) }
      return Reply(
        body: chatJSON(#"{"status":"existing","client_request_id":"\#(id)","settings_revision":"\#(incarnation).1","incarnation":"\#(incarnation)"}"#))
    }
    h.start()
    await h.send(ChatFrame(type: "unavailable", payload: chatJSON(#"{"code":"not_found"}"#)))
    #expect(await h.until { h.refreshes == [true] })
    #expect(h.store.error == nil)
    await h.stop()
  }

  @Test func openFailureIsVisible() async {
    let h = ChatHarness { _ in Reply(status: 500, body: chatJSON(#"{"detail":"engine busy"}"#)) }
    h.start()
    await h.send(ChatFrame(type: "unavailable", payload: chatJSON(#"{"code":"not_found"}"#)))
    #expect(await h.until { h.store.error == "Could not open this chat. engine busy" })
    #expect(h.refreshes.isEmpty)
    await h.stop()
  }

  @Test func terminalBusErrorClearsState() async {
    let h = ChatHarness()
    h.start()
    await h.send(F.snapshot(seq: 1, messages: "[\(F.user("u1", "x"))]"))
    #expect(await h.until { h.store.ready })
    h.continuation.finish(throwing: BusDenied(topic: ChatWire.topic, code: "revoked"))
    #expect(await h.until { h.store.error == "Access to this item was revoked." })
    #expect(h.store.messages.isEmpty && !h.store.ready)
  }

  @Test func smallChatPrefetchesOlderPagesAndKeepsIndices() async {
    let h = ChatHarness { seen in
      guard seen.path == "/v1/chats/chat-1/history", seen.query["revision"] == "rev-1" else {
        return Reply(status: 404)
      }
      switch seen.query["before"] {
      case "4":
        return Reply(body: chatJSON(#"{"start":2,"revision":"rev-1","messages":[\#(F.user("u2", "c")),\#(F.user("u3", "d"))]}"#))
      case "2":
        return Reply(body: chatJSON(#"{"start":0,"revision":"rev-1","messages":[\#(F.user("u0", "a")),\#(F.user("u1", "b"))]}"#))
      default:
        return Reply(status: 400)
      }
    }
    h.start()
    await h.send(F.snapshot(seq: 1, messages: "[\(F.user("u4", "e"))]", start: 4))
    #expect(await h.until { !h.store.hasEarlier && !h.store.loadingEarlier })
    #expect(h.store.messages.map { $0["_id"].string } == ["u0", "u1", "u2", "u3", "u4"])
    #expect(h.store.messages.map { $0["_index"].int } == [0, 1, 2, 3, 4])
    #expect(h.requests.map { $0.query["before"] } == ["4", "2"])
    await h.store.loadEarlier()  // nothing left: no request
    #expect(h.requests.count == 2)
    await h.stop()
  }

  private func historyHarness() -> ChatHarness {
    ChatHarness { _ in
      Reply(body: chatJSON(#"{"start":0,"revision":"rev-1","messages":[\#(F.user("u0", "older"))]}"#))
    }
  }

  @Test func deferredPageCoalescesAndKeepsLiveTailUntilIdle() async throws {
    let h = historyHarness()
    h.store.handle(F.snapshot(seq: 1, messages: "[\(F.assistant("a", "A"))]", start: 1))
    h.store.setHistoryInteraction(true)
    defer { h.store.setHistoryInteraction(false) }
    var firstReturned = false
    let first = Task {
      await h.store.loadEarlier()
      firstReturned = true
    }
    try #require(await h.until { h.store.historyPageDeferred })
    var joined = false
    let second = Task {
      joined = true
      await h.store.loadEarlier()
    }
    try #require(await h.until { joined })
    first.cancel()
    try #require(await h.until { firstReturned })
    h.store.handle(F.delta(2, "stream_delta",
      #""message_id":"a","ops":[{"op":"append_content","text":"B"}]"#))
    // A second gesture can begin before the first idle signal is consumed.
    h.store.setHistoryInteraction(false)
    h.store.setHistoryInteraction(true)
    await h.settle()
    #expect(h.store.historyPageDeferred && h.store.loadingEarlier)
    #expect(h.store.messages.count == 1 && h.store.messages.last?["content"].string == "AB")
    h.store.setHistoryInteraction(false)
    await second.value
    #expect(!h.store.loadingEarlier && !h.store.hasEarlier && h.requests.count == 1)
    #expect(h.store.messages.map { $0["_id"].string } == ["u0", "a"])
    #expect(h.store.messages.last?["content"].string == "AB")
  }

  @Test func cancelledDemandReleasesDeferredPageWithoutIdle() async throws {
    let h = historyHarness()
    h.store.handle(F.snapshot(seq: 1, messages: "[\(F.user("u1", "latest"))]", start: 1))
    h.store.setHistoryInteraction(true)
    defer { h.store.setHistoryInteraction(false) }
    let request = Task { await h.store.loadEarlier() }
    try #require(await h.until { h.store.historyPageDeferred })
    request.cancel()
    try #require(await h.until { !h.store.loadingEarlier })
    await request.value
    #expect(h.store.hasEarlier && h.store.error == nil && h.store.messages.count == 1)
    h.store.setHistoryInteraction(false)
    await h.store.loadEarlier()
    #expect(h.store.messages.count == 2 && h.requests.count == 2)
  }

  @Test func deferredPageDropsOnEpochChangeEvenWithIdenticalCursor() async throws {
    let h = historyHarness()
    h.store.handle(F.snapshot(seq: 1, messages: "[\(F.user("u1", "latest"))]", start: 1))
    h.store.setHistoryInteraction(true)
    defer { h.store.setHistoryInteraction(false) }
    let request = Task { await h.store.loadEarlier() }
    try #require(await h.until { h.store.historyPageDeferred })
    h.store.handle(ChatFrame(type: "reset", payload: .null))
    h.store.handle(F.snapshot(seq: 2, messages: "[\(F.user("new", "new"))]", start: 1))
    try #require(await h.until { !h.store.loadingEarlier })
    await request.value
    #expect(h.store.messages.map { $0["_id"].string } == ["new"])
    #expect(h.store.hasEarlier && h.store.error == nil)
  }

  @Test func sizedWindowPrefetchCommitsOnlyWhenIdle() async {
    let h = historyHarness()
    let tail = (1...32).map { F.user("u\($0)", "recent") }.joined(separator: ",")
    h.start()
    h.store.setHistoryInteraction(true)
    await h.send(F.snapshot(seq: 1, messages: "[\(tail)]", start: 1))
    let deferred = await h.until { h.store.historyPageDeferred }
    #expect(deferred && h.store.messages.count == 32)
    h.store.setHistoryInteraction(false)
    #expect(await h.until { h.store.messages.count == 33 })
    #expect(!h.store.hasEarlier && h.requests.count == 1)
    await h.stop()
  }

  @Test func deferredPrefetchEndsWithSubscription() async {
    let h = historyHarness()
    h.start()
    h.store.setHistoryInteraction(true)
    await h.send(F.snapshot(seq: 1, messages: "[\(F.user("u1", "latest"))]", start: 1))
    let deferred = await h.until { h.store.historyPageDeferred }
    await h.stop()
    #expect(deferred)
    #expect(await h.until { !h.store.loadingEarlier })
    #expect(h.store.hasEarlier && h.store.messages.count == 1 && h.store.error == nil)
  }

  @Test func historyConflictRequestsSnapshotWithoutRetrying() async {
    let h = ChatHarness { _ in Reply(status: 409) }
    h.start()
    await h.send(F.snapshot(seq: 1, messages: "[\(F.user("u4", "e"))]", start: 4))
    #expect(await h.until { h.refreshes == [false] })
    try? await Task.sleep(for: .milliseconds(60))
    #expect(h.requests.count == 1 && h.store.messages.count == 1 && h.store.error == nil)
    await h.stop()
  }

  @Test func transientHistoryFailureRetriesOnceSilently() async {
    let calls = ChatCounter()
    let h = ChatHarness { _ in
      calls.next() == 0
        ? Reply(status: 503)
        : Reply(body: chatJSON(#"{"start":0,"revision":"rev-1","messages":[\#(F.user("u0", "a"))]}"#))
    }
    h.start()
    await h.send(F.snapshot(seq: 1, messages: "[\(F.user("u1", "b"))]", start: 1))
    #expect(await h.until { h.store.messages.count == 2 })
    #expect(h.requests.count == 2 && h.store.error == nil)
    await h.stop()
  }

  @Test func invalidPageIsNotInstalledAndShowsError() async {
    let h = ChatHarness { _ in
      Reply(body: chatJSON(#"{"start":0,"revision":"other","messages":[\#(F.user("u0", "a"))]}"#))
    }
    h.start()
    await h.send(F.snapshot(seq: 1, messages: "[\(F.user("u1", "b"))]", start: 1))
    #expect(await h.until { h.store.error != nil })
    #expect(h.store.error == "Could not load earlier messages. The engine returned an invalid history page.")
    #expect(h.store.messages.count == 1 && h.requests.count == 1)
    await h.stop()
  }

  @Test func staleHistoryResponseIsDropped() async {
    let gate = DispatchGroup()
    gate.enter()
    let h = ChatHarness { _ in
      Reply(body: chatJSON(#"{"start":0,"revision":"rev-1","messages":[\#(F.user("u0", "a"))]}"#), gate: gate)
    }
    h.start()
    await h.send(F.snapshot(seq: 1, messages: "[\(F.user("u1", "b"))]", start: 1))
    #expect(await h.until { h.store.loadingEarlier && h.requests.count == 1 })
    await h.send(F.snapshot(seq: 2, messages: "[\(F.user("n0", "new"))]", start: 0, revision: "rev-2"))
    #expect(await h.until { h.store.messages.first?["_id"].string == "n0" })
    gate.leave()
    #expect(await h.until { !h.store.loadingEarlier })
    #expect(h.store.messages.map { $0["_id"].string } == ["n0"])
    await h.stop()
  }

  @Test func detailRequestsAreCoalescedCachedAndDecorated() async {
    let h = ChatHarness { seen in
      guard seen.path == "/v1/chats/chat-1/messages/t1" else { return Reply(status: 404) }
      return Reply(
        body: chatJSON(#"{"role":"tool","message_id":"t1","tool_call_id":"c1","content":"full output"}"#),
        delay: 0.1)
    }
    h.start()
    let compact = #"{"role":"tool","message_id":"t1","tool_call_id":"c1","content":null,"deferred_output":true}"#
    await h.send(F.snapshot(seq: 1, messages: "[\(F.user("u0", "a")),\(compact)]"))
    #expect(await h.until { h.store.ready })
    let row = h.store.messages[1]
    async let first = h.store.detail(row)
    async let second = h.store.detail(row)
    let (a, b) = try! await (first, second)
    #expect(a["content"].string == "full output" && b == a)
    #expect(a["_index"].int == 1 && a["_id"].string == "t1")
    _ = try! await h.store.detail(row)
    #expect(h.requests.count == 1)
    let full = h.store.messages[0]
    #expect(try! await h.store.detail(full) == full)  // complete rows need no request
    await h.stop()
  }

  @Test func detailRejectsWrongMessage() async {
    let h = ChatHarness { _ in
      Reply(body: chatJSON(#"{"role":"tool","message_id":"t1","tool_call_id":"other","content":"x"}"#))
    }
    h.start()
    let compact = #"{"role":"tool","message_id":"t1","tool_call_id":"c1","content":null,"deferred_output":true}"#
    await h.send(F.snapshot(seq: 1, messages: "[\(compact)]"))
    #expect(await h.until { h.store.ready })
    await #expect(throws: ChatIssue.detailWrongTool) { try await h.store.detail(h.store.messages[0]) }
    await h.stop()
  }

  @Test func positionalDetailUsesIndexAndRevision() async {
    let h = ChatHarness { seen in
      guard seen.path == "/v1/chats/chat-1/history/message", seen.query["index"] == "7",
        seen.query["revision"] == "rev-1"
      else { return Reply(status: 404) }
      return Reply(body: chatJSON(#"{"role":"assistant","message_id":"a7","content":"old answer"}"#))
    }
    h.start()
    let placeholder = #"{"role":"plain_text","content":"","deferred_history_row":true}"#
    let rows = "[\(placeholder)" + (1..<40).map { ",\(F.user("u\($0)", "x"))" }.joined() + "]"
    await h.send(F.snapshot(seq: 1, messages: rows, start: 7))
    #expect(await h.until { h.store.ready })
    let detail = try! await h.store.detail(h.store.messages.first { $0["_index"].int == 7 }!)
    #expect(detail["content"].string == "old answer" && detail["_index"].int == 7)
    await h.stop()
  }

  @Test func restartedRunTakesOverFromOlderRun() async {
    let config = URLSessionConfiguration.ephemeral
    config.protocolClasses = [ChatStubProtocol.self]
    let api = APIClient(
      baseURL: URL(string: "http://localhost:8001/")!, token: UUID().uuidString,
      session: URLSession(configuration: config))
    let (first, firstFeed) = AsyncThrowingStream<ChatFrame, Error>.makeStream()
    let (second, secondFeed) = AsyncThrowingStream<ChatFrame, Error>.makeStream()
    var streams = [first, second]
    let store = ChatStore(
      api: api, chatID: F.chatID, subscribe: { streams.removeFirst() }, refresh: { _ in })
    let old = Task { await store.run() }
    await Task.yield()
    let new = Task { await store.run() }
    await Task.yield()
    secondFeed.yield(F.snapshot(seq: 1, messages: "[\(F.user("u1", "x"))]"))
    for _ in 0..<20 { await Task.yield() }
    #expect(store.ready)
    firstFeed.finish(throwing: BusFailure(message: "old stream failed"))
    await old.value
    #expect(store.ready && store.error == nil && store.messages.count == 1)
    secondFeed.finish()
    await new.value
    #expect(store.runtime["stale"].bool == true)
  }

  @Test func questionWaitSurvivesRemountUntilAuthoritativeWithdrawal() async throws {
    let (controller, _) = ComposerControllerTests().make()
    let first = ChatHarness()
    first.store.composer = controller
    let set = try QuestionResponseTests.yesSet()
    let model = first.store.questionRegistry.model("ask-flex")
    model.drafts = ["yes": .init(value: .text("No"))]
    model.submit(set: set) { _ in throw URLError(.timedOut) }
    #expect(await first.until { model.submission.needsCheck })
    #expect(model.disabled && controller.requiresRetention)
    let replacement = ChatHarness()
    replacement.store.composer = controller
    first.store.handle(F.snapshot(seq: 1))
    replacement.store.handle(ChatFrame(type: "reset", payload: .null))
    #expect(replacement.store.questionRegistry.existing("ask-flex") === model)
    replacement.store.handle(F.snapshot(seq: 2))
    #expect(!controller.requiresRetention)
    #expect(replacement.store.questionRegistry.existing("ask-flex") == nil)
  }

  @Test func lostReceiptRequiresFreshCheckAndReusesBothIdentities() async throws {
    let h = ChatHarness { _ in Reply(status: 409, body: chatJSON(#"{"code":"outcome_unknown"}"#)) }
    let (controller, _) = ComposerControllerTests().make()
    let editor = ChatDraft()
    editor.text = "  keep spacing  "
    controller.editor = editor
    h.store.composer = controller
    h.store.handle(F.snapshot(seq: 1))
    var consumed: [String] = []
    let sent = await controller.send(editor.text, contexts: ["ctx"], store: h.store) { consumed += $0 }
    #expect(!sent && controller.requiresRetention && !controller.canSend(text: editor.text, contexts: 1))
    let first = try #require(h.requests.first?.body)
    #expect(first["content"].string == editor.text && consumed.isEmpty)
    let id = try #require(first["client_message_id"].string)
    h.store.handle(F.snapshot(seq: 2, messages: #"[{"role":"user","content":"  keep spacing  "}]"#))
    #expect(!controller.canRetrySend)
    controller.checkStatus("send")
    h.store.handle(F.delta(3, "pause_cleared"))
    #expect(!controller.canRetrySend)
    h.store.handle(F.snapshot(seq: 4))
    #expect(controller.canRetrySend && !controller.canRetry(text: editor.text, contexts: []))
    #expect(h.requests.count == 1)
    await controller.retrySend(store: h.store)
    #expect(h.requests.map(\.body) == [first, first])
    let other = ChatHarness()
    other.store.composer = controller
    let echo = F.snapshot(seq: 5, messages: #"[{"role":"user","content":"  keep spacing  ","extra":{"client_message_id":"\#(id)"}}]"#)
    h.store.handle(echo)
    #expect(controller.requiresRetention)
    other.store.handle(echo)
    other.store.handle(echo)
    #expect(editor.text.isEmpty && consumed == ["ctx"] && !controller.requiresRetention)
  }

  @Test func queuedEchoWinsOverLateFailureAndPreservesEditedDraft() async throws {
    let gate = DispatchGroup()
    gate.enter()
    let h = ChatHarness { _ in Reply(status: 500, gate: gate) }
    let (controller, _) = ComposerControllerTests().make()
    let editor = ChatDraft()
    editor.text = "original"
    controller.editor = editor
    h.store.composer = controller
    h.store.handle(F.snapshot(seq: 1))
    let pending = Task { await controller.send(editor.text, contexts: [], store: h.store) { _ in } }
    let started = await h.until { !h.requests.isEmpty }
    guard started, let id = h.requests.first?.body?["client_request_id"].string else {
      gate.leave()
      Issue.record("No outgoing send")
      return
    }
    editor.text = "newer"
    editor.text = "original"
    let runtime = #"{"state":"generating","queued_items":[{"command_type":"user_message","client_request_id":"\#(id)","content":"original","preview":"original"}]}"#
    h.store.handle(F.snapshot(seq: 2, runtime: runtime))
    #expect(!controller.sending && controller.canSend(text: editor.text, contexts: 0))
    gate.leave()
    _ = await pending.value
    #expect(editor.text == "original" && controller.sendIssue == nil && controller.actionError == nil)
    #expect(h.requests.count == 1)
  }

  @Test func sendBuildsWebBodiesAndValidatesReceipts() async {
    let mode = ChatCounter()
    let h = ChatHarness { seen in
      let id = seen.body?["client_request_id"].string ?? ""
      if seen.body?["type"].string == "abort" { return Reply(status: 200, body: nil) }
      if mode.value == 1 {
        return Reply(status: 409, body: chatJSON(#"{"status":"settings_conflict"}"#))
      }
      return Reply(
        status: 202,
        body: chatJSON(#"{"status":"queued","client_request_id":"\#(mode.value == 2 ? "wrong" : id)"}"#))
    }
    try! await h.store.send("look", images: ["data:image/png;base64,AA"], appContextIDs: ["ctx"])
    let body = h.requests[0].body!
    #expect(body["type"].string == "user_message" && body["priority"].bool == false)
    #expect(body["content"].array.map { $0["type"].string } == ["text", "image_url"])
    #expect(body["app_context_ids"] == chatJSON(#"["ctx"]"#))
    #expect(body["client_message_id"].string?.isEmpty == false)
    try! await h.store.send("", appContextIDs: ["ctx"])  // context-only send is allowed
    await #expect(throws: ChatIssue.emptyMessage) { try await h.store.send("  ") }
    mode.set(2)
    await #expect(throws: ChatIssue.unconfirmedSend) { try await h.store.send("hi") }
    mode.set(1)
    await #expect(throws: ChatIssue.command(status: 409, code: "settings_conflict", detail: nil)) {
      try await h.store.send("hi")
    }
    try! await h.store.stop()
    #expect(h.requests.last?.body?["type"].string == "abort")
    await #expect(throws: ChatIssue.invalidDecision) {
      try await h.store.decidePython(requestID: "q", decision: "maybe")
    }
  }
}

/// Thread-safe counter for stub handlers.
final class ChatCounter: @unchecked Sendable {
  private let lock = NSLock()
  private var count = 0
  var value: Int { lock.withLock { count } }
  func set(_ v: Int) { lock.withLock { count = v } }
  func next() -> Int {
    lock.withLock {
      defer { count += 1 }
      return count
    }
  }
}
