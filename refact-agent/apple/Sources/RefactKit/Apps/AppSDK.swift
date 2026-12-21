import Foundation

// Host side of the Refact app SDK protocol (features/Apps/appSdk.ts). Messages from
// the app document are untrusted: every envelope is validated for channel,
// generation, ids, method names and sizes before any host authority is used.

struct AppBridgeError: LocalizedError, Equatable, Sendable {
  let code: String
  let message: String
  var errorDescription: String? { message }
}

enum AppChildRequest: Equatable, Sendable {
  case ready(sdkVersion: String)
  case stateGet
  case stateSet(state: JSON)
  case eventEmit(name: String, payload: JSON)
  case contextStage(text: String, label: String?)
  case actionRequest(name: String, payload: JSON)

  var method: String {
    switch self {
    case .ready: return "ready"
    case .stateGet: return "state.get"
    case .stateSet: return "state.set"
    case .eventEmit: return "event.emit"
    case .contextStage: return "context.stage"
    case .actionRequest: return "action.request"
    }
  }
}

struct AppEnvelope: Equatable, Sendable {
  let kind: String
  let id: String?
  let method: String?
  let params: JSON?
  let ok: Bool?
  let result: JSON?
  let error: AppBridgeError?
}

enum AppBridgeProtocol {
  static let messageType = "refact-app"
  static let version = 1
  static let sdkVersion = "1.0.0"
  static let maxMessageChars = 12_000_000
  static let maxInflight = 16
  static let maxSeenIDs = 4096
  static let maxText = 200_000
  static let maxLabel = 200

  /// `^[A-Za-z0-9_.:-]{1,128}$`
  static func isName(_ s: String) -> Bool {
    let b = Array(s.utf8)
    return (1...128).contains(b.count)
      && b.allSatisfy {
        (48...57).contains($0) || (65...90).contains($0) || (97...122).contains($0)
          || $0 == 95 || $0 == 46 || $0 == 58 || $0 == 45
      }
  }

  /// `^[ch][0-9]{1,15}$`
  static func isID(_ s: String) -> Bool {
    let b = Array(s.utf8)
    guard (2...16).contains(b.count), b[0] == 99 || b[0] == 104 else { return false }
    return b.dropFirst().allSatisfy { (48...57).contains($0) }
  }

  /// 128-bit random hex channel, like createAppChannel.
  static func newChannel() -> String {
    var generator = SystemRandomNumberGenerator()
    return (0..<16).map { _ in String(format: "%02x", UInt8.random(in: 0...255, using: &generator)) }
      .joined()
  }

  static func parse(_ data: JSON, channel: String, generation: Int) -> AppEnvelope? {
    guard data.appsIsObject, data["type"].string == messageType,
      data["v"] == .number(Double(version)), data["channel"].string == channel,
      data["generation"] == .number(Double(generation)), let kind = data["kind"].string,
      ["request", "response", "notification"].contains(kind)
    else { return nil }
    if kind != "notification" {
      guard let id = data["id"].string, isID(id) else { return nil }
    }
    var error: AppBridgeError?
    if kind != "response" {
      guard let method = data["method"].string, isName(method) else { return nil }
    } else {
      guard let ok = data["ok"].bool else { return nil }
      if !ok {
        guard data["error"].appsIsObject, let code = data["error"]["code"].string,
          let message = data["error"]["message"].string
        else { return nil }
        error = AppBridgeError(code: code, message: message)
      }
    }
    let ok = kind == "response" ? data["ok"].bool : nil
    return AppEnvelope(
      kind: kind, id: data["id"].string, method: data["method"].string,
      params: data.object["params"], ok: ok,
      result: ok == true ? data["result"] : nil, error: error)
  }

