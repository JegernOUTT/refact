import Foundation
import SwiftUI

// Native protocol-v2 question responses. Mirrors web `utils/questionResponses.ts`,
// `NativeQuestionResponse.tsx`, `QuestionResponseForm.tsx` and `chatCommands.ts`
// `submitQuestionResponse`: every question is answered, written in the user's own words or
// skipped explicitly; nothing stands in for consent, and malformed sets are never answerable.

// MARK: - Wire model

/// One question of a protocol-v2 set (web `PendingQuestion`).
struct QuestionResponseQuestion: Equatable, Sendable, Identifiable {
  enum Kind: String, Sendable {
    case yesNo = "yes_no"
    case single = "single_select"
    case multi = "multi_select"
    case text = "free_text"
  }

  let id: String
  let kind: Kind
  let text: String
  let options: [String]
}

/// A validated `pending_questions` entry with `response_protocol_version: 2`. Unknown question
/// types, statuses, duplicate ids/options or a non-integer `asked_at_ms` reject the whole set.
struct QuestionResponseSet: Equatable, Sendable {
  enum Status: String, Sendable {
    case pending, answered, cancelled
  }

  let toolCallID: String
  let askedAtMs: Double
  let status: Status
  let questions: [QuestionResponseQuestion]
  /// Resolved v2 response (`answers`, `overall_comments`), when the engine sent one.
  let response: JSON?
  /// Legacy `answers` (`{id, answer}`), shown as answered when there is no v2 response.
  let legacyAnswers: [JSON]

  var pending: Bool { status == .pending }
  /// Web `set.tool_call_id.startsWith("agent-approval:")`.
  var approval: Bool { toolCallID.hasPrefix("agent-approval:") }

  static let maxSafeInteger: Double = 9_007_199_254_740_991

  init?(_ value: JSON) {
    guard value["response_protocol_version"].int == 2,
      let tool = value["tool_call_id"].string, !tool.isEmpty,
      let asked = value["asked_at_ms"].double, asked >= 0, asked <= Self.maxSafeInteger,
      asked == asked.rounded(.towardZero),
      let statusText = value["status"].string, let status = Status(rawValue: statusText),
      case .array(let rows) = value["questions"], !rows.isEmpty
    else { return nil }
    var seen = Set<String>()
    var questions: [QuestionResponseQuestion] = []
    for row in rows {
      guard let id = row["id"].string, !id.isEmpty, seen.insert(id).inserted,
        let text = row["text"].string, let typeText = row["type"].string,
        let kind = QuestionResponseQuestion.Kind(rawValue: typeText)
      else { return nil }
      var options: [String] = []
      switch row["options"] {
      case .null:
        break
      case .array(let list):
        for option in list {
          guard let label = option.string, !options.contains(label) else { return nil }
          options.append(label)
        }
      default:
        return nil
      }
      questions.append(QuestionResponseQuestion(id: id, kind: kind, text: text, options: options))
    }
    self.toolCallID = tool
    self.askedAtMs = asked
    self.status = status
    self.questions = questions
    self.response = value["response"] == .null ? nil : value["response"]
    self.legacyAnswers = value["answers"].array
  }
}

/// Web `QuestionDraft`: the user's work on one question, kept across skip/undo and mode switches.
struct QuestionResponseDraft: Equatable, Sendable {
  enum Mode: String, Sendable {
    case standard, custom
  }

  enum Value: Equatable, Sendable {
    case text(String)
    case list([String])
  }

  var mode: Mode = .standard
  var value: Value?
  var custom = ""
  var explanation = ""
  var skipped = false
}

// MARK: - Pure rules

enum QuestionResponses {
  /// Web `maxLength={8192}` on every text field.
  static let maxText = 8192
  /// Web `QUESTION_RESPONSE_WAIT_MS`.
  static let waitLimit: Duration = .seconds(30)
  static let unconfirmed = "The engine did not confirm this response. Your draft is kept; check status before retrying."

  static func clamp(_ text: String) -> String {
    text.count > maxText ? String(text.prefix(maxText)) : text
  }

  private static func blank(_ text: String) -> Bool {
    text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
  }

