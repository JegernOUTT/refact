import Foundation

/// What the store must do after a frame was reduced.
enum ChatEffect: Equatable {
  case none
  /// Ask the bus for a fresh `chat.thread` snapshot (gap, invalid frame or history resync).
  case refresh
  /// The engine does not hold the chat: open it, then refresh.
  case open
}

/// Pure chat reducer mirroring web `useAllChatsSubscription` sequencing and the
/// `applyChatEvent` reducer. Messages are kept normalized from `historyStart`.
struct ChatState {
  private enum SettingsBaseline { case none, complete, reasoningUnknown }

  static let pythonCallLimit = 200
  static let pythonDisplayLimit = 12
  static let commandAckLimit = 64
  private static let busyStates: Set<String> = ["generating", "executing_tools", "waiting_ide"]
  private static let settledStates: Set<String> = [
    "idle", "completed", "error", "waiting_user_input", "interrupted",
  ]
  private static let compressionPhases: Set<String> = [
    "checking", "running", "applied", "skipped", "failed",
  ]

  let chatID: String
  var nowMs: () -> Double = { Date().timeIntervalSince1970 * 1000 }

  private struct Projection {
    var rows: [JSON]
    var tailChanged = false
  }
  private var projection: Projection?

  private struct UsageCache {
    var prefix: JSON?
    var total: JSON?
  }
  private var cachedUsage = UsageCache()

  private(set) var messages: [JSON] = [] {
    didSet {
      projection = nil
      cachedUsage = UsageCache()
    }
  }
  private(set) var historyStart = 0 { didSet { projection = nil } }
  private(set) var historyRevision: String?
  private(set) var usageBefore: JSON = .null { didSet { cachedUsage = UsageCache() } }
  private(set) var thread: JSON = .null
  private(set) var goal: JSON = .null
  private(set) var settingsRevision: String?
  private var settingsBaseline = SettingsBaseline.none
  private(set) var pendingQuestions: [JSON] = []
  private(set) var sessionState = "idle"
  private(set) var paused = false { didSet { projection = nil } }
  private(set) var pauseReasons: [JSON] = [] { didSet { projection = nil } }
  private(set) var runtimeError: String?
  private(set) var queuedItems: [JSON] = []
  private(set) var queueSize = 0
  private(set) var streaming = false
  private(set) var waiting = false
  private(set) var streamingMessageID: String? { didSet { projection = nil } }
  private(set) var pythonRuns: [String: JSON] = [:] { didSet { projection = nil } }
  private(set) var pythonApprovals: [String: JSON] = [:] { didSet { projection = nil } }
  private(set) var backgroundAgents: [String: JSON] = [:]
  private var agentOrder: [String] = []
  /// Remaining runtime fields (recovery, compression, goal mirror, turn progress, …).
  private(set) var details: [String: JSON] = [:]
  private var commandAcks: [String: JSON] = [:]
  private var ackOrder: [String] = []
  private(set) var lastSeq: UInt64?
  private(set) var hasSnapshot = false
  private(set) var awaitingSnapshot = true
  private(set) var stale = false
  private(set) var connectionError: String?
  /// Changes whenever loaded rows lose authority (reset, new history window, failure).
  private(set) var epoch = 0
  private var refreshRequested = false
  private var historyResync = false
  private struct ArchivePage {
    let start: Int
    let before: Int
    let bytes: Int
  }
  private var archive: [ArchivePage] = []
  private(set) var releasedHistory = false
  private var openAttempted = false

  init(chatID: String) { self.chatID = chatID }

  var hasHistory: Bool { historyRevision != nil }
  var hasEarlier: Bool { hasSnapshot && hasHistory && historyStart > 0 }
  var busy: Bool { streaming || waiting }

  // MARK: - Frames

  mutating func receive(_ frame: ChatFrame) -> ChatEffect {
    switch frame.type {
    case "snapshot":
      guard let envelope = ChatWire.decode(frame.payload, chatID: chatID, snapshot: true) else {
        if refreshRequested {
          awaitingSnapshot = true
          connectionError = ChatIssue.invalidSnapshot.message
          return .none
        }
        return resync()
      }
      applySnapshot(envelope)
      return .none
    case "delta":
      guard hasSnapshot, !awaitingSnapshot, let last = lastSeq else { return .none }
      guard let envelope = ChatWire.decode(frame.payload, chatID: chatID, snapshot: false) else {
        return resync()
      }
      if envelope.seq <= last { return .none }
      if envelope.seq != last &+ 1 { return resync() }
      lastSeq = envelope.seq
      return apply(envelope)
    case "refreshing":
      awaitingSnapshot = true
      stale = hasSnapshot
      return .none
    case "reset":
      clear()
      openAttempted = false
      return .none
    case "unavailable":
      let code = frame.payload["code"].string ?? "unavailable"
      clear()
      if code == "not_found", !openAttempted {
        openAttempted = true
        return .open
      }
      let message = frame.payload["message"].string?.trimmingCharacters(in: .whitespacesAndNewlines)
      connectionError =
        message.flatMap { $0.isEmpty ? nil : $0 } ?? "Chat stream unavailable (\(code))."
      return .none
    default:
      return .none
    }
  }

