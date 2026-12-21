import Foundation
import Testing

@testable import RefactKit

@Suite struct ComposerStateTests {
  #if !os(watchOS)
    @Test func phoneComposerReservesEveryBusyControlAtNarrowWidths() {
      // Two 44 pt tools; goal, queue and stop with their inter-button spacing.
      let tools: CGFloat = 44 + 2 + 44
      let actions: CGFloat = 44 + 2 + 44 + 4 + 44
      let exact = tools + PhoneComposerBudget.gap + actions
      for width in [exact - 1, exact, 280, 335, 390] {
        let row = PhoneComposerBudget(width: width, minimumTools: tools, minimumActions: actions,
          idealActions: actions + 40)
        #expect(row.stacked == (width < exact))
        #expect(row.tools >= tools && row.actions >= actions)
        if row.stacked {
          #expect(row.tools == width && row.actions == width)
        } else {
          #expect(row.tools + PhoneComposerBudget.gap + row.actions == width)
          #expect(row.actions <= actions + 40)
        }
      }
    }

    @Test func phoneComposerWrapsForLargeNativeButtonsAndRecoversWithoutGoal() {
      let width: CGFloat = 320 - 2 * 16 - 2 * 4
      let large = PhoneComposerBudget(width: width, minimumTools: 90, minimumActions: 190, idealActions: 230)
      #expect(large.stacked)
      let queued = PhoneComposerBudget(width: width, minimumTools: 90, minimumActions: 144, idealActions: 144)
      #expect(!queued.stacked && queued.actions == 144 && queued.tools == 132)
      let idle = PhoneComposerBudget(width: width, minimumTools: 44, minimumActions: 44, idealActions: 44)
      #expect(!idle.stacked && idle.tools == 232)
    }

    @MainActor @Test func queueRejectsEmptyDraftButAcceptsContextOnly() async {
      let controller = ComposerController(post: { _ in (202, .null) })
      var deliveries: [[String]] = []
      #expect(!controller.canSend(text: " \n", contexts: 0))
      let rejected = await controller.send(" \n", contexts: []) { _, _, ids in deliveries.append(ids) }
      #expect(!rejected && deliveries.isEmpty)
      #expect(controller.canSend(text: "follow up", contexts: 0))
      let accepted = await controller.send("", contexts: ["item"]) { _, _, ids in deliveries.append(ids) }
      #expect(accepted && deliveries == [["item"]])
    }
  #endif

  @Test func resolvesPausedToolNames() {
    let runtime = JSON.object(["pause_reasons": .array([
      .object(["type": .string("confirmation"), "tool_name": .string(""), "command": .string("rm -rf build"),
        "rule": .string("rm*"), "tool_call_id": .string("call_1")]),
      .object(["type": .string("denial"), "tool_name": .string(""), "command": .string("Run It"),
        "rule": .string(""), "tool_call_id": .string("call_2")]),
      .object(["type": .string("confirmation"), "tool_name": .string(""), "command": .string("shell ls"),
        "rule": .string(""), "tool_call_id": .string("call_3")]),
      .object(["type": .string("confirmation"), "tool_call_id": .string("")]),
    ])])
    let messages: [JSON] = [.object([
      "role": .string("assistant"),
      "tool_calls": .array([.object(["id": .string("call_1"), "function": .object(["name": .string("shell")])])]),
    ])]
    let pauses = ComposerState.pauses(runtime, messages: messages)
    #expect(pauses.map(\.toolName) == ["shell", "unknown", "shell"])
    #expect(pauses.map(\.denied) == [false, true, false])
  }