  /// Web `questionResponse`: the item to send, or nil while the question is unresolved.
  /// Yes/No only maps the explicit "Yes" to `true`; choices must be offered options.
  static func item(_ question: QuestionResponseQuestion, _ draft: QuestionResponseDraft) -> JSON? {
    let id = JSON.string(question.id)
    let explanation = JSON.string(draft.explanation)
    if draft.skipped {
      return .object(["id": id, "disposition": .string("skipped"), "explanation": explanation])
    }
    if draft.mode == .custom {
      guard !blank(draft.custom) else { return nil }
      return .object([
        "id": id, "disposition": .string("custom"), "answer": .string(draft.custom),
        "explanation": explanation,
      ])
    }
    let answer: JSON
    if question.kind == .multi {
      guard case .list(let values)? = draft.value,
        values.allSatisfy({ question.options.contains($0) })
      else { return nil }
      answer = .array(values.map { JSON.string($0) })
    } else {
      guard case .text(let text)? = draft.value, !blank(text) else { return nil }
      switch question.kind {
      case .yesNo:
        guard text == "Yes" || text == "No" else { return nil }
        answer = .bool(text == "Yes")
      case .single:
        guard question.options.contains(text) else { return nil }
        answer = .string(text)
      case .text, .multi:
        answer = .string(text)
      }
    }
    return .object([
      "id": id, "disposition": .string("answered"), "answer": answer, "explanation": explanation,
    ])
  }

  /// Web `responseLabel`.
  static func label(_ item: JSON) -> String {
    if item["disposition"].string == "skipped" { return "Skipped" }
    switch item["answer"] {
    case .bool(let yes): return yes ? "Yes" : "No"
    case .array(let list):
      return list.isEmpty ? "None of these" : list.map { plain($0) }.joined(separator: ", ")
    case let other: return plain(other)
    }
  }

  private static func plain(_ value: JSON) -> String {
    switch value {
    case .null: return ""
    case .string(let text): return text
    default: return compact(value) ?? ""
    }
  }

  /// Deterministic JSON text; equal payloads compare equal (web `JSON.stringify`).
  static func compact(_ value: JSON) -> String? {
    let encoder = JSONEncoder()
    encoder.outputFormatting = [.sortedKeys]
    return (try? encoder.encode(value)).map { String(decoding: $0, as: UTF8.self) }
  }

  struct Progress: Equatable, Sendable {
    let answered: Int
    let skipped: Int
    let remaining: Int
    var text: String { "\(answered) answered · \(skipped) skipped · \(remaining) remaining" }
  }

  static func progress(
    _ questions: [QuestionResponseQuestion], _ drafts: [String: QuestionResponseDraft]
  ) -> Progress {
    let items = questions.map { item($0, drafts[$0.id] ?? QuestionResponseDraft()) }
    let skipped = items.filter { $0?["disposition"].string == "skipped" }.count
    let answered = items.filter { $0 != nil && $0?["disposition"].string != "skipped" }.count
    return Progress(
      answered: answered, skipped: skipped, remaining: questions.count - answered - skipped)
  }

  /// Web "Skip remaining": marks only unresolved questions skipped and keeps their drafts.
  static func skipRemaining(
    _ questions: [QuestionResponseQuestion], _ drafts: [String: QuestionResponseDraft]
  ) -> [String: QuestionResponseDraft] {
    var next = drafts
    for question in questions where item(question, drafts[question.id] ?? QuestionResponseDraft()) == nil {
      var draft = drafts[question.id] ?? QuestionResponseDraft()
      draft.skipped = true
      next[question.id] = draft
    }
    return next
  }

  /// The `QuestionResponse` to submit, or nil while any question remains.
  static func response(
    _ questions: [QuestionResponseQuestion], _ drafts: [String: QuestionResponseDraft],
    comments: String
  ) -> JSON? {
    var answers: [JSON] = []
    for question in questions {
      guard let answer = item(question, drafts[question.id] ?? QuestionResponseDraft()) else {
        return nil
      }
      answers.append(answer)
    }
    return .object(["answers": .array(answers), "overall_comments": .string(comments)])
  }

  /// Web `submitQuestionResponse` → `postChatCommand` body (always in the priority lane).
  static func commandBody(set: QuestionResponseSet, response: JSON, requestID: String) -> JSON {
    .object([
      "type": .string("submit_question_response"), "tool_call_id": .string(set.toolCallID),
      "asked_at_ms": .number(set.askedAtMs), "response": response,
      "client_request_id": .string(requestID), "priority": .bool(true),
    ])
  }

  /// JavaScript truthiness, so `ack.accepted` reads exactly as in the web reducer check.
  static func truthy(_ value: JSON) -> Bool {
    switch value {
    case .null: return false
    case .bool(let flag): return flag
    case .number(let n): return n != 0 && !n.isNaN
    case .string(let text): return !text.isEmpty
    case .array, .object: return true
    }
  }

  /// Web treats any 2xx as sent; a receipt that names another request is refused.
  static func confirms(_ receipt: JSON, requestID: String) -> Bool {
    guard case .object(let fields) = receipt, let echoed = fields["client_request_id"] else {
      return true
    }
    return echoed.string == requestID
  }

