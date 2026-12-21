import Foundation
import Testing

@testable import RefactKit

private struct Offline: LocalizedError {
  var errorDescription: String? { "offline" }
}

private actor Bodies {
  private(set) var list: [JSON] = []
  func add(_ body: JSON) { list.append(body) }
}

@MainActor
private func settle(_ condition: () -> Bool) async {
  for _ in 0..<300 where !condition() {
    try? await Task.sleep(for: .milliseconds(10))
  }
}

@Suite struct QuestionResponseTests {
  static func question(_ id: String, _ type: String, _ text: String, _ options: [String]? = nil) -> JSON {
    var o: [String: JSON] = ["id": .string(id), "type": .string(type), "text": .string(text)]
    if let options { o["options"] = .array(options.map { JSON.string($0) }) }
    return .object(o)
  }

  static let three: [JSON] = [
    question("one", "single_select", "Choose a direction", ["A", "B"]),
    question("many", "multi_select", "Choose features", ["X", "Y"]),
    question("yes", "yes_no", "Continue?"),
  ]

  static func raw(_ extra: [String: JSON] = [:]) -> JSON {
    var o: [String: JSON] = [
      "tool_call_id": .string("ask-flex"), "asked_at_ms": .number(42), "status": .string("pending"),
      "response_protocol_version": .number(2), "questions": .array(three),
    ]
    for (key, value) in extra { o[key] = value }
    return .object(o)
  }

  static func set(_ extra: [String: JSON] = [:]) throws -> QuestionResponseSet {
    try #require(QuestionResponseSet(raw(extra)))
  }

  static func q(_ set: QuestionResponseSet, _ id: String) throws -> QuestionResponseQuestion {
    try #require(set.questions.first { $0.id == id })
  }

  // MARK: Parsing (fail-closed)

  @Test func parsesV2AndRejectsAnythingMalformed() throws {
    let set = try Self.set()
    #expect(set.toolCallID == "ask-flex" && set.askedAtMs == 42 && set.pending && !set.approval)
    #expect(set.questions.map(\.kind) == [.single, .multi, .yesNo])
    #expect(set.questions[0].options == ["A", "B"] && set.questions[2].options.isEmpty)
    #expect(try Self.set(["tool_call_id": .string("agent-approval:1")]).approval)

    let bad: [[String: JSON]] = [
      ["response_protocol_version": .number(1)],
      ["response_protocol_version": .null],
      ["tool_call_id": .string("")],
      ["asked_at_ms": .number(1.5)],
      ["asked_at_ms": .number(-1)],
      ["asked_at_ms": .string("42")],
      ["asked_at_ms": .number(9_007_199_254_740_992)],
      ["status": .string("weird")],
      ["questions": .array([])],
      ["questions": .array([Self.question("a", "rating", "Rate")])],
      ["questions": .array([Self.question("a", "yes_no", "A"), Self.question("a", "yes_no", "B")])],
      ["questions": .array([Self.question("", "yes_no", "A")])],
      ["questions": .array([Self.question("a", "single_select", "A", ["x", "x"])])],
      ["questions": .array([.object(["id": .string("a"), "type": .string("multi_select"),
        "text": .string("A"), "options": .array([.number(1)])])])],
      ["questions": .array([.object(["id": .string("a"), "type": .string("yes_no")])])],
    ]
    for extra in bad { #expect(QuestionResponseSet(Self.raw(extra)) == nil, "\(extra)") }
    #expect(QuestionResponseSet(.null) == nil)
  }

  // MARK: Web `questionResponse`

  @Test func unansweredQuestionsNeverImplyAnAnswer() throws {
    let set = try Self.set([
      "questions": .array(Self.three + [Self.question("free", "free_text", "Why?")])
    ])
    for question in set.questions {
      #expect(QuestionResponses.item(question, QuestionResponseDraft()) == nil)
    }
    #expect(
      QuestionResponses.progress(set.questions, [:])
        == QuestionResponses.Progress(answered: 0, skipped: 0, remaining: 4))
    #expect(QuestionResponses.response(set.questions, [:], comments: "") == nil)
  }

