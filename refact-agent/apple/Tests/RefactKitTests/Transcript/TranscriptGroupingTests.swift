import Foundation
import Testing

@testable import RefactKit

// Ported from gui/src/components/ChatContent/toolRunGroups.test.ts (segmentation, long
// histories, notices, peer mail, deliveries and subagent launches).

@Suite struct TranscriptSegmentationTests {
  @Test func groupsTwoCallsBetweenProseAndSplitsTheProseMessage() {
    let f = TXCalls()
    let first = [f.call("cat", ["paths": TXF.s("a.ts")]), f.call("tree")]
    let rows = TXF.group(TXF.turn([TXF.assistant("a1", "Looking around", first)], TXF.results(first), [TXF.assistant("a2", "Done")]))
    #expect(TXF.shape(rows) == ["u1", "a1", "run[a1:post]", "a2"])
    #expect(TXF.item(rows[1])?.view?.prose == true)
  }

  @Test func putsReasoningOfAProseMessageIntoThePrecedingSegment() {
    let f = TXCalls()
    let first = [f.call("cat"), f.call("tree")]
    let rows = TXF.group(TXF.turn(
      [TXF.assistant("a1", "", first)], TXF.results(first),
      [TXF.assistant("a2", "Answer", [], ["reasoning_content": TXF.s("thinking")])]))
    #expect(TXF.shape(rows) == ["u1", "run[a1,a2:pre]", "a2"])
    let prose = TXF.item(rows[2])?.view
    #expect(prose?.prose == true)
    #expect(prose?.reasoning == false)
    #expect(prose?.footer == true)
  }

  @Test func keepsASingleCallSegmentUngroupedAndUnsplit() {
    let f = TXCalls()
    let only = [f.call("cat")]
    let messages = TXF.turn([TXF.assistant("a1", "Reading", only)], TXF.results(only), [TXF.assistant("a2", "Done")])
    let built = TranscriptBuilder.build(messages)
    let rows = TranscriptGrouping.group(built)
    #expect(TXF.shape(rows) == ["u1", "a1", "a2"])
    #expect(rows[1] == .item(built[1]))
  }

  @Test(arguments: [false, true])
  func collapsesCompletedScriptsBeforeTheLiveOperation(streaming: Bool) {
    let f = TXCalls()
    let work = { (id: String) in TXF.assistant(id, "", [f.call("python", ["description": TXF.s(id)])]) }
    let rows = TXF.group(TXF.turn([work("one"), work("two"), work("three")]), streaming: streaming)
    #expect(TXF.shape(rows) == ["u1", "run[one,two]", "three"])
  }

  @Test func doesNotFoldCallsFromTheLatestAssistantMessage() {
    let f = TXCalls()
    let first = [f.call("cat"), f.call("tree")]
    let messages = TXF.streaming(TXF.turn([TXF.assistant("a1", "", first)], TXF.results(first)))
    let built = TranscriptBuilder.build(messages)
    let rows = TranscriptGrouping.group(built)
    #expect(TXF.shape(rows) == ["u1", "a1"])
    #expect(rows[1] == .item(built[1]))
  }

  @Test func foldsCompletedCallsThroughNoticesButLeavesTheCurrentThought() {
    let f = TXCalls()
    let tools = [f.call("python")]
    let rows = TXF.group(TXF.turn(
      [TXF.assistant("first", "", tools)], TXF.results(tools), [TXF.notice("event", "Context refreshed")],
      [TXF.assistant("thinking", "", [], ["reasoning_content": TXF.s("Inspecting")])],
      [TXF.notice("late", "Another update")]), streaming: true)
    #expect(TXF.shape(rows) == ["u1", "run[first,event]", "thinking", "late"])
  }

  @Test func countsCallsAcrossAssistantMessagesAndServerTools() {
    let f = TXCalls()
    let one = [f.call("cat")]
    let two = [f.call("tree")]
    let rows = TXF.group(TXF.turn(
      [TXF.assistant("a1", "", one)], TXF.results(one), [TXF.assistant("a2", "", two)], TXF.results(two),
      [TXF.assistant("a3", "Done")]))
    #expect(TXF.shape(rows) == ["u1", "run[a1,a2]", "a3"])
    let server = TXF.group(TXF.turn([
      TXF.assistant("s1", "", [], ["server_executed_tools": .array([f.call("web_search")])]),
      TXF.assistant("s2", "", [f.call("cat")]), TXF.assistant("s3", "Done"),
    ]))
    #expect(TXF.shape(server) == ["u1", "run[s1,s2]", "s3"])
  }

  @Test func doesNotCountReasoningTowardTheThreshold() {
    let f = TXCalls()
    let one = [f.call("cat")]
    let rows = TXF.group(TXF.turn(
      [TXF.assistant("a1", "", one, ["reasoning_content": TXF.s("hmm")])], TXF.results(one),
      [TXF.assistant("a2", "Done", [], ["reasoning_content": TXF.s("more")])]))
    #expect(TXF.shape(rows) == ["u1", "a1", "a2"])
  }

  @Test func splitsSegmentsAtStaticBreakersAndRendersThemStandalone() {
    let f = TXCalls()
    let calls = [f.call("cat"), f.call("tree"), f.call("t_ask", ["questions": .array([])]), f.call("glob"), f.call("web")]
    let rows = TXF.group(TXF.turn([TXF.assistant("a1", "", calls)], TXF.results(calls), [TXF.assistant("a2", "Done")]))
    #expect(TXF.shape(rows) == ["u1", "run[a1]", "a1:post:1", "run[a1:post:2]", "a2"])
    #expect(TXF.viewCallNames(rows[2]) == ["t_ask"])
  }