  /// Web `JSON.stringify([identity, threadId, tool_call_id, asked_at_ms])`.
  static func instance(baseURL: URL, chatID: String, set: QuestionResponseSet) -> String {
    compact(
      .array([
        .string(baseURL.absoluteString), .string(chatID), .string(set.toolCallID),
        .number(set.askedAtMs),
      ])) ?? "\(baseURL.absoluteString)|\(chatID)|\(set.toolCallID)|\(set.askedAtMs)"
  }

  /// Web `QuestionState` for the native card.
  enum Phase: String, Sendable {
    case pending
    case sendFailed = "send_failed"
    case answered, cancelled, unknown

    /// Web `QuestionTranscript` `stateView` status plus meta.
    func label(count: Int) -> String {
      switch self {
      case .pending: return count > 1 ? "Needs you · \(count) questions" : "Needs you"
      case .sendFailed: return "Needs you · send failed"
      case .answered: return "Done · answered"
      case .cancelled: return "Withdrawn"
      case .unknown: return "Unknown"
      }
    }
  }

  static func phase(showForm: Bool, error: String?, set: QuestionResponseSet) -> Phase {
    if showForm { return (error ?? "").isEmpty ? .pending : .sendFailed }
    if set.pending || set.status == .answered { return .answered }
    return set.status == .cancelled ? .cancelled : .unknown
  }

  struct Entry: Equatable, Sendable, Identifiable {
    let id: String
    let question: String
    let answer: String
    let explanation: String?
  }

  /// Web `answers` mapping: v2 items, else legacy answers as answered; withdrawn sets say so.
  static func entries(set: QuestionResponseSet, displayed: JSON?) -> [Entry] {
    let submitted: [JSON]
    if let displayed, case .array(let list) = displayed["answers"] {
      submitted = list
    } else {
      submitted = set.legacyAnswers.map { answer in
        var item = answer
        item["disposition"] = .string("answered")
        return item
      }
    }
    return set.questions.map { question -> Entry in
      let answer = submitted.first { $0["id"].string == question.id }
      let text: String
      if set.status == .cancelled {
        text = "No response submitted"
      } else if let answer {
        text = (answer["disposition"].string == "custom" ? "Custom answer: " : "") + label(answer)
      } else {
        text = "No answer"
      }
      let explanation = answer?["explanation"].string
      return Entry(
        id: question.id, question: question.text, answer: text,
        explanation: explanation?.isEmpty == false ? explanation : nil)
    }
  }

  static func comments(_ displayed: JSON?) -> String? {
    guard let text = displayed?["overall_comments"].string, !text.isEmpty else { return nil }
    return text
  }

  static func describe(_ error: Error) -> String {
    let text = ChatIssue.describe(error)
    return text.isEmpty ? QuestionSubmission.fallbackMessage : text
  }
}

// MARK: - Submission lifecycle

/// The send lifecycle of `ResponseInstance` (lock, retry identity, active attempt) as a value,
/// so every transition is testable. Stale attempts can never change the outcome.
struct QuestionSubmission: Equatable, Sendable {
  struct Attempt: Equatable, Sendable {
    let serial: Int
    let requestID: String
    let response: JSON
  }

  static let timeoutMessage =
    "Timed out sending your response. The server outcome is unknown. Your draft is kept; check status before retrying."
  static let rejectedMessage = "The server rejected this response. Your draft is kept; try again."
  static let fallbackMessage = "Unable to send response. Your draft is kept."

  private(set) var locked = false
  private(set) var sending = false
  /// The response accepted over HTTP, shown until the engine resolves the set.
  private(set) var sent: JSON?
  private(set) var error: String?
  /// The request whose ACK or cancellation is watched.
  private(set) var requestID: String?
  /// Reused while the payload is unchanged, so a retry can't apply the answer twice.
  private(set) var retryID: String?
  private var retryPayload: String?
  private(set) var active: Attempt?
  private var serial = 0
  /// Armed only by an explicit refresh. Equal sequence numbers are valid on a quiet chat.
  private(set) var checkSequence: UInt64?
  var needsCheck: Bool { locked && !sending && requestID != nil }

  func showForm(pending: Bool) -> Bool { pending && sent == nil }