  /// `sanitizeChildRequest`: only child-originated requests with bounded params.
  static func sanitize(_ env: AppEnvelope) -> (id: String, request: AppChildRequest)? {
    guard env.kind == "request", let id = env.id, id.hasPrefix("c") else { return nil }
    let p = env.params.map { $0.appsIsObject ? $0 : JSON.object([:]) } ?? .object([:])
    switch env.method {
    case "ready":
      let version = p["sdkVersion"].string.map { AppsText.jsPrefix($0, 32) } ?? "unknown"
      return (id, .ready(sdkVersion: version))
    case "state.get":
      return (id, .stateGet)
    case "state.set":
      guard p.appsHas("state") else { return nil }
      return (id, .stateSet(state: p["state"]))
    case "event.emit":
      guard let name = p["name"].string, isName(name) else { return nil }
      return (id, .eventEmit(name: name, payload: p["payload"]))
    case "context.stage":
      guard let text = p["text"].string, !text.isEmpty, AppsText.jsLength(text) <= maxText
      else { return nil }
      return (id, .contextStage(text: text, label: p["label"].string.map { AppsText.jsPrefix($0, maxLabel) }))
    case "action.request":
      guard let name = p["name"].string, isName(name) else { return nil }
      return (id, .actionRequest(name: name, payload: p["payload"]))
    default:
      return nil
    }
  }

  static func envelope(channel: String, generation: Int, _ fields: [String: JSON]) -> JSON {
    var env: [String: JSON] = [
      "type": .string(messageType), "v": .number(Double(version)), "channel": .string(channel),
      "generation": .number(Double(generation)),
    ]
    env.merge(fields) { _, new in new }
    return .object(env)
  }

  static func response(channel: String, generation: Int, id: String, result: JSON) -> JSON {
    envelope(
      channel: channel, generation: generation,
      ["kind": .string("response"), "id": .string(id), "ok": .bool(true), "result": result])
  }

  static func response(channel: String, generation: Int, id: String, error: AppBridgeError) -> JSON {
    envelope(
      channel: channel, generation: generation,
      [
        "kind": .string("response"), "id": .string(id), "ok": .bool(false),
        "error": .object(["code": .string(error.code), "message": .string(error.message)]),
      ])
  }
}

/// Validated request/response bridge to one app document generation.
@MainActor
final class AppBridgeHost {
  typealias Handler = (AppChildRequest) async throws -> JSON

  let channel: String
  let generation: Int
  var handler: Handler?
  var onReady: (() -> Void)?
  var onRejected: ((String) -> Void)?
  private let post: (JSON) -> Bool
  private(set) var isReady = false
  private(set) var isAttached = false
  private var epoch = 0
  private var inflight: Set<String> = []
  private var seen: Set<String> = []
  private var hostSeq = 0
  private var pending: [String: CheckedContinuation<JSON, Error>] = [:]

  init(channel: String, generation: Int, post: @escaping (JSON) -> Bool) {
    self.channel = channel
    self.generation = generation
    self.post = post
  }

  var inflightCount: Int { inflight.count }

  func attach() {
    detach()
    isAttached = true
  }

  func detach() {
    isAttached = false
    epoch += 1
    isReady = false
    inflight.removeAll()
    seen.removeAll()
    let waiting = pending
    pending.removeAll()
    for continuation in waiting.values {
      continuation.resume(throwing: AppBridgeError(code: "detached", message: "app view closed"))
    }
  }

  var pendingHostRequests: Int { pending.count }

  /// Host-to-app request (`h` ids), answered by the injected SDK runtime.
  func request(_ method: String, _ params: JSON, timeout: Duration) async throws -> JSON {
    guard isAttached, isReady else {
      throw AppBridgeError(code: "not_ready", message: "app is not ready")
    }
    guard AppBridgeProtocol.isName(method) else {
      throw AppBridgeError(code: "invalid_request", message: "invalid \(method)")
    }
    guard pending.count < AppBridgeProtocol.maxInflight else {
      throw AppBridgeError(code: "busy", message: "too many outstanding requests")
    }
    hostSeq += 1
    let id = "h\(hostSeq)"
    let envelope = AppBridgeProtocol.envelope(
      channel: channel, generation: generation,
      ["kind": .string("request"), "id": .string(id), "method": .string(method), "params": params])
    return try await withCheckedThrowingContinuation { continuation in
      pending[id] = continuation
      guard send(envelope) else {
        settle(id, .failure(AppBridgeError(code: "unavailable", message: "app request could not be sent")))
        return
      }
      Task { @MainActor [weak self] in
        try? await Task.sleep(for: timeout)
        self?.settle(id, .failure(AppBridgeError(code: "timeout", message: "app did not respond in time")))
      }
    }
  }

