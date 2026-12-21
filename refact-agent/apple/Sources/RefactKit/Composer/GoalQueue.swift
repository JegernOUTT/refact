import SwiftUI

// Goal and queued-message panel shown above the composer (web `QueuePanel` / `QueueRow`,
// `queuePresentation.ts` and `TaskProgressWidget` goal details). Everything is read from the live
// `ChatStore` snapshot; every mutation is an explicit user action on the real chat wire.

// MARK: - Queue presentation

/// When a queued item is delivered (web `PushMode`). A missing push means `append`.
enum QueueTiming: String, CaseIterable, Sendable {
  case preempt
  case append
  case whenIdle = "when_idle"
}

struct QueueTimingOption: Identifiable, Equatable, Sendable {
  let timing: QueueTiming
  let label: String
  let shortLabel: String
  let detail: String
  /// Interrupting a delivery cancels the active step and discards its partial output.
  let destructive: Bool
  var id: String { timing.rawValue }
}

/// One `runtime.queued_items` row (web `QueuedItem` + `describeQueuedItem`).
struct QueueEntry: Identifiable, Equatable, Sendable {
  /// The engine `client_request_id` (the delivery id for unified deliveries).
  let id: String
  let position: Int
  let title: String
  let preview: String
  let content: String
  let source: String?
  let author: String?
  let isUserMessage: Bool
  let isDelivery: Bool
  let timing: QueueTiming

  var options: [QueueTimingOption] { GoalQueueState.timingOptions(delivery: isDelivery) }
  var option: QueueTimingOption { options.first { $0.timing == timing } ?? options[0] }
  let editable: Bool
  var removeTitle: String { isDelivery ? "Cancel delivery" : "Remove from queue" }
  var removeLabel: String {
    isDelivery
      ? "Cancel pending delivery: \(title)"
      : isUserMessage ? "Cancel queued message" : "Cancel queued command: \(title)"
  }
  var timingLabel: String {
    isDelivery ? "Delivery timing for \(title)" : "Queue priority for \(title)"
  }
}

// MARK: - Goal presentation

enum GoalControlAction: String, Sendable {
  case pause, resume, stop

  var title: String {
    switch self {
    case .pause: return "Pause"
    case .resume: return "Resume"
    case .stop: return "Stop"
    }
  }

  var systemImage: String {
    switch self {
    case .pause: return "pause.fill"
    case .resume: return "play.fill"
    case .stop: return "stop.fill"
    }
  }

  /// The goal status the engine reports once the control applied (web `handleGoalControl`).
  var expectedStatus: String {
    switch self {
    case .pause: return "paused"
    case .resume: return "active"
    case .stop: return "stopped"
    }
  }
}

struct GoalControl: Identifiable, Equatable, Sendable {
  let action: GoalControlAction
  let enabled: Bool
  var id: String { action.rawValue }
}

struct GoalTask: Identifiable, Equatable, Sendable {
  let id: String
  let content: String
  let status: String
}

struct GoalFact: Identifiable, Equatable, Sendable {
  let label: String
  let value: String
  var id: String { label }
}

struct GoalRevision: Identifiable, Equatable, Sendable {
  let seq: Int
  let content: String
  var id: Int { seq }
}

struct GoalPlanInfo: Equatable, Sendable {
  let content: String
  let version: Int
  let deltaCount: Int
  let checkpoint: String?
  let history: [GoalRevision]
}

struct GoalAttemptInfo: Identifiable, Equatable, Sendable {
  let index: Int
  let atMs: Double
  let trigger: String
  let verdict: String
  let gaps: [String]
  let reply: String
  var id: Int { index }
}

struct GoalEventInfo: Identifiable, Equatable, Sendable {
  let index: Int
  let atMs: Double
  let kind: String
  let text: String
  var id: Int { index }
}

/// A goal snapshot (web `GoalSnapshot`) reduced to what the panel shows.
struct GoalDetails: Equatable, Sendable {
  let content: String
  let headline: String
  let summary: String
  let status: String
  let active: Bool
  let version: Int
  let tasks: [GoalTask]
  let usage: String
  let position: [GoalFact]
  let plan: GoalPlanInfo?
  let attempts: [GoalAttemptInfo]
  let events: [GoalEventInfo]
  let stopReason: String?
  let transferredTo: String?
  let controls: [GoalControl]

  var statusLabel: String { GoalQueueState.humanize(status) }
  var done: Int { tasks.filter { $0.status == "completed" }.count }
  var compactProgress: String {
    if !tasks.isEmpty { return "\(done)/\(tasks.count)" }
    if let stage, !stage.isEmpty { return stage }
    return statusLabel
  }

  /// The reported work stage; nil while the agent hasn't reported one.
  var stage: String? {
    position.first { $0.label == "Stage" && $0.value != GoalQueueState.unreportedStage }?.value
  }
}

// MARK: - Pure reducers

enum GoalQueueState {
  static let updateError = "Could not update this queued item. Try the control again."
  static let timingError = "Could not change delivery timing. Try choosing it again."
  static let unreportedStage = "Stage not reported"

  // MARK: Queue

  /// Rows that can be acted on: each needs a non-empty `client_request_id`.
  // The wire flattens multimodal content to the first text part and omits app context IDs.
  // Only an exact match to a locally captured plain-text send proves a lossless hand-off.
  private static func editable(_ item: JSON, original: String?) -> Bool {
    let allowed = Set(["client_request_id", "priority", "command_type", "preview", "content", "enqueued_at_ms"])
    guard let original, original.unicodeScalars.count < 8192,
      !original.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
      item.object.keys.allSatisfy(allowed.contains), item["command_type"].string == "user_message",
      item["content"].string?.utf8.elementsEqual(original.utf8) == true else { return false }
    let preview = original.unicodeScalars.count > 120 ? String(original.unicodeScalars.prefix(120)) + "…" : original
    return item["preview"].string?.utf8.elementsEqual(preview.utf8) == true
  }