  mutating func begin(_ response: JSON, pending: Bool, newID: () -> String) -> Attempt? {
    guard !locked, pending else { return nil }
    guard let payload = QuestionResponses.compact(response) else {
      error = Self.fallbackMessage
      return nil
    }
    locked = true
    sending = true
    error = nil
    if retryPayload != payload || retryID == nil {
      retryID = newID()
      retryPayload = payload
    }
    let id = retryID ?? newID()
    serial += 1
    let attempt = Attempt(serial: serial, requestID: id, response: response)
    requestID = id
    active = attempt
    return attempt
  }

  mutating func succeeded(_ attempt: Attempt) {
    guard active == attempt else { return }
    sent = attempt.response
    active = nil
    sending = false
  }

  mutating func failed(_ attempt: Attempt, message: String?, definite: Bool) {
    guard active == attempt else { return }
    locked = !definite
    error = message.flatMap { $0.isEmpty ? nil : $0 } ?? Self.fallbackMessage
    active = nil
    sending = false
  }

  /// True when the attempt was still current and must be aborted.
  mutating func timedOut(_ attempt: Attempt) -> Bool {
    guard active == attempt else { return false }
    failed(attempt, message: Self.timeoutMessage, definite: false)
    return true
  }

  /// A falsy `accepted` ACK for the watched request rejects it; the retry identity is dropped.
  /// Returns true when it rejected (abort any wait).
  mutating func acknowledged(_ ack: JSON?, pending: Bool) -> Bool {
    guard pending, requestID != nil, let ack, ack != .null, !QuestionResponses.truthy(ack["accepted"]) else {
      return false
    }
    active = nil
    sending = false
    requestID = nil
    checkSequence = nil
    locked = false
    sent = nil
    error = Self.rejectedMessage
    retryID = nil
    retryPayload = nil
    return true
  }

  /// The watched request was removed from the queue before it ran.
  mutating func cancelled(requestID id: String, pending: Bool) -> Bool {
    guard pending, requestID == id else { return false }
    checkSequence = nil
    active = nil
    sending = false
    locked = false
    retryID = nil
    retryPayload = nil
    sent = nil
    error = nil
    requestID = nil
    return true
  }

  /// The engine resolved or withdrew the set.
  mutating func resolved() {
    checkSequence = nil
    requestID = nil
    retryID = nil
    retryPayload = nil
    active = nil
    sending = false
    sent = nil
    error = nil
  }

  mutating func checkStatus(sequence: UInt64) {
    guard needsCheck else { return }
    checkSequence = sequence
  }

  /// Consume a check once. Never infer absence from a partial queue or a stale snapshot.
  mutating func checked(sequence: UInt64, runtime: JSON) {
    guard let baseline = checkSequence, needsCheck, let id = requestID else { return }
    checkSequence = nil
    guard sequence >= baseline, case .array(let items) = runtime["queued_items"],
      runtime.object["queue_size"] == nil || ChatWire.count(runtime["queue_size"]) == items.count,
      items.allSatisfy({ $0["client_request_id"].string?.isEmpty == false })
    else {
      error = "Couldn't confirm the queue. Your draft is kept; check status again."
      return
    }
    guard !items.contains(where: { $0["client_request_id"].string == id }) else {
      error = "Your response is still queued. Check status again later."
      return
    }
    locked = false
    sent = nil
    error = nil
  }
}

// MARK: - Model

/// Drafts, comments and the in-flight send of one question-set instance. Kept by
/// `NativeQuestionsRegistry` so scrolling a lazy transcript neither drops drafts nor
/// abandons an in-flight request (which would also lose its retry identity).
@MainActor
final class NativeQuestionsModel: ObservableObject {
  typealias Send = @Sendable (JSON) async throws -> JSON

  let instance: String
  @Published var drafts: [String: QuestionResponseDraft] = [:]
  @Published var comments = ""
  @Published private(set) var submission = QuestionSubmission()
  private(set) var pending = true
  var timeout: Duration = QuestionResponses.waitLimit
  var newID: () -> String = { ChatWire.requestID() }
  private var waiting: (attempt: QuestionSubmission.Attempt, work: Task<Void, Never>, timer: Task<Void, Never>)?

  init(instance: String) {
    self.instance = instance
  }

  var disabled: Bool { submission.sending || submission.needsCheck }

  static func sender(api: APIClient, chatID: String) -> Send {
    let path = "v1/chats/\(APIClient.segment(chatID))/commands"
    return { body in
      do {
        return try await api.json(path, method: "POST", body: body)
      } catch let failure as HTTPFailure {
        throw ChatIssue.fromCommand(failure)
      }
    }
  }

  func update(_ id: String, _ change: (inout QuestionResponseDraft) -> Void) {
    guard !disabled else { return }
    var draft = drafts[id] ?? QuestionResponseDraft()
    change(&draft)
    drafts[id] = draft
  }