  @Test func summarisesPausesLikeWeb() {
    func pause(_ kind: String, _ name: String, _ rule: String = "") -> ComposerToolPause {
      ComposerToolPause(toolCallID: name, kind: kind, toolName: name, command: "", rule: rule)
    }
    #expect(ComposerState.pauseSummary([pause("confirmation", "shell", "rm*")]) == "Command needs confirmation due to `rm*` rule.")
    #expect(ComposerState.pauseSummary([pause("denial", "a"), pause("denial", "b")]) == "Commands were denied.")
    #expect(
      ComposerState.pauseSummary([pause("denial", "a"), pause("confirmation", "b")])
        == "Command was denied: a. Following command needs confirmation: b.")
  }

  @Test func validatesPythonApprovals() {
    let valid = JSON.object([
      "request_id": .string("r1"), "tool_call_id": .string("t1"), "run_id": .string("run"),
      "call_id": .string("c"), "tool_name": .string("patch"), "args_preview": .string("{}"),
      "rule": .string("edit"), "command": .null, "editing_tool": .bool(true), "created_at_ms": .number(1),
      "engine": .object(["items": .array([])]),
    ])
    var invalid = valid
    invalid["editing_tool"] = .null
    var undated = valid
    undated["created_at_ms"] = .string("1")
    let runtime = JSON.object(["python_approvals": .array([valid, invalid, undated])])
    let approvals = ComposerState.pythonApprovals(runtime)
    #expect(approvals.count == 1)
    #expect(ComposerState.unreadablePythonApprovals(runtime) == 2)
    #expect(approvals.first?.editing == true && approvals.first?.command == nil)
    #expect(approvals.first?.engine?.engineClass == .risky)
    #expect(approvals.first?.engine?.warning == ComposerEngineRequest.unreadableWarning)
    #expect(approvals.first?.permits == false)
  }

  static let questions = JSON.array([
    .object(["id": .string("q1"), "type": .string("yes_no"), "text": .string("Proceed?")]),
    .object(["id": .string("q2"), "type": .string("single_select"), "text": .string("Which?"),
      "options": .array([.string("A"), .string("B")])]),
    .object(["id": .string("q3"), "type": .string("multi_select"), "text": .string("Also?"),
      "options": .array([.string("X"), .string("Y")])]),
    .object(["id": .string("q4"), "type": .string("free_text"), "text": .string("Notes")]),
  ])

  static func set(_ status: String = "pending", version: Double? = nil, tool: String = "ask_1") -> JSON {
    var fields: [String: JSON] = [
      "tool_call_id": .string(tool), "asked_at_ms": .number(1_700_000_000_000),
      "status": .string(status), "questions": questions,
    ]
    if let version { fields["response_protocol_version"] = .number(version) }
    return .object(fields)
  }

  @Test func keepsOnlyPendingProtocolOneQuestionSets() {
    let sets = [Self.set(), Self.set("answered", tool: "b"), Self.set(version: 2, tool: "c")]
    let parsed = ComposerState.questionSets(sets)
    #expect(parsed.map(\.toolCallID) == ["ask_1"])
    #expect(parsed.first?.questions.map(\.kind) == [.yesNo, .single, .multi, .text])
    #expect(ComposerState.unsupportedQuestions(sets) == 0)
    #expect(ComposerState.unsupportedQuestions(sets + [Self.set(version: 3)]) == 1)
  }

  @Test func answersNeedExplicitConsent() throws {
    let set = try #require(ComposerState.questionSets([Self.set()]).first)
    #expect(ComposerState.answers(for: set, [:]) == nil)
    #expect(ComposerState.answers(for: set, ["q1": .yesNo(true)]) == nil)
    #expect(ComposerState.answers(for: set, ["q1": .yesNo(true), "q2": .choice("Z")]) == nil)
    let answers = try #require(
      ComposerState.answers(for: set, ["q1": .yesNo(false), "q2": .choice("B"), "q3": .choices(["Y", "nope"])]))
    #expect(answers == [
      .object(["id": .string("q1"), "answer": .bool(false)]),
      .object(["id": .string("q2"), "answer": .string("B")]),
      .object(["id": .string("q3"), "answer": .array([.string("Y")])]),
      .object(["id": .string("q4"), "answer": .string("")]),
    ])
  }

  @Test func measuresContextLikeUsageCounter() throws {
    let caps = ComposerCatalog.caps(ComposerFixtures.standardCaps)
    let thread = JSON.object(["model": .string("openai/gpt-test")])
    func assistant(_ prompt: Double, cacheRead: Double = 0, id: String = "call") -> JSON {
      .object([
        "role": .string("assistant"),
        "usage": .object(["prompt_tokens": .number(prompt), "cache_read_input_tokens": .number(cacheRead)]),
        "tool_calls": .array([.object(["id": .string(id)])]),
      ])
    }
    let messages = [assistant(100_000, cacheRead: 9_000), .object(["role": .string("user")]),
      .object(["role": .string("assistant")])]
    let usage = try #require(ComposerState.context(messages: messages, thread: thread, caps: caps))
    #expect(usage.tokens == 109_000 && usage.limit == 128_000 && usage.pressure == .warning)
    let capped = try #require(ComposerState.context(
      messages: messages, thread: .object(["model": .string("openai/gpt-test"), "context_tokens_cap": .number(110_000)]),
      caps: caps))
    #expect(capped.limit == 110_000 && capped.pressure == .full)
    let suppressed = try #require(ComposerState.context(messages: [assistant(127_000, id: "srvtoolu_1")], thread: thread, caps: caps))
    #expect(suppressed.pressure == .normal)
    #expect(ComposerState.context(messages: [], thread: thread, caps: caps) == nil)
    #expect(ComposerState.context(messages: [assistant(5e18, cacheRead: 5e18)], thread: thread, caps: caps) == nil)
    #expect(ComposerState.context(messages: [assistant(1000, cacheRead: -10)], thread: thread, caps: caps) == nil)
    #expect(ComposerState.context(messages: messages, thread: thread, caps: nil) == nil)
  }

  @Test func summarisesGoalAndRuntime() throws {
    let goal = try #require(ComposerState.goal(.object([
      "content": .string("\n  Ship composer  \nDetails"), "status": .string("active"), "active": .bool(true),
      "tasks": .array([.object(["status": .string("completed")]), .object(["status": .string("pending")])]),
    ])))
    #expect(goal == ComposerGoalSummary(title: "Ship composer", status: "active", active: true, done: 1, total: 2))
    #expect(ComposerState.goal(.null) == nil)
    #expect(ComposerState.goalStatus("budget_exhausted") == "Budget exhausted")
    #expect(ComposerState.activity(.object(["state": .string("executing_tools")])) == "Running tools…")
    #expect(ComposerState.activity(.object(["state": .string("idle")])) == nil)
    #expect(ComposerState.activity(.object(["state": .string("idle"), "is_compressing": .bool(true)])) == "Compressing context…")
    #expect(ComposerState.queued(.object(["queued_items": .array([.null, .null]), "queue_size": .number(5)])) == 2)
    #expect(ComposerState.queued(.object(["queue_size": .number(3)])) == 3)
  }
}
