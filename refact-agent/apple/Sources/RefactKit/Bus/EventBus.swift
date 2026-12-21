import Combine
import Foundation

/// One event from a topic stream.
///
/// - `snapshot`: full state, replaces local state. Always the first data event of a stream;
///   late subscribers trigger a server-side reset instead of replaying a cache.
/// - `delta`: topic-specific change, only after this stream received a snapshot.
/// - `refreshing`: `{"reason"}` current state is stale (gap, epoch, late_join, refresh, chunk,
///   capacity, reconnect); a fresh snapshot follows. Sent only to streams that hold a snapshot.
/// - `reset`: `{"reason"}` drop local state now: `identity` (engine restarted as another
///   instance) or `slow_consumer` (this stream fell behind its bounded queue); a snapshot follows.
/// - `unavailable`: `{"code","message"[,"status"]}` clear state and show the message; the stream
///   stays open and recovers with a later snapshot, for example after `refresh`.
///
/// Streams throw `BusDenied` when access to the key is refused or revoked and `BusFailure`
/// when the whole bus stops for good. `stop()` finishes them without an error.
struct BusEvent: Sendable, Equatable {
  let type: String
  let payload: JSON
}

/// The bus stopped and will not retry (expired session, revoked access, incompatible server).
struct BusFailure: LocalizedError, Equatable, Sendable {
  let message: String
  var code: String? = nil
  var status: Int? = nil
  var errorDescription: String? { message }

  /// True when the caller's credentials are no longer accepted.
  var isAccessLost: Bool { code == "unauthorized" }
}

/// Access to one topic key was refused or revoked.
struct BusDenied: LocalizedError, Equatable, Sendable {
  let topic: String
  let code: String
  var errorDescription: String? {
    switch code {
    case "revoked": return "Access to this item was revoked."
    case "forbidden": return "Your account cannot access this live view."
    default: return "Your account cannot access this item."
    }
  }
}

/// One consumer of a topic key with a bounded, coalescing queue.
///
/// A snapshot replaces everything still queued (so `browser.frame` and other snapshot topics
/// deliver latest-only). When incremental data would overflow the queue, the queue is cleared,
/// an explicit `reset` with reason `slow_consumer` is queued and the caller requests a fresh
/// snapshot, so deltas are never dropped silently. Terminal errors skip queued data.
@MainActor final class BusSubscription {
  static let maxQueued = 128

  let topic: String
  let chatID: String?
  let resourceID: String?
  let variant: String?
  var token = 0
  var keyID: String?
  var attached = false
  var ready = false
  var onRelease: (@MainActor (BusSubscription) -> Void)?
  private var queue: [BusEvent] = []
  private var waiter: CheckedContinuation<BusEvent?, Error>?
  private var ending: Result<Void, Error>?

  init(topic: String, chatID: String?, resourceID: String?, variant: String?) {
    self.topic = topic
    self.chatID = chatID
    self.resourceID = resourceID
    self.variant = variant
  }

  var queuedCount: Int { queue.count }
  var isEnded: Bool { ending != nil }

  /// Queues an event; returns `false` when queued data was discarded and the key needs a
  /// fresh snapshot for this consumer.
  @discardableResult func push(_ type: String, _ payload: JSON) -> Bool {
    guard ending == nil else { return true }
    let event = BusEvent(type: type, payload: payload)
    if type == "snapshot" {
      let boundary = queue.last { $0.type == "reset" || $0.type == "unavailable" }
      queue.removeAll()
      if let boundary { queue.append(boundary) }
    } else if queue.count >= Self.maxQueued {
      queue.removeAll()
      ready = false
      if type == "unavailable" || type == "reset" {
        enqueue(event)
        return true
      }
      enqueue(BusEvent(type: "reset", payload: .object(["reason": .string("slow_consumer")])))
      return false
    }
    enqueue(event)
    return true
  }

  private func enqueue(_ event: BusEvent) {
    if let waiter {
      self.waiter = nil
      waiter.resume(returning: event)
    } else {
      queue.append(event)
    }
  }

  /// Ends the stream: `nil` finishes normally, an error is thrown to the consumer.
  func end(_ error: Error?) {
    guard ending == nil else { return }
    queue.removeAll()
    guard let waiter else {
      ending = error.map { .failure($0) } ?? .success(())
      return
    }
    self.waiter = nil
    ending = .success(())
    if let error { waiter.resume(throwing: error) } else { waiter.resume(returning: nil) }
  }