  func skipRemaining(_ questions: [QuestionResponseQuestion]) {
    guard !disabled else { return }
    drafts = QuestionResponses.skipRemaining(questions, drafts)
  }

  func submit(set: QuestionResponseSet, send: @escaping Send) {
    guard pending, !disabled, QuestionResponses.progress(set.questions, drafts).remaining == 0,
      let response = QuestionResponses.response(set.questions, drafts, comments: comments),
      let attempt = submission.begin(response, pending: set.pending, newID: newID)
    else { return }
    let body = QuestionResponses.commandBody(set: set, response: response, requestID: attempt.requestID)
    let limit = timeout
    let timer = Task { [weak self] in
      try? await Task.sleep(for: limit)
      guard !Task.isCancelled, let self else { return }
      if self.submission.timedOut(attempt) { self.stopWaiting() }
    }
    let work = Task { [weak self] in
      guard !Task.isCancelled else { return }
      let outcome: Result<JSON, Error>
      do {
        outcome = .success(try await send(body))
      } catch {
        outcome = .failure(error)
      }
      guard let self else { return }
      switch outcome {
      case .success(let receipt) where QuestionResponses.confirms(receipt, requestID: attempt.requestID):
        self.submission.succeeded(attempt)
      case .success:
        self.submission.failed(attempt, message: QuestionResponses.unconfirmed, definite: false)
      case .failure(let error):
        self.submission.failed(attempt, message: QuestionResponses.describe(error),
          definite: ComposerCommands.failure(error).definite)
      }
      if self.waiting?.attempt == attempt {
        self.waiting?.timer.cancel()
        self.waiting = nil
      }
    }
    waiting = (attempt, work, timer)
  }

  private func stopWaiting() {
    guard let current = waiting else { return }
    waiting = nil
    current.timer.cancel()
    current.work.cancel()
  }

  /// Feed `runtime.command_acks[requestID]` (or nil) whenever it may have changed.
  func acknowledged(_ ack: JSON?) {
    if submission.acknowledged(ack, pending: pending) { stopWaiting() }
  }

  /// Call when the queued command with this ID was cancelled (web `markQueuedCommandCancelled`).
  func cancelled(requestID: String) {
    if submission.cancelled(requestID: requestID, pending: pending) { stopWaiting() }
  }

  /// Track the set status; a resolved or withdrawn set ends any wait.
  func sync(pending: Bool) {
    guard self.pending, !pending else { return }
    self.pending = false
    stopWaiting()
    submission.resolved()
  }

  func checkStatus(sequence: UInt64) {
    guard pending else { return }
    submission.checkStatus(sequence: sequence)
  }

  func checked(sequence: UInt64, runtime: JSON) {
    guard pending, submission.checkSequence != nil else { return }
    submission.checked(sequence: sequence, runtime: runtime)
  }
}

@MainActor
final class NativeQuestionsRegistry {
  let limit = 32
  private var models: [String: NativeQuestionsModel] = [:]
  private var order: [String] = []

  var hasBlocked: Bool { models.values.contains { $0.submission.retryID != nil } }

  func model(_ instance: String) -> NativeQuestionsModel {
    if let model = models[instance] { return model }
    let model = NativeQuestionsModel(instance: instance)
    models[instance] = model
    order.append(instance)
    while order.count > limit,
      let idle = order.first(where: { $0 != instance && models[$0]?.submission.retryID == nil })
    {
      order.removeAll { $0 == idle }
      models.removeValue(forKey: idle)
    }
    return model
  }

  func retainPending(_ pending: Set<String>) {
    for id in order where !pending.contains(id) {
      models[id]?.sync(pending: false)
      discard(id)
    }
  }

  /// Called after pruning withdrawn sets, even if the card isn't mounted.
  func checked(sequence: UInt64, runtime: JSON) {
    for model in models.values { model.checked(sequence: sequence, runtime: runtime) }
  }

  func discard(_ instance: String) {
    order.removeAll { $0 == instance }
    models.removeValue(forKey: instance)
  }

  /// A pending set's existing model, if any.
  func existing(_ instance: String) -> NativeQuestionsModel? { models[instance] }

  /// Forward a queue cancellation (`ChatStore.cancelQueued`) to the question that sent it.
  func cancelled(requestID: String) {
    for model in models.values { model.cancelled(requestID: requestID) }
  }
}

// MARK: - View