  static func entries(_ runtime: JSON, plainMessages: [String: String] = [:]) -> [QueueEntry] {
    var result = [QueueEntry]()
    for item in runtime["queued_items"].array {
      guard let id = item["client_request_id"].string, !id.isEmpty else { continue }
      let command = item["command_type"].string ?? ""
      let isDelivery = command == "delivery"
      let isUser = command == "user_message"
      let author = item["author"]["name"].string.flatMap { name -> String? in
        let trimmed = name.trimmingCharacters(in: .whitespacesAndNewlines)
        return item["author"]["id"].string?.isEmpty == false && !trimmed.isEmpty ? trimmed : nil
      }
      let event = item["event"]
      let subkind = event["subkind"].string.flatMap { $0.isEmpty ? nil : $0 }
      let source = item["source"].string ?? event["source"].string
      let title: String
      if subkind == "system_notice", source?.hasPrefix("agents.") == true {
        title = "Agent update"
      } else if let subkind {
        title = humanize(subkind)
      } else if isUser {
        title = author.map { "Message from \($0)" } ?? "Your message"
      } else if isDelivery || command.isEmpty {
        title = author == nil ? "Agent continuation" : "User message"
      } else {
        title = humanize(command)
      }
      let content = item["content"].string ?? ""
      let preview = [item["preview"].string ?? "", content]
        .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
        .first { !$0.isEmpty } ?? title
      let lane: QueueTiming = item["priority"].bool == true ? .preempt : .append
      let push = isDelivery ? item["push"].string.flatMap(QueueTiming.init(rawValue:)) : nil
      let timing = push ?? lane
      result.append(
        QueueEntry(
          id: id, position: result.count + 1, title: title, preview: preview, content: content,
          source: source.flatMap { $0.isEmpty ? nil : humanize($0) }, author: author,
          isUserMessage: isUser, isDelivery: isDelivery, timing: timing,
          editable: editable(item, original: plainMessages[id])))
    }
    return result
  }

  /// Queued items the engine counts but did not describe (no actions possible).
  static func hiddenCount(_ runtime: JSON, shown: Int) -> Int {
    max(0, ComposerState.queued(runtime) - shown)
  }

  /// Web `queueModeOptions`: legacy commands only have a boolean priority.
  static func timingOptions(delivery: Bool) -> [QueueTimingOption] {
    if !delivery {
      return [
        QueueTimingOption(
          timing: .preempt, label: "Send next", shortLabel: "Send next",
          detail: "Moves ahead of the rest of the queue.", destructive: false),
        QueueTimingOption(
          timing: .append, label: "In order", shortLabel: "In order",
          detail: "Runs in the order it was queued.", destructive: false),
      ]
    }
    return [
      QueueTimingOption(
        timing: .preempt, label: "Interrupt now", shortLabel: "Interrupt now",
        detail: "Cancels the active step and discards its partial output before delivery.",
        destructive: true),
      QueueTimingOption(
        timing: .append, label: "After current step", shortLabel: "After step",
        detail: "Delivered after the assistant response and all its tool results finish.",
        destructive: false),
      QueueTimingOption(
        timing: .whenIdle, label: "When idle", shortLabel: "When idle",
        detail: "Delivered only after the agent reaches final idle.", destructive: false),
    ]
  }

  /// Web `queueStatusText`: one line describing what will be delivered next.
  static func statusText(_ entries: [QueueEntry], busy: Bool, waitingInterruptible: Bool) -> String {
    func count(_ timing: QueueTiming) -> Int {
      entries.filter { $0.isDelivery && $0.timing == timing }.count
    }
    let priority = entries.filter { !$0.isDelivery && $0.timing == .preempt }.count
    let ordered = entries.filter { !$0.isDelivery && $0.timing != .preempt }.count
    let commands = [
      priority > 0 ? "\(priority) send next" : "",
      ordered > 0 ? "\(ordered) in order" : "",
    ]
    let parts: [String]
    if busy && waitingInterruptible {
      let delivering = count(.append) + count(.whenIdle)
      parts =
        [
          delivering > 0 ? "\(delivering) delivering now" : "",
          count(.preempt) > 0 ? "\(count(.preempt)) interrupting" : "",
        ] + commands
    } else {
      parts =
        [
          count(.preempt) > 0 ? "\(count(.preempt)) interrupting" : "",
          count(.append) > 0 ? "\(count(.append)) \(busy ? "after step" : "ready to deliver")" : "",
          count(.whenIdle) > 0 ? "\(count(.whenIdle)) when idle" : "",
        ] + commands
    }
    return parts.filter { !$0.isEmpty }.joined(separator: " · ")
  }

  // MARK: Goal

  /// Nil without goal text (web `hasGoalWork`).
  static func goal(_ goal: JSON, messages: [JSON] = []) -> GoalDetails? {
    guard let content = goal["content"].string, let status = goal["status"].string else {
      return nil
    }
    let lines = plainLines(content)
    guard !lines.isEmpty else { return nil }
    let active = goal["active"].bool ?? false
    let tasks = goal["tasks"].array.enumerated().compactMap { index, task -> GoalTask? in
      guard let text = task["content"].string else { return nil }
      return GoalTask(
        id: task["id"].string ?? String(index), content: text,
        status: task["status"].string ?? "pending")
    }
    let attempts = goal["attempts"].array.enumerated().map { index, attempt in
      GoalAttemptInfo(
        index: index, atMs: attempt["at_ms"].double ?? 0,
        trigger: humanize(attempt["trigger"].string ?? "attempt"),
        verdict: humanize(attempt["verdict"].string ?? "unknown"),
        gaps: attempt["gaps"].array.compactMap(\.string),
        reply: attempt["verifier_reply"].string ?? "")
    }
    let events = goal["events"].array.enumerated().map { index, event in
      GoalEventInfo(
        index: index, atMs: event["at_ms"].double ?? 0,
        kind: humanize(event["kind"].string ?? "event"), text: event["text"].string ?? "")
    }
    let stop = goal["stop_reason"].string.flatMap { $0.isEmpty ? nil : $0 }
    let transferred = goal["transferred_to"].string.flatMap { $0.isEmpty ? nil : $0 }
    return GoalDetails(
      content: content, headline: lines[0], summary: lines.dropFirst().joined(separator: " "),
      status: status, active: active, version: goal["version"].int ?? 0, tasks: tasks,
      usage: usage(goal), position: position(goal), plan: plan(goal, messages: messages),
      attempts: attempts, events: events, stopReason: stop,
      transferredTo: status == "transferred" ? transferred : nil,
      controls: controls(status: status, active: active))
  }

  /// Web `goalControlActions`.
  static func controls(status: String, active: Bool) -> [GoalControl] {
    let canPause = active && status == "active"
    let canResume = ["paused", "stopped"].contains(status)
    let canStop = ["active", "verifying", "paused", "budget_exhausted", "no_progress"].contains(status)
    guard canPause || canResume || canStop else { return [] }
    let primary =
      canResume
      ? GoalControl(action: .resume, enabled: true) : GoalControl(action: .pause, enabled: canPause)
    var result = [GoalControl]()
    if canPause || canResume || status == "verifying" { result.append(primary) }
    result.append(GoalControl(action: .stop, enabled: canStop))
    return result
  }

