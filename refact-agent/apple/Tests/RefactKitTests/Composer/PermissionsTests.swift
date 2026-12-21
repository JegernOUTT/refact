import Foundation
import Testing

@testable import RefactKit

@MainActor @Suite struct PermissionsTests {
  func thread(_ fields: [String: JSON] = [:]) -> JSON {
    var base: [String: JSON] = ["id": .string("c1")]
    base.merge(fields) { $1 }
    return .object(base)
  }

  func make(_ replies: [Result<(Int, JSON), Error>] = []) -> (ComposerController, ComposerPostScript) {
    let script = ComposerPostScript(replies)
    return (ComposerController(post: { try await script.handle($0) }, timeout: .milliseconds(40)), script)
  }

  func applied(_ revision: String) -> Result<(Int, JSON), Error> {
    .success((200, .object(["status": .string("applied"), "settings_revision": .string(revision)])))
  }

  @Test func availabilityFollowsChatState() {
    #expect(ComposerPermissions(thread: .null, revision: "a.1").availability == .hidden)
    #expect(ComposerPermissions(thread: thread(["buddy_meta": .object([:])]), revision: "a.1").availability == .hidden)
    #expect(ComposerPermissions(thread: thread(), revision: nil).availability == .draft)
    #expect(ComposerPermissions(thread: thread(), revision: " ").availability == .draft)
    let ready = ComposerPermissions(
      thread: thread(["auto_approve_editing_tools": .bool(true)]), revision: "a.1")
    #expect(ready.availability == .available && ready.editing && !ready.dangerous)
    #expect(ready.admit(.editing(true)) == nil)
    #expect(ready.admit(.editing(false)) == .editing(false))
    #expect(ComposerPermissions(thread: thread(), revision: nil).admit(.dangerous(true)) == nil)
  }

  @Test func changesBuildValidatedPatches() throws {
    #expect(ComposerPermissions.Change.dangerous(true).needsConfirmation)
    #expect(!ComposerPermissions.Change.dangerous(false).needsConfirmation)
    #expect(!ComposerPermissions.Change.editing(true).needsConfirmation)
    let body = ComposerCommands.validatedSettings(.dangerous(true), requestID: "r")
    #expect(body["type"] == .string("set_params") && body["client_request_id"] == .string("r"))
    #expect(body["patch"] == .object(["auto_approve_dangerous_commands": .bool(true)]))
    #expect(try ComposerCommands.validatedRevision(.object(["status": .string("applied"), "settings_revision": .string("a.2")])) == "a.2")
    for receipt: JSON in [
      .object(["status": .string("accepted"), "settings_revision": .string("a.2")]),
      .object(["status": .string("applied")]), .object(["status": .string("applied"), "settings_revision": .string(" ")]),
    ] {
      #expect(throws: ComposerFailure.self) { try ComposerCommands.validatedRevision(receipt) }
    }
  }

  @Test func dangerousNeedsConfirmationAndCancelGrantsNothing() async {
    let (controller, script) = make([applied("a.2")])
    controller.observe(revision: "a.1")
    let current = ComposerPermissions(thread: thread(), revision: "a.1")
    await controller.requestPermission(.dangerous(true), current: current)
    #expect(controller.pendingPermission == .dangerous(true))
    #expect(await script.bodies.isEmpty)
    controller.cancelPermission()
    #expect(controller.confirmPermission(current: current) == nil)
    #expect(await script.bodies.isEmpty)

    await controller.requestPermission(.dangerous(true), current: current)
    await controller.confirmPermission(current: current)?.value
    #expect(await script.bodies.first?["patch"] == .object(["auto_approve_dangerous_commands": .bool(true)]))
    #expect(controller.pendingPermission == nil)
    #expect(controller.settings.working)
    controller.observe(revision: "a.2")
    #expect(controller.settings == .idle)
  }

  @Test func revisionChangeInvalidatesConfirmation() async {
    let (controller, script) = make()
    controller.observe(revision: "a.1")
    let current = ComposerPermissions(thread: thread(), revision: "a.1")
    await controller.requestPermission(.dangerous(true), current: current)
    controller.observe(revision: "a.2")
    #expect(controller.pendingPermission == nil)
    #expect(controller.confirmPermission(current: current) == nil)
    #expect(await script.bodies.isEmpty)
  }

  @Test func editingAndDisablingSendWithoutConfirmation() async {
    let (controller, script) = make([applied("a.1"), applied("a.1")])
    controller.observe(revision: "a.1")
    let on = ComposerPermissions(
      thread: thread(["auto_approve_dangerous_commands": .bool(true)]), revision: "a.1")
    await controller.requestPermission(.dangerous(false), current: on)
    await controller.requestPermission(.editing(true), current: on)
    let bodies = await script.bodies
    #expect(bodies.count == 2)
    #expect(bodies.last?["patch"] == .object(["auto_approve_editing_tools": .bool(true)]))
    #expect(controller.settings == .idle)
  }

