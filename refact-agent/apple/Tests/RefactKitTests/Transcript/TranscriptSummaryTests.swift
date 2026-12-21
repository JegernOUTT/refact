import Foundation
import Testing

@testable import RefactKit

// Summaries, call states and durations ported from toolRunGroups.test.ts, plus native
// coverage for names, display items, compact rows, details, anchors and call summaries.

@Suite struct TranscriptSummaryTests {
  @Test func treatsRetiredSemanticSearchAsGenericTools() {
    let f = TXCalls()
    #expect(TXF.summary([f.call("search_semantic"), f.call("t_search_semantic")]).text == "Used 2 other tools")
  }

  @Test func ordersCategoriesPluralizesAndDedupesFiles() {
    let f = TXCalls()
    let calls = [
      f.call("web", ["url": TXF.s("x")]), f.call("cat", ["paths": TXF.s("a.ts, b.ts")]), f.call("cat", ["paths": TXF.s("a.ts")]),
      f.call("shell", ["command": TXF.s("ls")]), f.call("search_pattern"), f.call("tree"), f.call("subagent"),
      f.call("tasks_set"), f.call("update_textdoc", ["path": TXF.s("a.ts")]),
    ]
    #expect(TXF.summary(calls).text
      == "Edited 1 file · Ran 1 command · Read 2 files · Searched 2× · Browsed 1× · Started 1 agent · Updated plan 1×")
  }

  @Test func usesPluralsForCountsAboveOne() {
    let f = TXCalls()
    let calls = [f.call("shell"), f.call("process_start"), f.call("process_list"), f.call("process_kill"),
      f.call("t_cat", ["paths": TXF.s("a")])]
    #expect(TXF.summary(calls).text == "Ran 2 commands · Read 1 file · Managed processes 2×")
  }

  @Test func reportsUniqueEditedFilesAndDiffStats() {
    let f = TXCalls()
    let first = f.call("update_textdoc", ["path": TXF.s("a.ts")])
    let second = f.call("t_patch", ["path": TXF.s("b.ts")])
    let third = f.call("update_textdoc", ["path": TXF.s("a.ts")])
    let diffs: [String: [JSON]] = [
      first["id"].string!: [TXF.diffChunk("a.ts", "x\ny\n", "z\n")],
      second["id"].string!: [TXF.diffChunk("b.ts", "q\n")],
      third["id"].string!: [TXF.diffChunk("a.ts", "w\n")],
    ]
    let summary = TXF.summary([first, second, third], diffs: diffs)
    #expect(summary.parts[0] == TranscriptSummaryPart(category: .edit, verb: "Edited", rest: "2 files", added: 4, removed: 1))
    #expect(summary.text == "Edited 2 files +4 −1")
  }

  @Test func omitsLineStatsWhenADiffIsLimited() {
    let f = TXCalls()
    let edit = f.call("update_textdoc", ["path": TXF.s("a.ts")])
    let huge = TXF.diffChunk("a.ts", String(repeating: "x\n", count: 200_000))
    #expect(TXF.summary([edit], diffs: [edit["id"].string!: [huge]]).text == "Edited 1 file")
  }

  @Test func countsFailedMemberCallsOnly() {
    let f = TXCalls()
    let calls = [f.call("shell"), f.call("cat")].enumerated().map {
      TranscriptCall($0.element, position: $0.offset, owner: "t", server: false)
    }
    let states = [calls[0].id: TranscriptCallState(failed: true), calls[1].id: TranscriptCallState(), "other": TranscriptCallState(failed: true)]
    #expect(TranscriptRunSummaries.summarize(calls, states: states).failed == 1)
  }

  static func everyCategory(_ count: Int, _ f: TXCalls) -> [JSON] {
    func each(_ make: (Int) -> JSON) -> [JSON] { (0..<count).map(make) }
    return each { _ in f.call("custom_tool") } + each { _ in f.call("create_knowledge") } + each { _ in f.call("get_goal") }
      + each { _ in f.call("tasks_set") } + each { _ in f.call("process_list") } + each { _ in f.call("sleep") }
      + each { _ in f.call("agent_cancel") } + each { _ in f.call("agent_status") }
      + each { f.call("agent_message", ["to": TXF.s("agent-\($0)")]) } + each { _ in f.call("subagent") }
      + each { _ in f.call("code_health") } + each { _ in f.call("web_search") } + each { _ in f.call("search_pattern") }
      + each { f.call("cat", ["paths": TXF.s("read-\($0).ts")]) } + each { _ in f.call("python") } + each { _ in f.call("shell") }
      + each { f.call("update_textdoc", ["path": TXF.s("edit-\($0).ts")]) }
  }

  @Test func ordersEveryCategoryAndPluralizes() {
    let summary = TXF.summary(Self.everyCategory(2, TXCalls()), cards: TranscriptRunCards(notices: 2))
    #expect(summary.text == "Edited 2 files · Ran 2 commands · Ran 2 scripts · Read 2 files · Searched 2× · Browsed 2× · Analyzed code 2× · Started 2 agents · Sent 2 messages · Checked agents 2× · Managed agents 2× · Waited 2× · Managed processes 2× · Updated plan 2× · Checked plan 2× · Saved 2 memories · Used 2 other tools · Received 2 notices")
    #expect(summary.parts.first { $0.category == .check } == TranscriptSummaryPart(category: .check, verb: "Checked agents", rest: "2×"))
  }

  @Test func usesSingularFormsForSingleCounts() {
    let summary = TXF.summary(Self.everyCategory(1, TXCalls()), cards: TranscriptRunCards(notices: 1))
    #expect(summary.text == "Edited 1 file · Ran 1 command · Ran 1 script · Read 1 file · Searched 1× · Browsed 1× · Analyzed code 1× · Started 1 agent · Sent 1 message · Checked agents 1× · Managed agents 1× · Waited 1× · Managed processes 1× · Updated plan 1× · Checked plan 1× · Saved 1 memory · Used 1 other tool · Received 1 notice")
  }

  @Test func summarizesACoordinatorTurn() {
    let f = TXCalls()
    let calls = [f.call("agent_message", ["to": TXF.s("bgagent-1"), "text": TXF.s("Status?")]), f.call("agents_overview"),
      f.call("agent_list")] + (0..<11).map { _ in f.call("python", ["code": TXF.s("print(1)")]) }
    #expect(TXF.summary(calls).text == "Ran 11 scripts · Sent 1 message · Checked agents 2×")
  }

  @Test(arguments: [
    ("t_shell", [:], "Ran 1 command"),
    ("shell_service", ["action": TXF.s("start"), "command": TXF.s("npm run dev")], "Ran 1 command"),
    ("shell_service", ["action": TXF.s("restart"), "command": TXF.s("npm run dev")], "Ran 1 command"),
    ("shell_service", ["action": TXF.s(" Start "), "command": TXF.s("npm run dev")], "Ran 1 command"),
    ("shell_service", ["action": TXF.s("RESTART"), "command": TXF.s("npm run dev")], "Ran 1 command"),
    ("shell_service", ["action": TXF.s(" Stop ")], "Managed processes 1×"),
    ("shell_service", ["action": TXF.s("status")], "Managed processes 1×"),
    ("shell_service", ["action": TXF.s("logs")], "Managed processes 1×"),
    ("shell_service", ["action": TXF.s("stop")], "Managed processes 1×"),
    ("process_wait", [:], "Waited 1×"), ("t_wait", [:], "Waited 1×"), ("agent_wait", [:], "Waited 1×"),
    ("wait_agents", [:], "Waited 1×"), ("process_read", [:], "Managed processes 1×"),
    ("process_write_stdin", [:], "Managed processes 1×"), ("spawn_agent", [:], "Started 1 agent"),
    ("t_subagent", [:], "Started 1 agent"),
    ("agent_steer", ["card_id": TXF.s("T-1"), "text": TXF.s("Rebase")], "Sent 1 message"),
    ("task_broadcast", ["text": TXF.s("Stop")], "Sent 1 message"), ("agent_ask_planner", [:], "Sent 1 message"),
    ("agent_peer_grant", ["authority": TXF.s("mail")], "Managed agents 1×"), ("team_role_grant", [:], "Managed agents 1×"),
    ("work_overview", [:], "Checked agents 1×"), ("work_inspect", [:], "Checked agents 1×"),
    ("board_discover", [:], "Checked agents 1×"), ("check_agents", [:], "Checked agents 1×"),
    ("agent_lifecycle", ["action": TXF.s("inspect")], "Checked agents 1×"),
    ("agent_lifecycle", ["action": TXF.s("  inspect ")], "Checked agents 1×"),
    ("agent_lifecycle", ["action": TXF.s("continue")], "Managed agents 1×"), ("agent_approval", [:], "Managed agents 1×"),
    ("restart_agent", [:], "Managed agents 1×"), ("t_set_tasks", [:], "Updated plan 1×"), ("update_plan", [:], "Updated plan 1×"),
    ("validate_goal", [:], "Updated plan 1×"), ("pause_goal", [:], "Updated plan 1×"), ("get_goal", [:], "Checked plan 1×"),
    ("t_get_goal", [:], "Checked plan 1×"), ("get_plan", [:], "Checked plan 1×"), ("t_save_knowledge", [:], "Saved 1 memory"),
    ("task_mem_save", [:], "Saved 1 memory"), ("codegraph_overview", [:], "Analyzed code 1×"),
    ("design_system", [:], "Analyzed code 1×"), ("contrast_audit", [:], "Browsed 1×"), ("chrome_navigate", [:], "Browsed 1×"),
    ("schedule", [:], "Used 1 other tool"), ("pause", [:], "Used 1 other tool"), ("progress_report", [:], "Used 1 other tool"),
    ("board_get", [:], "Used 1 other tool"),
  ] as [(String, [String: JSON], String)])
  func classifiesTools(name: String, args: [String: JSON], expected: String) {
    #expect(TXF.summary([TXCalls().call(name, args)]).text == expected)
  }

  @Test func countsSentMessagesPerCall() {
    let f = TXCalls()
    let calls = [f.call("agent_message", ["to": TXF.s("bgagent-1")]), f.call("agent_message", ["to": TXF.s("bgagent-1")]),
      f.call("agent_steer", ["card_id": TXF.s("T-1"), "text": TXF.s("Rebase first")]), f.call("task_broadcast", ["text": TXF.s("Stop")]),
      f.call("agent_peer_grant", ["recipient_root": TXF.s("chat-2")])]
    #expect(TXF.summary(calls).text == "Sent 4 messages · Managed agents 1×")
  }

  @Test func countsStandaloneDiffCardsTowardEditedFilesAndStats() {
    let f = TXCalls()
    let edit = f.call("update_textdoc", ["path": TXF.s("a.ts")])
    let withCall = TXF.summary([edit], cards: TranscriptRunCards(notices: 0, diffs: [TXF.diffChunk("b.ts", "q\n"), TXF.diffChunk("a.ts", "w\n")]),
      diffs: [edit["id"].string!: [TXF.diffChunk("a.ts", "x\ny\n", "z\n")]])
    #expect(withCall.text == "Edited 2 files +4 −1")
    #expect(TXF.summary([], cards: TranscriptRunCards(notices: 1, diffs: [TXF.diffChunk("b.ts", "q\n")])).text
      == "Edited 1 file +1 −0 · Received 1 notice")
  }

  @Test func workRowCountsCallsInsideScriptsAndModelCalls() {
    let f = TXCalls()
    let script = f.call("python")
    let read = f.call("cat")
    let python: JSON = .object([
      "schema": .number(1), "status": TXF.s("completed"), "calls_total": .number(5), "llm": .object(["calls": .number(1)]),
      "calls": .array([
        .object(["tool": TXF.s("cat"), "status": TXF.s("ok")]), .object(["tool": TXF.s("cat"), "status": TXF.s("ok")]),
        .object(["tool": TXF.s("llm"), "status": TXF.s("ok")]),
      ]),
    ])
    let result: JSON = .object(["role": TXF.s("tool"), "tool_call_id": script["id"], "content": TXF.s("done"), "python": python])
    let rows = TXF.group(TXF.turn([TXF.assistant("a1", "", [script, read]), result], TXF.results([read]), [TXF.assistant("a2", "Done")]))
    let run = TXF.runs(rows)[0]
    let summary = TranscriptRunSummaries.summarize(run.calls, states: TranscriptRunSummaries.states(for: run), diffs: run.diffsByCall,
      cards: run.cards, run: run)
    #expect(summary.text == "5 calls · 1 model call · cat ×3 · 2 other calls")
  }
}