  func next() async throws -> BusEvent? {
    if !queue.isEmpty { return queue.removeFirst() }
    if let ending {
      self.ending = .success(())
      try ending.get()
      return nil
    }
    return try await withTaskCancellationHandler {
      try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<BusEvent?, Error>) in
        if !queue.isEmpty {
          continuation.resume(returning: queue.removeFirst())
        } else if let ending {
          self.ending = .success(())
          continuation.resume(with: ending.map { nil })
        } else {
          waiter = continuation
        }
      }
    } onCancel: {
      Task { @MainActor in self.released() }
    }
  }

  /// The consumer cancelled or dropped the stream.
  func released() {
    end(nil)
    onRelease?(self)
    onRelease = nil
  }
}

/// Owned by the stream's produce closure; when the consumer drops the stream (for example by
/// breaking out of `for try await`), this is released and the subscription detaches.
final class BusStreamOwner: @unchecked Sendable {
  let subscription: BusSubscription

  init(_ subscription: BusSubscription) { self.subscription = subscription }

  func next() async throws -> BusEvent? { try await subscription.next() }

  deinit {
    let subscription = subscription
    Task { @MainActor in subscription.released() }
  }
}

/// Shared, multiplexed live projections for every surface (web `eventBus/store.ts`).
///
/// One SSE connection carries all subscribed keys. Consumers iterate `events(...)`; cancelling
/// the iterating task unsubscribes only that consumer, and the last consumer of a key retires it.
@MainActor final class EventBus: ObservableObject {
  /// `idle`, `connecting`, `connected`, `reconnecting` or `failed`.
  @Published private(set) var status = BusStatus.idle.rawValue
  /// User-facing bus problem, `nil` while healthy.
  @Published private(set) var error: String?
  /// Called once when the server stops accepting the caller's credentials (401, 403 on open,
  /// or a `closing` with `unauthorized`/`revoked`). The bus stays failed; build a new
  /// `APIClient` and `EventBus` after re-verifying the account.
  var onAccessLost: ((BusFailure) -> Void)?

  var onChatDenied: ((String) -> Void)?
  private(set) var verifyingAccess = false

  func holdForVerification() {
    verifyingAccess = true
    client?.stop()
    status = BusStatus.reconnecting.rawValue
  }

  func verifiedAccess() {
    verifyingAccess = false
    resume()
  }

  static let idleTimeoutMs = 30_000

  private let transport: BusTransport
  private let account: BusAccount?
  private let projectID: String
  private let daemon: Bool
  private let scheduler: BusScheduler
  private let random: () -> Double
  private var client: BusClient?
  private let verifiedProject: String?
  private var standaloneProject: String?
  private var identity: BusIdentity?
  private var subscriptions: [BusSubscription] = []
  private var byKey: [String: [BusSubscription]] = [:]
  private var overflow = Set<String>()
  private var resyncing = Set<String>()
  private var syncScheduled = false
  private var failure: BusFailure?
  private var idleTimer: BusHandle?
  private var generation = 0
  nonisolated let lifetime = BusLifetime()

  /// `daemon: true` connects to `<server root>/daemon/v1/event-bus` for `daemon.*` topics;
  /// otherwise to the project bus `<baseURL>v1/event-bus`.
  convenience init(api: APIClient, daemon: Bool = false) {
    self.init(
      transport: HTTPBusTransport(api: api, daemon: daemon), account: BusAccount(whoami: api.account),
      projectID: api.projectID, daemon: daemon, verifiedProject: api.account["projectId"].txNonBlank,
      scheduler: LiveBusScheduler())
  }

  init(
    transport: BusTransport, account: BusAccount?, projectID: String, daemon: Bool = false,
    verifiedProject: String? = nil, scheduler: BusScheduler, random: @escaping () -> Double = { Double.random(in: 0..<1) }
  ) {
    self.transport = transport
    self.account = account
    self.projectID = projectID
    self.verifiedProject = verifiedProject
    self.daemon = daemon
    self.scheduler = scheduler
    self.random = random
  }

  deinit { lifetime.cancelAll() }

  /// Encodes a selector variant the same way as the web and engine (`variant.ts`).
  nonisolated static func variant(_ kind: String, _ params: KeyValuePairs<String, JSON?>) -> String? {
    BusVariant.encode(kind, params)
  }

  // MARK: Public surface