  /// Stops trusting deltas until the next snapshot; asks once for it.
  mutating func resync() -> ChatEffect {
    awaitingSnapshot = true
    stale = hasSnapshot
    if refreshRequested { return .none }
    refreshRequested = true
    return .refresh
  }

  /// The subscription (re)starts: keep rows visible but wait for an authoritative snapshot.
  mutating func detach() {
    openAttempted = false
    awaitingSnapshot = true
    stale = hasSnapshot
    refreshRequested = false
  }

  /// A terminal stream error: drop local authority and show why.
  mutating func fail(_ message: String) {
    clear()
    connectionError = message
  }

  mutating func openFailed(_ message: String) {
    connectionError = message
  }

  private mutating func clear() {
    var next = ChatState(chatID: chatID)
    next.nowMs = nowMs
    next.openAttempted = openAttempted
    next.epoch = epoch + 1
    self = next
  }

  /// Wire-byte accounting uses the original rows, including any encoded diff content.
  /// The store prepares these values away from the main actor before committing a page.
  struct PreparedPage: Sendable {
    let start: Int
    let messages: [JSON]
    let usageBefore: JSON
    let bytes: Int
    let usageThroughPage: JSON

    init(_ page: ChatWire.Page) {
      start = page.start
      bytes = (try? JSONEncoder().encode(page.messages).count) ?? Int.max
      messages = page.messages.map(ChatWire.normalizeMessage)
      usageBefore = page.usageBefore
      usageThroughPage = ChatState.usage(before: page.usageBefore, in: messages[...])
    }
  }

  /// Prepends a validated older page (web `prependChatHistory`).
  @discardableResult
  mutating func prepend(_ page: ChatWire.Page, before: Int, revision: String) -> Bool {
    prepend(PreparedPage(page), before: before, revision: revision)
  }

  @discardableResult
  mutating func prepend(_ page: PreparedPage, before: Int, revision: String) -> Bool {
    guard hasSnapshot, historyRevision == revision, historyStart == before,
      page.start >= 0, before - page.start == page.messages.count
    else { return false }
    archive.append(ArchivePage(start: page.start, before: before, bytes: page.bytes))
    // Prepending preserves the absolute indices and live decorations of the loaded suffix.
    // Carry a coalesced tail's dirty bit forward so it still gets refreshed at publish time.
    let suffix = projection
    let usage = cachedUsage
    let sameUsage = !messages.isEmpty && page.usageThroughPage == ChatWire.mergeUsages([usageBefore])
    messages = page.messages + messages
    historyStart = page.start
    usageBefore = page.usageBefore
    if let suffix {
      let prefix = project(messages.prefix(page.messages.count))
      projection = Projection(rows: prefix + suffix.rows, tailChanged: suffix.tailChanged)
    }
    if sameUsage { cachedUsage = usage }
    return true
  }

  mutating func releaseOlderPages(
    rowHeads: ([JSON]) -> [Int], returnRows: Int = 384, returnBytes: Int = 24 * 1024 * 1024
  ) -> Bool {
    guard hasHistory, !awaitingSnapshot, !archive.isEmpty,
      messages.count > returnRows || archive.reduce(0.0, { $0 + Double($1.bytes) }) > Double(returnBytes)
    else { return false }
    let heads = rowHeads(projectedMessages())
    guard heads.count > 36 else { return false }
    let protected = min(heads.suffix(36).min() ?? 0, messages.count - 32)
    let window = heads.suffix(returnRows).min() ?? 0
    var remaining = returnBytes
    var cut = 0
    for page in archive {
      let end = page.before - historyStart
      guard end <= protected else { continue }
      if end <= window || page.bytes > remaining {
        cut = end
        break
      }
      remaining -= page.bytes
    }
    guard cut > 0 else { return false }
    let prefix = messages.prefix(cut)
    usageBefore = ChatWire.mergeUsages(
      [usageBefore] + prefix.filter { $0["role"].string == "assistant" }.map { $0["usage"] })
    messages = Array(messages.dropFirst(cut))
    releasedHistory = true
    historyStart += cut
    archive.removeAll { $0.start < historyStart }
    return true
  }