  /// Web `GoalUsage`: limits only count for supervised budgets.
  static func usage(_ goal: JSON) -> String {
    let budget = goal["budget"]
    let progress = goal["progress"]
    let supervised = budget["supervised"].bool == true
    func positive(_ value: JSON) -> Int? {
      guard supervised, let number = value.double, number.isFinite, number > 0 else { return nil }
      return Int(exactly: number)
    }
    func part(_ used: JSON, _ limit: JSON, _ unit: String) -> String {
      let value = count(used.int ?? 0)
      if let limit = positive(limit) { return "\(value)/\(count(limit)) \(unit)" }
      return "\(value) \(unit)"
    }
    let limits = ["max_turns", "max_minutes", "max_tokens", "no_progress_turns"]
      .compactMap { positive(budget[$0]) }.count
    return [
      part(progress["turns_used"], budget["max_turns"], "turns"),
      part(progress["tokens_used"], budget["max_tokens"], "tokens"),
      limits == 0 ? "No limits" : "\(limits) \(limits == 1 ? "limit" : "limits")",
    ].joined(separator: " · ")
  }

  /// Web `GoalPosition` (details variant).
  static func position(_ goal: JSON) -> [GoalFact] {
    let progress = goal["work_progress"]
    let position = progress["position"]
    var facts = [
      GoalFact(label: "Stage", value: position["stage"]["label"].string ?? unreportedStage)
    ]
    if let activity = position["activity"].string, !activity.isEmpty {
      facts.append(GoalFact(label: "Current activity", value: activity))
    }
    let next = position["next_decision"]
    if let description = next["description"].string {
      let owner = next["owner"]
      let who =
        owner["kind"].string == "user"
        ? "User" : "\(owner["kind"].string ?? "owner"): \(owner["id"].string ?? "")"
      facts.append(GoalFact(label: "Next decision", value: "\(description) · \(who)"))
    }
    let blocker = position["blocker"]
    if let description = blocker["description"].string {
      facts.append(GoalFact(label: humanize(blocker["state"].string ?? "blocked"), value: description))
    }
    let last = progress["last_meaningful_progress"]
    if let result = last["result"].string, let at = last["at_ms"].double {
      let when = Date(timeIntervalSince1970: at / 1000).formatted(date: .abbreviated, time: .shortened)
      facts.append(GoalFact(label: "Last meaningful progress", value: "\(result) · \(when)"))
    }
    return facts
  }

  /// Web `GoalPlanSection` with `selectGoalWithPlanHistoryById`: when the snapshot carries no
  /// plan history, revisions come from the loaded `goal_delta` plan events of the newest goal.
  static func plan(_ goal: JSON, messages: [JSON]) -> GoalPlanInfo? {
    let plan = goal["plan"]
    guard case .object = plan, let content = plan["content"].string else { return nil }
    var checkpoint: String?
    if case .object = plan["checkpoint"] {
      checkpoint =
        "Checkpoint \(plan["checkpoint"]["revision"].int ?? 0) · "
        + "\(plan["checkpoint"]["folded_deltas"].int ?? 0) folded updates"
    }
    var history = plan["history"].array.compactMap { entry -> GoalRevision? in
      guard let seq = entry["seq"].int, let text = entry["content"].string else { return nil }
      return GoalRevision(seq: seq, content: text)
    }
    if history.isEmpty { history = planHistory(messages) }
    return GoalPlanInfo(
      content: content, version: plan["version"].int ?? 0,
      deltaCount: plan["delta_count"].int ?? history.count, checkpoint: checkpoint, history: history)
  }

  static func planHistory(_ messages: [JSON]) -> [GoalRevision] {
    func meta(_ message: JSON, _ key: String) -> JSON {
      let nested = message["extra"][key]
      if case .object = nested { return nested }
      return message[key]
    }
    var base: (id: String?, version: Double)?
    for message in messages where message["role"].string == "goal" {
      let version = meta(message, "goal")["version"].double ?? 0
      if base == nil || version >= (base?.version ?? 0) {
        base = (message["message_id"].string, version)
      }
    }
    guard let base else { return [] }
    var history = [GoalRevision]()
    for message in messages where message["role"].string == "event" {
      let event = meta(message, "event")
      let subkind = event["subkind"].string ?? message["subkind"].string
      var payload = event["payload"]
      if payload == .null { payload = message["payload"] }
      guard subkind == "goal_delta", payload["target"].string == "plan", !truthy(payload["plan"])
      else { continue }
      if let goalID = payload["goal_id"].string, goalID != base.id { continue }
      history.append(
        GoalRevision(seq: payload["seq"].int ?? history.count + 1, content: text(message["content"])))
    }
    return history
  }

  // MARK: Formatting

  /// Web `humanizeIdentifier`: `budget_exhausted` → `Budget exhausted`.
  static func humanize(_ value: String) -> String {
    let words = value.replacingOccurrences(of: "_", with: " ")
      .replacingOccurrences(of: "-", with: " ")
      .split(separator: " ").joined(separator: " ")
    guard let first = words.first else { return value }
    return first.uppercased() + words.dropFirst()
  }

  /// Web `formatCount`: 1234 → `1.2k`, 2000000 → `2M`.
  static func count(_ value: Int) -> String {
    func scaled(_ divisor: Double, _ suffix: String) -> String {
      let rounded = (Double(value) / divisor * 10).rounded() / 10
      let text =
        rounded == rounded.rounded() ? String(Int(rounded)) : String(format: "%.1f", rounded)
      return text + suffix
    }
    if value >= 1_000_000 { return scaled(1_000_000, "M") }
    if value >= 1_000 { return scaled(1_000, "k") }
    return String(value)
  }

  /// Web `plainGoalLines`: markdown markers stripped, blank lines dropped.
  static func plainLines(_ content: String) -> [String] {
    content.split(separator: "\n", omittingEmptySubsequences: false).compactMap { line in
      let stripped = line.drop(while: { "#>*- \t\r".contains($0) })
        .trimmingCharacters(in: .whitespaces)
      return stripped.isEmpty ? nil : stripped
    }
  }

  private static func truthy(_ value: JSON) -> Bool {
    switch value {
    case .null: return false
    case .bool(let flag): return flag
    case .number(let number): return number != 0
    case .string(let text): return !text.isEmpty
    case .array, .object: return true
    }
  }

  private static func text(_ content: JSON) -> String {
    if let text = content.string { return text }
    return content.array.compactMap { $0["text"].string }.joined(separator: "\n")
  }
}

// MARK: - Actions

/// User-initiated queue and goal commands. Nothing here runs on its own: each call maps to one
/// explicit control, and goal controls report success only once the engine's goal snapshot shows
/// the expected status (web `useChatCommandRequest` predicate).
@MainActor @Observable final class GoalCommandState {
  var working: GoalControlAction?
  var awaiting: GoalQueueModel.Awaiting?
  var error: String?
  var timeout: Task<Void, Never>?

