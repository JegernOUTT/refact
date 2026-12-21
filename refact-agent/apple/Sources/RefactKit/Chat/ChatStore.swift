import Combine
import Foundation

/// Live state of one chat: the `chat.thread` subscription, older history pages, deferred
/// message details and chat commands. Mirrors web `useAllChatsSubscription`, the chat reducer,
/// `LoadChatHistory`, `useDeferredDetail` and `chatCommands.ts`.
@MainActor
final class ChatStore: ObservableObject {
  typealias Subscribe = @MainActor () -> AsyncThrowingStream<ChatFrame, Error>

  static let pinnedRows = 32
  static let wholeHistoryRows = 256
  static let wholeHistoryBytes = 1024 * 1024

  let chatID: String
  weak var composer: ComposerController? {
    didSet { composer?.attach(self) }
  }
  var authoritative: Bool { state.hasSnapshot && !state.awaitingSnapshot && !state.stale }
  private let localQuestions = NativeQuestionsRegistry()
  var questionRegistry: NativeQuestionsRegistry {
    guard let composer, composer.owns(self) else { return localQuestions }
    return composer.questionRegistry
  }
  let goalCommand: GoalCommandState
  private let api: APIClient
  private let subscribe: Subscribe
  /// Asks the bus for a fresh snapshot; `true` right after `open_chat` succeeded.
  private let requestRefresh: @MainActor (_ afterOpen: Bool) -> Void

  /// Rows in web order from `history.start`, each with `_index`, `_id`, optional `_streaming`
  /// and tool calls decorated with `live_python`, `pending_approval` and `python_approvals`.
  @Published private(set) var messages: [JSON] = [] {
    didSet { lastAssistant = messages.last { $0["role"].string == "assistant" } ?? .null }
  }
  private(set) var lastAssistant: JSON = .null
  /// Snapshot thread parameters merged with `thread_updated`.
  @Published private(set) var thread: JSON = .null
  /// Runtime fields (state, queue, pause reasons, Python runs/approvals, history, usage, …).
  @Published private(set) var runtime: JSON = .null
  @Published private(set) var goal: JSON = .null
  /// True while an authoritative snapshot is held.
  @Published private(set) var ready = false
  @Published private(set) var busy = false
  /// Connection or history failure. Engine turn errors stay in `runtime["error"]`.
  @Published private(set) var error: String?
  @Published private(set) var hasEarlier = false
  @Published private(set) var loadingEarlier = false
  @Published private(set) var settingsRevision: String?
  @Published private(set) var snapshotNumber = 0
  @Published private(set) var pendingQuestions: [JSON] = []

  /// Coalesces streamed text into fewer view updates; zero publishes every delta.
  var streamFlushDelay: Duration = .milliseconds(50)
  /// Pause before the single silent retry of a transient history failure.
  var historyRetryDelay: Duration = .milliseconds(500)

  private(set) var state: ChatState
  private var running = false
  private var runGeneration = 0
  private var sizeCheck: (key: [Int], small: Bool?)?
  private var sizeTask: Task<Void, Never>?
  private var openTask: Task<Void, Never>?
  private var earlierTask: Task<Void, Never>?
  private var earlierCursor: (before: Int, revision: String, epoch: Int)?
  private var earlierPrefetch = false
  private var earlierWaiters: [UUID: AsyncStream<Void>.Continuation] = [:]
  var willPrepend: ((Range<Int>) -> Void)?
  private var historyInteraction = false
  private var historyIdle: AsyncStream<Void>.Continuation?
  var historyPageDeferred: Bool { historyIdle != nil }
  private(set) var earlierError: String?
  var connectionError: String? { state.connectionError }
  private var failedPages: Set<String> = []
  private var cache = ChatDetailCache()
  private var detailTasks: [ChatDetailKey: Task<JSON, Error>] = [:]
  private var flushTask: Task<Void, Never>?
  private var publishedEpoch: Int
  private var immediateStreamID: String?

  convenience init(api: APIClient, bus: EventBus, chatID: String, goalCommand: GoalCommandState? = nil) {
    self.init(
      api: api, chatID: chatID, goalCommand: goalCommand,
      subscribe: { [weak bus] in ChatStore.frames(from: bus, chatID: chatID) },
      refresh: { [weak bus] afterOpen in
        if afterOpen {
          bus?.refreshAfterOpen(ChatWire.topic, chatID: chatID)
        } else {
          bus?.refresh(ChatWire.topic, chatID: chatID)
        }
      })
  }

