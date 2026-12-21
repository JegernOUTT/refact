import Foundation
import Testing

@testable import RefactKit

@Suite struct ChatStateTests {
  typealias F = ChatFixture

  private func state(_ frames: ChatFrame...) -> (ChatState, [ChatEffect]) {
    var state = ChatState(chatID: F.chatID)
    state.nowMs = { 1000 }
    let effects = frames.map { state.receive($0) }
    return (state, effects)
  }

  @Test func snapshotPublishesAbsoluteIndexAndStableIdentity() {
    let rows =
      "[\(F.user("u1", "hi")),{\"role\":\"plain_text\",\"content\":\"\",\"deferred_history_row\":true}]"
    let (initial, effects) = state(F.snapshot(seq: 4, messages: rows, start: 5))
    #expect(effects == [.none])
    var s = initial
    let published = s.projectedMessages()
    #expect(published.map { $0["_index"].int } == [5, 6])
    #expect(published.map { $0["_id"].string } == ["u1", "@6"])
    #expect(s.hasEarlier && s.lastSeq == 4 && !s.awaitingSnapshot)
    #expect(s.isPlaceholder(at: 6) && !s.isPlaceholder(at: 5))
  }

  @Test func rejectsForeignSnapshotRequestsRefreshOnceThenShowsError() {
    var bad = F.snapshot(seq: 1).payload
    bad["chat_id"] = .string("other")
    let foreign = ChatFrame(type: "snapshot", payload: bad)
    var s = ChatState(chatID: F.chatID)
    let effect1 = s.receive(foreign)
    #expect(effect1 == .refresh)
    let effect2 = s.receive(foreign)
    #expect(effect2 == .none)
    #expect(s.connectionError == ChatIssue.invalidSnapshot.message)
    var wrongThread = F.snapshot(seq: 1).payload
    wrongThread["thread"]["id"] = .string("other")
    #expect(ChatWire.decode(wrongThread, chatID: F.chatID, snapshot: true) == nil)
    let effect3 = s.receive(F.snapshot(seq: 2))
    #expect(effect3 == .none)
    #expect(s.connectionError == nil && s.hasSnapshot)
  }