  /// True when the absolute index still holds a positional placeholder row.
  func isPlaceholder(at index: Int) -> Bool {
    let local = index - historyStart
    guard messages.indices.contains(local) else { return false }
    return messages[local]["deferred_history_row"] == .bool(true)
  }

  // MARK: - Snapshot

  private mutating func applySnapshot(_ env: ChatEnvelope) {
    let incoming = env["messages"].array.map(ChatWire.normalizeMessage)
    let cursor = ChatWire.object(env.fields["history"])
    let revision = cursor.flatMap { ChatWire.nonEmpty($0["revision"]) }
    var start = cursor.flatMap { ChatWire.count($0["start"]) } ?? 0
    var usage = cursor?["usage_before"] ?? .null
    var rows = incoming
    archive.removeAll { $0.before > start }
    if let revision, hasSnapshot, !historyResync, historyRevision == revision, historyStart < start {
      let prefix = start - historyStart
      if prefix <= messages.count {
        rows = Array(messages[..<prefix]) + incoming
        start = historyStart
        usage = usageBefore
      }
    }
    if revision == nil { start = 0 }
    if !(hasSnapshot && revision != nil && revision == historyRevision && start == historyStart) {
      epoch += 1
      archive.removeAll()
      releasedHistory = false
    }
    messages = rows
    historyStart = start
    historyRevision = revision
    usageBefore = revision == nil ? .null : usage

    thread = env["thread"]
    let trusted = ChatWire.isAuthoritativeSettingsThread(thread, chatID: chatID)
    let revisionText =
      ChatWire.isSettingsRevision(env.fields["settings_revision"])
      ? env["settings_revision"].string : nil
    settingsRevision = trusted ? revisionText : nil
    settingsBaseline = trusted && revisionText != nil ? .complete : .none
    pendingQuestions = env["pending_questions"].array
    goal = env["goal"]

    let runtime = env["runtime"].object
    sessionState = runtime["state"]?.string ?? "idle"
    streaming = sessionState == "generating"
    waiting = Self.busyStates.contains(sessionState)
    paused = runtime["paused"]?.bool ?? false
    pauseReasons = runtime["pause_reasons"]?.array ?? []
    runtimeError = runtime["error"]?.string
    queuedItems = runtime["queued_items"]?.array ?? []
    queueSize = ChatWire.count(runtime["queue_size"]) ?? queuedItems.count
    pythonRuns = [:]
    for run in runtime["python_runs"]?.array ?? [] {
      guard let id = run["tool_call_id"].string else { continue }
      var live: [String: JSON] = [
        "run_id": run["run_id"], "status": run["status"],
        "background": .bool(run["status"].string == "background"),
        "started_at_ms": run["started_at_ms"],
        "calls": .array(Array(run["calls"].array.suffix(Self.pythonCallLimit))),
        "stdout": .string(ChatWire.stdoutTail(run["stdout_tail"].string ?? "")),
      ]
      let displays = run["displays"].array
      if !displays.isEmpty { live["displays"] = .array(Array(displays.prefix(Self.pythonDisplayLimit))) }
      pythonRuns[id] = .object(live)
    }
    pythonApprovals = [:]
    for request in runtime["python_approvals"]?.array ?? [] {
      if let id = request["request_id"].string { pythonApprovals[id] = request }
    }

    let engineInstance = env.fields["engine_instance_id"] ?? details["engine_instance_id"]
    details = [:]
    if let engineInstance { details["engine_instance_id"] = engineInstance }
    details["recovery"] = runtime["recovery"] ?? .null
    if let codeMode = runtime["code_mode"] { details["code_mode"] = codeMode }
    details["waiting_interruptible"] = .bool(runtime["waiting_interruptible"] == .bool(true))
    details["interruption"] = runtime["interruption"] ?? .null
    details["is_compressing"] = .bool(runtime["is_compressing"]?.bool ?? false)
    setCompression(phase: runtime["compression_phase"], reason: runtime["compression_reason"])
    for key in [
      "goal_active", "goal_status", "goal_turns_used", "goal_tokens_used",
      "goal_no_progress_turns",
    ] {
      if let value = runtime[key] { details[key] = value }
    }
    if let progress = env.fields["turn_progress"] { details["turn_progress"] = progress }
    details["context_rebuild_reason"] = env["context_rebuild_reason"]
    if let browser = env.fields["browser"] { details["browser"] = browser }
    if let submissions = env.fields["submissions"] { details["submissions"] = submissions }

    for agent in env.rosterValid ? env["background_agents"].array : [] {
      mergeAgent(agent)
    }
    streamingMessageID = nil
    if streaming, let last = messages.last, last["role"].string == "assistant",
      last["finish_reason"] == .null, let id = last["message_id"].string, !id.isEmpty
    {
      streamingMessageID = id
    }
    applyGoalMirror(runtime)

    lastSeq = env.seq
    hasSnapshot = true
    awaitingSnapshot = false
    stale = false
    refreshRequested = false
    historyResync = false
    openAttempted = false
    connectionError = nil
  }

