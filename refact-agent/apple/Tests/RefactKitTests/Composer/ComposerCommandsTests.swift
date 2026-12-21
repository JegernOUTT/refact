import Foundation
import Testing

@testable import RefactKit

@Suite struct ComposerCommandsTests {
  @Test func versionedSettingsCarriesOnlyAllowedFields() {
    let body = ComposerCommands.settings(
      expected: "rev.1", mutationID: "m1", patch: .object(["model": .string("x")]), requestID: "r1")
    #expect(Set(body.object.keys) == ["type", "client_request_id", "mutation"])
    #expect(body["type"] == .string("set_params_versioned"))
    #expect(body["mutation"] == .object([
      "expected_revision": .string("rev.1"), "mutation_id": .string("m1"),
      "patch": .object(["model": .string("x")]),
    ]))
  }

  @Test func decisionAndAnswerBodies() throws {
    let pauses = ["a", "b"].map {
      ComposerToolPause(toolCallID: $0, kind: "confirmation", toolName: "shell", command: "pwd", rule: "")
    }
    let tools = ComposerCommands.toolDecisions(pauses, accepted: false, requestID: "r")
    #expect(tools["type"] == .string("tool_decisions"))
    #expect(tools["decisions"].array.map { $0["accepted"] } == [.bool(false), .bool(false)])
    let python = ComposerCommands.pythonDecision("req", decision: .deny, clientRequestID: "r")
    #expect(python == .object([
      "type": .string("python_approval_decision"), "client_request_id": .string("r"),
      "request_id": .string("req"), "decision": .string("deny"),
    ]))
    let set = try #require(ComposerState.questionSets([ComposerStateTests.set()]).first)
    let answers = ComposerCommands.answers(set, answers: [], requestID: "r")
    #expect(answers["priority"] == .bool(true) && answers["asked_at_ms"] == .number(1_700_000_000_000))
    #expect(answers["tool_call_id"] == .string("ask_1"))
  }

  @Test func validatesSettingsReceipts() throws {
    func receipt(_ id: String, status: String = "applied", result: String = "a.2", current: String = "a.2") -> JSON {
      .object(["status": .string(status), "settings": .object([
        "status": .string(status), "mutation_id": .string(id),
        "result_revision": .string(result), "current_revision": .string(current),
      ])])
    }
    #expect(try ComposerCommands.appliedRevision(receipt("M1"), mutationID: "m1") == "a.2")
    #expect(throws: ComposerFailure.self) { try ComposerCommands.appliedRevision(receipt("other"), mutationID: "m1") }
    #expect(throws: ComposerFailure(message: ComposerCommands.settingsChanged, definite: true)) {
      try ComposerCommands.appliedRevision(receipt("m1", result: "a.2", current: "a.3"), mutationID: "m1")
    }
    var mixed = receipt("m1")
    mixed["status"] = .string("replayed")
    #expect(throws: ComposerFailure.self) { try ComposerCommands.appliedRevision(mixed, mutationID: "m1") }
  }

  @Test func classifiesFailures() {
    func http(_ status: Int, _ body: String) -> HTTPFailure { HTTPFailure(status: status, body: Data(body.utf8)) }
    #expect(ComposerCommands.failure(http(409, #"{"code":"settings_conflict"}"#))
      == ComposerFailure(message: ComposerCommands.settingsChanged, definite: true))
    #expect(ComposerCommands.failure(http(400, #"{"error":"  bad\n  input "}"#))
      == ComposerFailure(message: "bad input", definite: true))
    #expect(ComposerCommands.failure(http(500, "{}")).definite == false)
    #expect(ComposerCommands.failure(http(408, "{}")).definite == false)
    #expect(ComposerCommands.failure(URLError(.timedOut)).definite == false)
  }

  @Test func buildsWebDeepLink() throws {
    let url = try #require(URL(string: "https://example.test/p/demo/"))
    #expect(ComposerCommands.webURL(url, chatID: "a b")?.absoluteString == "https://example.test/p/demo/?chat=a%20b")
    #expect(ComposerCommands.path("a/b") == "v1/chats/a%2Fb/commands")
  }
}
