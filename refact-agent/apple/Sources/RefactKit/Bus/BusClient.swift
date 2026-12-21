import Foundation

enum BusStatus: String, Sendable {
  case idle, connecting, connected, reconnecting, failed
}

/// A bus- or topic-level problem as reported by the client (`BusError` on the web).
struct BusIssue: Equatable, Sendable {
  var message: String
  var code: String? = nil
  var status: Int? = nil
}

/// Main-actor timers and deferred work; injectable so tests control time deterministically.
@MainActor protocol BusScheduler: AnyObject {
  /// Runs `work` after the current turn (the web client uses `queueMicrotask`).
  func soon(_ work: @escaping @MainActor () -> Void)
  func after(_ milliseconds: Int, _ work: @escaping @MainActor () -> Void) -> BusHandle
  /// Monotonic milliseconds.
  var now: Double { get }
}

@MainActor final class LiveBusScheduler: BusScheduler {
  private let origin = ContinuousClock.now

  func soon(_ work: @escaping @MainActor () -> Void) {
    Task { @MainActor in work() }
  }

  func after(_ milliseconds: Int, _ work: @escaping @MainActor () -> Void) -> BusHandle {
    let task = Task { @MainActor in
      try? await Task.sleep(for: .milliseconds(milliseconds))
      guard !Task.isCancelled else { return }
      work()
    }
    return BusHandle { task.cancel() }
  }

  var now: Double {
    let elapsed = ContinuousClock.now - origin
    return Double(elapsed.components.seconds) * 1000
      + Double(elapsed.components.attoseconds) / 1_000_000_000_000_000
  }
}

struct BusObserver {
  var status: @MainActor (BusStatus, BusIssue?) -> Void = { _, _ in }
  /// May throw a terminal `BusProtocolError` (for example a project mismatch).
  var hello: @MainActor (BusIdentity) throws -> Void = { _ in }
  var frame: @MainActor (String, BusDataFrame) -> Void = { _, _ in }
  var topicError: @MainActor (String, BusIssue) -> Void = { _, _ in }
  /// `nil` drops every projection (identity change or terminal failure).
  var invalidate: @MainActor (String?) -> Void = { _ in }
  var refreshing: @MainActor (String, String) -> Void = { _, _ in }
}

/// Insertion-ordered map with JavaScript `Map` semantics (updating keeps the position).
struct BusOrderedMap<Value> {
  private(set) var keys: [String] = []
  private var storage: [String: Value] = [:]

  var count: Int { keys.count }
  var isEmpty: Bool { keys.isEmpty }
  var entries: [(key: String, value: Value)] { keys.map { ($0, storage[$0]!) } }
  var values: [Value] { keys.map { storage[$0]! } }

  subscript(_ key: String) -> Value? { storage[key] }
  func contains(_ key: String) -> Bool { storage[key] != nil }

  mutating func set(_ key: String, _ value: Value) {
    if storage.updateValue(value, forKey: key) == nil { keys.append(key) }
  }

  @discardableResult mutating func remove(_ key: String) -> Value? {
    guard let value = storage.removeValue(forKey: key) else { return nil }
    keys.removeAll { $0 == key }
    return value
  }

  mutating func removeAll() {
    keys.removeAll()
    storage.removeAll()
  }
}

struct BusOrderedKeys {
  private var map = BusOrderedMap<Bool>()
  var elements: [String] { map.keys }
  var isEmpty: Bool { map.isEmpty }
  var first: String? { map.keys.first }
  func contains(_ key: String) -> Bool { map.contains(key) }
  mutating func insert(_ key: String) { map.set(key, true) }
  mutating func remove(_ key: String) { map.remove(key) }
  mutating func removeAll() { map.removeAll() }
}

@MainActor final class BusAttempt {
  var stream: Task<Void, Error>?
  var monitor: Task<Void, Never>?
  private var requests: [Int: BusHandle] = [:]
  private var nextRequest = 0

  private var finished = Set<Int>()

  func reserve() -> Int {
    nextRequest += 1
    return nextRequest
  }

  func store(_ token: Int, _ handle: BusHandle) {
    if finished.remove(token) == nil { requests[token] = handle }
  }