  // MARK: - Deltas

  private mutating func apply(_ env: ChatEnvelope) -> ChatEffect {
    switch env.type {
    case "python_run_update":
      applyPython(env)
    case "python_approval_requested":
      if let id = env["request"]["request_id"].string { pythonApprovals[id] = env["request"] }
    case "python_approval_resolved":
      if let id = env["request_id"].string { pythonApprovals.removeValue(forKey: id) }
    case "snapshot":
      applySnapshot(env)
    case "turn_progress_updated":
      details["turn_progress"] = env["turn_progress"]
    case "background_agent_updated":
      if env.rosterValid { mergeAgent(env["agent"]) }
    case "thread_updated":
      applyThreadUpdate(env)
    case "message_added":
      applyMessageAdded(env)
    case "message_updated":
      return applyMessageUpdated(env)
    case "message_removed":
      return applyMessageRemoved(env)
    case "messages_truncated":
      applyTruncation(env)
    case "stream_started":
      guard let id = env["message_id"].string else { break }
      streaming = true
      waiting = true
      sessionState = "generating"
      if index(of: id) == nil {
        messages.append(
          .object(["role": .string("assistant"), "content": .string(""), "message_id": .string(id)]))
      }
      streamingMessageID = id
    case "stream_delta":
      guard let id = env["message_id"].string else { break }
      if let i = index(of: id) {
        applyStreamDelta(env["ops"].array, at: i)
      } else if streamingMessageID == nil || streamingMessageID == id {
        // The engine leaves an empty draft out of snapshots; adopt it like stream_started.
        let draft: JSON = .object([
          "role": .string("assistant"), "content": .string(""), "message_id": .string(id),
        ])
        messages.append(ChatWire.applyDeltaOps(draft, env["ops"].array))
        streamingMessageID = id
        streaming = true
        waiting = true
        sessionState = "generating"
      }
    case "stream_finished":
      streaming = false
      let reason = env["finish_reason"].string
      if let reason, ["stop", "length", "abort", "error"].contains(reason) {
        waiting = false
        sessionState = "idle"
      } else {
        waiting = true
        sessionState = "executing_tools"
      }
      if let id = env["message_id"].string, let i = index(of: id),
        messages[i]["role"].string == "assistant"
      {
        if let reason, messages[i]["finish_reason"] == .null {
          messages[i]["finish_reason"] = .string(reason)
        }
      }
      if streamingMessageID == env["message_id"].string { streamingMessageID = nil }
    case "pause_required":
      streaming = false
      waiting = false
      sessionState = "paused"
      paused = true
      pauseReasons = env["reasons"].array
      streamingMessageID = nil
    case "pause_cleared":
      paused = false
      pauseReasons = []
    case "subchat_update":
      applySubchat(env)
    case "ack":
      guard let id = env["client_request_id"].string else { break }
      if commandAcks[id] == nil { ackOrder.append(id) }
      commandAcks[id] = .object(["accepted": env["accepted"], "result": env["result"]])
      while ackOrder.count > Self.commandAckLimit {
        commandAcks.removeValue(forKey: ackOrder.removeFirst())
      }
    case "queue_updated":
      queuedItems = env["queued_items"].array
      queueSize = ChatWire.count(env.fields["queue_size"]) ?? queuedItems.count
    case "recovery_updated":
      details["recovery"] = env["recovery"]
    case "runtime_updated":
      applyRuntimeUpdate(env)
    case "browser_context_oversize":
      streamingMessageID = nil
      streaming = false
      waiting = false
    default:
      break
    }
    return .none
  }