  init(
    api: APIClient, chatID: String, goalCommand: GoalCommandState? = nil, subscribe: @escaping Subscribe,
    refresh: @escaping @MainActor (_ afterOpen: Bool) -> Void
  ) {
    self.api = api
    self.chatID = chatID
    self.goalCommand = goalCommand ?? GoalCommandState()
    self.subscribe = subscribe
    self.requestRefresh = refresh
    self.state = ChatState(chatID: chatID)
    self.publishedEpoch = state.epoch
  }

  private static func frames(from bus: EventBus?, chatID: String) -> AsyncThrowingStream<
    ChatFrame, Error
  > {
    guard let bus else {
      return AsyncThrowingStream { $0.finish(throwing: ChatIssue.streamEnded) }
    }
    return bus.events(ChatWire.topic, chatID: chatID)
  }

  private var basePath: String { "v1/chats/\(APIClient.segment(chatID))" }

  // MARK: - Subscription

  /// Follows the chat until the calling task is cancelled or the bus ends the stream.
  /// A newer `run()` (for example a restarted SwiftUI `.task`) takes over from an older one.
  func run() async {
    runGeneration += 1
    let generation = runGeneration
    running = true
    state.detach()
    publish()
    var failure: String?
    do {
      for try await frame in subscribe() {
        if Task.isCancelled || generation != runGeneration { break }
        handle(frame)
      }
    } catch {
      if !Task.isCancelled, !(error is CancellationError) { failure = ChatIssue.describe(error) }
    }
    guard generation == runGeneration else { return }
    running = false
    openTask?.cancel()
    openTask = nil
    setHistoryInteraction(false)
    if let failure { state.fail(failure) } else { state.detach() }
    publish()
  }

  /// Reduces one bus frame and performs its effect.
  func handle(_ frame: ChatFrame) {
    switch state.receive(frame) {
    case .refresh: requestRefresh(false)
    case .open: openChat()
    case .none: break
    }
    let snapshot = frame.type == "snapshot" && authoritative
    if snapshot {
      snapshotNumber &+= 1
    }
    let streamID =
      frame.type == "delta" && frame.payload["type"].string == "stream_delta"
      ? frame.payload["message_id"].string : nil
    if let streamID, streamFlushDelay > .zero, streamID == immediateStreamID {
      scheduleFlush()
    } else {
      // The first chunk of each streamed message paints at once; later chunks coalesce.
      immediateStreamID = streamID ?? immediateStreamID
      publish(snapshot: snapshot)
      if snapshot, composer?.owns(self) != false, let sequence = state.lastSeq {
        // Use the actual snapshot: runtimeJSON defaults missing queue data to an empty array.
        questionRegistry.checked(sequence: sequence, runtime: frame.payload["runtime"])
      }
    }
  }

  func checkQuestionStatus(_ model: NativeQuestionsModel, refresh: (@MainActor () -> Void)? = nil) {
    guard authoritative, composer?.owns(self) != false, let sequence = state.lastSeq,
      questionRegistry.existing(model.instance) === model, model.submission.needsCheck
    else { return }
    model.checkStatus(sequence: sequence)
    if let refresh { refresh() } else { requestRefresh(false) }
  }

  private func openChat() {
    openTask?.cancel()
    let epoch = state.epoch
    let requestID = ChatWire.requestID()
    let api = self.api
    let path = "\(basePath)/commands"
    openTask = Task { [weak self] in
      let outcome: Result<JSON, Error>
      do {
        outcome = .success(
          try await api.json(
            path, method: "POST",
            body: .object([
              "type": .string("open_chat"), "client_request_id": .string(requestID),
            ])))
      } catch {
        outcome = .failure(error)
      }
      guard let self, !Task.isCancelled, self.state.epoch == epoch else { return }
      self.openTask = nil
      switch outcome {
      case .success(let receipt) where ChatWire.isOpenReceipt(receipt, requestID: requestID):
        self.requestRefresh(true)
      case .success:
        self.state.openFailed(ChatIssue.openFailed(ChatIssue.unconfirmedOpen.message).message)
        self.publish()
      case .failure(let error):
        self.state.openFailed(ChatIssue.openFailed(ChatIssue.describe(error)).message)
        self.publish()
      }
    }
  }