@Suite struct TranscriptCallStateTests {
  static func state(_ call: JSON, result: JSON? = nil, folded: JSON? = nil, owner: [String: JSON] = [:]) -> TranscriptCallState {
    var message = TXF.assistant("owner", "", [], owner)
    if owner["server_executed_tools"] == nil { message["tool_calls"] = .array([call]) }
    var item = TranscriptItem(kind: .assistant, key: "owner", index: 0, message: message)
    let server = owner["server_executed_tools"] != nil
    let parsed = TranscriptCall(call, position: 0, owner: "owner", server: server)
    if let id = parsed.callID {
      if let result { item.results[id] = result }
      if let folded { item.foldedByCall[id] = folded }
    }
    return TranscriptCallStates.state(parsed, owner: item)
  }

  static func result(_ call: JSON, failed: Bool = false, exec: [String: JSON]? = nil) -> JSON {
    var fields: [String: JSON] = ["role": TXF.s("tool"), "tool_call_id": call["id"], "content": TXF.s(""), "tool_failed": .bool(failed)]
    if let exec { fields["extra"] = .object(["exec": .object(exec)]) }
    return .object(fields)
  }

  static func processCompleted(_ code: Int) -> JSON {
    .object(["role": TXF.s("event"), "content": TXF.s(""), "message_id": TXF.s("event-proc"), "subkind": TXF.s("process_completed"),
      "source": TXF.s("exec"), "payload": .object(["status": TXF.s("exited"), "exit_code": .number(Double(code))])])
  }