  private mutating func applyStreamDelta(_ ops: [JSON], at index: Int) {
    let updated = ChatWire.applyDeltaOps(messages[index], ops)
    guard index == messages.count - 1 else {
      messages[index] = updated
      return
    }
    // Only the last message changed. Preserve the prefix across coalesced deltas;
    // decorate the new tail once, when the store publishes.
    var previous = projection
    previous?.tailChanged = true
    var usage = cachedUsage
    if messages[index]["usage"] != updated["usage"] { usage.total = nil }
    messages[index] = updated
    projection = previous
    cachedUsage = usage
  }

  private func index(of messageID: String) -> Int? {
    messages.lastIndex { $0["message_id"].string == messageID }
  }

  private func absoluteIndex(_ env: ChatEnvelope) -> Int? {
    ChatWire.count(env.fields["index"])
  }

  private mutating func updateRevision(_ env: ChatEnvelope) {
    if hasHistory, let revision = ChatWire.nonEmpty(env.fields["history_revision"]) {
      historyRevision = revision
      details["context_rebuild_reason"] = env["context_rebuild_reason"]
    }
  }

  private mutating func applyMessageAdded(_ env: ChatEnvelope) {
    updateRevision(env)
    let message = ChatWire.normalizeMessage(env["message"])
    if let id = message["message_id"].string, !id.isEmpty, let i = index(of: id) {
      let existing = messages[i]
      if existing["role"].string == "assistant", message["role"].string == "assistant",
        case .object(var merged) = message
      {
        for key in [
          "tool_calls", "server_executed_tools", "server_content_blocks", "reasoning_content",
          "thinking_blocks", "citations", "usage", "extra", "finish_reason",
        ] where (merged[key] ?? .null) == .null {
          if let old = existing.object[key], old != .null { merged[key] = old }
        }
        messages[i] = .object(merged)
      } else {
        messages[i] = message
      }
      return
    }
    let index = absoluteIndex(env) ?? (historyStart + messages.count)
    if let newest = archive.first, index < newest.before { archive.removeAll() }
    if hasHistory, index < historyStart {
      historyStart += 1
      return
    }
    let local = max(0, min(index - historyStart, messages.count))
    messages.insert(message, at: local)
    prunePythonRuns()
  }

  private func mutationIndex(_ env: ChatEnvelope) -> Int? {
    if let id = env["message_id"].string, let i = index(of: id) { return i }
    guard hasHistory, let absolute = absoluteIndex(env) else { return nil }
    return isPlaceholder(at: absolute) ? absolute - historyStart : nil
  }

  private mutating func applyMessageUpdated(_ env: ChatEnvelope) -> ChatEffect {
    updateRevision(env)
    let updated = ChatWire.normalizeMessage(env["message"])
    if let i = mutationIndex(env) {
      messages[i] = updated
      prunePythonRuns()
    } else if usageBefore != .null, let absolute = absoluteIndex(env), absolute < historyStart,
      updated["role"].string == "assistant"
    {
      historyResync = true
      return resync()
    }
    return .none
  }

  private mutating func applyMessageRemoved(_ env: ChatEnvelope) -> ChatEffect {
    updateRevision(env)
    if let i = mutationIndex(env) {
      if let newest = archive.first, historyStart + i < newest.before { archive.removeAll() }
      messages.remove(at: i)
    } else if hasHistory, let absolute = absoluteIndex(env), absolute < historyStart {
      archive.removeAll()
      historyStart -= 1
      // The removed row is not loaded, so only a checkpoint can correct usage_before.
      if usageBefore != .null {
        historyResync = true
        return resync()
      }
    }
    return .none
  }

  private mutating func applyTruncation(_ env: ChatEnvelope) {
    updateRevision(env)
    let from = ChatWire.count(env.fields["from_index"]) ?? (historyStart + messages.count)
    if let newest = archive.first, from < newest.before { archive.removeAll() }
    let start = historyStart
    if hasHistory, from < start {
      historyStart = max(0, from)
      usageBefore = env["usage_before"]
    }
    let local = max(0, min(from - start, messages.count))
    for message in messages[local...] {
      for call in message["tool_calls"].array {
        if let id = call["id"].string { pythonRuns.removeValue(forKey: id) }
      }
      if message["role"].string == "tool", let id = message["tool_call_id"].string {
        pythonRuns.removeValue(forKey: id)
      }
    }
    messages.removeSubrange(local...)
    if let id = streamingMessageID, index(of: id) == nil { streamingMessageID = nil }
    prunePythonRuns(removeOrphans: true)
  }