  func untrack(_ token: Int) {
    if requests.removeValue(forKey: token) == nil { finished.insert(token) }
  }

  func abort() {
    stream?.cancel()
    for handle in requests.values { handle.cancel() }
    requests.removeAll()
  }
}

/// Cancels a live connection when its owner is released without `stop()`.
final class BusLifetime: @unchecked Sendable {
  private let lock = NSLock()
  private var cancels: [Int: @Sendable () -> Void] = [:]
  private var next = 0

  func add(_ cancel: @escaping @Sendable () -> Void) -> Int {
    lock.lock()
    defer { lock.unlock() }
    next += 1
    cancels[next] = cancel
    return next
  }

  func remove(_ token: Int) {
    lock.lock()
    cancels[token] = nil
    lock.unlock()
  }

  func cancelAll() {
    lock.lock()
    let all = Array(cancels.values)
    cancels.removeAll()
    lock.unlock()
    for cancel in all { cancel() }
  }
}

private struct PendingControl {
  let request: ControlRequest
  var ids: BusOrderedMap<TopicKey>
  let freshAdds: [String]
  var openedWhileAdding: Set<String>
  let timeout: BusHandle
}

private struct SnapshotChunks {
  let cursor: BusCursor
  var buffer: Data
  let byteLength: Int
  var nextIndex: Int
  let count: Int
}

@MainActor private final class AckLane {
  var inFlight = 0
  var newest: FrameAck?
}

@MainActor private final class AckLanes {
  var lanes: [String: AckLane] = [:]
}

/// Whether a key keeps its cursor after it leaves the desired set (`cacheBusProjection`).
func cacheBusProjection(_ key: TopicKey) -> Bool {
  if key.topic == "history.list" {
    if case .project(_, _, _, let variant) = key.scope { return variant != nil }
    return false
  }
  return ![
    "chat.thread", "chat.collaboration", "chat.settings", "chat.submission", "chat.persistence", "agents.status",
    "tasks.list", "notifications", "buddy.state", "exec.process", "browser.frame",
  ].contains(key.topic)
}

/// One multiplexed event-bus session with per-key cursors, epochs, chunked snapshots,
/// gap recovery, control fencing, credit acks and reconnect. Port of `EventBusClient`.
@MainActor final class BusClient {
  static let frameCredits = 1
  static let maxFrameAcksInFlight = 4
  static let frameAckTimeoutMs = 5_000
  static let retainedCursorLimit = 256
  static let controlTimeoutMs = 10_000

  private let transport: BusTransport
  private let observer: BusObserver
  private let scheduler: BusScheduler
  private let random: () -> Double
  nonisolated let lifetime = BusLifetime()

  private var desired = BusOrderedMap<TopicKey>()
  private var blocked: [String: String] = [:]
  private var sourceErrors: [String: String] = [:]
  private var committed = BusOrderedMap<TopicKey>()
  private var cursors = BusOrderedMap<BusCursor>()
  private var chunks: [String: SnapshotChunks] = [:]
  private var deferred = BusOrderedKeys()
  private var ignoredChunks: [String: BusCursor] = [:]
  private var resetKeys = BusOrderedKeys()
  private var awaitingSnapshot = Set<String>()
  private var pending: PendingControl?
  private var fresh = BusOrderedKeys()
  private var remounts = BusOrderedMap<Int>()
  private var ackLanes = AckLanes()
  private var revision = 0
  private var nextRequest = 1
  private var helloGeneration = 0
  private var identity: BusIdentity?
  private var hello: BusHello?
  private var attempt: BusAttempt?
  private var attemptToken: Int?
  private var retry: BusHandle?
  private var deadline: BusHandle?
  private var healthyAfter: Double?
  private var failures = 0
  private(set) var running = false
  private var scheduled = false
  private var admitted = false

  init(
    transport: BusTransport, observer: BusObserver, scheduler: BusScheduler,
    random: @escaping () -> Double = { Double.random(in: 0..<1) }
  ) {
    self.transport = transport
    self.observer = observer
    self.scheduler = scheduler
    self.random = random
  }

  deinit { lifetime.cancelAll() }