  @Test func endsASegmentAtUserMessages() {
    let f = TXCalls()
    let first = [f.call("cat"), f.call("tree")]
    let rows = TXF.group(TXF.turn([TXF.assistant("a1", "", first)], TXF.results(first), [TXF.user("u2", "stop")]))
    #expect(TXF.shape(rows) == ["u1", "run[a1]", "u2"])
  }

  @Test func recomputationIsStable() {
    let f = TXCalls()
    let first = [f.call("cat"), f.call("tree")]
    let messages = TXF.turn([TXF.assistant("a1", "", first)], TXF.results(first), [TXF.assistant("a2", "Done")])
    #expect(TXF.group(messages) == TXF.group(messages))
    let projector = TranscriptProjector()
    #expect(projector.rows(for: messages) == TXF.group(messages))
  }

  @Test func keepsCorrelatedPythonPatchesInsideTheScript() {
    let f = TXCalls()
    let script = f.call("python")
    let patch = TXF.diffChunk("edit.ts", "new text")
    let other = TXF.diffChunk("other.ts", "other text")
    let items = TranscriptBuilder.build(TXF.turn(
      [TXF.assistant("work", "", [script])], TXF.results([script]),
      [.object(["role": TXF.s("diff"), "tool_call_id": script["id"], "content": .array([patch])])],
      [.object(["role": TXF.s("diff"), "tool_call_id": TXF.s("other"), "content": .array([other])])]))
    #expect(items[1].diffsByCall[script["id"].string ?? ""] == [patch])
    #expect(items[2].kind == .diffGroup)
    #expect(items[2].parts.flatMap { $0["content"].array } == [other])
  }

  @Test func includesDiffAttachmentsThatFollowAssistantWork() {
    let f = TXCalls()
    let calls = [f.call("mv", ["source": TXF.s("a"), "destination": TXF.s("b")]), f.call("cat")]
    let rows = TXF.group(TXF.turn(
      [TXF.assistant("a1", "", calls)], TXF.results(calls),
      [.object(["role": TXF.s("diff"), "tool_call_id": TXF.s("other"), "message_id": TXF.s("d1"),
        "content": .array([TXF.diffChunk("x.ts", "a\n")])])],
      [TXF.assistant("a2", "Done")]))
    #expect(TXF.shape(rows) == ["u1", "run[a1,diffs-a1]", "a2"])
  }
}

@Suite struct TranscriptLongHistoryTests {
  @Test func retainsRequestsAndFinalProseWhileFoldingIntermediateWork() {
    let f = TXCalls()
    let agent = f.call("agent_message", ["to": TXF.s("parent"), "text": TXF.s("Ready")])
    let script = f.call("python", ["description": TXF.s("Check the import graph")])
    let progress = (0..<65).map { TXF.assistant("progress\($0)", "Step \($0)") }
    let messages = TXF.turn(
      [TXF.assistant("plan", "First I'll inspect the dependencies.", [agent], ["reasoning_content": TXF.s("Look for a cycle")])],
      TXF.results([agent]), [TXF.notice("mail", "[message from parent] Good call")],
      [TXF.assistant("thought", "", [], ["reasoning_content": TXF.s("Check both directions")])],
      [TXF.assistant("check", "", [script])], TXF.results([script]), [TXF.assistant("reply", "No cycle.")],
      [TXF.notice("late1", "Review complete"), TXF.notice("late2", "Idle"), TXF.user("u2", "Next request")],
      progress, [TXF.assistant("second", "Done")])
    let display = TranscriptBuilder.build(messages)
    let rows = TranscriptGrouping.group(display)
    #expect(Array(TXF.shape(rows).prefix(5)) == ["u1", "run[plan,mail,thought,check]", "reply", "run[late1,late2]", "u2"])
    #expect(rows.count == 7)
    #expect(rows.last?.id == "second")
    let run = TXF.runs(rows)[0]
    #expect(run.merged)
    #expect(run.members[0].view?.reasoning == true)
    #expect(run.members[0].view?.prose == true)
    #expect(run.members[0].view?.calls.map(\.id) == [agent["id"].string ?? ""])
    #expect(run.calls.map(\.id) == [agent["id"].string ?? "", script["id"].string ?? ""])
    let flattened = rows.flatMap { row -> [String] in
      if case .run(let run) = row { return run.members.map(\.key) }
      return [row.id]
    }
    #expect(flattened == display.map(\.key))
  }

  @Test func mergesAProgressCommentAttachedToATool() {
    let f = TXCalls()
    let messages = TXF.turn([
      TXF.assistant("one", "", [f.call("python")]), TXF.assistant("two", "I'll check", [f.call("python")]),
      TXF.assistant("live", "", [f.call("python")]),
    ])
    #expect(TXF.shape(TXF.group(messages, streaming: true)) == ["u1", "run[one,two]", "live"])
    #expect(TXF.shape(TXF.group(messages, streaming: true, size: 100)) == ["u1", "run[one,two]", "live"])
  }