  // MARK: - Publishing

  private func scheduleFlush() {
    guard flushTask == nil else { return }
    let delay = streamFlushDelay
    flushTask = Task { [weak self] in
      try? await Task.sleep(for: delay)
      guard !Task.isCancelled, let self else { return }
      self.flushTask = nil
      self.publish()
    }
  }

  private func publish(snapshot: Bool = false) {
    flushTask?.cancel()
    flushTask = nil
    if state.epoch != publishedEpoch {
      publishedEpoch = state.epoch
      invalidateLoads()
    }
    if let cursor = earlierCursor, !isCurrentPage(cursor.before, cursor.revision, cursor.epoch) {
      earlierTask?.cancel()
    }
    let rows = state.projectedMessages()
    if rows.count != messages.count || !JSON.sameChatTail(rows.last, messages.last) || rows != messages {
      messages = rows
    }
    let live = state.runtimeJSON()
    if live != runtime { runtime = live }
    if state.thread != thread { thread = state.thread }
    if state.goal != goal { goal = state.goal }
    if state.hasSnapshot != ready { ready = state.hasSnapshot }
    if state.busy != busy { busy = state.busy }
    let visible = state.connectionError ?? earlierError
    if visible != error { error = visible }
    if state.hasEarlier != hasEarlier { hasEarlier = state.hasEarlier }
    if state.settingsRevision != settingsRevision { settingsRevision = state.settingsRevision }
    let questionsChanged = state.pendingQuestions != pendingQuestions
    if questionsChanged { pendingQuestions = state.pendingQuestions }
    if authoritative, snapshot || questionsChanged, composer?.owns(self) != false {
      let keys = pendingQuestions.compactMap(QuestionResponseSet.init).filter(\.pending).map {
        QuestionResponses.instance(baseURL: api.baseURL, chatID: chatID, set: $0)
      }
      questionRegistry.retainPending(Set(keys))
    }
    if authoritative { composer?.observe(self, snapshot: snapshot) }
    prefetchIfNeeded()
  }

  /// Rows lost authority: in-flight loads would describe another window.
  private func invalidateLoads() {
    sizeTask?.cancel()
    sizeTask = nil
    sizeCheck = nil
    for task in detailTasks.values { task.cancel() }
    detailTasks = [:]
    cache.removeAll()
    earlierError = nil
    failedPages = []
  }

  // MARK: - History pages

  private func pageKey(_ revision: String, _ before: Int) -> String { "\(before)@\(revision)" }

  /// Web `LoadChatHistory`: small chats load whole; large chats keep the newest 32 rows.
  private func prefetchIfNeeded() {
    guard running, earlierTask == nil, state.hasEarlier, !state.awaitingSnapshot,
      let revision = state.historyRevision
    else { return }
    let before = state.historyStart
    guard !failedPages.contains(pageKey(revision, before)) else { return }
    let total = before + state.messages.count
    var wanted = before > max(0, total - Self.pinnedRows)
    if !wanted, !state.releasedHistory, total <= Self.wholeHistoryRows {
      // Streaming never changes the row count, so the size check runs once per window.
      let key = [state.epoch, before, state.messages.count]
      if sizeCheck?.key != key {
        // Even a short window can hold megabytes of tool output. Mark the check pending
        // before suspending so incoming deltas do not enqueue duplicate encodes.
        sizeTask?.cancel()
        sizeCheck = (key, nil)
        sizeTask = Task { [weak self, rows = state.messages] in
          guard !Task.isCancelled else { return }
          let bytes = await Self.encodedSize(rows)
          guard !Task.isCancelled, let self, self.sizeCheck?.key == key else { return }
          self.sizeTask = nil
          self.sizeCheck = (key, bytes <= Self.wholeHistoryBytes)
          self.prefetchIfNeeded()
        }
      }
      wanted = sizeCheck?.small == true
    }
    if wanted { startEarlier(before: before, revision: revision, prefetch: true) }
  }

  private nonisolated static func encodedSize(_ rows: [JSON]) async -> Int {
    (try? JSONEncoder().encode(rows).count) ?? Int.max
  }