/// Answers one protocol-v2 `pending_questions` set natively. Embed inside a `ScrollView`; it has
/// no scroll container of its own. Invalid or non-v2 sets render a read-only notice.
struct NativeQuestions: View {
  @ObservedObject var store: ChatStore
  let api: APIClient
  let set: JSON
  /// Optional bus refresh for "Check status / retry" (web `requestSseRefresh`).
  var onCheckStatus: (@MainActor () -> Void)?

  init(store: ChatStore, api: APIClient, set: JSON, onCheckStatus: (@MainActor () -> Void)? = nil) {
    self.store = store
    self.api = api
    self.set = set
    self.onCheckStatus = onCheckStatus
  }

  var body: some View {
    if let parsed = QuestionResponseSet(set) {
      let instance = QuestionResponses.instance(baseURL: api.baseURL, chatID: store.chatID, set: parsed)
      NativeQuestionsCard(
        store: store, api: api, set: parsed,
        model: parsed.pending
          ? store.questionRegistry.model(instance)
          : store.questionRegistry.existing(instance) ?? NativeQuestionsModel(instance: instance),
        onCheckStatus: onCheckStatus
      )
      .id(instance)
    } else {
      QuestionCardFrame(title: "Questions for you", status: "Unavailable", tint: .orange) {
        Text("This question set can't be answered in the app. Nothing was sent.")
          .font(.caption)
          .foregroundStyle(.secondary)
      }
    }
  }
}

private struct QuestionCardFrame<Content: View>: View {
  let title: String
  let status: String
  let tint: Color
  @ViewBuilder let content: Content

  var body: some View {
    VStack(alignment: .leading, spacing: 10) {
      HStack(alignment: .firstTextBaseline, spacing: 6) {
        Label(title, systemImage: "questionmark.bubble.fill")
          .font(.callout.weight(.semibold))
          .foregroundStyle(tint)
          .accessibilityAddTraits(.isHeader)
        Spacer(minLength: 4)
        Text(status).font(.caption2.weight(.medium)).foregroundStyle(.secondary)
      }
      content
    }
    .frame(maxWidth: .infinity, alignment: .leading)
    .padding(.vertical, 8)
    .dialogControls()
    .accessibilityElement(children: .contain)
  }
}

private struct NativeQuestionsCard: View {
  @ObservedObject var store: ChatStore
  let api: APIClient
  let set: QuestionResponseSet
  @ObservedObject var model: NativeQuestionsModel
  let onCheckStatus: (@MainActor () -> Void)?
  @State private var explaining: Set<String> = []

  private var current: Bool {
    store.authoritative && store.composer?.owns(store) != false
      && store.pendingQuestions.contains { QuestionResponseSet($0) == set }
      && store.questionRegistry.existing(model.instance) === model
  }
  private var submission: QuestionSubmission { model.submission }
  private var showForm: Bool { submission.showForm(pending: set.pending) }
  private var displayed: JSON? { self.set.pending ? submission.sent : self.set.response }
  private var phase: QuestionResponses.Phase {
    QuestionResponses.phase(showForm: showForm, error: submission.error, set: set)
  }
  private var ack: JSON? {
    guard let id = submission.requestID else { return nil }
    let value = store.runtime["command_acks"][id]
    return value == .null ? nil : value
  }

  var body: some View {
    QuestionCardFrame(
      title: "Questions for you",
      status: submission.needsCheck ? "Awaiting confirmation" : phase.label(count: set.questions.count),
      tint: phase == .sendFailed ? .red : .accentColor
    ) {
      if showForm {
        form
      } else {
        transcript
      }
      if set.pending && submission.needsCheck {
        Button(submission.checkSequence == nil ? "Check status" : "Check again") {
          guard current else { return }
          store.checkQuestionStatus(model, refresh: onCheckStatus)
        }
        .buttonStyle(.bordered)
        .dialogControls()
        .disabled(!current)
      }
      if let error = submission.error, !error.isEmpty {
        Text(error)
          .font(.caption)
          .foregroundStyle(.red)
          .fixedSize(horizontal: false, vertical: true)
          .accessibilityLabel("Error: \(error)")
      }
    }
    .onAppear {
      guard store.authoritative, store.composer?.owns(store) != false else { return }
      let explained = set.questions.filter { !(model.drafts[$0.id]?.explanation ?? "").isEmpty }
      explaining.formUnion(explained.map(\.id))
    }
    .onChange(of: ack, initial: true) { _, value in
      if current, value == ack { model.acknowledged(value) }
    }
  }

  // MARK: Form