  // A queue snapshot can remove the last row (and its view) before DELETE returns.
  fileprivate var queueWorking = Set<String>()
  fileprivate var queueSettling = Set<String>()
  fileprivate var queueEdit: QueueEdit?
  var hasQueueEdit: Bool { queueEdit != nil }
}

struct QueueEdit: Identifiable {
  let id = UUID()
  let requestID: String
  let text: String
  var uncertain = false
}

@MainActor
final class GoalQueueModel: ObservableObject {
  struct Awaiting: Equatable {
    let action: GoalControlAction
    let version: Int
  }

  /// Rows with a request in flight.
  private(set) var working: Set<String> {
    get { command.queueWorking }
    set { command.queueWorking = newValue }
  }
  /// Rows whose removal the engine accepted; they stay disabled until the queue drops them.
  private(set) var settling: Set<String> {
    get { command.queueSettling }
    set { command.queueSettling = newValue }
  }
  var queueEdit: QueueEdit? { command.queueEdit }
  @Published private(set) var errors: [String: String] = [:]
  private let command: GoalCommandState
  private(set) var goalWorking: GoalControlAction? {
    get { command.working }
    set { command.working = newValue }
  }
  private(set) var awaiting: Awaiting? {
    get { command.awaiting }
    set { command.awaiting = newValue }
  }
  private(set) var goalError: String? {
    get { command.error }
    set { command.error = newValue }
  }

  /// How long an accepted goal control may take to appear in the snapshot before a note shows.
  var confirmationTimeout: Duration = .seconds(15)

  private let store: ChatStore

  init(store: ChatStore) {
    self.store = store
    self.command = store.goalCommand
  }

  var goalBlocked: Bool { goalWorking != nil || awaiting != nil }

  private var cachedGoal: (snapshot: JSON, details: GoalDetails?)?

  func summary(for snapshot: JSON) -> GoalDetails? {
    if let cachedGoal, cachedGoal.snapshot == snapshot { return cachedGoal.details }
    let details = GoalQueueState.goal(snapshot)
    cachedGoal = (snapshot, details)
    return details
  }

  func isBusy(_ id: String) -> Bool { working.contains(id) || settling.contains(id) }

  /// Removes a queued command (`DELETE …/queue/{id}`) or cancels a pending delivery
  /// (`update_pending_delivery` with `cancel`). Callers confirm first: the content is discarded.
  @discardableResult
  func remove(_ entry: QueueEntry) async -> Bool {
    await remove(entry, editing: nil)
  }

  private func remove(_ entry: QueueEntry, editing: QueueEdit?) async -> Bool {
    guard begin(entry.id) else { return false }
    if let editing { command.queueEdit = editing }
    defer { working.remove(entry.id) }
    do {
      if entry.isDelivery {
        try await store.command(
          "update_pending_delivery",
          ["delivery_id": .string(entry.id), "cancel": .bool(true)])
      } else {
        try await store.cancelQueued(entry.id)
      }
      settling.insert(entry.id)
      return true
    } catch {
      if editing != nil, !ComposerCommands.failure(error).definite {
        command.queueEdit?.uncertain = true
      } else {
        if editing != nil { command.queueEdit = nil }
        errors[entry.id] = Self.describe(GoalQueueState.updateError, error)
      }
      return false
    }
  }

  /// Web `handleEdit`: takes a queued user message out of the queue, then hands its text back.
  @discardableResult
  func edit(_ entry: QueueEntry, handOff: (String) -> Void) async -> Bool {
    guard queueEdit == nil, entry.editable, store.authoritative, let composer = store.composer,
      composer.owns(store), let original = composer.plainMessages[entry.id],
      GoalQueueState.entries(store.runtime, plainMessages: composer.plainMessages).contains(entry)
    else { return false }
    let edit = QueueEdit(requestID: entry.id, text: original)
    guard await remove(entry, editing: edit) else { return false }
    command.queueEdit = nil
    handOff(original)
    return true
  }

  /// Never infer cancellation from a missing row: the engine may have delivered it instead.
  /// Resolve only the copy the user reviewed, even if two views observed the same operation.
  func resolveEdit(_ id: UUID, handOff: ((String) -> Void)?) {
    guard let edit = queueEdit, edit.id == id, edit.uncertain, store.composer?.owns(store) == true
    else { return }
    command.queueEdit = nil
    handOff?(edit.text)
  }

  /// Priority lane for legacy commands (`PATCH …/queue/{id}`), push mode for deliveries.
  @discardableResult
  func setTiming(_ entry: QueueEntry, _ timing: QueueTiming) async -> Bool {
    guard timing != entry.timing, entry.options.contains(where: { $0.timing == timing }),
      begin(entry.id)
    else { return false }
    defer { working.remove(entry.id) }
    do {
      if entry.isDelivery {
        try await store.command(
          "update_pending_delivery",
          ["delivery_id": .string(entry.id), "push": .string(timing.rawValue)])
      } else {
        try await store.setQueuedPriority(entry.id, priority: timing == .preempt)
      }
      return true
    } catch {
      errors[entry.id] = Self.describe(GoalQueueState.timingError, error)
      return false
    }
  }

  /// Sends `goal_control`. Returns true when the engine accepted it; `awaiting` stays set until
  /// the goal snapshot shows the expected status (see `observe(goal:)`).
  @discardableResult
  func control(_ action: GoalControlAction, on goal: GoalDetails) async -> Bool {
    guard !goalBlocked, goal.controls.contains(where: { $0.action == action && $0.enabled }) else {
      return false
    }
    guard store.ready, store.runtime["stale"].bool != true,
      let current = summary(for: store.goal), current.version == goal.version,
      current.content == goal.content, current.status == goal.status, current.active == goal.active else {
      goalError = "The goal changed or is no longer available. Review it before trying again."
      return false
    }
    goalWorking = action
    goalError = nil
    defer { goalWorking = nil }
    do {
      try await store.command("goal_control", ["action": .string(action.rawValue)])
    } catch {
      goalError = Self.describe("Could not \(action.title.lowercased()) the goal.", error)
      return false
    }
    awaiting = Awaiting(action: action, version: goal.version)
    if store.ready { observe(goal: store.goal) }
    if awaiting != nil { startTimeout() }
    return true
  }

  /// Feeds the latest goal snapshot; clears a pending control once it is reflected.
  func observe(goal: JSON) {
    guard let pending = awaiting else { return }
    let version = goal["version"].int
    if goal["content"].string == nil || (version != nil && version != pending.version) {
      // The goal was cleared or replaced: this control no longer applies.
      finishAwaiting()
    } else if goal["status"].string == pending.action.expectedStatus {
      finishAwaiting()
    }
  }