  func returnedToLatest() {
    guard earlierTask == nil else { return }
    if state.releaseOlderPages(rowHeads: TranscriptProjector.rowHeads) {
      publish()
    }
  }

  /// Keep the network and preparation running, but do not move rows beneath a gesture.
  func setHistoryInteraction(_ active: Bool) {
    historyInteraction = active
    if !active { historyIdle?.finish() }
  }

  /// Demand and automatic prefetch share a single load, including its wait for idle.
  func loadEarlier() async {
    // An invalidated task can still be unwinding its cancellation on the main actor.
    if let task = earlierTask, task.isCancelled { await task.value }
    guard !Task.isCancelled, authoritative, state.hasEarlier, let revision = state.historyRevision
    else { return }
    if earlierTask == nil {
      failedPages.remove(pageKey(revision, state.historyStart))
      earlierError = nil
      startEarlier(before: state.historyStart, revision: revision, prefetch: false)
    }
    // Each caller can stop waiting independently without cancelling another caller's page.
    let id = UUID()
    let (completion, waiter) = AsyncStream<Void>.makeStream()
    earlierWaiters[id] = waiter
    for await _ in completion {}
    if earlierWaiters.removeValue(forKey: id) != nil, earlierWaiters.isEmpty, !earlierPrefetch {
      earlierTask?.cancel()
    }
  }

  private func startEarlier(before: Int, revision: String, prefetch: Bool) {
    let epoch = state.epoch
    earlierCursor = (before, revision, epoch)
    earlierPrefetch = prefetch
    earlierTask = Task { [weak self] in
      await self?.fetchEarlier(before: before, revision: revision, epoch: epoch)
    }
    loadingEarlier = true
  }

  private func isCurrentPage(_ before: Int, _ revision: String, _ epoch: Int) -> Bool {
    authoritative && state.epoch == epoch && state.historyStart == before
      && state.historyRevision == revision
  }

  private nonisolated static func preparedPage(
    api: APIClient, path: String, before: Int, revision: String
  ) async throws -> ChatState.PreparedPage {
    let value = try await api.json(path, query: ["before": String(before), "revision": revision])
    try Task.checkCancellation()
    guard let page = ChatWire.page(value, before: before, revision: revision) else {
      throw ChatIssue.historyInvalid
    }
    let prepared = ChatState.PreparedPage(page)
    var budget = 64 * 1024
    for row in prepared.messages.suffix(24).reversed() {
      try Task.checkCancellation()
      guard row["role"].string == "assistant", let text = row["content"].string,
        text.utf8.count > RichDocumentCache.immediateBytes, text.utf8.count <= budget else { continue }
      budget -= text.utf8.count
      _ = RichDocumentCache.shared.document(text)
    }
    return prepared
  }

  private func fetchEarlier(before: Int, revision: String, epoch: Int) async {
    var retried = false
    defer {
      for waiter in earlierWaiters.values { waiter.finish() }
      earlierWaiters.removeAll()
      earlierCursor = nil
      earlierTask = nil
      loadingEarlier = false
      publish()
    }
    while !Task.isCancelled, isCurrentPage(before, revision, epoch) {
      do {
        let page = try await Self.preparedPage(
          api: api, path: "\(basePath)/history", before: before, revision: revision)
        while historyInteraction, !Task.isCancelled, isCurrentPage(before, revision, epoch) {
          // AsyncStream also wakes on task cancellation (detach, changed cursor or last caller).
          let (idle, signal) = AsyncStream<Void>.makeStream()
          historyIdle = signal
          for await _ in idle {}
          historyIdle = nil
        }
        guard !Task.isCancelled, isCurrentPage(before, revision, epoch) else { return }
        willPrepend?(page.start..<before)
        state.prepend(page, before: before, revision: revision)
        earlierError = nil
        return
      } catch {
        guard !Task.isCancelled, isCurrentPage(before, revision, epoch) else { return }
        if let failure = error as? HTTPFailure, failure.status == 409 {
          failedPages.insert(pageKey(revision, before))
          if state.resync() == .refresh { requestRefresh(false) }
          return
        }
        if !retried, Self.isTransient(error) {
          retried = true
          try? await Task.sleep(for: historyRetryDelay)
          continue
        }
        failedPages.insert(pageKey(revision, before))
        earlierError = ChatIssue.history(ChatIssue.describe(error)).message
        return
      }
    }
  }