  @ViewBuilder private var form: some View {
    let progress = QuestionResponses.progress(set.questions, model.drafts)
    Text(
      set.approval
        ? "Only an explicit Approve grants permission. Skipping or writing a custom response declines this permission request and passes your context to the agent."
        : "Choose, write your own answer, or skip. Nothing is a forced choice."
    )
    .font(.caption)
    .foregroundStyle(.secondary)
    .fixedSize(horizontal: false, vertical: true)
    Text(progress.text)
      .font(.caption.weight(.medium))
      .accessibilityAddTraits(.updatesFrequently)
    ForEach(Array(set.questions.enumerated()), id: \.element.id) { index, question in
      questionSection(question, index: index)
    }
    VStack(alignment: .leading, spacing: 4) {
      Text("Overall comments (optional)").font(.caption.weight(.medium))
      textField(
        "Anything that applies to the whole request…",
        text: Binding(
          get: { model.comments },
          set: { if !model.disabled { model.comments = QuestionResponses.clamp($0) } }),
        label: "Overall comments")
    }
    ViewThatFits(in: .horizontal) {
      #if !os(watchOS)
        HStack { actions(progress) }
      #endif
      VStack(alignment: .leading) { actions(progress) }
    }
    if submission.sending {
      HStack(spacing: 6) {
        ProgressView().controlSize(.small)
        Text("Submitting response…")
      }
      .font(.caption)
      .foregroundStyle(.secondary)
      .accessibilityElement(children: .combine)
    }
    Text(
      progress.remaining > 0
        ? "Answer or skip each remaining question."
        : set.approval
          ? "Skipping declines this permission request. Custom text never grants permission."
          : "Skipped questions are passed to the agent explicitly—not treated as No or approval."
    )
    .font(.caption)
    .foregroundStyle(.secondary)
    .fixedSize(horizontal: false, vertical: true)
  }

  @ViewBuilder private func actions(_ progress: QuestionResponses.Progress) -> some View {
    Button("Skip remaining") { model.skipRemaining(set.questions) }
      .buttonStyle(.bordered)
      .disabled(model.disabled || progress.remaining == 0)
    Button(submission.sending ? "Submitting…" : "Submit response") {
      guard current else { return }
      model.submit(set: set, send: NativeQuestionsModel.sender(api: api, chatID: store.chatID))
    }
    .buttonStyle(.borderedProminent)
    .disabled(model.disabled || progress.remaining > 0 || !set.pending || !current)
  }

  private func currentDraft(_ question: QuestionResponseQuestion) -> QuestionResponseDraft {
    model.drafts[question.id] ?? QuestionResponseDraft()
  }

  @ViewBuilder private func questionSection(_ question: QuestionResponseQuestion, index: Int) -> some View {
    let draft = currentDraft(question)
    let ready = QuestionResponses.item(question, draft) != nil
    VStack(alignment: .leading, spacing: 6) {
      HStack(alignment: .firstTextBaseline) {
        Text("Question \(index + 1)").font(.caption).foregroundStyle(.secondary)
        Spacer(minLength: 4)
        Button(draft.skipped ? "Undo skip" : "Skip") {
          model.update(question.id) { $0.skipped.toggle() }
        }
        .buttonStyle(.bordered)
        .dialogControls()
        .disabled(model.disabled)
      }
      Text(question.text)
        .font(.callout)
        .fixedSize(horizontal: false, vertical: true)
        .transcriptSelectable()
      if draft.skipped {
        Text("Skipped. The agent will decide how to proceed. Undo keeps your draft.")
          .font(.caption)
          .foregroundStyle(.secondary)
          .fixedSize(horizontal: false, vertical: true)
      } else {
        VStack(alignment: .leading, spacing: 6) {
          Text(ready ? (draft.mode == .custom ? "Custom answer ready" : "Answer ready") : "Not answered")
            .font(.caption)
            .foregroundStyle(.secondary)
          if question.kind != .text {
            Button(draft.mode == .custom ? "Back to choices" : "Write my own answer") {
              model.update(question.id) { $0.mode = $0.mode == .custom ? .standard : .custom }
            }
            .buttonStyle(.bordered)
            .dialogControls()
            .disabled(model.disabled)
          }
        }
        answerControl(question, draft: draft, index: index)
        Button(explaining.contains(question.id) ? "Hide explanation" : "Add explanation") {
          if explaining.contains(question.id) {
            explaining.remove(question.id)
          } else {
            explaining.insert(question.id)
          }
        }
        .buttonStyle(.bordered)
        .dialogControls()
        .disabled(model.disabled)
        if explaining.contains(question.id) {
          textField(
            "Optional context for this answer…",
            text: draftText(question.id, \.explanation),
            label: "Explanation for question \(index + 1)")
        }
      }
    }
    .padding(.vertical, 4)
    .accessibilityElement(children: .contain)
  }