  var connectionID: String? { hello?.connectionID }

  func start() {
    guard !running else { return }
    running = true
    connect()
  }

  func stop() {
    running = false
    cancelRetry()
    stopAttempt()
  }

  /// Reconnects immediately instead of waiting for the backoff (app became active).
  func notifyReady() {
    guard running, attempt == nil else { return }
    cancelRetry()
    connect()
  }

  private func cancelRetry() {
    retry?.cancel()
    retry = nil
  }

  func replace(_ keys: [TopicKey]) {
    var next = BusOrderedMap<TopicKey>()
    for key in keys { next.set(key.id, key) }
    for (id, key) in desired.entries where !next.contains(id) {
      resetKeys.remove(id)
      awaitingSnapshot.remove(id)
      chunks[id] = nil
      ignoredChunks[id] = nil
      deferred.remove(id)
      blocked[id] = nil
      sourceErrors[id] = nil
      if !cacheBusProjection(key) { cursors.remove(id) }
    }
    desired = next
    retryDeferred()
    schedule()
  }

  /// Drops the cursor so the next delivery for `id` is a fresh snapshot.
  func forget(_ id: String) {
    cursors.remove(id)
    if desired.contains(id) && (committed.contains(id) || pending?.ids.contains(id) == true) {
      fresh.insert(id)
    }
    schedule()
  }

  /// Forgets everything about a key whose last consumer left; a later re-add is fenced
  /// until a reset proves the server's stream for it restarted.
  func retire(_ id: String) {
    desired.remove(id)
    cursors.remove(id)
    chunks[id] = nil
    ignoredChunks[id] = nil
    deferred.remove(id)
    blocked[id] = nil
    sourceErrors[id] = nil
    resetKeys.remove(id)
    awaitingSnapshot.remove(id)
    fresh.remove(id)
    if committed.contains(id) || pending?.ids.contains(id) == true {
      remounts.set(id, nextRequest)
    }
  }

  /// Requests a fresh snapshot for a desired key without clearing a topic block.
  func resync(_ id: String, reason: String) {
    guard desired.contains(id), blocked[id] == nil else { return }
    requireSnapshot(id, reason: reason)
  }

  func canResetAfterOpen(_ key: TopicKey) -> Bool {
    let code = blocked[key.id]
    return running && (code == nil || code == "not_found")
  }

  func reset(_ key: TopicKey, afterOpen: Bool = false) {
    let id = key.id
    guard desired.contains(id) else { return }
    if afterOpen {
      guard canResetAfterOpen(key) else { return }
      if pending?.request.replace != nil && pending?.ids.contains(id) == true
        && !committed.contains(id)
      {
        pending?.openedWhileAdding.insert(id)
      }
    }
    blocked[id] = nil
    sourceErrors[id] = nil
    requireSnapshot(id, reason: "refresh")
  }

  // MARK: Connection

  private func connect() {
    guard running, attempt == nil else { return }
    let attempt = BusAttempt()
    self.attempt = attempt
    observer.status(identity != nil || failures > 0 ? .reconnecting : .connecting, nil)
    guard self.attempt === attempt else { return }
    armDeadline(attempt)
    let stream = transport.open { [weak self] frame in
      try self?.deliver(frame, attempt)
    }
    attempt.stream = stream
    let token = lifetime.add { stream.cancel() }
    attemptToken = token
    attempt.monitor = Task { [weak self] in
      let result = await stream.result
      guard let self else { return }
      self.lifetime.remove(token)
      switch result {
      case .success: self.failed(attempt, BusProtocolError(message: "Event bus disconnected"))
      case .failure(let error): self.failed(attempt, error)
      }
    }
  }

  private func deliver(_ frame: BusFrame, _ attempt: BusAttempt) throws {
    guard self.attempt === attempt else { return }
    armDeadline(attempt)
    try receive(frame)
  }

  private func armDeadline(_ attempt: BusAttempt) {
    deadline?.cancel()
    deadline = scheduler.after(BusLimits.heartbeatDeadlineMs) { [weak self] in
      self?.failed(attempt, BusProtocolError(message: "Event bus heartbeat deadline elapsed"))
    }
  }

