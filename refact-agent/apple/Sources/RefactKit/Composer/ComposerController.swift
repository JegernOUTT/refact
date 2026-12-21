import Foundation

/// Progress of one composer-owned command. `uncertain` blocks the same action until the
/// observed chat state changes or the user checks status, so a lost response cannot be
/// answered twice (web hooks/useChatCommandRequest.ts).
enum ComposerPhase: Equatable, Sendable {
  case idle
  case working(String)
  case failed(String)
  case uncertain(String)

  var working: Bool { if case .working = self { return true } else { return false } }
  var blocked: Bool {
    switch self {
    case .working, .uncertain: return true
    case .idle, .failed: return false
    }
  }
  var message: String? {
    switch self {
    case .idle: return nil
    case .working(let text), .failed(let text), .uncertain(let text): return text
    }
  }
}

/// Composer-side command lifecycle and catalog projection. Message send and stop go
/// through ChatStore; settings, tool, Python and question decisions are posted here.
@MainActor final class ComposerController: ObservableObject {
  static let unconfirmed =
    "Outcome not confirmed. Check status before responding again; it may already have applied."

  private struct Submission {
    let requestID = ChatWire.requestID()
    let messageID = ChatWire.requestID()
    let text: String
    let revision: UInt64?
    let attached: [ComposerImage]
    let contexts: [String]
    let consume: @MainActor ([String]) -> Void
  }

  let questionRegistry = NativeQuestionsRegistry()
  var editor: ChatDraft?
  private weak var activeStore: ChatStore?
  private var chatID: String?
  private var submission: Submission?
  private var checking = Set<String>()
  private var shownTools: [ComposerToolPause]?
  private var shownSet: ComposerQuestionSet?
  private var attempts: [String: String] = [:]
  private(set) var plainMessages: [String: String] = [:]
  private var plainOrder: [String] = []
  @Published private(set) var sendIssue: String?
  @Published private(set) var canRetrySend = false

  let goalCommand = GoalCommandState()
  @Published private(set) var caps: ComposerCaps?
  @Published private(set) var catalogIssue: String?
  @Published private(set) var sending = false
  @Published private(set) var stopping = false
  @Published private(set) var actionError: String?
  @Published private(set) var settings: ComposerPhase = .idle
  @Published private(set) var tools: ComposerPhase = .idle
  @Published private(set) var python: ComposerPhase = .idle
  @Published private(set) var answers: ComposerPhase = .idle
  /// A permission change waiting for the user's explicit confirmation; nothing is sent until then.
  @Published private(set) var pendingPermission: ComposerPermissions.Change?
  @Published private(set) var images: [ComposerImage] = []
  @Published private(set) var importing = 0

  private let post: ComposerPost
  private let timeout: Duration
  private var revision: String?
  private var settingsBase: String?
  private var pendingTools: Set<String> = []
  private var awaitedTools: Set<String>?
  private var pendingPython: Set<String> = []
  private var shownPython: ComposerPythonApproval?
  private var awaitedPython: String?
  private var pendingSets: Set<String> = []
  private var awaitedSet: String?
  private var deadlines: [String: Task<Void, Never>] = [:]

  init(post: @escaping ComposerPost, timeout: Duration = .seconds(15)) {
    self.post = post
    self.timeout = timeout
  }

  convenience init(api: APIClient, chatID: String) {
    self.init(post: ComposerCommands.transport(api: api, chatID: chatID))
    self.chatID = chatID
  }

  // MARK: Send / stop via ChatStore

  func canSend(text: String, contexts: Int) -> Bool {
    submission == nil && !sending && !settings.blocked && pendingPermission == nil && importing == 0
      && (!text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || !images.isEmpty || contexts > 0)
  }

  func send(
    _ text: String, contexts: [String], store: ChatStore,
    consume: @escaping @MainActor ([String]) -> Void
  ) async -> Bool {
    guard store === activeStore, store.authoritative, editor?.text.utf8.elementsEqual(text.utf8) == true,
      canSend(text: text, contexts: contexts.count) else { return false }
    let item = Submission(text: text, revision: editor?.revision, attached: images, contexts: contexts, consume: consume)
    submission = item
    return await transmit(item, store: store)
  }