  private static func isTransient(_ error: Error) -> Bool {
    if let failure = error as? HTTPFailure { return failure.status == 429 || failure.status >= 500 }
    if let url = error as? URLError { return url.code != .cancelled }
    return false
  }

  // MARK: - Deferred details

  /// Full body of a compact row (`deferred_output` by id, `deferred_history_row` by index).
  /// Concurrent requests for the same row share one fetch; results are cached and validated.
  func detail(_ message: JSON) async throws -> JSON {
    guard case .object(let row) = message else { throw ChatIssue.detailUnavailable }
    let positional = row["deferred_history_row"] == .bool(true)
    guard positional || row["deferred_output"] == .bool(true) else { return message }
    let compact = ChatWire.wireRow(message)
    let role = row["role"]?.string ?? ""
    let callID = row["tool_call_id"]?.string
    for attempt in 1...3 {
      let target: ChatDetailTarget
      if positional {
        guard let index = row["_index"]?.int, let revision = state.historyRevision,
          state.isPlaceholder(at: index)
        else { throw ChatIssue.detailUnavailable }
        target = .index(index, revision: revision)
      } else {
        guard let id = row["message_id"]?.string, !id.isEmpty else {
          throw ChatIssue.detailUnavailable
        }
        target = .id(id)
      }
      let key = ChatDetailKey(
        epoch: state.epoch, start: positional ? state.historyStart : 0, target: target,
        row: compact)
      if let hit = cache.value(for: key) { return Self.decorate(hit, like: row) }
      let task =
        detailTasks[key] ?? startDetail(key: key, target: target, role: role, callID: callID)
      do {
        let value = try await task.value
        if detailTasks[key] == task { detailTasks[key] = nil }
        if isCurrentDetail(key) {
          cache.insert(value, for: key)
          return Self.decorate(value, like: row)
        }
      } catch ChatIssue.detailConflict {
        if detailTasks[key] == task { detailTasks[key] = nil }
        guard positional else { throw ChatIssue.detailConflict }
      } catch {
        if detailTasks[key] == task { detailTasks[key] = nil }
        if task.isCancelled || error is CancellationError
          || (error as? URLError)?.code == .cancelled
        {
          throw ChatIssue.changed
        }
        throw error
      }
      try Task.checkCancellation()
      guard attempt < 3, state.epoch == key.epoch else { break }
    }
    throw ChatIssue.changed
  }

  private func isCurrentDetail(_ key: ChatDetailKey) -> Bool {
    guard key.epoch == state.epoch else { return false }
    guard let revision = key.target.revision else { return true }
    return state.historyRevision == revision && state.historyStart == key.start
  }

  private func startDetail(
    key: ChatDetailKey, target: ChatDetailTarget, role: String, callID: String?
  ) -> Task<JSON, Error> {
    let api = self.api
    let chatID = self.chatID
    let task = Task {
      try await ChatStore.fetchDetail(
        api: api, chatID: chatID, target: target, role: role, callID: callID)
    }
    detailTasks[key] = task
    return task
  }

  nonisolated static func fetchDetail(
    api: APIClient, chatID: String, target: ChatDetailTarget, role: String, callID: String?
  ) async throws -> JSON {
    let base = "v1/chats/\(APIClient.segment(chatID))"
    let value: JSON
    do {
      switch target {
      case .id(let id):
        value = try await api.json("\(base)/messages/\(APIClient.segment(id))")
      case .index(let index, let revision):
        value = try await api.json(
          "\(base)/history/message", query: ["index": String(index), "revision": revision])
      }
    } catch let failure as HTTPFailure {
      switch failure.status {
      case 404: throw ChatIssue.detailUnavailable
      case 409: throw ChatIssue.detailConflict
      default: throw ChatIssue.detailStatus(failure.status)
      }
    }
    guard let o = ChatWire.object(value), o["content"] != nil, let actualRole = ChatWire.text(o["role"])
    else { throw ChatIssue.detailInvalid }
    let wrong: ChatIssue = role == "tool" ? .detailWrongTool : .detailWrong
    if case .id(let id) = target {
      guard ChatWire.text(o["message_id"]) == id else { throw ChatIssue.detailInvalid }
      if actualRole != role || (callID != nil && ChatWire.text(o["tool_call_id"]) != callID) {
        throw wrong
      }
    }
    if o["deferred_output"] == .bool(true) || o["deferred_history_row"] == .bool(true) {
      throw wrong
    }
    return ChatWire.normalizeMessage(value)
  }

