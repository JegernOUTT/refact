import Testing

@testable import RefactKit

@Suite struct ProjectionTests {
  @Test(arguments: [8, 69, 70, 768])
  func changedProseReusesHistory(count: Int) {
    let projector = TranscriptProjector()
    var messages = (0..<(count - 1)).map { TXF.user("u\($0)", "question") }
    messages.append(TXF.assistant("draft", "answer", [], ["_streaming": .bool(true)]))
    let retained = projector.snapshot(for: messages)
    let first = projector.rows(for: messages)
    #expect(retained.history.count == count - 1)
    for step in 1...3 {
      messages[count - 1]["content"] = TXF.s("answer \(step)")
      messages[count - 1]["usage"] = .object(["total_tokens": .number(Double(step))])
      let snapshot = projector.snapshot(for: messages)
      let shared = retained.history.withUnsafeBufferPointer { before in
        snapshot.history.withUnsafeBufferPointer { after in before.baseAddress == after.baseAddress }
      }
      #expect(shared)
      let current = projector.rows(for: messages)
      #expect(current == TranscriptProjector.project(messages))
      #expect(Array(snapshot) == current)
      #expect(projector.rows(for: messages) == current)
    }
    #expect(projector.fullProjectionCount == 1)
    #expect(first.last.flatMap(TXF.item)?.content == "answer")
    #expect(Array(retained) == first)
  }

  @Test func snapshotsTrackEmptyHiddenAndMalformedRows() {
    let projector = TranscriptProjector()
    let inputs: [[JSON]] = [
      [], [.null], [.object(["role": TXF.s("tool")])],
      [TXF.assistant("draft", "first")], [TXF.assistant("draft", "next")],
      [TXF.assistant("draft", "")], [TXF.assistant("draft", "", [], ["content": .array([])])],
      [TXF.user("u", "question"), TXF.assistant("draft", "answer"), .null], [],
    ]
    for messages in inputs {
      let expected = TranscriptProjector.project(messages)
      let snapshot = projector.snapshot(for: messages)
      #expect(snapshot.indices == expected.indices)
      #expect(snapshot.first == expected.first)
      #expect(snapshot.last == expected.last)
      #expect(Array(snapshot.reversed()) == Array(expected.reversed()))
      #expect(projector.rows(for: messages) == expected)
    }
  }

  @Test(arguments: ["content", "reasoning_content"])
  func longUnicodeDraftKeepsExactTextAndPriorSnapshots(field: String) {
    let projector = TranscriptProjector()
    let prefix = String(repeating: "🥇 test  \n", count: 2048)
    var messages = TXF.streaming(TXF.turn([TXF.assistant("draft", "answer")]))
    messages[1][field] = TXF.s(prefix + "é")
    let held = projector.rows(for: messages)
    for suffix in ["e\u{301}", "abc", "xyz", "xyz\n"] {
      let text = prefix + suffix
      messages[1][field] = TXF.s(text)
      let rows = projector.rows(for: messages)
      #expect(rows == TranscriptProjector.project(messages))
      let rendered = rows.last.flatMap(TXF.item)?.message[field].string
      #expect(rendered?.utf8.elementsEqual(text.utf8) == true)
    }
    let original = held.last.flatMap(TXF.item)?.message[field].string
    #expect(original?.utf8.elementsEqual((prefix + "é").utf8) == true)
    #expect(projector.fullProjectionCount == 1)
  }

  @Test(arguments: [0, 100])
  func visibilityAndGroupingChangesMatchFreshBuild(start: Int) {
    let projector = TranscriptProjector()
    let f = TXCalls()
    let calls = [f.call("cat"), f.call("tree")]
    var prefix = TXF.turn([TXF.assistant("a", "", calls)], TXF.results(calls))
    prefix[0]["_index"] = .number(Double(start))
    let tails = [
      TXF.assistant("b", ""),
      TXF.assistant("b", "", [], ["reasoning_content": TXF.s("thinking")]),
      TXF.assistant("b", "first", [], ["reasoning_content": TXF.s("thinking")]),
      TXF.assistant("b", "second", [], ["reasoning_content": TXF.s("more")]),
      TXF.assistant("b", "third"),
      TXF.assistant("b", "  "),
      TXF.assistant("b", "working", [f.call("python")]),
      TXF.assistant("b", "done", [], ["finish_reason": TXF.s("error")]),
      TXF.user("b", "new role"), TXF.assistant("b", "reply"),
      TXF.assistant("b", "reply", [], ["deferred_history_row": .bool(true)]),
    ]
    for tail in tails {
      let messages = prefix + [tail]
      let expected = TranscriptProjector.project(messages)
      #expect(Array(projector.snapshot(for: messages)) == expected)
      #expect(projector.rows(for: messages) == expected)
    }
  }

  @Test func duplicateSplitKeysDoNotLeaveAnEarlierCopyStale() {
    let projector = TranscriptProjector()
    var messages = [
      TXF.user("b:pre", "first"), TXF.user("b", "second"),
      TXF.assistant("b", "answer", [], ["reasoning_content": TXF.s("thinking")]),
    ]
    _ = projector.rows(for: messages)
    messages[2]["content"] = TXF.s("new answer")
    #expect(projector.rows(for: messages) == TranscriptProjector.project(messages))
  }

  @Test func prependingToolPairsDoesNotChangeTheRecentGroupingThreshold() {
    let f = TXCalls()
    let recent = TXF.turn([TXF.assistant("one", "First"), TXF.assistant("two", "Second"), TXF.assistant("last", "Last")])
    var page = recent
    page[0]["_index"] = .number(66)
    let prefix = (0..<33).flatMap { i -> [JSON] in
      let calls = [f.call("cat")]
      return [TXF.assistant("old-\(i)", "", calls)] + TXF.results(calls)
    }
    let before = TXF.shape(TranscriptProjector.project(page))
    #expect(before == ["u1", "run[one,two]", "last"])
    #expect(TXF.shape(TranscriptProjector.project(prefix + recent)).suffix(before.count) == before[...])
  }

  @Test func identicalIDsAndCountsDoNotHideOlderChanges() {
    let projector = TranscriptProjector()
    let call = TXCalls().call("python")
    var messages = TXF.turn([TXF.assistant("a", "", [call])], TXF.results([call]), [TXF.assistant("b", "ok")])
    let held = projector.snapshot(for: messages)
    let original = TranscriptProjector.project(messages)
    messages[2]["content"] = TXF.s("updated result")
    messages[3]["content"] = TXF.s("ok!")
    #expect(Array(projector.snapshot(for: messages)) == TranscriptProjector.project(messages))
    #expect(projector.fullProjectionCount == 2)
    #expect(projector.rows(for: messages) == TranscriptProjector.project(messages))
    messages[0]["_index"] = .number(99)
    #expect(projector.rows(for: messages) == TranscriptProjector.project(messages))
    var live = call
    live["live_python"] = .object(["stdout": TXF.s("progress")])
    messages[1]["tool_calls"] = .array([live])
    #expect(projector.rows(for: messages) == TranscriptProjector.project(messages))
    messages.insert(TXF.user("older", "before"), at: 0)
    #expect(projector.rows(for: messages) == TranscriptProjector.project(messages))
    messages.removeLast()
    #expect(projector.rows(for: messages) == TranscriptProjector.project(messages))
    #expect(projector.rows(for: []).isEmpty)
    #expect(Array(held) == original)
  }
}