  /// Drops state for rows that left the queue.
  func prune(_ ids: Set<String>) {
    let gone = working.union(settling).union(errors.keys).subtracting(ids)
    guard !gone.isEmpty else { return }
    settling.subtract(gone)
    for id in gone { errors[id] = nil }
  }

  func dismissError(_ id: String) { errors[id] = nil }
  func dismissGoalError() { goalError = nil }

  private func begin(_ id: String) -> Bool {
    guard !isBusy(id), queueEdit?.requestID != id else { return false }
    working.insert(id)
    errors[id] = nil
    return true
  }

  private func finishAwaiting() {
    awaiting = nil
    command.timeout?.cancel()
    command.timeout = nil
  }

  private func startTimeout() {
    command.timeout?.cancel()
    let delay = confirmationTimeout
    command.timeout = Task { [weak command] in
      try? await Task.sleep(for: delay)
      guard !Task.isCancelled, let command, let pending = command.awaiting else { return }
      command.awaiting = nil
      command.timeout = nil
      command.error =
        "Refact accepted “\(pending.action.title)”, but the goal hasn't changed yet. "
        + "It may still apply; check the goal again shortly."
    }
  }

  private static func describe(_ prefix: String, _ error: Error) -> String {
    let detail = ChatIssue.describe(error).trimmingCharacters(in: .whitespacesAndNewlines)
    return detail.isEmpty ? prefix : "\(prefix) \(detail)"
  }
}

// MARK: - Views

