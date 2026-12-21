import Foundation
import Testing

@testable import RefactKit

/// Deterministic main-actor scheduler: `soon` work runs on `drain`, timers on `advance`.
@MainActor final class BusManualScheduler: BusScheduler {
  private(set) var time: Double = 0
  private var queue: [@MainActor () -> Void] = []
  private var timers: [(due: Double, order: Int, handle: BusHandle, work: @MainActor () -> Void)] = []
  private var order = 0
  private(set) var delays: [Int] = []

  var now: Double { time }

  var pendingTimers: Int { timers.filter { !$0.handle.isCancelled }.count }

  func soon(_ work: @escaping @MainActor () -> Void) { queue.append(work) }

  func after(_ milliseconds: Int, _ work: @escaping @MainActor () -> Void) -> BusHandle {
    order += 1
    delays.append(milliseconds)
    let handle = BusHandle()
    timers.append((time + Double(milliseconds), order, handle, work))
    return handle
  }

  func drain() {
    var guardCount = 0
    while !queue.isEmpty {
      guardCount += 1
      precondition(guardCount < 10_000, "scheduler did not settle")
      queue.removeFirst()()
    }
  }

  func advance(_ milliseconds: Double) {
    let target = time + milliseconds
    drain()
    while true {
      timers.removeAll { $0.handle.isCancelled }
      guard let next = timers.filter({ $0.due <= target }).min(by: { ($0.due, $0.order) < ($1.due, $1.order) })
      else { break }
      timers.removeAll { $0.order == next.order }
      time = next.due
      next.work()
      drain()
    }
    time = target
  }
}

/// One fake SSE stream. Frames go straight to the client on the main actor.
@MainActor final class BusFakeStream {
  let receive: BusReceive
  private(set) var task: Task<Void, Error>!
  private var continuation: CheckedContinuation<Void, Error>?
  private var outcome: Result<Void, Error>?
  private(set) var ended = false

  init(_ receive: @escaping BusReceive) { self.receive = receive }

  var isCancelled: Bool { task.isCancelled }

  func start() -> Task<Void, Error> {
    task = Task { @MainActor in
      try await withTaskCancellationHandler {
        try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Void, Error>) in
          if let outcome { continuation.resume(with: outcome) } else { self.continuation = continuation }
        }
      } onCancel: {
        Task { @MainActor in self.end(CancellationError()) }
      }
    }
    return task
  }

  func end(_ error: Error? = nil) {
    guard !ended else { return }
    ended = true
    let result: Result<Void, Error> = error.map { .failure($0) } ?? .success(())
    if let continuation {
      self.continuation = nil
      continuation.resume(with: result)
    } else {
      outcome = result
    }
  }

  /// Delivers a frame like the HTTP transport: a thrown error ends the stream.
  func send(_ frame: BusFrame) {
    guard !ended else { return }
    do { try receive(frame) } catch { end(error) }
  }
}

@MainActor final class BusFakeRequest<Body> {
  let body: Body
  let completion: BusCompletion
  private(set) var cancelled = false
  private(set) var settled = false
  lazy var handle = BusHandle { [weak self] in self?.cancelled = true }

  init(_ body: Body, _ completion: @escaping BusCompletion) {
    self.body = body
    self.completion = completion
  }

  func resolve(_ error: Error? = nil) {
    guard !settled else { return }
    settled = true
    completion(error)
  }
}

@MainActor final class BusFakeTransport: BusTransport {
  var acknowledgesFrames: Bool
  private(set) var streams: [BusFakeStream] = []
  private(set) var controlRequests: [BusFakeRequest<ControlRequest>] = []
  private(set) var ackRequests: [BusFakeRequest<FrameAck>] = []
  var openFailures: [Error] = []
  var controlFailures: [Error] = []
  var log: [String] = []

  init(acknowledgesFrames: Bool = false) { self.acknowledgesFrames = acknowledgesFrames }

  var controls: [ControlRequest] { controlRequests.map(\.body) }
  var acks: [FrameAck] { ackRequests.map(\.body) }
  var stream: BusFakeStream { streams[streams.count - 1] }
  var opens: Int { streams.count }

  func open(_ receive: @escaping BusReceive) -> Task<Void, Error> {
    let stream = BusFakeStream(receive)
    streams.append(stream)
    let task = stream.start()
    if !openFailures.isEmpty { stream.end(openFailures.removeFirst()) }
    return task
  }

  func control(_ request: ControlRequest, completion: @escaping BusCompletion) -> BusHandle {
    let fake = BusFakeRequest(request, completion)
    controlRequests.append(fake)
    if !controlFailures.isEmpty { fake.resolve(controlFailures.removeFirst()) }
    return fake.handle
  }

  func ack(_ request: FrameAck, completion: @escaping BusCompletion) -> BusHandle {
    log.append("ack:\(request.seq)")
    let fake = BusFakeRequest(request, completion)
    ackRequests.append(fake)
    return fake.handle
  }
}

/// Builders mirroring the web tests (`topicFrame`, `hello`, `ack`), always through the parser.
enum BusFixtures {
  static let scope = BusScope.project(projectID: "test")
  static let roots = TopicKey(topic: "workspace.roots", scope: scope)
  static let health = TopicKey(topic: "worker.health", scope: scope)
  static func chat(_ id: String, topic: String = "chat.thread") -> TopicKey {
    TopicKey(topic: topic, scope: .project(projectID: "test", chatID: id))
  }