  func events(
    _ topic: String, chatID: String? = nil, resourceID: String? = nil, variant: String? = nil
  ) -> AsyncThrowingStream<BusEvent, Error> {
    if let problem = failure.map({ $0 as Error }) ?? validate(topic, chatID, resourceID, variant) {
      let (stream, continuation) = AsyncThrowingStream<BusEvent, Error>.makeStream()
      continuation.finish(throwing: problem)
      return stream
    }
    let subscription = BusSubscription(
      topic: topic, chatID: chatID, resourceID: resourceID, variant: variant)
    subscription.token = lifetime.add { Task { @MainActor in subscription.end(nil) } }
    subscription.onRelease = { [weak self] subscription in self?.detach(subscription) }
    subscriptions.append(subscription)
    let owner = BusStreamOwner(subscription)
    idleTimer?.cancel()
    idleTimer = nil
    ensureStarted()
    scheduleSync()
    return AsyncThrowingStream { try await owner.next() }
  }

  /// Requests a fresh snapshot for one key (also retries a `not_found` or failed key).
  func refresh(
    _ topic: String, chatID: String? = nil, resourceID: String? = nil, variant: String? = nil
  ) {
    guard let key = resolveKey(topic, chatID, resourceID, variant, identity) else { return }
    client?.reset(key)
  }

  /// Like `refresh`, but only clears a `not_found` block: use right after opening a chat.
  func refreshAfterOpen(_ topic: String, chatID: String) {
    guard let key = resolveKey(topic, chatID, nil, nil, identity) else { return }
    client?.reset(key, afterOpen: true)
  }

  /// Reconnects now instead of waiting for the backoff, and clears a terminal failure so new
  /// subscriptions may try again (call when the app becomes active or the user retries).
  func resume() {
    guard !verifyingAccess else { return }
    if failure != nil {
      failure = nil
      error = nil
      status = BusStatus.idle.rawValue
    }
    guard !subscriptions.isEmpty else { return }
    if client?.running == true { client?.notifyReady() } else { ensureStarted() }
  }

  /// Closes the connection and finishes every stream normally.
  func stop() {
    generation += 1
    idleTimer?.cancel()
    idleTimer = nil
    client?.stop()
    client = nil
    identity = nil
    failure = nil
    let finished = subscriptions
    subscriptions = []
    byKey = [:]
    overflow = []
    for subscription in finished {
      lifetime.remove(subscription.token)
      subscription.end(nil)
    }
    status = BusStatus.idle.rawValue
    error = nil
  }

  // MARK: Keys

  private func validate(_ topic: String, _ chatID: String?, _ resourceID: String?, _ variant: String?)
    -> Error?
  {
    guard topic != "catalog.modes", BusTopics.isTopic(topic) else {
      return BusFailure(
        message: "This app does not know the live view “\(topic)”.", code: "unsupported_topic")
    }
    guard account?.canSubscribe(topic) ?? true else {
      return BusDenied(topic: topic, code: "forbidden")
    }
    let probe = BusIdentity(kind: "worker", instanceID: "probe", projectID: "probe")
    guard resolveKey(topic, chatID, resourceID, variant, probe) != nil else {
      return BusFailure(message: "Invalid live view request for “\(topic)”.", code: "invalid_scope")
    }
    return nil
  }

  private func resolveKey(
    _ topic: String, _ chatID: String?, _ resourceID: String?, _ variant: String?,
    _ identity: BusIdentity?
  ) -> TopicKey? {
    guard topic != "catalog.modes", BusTopics.isTopic(topic), let identity, account?.canSubscribe(topic) ?? true else {
      return nil
    }
    var resource = resourceID
    if BusTopics.accountScoped.contains(topic) {
      let own = account?.ownResourceID
      if resource != nil && resource != own { return nil }
      resource = own
    }
    let scope: BusScope
    if topic.hasPrefix("daemon.") {
      scope = .daemon
    } else {
      guard let project = identity.projectID ?? (daemon || projectID.isEmpty ? nil : projectID) else {
        return nil
      }
      scope = .project(projectID: project, chatID: chatID, resourceID: resource, variant: variant)
    }
    let key = TopicKey(topic: topic, scope: scope)
    return BusWire.scopeMatchesTopic(key) ? key : nil
  }

  private func resolveKey(_ subscription: BusSubscription) -> TopicKey? {
    resolveKey(
      subscription.topic, subscription.chatID, subscription.resourceID, subscription.variant,
      identity)
  }

  // MARK: Membership

