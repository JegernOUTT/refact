import Foundation
import Testing

@testable import RefactKit

/// Records posted command bodies and answers with scripted responses. No network.
actor ComposerPostScript {
  private(set) var bodies: [JSON] = []
  private var replies: [Result<(Int, JSON), Error>]
  init(_ replies: [Result<(Int, JSON), Error>]) { self.replies = replies }
  func handle(_ body: JSON) throws -> (status: Int, body: JSON) {
    bodies.append(body)
    guard !replies.isEmpty else { return (202, .object(["status": .string("accepted")])) }
    let (status, reply) = try replies.removeFirst().get()
    return (status, reply)
  }
}

@MainActor @Suite struct ComposerControllerTests {
  func make(_ replies: [Result<(Int, JSON), Error>] = []) -> (ComposerController, ComposerPostScript) {
    let script = ComposerPostScript(replies)
    let controller = ComposerController(post: { try await script.handle($0) }, timeout: .milliseconds(40))
    return (controller, script)
  }

  func http(_ status: Int, _ body: String = "{}") -> HTTPFailure { HTTPFailure(status: status, body: Data(body.utf8)) }

  @Test func sendIsSingleFlightAndKeepsDraftOnFailure() async {
    let (controller, _) = make()
    var calls = 0
    let first = Task { @MainActor in
      await controller.send(" hi \n", contexts: []) { text, images, contexts in
        calls += 1
        #expect(text == " hi \n" && images.isEmpty && contexts.isEmpty)
        try await Task.sleep(for: .milliseconds(30))
      }
    }
    while !controller.sending { await Task.yield() }
    let second = await controller.send("hi", contexts: []) { _, _, _ in calls += 1 }
    #expect(second == false)
    #expect(await first.value == true)
    #expect(calls == 1 && !controller.sending)

    let failed = await controller.send("again", contexts: []) { _, _, _ in throw self.http(500) }
    #expect(failed == false)
    #expect(controller.actionError?.hasPrefix("Delivery not confirmed.") == true)
  }

  @Test func sendNeedsContent() async {
    let (controller, _) = make()
    #expect(await controller.send("  ", contexts: []) { _, _, _ in Issue.record("must not send") } == false)
    var ids: [String] = []
    #expect(await controller.send("", contexts: ["ctx"]) { _, _, contexts in ids = contexts } == true)
    #expect(ids == ["ctx"])
  }

  @Test func settingsWaitForObservedRevision() async throws {
    let receipt = JSON.object(["status": .string("applied")])
    let (controller, script) = make([.success((200, receipt))])
    await controller.applySettings(.object(["model": .string("test/model")]))
    #expect(controller.settings == .failed("Settings are not loaded yet. Try again in a moment."))
    #expect(await script.bodies.isEmpty)

    controller.observe(revision: "rev.1")
    // The receipt lacks the matching mutation id, so the outcome is not confirmed.
    await controller.applySettings(.object(["model": .string("test/model")]))
    #expect(controller.settings == .uncertain("Could not confirm the settings change. Refresh and review settings."))
    #expect(!controller.canSend(text: "next", contexts: 0))
    controller.observedSnapshot(revision: nil)
    #expect(controller.settings.blocked)
    controller.observedSnapshot(revision: "rev.1")
    #expect(controller.canSend(text: "next", contexts: 0))
    #expect(controller.settings.message?.contains("Review") == true)
    let posted = try #require(await script.bodies.first)
    #expect(posted["mutation"]["expected_revision"] == .string("rev.1"))
  }

  @Test func settingsCompleteWhenRevisionAdvances() async throws {
    let script = ComposerPostScript([])
    let controller = ComposerController(
      post: { body in
        _ = try await script.handle(body)
        let id = body["mutation"]["mutation_id"]
        return (200, .object(["status": .string("applied"), "settings": .object([
          "status": .string("applied"), "mutation_id": id,
          "result_revision": .string("rev.2"), "current_revision": .string("rev.2"),
        ])]))
      }, timeout: .milliseconds(40))
    controller.observe(revision: "rev.1")
    await controller.applySettings(.object(["model": .string("x")]))
    #expect(controller.settings.working)
    #expect(!controller.canSend(text: "draft", contexts: 0))
    #expect(!(await controller.send("draft", contexts: []) { _, _, _ in Issue.record("sent before confirmation") }))
    controller.observe(revision: "rev.2")
    #expect(controller.canSend(text: "draft", contexts: 0))
    #expect(controller.settings == .idle)
  }