  private mutating func applySubchat(_ env: ChatEnvelope) {
    guard let callID = env["tool_call_id"].string, let subchat = env["subchat_id"].string else {
      return
    }
    let files = env["attached_files"].array.compactMap(\.string)
    for i in messages.indices where messages[i]["role"].string == "assistant" {
      var calls = messages[i]["tool_calls"].array
      guard let j = calls.firstIndex(where: { $0["id"].string == callID }) else { continue }
      var call = calls[j]
      if subchat.isEmpty {
        call["subchat"] = .null
        call["subchat_log"] = .array([])
        call["attached_files"] = .array([])
      } else {
        call["subchat"] = .string(subchat)
        if !subchat.contains("/tool:") { call["subchat_log"] = .array([.string(subchat)]) }
      }
      if !files.isEmpty {
        var attached = call["attached_files"].array
        for file in files where !attached.contains(.string(file)) { attached.append(.string(file)) }
        call["attached_files"] = .array(attached)
      }
      calls[j] = call
      messages[i]["tool_calls"] = .array(calls)
      return
    }
  }

  private mutating func applyThreadUpdate(_ env: ChatEnvelope) {
    var params = env.fields
    for key in ["chat_id", "seq", "type"] { params.removeValue(forKey: key) }
    let reasoning = params["boost_reasoning"]
    let hasReasoningUpdate = reasoning == .null || ChatWire.bool(reasoning) != nil
    if reasoning != nil, !hasReasoningUpdate {
      settingsRevision = nil
      if settingsBaseline == .complete { settingsBaseline = .reasoningUnknown }
    } else if ChatWire.isSettingsRevision(params["settings_revision"]),
      settingsBaseline == .complete || (settingsBaseline == .reasoningUnknown && hasReasoningUpdate)
    {
      settingsBaseline = .complete
      settingsRevision = params["settings_revision"]?.string
    }
    params.removeValue(forKey: "settings_revision")
    guard case .object(var fields) = thread else { return }
    for (key, value) in params {
      switch key {
      case "mode": continue
      case "model":
        if value.string != nil { fields[key] = value }
      case "tool_use":
        if ChatWire.isToolUse(value) { fields[key] = value }
      case "boost_reasoning":
        if hasReasoningUpdate { fields[key] = value }
      case "task_meta":
        if value != .null { fields[key] = value }
      case "worktree", "recovery_policy":
        if value == .null || ChatWire.object(value) != nil { fields[key] = value }
      case "include_project_info", "auto_approve_editing_tools", "auto_approve_dangerous_commands":
        if value.bool != nil { fields[key] = value }
      default:
        fields[key] = value
      }
    }
    thread = .object(fields)
  }

  private mutating func applyRuntimeUpdate(_ env: ChatEnvelope) {
    let state = env["state"].string ?? sessionState
    sessionState = state
    details["waiting_interruptible"] = .bool(env["waiting_interruptible"] == .bool(true))
    details["interruption"] = env["interruption"]
    if let codeMode = env.fields["code_mode"] { details["code_mode"] = codeMode }
    switch state {
    case "idle", "completed", "waiting_user_input", "interrupted", "error", "paused":
      streaming = false
      waiting = false
    case "generating":
      streaming = true
      waiting = true
    case "executing_tools", "waiting_ide":
      streaming = false
      waiting = true
    default:
      break
    }
    if state != "generating" { streamingMessageID = nil }
    if let error = env["error"].string, !error.isEmpty, state != "generating",
      state != "executing_tools"
    {
      runtimeError = error
    } else if state != "error" {
      runtimeError = nil
    }
    if let compressing = env["is_compressing"].bool {
      details["is_compressing"] = .bool(compressing)
    } else if Self.settledStates.contains(state) {
      details["is_compressing"] = .bool(false)
    }
    if let phase = env["compression_phase"].string, Self.compressionPhases.contains(phase) {
      setCompression(phase: env["compression_phase"], reason: env["compression_reason"])
    } else if Self.settledStates.contains(state) {
      setCompression(phase: nil, reason: nil)
    }
    if case .object(let projection) = env["goal_projection"] {
      goal = projection["goal"] ?? .null
    }
    for key in [
      "goal_active", "goal_status", "goal_turns_used", "goal_tokens_used",
      "goal_no_progress_turns",
    ] {
      if let value = env.fields[key] { details[key] = value }
    }
    applyGoalMirror(env.fields)
  }