  @Test func yesNoNeedsAnExplicitChoice() throws {
    let yes = try Self.q(Self.set(), "yes")
    func answer(_ text: String) -> JSON? {
      QuestionResponses.item(yes, QuestionResponseDraft(value: .text(text)))
    }
    #expect(answer("Yes") == .object([
      "id": .string("yes"), "disposition": .string("answered"), "answer": .bool(true),
      "explanation": .string(""),
    ]))
    #expect(answer("No")?["answer"] == .bool(false))
    #expect(answer("") == nil && answer("maybe") == nil && answer("yes") == nil)
    #expect(QuestionResponses.item(yes, QuestionResponseDraft(value: .list([]))) == nil)
  }

  @Test func choicesMustBeOfferedAndKeepClickOrder() throws {
    let set = try Self.set()
    let one = try Self.q(set, "one")
    let many = try Self.q(set, "many")
    #expect(QuestionResponses.item(one, .init(value: .text("B")))?["answer"] == .string("B"))
    #expect(QuestionResponses.item(one, .init(value: .text("C"))) == nil)
    #expect(QuestionResponses.item(one, .init(value: .text("  "))) == nil)
    #expect(QuestionResponses.item(many, .init(value: .list([])))?["answer"] == .array([]))
    #expect(
      QuestionResponses.item(many, .init(value: .list(["Y", "X"])))?["answer"]
        == .array([.string("Y"), .string("X")]))
    #expect(QuestionResponses.item(many, .init(value: .list(["Z"]))) == nil)
    #expect(QuestionResponses.item(many, .init(value: .text("X"))) == nil)
  }

  @Test func freeTextCustomAndSkipMatchWeb() throws {
    let set = try Self.set(["questions": .array([Self.question("free", "free_text", "Why?")])])
    let free = set.questions[0]
    #expect(QuestionResponses.item(free, .init(value: .text("  hi ")))?["answer"] == .string("  hi "))
    #expect(QuestionResponses.item(free, .init(value: .text(" \n "))) == nil)
    let yes = try Self.q(Self.set(), "yes")
    #expect(QuestionResponses.item(yes, .init(mode: .custom, custom: "   ")) == nil)
    #expect(
      QuestionResponses.item(yes, .init(mode: .custom, value: .text("Yes"), custom: "Ask me later"))
        == .object([
          "id": .string("yes"), "disposition": .string("custom"), "answer": .string("Ask me later"),
          "explanation": .string(""),
        ]))
    let skipped = QuestionResponseDraft(
      mode: .custom, value: .text("Yes"), custom: "kept", explanation: "why", skipped: true)
    #expect(QuestionResponses.item(yes, skipped) == .object([
      "id": .string("yes"), "disposition": .string("skipped"), "explanation": .string("why"),
    ]))
    var undone = skipped
    undone.skipped = false
    #expect(QuestionResponses.item(yes, undone)?["answer"] == .string("kept"))
  }

  /// Web test "submits custom text, explicit none, skip, explanations and overall comments".
  @Test func submitsCustomNoneSkipExplanationAndComments() throws {
    let set = try Self.set()
    let drafts: [String: QuestionResponseDraft] = [
      "one": .init(mode: .custom, custom: "Neither; combine them.", explanation: "Keep it simple."),
      "many": .init(value: .list([])),
      "yes": .init(skipped: true),
    ]
    #expect(QuestionResponses.progress(set.questions, drafts).text == "2 answered · 1 skipped · 0 remaining")
    let response = try #require(QuestionResponses.response(set.questions, drafts, comments: "Start small."))
    #expect(response == .object([
      "answers": .array([
        .object([
          "id": .string("one"), "disposition": .string("custom"),
          "answer": .string("Neither; combine them."), "explanation": .string("Keep it simple."),
        ]),
        .object([
          "id": .string("many"), "disposition": .string("answered"), "answer": .array([]),
          "explanation": .string(""),
        ]),
        .object(["id": .string("yes"), "disposition": .string("skipped"), "explanation": .string("")]),
      ]),
      "overall_comments": .string("Start small."),
    ]))
    let body = QuestionResponses.commandBody(set: set, response: response, requestID: "req-1")
    #expect(body == .object([
      "type": .string("submit_question_response"), "tool_call_id": .string("ask-flex"),
      "asked_at_ms": .number(42), "response": response, "client_request_id": .string("req-1"),
      "priority": .bool(true),
    ]))
    let encoded = try #require(QuestionResponses.compact(body))
    #expect(encoded.contains("\"asked_at_ms\":42") && !encoded.contains("42.0"))
  }

  @Test func skipRemainingOnlySkipsUnresolvedAndKeepsDrafts() throws {
    let set = try Self.set()
    let drafts: [String: QuestionResponseDraft] = [
      "one": .init(mode: .custom, custom: "My draft"),
      "many": .init(value: .list(["Z"]), explanation: "kept"),
    ]
    let next = QuestionResponses.skipRemaining(set.questions, drafts)
    #expect(next["one"] == drafts["one"])
    #expect(next["many"]?.skipped == true && next["many"]?.explanation == "kept")
    #expect(next["many"]?.value == .list(["Z"]))
    #expect(next["yes"] == QuestionResponseDraft(skipped: true))
    #expect(QuestionResponses.progress(set.questions, next).text == "1 answered · 2 skipped · 0 remaining")
  }

  @Test func clampsTextLikeWebMaxLength() {
    #expect(QuestionResponses.clamp(String(repeating: "a", count: 9000)).count == 8192)
    #expect(QuestionResponses.clamp("short") == "short")
  }

  // MARK: Labels and resolved display

  @Test func labelsMatchResponseLabel() {
    func label(_ fields: [String: JSON]) -> String { QuestionResponses.label(.object(fields)) }
    #expect(label(["disposition": .string("skipped"), "answer": .bool(true)]) == "Skipped")
    #expect(label(["disposition": .string("answered"), "answer": .bool(true)]) == "Yes")
    #expect(label(["disposition": .string("answered"), "answer": .bool(false)]) == "No")
    #expect(label(["disposition": .string("answered"), "answer": .array([])]) == "None of these")
    #expect(
      label(["disposition": .string("answered"), "answer": .array([.string("X"), .string("Y")])])
        == "X, Y")
    #expect(label(["disposition": .string("custom"), "answer": .string("Neither")]) == "Neither")
  }

  @Test func resolvedEntriesShowHumanValuesSkipsAndComments() throws {
    let set = try Self.set([
      "status": .string("answered"),
      "response": .object([
        "answers": .array([
          .object(["id": .string("one"), "disposition": .string("custom"), "answer": .string("Neither"),
            "explanation": .string("")]),
          .object(["id": .string("many"), "disposition": .string("skipped"), "explanation": .string("later")]),
          .object(["id": .string("yes"), "disposition": .string("answered"), "answer": .bool(false)]),
        ]),
        "overall_comments": .string("Global context"),
      ]),
    ])
    let entries = QuestionResponses.entries(set: set, displayed: set.response)
    #expect(entries.map(\.answer) == ["Custom answer: Neither", "Skipped", "No"])
    #expect(entries.map(\.explanation) == [nil, "later", nil])
    #expect(QuestionResponses.comments(set.response) == "Global context")
    #expect(QuestionResponses.comments(nil) == nil)

    let legacy = try Self.set([
      "status": .string("answered"),
      "answers": .array([.object(["id": .string("yes"), "answer": .bool(true)])]),
    ])
    #expect(QuestionResponses.entries(set: legacy, displayed: nil).map(\.answer) == ["No answer", "No answer", "Yes"])

    let withdrawn = try Self.set(["status": .string("cancelled")])
    #expect(QuestionResponses.entries(set: withdrawn, displayed: nil).allSatisfy { $0.answer == "No response submitted" })
  }

  @Test func phasesMatchQuestionState() throws {
    let pending = try Self.set()
    #expect(QuestionResponses.phase(showForm: true, error: nil, set: pending) == .pending)
    #expect(QuestionResponses.phase(showForm: true, error: "", set: pending) == .pending)
    #expect(QuestionResponses.phase(showForm: true, error: "x", set: pending) == .sendFailed)
    #expect(QuestionResponses.phase(showForm: false, error: nil, set: pending) == .answered)
    let answered = try Self.set(["status": .string("answered")])
    let cancelled = try Self.set(["status": .string("cancelled")])
    #expect(QuestionResponses.phase(showForm: false, error: nil, set: answered) == .answered)
    #expect(QuestionResponses.phase(showForm: false, error: nil, set: cancelled) == .cancelled)
    #expect(QuestionResponses.Phase.pending.label(count: 3) == "Needs you · 3 questions")
    #expect(QuestionResponses.Phase.pending.label(count: 1) == "Needs you")
    #expect(QuestionResponses.Phase.cancelled.label(count: 3) == "Withdrawn")
  }

  @Test func ackTruthinessReceiptsAndInstances() throws {
    #expect(!QuestionResponses.truthy(.null) && !QuestionResponses.truthy(.bool(false)))
    #expect(!QuestionResponses.truthy(.number(0)) && !QuestionResponses.truthy(.string("")))
    #expect(QuestionResponses.truthy(.bool(true)) && QuestionResponses.truthy(.number(1)))
    #expect(QuestionResponses.confirms(.null, requestID: "r"))
    #expect(QuestionResponses.confirms(.object(["status": .string("queued")]), requestID: "r"))
    #expect(QuestionResponses.confirms(.object(["client_request_id": .string("r")]), requestID: "r"))
    #expect(!QuestionResponses.confirms(.object(["client_request_id": .string("other")]), requestID: "r"))
    let url = try #require(URL(string: "https://example.test/"))
    let base = try Self.set()
    let later = try Self.set(["asked_at_ms": .number(43)])
    let a = QuestionResponses.instance(baseURL: url, chatID: "c", set: base)
    #expect(a == QuestionResponses.instance(baseURL: url, chatID: "c", set: base))
    #expect(a != QuestionResponses.instance(baseURL: url, chatID: "c", set: later))
    #expect(a != QuestionResponses.instance(baseURL: url, chatID: "d", set: base))
  }

  // MARK: Submission lifecycle

  static let emptyQueue: JSON = .object(["queued_items": .array([])])
  static let answer: JSON = .object(["answers": .array([]), "overall_comments": .string("a")])
  static let other: JSON = .object(["answers": .array([]), "overall_comments": .string("b")])

  static func ids() -> () -> String {
    var n = 0
    return {
      n += 1
      return "id-\(n)"
    }
  }

  @Test func duplicateClicksAndResolvedSetsCannotSend() throws {
    var s = QuestionSubmission()
    let ids = Self.ids()
    let resolved = s.begin(Self.answer, pending: false, newID: ids)
    #expect(resolved == nil && !s.locked)
    let attemptResult = s.begin(Self.answer, pending: true, newID: ids)
    let attempt = try #require(attemptResult)
    #expect(attempt.requestID == "id-1" && s.locked && s.sending && s.requestID == "id-1")
    let duplicate = s.begin(Self.answer, pending: true, newID: ids)
    #expect(duplicate == nil)
    s.succeeded(attempt)
    #expect(s.sent == Self.answer && !s.sending && s.locked && !s.showForm(pending: true))
    let afterSend = s.begin(Self.answer, pending: true, newID: ids)
    #expect(afterSend == nil)
    #expect(s.showForm(pending: false) == false)
  }

  @Test func retryKeepsRequestIdentityUntilPayloadChanges() throws {
    var s = QuestionSubmission()
    let ids = Self.ids()
    let firstResult = s.begin(Self.answer, pending: true, newID: ids)
    let first = try #require(firstResult)
    s.failed(first, message: "definite refusal", definite: true)
    #expect(s.error == "definite refusal" && !s.locked && !s.sending && s.showForm(pending: true))
    let secondResult = s.begin(Self.answer, pending: true, newID: ids)
    let second = try #require(secondResult)
    #expect(second.requestID == first.requestID && s.error == nil)
    s.failed(second, message: nil, definite: true)
    #expect(s.error == QuestionSubmission.fallbackMessage)
    let changedResult = s.begin(Self.other, pending: true, newID: ids)
    let changed = try #require(changedResult)
    #expect(changed.requestID == "id-2")
  }

  @Test func timeoutKeepsIdentityAndStaleOutcomesAreIgnored() throws {
    var s = QuestionSubmission()
    let ids = Self.ids()
    let oldResult = s.begin(Self.answer, pending: true, newID: ids)
    let old = try #require(oldResult)
    let fired = s.timedOut(old)
    #expect(fired)
    #expect(s.error == QuestionSubmission.timeoutMessage && s.locked && !s.sending && s.sent == nil)
    let refired = s.timedOut(old)
    #expect(!refired)
    s.checked(sequence: 3, runtime: Self.emptyQueue)
    let premature = s.begin(Self.other, pending: true, newID: ids)
    #expect(premature == nil && s.needsCheck)
    s.checkStatus(sequence: 3)
    #expect(s.locked)
    s.checked(sequence: 3, runtime: Self.emptyQueue)
    let nextResult = s.begin(Self.answer, pending: true, newID: ids)
    let next = try #require(nextResult)
    #expect(next.requestID == old.requestID && next != old)
    s.succeeded(old)
    s.failed(old, message: "late", definite: true)
    #expect(s.sending && s.sent == nil && s.error == nil)
    s.succeeded(next)
    #expect(s.sent == Self.answer && !s.showForm(pending: true))
  }

  @Test func rejectionAckUnlocksDropsIdentityAndBeatsLateSuccess() throws {
    var s = QuestionSubmission()
    let ids = Self.ids()
    let attemptResult = s.begin(Self.answer, pending: true, newID: ids)
    let attempt = try #require(attemptResult)
    let accepted = s.acknowledged(.object(["accepted": .bool(true), "result": .null]), pending: true)
    #expect(!accepted && s.sending)
    let resolved = s.acknowledged(.object(["accepted": .bool(false)]), pending: false)
    #expect(!resolved && s.sending)
    let rejected = s.acknowledged(.object(["accepted": .bool(false), "result": .null]), pending: true)
    #expect(rejected)
    #expect(s.error == QuestionSubmission.rejectedMessage && s.requestID == nil && !s.locked && !s.sending)
    s.succeeded(attempt)
    #expect(s.sent == nil && s.showForm(pending: true))
    let retryResult = s.begin(Self.answer, pending: true, newID: ids)
    let retry = try #require(retryResult)
    #expect(retry.requestID == "id-2")
    s.succeeded(retry)
    let missing = s.acknowledged(.object(["result": .null]), pending: true)
    #expect(missing)
    #expect(s.sent == nil && s.error == QuestionSubmission.rejectedMessage)
  }

  @Test func cancellationResolutionAndCheckStatus() throws {
    var s = QuestionSubmission()
    let ids = Self.ids()
    let attemptResult = s.begin(Self.answer, pending: true, newID: ids)
    let attempt = try #require(attemptResult)
    let unrelated = s.cancelled(requestID: "other", pending: true)
    #expect(!unrelated && s.sending)
    let cancelled = s.cancelled(requestID: attempt.requestID, pending: true)
    #expect(cancelled)
    #expect(!s.locked && !s.sending && s.error == nil && s.requestID == nil)
    let freshResult = s.begin(Self.answer, pending: true, newID: ids)
    let fresh = try #require(freshResult)
    #expect(fresh.requestID == "id-2")
    s.succeeded(fresh)
    s.checkStatus(sequence: 7)
    #expect(s.locked && s.sent == Self.answer)
    s.checked(sequence: 6, runtime: Self.emptyQueue)
    #expect(s.locked && s.checkSequence == nil)
    for invalid in [JSON.null, .object(["queued_items": .array([.null])]),
      .object(["queued_items": .array([]), "queue_size": .number(1)])]
    {
      s.checkStatus(sequence: 7)
      s.checked(sequence: 8, runtime: invalid)
      #expect(s.locked && s.sent == Self.answer && s.checkSequence == nil)
    }
    s.checkStatus(sequence: 8)
    s.checked(sequence: 9, runtime: Self.emptyQueue)
    #expect(s.showForm(pending: true) && !s.locked)
    let againResult = s.begin(Self.answer, pending: true, newID: ids)
    let again = try #require(againResult)
    #expect(again.requestID == fresh.requestID)
    s.resolved()
    #expect(!s.sending && s.sent == nil && s.error == nil && s.active == nil)
  }

  // MARK: Model (injected sender; no network)

  static func yesSet() throws -> QuestionResponseSet {
    try set(["questions": .array([question("yes", "yes_no", "Continue?")])])
  }

  @MainActor @Test func modelRetriesWithTheSameRequestID() async throws {
    let set = try Self.yesSet()
    let model = NativeQuestionsModel(instance: "test-retry")
    model.newID = Self.ids()
    model.drafts = ["yes": .init(value: .text("No"))]
    let bodies = Bodies()
    let failing: NativeQuestionsModel.Send = { body in
      await bodies.add(body)
      throw Offline()
    }
    model.submit(set: set, send: failing)
    #expect(model.disabled)
    model.update("yes") { $0.value = .text("Yes") }
    #expect(model.drafts["yes"]?.value == .text("No"))
    await settle { !model.submission.sending }
    #expect(model.submission.error == "offline" && model.disabled)
    model.checkStatus(sequence: 1)
    model.checked(sequence: 2, runtime: Self.emptyQueue)
    #expect(!model.disabled)
    let succeeding: NativeQuestionsModel.Send = { body in
      await bodies.add(body)
      return .object(["client_request_id": body["client_request_id"], "status": .string("queued")])
    }
    model.submit(set: set, send: succeeding)
    await settle { model.submission.sent != nil }
    let sent = await bodies.list
    #expect(sent.count == 2)
    #expect(sent.map { $0["client_request_id"] } == [.string("id-1"), .string("id-1")])
    #expect(sent.first?["response"]["answers"].array.first?["answer"] == .bool(false))
    #expect(sent.first?["type"] == .string("submit_question_response"))
  }

  @MainActor @Test func modelRefusesIncompleteOrUnconfirmedResponses() async throws {
    let set = try Self.yesSet()
    let model = NativeQuestionsModel(instance: "test-incomplete")
    let bodies = Bodies()
    let mismatched: NativeQuestionsModel.Send = { body in
      await bodies.add(body)
      return .object(["client_request_id": .string("someone-else")])
    }
    model.submit(set: set, send: mismatched)
    #expect(!model.disabled)
    let none = await bodies.list
    #expect(none.isEmpty)
    model.drafts = ["yes": .init(skipped: true)]
    model.submit(set: set, send: mismatched)
    await settle { !model.submission.sending }
    #expect(model.disabled && model.submission.needsCheck)
    model.submit(set: set, send: mismatched)
    #expect(!model.submission.sending)
    #expect(model.submission.error == QuestionResponses.unconfirmed && model.submission.sent == nil)
    let posted = await bodies.list
    #expect(posted.first?["response"]["answers"].array.first?["disposition"] == .string("skipped"))
  }

  @MainActor @Test func resolvedDraftsAreDroppedWithoutCrossingChats() {
    let first = NativeQuestionsRegistry()
    let second = NativeQuestionsRegistry()
    let model = first.model("pending")
    model.comments = "keep this draft"
    _ = first.model("resolved")
    first.retainPending(["pending"])
    #expect(first.existing("resolved") == nil)
    #expect(first.model("pending").comments == "keep this draft")
    #expect(second.model("pending").comments.isEmpty)
    first.retainPending([])
    #expect(first.existing("pending") == nil)
  }

  @MainActor @Test func modelTimeoutAbortsWithoutResubmitting() async throws {
    let set = try Self.yesSet()
    let model = NativeQuestionsModel(instance: "test-timeout")
    model.newID = Self.ids()
    model.timeout = .milliseconds(20)
    model.drafts = ["yes": .init(value: .text("No"))]
    let bodies = Bodies()
    let hanging: NativeQuestionsModel.Send = { body in
      await bodies.add(body)
      try await Task.sleep(for: .seconds(30))
      return .null
    }
    model.submit(set: set, send: hanging)
    await settle { model.submission.error != nil }
    #expect(model.submission.error == QuestionSubmission.timeoutMessage)
    #expect(model.disabled && model.drafts["yes"]?.value == .text("No"))
    model.submit(set: set, send: hanging)
    #expect(!model.submission.sending)
    model.checkStatus(sequence: 1)
    #expect(model.disabled)
    model.checked(sequence: 2, runtime: Self.emptyQueue)
    #expect(!model.disabled)
    let once = await bodies.list
    #expect(once.count == 1)
    model.timeout = .seconds(30)
    model.submit(set: set, send: { body in
      await bodies.add(body)
      return .null
    })
    await settle { model.submission.sent != nil }
    let twice = await bodies.list
    #expect(twice.map { $0["client_request_id"] } == [.string("id-1"), .string("id-1")])
  }

  @MainActor @Test func modelRejectionBeatsLateSuccessAndResolutionEndsWaits() async throws {
    let set = try Self.yesSet()
    let model = NativeQuestionsModel(instance: "test-reject")
    model.newID = Self.ids()
    model.drafts = ["yes": .init(value: .text("Yes"))]
    let late: NativeQuestionsModel.Send = { _ in
      try? await Task.sleep(for: .milliseconds(40))
      return .null
    }
    model.submit(set: set, send: late)
    model.acknowledged(.object(["accepted": .bool(false), "result": .null]))
    #expect(!model.disabled && model.submission.error == QuestionSubmission.rejectedMessage)
    try await Task.sleep(for: .milliseconds(120))
    #expect(model.submission.sent == nil && model.submission.error == QuestionSubmission.rejectedMessage)

    model.submit(set: set, send: late)
    #expect(model.submission.requestID == "id-2" && model.disabled)
    model.sync(pending: false)
    #expect(!model.disabled && model.submission.error == nil)
    try await Task.sleep(for: .milliseconds(120))
    #expect(model.submission.sent == nil)
    model.submit(set: set, send: late)
    #expect(!model.disabled)
  }
}