  @Test func failsAnExecCallOnAFailedStatusEvenWhenToolFailedIsFalse() {
    let shell = TXCalls().call("shell", ["command": TXF.s("npm test")])
    let state = Self.state(shell, result: Self.result(shell, exec: ["process_id": TXF.s("p"), "status": TXF.s("failed"), "exit_code": .number(1)]))
    #expect(state.failed && !state.busy)
  }

  @Test func failsAnExecCallThatExitedNonZero() {
    let shell = TXCalls().call("shell", ["command": TXF.s("npm test")])
    let failed = Self.state(shell, result: Self.result(shell, exec: ["process_id": TXF.s("p"), "status": TXF.s("exited"), "exit_code": .number(2)]))
    #expect(failed.failed && !failed.busy)
    let ok = Self.state(shell, result: Self.result(shell, exec: ["process_id": TXF.s("p"), "status": TXF.s("exited"), "exit_code": .number(0)]))
    #expect(!ok.failed && !ok.busy)
  }

  @Test func usesTheFoldedProcessOutcome() {
    let start = TXCalls().call("shell", ["command": TXF.s("dev"), "run_in_background": .bool(true)])
    let result = Self.result(start, exec: ["process_id": TXF.s("p"), "status": TXF.s("running"), "mode": TXF.s("background")])
    let live = Self.state(start, result: result)
    #expect(!live.failed && live.busy && live.attention)
    let failed = Self.state(start, result: result, folded: Self.processCompleted(2))
    #expect(failed.failed && !failed.busy)
    let ok = Self.state(start, result: result, folded: Self.processCompleted(0))
    #expect(!ok.failed && !ok.busy)
  }