  private mutating func setCompression(phase: JSON?, reason: JSON?) {
    if let phase = phase?.string, Self.compressionPhases.contains(phase) {
      details["compression_phase"] = .string(phase)
      details["compression_reason"] = reason?.string.map { .string($0) } ?? .null
    } else {
      details["compression_phase"] = .null
      details["compression_reason"] = .null
    }
  }

  private mutating func applyGoalMirror(_ runtime: [String: JSON]) {
    guard case .object = goal else { return }
    if let active = runtime["goal_active"]?.bool { goal["active"] = .bool(active) }
    if let status = runtime["goal_status"], status != .null { goal["status"] = status }
    for (source, target) in [
      ("goal_turns_used", "turns_used"), ("goal_tokens_used", "tokens_used"),
      ("goal_no_progress_turns", "no_progress_turns"),
    ] {
      if let value = runtime[source], value.double != nil { goal["progress"][target] = value }
    }
  }

  private mutating func mergeAgent(_ agent: JSON) {
    guard let id = agent["agent_id"].string else { return }
    guard ChatWire.shouldReplaceAgent(backgroundAgents[id], with: agent) else { return }
    if backgroundAgents[id] == nil { agentOrder.append(id) }
    backgroundAgents[id] = agent
  }

  // MARK: - Python

  private mutating func applyPython(_ env: ChatEnvelope) {
    guard let callID = env["tool_call_id"].string, let runID = env["run_id"].string else { return }
    let update = env["update"]
    var run = pythonRuns[callID] ?? .null
    if run["run_id"].string != runID {
      run = .object([
        "run_id": .string(runID), "status": .string("running"), "background": .bool(false),
        "started_at_ms": .number(nowMs().rounded()), "calls": .array([]), "stdout": .string(""),
      ])
    }
    switch update["kind"].string {
    case "started":
      let background = update["background"].bool ?? false
      run["background"] = .bool(background)
      run["status"] = .string(background ? "background" : "running")
    case "call_started", "call_finished":
      let record = update["record"]
      var calls = run["calls"].array
      if let i = calls.firstIndex(where: { $0["call_id"] == record["call_id"] }) {
        if update["kind"].string == "call_finished" || calls[i]["status"].string == "running" {
          calls[i] = record
        }
      } else {
        calls.append(record)
      }
      run["calls"] = .array(Array(calls.suffix(Self.pythonCallLimit)))
    case "stdout":
      run["stdout"] = .string(
        ChatWire.stdoutTail((run["stdout"].string ?? "") + (update["text"].string ?? "")))
    case "detached":
      run["status"] = .string("background")
      run["background"] = .bool(true)
    case "display":
      let display = update["display"]
      var displays = run["displays"].array
      if !displays.contains(where: { $0["index"] == display["index"] }) {
        displays.append(display)
        displays.sort { ($0["index"].double ?? 0) < ($1["index"].double ?? 0) }
        run["displays"] = .array(Array(displays.prefix(Self.pythonDisplayLimit)))
      }
    case "finished":
      run["status"] = .string("finished")
      run["finalStatus"] = update["status"]
    default:
      break
    }
    pythonRuns[callID] = run
    if update["kind"].string == "finished" { prunePythonRuns() }
  }

  /// Stored valid results replace transient state; truncation also drops orphaned finished runs.
  private mutating func prunePythonRuns(removeOrphans: Bool = false) {
    for (callID, run) in pythonRuns where run["status"].string == "finished" {
      let stored = messages.contains { message in
        message["role"].string == "tool" && message["tool_call_id"].string == callID
          && message["extra"]["python"]["run_id"].string == run["run_id"].string
      }
      if stored || removeOrphans { pythonRuns.removeValue(forKey: callID) }
    }
  }

  // MARK: - Projection

  /// Rows published to the transcript: absolute `_index`, stable `_id`, `_streaming` on the
  /// in-flight draft, and live run/approval state attached to matching tool calls.
  mutating func projectedMessages() -> [JSON] {
    if projection?.tailChanged == true {
      let index = messages.count - 1
      let tail = project(messages[index...])[0]
      projection?.rows[index] = tail
      projection?.tailChanged = false
    }
    if let projection { return projection.rows }
    let rows = project(messages[...])
    projection = Projection(rows: rows)
    return rows
  }