  private func stopAttempt() {
    let current = attempt
    attempt = nil
    deadline?.cancel()
    deadline = nil
    clearConnection()
    if let token = attemptToken { lifetime.remove(token) }
    attemptToken = nil
    current?.abort()
  }

  private func clearConnection() {
    pending?.timeout.cancel()
    healthyAfter = nil
    for (id, key) in desired.entries where key.topic == "chat.thread" || key.topic == "chat.collaboration" {
      cursors.remove(id)
    }
    pending = nil
    hello = nil
    admitted = false
    revision = 0
    nextRequest = 1
    committed.removeAll()
    chunks.removeAll()
    ignoredChunks.removeAll()
    deferred.removeAll()
    resetKeys.removeAll()
    awaitingSnapshot.removeAll()
    blocked.removeAll()
    sourceErrors.removeAll()
    fresh.removeAll()
    remounts.removeAll()
    ackLanes = AckLanes()
  }

  private func failed(_ attempt: BusAttempt, _ error: Error) {
    guard attempt === self.attempt else { return }
    let transportError = error as? BusTransportError
    let status = transportError?.status
    let auth = status == 401 || (status == 403 && transportError?.phase == .open)
    let terminal =
      auth || (error as? BusProtocolError)?.terminal == true
      || (transportError?.phase == .open && [404, 406, 426].contains(status ?? 0))
    stopAttempt()
    if terminal {
      running = false
      cursors.removeAll()
      observer.invalidate(nil)
      observer.status(
        .failed,
        BusIssue(
          message: (error as? LocalizedError)?.errorDescription ?? "Event bus failed",
          code: auth ? "unauthorized" : "unsupported_protocol", status: status))
      return
    }
    let cap = min(30_000, 400 * (1 << min(failures, 8)))
    failures += 1
    let delay = Int((Double(cap) * (0.5 + random() * 0.5)).rounded(.down))
    retry = scheduler.after(delay) { [weak self] in
      self?.retry = nil
      self?.connect()
    }
    observer.status(.reconnecting, BusIssue(message: "Waiting to reconnect to event bus"))
  }

  // MARK: Frames

  private func receive(_ frame: BusFrame) throws {
    switch frame {
    case .hello(let payload):
      if hello?.connectionID == payload.connectionID { return }
      if hello != nil { helloGeneration += 1 }
      if admitted { observer.status(.reconnecting, nil) }
      clearConnection()
      let identityChanged = identity != payload.identity
      if identityChanged {
        cursors.removeAll()
        observer.invalidate(nil)
      }
      hello = payload
      identity = payload.identity
      try observer.hello(payload.identity)
      if !identityChanged {
        for (id, key) in desired.entries where key.topic == "chat.thread" || key.topic == "chat.collaboration"
          || BusTopics.isReviewProjection(key.topic) {
          requireSnapshot(id, reason: "reconnect")
        }
      }
      schedule()
      return
    case .closing(let code):
      guard let attempt else { return }
      if code == "unauthorized" || code == "revoked" {
        failed(attempt, BusTransportError(status: 403, phase: .open))
      } else {
        failed(attempt, BusProtocolError(message: "Event bus session closed"))
      }
      return
    default:
      break
    }
    guard let hello else { throw BusProtocolError(message: "Event bus did not start with hello") }
    switch frame {
    case .heartbeat:
      if let healthyAfter, scheduler.now >= healthyAfter {
        self.healthyAfter = nil
        failures = 0
      }
    case .subscriptionAck(let ack):
      try acknowledge(ack)
    case .topicError(let error):
      rejectTopic(error)
    case .data(let data):
      if data.type == .snapshot || data.type == .snapshotEnd { ackFrame(data, hello.connectionID) }
      if data.revision < revision { return }
      if data.revision > revision {
        throw BusProtocolError(message: "Event bus frame arrived before subscription acknowledgment")
      }
      let id = data.key.id
      guard committed.contains(id), desired.contains(id), blocked[id] == nil,
        !fresh.contains(id), !remounts.contains(id)
      else { return }
      accept(id, data)
    case .hello, .closing:
      break
    }
  }