  @Test func unknownOutcomeBlocksUntilRefresh() async {
    let (controller, script) = make([.failure(URLError(.networkConnectionLost))])
    controller.observe(revision: "a.1")
    let current = ComposerPermissions(thread: thread(), revision: "a.1")
    await controller.requestPermission(.editing(true), current: current)
    #expect(controller.settings.blocked && !controller.settings.working)
    controller.dismissSettingsNote()
    #expect(controller.settings.blocked)
    await controller.requestPermission(.editing(true), current: current)
    #expect(await script.bodies.count == 1)
    controller.observe(revision: "a.2")
    #expect(controller.settings == .idle)
  }

  @Test func definiteRefusalIsShown() async {
    let (controller, _) = make([.failure(HTTPFailure(status: 403, body: Data(#"{"error":"not allowed for task agents"}"#.utf8)))])
    controller.observe(revision: "a.1")
    await controller.requestPermission(.editing(true), current: ComposerPermissions(thread: thread(), revision: "a.1"))
    #expect(controller.settings == .failed("not allowed for task agents"))
  }

  // MARK: Python approval preview

  func request(_ fields: [String: JSON]) -> JSON {
    var base: [String: JSON] = [
      "request_id": .string("r1"), "tool_call_id": .string("t1"), "run_id": .string("run"),
      "call_id": .string("c1"), "tool_name": .string("patch"), "args_preview": .string("{}"),
      "rule": .string("default"), "command": .null, "editing_tool": .bool(true), "created_at_ms": .number(5),
    ]
    base.merge(fields) { $1 }
    return .object(base)
  }

  @Test func permitsOnlyForOrdinaryEditingTools() throws {
    let editing = try #require(ComposerState.pythonApproval(request([:])))
    #expect(editing.permits && editing.decisions == PythonDecision.allCases)
    let protected = try #require(ComposerState.pythonApproval(request(["needs_person": .bool(true)])))
    #expect(!protected.permits && protected.decisions == [.allowOnce, .deny, .stop])
    let engineTool = try #require(ComposerState.pythonApproval(request(["tool_name": .string("engine.settings.set")])))
    #expect(!engineTool.permits && engineTool.engine?.function == "settings.set")
    #expect(engineTool.engine?.warning == ComposerEngineRequest.unreadableWarning)
    let shell = try #require(ComposerState.pythonApproval(request(["editing_tool": .bool(false), "tool_name": .string("shell")])))
    #expect(!shell.permits && !shell.allows(.allowForChat))
    #expect(ComposerState.pythonApproval(request(["needs_person": .null])) == nil)
    #expect(ComposerState.pythonApproval(request(["command": .number(1)])) == nil)
    var missing = request([:])
    missing = .object(missing.object.filter { $0.key != "command" })
    #expect(ComposerState.pythonApproval(missing) == nil)
  }

  @Test func readsEngineRequestsTolerantly() throws {
    let approval = try #require(
      ComposerState.pythonApproval(
        request([
          "tool_name": .string("engine.settings.set"),
          "engine": .object([
            "function": .string("settings.set"), "class": .string("brand_new"), "title": .string("turn off sandbox"),
            "scope": .string("  "), "warning": .string("Weakens isolation"),
            "items": .array([
              .object(["label": .string("sandbox"), "old": .bool(true), "new": .bool(false)]),
              .object(["label": .string(" "), "new": .null]), .string("loose"),
            ]),
          ]),
        ])))
    let engine = try #require(approval.engine)
    #expect(engine.engineClass == .risky && engine.careful && engine.scope == nil)
    #expect(engine.shownWarning == "Weakens isolation")
    #expect(engine.items.map(\.label) == ["sandbox", "(unnamed)", "(unnamed)"])
    #expect(engine.items[1].old == nil && engine.items[1].new == JSON.null)
    #expect(PythonApprovalPreview.engineValue(engine.items[1].old, old: true) == .absent("not set"))
    #expect(PythonApprovalPreview.engineValue(engine.items[0].new, old: false) == .inline("false"))
    #expect(PythonApprovalPreview.engineValue(.string("x"), old: false) == .inline("\"x\""))
    #expect(approval.announcement == "Approval needed: script wants to turn off sandbox (engine.settings.set). Risky change: Weakens isolation")
    let dropped = try #require(ComposerEngineRequest(.object(["function": .string("f"), "title": .string("t"), "items": .string("x")])))
    #expect(dropped.itemsDropped == 1 && dropped.engineClass == .risky)
  }

  @Test func destructiveWarningsAlwaysStateUndo() throws {
    func engine(_ warning: String?) throws -> ComposerEngineRequest {
      var fields: [String: JSON] = ["function": .string("f"), "title": .string("t"), "class": .string("destructive")]
      if let warning { fields["warning"] = .string(warning) }
      return try #require(ComposerEngineRequest(.object(fields)))
    }
    #expect(try engine(nil).shownWarning == "This cannot be undone.")
    #expect(try engine("Deletes chats.").shownWarning == "Deletes chats. This cannot be undone.")
    #expect(try engine("Deleted chats can't be recovered").shownWarning == "Deleted chats can't be recovered")
    #expect(try engine("This is not irreversible").shownWarning == "This is not irreversible This cannot be undone.")
    var fields: JSON = .object(["function": .string("f"), "title": .string("t"), "class": .string("change")])
    let missing = try #require(ComposerEngineRequest(fields))
    #expect(missing.careful && !missing.complete)
    fields["items"] = .array([.object(["label": .string("setting"), "new": .bool(true)])])
    let change = try #require(ComposerEngineRequest(fields))
    #expect(change.shownWarning == nil && !change.careful)
  }

  @Test func noHiddenEditsOrClippedNestedApprovals() throws {
    let clipped = #"{"edits":[{"replacement":"partial… (+300 chars)"}]}"#
    let unsafe = try #require(ComposerState.pythonApproval(request(["args_preview": .string(clipped)])))
    #expect(unsafe.decisions == [.deny, .stop])
    let extra = #"{"old_str":"a","replacement":"b","new_str":"c"}"#
    let edit = try #require(ComposerState.pythonApproval(request(["args_preview": .string(extra)])))
    #expect(edit.argRows == [PythonArgRow(key: "new_str", value: "c")])
  }

  @Test func duplicateOrBlankQuestionIDsCannotShareConsent() {
    func question(_ id: String) -> JSON {
      .object(["id": .string(id), "text": .string("Proceed?"), "type": .string("yes_no")])
    }
    for other in ["", " ", "a"] {
      let prompt: JSON = .object(["tool_call_id": .string("ask"), "asked_at_ms": .number(1),
        "status": .string("pending"), "questions": .array([question("a"), question(other)])])
      #expect(ComposerState.questionSets([prompt]).isEmpty)
      #expect(ComposerState.unsupportedQuestions([prompt]) == 1)
    }
  }

  @Test func previewsCommandArgumentsAndEditPairs() throws {
    let args = #"{"path":"/r/a.swift","old_str":"let a = 1","new_str":"let a = 2","multiple":false}"#
    let edit = try #require(ComposerState.pythonApproval(request(["args_preview": .string(args)])))
    #expect(PythonApprovalPreview.editPair(edit.args)?.after == "let a = 2")
    #expect(edit.argRows.map(\.key) == ["path", "multiple"])
    #expect(edit.argRows.last?.value == "false" && edit.diffPath == "/r/a.swift")
    let cut = #"{"old_str":"abc… (+12 chars)","new_str":"x"}"#
    #expect(PythonApprovalPreview.editPair(PythonApprovalPreview.args(cut)) == nil)
    let shell = try #require(
      ComposerState.pythonApproval(
        request(["tool_name": .string("shell"), "args_preview": .string(#"{"command":"rm -rf build"}"#)])))
    #expect(shell.shownCommand == "rm -rf build" && shell.argRows.isEmpty)
    let raw = try #require(ComposerState.pythonApproval(request(["args_preview": .string("not json")])))
    #expect(raw.rawPreview == "not json")
    let skill = try #require(
      ComposerState.pythonApproval(
        request(["tool_name": .string("skill_install"), "command": .string("Install these exact files: a")])))
    #expect(skill.allowTitle == "Install reviewed skill" && skill.commandLabel == "Staged skill review")
  }

  @Test func incompletePreviewsCannotGrantAfterWireNormalization() throws {
    let engine = chatJSON(#"{"class":"change","function":"settings.set","title":"Change settings","items":[{"label":"mode","new":"safe"}]}"#)
    func normalized(_ part: JSON) throws -> ComposerPythonApproval {
      let raw = request(["tool_name": .string("engine.settings.set"), "engine": part])
      let wire = try #require(ChatWire.normalizePythonApprovalRequest(raw))
      return try #require(ComposerState.pythonApproval(wire))
    }
    let valid = try normalized(engine)
    #expect(valid.decisions == [.allowOnce, .deny, .stop])
    for dropped in [JSON.number(3), .string("0"), .null, .number(-1), .number(0.2)] {
      var part = engine
      part["items_dropped"] = dropped
      let parsed = try normalized(part)
      #expect(parsed.engine?.itemsDropped == (dropped == .number(3) ? 3 : 1))
      #expect(parsed.decisions == [.deny, .stop])
    }
    for (field, value) in [("class", JSON.string("new")), ("items", .string("cut")), ("items", .array([])),
      ("items", chatJSON(#"[{"label":"data","new":"...","truncated":true}]"#))] {
      var part = engine
      part[field] = value
      let parsed = try normalized(part)
      #expect(parsed.decisions == [.deny, .stop])
    }
    let malformed = try #require(ComposerState.pythonApproval(request(["args_preview": .string("{")])))
    #expect(malformed.decisions == [.deny, .stop])
    #expect(ChatWire.normalizePythonApprovalRequest(request(["needs_person": .string("true")])) == nil)
  }

  @Test func decisionBodiesUseWireNames() {
    #expect(PythonDecision.allCases.map(\.rawValue) == ["allow_once", "allow_for_run", "allow_for_chat", "deny", "stop"])
    let body = ComposerCommands.pythonDecision("r1", decision: .allowForRun, clientRequestID: "c")
    #expect(body["decision"] == .string("allow_for_run") && body["request_id"] == .string("r1"))
  }
}