  private func project(_ slice: ArraySlice<JSON>) -> [JSON] {
    var approvals: [String: [JSON]] = [:]
    for request in sortedApprovals() {
      if let id = request["tool_call_id"].string { approvals[id, default: []].append(request) }
    }
    var reasons: [String: JSON] = [:]
    if paused {
      for reason in pauseReasons {
        if let id = reason["tool_call_id"].string, reasons[id] == nil { reasons[id] = reason }
      }
    }
    let decorateCalls = !(pythonRuns.isEmpty && approvals.isEmpty && reasons.isEmpty)
    return slice.indices.map { offset in
      let message = slice[offset]
      guard case .object(var row) = message else { return message }
      let absolute = historyStart + offset
      row["_index"] = .number(Double(absolute))
      let id = row["message_id"]?.string ?? ""
      row["_id"] = .string(id.isEmpty ? "@\(absolute)" : id)
      if let streamingMessageID, id == streamingMessageID { row["_streaming"] = .bool(true) }
      if decorateCalls, row["role"]?.string == "assistant", case .array(var calls)? = row["tool_calls"] {
        var changed = false
        for j in calls.indices {
          guard case .object(var call) = calls[j], let callID = call["id"]?.string else { continue }
          if let run = pythonRuns[callID] { call["live_python"] = run; changed = true }
          if let reason = reasons[callID] { call["pending_approval"] = reason; changed = true }
          if let requests = approvals[callID] { call["python_approvals"] = .array(requests); changed = true }
          calls[j] = .object(call)
        }
        if changed { row["tool_calls"] = .array(calls) }
      }
      return .object(row)
    }
  }

  func sortedApprovals() -> [JSON] {
    pythonApprovals.values.sorted {
      let a = $0["created_at_ms"].double ?? 0
      let b = $1["created_at_ms"].double ?? 0
      return a == b ? ($0["request_id"].string ?? "") < ($1["request_id"].string ?? "") : a < b
    }
  }

  /// Web `selectThreadTotalUsageById`: usage before the window plus every assistant turn.
  func totalUsage() -> JSON {
    Self.usage(before: usageBefore, in: messages[...])
  }

  private static func usage(before: JSON, in rows: ArraySlice<JSON>) -> JSON {
    var usages = [before]
    for row in rows where row["role"].string == "assistant" { usages.append(row["usage"]) }
    return ChatWire.mergeUsages(usages)
  }

  private mutating func publishedUsage() -> JSON {
    if let total = cachedUsage.total { return total }
    let prefix = cachedUsage.prefix ?? Self.usage(before: usageBefore, in: messages.dropLast())
    cachedUsage.prefix = prefix
    let total: JSON
    if let tail = messages.last, tail["role"].string == "assistant", case .object = tail["usage"] {
      // mergeUsages ignores non-finite inputs. An overflowing prefix must be folded in order.
      total = Self.overflowed(prefix) ? totalUsage() : ChatWire.mergeUsages([prefix, tail["usage"]])
    } else {
      total = prefix
    }
    cachedUsage.total = total
    return total
  }

  private static func overflowed(_ usage: JSON) -> Bool {
    switch usage {
    case .number(let value): return !value.isFinite
    case .object(let fields): return fields.values.contains(where: overflowed)
    default: return false
    }
  }

  mutating func runtimeJSON() -> JSON {
    var r = details
    r["state"] = .string(sessionState)
    r["paused"] = .bool(paused)
    r["error"] = runtimeError.map { .string($0) } ?? .null
    r["queue_size"] = .number(Double(queueSize))
    r["queued_items"] = .array(queuedItems)
    r["pause_reasons"] = .array(pauseReasons)
    r["python_runs"] = .object(pythonRuns)
    r["python_approvals"] = .array(sortedApprovals())
    r["background_agents"] = .array(agentOrder.compactMap { backgroundAgents[$0] })
    r["streaming"] = .bool(streaming)
    r["waiting"] = .bool(waiting)
    r["stale"] = .bool(stale)
    r["command_acks"] = .object(commandAcks)
    if let historyRevision {
      var history: [String: JSON] = [
        "start": .number(Double(historyStart)), "revision": .string(historyRevision),
      ]
      if usageBefore != .null { history["usage_before"] = usageBefore }
      r["history"] = .object(history)
    } else {
      r["history"] = .null
    }
    r["usage"] = publishedUsage()
    return .object(r)
  }
}

extension JSON {
  /// Treat a changed byte length as dirty before comparing potentially long Unicode drafts.
  static func sameChatTail(_ lhs: JSON?, _ rhs: JSON?) -> Bool {
    lhs?["content"].string?.utf8.count == rhs?["content"].string?.utf8.count
      && lhs?["reasoning_content"].string?.utf8.count == rhs?["reasoning_content"].string?.utf8.count
      && lhs == rhs
  }
}