  @Test func settingsConflictIsDefinite() async {
    let (controller, _) = make([.failure(http(409, #"{"code":"settings_conflict"}"#))])
    controller.observe(revision: "rev.1")
    await controller.applySettings(.object(["model": .string("x")]))
    #expect(controller.settings == .failed(ComposerCommands.settingsChanged))
    controller.observe(revision: "rev.2")
    #expect(controller.settings == .idle, "a fresh revision clears the stale-settings note")
  }

  @Test func partiallyStaleToolSelectionDoesNotPost() async {
    let (controller, script) = make()
    controller.observe(tools: ["a"])
    let pauses = ["a", "old"].map {
      ComposerToolPause(toolCallID: $0, kind: "confirmation", toolName: "shell", command: "", rule: "")
    }
    await controller.decideTools(pauses, accepted: true)
    #expect(await script.bodies.isEmpty)
  }

  @Test func toolDecisionsAwaitClearedPauses() async throws {
    let (controller, script) = make()
    let pauses = [
      ComposerToolPause(toolCallID: "a", kind: "confirmation", toolName: "shell", command: "", rule: ""),
      ComposerToolPause(toolCallID: "a", kind: "denial", toolName: "shell", command: "", rule: ""),
    ]
    await controller.decideTools(pauses, accepted: true)
    #expect(await script.bodies.isEmpty, "no decision without an observed pause")
    controller.observe(tools: ["a"])
    await controller.decideTools(pauses, accepted: true)
    let body = try #require(await script.bodies.first)
    #expect(body["decisions"].array.count == 1)
    #expect(body["decisions"].array.first?["accepted"] == .bool(false))
    #expect(controller.tools.working)
    await controller.decideTools(pauses, accepted: false)
    #expect(await script.bodies.count == 1, "blocked while awaiting confirmation")
    controller.observe(tools: [])
    #expect(controller.tools == .idle)
  }

  @Test func unconfirmedDecisionBlocksUntilStateChanges() async throws {
    let (controller, script) = make()
    let pause = ComposerToolPause(toolCallID: "a", kind: "confirmation", toolName: "shell", command: "", rule: "")
    controller.observe(tools: ["a"])
    await controller.decideTools([pause], accepted: true)
    let deadline = ContinuousClock.now + .seconds(3)
    while controller.tools.working && ContinuousClock.now < deadline {
      try await Task.sleep(for: .milliseconds(10))
    }
    #expect(controller.tools == .uncertain(ComposerController.unconfirmed))
    await controller.decideTools([pause], accepted: true)
    #expect(await script.bodies.count == 1)
    controller.checkStatus("tools")
    #expect(controller.tools.working)
    controller.observe(tools: [])
    #expect(controller.tools == .idle)
  }

  @Test func toolDecisionErrors() async {
    let pause = ComposerToolPause(toolCallID: "a", kind: "confirmation", toolName: "shell", command: "", rule: "")
    let (rejected, _) = make([.failure(http(409, #"{"error":"Refresh native state before responding"}"#))])
    rejected.observe(tools: ["a"])
    await rejected.decideTools([pause], accepted: true)
    #expect(rejected.tools == .failed("Refresh native state before responding"))
    let (unknown, _) = make([.failure(URLError(.networkConnectionLost))])
    unknown.observe(tools: ["a"])
    await unknown.decideTools([pause], accepted: true)
    #expect(unknown.tools.blocked && !unknown.tools.working)
  }

  @Test func pythonDecisionsAreGuardedByShownRequest() async throws {
    let request = ComposerPythonApproval(
      requestID: "r1", toolCallID: "t", toolName: "patch", preview: "{}", command: nil, rule: "", editing: true)
    let (controller, script) = make([.success((200, .object(["status": .string("ok")]))), .failure(http(400, #"{"error":"gone"}"#))])
    controller.observe(python: ["r1"])
    await controller.decidePython(request, decision: .allowOnce)
    #expect(await script.bodies.isEmpty)
    controller.observe(python: [request])
    await controller.decidePython(request, decision: .allowForChat)
    #expect(await script.bodies.first?["decision"] == .string("allow_for_chat"))
    controller.observe(python: [ComposerPythonApproval]())
    #expect(controller.python == .idle)
    controller.observe(python: [request])
    await controller.decidePython(request, decision: .stop)
    #expect(controller.python == .failed("The engine refused this decision: gone"))
  }

  @Test func pythonRejectsStaleAndUnofferedDecisions() async {
    let shown = ComposerPythonApproval(
      requestID: "r1", toolCallID: "t", toolName: "patch", preview: "{}", command: nil, rule: "",
      editing: true, needsPerson: true)
    let (controller, script) = make()
    controller.observe(python: [shown])
    await controller.decidePython(shown, decision: .allowForRun)
    var changed = shown
    changed.engine = ComposerEngineRequest(fallbackFor: "engine.settings.set")
    await controller.decidePython(changed, decision: .allowOnce)
    let second = ComposerPythonApproval(
      requestID: "r2", toolCallID: "t", toolName: "shell", preview: "", command: "ls", rule: "", editing: false)
    controller.observe(python: [shown, second])
    await controller.decidePython(second, decision: .deny)
    #expect(await script.bodies.isEmpty)
    await controller.decidePython(shown, decision: .allowOnce)
    #expect(await script.bodies.count == 1)
    #expect(await script.bodies.first?["request_id"] == .string("r1"))
  }

  @Test func settingsRefuseApprovalFields() async {
    let (controller, script) = make()
    controller.observe(revision: "a.1")
    await controller.applySettings(.object(["auto_approve_dangerous_commands": .bool(true)]))
    #expect(await script.bodies.isEmpty)
    #expect(controller.settings == .failed("This setting can't be changed here."))
  }

  @Test func answersRequireCompleteConsent() async throws {
    let set = try #require(ComposerState.questionSets([ComposerStateTests.set()]).first)
    let (controller, script) = make()
    controller.observe(questions: [set.id])
    await controller.answer(set, ["q1": .yesNo(true)])
    #expect(await script.bodies.isEmpty)
    if case .failed = controller.answers {} else { Issue.record("expected a validation failure") }
    await controller.answer(set, ["q1": .yesNo(true), "q2": .choice("A")])
    let body = try #require(await script.bodies.first)
    #expect(body["type"] == .string("answer_questions") && body["priority"] == .bool(true))
    controller.observe(questions: [])
    #expect(controller.answers == .idle)
  }

  @Test func refreshedDecisionRequiresExplicitNewAction() async throws {
    let (controller, script) = make([.failure(http(409, #"{"code":"outcome_unknown"}"#))])
    let pause = ComposerToolPause(toolCallID: "a", kind: "confirmation", toolName: "shell", command: "pwd", rule: "")
    controller.observe(tools: ["a"])
    await controller.decideTools([pause], accepted: true)
    controller.observe(tools: ["a", "b"])
    controller.observedSnapshot(revision: nil)
    #expect(controller.tools.blocked)
    controller.checkStatus("tools")
    controller.observe(tools: ["a"])
    #expect(controller.tools.blocked)
    controller.observedSnapshot(revision: nil)
    #expect(!controller.tools.blocked)
    #expect(await script.bodies.count == 1)
    await controller.decideTools([pause], accepted: false)
    let decisions = await script.bodies.map { $0["decisions"].array.first?["accepted"].bool }
    #expect(decisions == [true, false])
  }

  @Test func mixedDecisionNeverWidensApproval() async throws {
    let (controller, script) = make()
    let pauses = ["confirmation", "denial", "new_kind"].map {
      ComposerToolPause(toolCallID: $0, kind: $0, toolName: "shell", command: "pwd", rule: "")
    }
    controller.observe(tools: Set(pauses.map(\.toolCallID)))
    await controller.decideTools(pauses, accepted: true)
    let body = try #require(await script.bodies.first)
    #expect(body["decisions"].array.map { $0["accepted"].bool } == [true, false, false])
    controller.observe(tools: [])
    controller.observe(tools: Set(pauses.map(\.toolCallID)))
    await controller.decideTools(pauses, accepted: false)
    let second = try #require(await script.bodies.last)
    #expect(second["decisions"].array.map { $0["accepted"].bool } == [false, false, false])
  }

  @Test func lostPythonAndAnswerReceiptsWaitForCheckedSnapshot() async throws {
    let (controller, script) = make([.failure(URLError(.timedOut)), .failure(URLError(.cancelled))])
    let request = ComposerPythonApproval(requestID: "r", toolCallID: "t", toolName: "patch", preview: "{}",
      command: nil, rule: "edit", editing: true)
    let set = try #require(ComposerState.questionSets([ComposerStateTests.set()]).first)
    controller.observe(questions: [set.id])
    controller.observe(python: [request])
    await controller.decidePython(request, decision: .deny)
    await controller.answer(set, ["q1": .yesNo(false), "q2": .choice("A")])
    #expect(controller.python.blocked && controller.answers.blocked)
    controller.checkStatus("python")
    controller.observedSnapshot(revision: nil)
    #expect(!controller.python.blocked && controller.answers.blocked)
    controller.checkStatus("answers")
    controller.observedSnapshot(revision: nil)
    #expect(!controller.answers.blocked)
    #expect(await script.bodies.count == 2)
  }

  @Test func catalogRecoversAfterTransientUnavailable() {
    let (controller, _) = make()
    controller.apply(topic: "catalog.caps", event: BusEvent(
      type: "unavailable", payload: .object(["code": .string("unavailable"), "message": .string("Starting")])))
    #expect(controller.caps == nil && controller.catalogIssue == "Starting")
    let full = JSON.object(["schema_version": .number(1), "sections": .object(["caps": ComposerFixtures.standardCaps])])
    controller.apply(topic: "catalog.caps", event: BusEvent(type: "snapshot", payload: full))
    #expect(controller.caps?.defaultModel == "openai/gpt-test" && controller.catalogIssue == nil)
    controller.apply(topic: "catalog.caps", event: BusEvent(type: "refreshing", payload: .null))
    #expect(controller.caps != nil)
    let bad = JSON.object(["schema_version": .number(1), "section": .string("caps"), "value": .object([:])])
    controller.apply(topic: "catalog.caps", event: BusEvent(type: "delta", payload: bad))
    #expect(controller.caps == nil && controller.catalogIssue == "Model capabilities are unavailable.")
    controller.apply(topic: "catalog.caps", event: BusEvent(type: "reset", payload: .null))
    #expect(controller.catalogIssue == nil)
  }
}