  @Test func treatsExecAliasesThroughTheSharedModel() {
    let wait = TXCalls().call("t_process_wait", ["process_id": TXF.s("p")])
    #expect(Self.state(wait, result: Self.result(wait, failed: true)).failed)
  }

  @Test func routesAnyToolWithExecMetadataThroughTheExecModel() {
    let runner = TXCalls().call("custom_runner", ["target": TXF.s("build")])
    let failed = Self.state(runner, result: Self.result(runner, exec: ["process_id": TXF.s("p"), "status": TXF.s("failed")]))
    #expect(failed.failed && !failed.busy)
    let live = Self.state(runner, result: Self.result(runner, exec: ["process_id": TXF.s("p"), "status": TXF.s("running"), "mode": TXF.s("background")]))
    #expect(!live.failed && live.busy)
  }

  @Test func keepsSpecializedRenderersAheadOfExecMetadata() {
    let read = TXCalls().call("cat", ["paths": TXF.s("a.ts")])
    let state = Self.state(read, result: Self.result(read, exec: ["process_id": TXF.s("p"), "status": TXF.s("running"), "mode": TXF.s("background")]))
    #expect(!state.failed && !state.busy)
  }

  @Test func failsServerExecutedToolsWhoseProviderResultIsAnError() {
    var search = TXCalls().call("web_search", ["query": TXF.s("x")])
    search["id"] = TXF.s("srvtoolu_1")
    let blocks: JSON = .array([
      .object(["type": TXF.s("server_tool_use"), "id": TXF.s("srvtoolu_1"), "name": TXF.s("web_search")]),
      .object(["type": TXF.s("web_search_tool_result"), "tool_use_id": TXF.s("srvtoolu_1"),
        "content": .object(["type": TXF.s("web_search_tool_result_error"), "error_code": TXF.s("max_uses_exceeded")])]),
    ])
    #expect(Self.state(search, owner: ["server_executed_tools": .array([search]), "server_content_blocks": blocks]).failed)
    #expect(!Self.state(search, owner: ["server_executed_tools": .array([search])]).failed)
  }

  @Test func flagsPendingApprovalsAndLivePythonAsAttention() {
    var call = TXCalls().call("shell", ["command": TXF.s("rm -rf build")])
    call["pending_approval"] = .object(["tool_call_id": call["id"], "command": TXF.s("rm -rf build"), "rule": TXF.s("rm *")])
    #expect(Self.state(call).attention)
    var script = TXCalls().call("python")
    script["live_python"] = .object(["status": TXF.s("running"), "started_at_ms": .number(1_000), "calls": .array([])])
    let live = Self.state(script)
    #expect(live.busy && live.attention)
    var approval = TXCalls().call("python")
    approval["python_approvals"] = .array([.object(["request_id": TXF.s("r"), "tool_name": TXF.s("shell")])])
    #expect(Self.state(approval).attention)
  }

  @Test func failsAScriptWhoseRunOrNestedCallFailed() {
    let script = TXCalls().call("python")
    func result(_ status: String, nested: String = "ok") -> JSON {
      .object(["role": TXF.s("tool"), "tool_call_id": script["id"], "content": TXF.s(""), "python": .object([
        "schema": .number(1), "status": TXF.s(status), "calls": .array([.object(["tool": TXF.s("cat"), "status": TXF.s(nested)])]),
      ])])
    }
    #expect(Self.state(script, result: result("timed_out")).failed)
    #expect(Self.state(script, result: result("completed", nested: "denied")).failed)
    #expect(!Self.state(script, result: result("completed")).failed)
  }
}

@Suite struct TranscriptDurationTests {
  static func calls(_ stamps: [(Double, Double)?]) -> [TranscriptCall] {
    let f = TXCalls()
    return stamps.enumerated().map { TranscriptCall(f.call("cat", stamps: $0.element), position: $0.offset, owner: "t", server: false) }
  }