  private func acknowledge(_ ack: BusAck) throws {
    guard let current = pending else {
      if ack.subscriptionRevision <= revision { return }
      throw BusProtocolError(message: "Unexpected event bus acknowledgment")
    }
    if ack.requestID < current.request.requestID && ack.subscriptionRevision <= revision { return }
    guard ack.requestID == current.request.requestID, ack.subscriptionRevision > revision else {
      throw BusProtocolError(message: "Event bus acknowledgment did not advance the subscription")
    }
    revision = ack.subscriptionRevision
    for id in committed.keys where !current.ids.contains(id) {
      chunks[id] = nil
      ignoredChunks[id] = nil
    }
    var resetIDs = Set<String>()
    for key in current.request.reset ?? [] {
      resetIDs.insert(key.id)
      chunks[key.id] = nil
      ignoredChunks[key.id] = nil
    }
    for id in current.freshAdds { resetKeys.remove(id) }
    for (id, earliest) in remounts.entries {
      if !current.ids.contains(id)
        || (current.request.requestID >= earliest
          && (resetIDs.contains(id) || (current.request.replace != nil && !committed.contains(id))))
      {
        remounts.remove(id)
      }
    }
    committed = current.ids
    current.timeout.cancel()
    pending = nil
    if !admitted {
      admitted = true
      if let hello, failures > 0 {
        healthyAfter = scheduler.now + Double(hello.heartbeatIntervalMs)
      }
      observer.status(.connected, nil)
    }
    schedule()
  }

  private func rejectTopic(_ error: BusTopicError) {
    let id = error.key.id
    let matchesPending = error.requestID != nil && pending?.request.requestID == error.requestID
    let remount = remounts[id]
    if !desired.contains(id)
      || (remount != nil && error.requestID != nil && error.requestID! < remount!)
    {
      if matchesPending { completeRejectedControl() }
      return
    }
    let current = blocked[id]
    if error.code == "not_found" && (current == "revoked" || current == "unauthorized") {
      if matchesPending { completeRejectedControl() }
      return
    }
    if matchesPending && error.code == "not_found" && pending?.openedWhileAdding.contains(id) == true {
      completeRejectedControl()
      return
    }
    let outOfBand = error.requestID == nil
    let transient = outOfBand && error.code == "unavailable"
    if outOfBand {
      if sourceErrors[id] == error.code { return }
      sourceErrors[id] = error.code
      if error.code == "revoked" {
        committed.remove(id)
        pending?.ids.remove(id)
      }
    }
    if !transient { blocked[id] = error.code } else { awaitingSnapshot.insert(id) }
    cursors.remove(id)
    chunks[id] = nil
    deferred.remove(id)
    ignoredChunks[id] = nil
    if !transient { awaitingSnapshot.remove(id) }
    resetKeys.remove(id)
    pending?.openedWhileAdding.remove(id)
    observer.invalidate(id)
    let status: Int? =
      error.code == "not_found" ? 404 : ["unauthorized", "revoked"].contains(error.code) ? 403 : nil
    observer.topicError(
      id,
      BusIssue(message: "Event bus topic unavailable (\(error.code))", code: error.code, status: status))
    if matchesPending { completeRejectedControl() } else { schedule() }
  }

  private func completeRejectedControl() {
    guard let current = pending else { return }
    current.timeout.cancel()
    for key in current.request.reset ?? [] {
      let id = key.id
      if desired.contains(id) && blocked[id] == nil && awaitingSnapshot.contains(id) {
        resetKeys.insert(id)
      }
    }
    pending = nil
    schedule()
  }

  private func schedule() {
    guard !scheduled, running else { return }
    scheduled = true
    scheduler.soon { [weak self] in
      guard let self else { return }
      self.scheduled = false
      guard let attempt = self.attempt else { return }
      do {
        try self.updateControl(attempt)
      } catch {
        self.failed(attempt, error)
      }
    }
  }