  func canRetry(text: String, contexts: [String]) -> Bool {
    guard let item = submission, canRetrySend, !sending, !settings.blocked, pendingPermission == nil,
      importing == 0, images == item.attached, contexts == item.contexts else { return false }
    return item.text.utf8.elementsEqual(text.utf8) && editor?.revision == item.revision
  }

  @discardableResult func retrySend(store: ChatStore) async -> Bool {
    guard let item = submission, store === activeStore, store.authoritative,
      canRetry(text: editor?.text ?? "", contexts: item.contexts) else { return false }
    return await transmit(item, store: store, retry: true)
  }

  func unlockSend() {
    guard canRetrySend, !sending else { return }
    submission = nil
    canRetrySend = false
    sendIssue = nil
  }

  private func transmit(_ item: Submission, store: ChatStore, retry: Bool = false) async -> Bool {
    canRetrySend = false
    sendIssue = nil
    sending = true
    actionError = nil
    do {
      try await store.send(item.text, images: item.attached.map(\.dataURL), appContextIDs: item.contexts,
        requestID: item.requestID, messageID: item.messageID)
      return confirm(item)
    } catch {
      guard submission?.requestID == item.requestID else { return false }
      sending = false
      let failure = ComposerCommands.failure(error)
      if failure.definite && !retry {
        submission = nil
        actionError = "Message not sent. \(failure.message)"
      } else {
        sendIssue = retry && failure.definite
          ? "Retry was refused. The first attempt may still arrive. Check status before unlocking."
          : "Delivery not confirmed. This message may already be queued. Check status before retrying."
      }
      return false
    }
  }

  @discardableResult private func confirm(_ item: Submission) -> Bool {
    guard submission?.requestID == item.requestID else { return false }
    submission = nil
    checking.remove("send")
    sending = false
    canRetrySend = false
    sendIssue = nil
    if item.attached.isEmpty, item.contexts.isEmpty, item.text.unicodeScalars.count < 8192 {
      plainMessages[item.requestID] = item.text
      plainOrder.append(item.requestID)
      if plainOrder.count > 32 { plainMessages[plainOrder.removeFirst()] = nil }
    }
    images.removeAll { item.attached.contains($0) }
    if editor?.revision == item.revision, editor?.text.utf8.elementsEqual(item.text.utf8) == true {
      editor?.text = ""
    }
    if !item.contexts.isEmpty { item.consume(item.contexts) }
    return true
  }

  /// Injectable delivery for standalone composers without a live chat subscription.
  func send(
    _ text: String, contexts: [String],
    perform: (String, [String], [String]) async throws -> Void
  ) async -> Bool {
    guard activeStore == nil, editor == nil, canSend(text: text, contexts: contexts.count) else { return false }
    let attached = images
    sending = true
    actionError = nil
    defer { sending = false }
    do {
      try await perform(text, attached.map(\.dataURL), contexts)
      images.removeAll { attached.contains($0) }
      return true
    } catch {
      let failure = ComposerCommands.failure(error)
      actionError = failure.definite ? "Message not sent. \(failure.message)" : "Delivery not confirmed. Check status."
      return false
    }
  }

  func stop(perform: () async throws -> Void) async {
    guard !stopping else { return }
    stopping = true
    actionError = nil
    defer { stopping = false }
    do { try await perform() } catch {
      actionError = "Could not stop. \(ComposerCommands.failure(error).message)"
    }
  }

  func dismissActionError() { actionError = nil }

  // MARK: Attachments

  func beginImport() { importing += 1 }

  func finishImport(_ result: Result<ComposerImage, Error>) {
    importing = max(0, importing - 1)
    switch result {
    case .success(let image):
      if let problem = ComposerImages.admission(images, adding: image) {
        actionError = problem
      } else {
        images.append(image)
      }
    case .failure(let error):
      actionError = error.localizedDescription
    }
  }

  func removeImage(_ id: UUID) { images.removeAll { $0.id == id } }

  // MARK: Observed chat state

  var requiresRetention: Bool {
    questionRegistry.hasBlocked || goalCommand.hasQueueEdit
      || submission != nil || sending || stopping || importing > 0 || settings.blocked || tools.blocked
      || python.blocked || answers.blocked || goalCommand.working != nil || goalCommand.awaiting != nil
  }