  static func json(_ text: String) -> JSON {
    try! JSONDecoder().decode(JSON.self, from: Data(text.utf8))
  }

  static func object(_ fields: [String: JSON]) -> JSON { .object(fields) }

  static func scopeJSON(_ scope: BusScope) -> JSON {
    var fields: [String: JSON] = [:]
    for (name, value) in scope.fields { fields[name] = .string(value) }
    return .object(fields)
  }

  static func record(
    _ key: TopicKey, _ type: String, _ seq: String, _ revision: Int, _ payload: JSON? = nil,
    epoch: String = "a"
  ) -> BusFrame {
    try! BusWire.parseFrame(
      .object([
        "v": .number(1), "topic": .string(key.topic), "scope": scopeJSON(key.scope),
        "epoch": .string(epoch), "seq": .string(seq),
        "subscription_revision": .number(Double(revision)), "type": .string(type),
        "payload": payload ?? .object(["value": .string(seq)]),
      ]))
  }

  static func control(_ type: String, _ payload: JSON) -> BusFrame {
    try! BusWire.parseFrame(
      .object([
        "v": .number(1), "topic": .string("_bus"), "type": .string(type), "payload": payload,
      ]))
  }

  static func hello(_ connection: String = "connection", instance: String = "worker", project: String = "test")
    -> BusFrame
  {
    control(
      "hello",
      .object([
        "connection_id": .string(connection),
        "identity": .object([
          "kind": .string("worker"), "instance_id": .string(instance), "project_id": .string(project),
        ]),
        "heartbeat_interval_ms": .number(15000), "heartbeat_deadline_ms": .number(45000),
      ]))
  }

  static func ack(_ request: Int, _ revision: Int? = nil) -> BusFrame {
    control(
      "subscription_ack",
      .object([
        "request_id": .number(Double(request)),
        "subscription_revision": .number(Double(revision ?? request)),
      ]))
  }

  static func topicError(_ key: TopicKey, _ code: String, request: Int? = nil) -> BusFrame {
    var payload: [String: JSON] = [
      "topic": .string(key.topic), "scope": scopeJSON(key.scope), "code": .string(code),
    ]
    if let request { payload["request_id"] = .number(Double(request)) }
    return control("topic_error", .object(payload))
  }

  static let heartbeat = control("heartbeat", .object([:]))
  static func closing(_ code: String = "shutdown") -> BusFrame {
    control("closing", .object(["code": .string(code)]))
  }

  static func snapshotChunks(
    _ key: TopicKey, seq: String, revision: Int, _ payload: String, parts: Int, epoch: String = "a"
  ) -> [BusFrame] {
    let bytes = Array(payload.utf8)
    let size = (bytes.count + parts - 1) / parts
    var frames = [
      record(
        key, "snapshot_begin", seq, revision,
        .object([
          "encoding": .string("base64-json"), "byte_length": .number(Double(bytes.count)),
          "chunk_count": .number(Double(parts)),
        ]), epoch: epoch)
    ]
    for index in 0..<parts {
      let slice = bytes[min(bytes.count, index * size)..<min(bytes.count, (index + 1) * size)]
      frames.append(
        record(
          key, "snapshot_chunk", seq, revision,
          .object([
            "index": .number(Double(index)), "data": .string(Data(slice).base64EncodedString()),
          ]), epoch: epoch))
    }
    frames.append(
      record(key, "snapshot_end", seq, revision, .object(["chunk_count": .number(Double(parts))]), epoch: epoch))
    return frames
  }

  /// The repository's engine and GUI golden corpora (real web vectors).
  static func goldenURL(gui: Bool = false) -> URL {
    var url = URL(fileURLWithPath: #filePath).resolvingSymlinksInPath()
    for _ in 0..<5 { url.deleteLastPathComponent() }
    return url.appendingPathComponent(
      gui
        ? "gui/src/services/refact/eventBus/event-bus-v1.fixture.json"
        : "engine/crates/refact-runtime-api/fixtures/event-bus-v1.json")
  }

  static func golden(gui: Bool = false) throws -> JSON {
    try JSONDecoder().decode(JSON.self, from: Data(contentsOf: goldenURL(gui: gui)))
  }

  /// The golden chunked `workspace.roots` snapshot re-scoped like the web `chunkedRoots()`.
  static func goldenChunks(_ key: TopicKey = roots, seq: String? = nil, revision: Int = 1) throws -> [BusFrame] {
    try golden()["records"].array
      .filter { $0["type"].string?.hasPrefix("snapshot_") == true }
      .map { record in
        var fields = record.object
        fields["topic"] = .string(key.topic)
        fields["scope"] = scopeJSON(key.scope)
        fields["subscription_revision"] = .number(Double(revision))
        if let seq { fields["seq"] = .string(seq) }
        return try BusWire.parseFrame(.object(fields))
      }
  }
}

/// Waits for asynchronous hops (stream tasks, release callbacks) with a hard deadline.
@MainActor func busEventually(
  _ scheduler: BusManualScheduler? = nil, timeout: Duration = .seconds(3), _ condition: () -> Bool
) async -> Bool {
  let clock = ContinuousClock()
  let deadline = clock.now + timeout
  while true {
    scheduler?.drain()
    if condition() { return true }
    if clock.now > deadline { return false }
    await Task.yield()
    try? await Task.sleep(for: .milliseconds(1))
  }
}