  private func updateControl(_ attempt: BusAttempt) throws {
    guard let hello, pending == nil else { return }
    for id in fresh.elements where desired.contains(id) && committed.contains(id) {
      requireSnapshot(id, reason: "late_join")
    }
    fresh.removeAll()
    var ids = BusOrderedMap<TopicKey>()
    for (id, key) in desired.entries where blocked[id] == nil { ids.set(id, key) }
    let replace = !admitted || ids.count != committed.count || ids.keys.contains { !committed.contains($0) }
    var resets: [String] = []
    if !replace {
      var seen = BusOrderedKeys()
      for id in resetKeys.elements + remounts.keys { seen.insert(id) }
      resets = seen.elements.filter { ids.contains($0) && committed.contains($0) }
    }
    let resetTopics = resets.compactMap { ids[$0] }
    let freshAdds = replace ? resetKeys.elements.filter { ids.contains($0) && !committed.contains($0) } : []
    if !replace && resets.isEmpty { return }
    var request = ControlRequest(connectionID: hello.connectionID, requestID: nextRequest)
    nextRequest += 1
    if replace {
      request.replace = ids.entries.map { id, key in
        BusInterest(
          key: key, cursor: committed.contains(id) ? nil : cursors[id],
          credits: transport.acknowledgesFrames && BusTopics.supportsCredits(key.topic)
            ? Self.frameCredits : nil)
      }
    }
    if !resetTopics.isEmpty { request.reset = resetTopics }
    for id in resets { resetKeys.remove(id) }
    let timeout = scheduler.after(Self.controlTimeoutMs) { [weak self] in
      self?.failed(attempt, BusProtocolError(message: "Event bus control deadline elapsed"))
    }
    pending = PendingControl(
      request: request, ids: ids, freshAdds: freshAdds, openedWhileAdding: [], timeout: timeout)
    let token = attempt.reserve()
    let handle = transport.control(request) { [weak self] error in
      attempt.untrack(token)
      guard let self, let error else { return }
      self.controlFailed(request, attempt, error)
    }
    attempt.store(token, handle)
  }

  private func controlFailed(_ request: ControlRequest, _ attempt: BusAttempt, _ error: Error) {
    guard self.attempt === attempt, hello?.connectionID == request.connectionID,
      pending?.request == request
    else { return }
    if let failure = error as? BusTransportError, [400, 403, 404, 422].contains(failure.status) {
      return
    }
    failed(attempt, error)
  }

  // MARK: Credits

  private func ackFrame(_ frame: BusDataFrame, _ connectionID: String) {
    guard transport.acknowledgesFrames, BusTopics.supportsCredits(frame.topic) else { return }
    let id = frame.key.id
    let lanes = ackLanes
    let lane = lanes.lanes[id] ?? AckLane()
    lanes.lanes[id] = lane
    let ack = FrameAck(connectionID: connectionID, key: frame.key, seq: frame.seq)
    if lane.inFlight >= Self.maxFrameAcksInFlight {
      lane.newest = ack
    } else {
      sendAck(lanes, id, lane, ack)
    }
  }

  private func sendAck(_ lanes: AckLanes, _ id: String, _ lane: AckLane, _ ack: FrameAck) {
    lane.inFlight += 1
    var settled = false
    var timer: BusHandle?
    let settle: @MainActor () -> Void = { [weak self] in
      guard !settled else { return }
      settled = true
      timer?.cancel()
      lane.inFlight -= 1
      let next = lane.newest
      lane.newest = nil
      if let next, let self, lanes === self.ackLanes {
        self.sendAck(lanes, id, lane, next)
      } else if lane.inFlight == 0 && lanes.lanes[id] === lane {
        lanes.lanes[id] = nil
      }
    }
    let handle = transport.ack(ack) { _ in settle() }
    timer = scheduler.after(Self.frameAckTimeoutMs) { handle.cancel() }
  }

  // MARK: Projection state

  private func retryDeferred() {
    guard chunks.isEmpty, let next = deferred.first else { return }
    deferred.remove(next)
    requireSnapshot(next, reason: "capacity")
  }

  private func requireSnapshot(_ id: String, reason: String) {
    chunks[id] = nil
    cursors.remove(id)
    if !awaitingSnapshot.contains(id) { observer.refreshing(id, reason) }
    awaitingSnapshot.insert(id)
    resetKeys.insert(id)
    schedule()
  }