  private static func decorate(_ value: JSON, like row: [String: JSON]) -> JSON {
    guard case .object(var full) = value else { return value }
    for key in ["_index", "_id"] { if let v = row[key] { full[key] = v } }
    return .object(full)
  }

  // MARK: - Commands

  private func post(_ body: JSON) async throws -> JSON {
    do {
      return try await api.json("\(basePath)/commands", method: "POST", body: body)
    } catch let failure as HTTPFailure {
      throw ChatIssue.fromCommand(failure)
    }
  }

  /// Posts any chat command (`POST v1/chats/{id}/commands`) and returns the engine receipt.
  @discardableResult
  func command(_ type: String, _ fields: [String: JSON] = [:], priority: Bool = false)
    async throws -> JSON
  {
    var body = fields
    body["type"] = .string(type)
    body["client_request_id"] = .string(ChatWire.requestID())
    if priority { body["priority"] = .bool(true) }
    return try await post(.object(body))
  }

  /// Queues a user message (web `sendUserMessage`); images use the multimodal content format.
  func send(
    _ text: String, images: [String] = [], appContextIDs: [String] = [],
    requestID: String = ChatWire.requestID(), messageID: String = ChatWire.requestID()
  ) async throws {
    let content = ChatWire.messageContent(text, images: images)
    guard !ChatWire.isEmptyContent(content) || !appContextIDs.isEmpty else {
      throw ChatIssue.emptyMessage
    }
    var body: [String: JSON] = [
      "type": .string("user_message"), "content": content,
      "client_message_id": .string(messageID),
      "client_request_id": .string(requestID), "priority": .bool(false),
    ]
    if !appContextIDs.isEmpty { body["app_context_ids"] = .array(appContextIDs.map { .string($0) }) }
    let receipt = try await post(.object(body))
    guard ChatWire.isQueuedReceipt(receipt, requestID: requestID) else {
      throw ChatIssue.unconfirmedSend
    }
  }

  /// Aborts the current generation (web `abortGeneration`).
  func stop() async throws {
    try await command("abort")
  }

  /// Removes a queued item (web `cancelQueuedItem`).
  func cancelQueued(_ clientRequestID: String) async throws {
    do {
      let receipt = try await api.json(
        "\(basePath)/queue/\(APIClient.segment(clientRequestID))", method: "DELETE")
      guard receipt["status"].string == "cancelled",
        QuestionResponses.confirms(receipt, requestID: clientRequestID)
      else { throw ChatIssue.unconfirmedSend }
      if composer?.owns(self) != false { questionRegistry.cancelled(requestID: clientRequestID) }
    } catch let failure as HTTPFailure {
      throw ChatIssue.fromCommand(failure)
    }
  }

  /// Moves a queued item to or from the priority lane (web `updateQueuedItemPriority`).
  func setQueuedPriority(_ clientRequestID: String, priority: Bool) async throws {
    do {
      _ = try await api.json(
        "\(basePath)/queue/\(APIClient.segment(clientRequestID))", method: "PATCH",
        body: .object(["priority": .bool(priority)]))
    } catch let failure as HTTPFailure {
      throw ChatIssue.fromCommand(failure)
    }
  }

  /// Stops a live Python run (web `sendPythonRunControl`).
  func stopPython(toolCallID: String) async throws {
    try await command(
      "python_run_control", ["tool_call_id": .string(toolCallID), "action": .string("stop")])
  }

  /// Answers a Python approval request (web `sendPythonApprovalDecision`).
  func decidePython(requestID: String, decision: String) async throws {
    guard ChatWire.approvalDecisions.contains(decision) else { throw ChatIssue.invalidDecision }
    try await command(
      "python_approval_decision",
      ["request_id": .string(requestID), "decision": .string(decision)])
  }

  /// Accepts or rejects paused tool calls (web `respondToToolConfirmations`).
  func decideTools(_ decisions: [(id: String, accepted: Bool)]) async throws {
    let list = decisions.map {
      JSON.object(["tool_call_id": .string($0.id), "accepted": .bool($0.accepted)])
    }
    try await command("tool_decisions", ["decisions": .array(list)])
  }
}