  private func ensureStarted() {
    guard !verifyingAccess else { return }
    if client == nil { client = makeClient() }
    if client?.running == false { client?.start() }
  }

  private func detach(_ subscription: BusSubscription) {
    guard let index = subscriptions.firstIndex(where: { $0 === subscription }) else { return }
    subscriptions.remove(at: index)
    lifetime.remove(subscription.token)
    scheduleSync()
  }

  private func remove(_ subscription: BusSubscription, _ error: Error) {
    subscriptions.removeAll { $0 === subscription }
    lifetime.remove(subscription.token)
    subscription.end(error)
  }

  private func scheduleSync() {
    guard !syncScheduled else { return }
    syncScheduled = true
    scheduler.soon { [weak self] in self?.sync() }
  }

  private func sync() {
    syncScheduled = false
    guard let client else { return }
    var desired = BusOrderedMap<TopicKey>()
    var next: [String: [BusSubscription]] = [:]
    var rejected: [BusSubscription] = []
    for subscription in subscriptions {
      guard let key = resolveKey(subscription) else {
        subscription.keyID = nil
        subscription.attached = false
        subscription.ready = false
        if identity != nil { rejected.append(subscription) }
        continue
      }
      let id = key.id
      if subscription.keyID != id {
        subscription.keyID = id
        subscription.attached = false
        subscription.ready = false
      }
      desired.set(id, key)
      next[id, default: []].append(subscription)
    }
    for subscription in rejected {
      remove(
        subscription,
        BusFailure(message: "This server does not offer this live view.", code: "invalid_scope"))
    }
    for id in byKey.keys where next[id] == nil { client.retire(id) }
    for (id, members) in next where byKey[id] != nil && members.contains(where: { !$0.attached }) {
      client.forget(id)
    }
    var accepted: [TopicKey] = []
    var overflowing = Set<String>()
    var bytes = 512
    for (id, key) in desired.entries {
      let size = BusWire.encode(key).utf8.count + 190
      if accepted.count >= BusLimits.maxTopics || bytes + size > BusLimits.maxControlBytes {
        overflowing.insert(id)
        if !overflow.contains(id) {
          for subscription in next[id] ?? [] {
            subscription.ready = false
            subscription.push("unavailable", Self.unavailable("capacity"))
          }
        }
      } else {
        bytes += size
        accepted.append(key)
        if overflow.contains(id) { client.forget(id) }
      }
    }
    for members in next.values { for subscription in members { subscription.attached = true } }
    overflow = overflowing
    byKey = next
    client.replace(accepted)
    if subscriptions.isEmpty { armIdle() }
  }

  private func armIdle() {
    guard idleTimer == nil, client?.running == true else { return }
    idleTimer = scheduler.after(Self.idleTimeoutMs) { [weak self] in
      guard let self else { return }
      self.idleTimer = nil
      guard self.subscriptions.isEmpty else { return }
      self.generation += 1
      self.client?.stop()
      self.client = nil
      self.identity = nil
      self.byKey = [:]
      self.status = BusStatus.idle.rawValue
      self.error = nil
    }
  }

  // MARK: Client callbacks

  private func makeClient() -> BusClient {
    let generation = self.generation
    var observer = BusObserver()
    observer.status = { [weak self] status, issue in
      guard let self, self.generation == generation else { return }
      self.statusChanged(status, issue)
    }
    observer.hello = { [weak self] identity in
      guard let self, self.generation == generation else { return }
      try self.helloReceived(identity)
    }
    observer.frame = { [weak self] id, frame in
      guard let self, self.generation == generation else { return }
      self.frameReceived(id, frame)
    }
    observer.topicError = { [weak self] id, issue in
      guard let self, self.generation == generation else { return }
      self.topicRejected(id, issue)
    }
    observer.invalidate = { [weak self] id in
      guard let self, self.generation == generation, id == nil else { return }
      self.identity = nil
      for subscription in self.subscriptions {
        if subscription.ready { subscription.push("reset", .object(["reason": .string("identity")])) }
        subscription.ready = false
      }
    }
    observer.refreshing = { [weak self] id, reason in
      guard let self, self.generation == generation else { return }
      for subscription in self.byKey[id] ?? [] where subscription.ready {
        if !subscription.push("refreshing", .object(["reason": .string(reason)])) { self.resync(id) }
      }
    }
    return BusClient(transport: transport, observer: observer, scheduler: scheduler, random: random)
  }