  private func accepted(_ id: String, _ frame: BusDataFrame) {
    if frame.type != .unavailable {
      cursors.remove(id)
      cursors.set(id, frame.cursor)
      if cursors.count > Self.retainedCursorLimit,
        let oldest = cursors.keys.first(where: { !desired.contains($0) })
      {
        cursors.remove(oldest)
      }
    }
    if frame.type == .snapshot { sourceErrors[id] = nil }
    if frame.type == .snapshot || frame.type == .unavailable {
      deferred.remove(id)
      awaitingSnapshot.remove(id)
      resetKeys.remove(id)
    }
    observer.frame(id, frame)
    retryDeferred()
  }

  private func accept(_ id: String, _ frame: BusDataFrame) {
    if resetKeys.contains(id) || pending?.request.reset?.contains(where: { $0.id == id }) == true {
      return
    }
    switch frame.type {
    case .gap:
      requireSnapshot(id, reason: "gap")
      return
    case .unavailable:
      chunks[id] = nil
      cursors.remove(id)
      accepted(id, frame)
      return
    default:
      break
    }
    let last = cursors[id]
    if frame.type == .snapshot || frame.type == .snapshotBegin, !awaitingSnapshot.contains(id),
      let last, last.epoch == frame.epoch, frame.seq <= last.seq
    {
      if frame.type == .snapshotBegin { ignoredChunks[id] = frame.cursor }
      return
    }
    if frame.type == .snapshotBegin {
      ignoredChunks[id] = nil
      if let last, last.epoch != frame.epoch { observer.refreshing(id, "epoch") }
      let byteLength = frame.payload["byte_length"].int ?? 0
      let active = chunks.reduce(0) { $1.key == id ? $0 : $0 + $1.value.byteLength }
      if active + byteLength > BusLimits.maxSnapshotBytes {
        chunks[id] = nil
        deferred.insert(id)
        observer.refreshing(id, "capacity")
        return
      }
      deferred.remove(id)
      var buffer = Data()
      buffer.reserveCapacity(byteLength)
      chunks[id] = SnapshotChunks(
        cursor: frame.cursor, buffer: buffer, byteLength: byteLength, nextIndex: 0,
        count: frame.payload["chunk_count"].int ?? 0)
      return
    }
    if deferred.contains(id) {
      if frame.type == .snapshotEnd { retryDeferred() }
      return
    }
    if frame.type == .snapshotChunk || frame.type == .snapshotEnd {
      if let ignored = ignoredChunks[id], ignored == frame.cursor {
        if frame.type == .snapshotEnd { ignoredChunks[id] = nil }
        return
      }
      guard var chunk = chunks[id], chunk.cursor == frame.cursor else {
        requireSnapshot(id, reason: "chunk")
        return
      }
      if frame.type == .snapshotChunk {
        guard frame.payload["index"].int == chunk.nextIndex, chunk.nextIndex < chunk.count,
          let text = frame.payload["data"].string, let part = Data(base64Encoded: text),
          chunk.buffer.count + part.count <= chunk.byteLength
        else {
          requireSnapshot(id, reason: "chunk")
          return
        }
        chunk.buffer.append(part)
        chunk.nextIndex += 1
        chunks[id] = chunk
        return
      }
      chunks[id] = nil
      guard frame.payload["chunk_count"].int == chunk.count, chunk.nextIndex == chunk.count,
        chunk.buffer.count == chunk.byteLength,
        let payload = try? JSONDecoder().decode(JSON.self, from: chunk.buffer)
      else {
        requireSnapshot(id, reason: "chunk")
        return
      }
      accepted(id, frame.with(type: .snapshot, payload: payload))
      return
    }
    if frame.type == .snapshot {
      chunks[id] = nil
      accepted(id, frame)
      return
    }
    if awaitingSnapshot.contains(id) { return }
    guard !chunks.keys.contains(id), let cursor = cursors[id], frame.epoch == cursor.epoch,
      frame.seq <= cursor.seq || frame.seq - cursor.seq <= 1
    else {
      requireSnapshot(id, reason: cursors[id].map { $0.epoch == frame.epoch } == false ? "epoch" : "gap")
      return
    }
    if frame.seq > cursor.seq { accepted(id, frame) }
  }
}