#if !os(watchOS)

  /// Goal, queued messages and any pending edit recovery above the composer;
  /// a one-line summary expands into the queue and goal controls, and full goal details open in a
  /// sheet. Activity stays in the chat header.
  struct GoalQueue: View {
    let api: APIClient
    @ObservedObject var store: ChatStore
    /// Receives the text of a queued message taken back for editing; "Edit" is hidden when nil.
    var edit: ((String) -> Void)?

    @StateObject private var model: GoalQueueModel
    @State private var expanded = false
    @State private var showingGoal = false
    @Environment(\.isEnabled) private var enabled
    @State private var detailHeight: CGFloat = 120
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    init(api: APIClient, store: ChatStore, edit: ((String) -> Void)? = nil) {
      self.api = api
      self.store = store
      self.edit = edit
      self._model = StateObject(wrappedValue: GoalQueueModel(store: store))
    }

    private var webURL: URL? { ComposerCommands.webURL(api.baseURL, chatID: store.chatID) }

    var body: some View {
      let goal = model.summary(for: store.goal)
      let entries = GoalQueueState.entries(store.runtime, plainMessages: store.composer?.plainMessages ?? [:])
      let total = max(entries.count, ComposerState.queued(store.runtime))
      let hasSummary = goal != nil || total > 0
      if hasSummary || model.queueEdit != nil {
        VStack(alignment: .leading, spacing: 6) {
          if let pending = model.queueEdit, let edit {
            if pending.uncertain {
              QueueEditRecovery(pending: pending, model: model, edit: edit).id(pending.id)
            } else if !hasSummary {
              ProgressView("Removing queued message…").controlSize(.small)
            }
          }
          if hasSummary { summary(goal: goal, total: total) }
          if hasSummary && expanded {
            ScrollView {
              details(goal: goal, entries: entries, total: total)
                .fixedSize(horizontal: false, vertical: true)
                .background {
                  GeometryReader { geometry in
                    Color.clear.onChange(of: geometry.size.height, initial: true) { _, height in
                      detailHeight = height
                    }
                  }
                }
            }
            .frame(height: min(detailHeight, Self.maxDetailHeight))
            .scrollBounceBehavior(.basedOnSize)
            .transition(.opacity.combined(with: .move(edge: .bottom)))
          }
          if let error = model.goalError, !showingGoal {
            ComposerNote(text: error, tone: .warning, dismiss: model.dismissGoalError)
          }
        }
        .font(.caption)
        .padding(.horizontal, 4)
        .animation(reduceMotion ? nil : .snappy(duration: 0.2), value: expanded)
        .onChange(of: store.goal, initial: true) { _, value in
          if store.ready { model.observe(goal: value) }
        }
        .onChange(of: model.awaiting) { _, _ in
          if store.ready { model.observe(goal: store.goal) }
        }
        .onChange(of: entries.map(\.id), initial: true) { _, ids in
          if store.authoritative { model.prune(Set(ids)) }
        }
        .sheet(isPresented: $showingGoal) {
          GoalDetailSheet(store: store, model: model, webURL: webURL, connected: enabled)
        }
        .accessibilityIdentifier("goal-queue")
      }
    }

    #if os(iOS)
      private static let maxDetailHeight: CGFloat = 240
    #else
      private static let maxDetailHeight: CGFloat = 180
    #endif

    private func summary(goal: GoalDetails?, total: Int) -> some View {
      HStack(spacing: 8) {
        Button {
          expanded.toggle()
        } label: {
          HStack(spacing: 8) {
            Image(systemName: "chevron.right")
              .imageScale(.small)
              .rotationEffect(.degrees(expanded ? 90 : 0))
              .accessibilityHidden(true)
            #if os(iOS)
              ViewThatFits(in: .horizontal) {
                HStack(spacing: 8) {
                  if let goal { GoalChip(goal: goal) }
                  if total > 0 { Label("\(total) queued", systemImage: "tray.full") }
                }.fixedSize()
                HStack(spacing: 8) {
                  if let goal { Image(systemName: goal.active ? "target" : "flag.checkered") }
                  Label("\(total) queued", systemImage: "tray.full")
                }.fixedSize()
                Label("\(total)", systemImage: "tray.full").lineLimit(1)
              }
            #else
              if let goal { GoalChip(goal: goal).layoutPriority(-1) }
              if total > 0 {
                Label("\(total) queued", systemImage: "tray.full").lineLimit(1)
              }
            #endif
            Spacer(minLength: 0)
          }
          .frame(minHeight: NativeLayout.target)
          .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel(expanded ? "Hide goal and queue" : "Show goal and queue")
        .accessibilityValue(Self.summaryValue(goal: goal, total: total))
        if model.goalBlocked || !model.working.isEmpty {
          ProgressView().controlSize(.mini).accessibilityLabel("Updating")
        }
        #if os(macOS)
          if !expanded, let goal, goal.active {
            GoalControlsBar(goal: goal, model: model, compact: true)
          }
        #endif
        if goal != nil {
          Button {
            showingGoal = true
          } label: {
            Label("Goal details", systemImage: "info.circle").labelStyle(.iconOnly).actionTarget()
          }
          .buttonStyle(.borderless)
          .help("Goal details")
        }
      }
      .foregroundStyle(.secondary)
    }

    private static func summaryValue(goal: GoalDetails?, total: Int) -> String {
      var parts = [String]()
      if let goal { parts.append("Goal \(goal.headline), \(goal.statusLabel)") }
      if total > 0 { parts.append("\(total) queued") }
      return parts.joined(separator: ". ")
    }

    @ViewBuilder
    private func details(goal: GoalDetails?, entries: [QueueEntry], total: Int) -> some View {
      VStack(alignment: .leading, spacing: 10) {
        if let goal {
          GoalSummaryCard(goal: goal, model: model) { showingGoal = true }
        }
        if total > 0 {
          VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 6) {
              Text("Queued").fontWeight(.semibold)
              let status = GoalQueueState.statusText(
                entries, busy: store.busy,
                waitingInterruptible: store.runtime["waiting_interruptible"].bool == true)
              if !status.isEmpty {
                Text(status).foregroundStyle(.secondary).lineLimit(1)
              }
            }
            ForEach(entries) { entry in
              QueueRowView(entry: entry, model: model, edit: edit)
            }
            if total > entries.count {
              Text(
                "\(total - entries.count) more queued \(total - entries.count == 1 ? "item" : "items") "
                  + "can't be shown here."
              )
              .foregroundStyle(.secondary)
            }
          }
        }
      }
      .padding(.vertical, 2)
    }
  }

  #if os(iOS)
    struct PhoneGoalProgress: View {
      @ObservedObject var store: ChatStore
      let webURL: URL?
      let connected: Bool
      let queued: Bool
      @StateObject private var model: GoalQueueModel
      @State private var showing = false

      init(store: ChatStore, webURL: URL?, connected: Bool, queued: Bool) {
        self.store = store
        self.webURL = webURL
        self.connected = connected
        self.queued = queued
        _model = StateObject(wrappedValue: GoalQueueModel(store: store))
      }

      var body: some View {
        HStack(spacing: 0) {
          if !queued, let goal = model.summary(for: store.goal), goal.active {
            Button { showing = true } label: {
              let icon = Image(systemName: "target").foregroundStyle(GoalQueueStyle.tint(goal.status))
                .dynamicTypeSize(...DynamicTypeSize.xxxLarge)
              ViewThatFits(in: .horizontal) {
                HStack(spacing: 4) {
                  icon
                  Text(goal.compactProgress).font(.caption.monospacedDigit()).lineLimit(1)
                }.fixedSize()
                icon
              }
              .frame(maxWidth: 84).actionTarget()
            }
            .buttonStyle(.plain)
            .accessibilityLabel("Goal progress")
            .accessibilityValue("\(goal.headline), \(goal.statusLabel), \(goal.compactProgress)")
            .accessibilityHint("Show goal details")
          }
        }
        .onChange(of: store.goal) { _, value in
          if store.ready { model.observe(goal: value) }
        }
        .sheet(isPresented: $showing) {
          GoalDetailSheet(store: store, model: model, webURL: webURL, connected: connected)
        }
      }
    }
  #endif

  /// One-line goal summary: headline, status and task progress.
  struct GoalChip: View {
    let goal: GoalDetails

    var body: some View {
      HStack(spacing: 4) {
        Image(systemName: goal.active ? "target" : "flag.checkered")
          .foregroundStyle(GoalQueueStyle.tint(goal.status))
        Text(goal.headline).lineLimit(1).truncationMode(.tail)
        Text("· \(goal.statusLabel)").lineLimit(1).layoutPriority(1)
        if !goal.tasks.isEmpty {
          Text("\(goal.done)/\(goal.tasks.count)").monospacedDigit().layoutPriority(1)
        }
      }
      .help("Goal: \(goal.headline)")
      .accessibilityElement(children: .combine)
    }
  }

  enum GoalQueueStyle {
    /// Web `goalStatusTone`.
    static func tint(_ status: String) -> Color {
      switch status {
      case "active", "verifying": return .accentColor
      case "completed": return .green
      case "paused": return .orange
      case "stopped", "budget_exhausted", "no_progress": return .red
      default: return .secondary
      }
    }

    static func taskIcon(_ status: String) -> String {
      switch status {
      case "completed": return "checkmark.circle.fill"
      case "in_progress": return "circle.lefthalf.filled"
      case "failed": return "xmark.circle"
      default: return "circle"
      }
    }

    static func timingIcon(_ timing: QueueTiming) -> String {
      switch timing {
      case .preempt: return "bolt.fill"
      case .append: return "forward.end"
      case .whenIdle: return "pause"
      }
    }

    static func markdown(_ text: String) -> AttributedString {
      let options = AttributedString.MarkdownParsingOptions(
        interpretedSyntax: .inlineOnlyPreservingWhitespace)
      return (try? AttributedString(markdown: text, options: options)) ?? AttributedString(text)
    }
  }

  /// Compact goal block in the expanded panel.
  struct GoalSummaryCard: View {
    let goal: GoalDetails
    @ObservedObject var model: GoalQueueModel
    let open: () -> Void

    var body: some View {
      VStack(alignment: .leading, spacing: 6) {
        HStack(alignment: .firstTextBaseline, spacing: 6) {
          Text("Goal").fontWeight(.semibold)
          Text(goal.statusLabel).foregroundStyle(GoalQueueStyle.tint(goal.status))
          Spacer(minLength: 0)
          Button("Details…", action: open).buttonStyle(.borderless)
        }
        Text(goal.headline).lineLimit(2)
        if let stage = goal.stage {
          Text(stage).foregroundStyle(.secondary).lineLimit(1)
        }
        if !goal.tasks.isEmpty {
          ProgressView(value: Double(goal.done), total: Double(goal.tasks.count)) {
            Text("\(goal.done) of \(goal.tasks.count) tasks done").foregroundStyle(.secondary)
          }
        }
        GoalControlsBar(goal: goal, model: model)
      }
      .padding(8)
      .background(.background.secondary, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
    }
  }

  /// Pause / resume / stop with the engine's confirmation. Stopping asks first.
  struct GoalControlsBar: View {
    let goal: GoalDetails
    @ObservedObject var model: GoalQueueModel
    var compact = false
    @State private var confirmingStop = false
    @State private var reviewedGoal: GoalDetails?

    var body: some View {
      if !goal.controls.isEmpty || model.awaiting != nil {
        ViewThatFits(in: .horizontal) {
          HStack(spacing: 6) {
            buttons
            pending
          }
          VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 6) { buttons }
            pending
          }
        }
        .confirmationDialog("Stop this goal?", isPresented: $confirmingStop, titleVisibility: .visible) {
          Button("Stop goal", role: .destructive) {
            if let reviewedGoal { Task { await model.control(.stop, on: reviewedGoal) } }
          }
          Button("Keep working", role: .cancel) {}
        } message: {
          Text("The agent stops pursuing “\(reviewedGoal?.headline ?? goal.headline)”. You can resume it later.")
        }
        .onChange(of: goal.version) { confirmingStop = false }
      }
    }

    @ViewBuilder private var buttons: some View {
      ForEach(goal.controls) { control in
        Button(role: control.action == .stop ? ButtonRole.destructive : nil) {
          if control.action == .stop {
            reviewedGoal = goal
            confirmingStop = true
          } else { run(control.action) }
        } label: {
          if model.goalWorking == control.action {
            ProgressView().controlSize(.mini)
          } else {
            if compact {
              Image(systemName: control.action.systemImage).frame(width: 18, height: 18).contentShape(Rectangle())
            } else {
              Label(control.action.title, systemImage: control.action.systemImage)
            }
          }
        }
        .buttonStyle(.bordered)
        .dialogControls()
        .help("\(control.action.title) goal")
        .disabled(!control.enabled || model.goalBlocked)
        .accessibilityLabel("\(control.action.title) goal")
      }
    }

    @ViewBuilder private var pending: some View {
      if !compact, let awaiting = model.awaiting {
        Text("Waiting for the engine to \(awaiting.action.title.lowercased()) the goal…")
          .foregroundStyle(.secondary)
          .lineLimit(2)
      }
    }

    private func run(_ action: GoalControlAction) {
      let goal = self.goal
      Task { await model.control(action, on: goal) }
    }
  }

  private struct QueueEditRecovery: View {
    let pending: QueueEdit
    let model: GoalQueueModel
    let edit: (String) -> Void
    @State private var confirmingDiscard = false

    var body: some View {
      VStack(alignment: .leading, spacing: 4) {
        Label("Removal not confirmed", systemImage: "exclamationmark.triangle")
          .foregroundStyle(.orange)
        Text(pending.text).lineLimit(2).textSelection(.enabled)
        Text("This message may still be queued or already sent. Check the chat before sending again to avoid a duplicate.")
          .fixedSize(horizontal: false, vertical: true)
        HStack {
          Button("Add to draft") { model.resolveEdit(pending.id, handOff: edit) }
          Button("Discard copy", role: .destructive) { confirmingDiscard = true }
        }
        .buttonStyle(.bordered)
      }
      .confirmationDialog("Discard the saved copy?", isPresented: $confirmingDiscard, titleVisibility: .visible) {
        Button("Discard copy", role: .destructive) { model.resolveEdit(pending.id, handOff: nil) }
        Button("Keep copy", role: .cancel) {}
      } message: {
        Text("This may be the only copy of your message. Discarding it won’t change the queue.")
      }
    }
  }

  /// One queued item: delivery timing, removal (confirmed) and, for messages, edit.
  struct QueueRowView: View {
    let entry: QueueEntry
    @ObservedObject var model: GoalQueueModel
    let edit: ((String) -> Void)?
    @State private var expanded = false
    @State private var confirmingRemove = false
    @State private var confirmingInterrupt = false

    var body: some View {
      let busy = model.isBusy(entry.id) || model.queueEdit?.requestID == entry.id
      VStack(alignment: .leading, spacing: 6) {
        HStack(alignment: .firstTextBaseline, spacing: 6) {
          Button {
            expanded.toggle()
          } label: {
            HStack(alignment: .firstTextBaseline, spacing: 6) {
              Text("\(entry.position)").monospacedDigit().foregroundStyle(.tertiary)
              Image(systemName: entry.isUserMessage ? "text.bubble" : "paperplane")
                .foregroundStyle(.secondary)
                .accessibilityHidden(true)
              Text(entry.isUserMessage ? (entry.author ?? entry.title) : entry.title)
                .fontWeight(.medium)
                .lineLimit(1)
              if let source = entry.source {
                Text(source).foregroundStyle(.tertiary).lineLimit(1)
              }
              Text(entry.preview).lineLimit(1).foregroundStyle(.primary)
              Spacer(minLength: 0)
            }
            .contentShape(Rectangle())
          }
          .buttonStyle(.plain)
          .disabled(busy)
          .accessibilityLabel("\(entry.position). \(entry.title): \(entry.preview)")
          .accessibilityHint(expanded ? "Hides details" : "Shows the full text and delivery options")
          if model.isBusy(entry.id) { ProgressView().controlSize(.mini).accessibilityLabel("Updating") }
          #if os(iOS)
            if entry.isDelivery {
              timingMenu.disabled(busy)
            } else {
              Button {
                Task { await model.setTiming(entry, entry.timing == .preempt ? .append : .preempt) }
              } label: {
                Label("Send next", systemImage: "arrow.up.to.line")
                  .font(.caption).frame(minHeight: 44).contentShape(Rectangle())
              }
              .buttonStyle(.bordered).controlSize(.regular)
              .tint(entry.timing == .preempt ? .accentColor : .secondary)
              .accessibilityLabel(entry.timingLabel)
              .accessibilityValue(entry.option.label)
              .accessibilityAddTraits(entry.timing == .preempt ? .isSelected : [])
              .disabled(busy)
            }
          #else
            timingMenu.disabled(busy)
          #endif
          Button(role: .destructive) {
            confirmingRemove = true
          } label: {
            Label(entry.removeLabel, systemImage: "xmark").labelStyle(.iconOnly)
              .actionTarget()
          }
          .buttonStyle(.borderless)
          .disabled(busy)
          .help(entry.removeTitle)
        }
        if expanded { detail(busy: busy) }
        if let error = model.errors[entry.id] {
          ComposerNote(text: error, tone: .error, dismiss: { model.dismissError(entry.id) })
        }
      }
      .padding(8)
      .background(.background.secondary, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
      .opacity(model.settling.contains(entry.id) ? 0.5 : 1)
      .confirmationDialog(
        entry.isDelivery ? "Cancel this delivery?" : "Remove this queued message?",
        isPresented: $confirmingRemove, titleVisibility: .visible
      ) {
        Button(entry.removeTitle, role: .destructive) {
          Task { await model.remove(entry) }
        }
        Button("Keep", role: .cancel) {}
      } message: {
        Text("“\(Self.clip(entry.preview))” won't be sent.")
      }
      .confirmationDialog(
        "Interrupt the current step?", isPresented: $confirmingInterrupt, titleVisibility: .visible
      ) {
        Button("Interrupt now", role: .destructive) {
          Task { await model.setTiming(entry, .preempt) }
        }
        Button("Keep current timing", role: .cancel) {}
      } message: {
        Text("Cancels the active step and discards its partial output before delivering this item.")
      }
    }

    private var timingMenu: some View {
      Menu {
        ForEach(entry.options) { option in
          Button {
            choose(option)
          } label: {
            if option.timing == entry.timing {
              Label(option.label, systemImage: "checkmark")
            } else {
              Text(option.label)
            }
            Text(option.detail)
          }
          .disabled(option.timing == entry.timing)
        }
      } label: {
        Label(entry.option.shortLabel, systemImage: GoalQueueStyle.timingIcon(entry.timing))
          .labelStyle(.titleAndIcon)
          .lineLimit(1)
      }
      .buttonStyle(.bordered)
      .tint(entry.timing == .preempt ? Color.red : nil)
      .help(entry.option.detail)
      .accessibilityLabel(entry.timingLabel)
      .accessibilityValue(entry.option.label)
    }

    @ViewBuilder private func detail(busy: Bool) -> some View {
      VStack(alignment: .leading, spacing: 6) {
        Text(entry.content.isEmpty ? entry.preview : entry.content)
          .textSelection(.enabled)
          .fixedSize(horizontal: false, vertical: true)
        Text(entry.option.detail).foregroundStyle(.secondary)
        HStack(spacing: 8) {
          if entry.editable, let edit {
            Button("Edit", systemImage: "pencil") {
              Task { await model.edit(entry, handOff: { edit($0) }) }
            }
            .disabled(model.queueEdit != nil)
            .help("Takes this message out of the queue and puts it back in the composer.")
          }
          Spacer(minLength: 0)
          Button(entry.removeTitle, systemImage: "xmark", role: .destructive) {
            confirmingRemove = true
          }
        }
        .buttonStyle(.borderless)
        .disabled(busy)
      }
    }

    private func choose(_ option: QueueTimingOption) {
      if option.destructive {
        confirmingInterrupt = true
      } else {
        Task { await model.setTiming(entry, option.timing) }
      }
    }

    private static func clip(_ text: String) -> String {
      text.count > 120 ? String(text.prefix(117)) + "…" : text
    }
  }

  /// Full goal: text, tasks, position, usage, plan and history, verifier attempts and events.
  struct GoalDetailSheet: View {
    @ObservedObject var store: ChatStore
    @ObservedObject var model: GoalQueueModel
    let webURL: URL?
    var connected = true
    @Environment(\.dismiss) private var dismiss

    var body: some View {
      NavigationStack {
        Group {
          if let goal = GoalQueueState.goal(store.goal, messages: store.messages) {
            List { sections(goal) }
              .disabled(!connected || !store.ready || store.runtime["stale"].bool == true)
          } else {
            ContentUnavailableView(
              "No goal", systemImage: "target",
              description: Text("This chat doesn't have a goal anymore."))
          }
        }
        .navigationTitle("Goal details")
        #if os(iOS)
          .navigationBarTitleDisplayMode(.inline)
        #endif
        .toolbar {
          ToolbarItem(placement: .confirmationAction) {
            Button("Done") { dismiss() }
          }
          ToolbarItem(placement: .automatic) {
            if let webURL {
              Link(destination: webURL) { Label("Open in browser", systemImage: "safari") }
            }
          }
        }
      }
      #if os(iOS)
        .presentationDetents([.medium, .large])
      #else
        .frame(minWidth: 440, idealWidth: 520, minHeight: 420, idealHeight: 620)
      #endif
    }

    @ViewBuilder private func sections(_ goal: GoalDetails) -> some View {
      Section {
        HStack(spacing: 6) {
          Text(goal.statusLabel).fontWeight(.semibold).foregroundStyle(GoalQueueStyle.tint(goal.status))
          Spacer(minLength: 0)
          Text("v\(goal.version)").foregroundStyle(.secondary).monospacedDigit()
        }
        Text(GoalQueueStyle.markdown(goal.content)).textSelection(.enabled)
        if let target = goal.transferredTo {
          Text("Transferred to \(target)").foregroundStyle(.secondary)
        }
        if let reason = goal.stopReason {
          LabeledContent("Stop reason", value: reason)
        }
        GoalControlsBar(goal: goal, model: model)
        if goal.active {
          NavigationLink("Add goal update") { GoalEditor(store: store, connected: connected) }
        }
        if let error = model.goalError {
          ComposerNote(text: error, tone: .warning, dismiss: model.dismissGoalError)
        }
      } header: {
        Text("Goal")
      }
      if !goal.tasks.isEmpty {
        Section("Tasks · \(goal.done)/\(goal.tasks.count)") {
          ForEach(goal.tasks) { task in
            Label(task.content, systemImage: GoalQueueStyle.taskIcon(task.status))
              .accessibilityValue(GoalQueueState.humanize(task.status))
          }
        }
      }
      Section("Progress") {
        ForEach(goal.position) { fact in
          LabeledContent(fact.label) {
            Text(fact.value).multilineTextAlignment(.trailing).textSelection(.enabled)
          }
        }
        LabeledContent("Usage", value: goal.usage)
      }
      if let plan = goal.plan {
        Section("Plan · v\(plan.version)") {
          Text(GoalQueueStyle.markdown(plan.content)).textSelection(.enabled)
          if let checkpoint = plan.checkpoint {
            Text(checkpoint).foregroundStyle(.secondary)
          }
          DisclosureGroup("History · \(plan.deltaCount) updates") {
            if plan.history.isEmpty {
              Text("Earlier updates are retained in conversation history.")
                .foregroundStyle(.secondary)
            } else {
              ForEach(plan.history) { revision in
                VStack(alignment: .leading, spacing: 2) {
                  Text("Revision \(revision.seq)").font(.caption).foregroundStyle(.secondary)
                  Text(GoalQueueStyle.markdown(revision.content)).textSelection(.enabled)
                }
              }
            }
          }
        }
      }
      Section("Verifier attempts · \(goal.attempts.count)") {
        if goal.attempts.isEmpty {
          Text("No verifier attempts yet").foregroundStyle(.secondary)
        } else {
          ForEach(goal.attempts) { attempt in
            VStack(alignment: .leading, spacing: 4) {
              HStack {
                Text(attempt.trigger).fontWeight(.medium)
                Spacer(minLength: 0)
                Text(attempt.verdict).font(.caption).foregroundStyle(.secondary)
              }
              ForEach(Array(attempt.gaps.enumerated()), id: \.offset) { _, gap in
                Text("• \(gap)")
              }
              if !attempt.reply.isEmpty {
                Text(attempt.reply).foregroundStyle(.secondary).textSelection(.enabled)
              }
            }
          }
        }
      }
      Section("Events · \(goal.events.count)") {
        if goal.events.isEmpty {
          Text("No goal events yet").foregroundStyle(.secondary)
        } else {
          ForEach(goal.events) { event in
            VStack(alignment: .leading, spacing: 2) {
              Text(event.kind).fontWeight(.medium)
              if !event.text.isEmpty {
                Text(event.text).foregroundStyle(.secondary).textSelection(.enabled)
              }
            }
          }
        }
      }
    }
  }

#endif