  @Test func usesTheTotalHistoryAndTheHundredCallThreshold() {
    let messages = TXF.turn([TXF.assistant("one", "First"), TXF.assistant("two", "Second"), TXF.assistant("last", "Last")])
    let display = TranscriptBuilder.build(messages)
    #expect(TXF.shape(TranscriptGrouping.group(display, historySize: 69)) == ["u1", "one", "two", "last"])
    #expect(TXF.shape(TranscriptGrouping.group(display, historySize: 70)) == ["u1", "run[one,two]", "last"])
    let f = TXCalls()
    let many = (0..<100).map { _ in f.call("cat") }
    let rows = TXF.group(TXF.turn([TXF.assistant("one", "First"), TXF.assistant("two", "", many), TXF.assistant("last", "Last")]))
    #expect(TXF.shape(rows) == ["u1", "run[one,two]", "last"])
  }

  @Test func keepsReportsAndRecoveryOutsideGroupedWork() {
    let f = TXCalls()
    let boundaries: [JSON] = [
      TXF.assistant("reply", "My answer"),
      TXF.assistant("report", "", [f.call("t_finish")]),
      TXF.assistant("finished", "", [], ["server_executed_tools": .array([f.call("agent_finish")])]),
      TXF.assistant("outbound", "Child report", [], [
        "extra": .object(["delivery_receipt": .object(["kind": TXF.s("subagent_finished"), "outcome": TXF.s("recorded")])]),
      ]),
      TXF.notice("result", "[background subagent finished]\nSummary:\nTests passed", [
        "source": TXF.s("agents.spawn"), "payload": .object(["agent_id": TXF.s("child"), "status": TXF.s("completed")]),
      ]),
      TXF.notice("verifier", "More evidence needed", ["subkind": TXF.s("verifier_report")]),
      TXF.assistant("questions", "", [f.call("ask_questions")]),
      TXF.assistant("ask", "", [f.call("agent_message", ["text": TXF.s("Ready?"), "expects_reply": .bool(true)])]),
      TXF.notice("question", "[subagent question] agent child asks: Which file?", ["source": TXF.s("agents.notice")]),
      TXF.notice("approval", "Allow?", ["source": TXF.s("agents.approval")]),
      TXF.notice("failed", "Build failed", ["subkind": TXF.s("process_completed"), "payload": .object(["exit_code": .number(1)])]),
      TXF.notice("cancelled", "Stopped", ["subkind": TXF.s("cancellation_note")]),
      TXF.assistant("aborted", "Partial", [], ["finish_reason": TXF.s("abort")]),
      .object(["role": TXF.s("error"), "content": TXF.s("Provider failed"), "message_id": TXF.s("error")]),
      TXF.user("u2", "More"),
    ]
    let rows = TXF.group(TXF.turn([TXF.assistant("work", "Checking"), TXF.notice("update", "reviewing")], boundaries), size: 100)
    #expect(TXF.shape(rows) == [
      "u1", "run[work,update]", "reply", "report", "finished",
      "run[outbound,result,verifier,questions,ask,question,approval,failed,cancelled]", "aborted",
      "run[error]", "u2",
    ])
  }

  @Test(arguments: [false, true])
  func leavesTheStreamingTailVisibleButFoldsLateNotices(streaming: Bool) {
    let f = TXCalls()
    let messages = TXF.turn([
      TXF.assistant("one", "First"), TXF.notice("update", "reviewing"), TXF.assistant("last", "Working"),
      TXF.assistant("live", "", [f.call("cat"), f.call("tree")], ["reasoning_content": TXF.s("Still checking")]),
      TXF.notice("late1", "Late"), TXF.notice("late2", "Later"),
    ])
    #expect(TXF.shape(TXF.group(messages, streaming: streaming, size: 100)) == [
      "u1", "run[one,update]", "last", "live", "run[late1,late2]",
    ])
  }

  @Test func treatsSuccessfulJobReceiptsAsWorkButKeepsRealAuthorsAndFailedJobs() {
    let job: [String: JSON] = [
      "job_id": TXF.s("j"), "chat_id": TXF.s("thread"), "tool_call_id": TXF.s("c"), "tool_name": TXF.s("python"),
      "model": TXF.s("model"), "turn_id": TXF.s("turn"), "status": TXF.s("succeeded"),
    ]
    var failedJob = job
    failedJob["status"] = TXF.s("failed")
    let receipt = TXF.user("receipt", "Result", ["extra": .object(["tool_job": .object(job)])])
    let failed = TXF.user("failed", "Result", ["extra": .object(["tool_job": .object(failedJob)])])
    var authored = TXF.user("human", "Result", ["extra": .object(["tool_job": .object(job)])])
    authored["author"] = .object(["id": TXF.s("u"), "name": TXF.s("Me"), "at_ms": .number(42)])
    #expect(!TranscriptGrouping.isGenuineRequest(receipt))
    #expect(!TranscriptGrouping.isGenuineRequest(failed))
    #expect(TranscriptGrouping.isGenuineRequest(authored))
    #expect(TranscriptGrouping.isGenuineRequest(TXF.user("x", "R", ["extra": .object(["tool_job": .object(["status": TXF.s("succeeded")])])])))
    let rows = TXF.group(TXF.turn([TXF.assistant("one", "Pending"), receipt, TXF.assistant("a", "Done"), failed, authored]), size: 100)
    #expect(TXF.shape(rows) == ["u1", "run[one,receipt]", "a", "failed", "human"])
  }
}