  @ViewBuilder private func answerControl(
    _ question: QuestionResponseQuestion, draft: QuestionResponseDraft, index: Int
  ) -> some View {
    if draft.mode == .custom {
      textField(
        "Tell the agent what you actually want…", text: draftText(question.id, \.custom),
        label: "Your answer to question \(index + 1)")
    } else {
      switch question.kind {
      case .yesNo:
        HStack {
          ForEach(["Yes", "No"], id: \.self) { option in
            choice(option, selected: draft.value == .text(option)) {
              model.update(question.id) { $0.value = .text(option) }
            }
          }
        }
      case .single:
        VStack(alignment: .leading, spacing: 4) {
          ForEach(question.options, id: \.self) { option in
            choice(option, selected: draft.value == .text(option)) {
              model.update(question.id) { $0.value = .text(option) }
            }
          }
        }
      case .multi:
        VStack(alignment: .leading, spacing: 4) {
          ForEach(question.options, id: \.self) { option in
            #if os(watchOS)
              let selected = multiBinding(question.id, option)
              choice(option, selected: selected.wrappedValue) { selected.wrappedValue.toggle() }
            #else
              Toggle(option, isOn: multiBinding(question.id, option))
              .disabled(model.disabled)
            #endif
          }
          Button("None of these") { model.update(question.id) { $0.value = .list([]) } }
            .buttonStyle(.bordered)
            .dialogControls()
            .disabled(model.disabled)
        }
      case .text:
        textField(
          "Type your answer…", text: freeTextBinding(question.id),
          label: "Your answer to question \(index + 1)")
      }
    }
  }

  private func choice(_ title: String, selected: Bool, action: @escaping () -> Void) -> some View {
    Button(action: action) {
      Label(title, systemImage: selected ? "checkmark.circle.fill" : "circle")
        .frame(maxWidth: .infinity, alignment: .leading)
    }
    .buttonStyle(.bordered)
    .tint(selected ? .accentColor : .secondary)
    .disabled(model.disabled)
    .accessibilityAddTraits(selected ? .isSelected : [])
  }

  private func textField(_ prompt: String, text: Binding<String>, label: String) -> some View {
    TextField(prompt, text: text, axis: .vertical)
      .lineLimit(1...6)
      #if !os(watchOS)
        .textFieldStyle(.roundedBorder)
      #endif
      .disabled(model.disabled)
      .accessibilityLabel(label)
  }

  private func draftText(
    _ id: String, _ key: WritableKeyPath<QuestionResponseDraft, String>
  ) -> Binding<String> {
    Binding(
      get: { model.drafts[id]?[keyPath: key] ?? "" },
      set: { value in model.update(id) { $0[keyPath: key] = QuestionResponses.clamp(value) } })
  }

  private func freeTextBinding(_ id: String) -> Binding<String> {
    Binding(
      get: {
        if case .text(let value)? = model.drafts[id]?.value { return value }
        return ""
      },
      set: { value in model.update(id) { $0.value = .text(QuestionResponses.clamp(value)) } })
  }

  private func multiBinding(_ id: String, _ option: String) -> Binding<Bool> {
    Binding(
      get: {
        if case .list(let values)? = model.drafts[id]?.value { return values.contains(option) }
        return false
      },
      set: { on in
        model.update(id) { draft in
          var values: [String] = []
          if case .list(let current)? = draft.value { values = current }
          values.removeAll { $0 == option }
          if on { values.append(option) }
          draft.value = .list(values)
        }
      })
  }

  // MARK: Transcript

  @ViewBuilder private var transcript: some View {
    ForEach(QuestionResponses.entries(set: set, displayed: displayed)) { entry in
      VStack(alignment: .leading, spacing: 2) {
        Text(entry.question)
          .font(.caption)
          .foregroundStyle(.secondary)
          .fixedSize(horizontal: false, vertical: true)
        Text(entry.answer)
          .font(.callout)
          .fixedSize(horizontal: false, vertical: true)
          .transcriptSelectable()
        if let explanation = entry.explanation {
          Text(explanation)
            .font(.caption)
            .foregroundStyle(.secondary)
            .fixedSize(horizontal: false, vertical: true)
        }
      }
      .accessibilityElement(children: .combine)
    }
    if let comments = QuestionResponses.comments(displayed) {
      VStack(alignment: .leading, spacing: 2) {
        Text("Overall comments").font(.caption).foregroundStyle(.secondary)
        Text(comments).font(.callout).fixedSize(horizontal: false, vertical: true)
      }
      .accessibilityElement(children: .combine)
    }
  }
}