  func owns(_ store: ChatStore) -> Bool { activeStore === store }

  func attach(_ store: ChatStore) {
    guard chatID == nil || chatID == store.chatID else { return }
    chatID = store.chatID
    activeStore = store
    if store.authoritative { observe(store, snapshot: false) }
  }

  func observe(_ store: ChatStore, snapshot: Bool) {
    guard store === activeStore, store.authoritative else { return }
    let queue = store.state.queuedItems
    if let item = submission {
      let queued = queue.contains {
        $0["command_type"].string == "user_message" && $0["client_request_id"].string == item.requestID
      }
      let echoed = store.messages.reversed().contains {
        $0["role"].string == "user" && ($0["extra"]["client_message_id"].string ?? $0["client_message_id"].string) == item.messageID
      }
      if queued || echoed {
        confirm(item)
      } else if snapshot, checking.remove("send") != nil, !sending {
        canRetrySend = true
        sendIssue = "No matching message in the refreshed chat. Delivery is still uncertain. Retry with the same ID or keep the draft."
      }
    }
    observe(revision: store.settingsRevision)
    shownTools = ComposerState.pauses(store.runtime, messages: store.messages)
    observe(tools: Set((shownTools ?? []).map(\.toolCallID)))
    observe(python: ComposerState.pythonApprovals(store.runtime))
    #if os(watchOS)
      let sets = ComposerState.questionSets(WatchMessages.questions(store.pendingQuestions))
    #else
      let sets = ComposerState.questionSets(store.pendingQuestions)
    #endif
    shownSet = sets.first
    observe(questions: Set(sets.map(\.id)))
    guard snapshot else { return }
    for key in checking {
      if let id = attempts[key], queue.contains(where: { $0["client_request_id"].string == id }) {
        checking.remove(key)
      }
    }
    observedSnapshot(revision: store.settingsRevision)
  }

  func observe(revision: String?) {
    let changed = revision != self.revision
    self.revision = revision
    if changed { cancelPermission() }
    if let base = settingsBase, let revision, revision != base { finish(\.settings, key: "settings") }
    else if changed, revision != nil, !settings.working { settings = .idle }
  }

  func observedSnapshot(revision: String?) {
    let phases: [(String, ReferenceWritableKeyPath<ComposerController, ComposerPhase>)] = [
      ("tools", \.tools), ("python", \.python), ("answers", \.answers),
    ]
    for (key, phase) in phases {
      guard checking.remove(key) != nil else { continue }
      finish(phase, key: key)
      self[keyPath: phase] = .failed("Still pending after refresh. Review the request before deciding again.")
    }
    guard let revision, case .uncertain = settings else { return }
    self.revision = revision
    finish(\.settings, key: "settings")
    settings = .failed("Settings refreshed. Review the current model and permissions before continuing.")
  }

  func dismissSettingsNote() {
    guard !settings.blocked else { return }
    deadlines["settings"]?.cancel()
    deadlines["settings"] = nil
    settingsBase = nil
    settings = .idle
  }

  func observe(tools ids: Set<String>) {
    let changed = ids != pendingTools
    pendingTools = ids
    if let awaited = awaitedTools, awaited.isDisjoint(with: ids) { finish(\.tools, key: "tools") }
    if changed, case .failed = tools { tools = .idle }
  }

  /// Records the pending requests; only the oldest, exactly as shown, can be decided.
  func observe(python requests: [ComposerPythonApproval]) {
    shownPython = requests.first
    observe(python: Set(requests.map(\.requestID)))
  }

  func observe(python ids: Set<String>) {
    let changed = ids != pendingPython
    pendingPython = ids
    if let shown = shownPython, !ids.contains(shown.requestID) { shownPython = nil }
    if let awaited = awaitedPython, !ids.contains(awaited) { finish(\.python, key: "python") }
    if changed, case .failed = python { python = .idle }
  }

  func observe(questions ids: Set<String>) {
    let changed = ids != pendingSets
    pendingSets = ids
    if let awaited = awaitedSet, !ids.contains(awaited) { finish(\.answers, key: "answers") }
    if changed, case .failed = answers { answers = .idle }
  }