  private func settle(_ id: String, _ outcome: Result<JSON, Error>) {
    pending.removeValue(forKey: id)?.resume(with: outcome)
  }

  @discardableResult
  func notify(_ method: String, _ params: JSON) -> Bool {
    send(
      AppBridgeProtocol.envelope(
        channel: channel, generation: generation,
        ["kind": .string("notification"), "method": .string(method), "params": params]))
  }

  private func send(_ envelope: JSON) -> Bool {
    guard isAttached else { return false }
    return post(envelope)
  }

  private func respond(_ id: String, _ result: JSON) {
    _ = send(AppBridgeProtocol.response(channel: channel, generation: generation, id: id, result: result))
  }

  private func respond(_ id: String, error: AppBridgeError) {
    _ = send(AppBridgeProtocol.response(channel: channel, generation: generation, id: id, error: error))
  }

  /// Text as posted by the injected SDK (`JSON.stringify` of one envelope).
  func receive(text: String) {
    guard isAttached else { return }
    guard AppsText.jsLength(text) <= AppBridgeProtocol.maxMessageChars else {
      onRejected?("size")
      return
    }
    guard let data = JSON.appsParse(text) else {
      onRejected?("envelope")
      return
    }
    receive(data)
  }

  func receive(_ data: JSON) {
    guard isAttached else { return }
    guard let env = AppBridgeProtocol.parse(data, channel: channel, generation: generation) else {
      onRejected?("envelope")
      return
    }
    if env.kind == "response" {
      guard let id = env.id, id.hasPrefix("h"), pending[id] != nil else {
        onRejected?("unknown_response")
        return
      }
      if env.ok == true {
        settle(id, .success(env.result ?? .null))
      } else {
        settle(id, .failure(env.error ?? AppBridgeError(code: "app_error", message: "app request failed")))
      }
      return
    }
    if env.kind != "request" {
      onRejected?("unexpected_kind")
      return
    }
    let sanitized = AppBridgeProtocol.sanitize(env)
    if let sanitized {
      if seen.contains(sanitized.id) {
        onRejected?("duplicate_id")
        return
      }
      if seen.count >= AppBridgeProtocol.maxSeenIDs { seen.removeAll() }
      seen.insert(sanitized.id)
    }
    guard let (id, request) = sanitized else {
      if let id = env.id {
        respond(id, error: AppBridgeError(code: "invalid_request", message: "invalid \(env.method ?? "")"))
      }
      return
    }
    if case .ready = request {
    } else if !isReady {
      respond(id, error: AppBridgeError(code: "not_ready", message: "ready handshake required"))
      return
    }
    if inflight.count >= AppBridgeProtocol.maxInflight {
      respond(id, error: AppBridgeError(code: "busy", message: "too many outstanding requests"))
      return
    }
    dispatch(id, request)
  }

  private func dispatch(_ id: String, _ request: AppChildRequest) {
    guard let handler else {
      if case .ready = request { isReady = true }
      respond(id, error: AppBridgeError(code: "unsupported", message: "\(request.method) not granted"))
      return
    }
    let epoch = self.epoch
    inflight.insert(id)
    Task { @MainActor [weak self] in
      do {
        let result = try await handler(request)
        guard let self, epoch == self.epoch else { return }
        self.inflight.remove(id)
        if case .ready = request { self.isReady = true }
        self.respond(id, result)
        if case .ready = request { self.onReady?() }
      } catch {
        guard let self, epoch == self.epoch else { return }
        self.inflight.remove(id)
        let failure =
          error as? AppBridgeError
          ?? AppBridgeError(code: "handler_error", message: error.localizedDescription)
        self.respond(id, error: failure)
      }
    }
  }
}