@Suite struct TranscriptBoundaryTests {
  static let citations: JSON = .array([.object([
    "type": TXF.s("web_search_result_location"), "cited_text": TXF.s("x"), "url": TXF.s("https://example.com"),
    "title": TXF.s("Example"),
  ])])

  @Test func keepsACitationsOnlyAssistantVisibleAsABoundary() {
    let f = TXCalls()
    let first = [f.call("cat"), f.call("tree")]
    let messages = TXF.turn([TXF.assistant("a1", "", first)], TXF.results(first),
      [TXF.assistant("c1", "", [], ["citations": Self.citations]), TXF.assistant("a2", "Done")])
    let built = TranscriptBuilder.build(messages)
    let rows = TranscriptGrouping.group(built)
    #expect(TXF.shape(rows) == ["u1", "run[a1]", "c1", "a2"])
    #expect(rows[2] == .item(built[2]))
  }

  @Test func keepsCitationsOfAToolBearingMessageOutOfTheGroup() {
    let f = TXCalls()
    let calls = [f.call("cat"), f.call("tree")]
    let rows = TXF.group(TXF.turn([TXF.assistant("c1", "", calls, ["citations": Self.citations])], TXF.results(calls),
      [TXF.assistant("a2", "Done")]))
    #expect(TXF.shape(rows) == ["u1", "c1", "run[c1:post]", "a2"])
    #expect(TXF.item(rows[1])?.view?.sources == true)
    #expect(TXF.item(rows[1])?.view?.calls.isEmpty == true)
  }

  @Test func splitsServerExecutedBreakersOutOfGroupsInRenderOrder() {
    let f = TXCalls()
    func server(_ call: JSON, _ id: String) -> JSON {
      var copy = call
      copy["id"] = TXF.s(id)
      return copy
    }
    let servers = [server(f.call("web_search"), "srvtoolu_1"), server(f.call("t_ask", ["questions": .array([])]), "srvtoolu_2"),
      server(f.call("web_search"), "srvtoolu_3")]
    let client = [f.call("cat")]
    let rows = TXF.group(TXF.turn([TXF.assistant("s1", "", client, ["server_executed_tools": .array(servers)])],
      TXF.results(client), [TXF.assistant("s2", "Done")]))
    #expect(TXF.shape(rows) == ["u1", "s1", "s1:post:1", "run[s1:post:2]", "s2"])
    #expect(TXF.item(rows[1])?.view?.calls.map(\.id) == ["srvtoolu_1"])
    #expect(TXF.item(rows[2])?.view?.calls.map(\.id) == ["srvtoolu_2"])
    #expect(TXF.runs(rows)[0].calls.map(\.id) == ["srvtoolu_3", client[0]["id"].string ?? ""])
  }

  @Test func movesServerToolsOfASplitProseMessageIntoTheGroupFirst() {
    let f = TXCalls()
    var search = f.call("web_search")
    search["id"] = TXF.s("srvtoolu_9")
    let client = [f.call("cat"), f.call("tree")]
    let rows = TXF.group(TXF.turn([TXF.assistant("s1", "Searching", client, ["server_executed_tools": .array([search])])],
      TXF.results(client), [TXF.assistant("s2", "Done")]))
    #expect(TXF.runs(rows)[0].calls.map(\.id) == ["srvtoolu_9"] + client.map { $0["id"].string ?? "" })
  }

  @Test(arguments: ["interrupted", "_ui_only"])
  func keepsInterruptedAssistantMessagesWhole(flag: String) {
    let f = TXCalls()
    let calls = [f.call("cat"), f.call("tree")]
    let messages = TXF.turn([TXF.assistant("i1", "Partial answer", calls, ["extra": .object([flag: .bool(true)])])],
      TXF.results(calls), [TXF.assistant("a2", "Done")])
    let built = TranscriptBuilder.build(messages)
    let rows = TranscriptGrouping.group(built)
    #expect(TXF.shape(rows) == ["u1", "i1", "a2"])
    #expect(rows[1] == .item(built[1]))
  }

  @Test func rendersEveryGroupMemberAsAProseFreeView() {
    let f = TXCalls()
    let one = [f.call("cat")]
    let two = [f.call("tree"), f.call("glob")]
    let run = TXF.runs(TXF.group(TXF.turn([TXF.assistant("a1", "", one)], TXF.results(one), [TXF.assistant("a2", "", two)],
      TXF.results(two), [TXF.assistant("a3", "Done")])))[0]
    #expect(run.members.map { $0.view?.prose } == [false, false])
    #expect(run.members.map { $0.view?.footer } == [true, true])
    #expect(run.members[1].view?.calls.map(\.id) == two.map { $0["id"].string ?? "" })
  }

  @Test func treatsAnInterruptedMessageAsASegmentBoundary() {
    let f = TXCalls()
    let one = [f.call("cat"), f.call("tree")]
    let two = [f.call("glob"), f.call("web")]
    let rows = TXF.group(TXF.turn([TXF.assistant("a1", "", one)], TXF.results(one),
      [TXF.assistant("i1", "", two, ["extra": .object(["interrupted": .bool(true)])])], TXF.results(two),
      [TXF.assistant("a2", "Done")]))
    #expect(TXF.shape(rows) == ["u1", "run[a1]", "i1", "a2"])
  }
}

@Suite struct TranscriptNoticeTests {
  static let memories: JSON = .object([
    "role": TXF.s("context_file"), "message_id": TXF.s("ctx1"), "tool_call_id": TXF.s("knowledge_enrichment"),
    "content": .array([.object(["file_name": TXF.s("notes.md"), "file_content": TXF.s("Prefer pnpm"), "line1": .number(1), "line2": .number(1)])]),
  ])