  private func statusChanged(_ next: BusStatus, _ issue: BusIssue?) {
    status = next.rawValue
    switch next {
    case .failed:
      let failure = Self.failure(issue)
      self.failure = failure
      error = failure.message
      let finished = subscriptions
      subscriptions = []
      byKey = [:]
      overflow = []
      for subscription in finished {
        lifetime.remove(subscription.token)
        subscription.end(failure)
      }
      if failure.isAccessLost { onAccessLost?(failure) }
    case .reconnecting:
      if issue != nil { error = "Live updates disconnected. Reconnecting…" }
    case .idle, .connecting, .connected:
      error = nil
    }
  }

  private func helloReceived(_ identity: BusIdentity) throws {
    if !daemon, !projectID.isEmpty, let project = identity.projectID, project != projectID {
      throw BusProtocolError(message: "The server answered for a different project.", terminal: true)
    }
    if !daemon, projectID.isEmpty {
      if let verifiedProject, verifiedProject != identity.projectID {
        guard identity.projectID == "local", verifiedProject.utf8.count == 64,
          verifiedProject.utf8.allSatisfy({ (48...57).contains($0) || (97...102).contains($0) })
        else { throw BusTransportError(status: 403, phase: .open) }
      }
      if let standaloneProject, standaloneProject != identity.projectID {
        throw BusTransportError(status: 403, phase: .open)
      }
      standaloneProject = identity.projectID
    }
    self.identity = identity
    sync()
  }

  private func frameReceived(_ id: String, _ frame: BusDataFrame) {
    let members = byKey[id] ?? []
    switch frame.type {
    case .snapshot:
      for subscription in members {
        subscription.ready = true
        subscription.push("snapshot", frame.payload)
      }
    case .delta:
      for subscription in members where subscription.ready {
        if !subscription.push("delta", frame.payload) { resync(id) }
      }
    case .unavailable:
      let code = frame.payload["code"].string ?? "unavailable"
      for subscription in members {
        subscription.ready = false
        subscription.push("unavailable", Self.unavailable(code))
      }
    default:
      break
    }
  }

  /// A consumer fell behind and its queued deltas were replaced by a `reset`: fetch a fresh
  /// snapshot for the key (after the current delivery finishes).
  private func resync(_ id: String) {
    guard resyncing.insert(id).inserted else { return }
    scheduler.soon { [weak self] in
      guard let self else { return }
      self.resyncing.remove(id)
      self.client?.resync(id, reason: "slow_consumer")
    }
  }

  private func topicRejected(_ id: String, _ issue: BusIssue) {
    let members = byKey[id] ?? []
    let code = issue.code ?? "unavailable"
    if issue.status == 403 {
      if let subscription = members.first, subscription.topic == "chat.thread", let id = subscription.chatID {
        onChatDenied?(id)
      }
      for subscription in members {
        remove(subscription, BusDenied(topic: subscription.topic, code: code))
      }
      scheduleSync()
      return
    }
    var payload = Self.unavailable(code)
    if let status = issue.status { payload["status"] = .number(Double(status)) }
    for subscription in members {
      subscription.ready = false
      subscription.push("unavailable", payload)
    }
  }

  // MARK: Messages

  static func unavailable(_ code: String) -> JSON {
    let message: String
    switch code {
    case "not_found": message = "This item no longer exists or has not been opened yet."
    case "slow_consumer": message = "Live updates fell behind. Refresh to catch up."
    case "capacity": message = "Too many live views are open. Close some to resume this one."
    case "unsupported_topic": message = "This server does not support this live view."
    case "shutdown": message = "The server is shutting down."
    case "invalid_scope", "invalid_control", "stale_request":
      message = "This live view could not be subscribed."
    default: message = "This live view is temporarily unavailable."
    }
    return .object(["code": .string(code), "message": .string(message)])
  }

  static func failure(_ issue: BusIssue?) -> BusFailure {
    guard let issue else { return BusFailure(message: "Live updates stopped.") }
    if issue.code == "unauthorized" {
      return BusFailure(
        message: issue.status == 401
          ? "Your session has expired. Sign in again to resume live updates."
          : "Access to live updates was revoked. Sign in again.",
        code: issue.code, status: issue.status)
    }
    if let status = issue.status, [404, 406, 426].contains(status) {
      return BusFailure(
        message: "This server does not support live updates for this app version.",
        code: issue.code, status: status)
    }
    return BusFailure(message: "Live updates stopped: \(issue.message)", code: issue.code, status: issue.status)
  }
}