  @Test func deltasAreOrderedAndGapsResync() {
    let added = #""index":0,"message":\#(F.user("u1", "a"))"#
    var (s, _) = state(F.snapshot(seq: 10))
    let effect4 = s.receive(F.delta(11, "message_added", added))
    #expect(effect4 == .none)
    let effect5 = s.receive(F.delta(11, "message_added", added))  // duplicate
    #expect(effect5 == .none)
    #expect(s.messages.count == 1)
    let effect6 = s.receive(F.delta(13, "pause_cleared"))
    #expect(effect6 == .refresh)
    #expect(s.stale && s.awaitingSnapshot)
    let effect7 = s.receive(F.delta(14, "pause_cleared"))  // dropped until snapshot
    #expect(effect7 == .none)
    let effect8 = s.receive(
      F.delta(15, "message_added", #""index":1,"message":\#(F.user("u2", "b"))"#))
    #expect(effect8 == .none)
    #expect(s.messages.count == 1)
    _ = s.receive(F.snapshot(seq: 20, messages: "[\(F.user("u1", "a"))]"))
    #expect(!s.stale && s.lastSeq == 20)
    _ = s.receive(F.delta(21, "message_added", #""index":1,"message":\#(F.user("u2", "b"))"#))
    #expect(s.messages.map { $0["message_id"].string } == ["u1", "u2"])
  }

  @Test func invalidDeltaResyncs() {
    var (s, _) = state(F.snapshot(seq: 1))
    let malformed = F.delta(2, "stream_delta", #""message_id":"a","ops":"x""#)
    let effect9 = s.receive(malformed)
    #expect(effect9 == .refresh)
  }

  @Test func streamLifecycleMarksDraftAndMergesFinalMessage() {
    var (s, _) = state(F.snapshot(seq: 1))
    _ = s.receive(F.delta(2, "stream_started", #""message_id":"a1""#))
    #expect(s.busy && s.streamingMessageID == "a1")
    _ = s.receive(
      F.delta(
        3, "stream_delta",
        #""message_id":"a1","ops":[{"op":"append_content","text":"Hel"},{"op":"append_content","text":"lo"},{"op":"set_tool_calls","tool_calls":[\#(F.call("c1"))]}]"#
      ))
    var row = s.projectedMessages()[0]
    #expect(row["content"].string == "Hello" && row["_streaming"].bool == true)
    _ = s.receive(F.delta(4, "stream_finished", #""message_id":"a1","finish_reason":"stop""#))
    row = s.projectedMessages()[0]
    #expect(!s.busy && row["_streaming"] == .null && row["finish_reason"].string == "stop")
    _ = s.receive(
      F.delta(5, "message_added", #""index":0,"message":\#(F.assistant("a1", "Hello"))"#))
    #expect(s.messages.count == 1)
    #expect(s.messages[0]["tool_calls"].array.count == 1)  // merged from the stream
  }

  @Test func coalescedStreamAndLiveMutationsMatchFreshProjection() {
    let owner = F.assistant("owner", "", calls: "[\(F.call("c1"))]", usage: #"{"total_tokens":4}"#)
    let draft = F.assistant("draft", "A")
    let snapshot = F.snapshot(seq: 1, messages: "[\(owner),\(draft)]", start: 6)
    var (warm, _) = state(snapshot)
    var cold = warm
    let original = warm.projectedMessages()
    _ = warm.runtimeJSON()
    let append = #""message_id":"draft","ops":[{"op":"append_content","text":"B"}]"#
    let batches: [[ChatFrame]] = [
      [F.delta(2, "stream_started", #""message_id":"draft""#)],
      [F.delta(3, "stream_delta", append), F.delta(4, "stream_delta", append)],
      [F.delta(5, "stream_delta", #""message_id":"draft","ops":[{"op":"set_usage","usage":{"total_tokens":7}}]"#)],
      [F.delta(6, "python_run_update", #""tool_call_id":"c1","run_id":"r1","update":{"kind":"started","background":false}"#)],
      [F.delta(7, "stream_delta", append)],
      [F.delta(8, "subchat_update", #""tool_call_id":"c1","subchat_id":"child""#)],
      [F.delta(9, "stream_delta", #""message_id":"owner","ops":[{"op":"append_reasoning","text":"notes"}]"#),
       F.delta(10, "stream_delta", append)],
      [F.delta(11, "runtime_updated", #""state":"idle""#)],
      [F.delta(12, "message_updated", #""message_id":"owner","message":\#(F.user("owner", "changed"))"#)],
      [F.delta(13, "message_added", #""index":2,"message":\#(F.user("outside", "older"))"#)],
      [F.delta(14, "message_removed", #""index":2,"message_id":"outside""#)],
      [F.delta(15, "message_removed", #""index":6,"message_id":"owner""#)],
      [F.delta(16, "messages_truncated", #""from_index":6"#)],
      [F.delta(17, "stream_delta", append)],
      [F.snapshot(seq: 18, messages: "[\(draft)]", start: 6)],
      [ChatFrame(type: "reset", payload: .null)],
    ]
    for batch in batches {
      for frame in batch {
        let effect = warm.receive(frame)
        let coldEffect = cold.receive(frame)
        #expect(effect == .none && coldEffect == .none)
      }
      var fresh = cold
      let rows = warm.projectedMessages()
      let expected = fresh.projectedMessages()
      #expect(rows == expected)
      let runtime = warm.runtimeJSON()
      #expect(runtime["usage"] == cold.totalUsage())
    }
    #expect(original.last?["content"].string == "A")
    #expect(original.last?["_streaming"] == .null)
  }

  @Test func streamedUsageReplacesOnlyTheTailAndPreservesDetailTotals() {
    let totals = #"{"prompt_tokens":1,"completion_tokens":2,"total_tokens":3,"cache_read_tokens":1}"#
    let details = #"{"completion_tokens_details":{"reasoning_tokens":2},"metering_usd":{"total_usd":0.1}}"#
    let earlier = F.assistant("earlier", "reply", usage: details)
    let draft = F.assistant("draft", "answer", usage: totals)
    var payload = F.snapshot(seq: 1, messages: "[\(earlier),\(draft)]", start: 3).payload
    payload["history"]["usage_before"] = chatJSON(totals)
    var (s, _) = state(ChatFrame(type: "snapshot", payload: payload))
    let initial = s.runtimeJSON()["usage"]
    #expect(initial["total_tokens"].int == 6 && initial["cache_read_input_tokens"].int == 2)

    func usage(_ seq: Int, _ id: String, _ value: String) -> ChatFrame {
      F.delta(seq, "stream_delta", #""message_id":"\#(id)","ops":[{"op":"set_usage","usage":\#(value)}]"#)
    }
    let frames = [
      usage(2, "draft", details), usage(3, "draft", "null"), usage(4, "draft", totals),
      usage(5, "earlier", totals), usage(6, "draft", details),
      F.snapshot(seq: 7, messages: "[\(F.user("u", "question")),\(draft)]", start: 3),
      usage(8, "draft", "null"), usage(9, "draft", details),
    ]
    for frame in frames {
      let effect = s.receive(frame)
      #expect(effect == .none)
      let published = s.runtimeJSON()["usage"]
      #expect(published == s.totalUsage())
    }
  }

  @Test func overflowingUsagePrefixMatchesTheFullFold() {
    let huge = #"{"metering_usd":{"total_usd":1e308}}"#
    let rows = [F.assistant("a", "x", usage: huge), F.assistant("b", "y", usage: huge),
                F.assistant("c", "z", usage: #"{"total_tokens":7}"#)]
    var (s, _) = state(F.snapshot(seq: 1, messages: "[\(rows.joined(separator: ","))]"))
    let published = s.runtimeJSON()["usage"]
    #expect(published == s.totalUsage())
    #expect(published["metering_usd"]["total_usd"].double == Double.infinity)
  }

  @Test func toolCallFinishKeepsWaitingAndSnapshotRestoresDraft() {
    var (s, _) = state(F.snapshot(seq: 1))
    _ = s.receive(F.delta(2, "stream_started", #""message_id":"a1""#))
    _ = s.receive(F.delta(3, "stream_finished", #""message_id":"a1","finish_reason":"tool_calls""#))
    #expect(s.waiting && !s.streaming && s.sessionState == "executing_tools")
    let generating =
      #"{"state":"generating","paused":false,"queue_size":0,"pause_reasons":[],"queued_items":[]}"#
    _ = s.receive(
      F.snapshot(seq: 9, messages: "[\(F.assistant("a2", "draft"))]", runtime: generating))
    #expect(s.streamingMessageID == "a2" && s.projectedMessages()[0]["_streaming"].bool == true)
  }

  @Test func reconnectDoesNotAttachANewStreamToAFinishedAssistant() {
    let completed = #"[{"role":"assistant","message_id":"old","content":"done","finish_reason":"stop"}]"#
    let runtime = #"{"state":"generating","paused":false,"queue_size":0,"pause_reasons":[],"queued_items":[]}"#
    var (s, _) = state(F.snapshot(seq: 7, messages: completed, runtime: runtime))
    #expect(s.streamingMessageID == nil)
    _ = s.receive(F.delta(8, "stream_delta", #""message_id":"next","ops":[{"op":"append_content","text":"new"}]"#))
    let rows = s.projectedMessages()
    #expect(rows.map { $0["content"].string } == ["done", "new"])
    #expect(rows.last?["_streaming"].bool == true)
    _ = s.receive(F.delta(9, "browser_context_oversize"))
    #expect(!s.busy && s.streamingMessageID == nil)
    #expect(s.projectedMessages().last?["_streaming"] == .null)
  }

  @Test func historyMutationsOutsideWindowAdjustStart() {
    var (s, _) = state(F.snapshot(seq: 1, messages: "[\(F.user("u5", "x"))]", start: 5))
    _ = s.receive(
      F.delta(
        2, "message_added",
        #""index":1,"message":\#(F.user("old", "y")),"history_revision":"rev-2""#))
    #expect(s.historyStart == 6 && s.historyRevision == "rev-2" && s.messages.count == 1)
    _ = s.receive(F.delta(3, "message_removed", #""message_id":"gone","index":0"#))
    #expect(s.historyStart == 5)
    var payload = F.snapshot(seq: 1, start: 3).payload
    payload["history"]["usage_before"] = chatJSON(
      #"{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}"#)
    var u = ChatState(chatID: F.chatID)
    _ = u.receive(ChatFrame(type: "snapshot", payload: payload))
    let effect10 = u.receive(F.delta(2, "message_removed", #""message_id":"gone","index":1"#))
    #expect(effect10 == .refresh)
    #expect(u.historyStart == 2 && u.awaitingSnapshot)
  }

  @Test func preparedPrependPreservesDirtyTailAndReconcilesUsage() throws {
    let usage = #"{"prompt_tokens":2,"completion_tokens":1,"total_tokens":3}"#
    var payload = F.snapshot(seq: 1, messages: "[\(F.assistant("draft", "A"))]", start: 3).payload
    payload["history"]["usage_before"] = chatJSON(usage)
    var (s, _) = state(ChatFrame(type: "snapshot", payload: payload),
      F.delta(2, "stream_started", #""message_id":"draft""#))
    let original = s.projectedMessages()
    _ = s.runtimeJSON()
    _ = s.receive(F.delta(3, "stream_delta",
      #""message_id":"draft","ops":[{"op":"append_content","text":"B"},{"op":"set_usage","usage":\#(usage)}]"#))
    let raw = ChatWire.Page(start: 1, messages: [
      chatJSON(#"{"role":"diff","content":"[1]"}"#),
      chatJSON(F.assistant("older", "old reply", usage: usage)),
    ], usageBefore: .null)
    let page = ChatState.PreparedPage(raw)
    let encoded = try JSONEncoder().encode(raw.messages)
    #expect(page.bytes == encoded.count)
    #expect(page.messages.first?["content"] == .array([.number(1)]))
    let stale = s.prepend(page, before: 3, revision: "other")
    #expect(!stale && s.historyStart == 3)
    let accepted = s.prepend(page, before: 3, revision: F.revision)
    #expect(accepted)
    let rows = s.projectedMessages()
    #expect(rows.map { $0["_id"].string } == ["@1", "older", "draft"])
    #expect(rows.map { $0["_index"].int } == [1, 2, 3])
    #expect(rows.last?["content"].string == "AB" && rows.last?["_streaming"].bool == true)
    #expect(original.last?["content"].string == "A")
    let after = s.runtimeJSON()["usage"]
    #expect(after == s.totalUsage() && after["total_tokens"].int == 6)
    // A missing prior usage cursor must not leave stale totals when a new page adds usage.
    let oldest = ChatWire.Page(start: 0, messages: [
      chatJSON(F.assistant("oldest", "oldest reply", usage: usage))
    ], usageBefore: .null)
    _ = s.prepend(oldest, before: 1, revision: F.revision)
    let complete = s.runtimeJSON()["usage"]
    #expect(complete == s.totalUsage() && complete["total_tokens"].int == 9)
  }

  @Test func returningToLatestReleasesWholePagesAndPreservesUsage() {
    let tail = (400..<440).map { F.user("u\($0)", "recent") }.joined(separator: ",")
    var (s, _) = state(F.snapshot(seq: 1, messages: "[\(tail)]", start: 400))
    let usage = #"{"prompt_tokens":2,"completion_tokens":1,"total_tokens":3}"#
    let pages = (0..<10).reversed().map { n in
      ChatWire.Page(start: n * 40, messages: (0..<40).map { i in
        i.isMultiple(of: 2) ? chatJSON(F.user("u\(n * 40 + i)", "question"))
          : chatJSON(F.assistant("a\(n * 40 + i)", "reply", usage: usage))
      }, usageBefore: .object(["total_tokens": .number(Double(n * 60)),
                              "prompt_tokens": .number(Double(n * 40)),
                              "completion_tokens": .number(Double(n * 20))]))
    }
    for page in pages {
      let accepted = s.prepend(page, before: page.start + 40, revision: F.revision)
      #expect(accepted)
    }
    let usageBefore = s.totalUsage()
    #expect(usageBefore["total_tokens"].int == 600)
    #expect(TranscriptProjector.rowHeads(s.projectedMessages()).count == 440)
    let released = s.releaseOlderPages(rowHeads: TranscriptProjector.rowHeads)
    #expect(released && s.historyStart == 40 && s.messages.count == 400)
    #expect(s.totalUsage() == usageBefore && s.hasEarlier)
    #expect(s.projectedMessages().first?["_index"].int == 40)
    let restored = s.prepend(pages[9], before: 40, revision: F.revision)
    #expect(restored && s.historyStart == 0 && s.totalUsage() == usageBefore)
    let compact = s.releaseOlderPages(rowHeads: { _ in [0, 399] }, returnBytes: 1)
    #expect(!compact && s.messages.count == 440)
    let bounded = s.releaseOlderPages(rowHeads: TranscriptProjector.rowHeads, returnBytes: 1)
    #expect(bounded && s.messages.count == 40 && s.totalUsage() == usageBefore)
    #expect(s.messages.first?["message_id"].string == "u400")
  }

  @Test func shortLiveTailProtectsNewestArchivePageButReleasesOlderOnes() {
    let tail = (400..<432).map { F.user("u\($0)", "recent") }.joined(separator: ",")
    var (s, _) = state(F.snapshot(seq: 1, messages: "[\(tail)]", start: 400))
    for n in (0..<10).reversed() {
      let page = ChatWire.Page(start: n * 40, messages: (0..<40).map {
        chatJSON(F.user("u\(n * 40 + $0)", "question"))
      }, usageBefore: .null)
      let accepted = s.prepend(page, before: page.start + 40, revision: F.revision)
      #expect(accepted)
    }
    let released = s.releaseOlderPages(rowHeads: TranscriptProjector.rowHeads)
    #expect(released && s.historyStart == 40 && s.messages.count == 392)
    let bounded = s.releaseOlderPages(rowHeads: TranscriptProjector.rowHeads, returnBytes: 1)
    #expect(bounded && s.historyStart == 360 && s.messages.count == 72)
    #expect(s.releasedHistory)
    _ = s.receive(F.snapshot(seq: 2, start: 80, revision: "new"))
    #expect(!s.releasedHistory)
  }

  @Test func collapsedWorkDoesNotEvictVisibleHistory() {
    let tail = (400..<440).map { F.user("u\($0)", "recent") }.joined(separator: ",")
    var (s, _) = state(F.snapshot(seq: 1, messages: "[\(tail)]", start: 400))
    let page = ChatWire.Page(start: 0, messages: (0..<400).map {
      chatJSON(F.assistant("a\($0)", "progress"))
    }, usageBefore: .null)
    let accepted = s.prepend(page, before: 400, revision: F.revision)
    #expect(accepted)
    #expect(TranscriptProjector.rowHeads(s.projectedMessages()).count == 42)
    let released = s.releaseOlderPages(rowHeads: TranscriptProjector.rowHeads)
    #expect(!released && s.historyStart == 0 && s.messages.count == 440)
  }

  @Test func sameRevisionSnapshotKeepsLoadedOlderRows() {
    var (s, _) = state(F.snapshot(seq: 1, messages: "[\(F.user("u2", "c"))]", start: 2))
    let page = ChatWire.page(
      chatJSON(
        #"{"start":0,"revision":"rev-1","messages":[\#(F.user("u0", "a")),\#(F.user("u1", "b"))]}"#),
      before: 2, revision: "rev-1")!
    let prepended = s.prepend(page, before: 2, revision: "rev-1")
    #expect(prepended)
    let epoch = s.epoch
    _ = s.receive(F.snapshot(seq: 5, messages: "[\(F.user("u3", "d"))]", start: 3))
    #expect(s.messages.map { $0["message_id"].string } == ["u0", "u1", "u2", "u3"])
    #expect(s.historyStart == 0 && s.epoch == epoch)
    _ = s.receive(
      F.snapshot(seq: 6, messages: "[\(F.user("u9", "z"))]", start: 3, revision: "rev-9"))
    #expect(s.messages.count == 1 && s.historyStart == 3 && s.epoch == epoch + 1)
  }

  @Test func pythonRunDeltasAttachToCallUntilStoredResult() {
    let rows = "[\(F.assistant("a1", "", calls: "[\(F.call("c1"))]"))]"
    var (s, _) = state(F.snapshot(seq: 1, messages: rows))
    let record =
      #"{"seq":1,"call_id":"k1","tool":"cat","args_preview":"x","status":"running","summary":"","started_at_ms":5,"duration_ms":null,"approval":"auto","diffs":[]}"#
    let updates = [
      #"{"kind":"started","background":false}"#,
      #"{"kind":"call_started","record":\#(record)}"#,
      #"{"kind":"stdout","text":"hello "}"#,
      #"{"kind":"stdout","text":"world"}"#,
      #"{"kind":"display","display":{"index":2,"kind":"table","path":"d2"}}"#,
      #"{"kind":"display","display":{"index":1,"kind":"chart","path":"d1"}}"#,
      #"{"kind":"finished","status":"completed"}"#,
    ]
    for (i, update) in updates.enumerated() {
      let effect11 = s.receive(
        F.delta(
          2 + i, "python_run_update", #""tool_call_id":"c1","run_id":"r1","update":\#(update)"#))
      #expect(effect11 == .none)
    }
    let live = s.projectedMessages()[0]["tool_calls"].array[0]["live_python"]
    #expect(live["status"].string == "finished" && live["finalStatus"].string == "completed")
    #expect(live["stdout"].string == "hello world" && live["calls"].array.count == 1)
    #expect(live["displays"].array.map { $0["index"].int } == [1, 2])
    #expect(s.runtimeJSON()["python_runs"]["c1"]["run_id"].string == "r1")
    let result =
      #"{"role":"tool","message_id":"t1","tool_call_id":"c1","content":"ok","python":{"run_id":"r1"}}"#
    _ = s.receive(F.delta(9, "message_added", #""index":1,"message":\#(result)"#))
    #expect(s.pythonRuns.isEmpty)
    #expect(s.messages[1]["extra"]["python"]["run_id"].string == "r1")
    #expect(s.projectedMessages()[0]["tool_calls"].array[0]["live_python"] == .null)
  }

  @Test func approvalsAndPauseReasonsAttachToMatchingCalls() {
    let rows = "[\(F.assistant("a1", "", calls: "[\(F.call("c1")),\(F.call("c2", "shell"))]"))]"
    var (s, _) = state(F.snapshot(seq: 1, messages: rows))
    _ = s.projectedMessages()
    let request =
      #"{"request_id":"q1","tool_call_id":"c1","run_id":"r1","call_id":"k1","tool_name":"shell","args_preview":"ls","command":"ls","rule":"ask","editing_tool":false,"created_at_ms":3}"#
    _ = s.receive(F.delta(2, "python_approval_requested", #""request":\#(request)"#))
    #expect(s.projectedMessages()[0]["tool_calls"].array[0]["python_approvals"].array.count == 1)
    _ = s.receive(
      F.delta(
        3, "pause_required",
        #""reasons":[{"type":"confirmation","tool_name":"shell","command":"rm","rule":"ask","tool_call_id":"c2","integr_config_path":null}]"#
      ))
    var calls = s.projectedMessages()[0]["tool_calls"].array
    #expect(calls[0]["python_approvals"].array.first?["request_id"].string == "q1")
    #expect(calls[1]["pending_approval"]["command"].string == "rm")
    #expect(s.sessionState == "paused" && s.paused)
    _ = s.receive(
      F.delta(4, "python_approval_resolved", #""request_id":"q1","decision":"allow_once""#))
    #expect(s.projectedMessages()[0]["tool_calls"].array[0]["python_approvals"] == .null)
    _ = s.receive(F.delta(5, "pause_cleared"))
    calls = s.projectedMessages()[0]["tool_calls"].array
    #expect(calls[0]["python_approvals"] == .null && calls[1]["pending_approval"] == .null)
    let effect12 = s.receive(
      F.delta(6, "python_approval_resolved", #""request_id":"q1","decision":"maybe""#))
    #expect(effect12 == .refresh)
  }

  @Test func truncationDropsRowsAndTheirRuns() {
    let rows = "[\(F.user("u0", "a")),\(F.assistant("a1", "", calls: "[\(F.call("c1"))]"))]"
    var (s, _) = state(F.snapshot(seq: 1, messages: rows))
    _ = s.receive(
      F.delta(
        2, "python_run_update",
        #""tool_call_id":"c1","run_id":"r1","update":{"kind":"started","background":true}"#))
    #expect(s.pythonRuns["c1"]?["status"].string == "background")
    _ = s.receive(F.delta(3, "messages_truncated", #""from_index":1"#))
    #expect(s.messages.count == 1 && s.pythonRuns.isEmpty)
  }

  @Test func runtimeAndThreadUpdatesMirrorWeb() {
    let extra =
      #","goal":{"content":"ship","active":true,"status":"active","progress":{"turns_used":1}},"settings_revision":"inc.0001""#
    var (s, _) = state(F.snapshot(seq: 1, extra: extra))
    #expect(s.settingsRevision == "inc.0001")
    _ = s.receive(
      F.delta(
        2, "runtime_updated",
        #""state":"error","error":"model failed","goal_turns_used":4,"goal_status":"paused""#))
    #expect(s.runtimeError == "model failed" && !s.busy)
    #expect(s.goal["progress"]["turns_used"].int == 4 && s.goal["status"].string == "paused")
    _ = s.receive(
      F.delta(3, "runtime_updated", #""state":"generating","goal_projection":{"goal":null}"#))
    #expect(s.busy && s.goal == .null && s.runtimeError == nil)
    _ = s.receive(
      F.delta(4, "thread_updated", #""model":"m2","mode":7,"settings_revision":"inc.0002""#))
    #expect(s.thread["model"].string == "m2" && s.thread["mode"] == .null)
    #expect(s.settingsRevision == "inc.0002")
    _ = s.receive(
      F.delta(5, "thread_updated", #""boost_reasoning":"yes","settings_revision":"inc.0003""#))
    #expect(s.settingsRevision == nil)
    _ = s.receive(
      F.delta(6, "thread_updated", #""boost_reasoning":true,"settings_revision":"inc.0004""#))
    #expect(s.settingsRevision == "inc.0004" && s.thread["boost_reasoning"].bool == true)
  }

  @Test func resetUnavailableAndRefreshingFollowBusContract() {
    var (s, _) = state(F.snapshot(seq: 1, messages: "[\(F.user("u1", "a"))]"))
    _ = s.receive(ChatFrame(type: "refreshing", payload: chatJSON(#"{"reason":"gap"}"#)))
    #expect(s.stale && s.messages.count == 1)
    let effect13 = s.receive(F.delta(2, "pause_cleared"))
    #expect(effect13 == .none)
    _ = s.receive(F.snapshot(seq: 5, messages: "[\(F.user("u1", "a"))]"))
    #expect(!s.stale)
    _ = s.receive(ChatFrame(type: "reset", payload: chatJSON(#"{"reason":"identity"}"#)))
    #expect(s.messages.isEmpty && !s.hasSnapshot && s.connectionError == nil)
    let unavailable = ChatFrame(
      type: "unavailable",
      payload: chatJSON(#"{"code":"unavailable","message":"Engine is starting."}"#))
    let effect14 = s.receive(unavailable)
    #expect(effect14 == .none)
    #expect(s.connectionError == "Engine is starting." && !s.hasSnapshot)
    _ = s.receive(F.snapshot(seq: 7))
    #expect(s.connectionError == nil && s.hasSnapshot && !s.stale)
    let notFound = ChatFrame(type: "unavailable", payload: chatJSON(#"{"code":"not_found"}"#))
    let effect15 = s.receive(notFound)
    #expect(effect15 == .open)
    let effect16 = s.receive(notFound)
    #expect(effect16 == .none)
    #expect(s.connectionError == "Chat stream unavailable (not_found).")
    _ = s.receive(ChatFrame(type: "reset", payload: .object(["reason": .string("identity")])))
    let afterRestart = s.receive(notFound)
    #expect(afterRestart == .open)
    s.detach()
    let afterUserRetry = s.receive(notFound)
    #expect(afterUserRetry == .open)
  }

  @Test func usageQueueAndAcksArePublished() {
    let usage =
      #"{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15,"cache_read_tokens":2}"#
    let rows = "[\(F.assistant("a1", "x", usage: usage)),\(F.assistant("a2", "y", usage: usage))]"
    var payload = F.snapshot(seq: 1, messages: rows, start: 2).payload
    payload["history"]["usage_before"] = chatJSON(
      #"{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2,"metering_usd":"bad"}"#)
    var s = ChatState(chatID: F.chatID)
    _ = s.receive(ChatFrame(type: "snapshot", payload: payload))
    #expect(s.usageBefore == .null)  // invalid usage_before is stripped like the web decoder
    let total = s.totalUsage()
    #expect(total["prompt_tokens"].int == 20 && total["cache_read_input_tokens"].int == 4)
    _ = s.receive(
      F.delta(
        2, "queue_updated",
        #""queue_size":1,"queued_items":[{"client_request_id":"q","priority":false,"command_type":"user_message","preview":"hi"}]"#
      ))
    _ = s.receive(F.delta(3, "ack", #""client_request_id":"q","accepted":true,"result":null"#))
    let runtime = s.runtimeJSON()
    #expect(runtime["queue_size"].int == 1 && runtime["queued_items"].array.count == 1)
    #expect(runtime["command_acks"]["q"]["accepted"].bool == true)
    #expect(runtime["history"]["start"].int == 2 && runtime["usage"]["total_tokens"].int == 30)
  }
}