  @Test(arguments: [true, false])
  func groupsInterleavedNoticesAroundAMessage(submitted: Bool) {
    let f = TXCalls()
    let args: [String: JSON] = submitted ? ["to": TXF.s("bgagent-1"), "text": TXF.s("Use main")] : ["to": TXF.s("bgagent-1")]
    let first = [f.call("agent_message", args), f.call("agents_overview")]
    let waitOne = [f.call("wait", ["target": .object(["kind": TXF.s("agents")])])]
    let waitTwo = [f.call("wait", ["target": .object(["kind": TXF.s("agents")])])]
    let rows = TXF.group(TXF.turn(
      [TXF.notice("e1", "[subagent question] bgagent-1 asks: which branch?"), TXF.notice("e2", "Lifecycle: bgagent-2 failed")],
      [TXF.assistant("a1", "", first)], TXF.results(first),
      [TXF.notice("e3", "User approved 1 tool call (once)", ["subkind": TXF.s("tool_decision"), "source": TXF.s("agents.approval")])],
      [TXF.assistant("a2", "", waitOne)], TXF.results(waitOne),
      [TXF.notice("e4", "Goal pursuit nudge", ["source": TXF.s("chat.goal_monitor")])],
      [TXF.assistant("a3", "", [], ["reasoning_content": TXF.s("Both agents are idle")])],
      [TXF.assistant("a4", "", waitTwo)], TXF.results(waitTwo), [TXF.assistant("a5", "All agents finished.")]))
    if submitted {
      #expect(TXF.shape(rows) == ["u1", "run[e1,e2]", "a1", "run[a1:post:1,e3,a2,e4,a3,a4]", "a5"])
      #expect(TXF.runText(TXF.runs(rows)[0]) == "Received 2 notices")
      #expect(TXF.item(rows[2])?.view?.calls.map(\.id) == [first[0]["id"].string ?? ""])
      #expect(TXF.runText(TXF.runs(rows)[1]) == "Checked agents 1× · Waited 2× · Received 2 notices")
    } else {
      #expect(TXF.shape(rows) == ["u1", "run[e1,e2,a1,e3,a2,e4,a3,a4]", "a5"])
      #expect(TXF.runText(TXF.runs(rows)[0]) == "Sent 1 message · Checked agents 1× · Waited 2× · Received 4 notices")
    }
  }

  @Test func groupsANoticesOnlySegment() {
    let rows = TXF.group(TXF.turn([TXF.notice("e1", "Subagent finished"), TXF.notice("e2", "Subagent stopped"),
      TXF.notice("e3", "Process finished"), TXF.assistant("a1", "Summary")]))
    #expect(TXF.shape(rows) == ["u1", "run[e1,e2,e3]", "a1"])
    #expect(TXF.runText(TXF.runs(rows)[0]) == "Received 3 notices")
  }

  @Test func keepsASingleNoticeAsAPlainRow() {
    let rows = TXF.group(TXF.turn([TXF.notice("e1", "Subagent finished"), TXF.assistant("a1", "Done")]))
    #expect(TXF.shape(rows) == ["u1", "e1", "a1"])
  }

  @Test func countsOneCallAndOneNoticeAsTwoSteps() {
    let f = TXCalls()
    let one = [f.call("cat", ["paths": TXF.s("a.ts")])]
    let rows = TXF.group(TXF.turn([TXF.assistant("a1", "", one)], TXF.results(one),
      [TXF.notice("e1", "Subagent finished"), TXF.assistant("a2", "Done")]))
    #expect(TXF.shape(rows) == ["u1", "run[a1,e1]", "a2"])
    #expect(TXF.runText(TXF.runs(rows)[0]) == "Read 1 file · Received 1 notice")
  }

  @Test(arguments: [0, 300])
  func foldsContextAndPastFailuresIncludingDeferredRows(size: Int) {
    var memories3 = Self.memories
    memories3["message_id"] = TXF.s("ctx3")
    let messages = TXF.turn([
      Self.memories,
      .object(["role": TXF.s("error"), "message_id": TXF.s("e1"), "content": TXF.s("Failed"), "repeat_count": .number(2)]),
      .object(["role": TXF.s("error"), "message_id": TXF.s("e2"), "content": TXF.s(""), "deferred_output": .bool(true)]),
      TXF.assistant("a1", "Partial", [], ["finish_reason": TXF.s("error")]),
      .object(["role": TXF.s("context_file"), "message_id": TXF.s("ctx2"), "content": .array([]), "deferred_output": .bool(true)]),
      TXF.assistant("reply", "Done"), memories3,
    ])
    let rows = TXF.group(messages, size: size)
    #expect(TXF.shape(rows) == ["u1", "run[ctx1,e1,e2,a1,ctx2]", "reply", "run[ctx3]"])
    let run = TXF.runs(rows)[0]
    #expect(TranscriptRunSummaries.summarize([], cards: run.cards, run: run).failed == 4)
  }