  @Test func spansMinStartToMaxCompletion() {
    let span = TranscriptRunSummaries.interval(Self.calls([(1_000, 3_000), (2_000, 9_500), nil]))
    #expect(span.map { $0.end - $0.start } == 8_500)
  }

  @Test func isOmittedWithoutCompleteStamps() {
    var partial = TXCalls().call("cat")
    partial["started_at_ms"] = .number(5)
    let calls = Self.calls([nil]) + [TranscriptCall(partial, position: 1, owner: "t", server: false)]
    #expect(TranscriptRunSummaries.interval(calls) == nil)
    #expect(TXF.summary([TXCalls().call("cat")]).durationMs == nil)
  }

  @Test func ignoresInvalidStampsWithoutPoisoningValidSpans() {
    let invalid: [(Double, Double)?] = [(-10, 200_000), (0, 100_000), (1_000, 500), (.nan, 2_000), (1_000, .infinity),
      (1_000, 9_007_199_254_740_991)]
    #expect(TranscriptRunSummaries.interval(Self.calls(invalid)) == nil)
    let mixed = Self.calls([(5_000, 6_000)] + invalid + [(2_000, 2_010)])
    #expect(TranscriptRunSummaries.interval(mixed).map { $0.end - $0.start } == 4_000)
  }

  @Test func formatsDurationsWithoutRoundingSubsecondRunsUp() {
    #expect(TranscriptDurations.format(0) == "0 ms")
    #expect(TranscriptDurations.format(400) == "400 ms")
    #expect(TranscriptDurations.format(1_240) == "1.2s")
    #expect(TranscriptDurations.format(45_000) == "45s")
    #expect(TranscriptDurations.format(134_000) == "2m 14s")
    #expect(TranscriptDurations.format(120_000) == "2m")
    #expect(TranscriptDurations.format(3_840_000) == "1h 4m")
    #expect(TranscriptDurations.format(3_600_000) == "1h")
  }
}

@Suite struct TranscriptBuilderTests {
  @Test func normalizesToolNamesLikeTheWeb() {
    #expect(TranscriptToolNames.normalize("t_ask") == "ask_questions")
    #expect(TranscriptToolNames.normalize("t_patch") == "update_textdoc")
    #expect(TranscriptToolNames.normalize("Bash") == "shell")
    #expect(TranscriptToolNames.normalize("WebFetch") == "web")
    #expect(TranscriptToolNames.normalize("HTTPServerCall") == "http_server_call")
    #expect(TranscriptToolNames.normalize("  ") == "  ")
    #expect(TranscriptToolNames.humanize("mcp_url_fetch") == "MCP URL fetch")
  }

  @Test func hidesRoleRowsThatNeverRender() {
    let f = TXCalls()
    let rows = TranscriptBuilder.build([
      TXF.user("u1", "go"),
      .object(["role": TXF.s("plan"), "message_id": TXF.s("p"), "content": TXF.s("plan")]),
      TXF.notice("r", "comment", ["source": TXF.s("review.comment")]),
      TXF.assistant("skill", "", [f.call("activate_skill", ["name": TXF.s("x")])]),
      TXF.assistant("empty", ""),
      TXF.user("blank", "  "),
      .object(["role": TXF.s("system"), "message_id": TXF.s("s"), "content": TXF.s("")]),
      .object(["role": TXF.s("event"), "message_id": TXF.s("e"), "content": TXF.s(""), "subkind": TXF.s("tick")]),
      .object(["role": TXF.s("cd_instruction"), "message_id": TXF.s("cd"), "content": TXF.s("plain instruction")]),
      TXF.assistant("a", "Visible"),
    ])
    #expect(rows.map(\.key) == ["u1", "a"])
  }

  @Test func hidesTheQuestionReplyAndAttachesItsAnswers() {
    let f = TXCalls()
    let ask = f.call("ask_questions", ["questions": .array([.object(["id": TXF.s("q1"), "type": TXF.s("yes_no"), "text": TXF.s("Ship it?")])])])
    let reply = "[QA:\(ask["id"].string!)]\n> [q1] Ship it?\nYes\n"
    let items = TranscriptBuilder.build(TXF.turn([TXF.assistant("a1", "", [ask])], TXF.results([ask]), [TXF.user("qa", reply)]))
    #expect(items.map(\.key) == ["u1", "a1"])
    #expect(items[1].answers[ask["id"].string!] == reply)
    #expect(TranscriptQuestions.answers(reply, ids: ["q1"]) == ["q1": "Yes"])
    let fenced = "> [q1] Why?\n```\nline one\nline two\n```\n> [__additional__] Additional comments\nThanks"
    #expect(TranscriptQuestions.answers(fenced, ids: ["q1"]) == ["q1": "line one\nline two", "__additional__": "Thanks"])
  }