  // MARK: Settings (`set_params_versioned`)

  func applySettings(_ patch: JSON) async {
    guard !sending, !settings.blocked, patch != .object([:]) else { return }
    guard ComposerSettings.isOrdinary(patch) else {
      settings = .failed("This setting can't be changed here.")
      return
    }
    guard let base = revision, !base.isEmpty else {
      settings = .failed("Settings are not loaded yet. Try again in a moment.")
      return
    }
    let mutation = ComposerCommands.newID()
    settings = .working("Applying…")
    do {
      let (_, receipt) = try await post(
        ComposerCommands.settings(
          expected: base, mutationID: mutation, patch: patch, requestID: ComposerCommands.newID()))
      let applied = try ComposerCommands.appliedRevision(receipt, mutationID: mutation)
      if applied == base || revision != base {
        settings = .idle
      } else {
        settingsBase = base
        arm("settings", \.settings, "Saved, but the chat has not refreshed yet. Check status.")
      }
    } catch {
      let failure = ComposerCommands.failure(error)
      settings = failure.definite ? .failed(failure.message)
        : .uncertain("Could not confirm the settings change. Refresh and review settings.")
    }
  }

  // MARK: Approval preferences (validated `set_params`)

  /// Turning dangerous-command auto-approval on waits for `confirmPermission`; the rest is sent at once.
  func requestPermission(_ change: ComposerPermissions.Change, current: ComposerPermissions) async {
    guard !sending, !settings.blocked, let change = current.admit(change) else { return }
    if change.needsConfirmation {
      pendingPermission = change
      return
    }
    pendingPermission = nil
    await sendPermission(change, current: current)
  }

  /// Claims the pending change synchronously so a dismissal racing the button cannot grant twice.
  @discardableResult func confirmPermission(current: ComposerPermissions) -> Task<Void, Never>? {
    guard let change = pendingPermission else { return nil }
    pendingPermission = nil
    guard !settings.blocked, let admitted = current.admit(change) else { return nil }
    settings = .working("Turning on…")
    return Task { await self.sendPermission(admitted, current: current) }
  }

  /// Dismissing the confirmation never grants anything.
  func cancelPermission() { pendingPermission = nil }

  private func sendPermission(_ change: ComposerPermissions.Change, current: ComposerPermissions) async {
    guard let base = revision, !base.isEmpty else {
      settings = .failed(ComposerPermissions.draftHint)
      return
    }
    settings = .working(change.value ? "Turning on…" : "Turning off…")
    do {
      let (_, receipt) = try await post(
        ComposerCommands.validatedSettings(change, requestID: ComposerCommands.newID()))
      let applied = try ComposerCommands.validatedRevision(receipt)
      if applied == base || revision != base {
        settings = .idle
      } else {
        settingsBase = base
        arm("settings", \.settings, "Saved, but the chat has not refreshed yet. Check status.")
      }
    } catch {
      let failure = ComposerCommands.failure(error)
      // No revision CAS guards validated settings: an unknown outcome blocks until the chat refreshes.
      settings =
        failure.definite
        ? .failed(failure.message)
        : .uncertain("Could not confirm the approval change. Check status before changing it again.")
    }
  }

  // MARK: Tool decisions (`tool_decisions`)

  func decideTools(_ pauses: [ComposerToolPause], accepted: Bool) async {
    let ids = Set(pauses.map(\.toolCallID))
    guard !tools.blocked, !ids.isEmpty, ids == pendingTools,
      shownTools == nil || pauses == shownTools, activeStore?.authoritative != false else { return }
    let id = ComposerCommands.newID()
    awaitedTools = ids
    let body = ComposerCommands.toolDecisions(pauses, accepted: accepted, requestID: id)
    await decide(body, key: "tools", phase: \.tools, progress: accepted ? "Confirming…" : "Stopping…")
  }

  // MARK: Python approvals (`python_approval_decision`)