  @Test func foldsToolJobResultsContextCompressionAndSkillsAsNotices() {
    let f = TXCalls()
    let one = [f.call("cat", ["paths": TXF.s("a.ts")])]
    let job = TXF.json(#"""
      {"role":"event","content":"## Native completed output","subkind":"system_notice","source":"tool_job.completed",
       "message_id":"tool_job:job:2:0","extra":{"event":{"subkind":"system_notice","source":"tool_job.completed",
       "payload":{"actor":"tool_completion","job_id":"job"}},"tool_job_result":{"actor":"tool_completion","job_id":"job",
       "revision":2,"tool_name":"code_health","tool_call_id":"call","original_role":"tool"},
       "delivery":{"source":"tool_job.completed","id":"tool_job:job:2"}}}
      """#)
    let rows = TXF.group(TXF.turn([TXF.assistant("a1", "", one)], TXF.results(one), [
      Self.memories, .object(["role": TXF.s("summarization"), "message_id": TXF.s("sum1"), "content": TXF.s("Earlier turns were summarized")]),
      .object(["role": TXF.s("cd_instruction"), "message_id": TXF.s("skill1"), "content": TXF.s("💿 SKILL_ACTIVATED {\"name\":\"review\"}\nReview the diff")]),
      job, TXF.assistant("a2", "Done"),
    ]))
    #expect(TXF.shape(rows) == ["u1", "run[a1,ctx1,sum1,skill1,tool_job:job:2:0]", "a2"])
    #expect(TXF.runs(rows)[0].members.map(\.kind) == [.assistant, .contextFiles, .summarization, .skillActivated, .toolJobResult])
    #expect(TXF.runText(TXF.runs(rows)[0]) == "Read 1 file · Received 4 notices")
  }

  @Test func countsAStandaloneDiffGroupAsEdits() {
    let rows = TXF.group(TXF.turn([
      TXF.notice("e1", "Patch applied by a subagent"),
      .object(["role": TXF.s("diff"), "content": .array([TXF.diffChunk("x.ts", "a\nb\n", "c\n")]), "tool_call_id": TXF.s("other"),
        "message_id": TXF.s("d1")]),
      TXF.assistant("a1", "Done"),
    ]))
    #expect(TXF.shape(rows) == ["u1", "run[e1,diffs-d1]", "a1"])
    #expect(TXF.runText(TXF.runs(rows)[0]) == "Edited 1 file +2 −1 · Received 1 notice")
  }

  @Test(arguments: [
    TXF.user("b1", "Hold on"),
    JSON.object(["role": TXF.s("plain_text"), "content": TXF.s("Note"), "message_id": TXF.s("b1")]),
    JSON.object(["role": TXF.s("system"), "content": TXF.s("Rules"), "message_id": TXF.s("b1")]),
    JSON.object(["role": TXF.s("plain_text"), "content": TXF.s("## Skill Report: review\nAll good"), "message_id": TXF.s("b1")]),
    TXF.notice("b1", "Verifier: 2 of 3 criteria met", ["subkind": TXF.s("verifier_report"), "source": TXF.s("goal.verifier")]),
  ])
  func keepsVisibleBoundariesBetweenToolRuns(boundary: JSON) {
    let f = TXCalls()
    let one = [f.call("cat")]
    let two = [f.call("tree")]
    let rows = TXF.group(TXF.turn([TXF.assistant("a1", "", one)], TXF.results(one), [TXF.notice("e1", "First notice"), boundary,
      TXF.notice("e2", "Second notice"), TXF.assistant("a2", "", two)], TXF.results(two), [TXF.assistant("a3", "Done")]))
    #expect(TXF.shape(rows) == ["u1", "run[a1,e1]", "b1", "run[e2,a2]", "a3"])
  }

  @Test(arguments: ["task_done", "agent_finish", "ask_questions", "t_finish", "t_ask"])
  func rendersFinalReportsAndQuestionsStandalone(name: String) {
    let f = TXCalls()
    let before = [f.call("cat"), f.call("tree")]
    let breaker = [f.call(name)]
    let after = [f.call("glob"), f.call("web")]
    let rows = TXF.group(TXF.turn([TXF.assistant("a1", "", before)], TXF.results(before), [TXF.notice("e1", "Subagent finished")],
      [TXF.assistant("a2", "", breaker)], TXF.results(breaker), [TXF.notice("e2", "Subagent stopped")],
      [TXF.assistant("a3", "", after)], TXF.results(after), [TXF.assistant("a4", "Done")]))
    #expect(TXF.shape(rows) == ["u1", "run[a1,e1]", "a2", "run[e2,a3]", "a4"])
    #expect(TXF.item(rows[2])?.visibleCalls.map(\.rawName) == [name])
  }

  @Test func keepsNoticesAfterTheFinalProseVisibleUntilTheNextBoundary() {
    let messages = TXF.turn([TXF.assistant("a1", "Done"), TXF.notice("e1", "Late notice"), TXF.notice("e2", "Later notice")])
    #expect(TXF.shape(TXF.group(messages)) == ["u1", "a1", "e1", "e2"])
    #expect(TXF.shape(TXF.group(messages + [TXF.user("u2", "Thanks")])) == ["u1", "a1", "run[e1,e2]", "u2"])
  }

  @Test func keepsALiveToolSegmentWithTrailingNoticesUngrouped() {
    let f = TXCalls()
    let first = [f.call("cat"), f.call("tree")]
    let rows = TXF.group(TXF.turn([TXF.assistant("a1", "", first)], TXF.results(first), [TXF.notice("e1", "Subagent finished")]),
      streaming: true)
    #expect(TXF.shape(rows) == ["u1", "a1", "e1"])
  }

  @Test func keysAGroupThatStartsWithANoticeByThatNotice() {
    let f = TXCalls()
    let one = [f.call("cat")]
    let messages = TXF.turn([TXF.notice("e1", "Subagent finished"), TXF.assistant("a1", "", one)], TXF.results(one),
      [TXF.assistant("a2", "Done")])
    let rows = TXF.group(messages)
    #expect(TXF.shape(rows) == ["u1", "run[e1,a1]", "a2"])
    #expect(rows[1].id == "run:e1")
    #expect(TXF.group(messages + [TXF.user("u2", "More")])[1].id == "run:e1")
  }
}

@Suite struct TranscriptPeerMailTests {
  static func mail(_ id: String, _ mail: JSON? = nil, source: String = "chat.mail") -> JSON {
    TXF.notice(id, "[request from fern-27] please review the plan", [
      "source": TXF.s(source),
      "payload": .object(["mail": mail ?? .object([
        "from_chat": TXF.s("chat-7"), "from_alias": TXF.s("fern-27"), "kind": TXF.s("request"), "request_id": TXF.s("req-1"),
      ])]),
    ])
  }

  @Test func keepsRealMailBetweenToolRunsAsOneStandaloneRow() {
    let f = TXCalls()
    let before = [f.call("cat", ["paths": TXF.s("a.ts")]), f.call("tree")]
    let after = [f.call("glob"), f.call("web")]
    let rows = TXF.group(TXF.turn([TXF.assistant("a1", "", before)], TXF.results(before), [Self.mail("m1")],
      [TXF.assistant("a2", "", after)], TXF.results(after), [TXF.assistant("a3", "Done")]))
    #expect(TXF.shape(rows) == ["u1", "run[a1]", "m1", "run[a2]", "a3"])
    #expect(TXF.runText(TXF.runs(rows)[0]) == "Read 1 file · Searched 1×")
    #expect(TXF.runText(TXF.runs(rows)[1]) == "Searched 1× · Browsed 1×")
  }

  @Test(arguments: [
    TXF.notice("x1", "[request from fern-27] please review the plan"),
    TranscriptPeerMailTests.mail("x1", source: "chat.mail.forged"),
    TranscriptPeerMailTests.mail("x1", .object(["from_alias": TXF.s("fern-27"), "kind": TXF.s("request")])),
    TranscriptPeerMailTests.mail("x1", .object(["from_chat": TXF.s("  ")])),
    TranscriptPeerMailTests.mail("x1", TXF.s("from_chat: chat-7")),
  ])
  func groupsMailLikeNoticesAsOrdinaryNotices(event: JSON) {
    let f = TXCalls()
    let before = [f.call("cat", ["paths": TXF.s("a.ts")]), f.call("tree")]
    let after = [f.call("glob"), f.call("web")]
    let rows = TXF.group(TXF.turn([TXF.assistant("a1", "", before)], TXF.results(before), [event],
      [TXF.assistant("a2", "", after)], TXF.results(after), [TXF.assistant("a3", "Done")]))
    #expect(TXF.shape(rows) == ["u1", "run[a1,x1,a2]", "a3"])
    #expect(TXF.runText(TXF.runs(rows)[0]) == "Read 1 file · Searched 2× · Browsed 1× · Received 1 notice")
  }
}

@Suite struct TranscriptDeliveryAndLaunchTests {
  static let launch: [String: JSON] = [
    "task": TXF.s("Audit the parser for unchecked indexes"), "expected_result": TXF.s("Findings with evidence"),
  ]

  @Test(arguments: [
    ("agent_message", ["to": TXF.s("parent"), "text": TXF.s("Ready?")]),
    ("t_agent_message", ["to": TXF.s("child"), "text": TXF.s("Ready?")]),
    ("agent_steer", ["card_id": TXF.s("T-1"), "message": TXF.s("Pause")]),
    ("task_broadcast", ["message": TXF.s("Pause")]),
  ] as [(String, [String: JSON])])
  func keepsADeliveryOnceBetweenIndependentGroups(name: String, args: [String: JSON]) {
    let f = TXCalls()
    let delivery = f.call(name, args)
    let calls = [f.call("cat"), f.call("tree"), delivery, f.call("glob"), f.call("web")]
    let start = TXF.turn([TXF.assistant("a1", "", calls)], TXF.results(calls))
    #expect(TXF.shape(TXF.group(start, streaming: true)) == ["u1", "run[a1]", "a1:post:1", "a1:post:2"])
    let rows = TXF.group(start + [TXF.assistant("a2", "Done")])
    #expect(TXF.shape(rows) == ["u1", "run[a1]", "a1:post:1", "run[a1:post:2]", "a2"])
    #expect(TXF.runText(TXF.runs(rows)[0]) == "Read 1 file · Searched 1×")
    #expect(TXF.runText(TXF.runs(rows)[1]) == "Searched 1× · Browsed 1×")
    #expect(TXF.item(rows[2])?.view?.calls.map(\.id) == [delivery["id"].string ?? ""])
  }

  @Test(arguments: [
    ("agent_message", "{bad"), ("agent_message", #"{"to":"  ","text":"hi"}"#), ("agent_message", #"{"to":"parent","text":1}"#),
    ("agent_steer", #"{"card_id":"T-1","text":"not the body"}"#), ("agent_steer", #"{"message":"no card"}"#),
    ("task_broadcast", #"{"message":"  "}"#), ("task_broadcast", #"{"text":"not the body"}"#),
    ("agent_ask_planner", #"{"question":"Ready?"}"#), ("planner_reply", #"{"answer":"Yes"}"#),
  ])
  func keepsNonDialogDeliveriesInTheMessageSummary(name: String, raw: String) {
    let f = TXCalls()
    let calls = [f.call("cat"), f.raw(name, raw), f.call("web")]
    let rows = TXF.group(TXF.turn([TXF.assistant("a1", "", calls)], TXF.results(calls), [TXF.assistant("a2", "Done")]))
    #expect(TXF.shape(rows) == ["u1", "run[a1]", "a2"])
    #expect(TXF.runText(TXF.runs(rows)[0]) == "Read 1 file · Browsed 1× · Sent 1 message")
  }

  @Test(arguments: [
    ("subagent", TranscriptDeliveryAndLaunchTests.launch), ("t_subagent", TranscriptDeliveryAndLaunchTests.launch),
    ("subagent", TranscriptDeliveryAndLaunchTests.launch.merging(["action": TXF.s("run")]) { $1 }),
    ("subagent", TranscriptDeliveryAndLaunchTests.launch.merging(["action": TXF.s(" run ")]) { $1 }),
    ("subagent", TranscriptDeliveryAndLaunchTests.launch.merging(["action": TXF.s("")]) { $1 }),
    ("subagent", TranscriptDeliveryAndLaunchTests.launch.merging(["action": .null]) { $1 }),
  ] as [(String, [String: JSON])])
  func keepsALaunchStandaloneBetweenGroupedWork(name: String, args: [String: JSON]) {
    let f = TXCalls()
    let before = [f.call("cat", ["paths": TXF.s("a.ts")]), f.call("tree")]
    let launch = f.call(name, args)
    let after = [f.call("glob"), f.call("web")]
    let calls = before + [launch] + after
    let rows = TXF.group(TXF.turn([TXF.assistant("a1", "", calls)], TXF.results(calls), [TXF.assistant("a2", "Delegated the audit")]))
    #expect(TXF.shape(rows) == ["u1", "run[a1]", "a1:post:1", "run[a1:post:2]", "a2"])
    #expect(TXF.item(rows[2])?.view?.calls.map(\.id) == [launch["id"].string ?? ""])
    #expect(TXF.runText(TXF.runs(rows)[0]) == "Read 1 file · Searched 1×")
    #expect(TXF.runText(TXF.runs(rows)[1]) == "Searched 1× · Browsed 1×")
  }

  @Test func restoresTheUnsplitMessageWhenNoNeighbourCanGroup() {
    let f = TXCalls()
    let calls = [f.call("cat"), f.call("subagent", Self.launch), f.call("glob")]
    let messages = TXF.turn([TXF.assistant("a1", "", calls)], TXF.results(calls), [TXF.assistant("a2", "Done")])
    let built = TranscriptBuilder.build(messages)
    let rows = TranscriptGrouping.group(built)
    #expect(TXF.shape(rows) == ["u1", "a1", "a2"])
    #expect(rows[1] == .item(built[1]))
  }

  @Test func keepsALoneLiveLaunchAsItsOwnUnsplitMessage() {
    let f = TXCalls()
    let messages = TXF.streaming(TXF.turn([TXF.assistant("a1", "", [f.call("subagent", Self.launch)])]))
    let built = TranscriptBuilder.build(messages)
    let rows = TranscriptGrouping.group(built)
    #expect(TXF.shape(rows) == ["u1", "a1"])
    #expect(rows[1] == .item(built[1]))
  }

  @Test(arguments: [
    #"{"task":"Audit","action":"preview"}"#, #"{"task":"Audit","action":" preview "}"#, #"{"task":"Audit","action":"launch"}"#,
    #"{"task":"Audit","action":1}"#, #"{"task":" \n\t"}"#, #"{"expected_result":"Findings"}"#, #"{"task":["Audit"]}"#,
    #"{"task": "Audit the parser"#,
  ])
  func groupsNonLaunchSubagentCallsWithTheirNeighbours(raw: String) {
    let f = TXCalls()
    let calls = [f.call("cat", ["paths": TXF.s("a.ts")]), f.call("tree"), f.raw("subagent", raw), f.call("glob"), f.call("web")]
    let rows = TXF.group(TXF.turn([TXF.assistant("a1", "", calls)], TXF.results(calls), [TXF.assistant("a2", "Done")]))
    #expect(TXF.shape(rows) == ["u1", "run[a1]", "a2"])
    #expect(TXF.runText(TXF.runs(rows)[0]) == "Read 1 file · Searched 2× · Browsed 1× · Started 1 agent")
  }

  @Test(arguments: ["delegate", "t_delegate", "spawn_agent"])
  func groupsLegacyAndUnrelatedSpawnTools(name: String) {
    let f = TXCalls()
    let calls = [f.call("cat", ["paths": TXF.s("a.ts")]), f.call("tree"), f.call(name, Self.launch), f.call("glob"), f.call("web")]
    let rows = TXF.group(TXF.turn([TXF.assistant("a1", "", calls)], TXF.results(calls), [TXF.assistant("a2", "Done")]))
    #expect(TXF.shape(rows) == ["u1", "run[a1]", "a2"])
    #expect(TXF.runText(TXF.runs(rows)[0]) == "Read 1 file · Searched 2× · Browsed 1× · Started 1 agent")
  }
}