  @Test func foldsAProcessCompletionIntoItsStartCall() {
    let f = TXCalls()
    let start = f.call("shell", ["command": TXF.s("npm run dev"), "run_in_background": .bool(true)])
    let result: JSON = .object(["role": TXF.s("tool"), "tool_call_id": start["id"], "content": TXF.s("started"),
      "extra": .object(["exec": .object(["process_id": TXF.s("proc-dev"), "status": TXF.s("running"), "mode": TXF.s("background")])])])
    let done = TXF.notice("e-proc", "Process finished", ["subkind": TXF.s("process_completed"),
      "payload": .object(["process_id": TXF.s("proc-dev"), "status": TXF.s("exited"), "exit_code": .number(3)])])
    let items = TranscriptBuilder.build(TXF.turn([TXF.assistant("a1", "", [start]), result, done]))
    #expect(items.map(\.key) == ["u1", "a1"])
    #expect(items[1].foldedByCall[start["id"].string!] == done)
    let call = items[1].calls[0]
    #expect(TranscriptCallStates.state(call, owner: items[1]).failed)
    #expect(TranscriptCallSummaries.of(call, owner: items[1], state: TranscriptCallStates.state(call, owner: items[1])).status == .failed)
  }

  @Test func readsFlattenedAndNestedEventMetadata() {
    let flattened = TXF.json(#"{"role":"event","content":"x","event":{"subkind":"process_completed","source":"exec","payload":{"exit_code":1}}}"#)
    let nested = TXF.json(#"{"role":"event","content":"x","extra":{"event":{"subkind":"tick","source":"cron"}}}"#)
    #expect(TranscriptEvent(flattened)?.subkind == "process_completed")
    #expect(TranscriptEvent(flattened).map(TranscriptTone.of) == .danger)
    #expect(TranscriptEvent(nested)?.source == "cron")
    #expect(TranscriptEvent(TXF.json(#"{"role":"event","content":"x"}"#)) == nil)
  }

  @Test func keepsCompactRowsAsDeferredItemsWithTheirResults() {
    let compactCall = TXF.json(#"{"id":"c1","index":0,"function":{"name":"cat","arguments":"{}"}}"#)
    let compact: JSON = .object(["role": TXF.s("assistant"), "message_id": TXF.s("a1"), "content": TXF.s(""),
      "deferred_output": .bool(true), "tool_calls": .array([compactCall]), "_index": .number(40)])
    let result: JSON = .object(["role": TXF.s("tool"), "tool_call_id": TXF.s("c1"), "content": TXF.s(""), "deferred_output": .bool(true),
      "_index": .number(41)])
    let placeholder = TXF.json(#"{"role":"plain_text","content":"","deferred_history_row":true,"_index":42}"#)
    let items = TranscriptBuilder.build([compact, result, placeholder])
    #expect(items.map(\.kind) == [.deferred, .deferred])
    #expect(items[0].results["c1"] == result)
    #expect(items[1].key == "plain_text-42")
  }

  @Test func usesAbsoluteIndexesForFallbackKeys() {
    let row = TXF.json(#"{"role":"plain_text","content":"note","_index":7}"#)
    #expect(TranscriptBuilder.key(row, 0) == "plain_text-7")
    #expect(TranscriptBuilder.key(TXF.json(#"{"role":"plain_text","content":"note"}"#), 3) == "plain_text-3")
  }

  @Test func pairsACompressionReportWithItsSummary() {
    let report = TXF.json(#"{"role":"compression_report","message_id":"r","content":"Compacted","compression_report":{"compression_kind":"llm_segment_summary","source_hash":"h"}}"#)
    let summary = TXF.json(#"{"role":"assistant","message_id":"s","content":"Summary text","compression":{"kind":"llm_segment_summary","source_hash":"h"}}"#)
    let items = TranscriptBuilder.build([report, summary])
    #expect(items.map(\.key) == ["r"])
    #expect(items[0].kind == .summarization)
    #expect(items[0].name == "Summary text")
  }
}

@Suite struct TranscriptDetailTests {
  @Test func stampsTheRequestIndexOnlyWhenMissing() {
    let bare = TXF.json(#"{"role":"tool","tool_call_id":"c","deferred_output":true}"#)
    #expect(TranscriptDetails.request(bare, position: 5)["_index"].int == 5)
    let stamped = TXF.json(#"{"role":"tool","tool_call_id":"c","_index":90}"#)
    #expect(TranscriptDetails.request(stamped, position: 5)["_index"].int == 90)
  }

  @Test func rejectsMismatchedOrStillCompactDetails() throws {
    let compact = TXF.json(#"{"role":"tool","tool_call_id":"c","message_id":"m","deferred_output":true}"#)
    let full = TXF.json(#"{"role":"tool","tool_call_id":"c","message_id":"m","content":"output"}"#)
    #expect(try TranscriptDetails.validate(compact: compact, full: full) == full)
    #expect(throws: TranscriptDetailError.wrongTool) {
      try TranscriptDetails.validate(compact: compact, full: TXF.json(#"{"role":"tool","tool_call_id":"other","message_id":"m"}"#))
    }
    #expect(throws: TranscriptDetailError.wrongTool) {
      try TranscriptDetails.validate(compact: compact, full: compact)
    }
    let row = TXF.json(#"{"role":"assistant","message_id":"a","deferred_output":true}"#)
    #expect(throws: TranscriptDetailError.wrongMessage) {
      try TranscriptDetails.validate(compact: row, full: TXF.json(#"{"role":"user","message_id":"a"}"#))
    }
    let positional = TXF.json(#"{"role":"plain_text","content":"","deferred_history_row":true}"#)
    let loaded = TXF.json(#"{"role":"assistant","message_id":"x","content":"hi"}"#)
    #expect(try TranscriptDetails.validate(compact: positional, full: loaded) == loaded)
  }
}

@Suite struct TranscriptAnchorTests {
  @Test func anchorsAMessageToTheRowThatRendersIt() {
    let f = TXCalls()
    let calls = [f.call("cat"), f.call("tree")]
    var messages = TXF.turn([TXF.assistant("a1", "", calls)], TXF.results(calls), [TXF.assistant("a2", "Done")])
    for index in messages.indices { messages[index]["_index"] = .number(Double(100 + index)) }
    #expect(ToolTranscript.anchorIDs(messages) == ["u1", "run:a1", "a2"])
    #expect(ToolTranscript.anchorID(forMessageAt: 101, in: messages) == "run:a1")
    #expect(ToolTranscript.anchorID(forMessageAt: 102, in: messages) == "run:a1")
    #expect(ToolTranscript.anchorID(forMessageAt: 104, in: messages) == "a2")
    #expect(ToolTranscript.anchorID(forMessageAt: 7, in: messages) == nil)
  }
}

@Suite struct TranscriptCallSummaryTests {
  static func summary(_ call: JSON, result: JSON? = nil, diffs: [JSON] = []) -> TranscriptCallSummary {
    var item = TranscriptItem(kind: .assistant, key: "a", index: 0, message: TXF.assistant("a", "", [call]))
    let parsed = TranscriptCall(call, position: 0, owner: "a", server: false)
    if let id = parsed.callID {
      if let result { item.results[id] = result }
      if !diffs.isEmpty { item.diffsByCall[id] = diffs }
    }
    return TranscriptCallSummaries.of(parsed, owner: item, state: TranscriptCallStates.state(parsed, owner: item))
  }

  static func ok(_ call: JSON, _ extra: [String: JSON] = [:]) -> JSON {
    var fields: [String: JSON] = ["role": TXF.s("tool"), "tool_call_id": call["id"], "content": TXF.s("ok")]
    for (key, value) in extra { fields[key] = value }
    return .object(fields)
  }

  @Test func summarizesReadsEditsAndCommands() {
    let f = TXCalls()
    let read = f.call("cat", ["paths": TXF.s("src/a.ts, src/b.ts")])
    let summary = Self.summary(read, result: Self.ok(read))
    #expect(summary.verb == "Read" && summary.target == "a.ts +1" && summary.status == .done)
    let edit = f.call("update_textdoc", ["path": TXF.s("src/app/main.swift")])
    let edited = Self.summary(edit, result: Self.ok(edit), diffs: [TXF.diffChunk("src/app/main.swift", "a\nb\n", "c\n")])
    #expect(edited.symbol == "pencil" && edited.target == "main.swift" && edited.meta == "+2 −1")
    let shell = f.call("shell", ["command": TXF.s("npm test\n--watch")])
    let ran = Self.summary(shell, result: Self.ok(shell, ["extra": .object(["exec": .object(["status": TXF.s("exited"),
      "exit_code": .number(1), "started_at_ms": .number(1_000), "ended_at_ms": .number(2_500)])])]))
    #expect(ran.verb == "Ran" && ran.target == "npm test" && ran.mono)
    #expect(ran.meta == "exit 1" && ran.status == .failed && ran.durationMs == 1_500)
    #expect(ran.spoken == "Ran npm test, Failed, exit 1, 1.5s")
  }

  @Test func titlesScriptsLikeTheWeb() {
    let f = TXCalls()
    let described = Self.summary(f.call("python", ["description": TXF.s("  Count   files "), "code": TXF.s("print(1)")]))
    #expect(described.target == "Count files" && !described.mono && described.status == .pending)
    let coded = Self.summary(f.call("python", ["code": TXF.s("import os\n\nfor x in os.listdir('.'):\n    print(x)")]))
    #expect(coded.target == "for x in os.listdir('.'):" && coded.mono)
    let commented = Self.summary(f.call("python", ["code": TXF.s("# Check the graph\nprint(1)")]))
    #expect(commented.target == "Check the graph" && !commented.mono)
    let script = f.call("python")
    let compact = Self.summary(script, result: Self.ok(script, ["python": .object([
      "schema": .number(1), "status": TXF.s("completed"), "code_preview": TXF.s("total = 0"), "calls_total": .number(7),
      "calls": .array([]), "started_at_ms": .number(10_000), "finished_at_ms": .number(12_000),
    ])]))
    #expect(compact.target == "total = 0" && compact.meta == "7 calls" && compact.durationMs == 2_000)
  }

  @Test func neverInventsTargetsForCompactArguments() {
    let call = TXF.json(#"{"id":"c1","index":0,"function":{"name":"search_pattern","arguments":"{}"}}"#)
    let summary = Self.summary(call)
    #expect(summary.verb == "Searched" && summary.target == nil && summary.status == .pending)
  }

  @Test func showsApprovalsAndLiveRuns() {
    let f = TXCalls()
    var call = f.call("shell", ["command": TXF.s("rm -rf build")])
    call["pending_approval"] = .object(["command": TXF.s("rm -rf build")])
    #expect(Self.summary(call).status == .approval)
    var script = f.call("python", ["description": TXF.s("Long job")])
    script["live_python"] = .object(["status": TXF.s("running"), "started_at_ms": .number(1_700_000_000_000),
      "calls": .array([.object(["tool": TXF.s("cat"), "status": TXF.s("ok")])])])
    let live = Self.summary(script)
    #expect(live.status == .running && live.liveSince == 1_700_000_000_000 && live.durationMs == nil && live.meta == "1 call")
  }
}

@Suite struct TranscriptTextTests {
  @Test func clipsCollapsedWhitespace() {
    #expect(TranscriptWire.clip("  a \n b  ", 10) == "a b")
    #expect(TranscriptWire.clip("abcdefghij", 5) == "abcd…")
    #expect(TranscriptWire.clip("abcde", 5) == "abcde")
  }

  @Test func takesTheHeadOfLongTextWithoutSplittingAll() {
    let text = (1...100).map { "line \($0)" }.joined(separator: "\n")
    let head = TranscriptWire.head(text, lines: 3, chars: 10_000)
    #expect(head.text == "line 1\nline 2\nline 3" && head.truncated && head.shownLines == 3)
    #expect(TranscriptWire.head("short", lines: 3, chars: 100) == ("short", false, 1))
    #expect(TranscriptWire.head(String(repeating: "x", count: 50), lines: 3, chars: 10).text.count == 10)
  }

  @Test func revealsInvisibleFormattingCharacters() {
    #expect(TranscriptWire.visible("a\u{202E}b") == "a⟨U+202E⟩b")
    #expect(TranscriptWire.visible("plain") == "plain")
  }

  @Test func splitsWindowsDiffLines() {
    let preview = TranscriptDiffPreview.lines(TXF.diffChunk("a.ts", "a\r\nb\r\n", "old\r\n"))
    #expect(preview.lines.map(\.text) == ["old", "a", "b"])
    #expect(preview.lines.map(\.kind) == [.removed, .added, .added])
  }

  @Test func boundsDiffPreviews() {
    let chunk = TXF.diffChunk("a.ts", (1...300).map { "add \($0)" }.joined(separator: "\n"), "old\n")
    let preview = TranscriptDiffPreview.lines(chunk)
    #expect(preview.lines.count == TranscriptDiffPreview.maxLines && preview.cut)
    #expect(preview.lines[0] == TranscriptDiffLine(id: 0, kind: .removed, text: "old"))
  }
}

@Suite struct TranscriptProjectionTests {
  @Test func sweepsArgumentsOfCallsThatLeftTheWindow() {
    let f = TXCalls()
    let cache = TranscriptArgsCache()
    _ = TranscriptProjector.project(TXF.turn([TXF.assistant("a1", "", [f.call("cat", ["paths": TXF.s("a")])])]), cache: cache)
    cache.sweep()
    #expect(cache.count == 1)
    _ = TranscriptProjector.project(TXF.turn([TXF.assistant("b1", "", [f.call("cat", ["paths": TXF.s("b")])])]), cache: cache)
    cache.sweep()
    #expect(cache.count == 1)
  }

  @Test func reusesTheProjectionForEqualInput() {
    let f = TXCalls()
    let calls = [f.call("cat"), f.call("tree")]
    let messages = TXF.turn([TXF.assistant("a1", "", calls)], TXF.results(calls), [TXF.assistant("a2", "Done")])
    let projector = TranscriptProjector()
    let first = projector.rows(for: messages)
    #expect(projector.rows(for: messages) == first)
    let next = projector.rows(for: messages + [TXF.user("u2", "More")])
    #expect(TXF.shape(next) == ["u1", "run[a1]", "a2", "u2"])
  }

  @Test func showsPlannerDeliveriesAsNoticesNotRequests() {
    let delivery = TXF.user("d1", "Rebase on main", [
      "delivery": .object(["id": TXF.s("del-1"), "source": TXF.s("planner_reply")]),
      "route": .object(["kind": TXF.s("planner_reply")]),
    ])
    #expect(!TranscriptGrouping.isGenuineRequest(delivery))
    let items = TranscriptBuilder.build([TXF.user("u1", "go"), delivery])
    #expect(items.map(\.kind) == [.user, .event])
    #expect(items[1].event?.source == "planner_reply")
    #expect(items[0].flag)
  }
}