  /// Accepts only a decision the request offers, for the request currently shown and unchanged.
  func decidePython(_ request: ComposerPythonApproval, decision: PythonDecision) async {
    guard request.allows(decision), !python.blocked, pendingPython.contains(request.requestID),
      shownPython == request
    else { return }
    guard activeStore?.authoritative != false else { return }
    awaitedPython = request.requestID
    let body = ComposerCommands.pythonDecision(
      request.requestID, decision: decision, clientRequestID: ComposerCommands.newID())
    await decide(body, key: "python", phase: \.python, progress: decision.progress)
  }

  // MARK: Questions (`answer_questions`, protocol v1)

  func answer(_ set: ComposerQuestionSet, _ chosen: [String: ComposerAnswer]) async {
    guard !answers.blocked, pendingSets.contains(set.id), shownSet == nil || shownSet == set,
      activeStore?.authoritative != false else { return }
    guard let payload = ComposerState.answers(for: set, chosen) else {
      answers = .failed("Answer every yes/no and single-choice question first.")
      return
    }
    awaitedSet = set.id
    let body = ComposerCommands.answers(set, answers: payload, requestID: ComposerCommands.newID())
    await decide(body, key: "answers", phase: \.answers, progress: "Sending answers…")
  }

  private func decide(
    _ body: JSON, key: String, phase: ReferenceWritableKeyPath<ComposerController, ComposerPhase>, progress: String
  ) async {
    guard let id = body["client_request_id"].string else { return }
    attempts[key] = id
    self[keyPath: phase] = .working(progress)
    do {
      _ = try await post(body)
      guard attempts[key] == id else { return }
      arm(key, phase, Self.unconfirmed)
    } catch {
      guard attempts[key] == id else { return }
      let failure = ComposerCommands.failure(error)
      if failure.definite {
        finish(phase, key: key)
        self[keyPath: phase] = .failed(key == "python" ? "The engine refused this decision: \(failure.message)" : failure.message)
      } else {
        self[keyPath: phase] = .uncertain(Self.unconfirmed)
      }
    }
  }

  func checkStatus(_ key: String) {
    switch key {
    case "send" where submission != nil && !sending:
      canRetrySend = false
    case "tools" where !tools.working && awaitedTools != nil: arm(key, \.tools, Self.unconfirmed)
    case "python" where !python.working && awaitedPython != nil: arm(key, \.python, Self.unconfirmed)
    case "answers" where !answers.working && awaitedSet != nil: arm(key, \.answers, Self.unconfirmed)
    default: return
    }
    checking.insert(key)
  }

  func watchCatalog(_ bus: EventBus) async {
    do {
      for try await event in bus.events("catalog.caps") { apply(topic: "catalog.caps", event: event) }
    } catch is CancellationError {
    } catch {
      caps = nil
      catalogIssue = error.localizedDescription
    }
  }

  func apply(topic: String, event: BusEvent) {
    guard topic == "catalog.caps" else { return }
    switch event.type {
    case "snapshot", "delta":
      guard let value = ComposerCatalog.section(event.payload, named: "caps") else { return }
      caps = value == .null ? nil : ComposerCatalog.caps(value)
      catalogIssue = value != .null && caps == nil ? "Model capabilities are unavailable." : nil
    case "reset":
      caps = nil
      catalogIssue = nil
    case "unavailable":
      caps = nil
      catalogIssue = event.payload["message"].string ?? "Model capabilities are unavailable."
    default: break
    }
  }

  // MARK: Helpers

  private func arm(_ key: String, _ phase: ReferenceWritableKeyPath<ComposerController, ComposerPhase>, _ note: String) {
    self[keyPath: phase] = .working("Waiting for confirmation…")
    deadlines[key]?.cancel()
    let timeout = timeout
    deadlines[key] = Task { [weak self] in
      try? await Task.sleep(for: timeout)
      guard !Task.isCancelled, let self, self[keyPath: phase].working else { return }
      self[keyPath: phase] = .uncertain(note)
    }
  }

  private func finish(_ phase: ReferenceWritableKeyPath<ComposerController, ComposerPhase>, key: String) {
    deadlines[key]?.cancel()
    deadlines[key] = nil
    attempts[key] = nil
    checking.remove(key)
    switch key {
    case "settings": settingsBase = nil
    case "tools": awaitedTools = nil
    case "python": awaitedPython = nil
    default: awaitedSet = nil
    }
    self[keyPath: phase] = .idle
  }
}
