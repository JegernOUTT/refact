import Foundation

/// Wire limits and topic table of event-bus protocol v1.
/// Mirrors `gui/src/services/refact/eventBus/protocol.ts` and `refact-runtime-api` topic scopes.
enum BusLimits {
  static let maxTopics = 128
  static let maxControlBytes = 32 * 1024
  static let maxRecordBytes = 256 * 1024
  static let heartbeatIntervalMs = 15_000
  static let heartbeatDeadlineMs = 45_000
  static let maxSnapshotBytes = 64 * 1024 * 1024
  static let maxCredits = 4
  static let maxAckBytes = 4 * 1024
  static let maxSafeInteger: Double = 9_007_199_254_740_991
}

enum BusScopeKind: Sendable {
  case project, chat, resource, chatResource, daemon
}

enum BusTopics {
  static let scopes: [String: BusScopeKind] = [
    "engine.identity": .project,
    "worker.health": .project,
    "workspace.roots": .project,
    "workspace.indexing": .project,
    "catalog.caps": .project,
    "catalog.modes": .project,
    "catalog.models": .project,
    "catalog.tools": .project,
    "catalog.commands": .project,
    "catalog.hooks": .project,
    "catalog.customization": .project,
    "settings.defaults": .project,
    "settings.project-defaults": .project,
    "settings.project-configs": .project,
    "settings.project-information": .project,
    "settings.indexing": .project,
    "settings.skills": .project,
    "settings.coordination": .project,
    "settings.browser": .project,
    "settings.web-search": .project,
    "settings.privacy-policy": .project,
    "settings.privacy-status": .project,
    "settings.trajectory": .project,
    "setup.status": .project,
    "provider.catalog": .project,
    "provider.readiness": .project,
    "provider.quota": .project,
    "provider.account": .project,
    "provider.oauth": .project,
    "chat.thread": .chat,
    "chat.collaboration": .chat,
    "chat.settings": .chat,
    "chat.submission": .chat,
    "chat.persistence": .chat,
    "chat.skills": .chat,
    "history.list": .project,
    "chat.activity": .project,
    "notifications": .project,
    "agents.status": .project,
    "tasks.list": .project,
    "task.detail": .resource,
    "task.board": .resource,
    "daemon.identity": .daemon,
    "daemon.projects": .daemon,
    "daemon.workers": .daemon,
    "daemon.events": .daemon,
    "daemon.logs": .daemon,
    "daemon.update": .daemon,
    "daemon.runtime": .daemon,
    "daemon.scheduler": .daemon,
    "daemon.settings": .daemon,
    "daemon.live_chats": .daemon,
    "mcp.status": .project,
    "mcp.oauth": .resource,
    "mcp.interactions": .project,
    "integrations.catalog": .project,
    "task.documents": .resource,
    "task.memories": .resource,
    "task.goal": .resource,
    "jobs.status": .chatResource,
    "exec.list": .project,
    "exec.process": .resource,
    "python.workspace": .project,
    "apps.catalog": .project,
    "apps.views": .project,
    "work.overview": .project,
    "work.causal": .project,
    "attention": .project,
    "workspace.files": .project,
    "workspace.git": .project,
    "workspace.worktrees": .project,
    "workspace.organization": .project,
    "codeintel.status": .project,
    "scheduler.automation": .project,
    "scheduler.cron": .project,
    "metrics.overview": .project,
    "review.status": .resource,
    "review.deliveries": .resource,
    "buddy.state": .project,
    "buddy.work": .project,
    "buddy.attention": .project,
    "buddy.decisions": .project,
    "buddy.approvals": .project,
    "buddy.supervision": .project,
    "buddy.editorial": .project,
    "buddy.operator": .project,
    "voice.status": .project,
    "voice.transcript": .resource,
    "browser.status": .project,
    "browser.frame": .resource,
    "browser.selection": .resource,
    "provider.oauth-attempt": .resource,
    "project.logs": .project
  ]

  /// Topics whose project scope is bound to the caller's account (`account.ts`).
  static let accountScoped: Set<String> = [
    "history.list", "chat.activity", "notifications", "agents.status", "tasks.list",
    "workspace.files", "workspace.git", "codeintel.status", "apps.catalog",
  ]

  /// Mirrors refact-runtime-api `topic_access`; new topics are private by default.
  static let member: Set<String> = accountScoped.union([
    "catalog.caps", "catalog.models", "catalog.tools", "catalog.commands",
    "voice.status", "chat.thread", "chat.settings", "chat.submission", "chat.persistence",
    "chat.skills", "chat.collaboration", "jobs.status", "python.workspace", "task.detail", "task.board",
    "task.documents", "task.memories", "task.goal", "workspace.indexing", "workspace.roots",
  ])

  static let host: Set<String> = [
    "daemon.update", "daemon.runtime", "daemon.settings", "browser.selection",
  ]

  static let chatSelectable: Set<String> = [
    "apps.views", "work.overview", "work.causal", "metrics.overview",
  ]

  static let variantSelectable: Set<String> = [
    "history.list", "workspace.files", "workspace.git", "codeintel.status",
  ]

  static func isTopic(_ topic: String) -> Bool { scopes[topic] != nil }
  static func supportsCredits(_ topic: String) -> Bool { topic == "browser.frame" }
  static func isReviewProjection(_ topic: String) -> Bool {
    topic == "review.status" || topic == "review.deliveries"
  }
}

enum BusScope: Hashable, Sendable {
  case daemon
  case project(projectID: String, chatID: String? = nil, resourceID: String? = nil, variant: String? = nil)

  /// Ordered wire fields, matching the web client's object construction order.
  var fields: [(String, String)] {
    switch self {
    case .daemon: return [("kind", "daemon")]
    case .project(let projectID, let chatID, let resourceID, let variant):
      var out = [("kind", "project"), ("project_id", projectID)]
      if let chatID { out.append(("chat_id", chatID)) }
      if let resourceID { out.append(("resource_id", resourceID)) }
      if let variant { out.append(("variant", variant)) }
      return out
    }
  }

  var chatID: String? {
    if case .project(_, let chatID, _, _) = self { return chatID }
    return nil
  }
}

struct TopicKey: Hashable, Sendable {
  let topic: String
  let scope: BusScope

  /// Stable identity of a key, equivalent to the web `topicKeyId`.
  var id: String {
    switch scope {
    case .daemon: return BusJSONText.array([topic])
    case .project(let projectID, let chatID, let resourceID, let variant):
      return BusJSONText.array([topic, projectID, chatID ?? "", resourceID ?? "", variant ?? ""])
    }
  }
}

struct BusCursor: Hashable, Sendable {
  let epoch: String
  let seq: UInt64
}

struct BusIdentity: Hashable, Sendable {
  let kind: String
  let instanceID: String
  var launchNonce: String? = nil
  var projectID: String? = nil
}

struct BusHello: Hashable, Sendable {
  let connectionID: String
  let identity: BusIdentity
  let heartbeatIntervalMs: Int
}

struct BusAck: Hashable, Sendable {
  let requestID: Int
  let subscriptionRevision: Int
}

struct BusTopicError: Hashable, Sendable {
  let key: TopicKey
  let code: String
  let requestID: Int?
}

enum BusDataType: String, Sendable {
  case snapshot, delta, unavailable, gap
  case snapshotBegin = "snapshot_begin"
  case snapshotChunk = "snapshot_chunk"
  case snapshotEnd = "snapshot_end"
}

struct BusDataFrame: Hashable, Sendable {
  let key: TopicKey
  let epoch: String
  let seq: UInt64
  let revision: Int
  let type: BusDataType
  let payload: JSON

  var topic: String { key.topic }
  var cursor: BusCursor { BusCursor(epoch: epoch, seq: seq) }

  func with(type: BusDataType, payload: JSON) -> BusDataFrame {
    BusDataFrame(key: key, epoch: epoch, seq: seq, revision: revision, type: type, payload: payload)
  }
}

enum BusFrame: Hashable, Sendable {
  case hello(BusHello)
  case heartbeat
  case subscriptionAck(BusAck)
  case topicError(BusTopicError)
  case closing(code: String)
  case data(BusDataFrame)
}

struct BusInterest: Hashable, Sendable {
  let key: TopicKey
  var cursor: BusCursor? = nil
  var credits: Int? = nil
}

struct ControlRequest: Hashable, Sendable {
  let connectionID: String
  let requestID: Int
  var replace: [BusInterest]? = nil
  var reset: [TopicKey]? = nil
}

struct FrameAck: Hashable, Sendable {
  let connectionID: String
  let key: TopicKey
  let seq: UInt64
}

/// A protocol violation. Terminal violations stop the bus without retrying.
struct BusProtocolError: LocalizedError, Equatable, Sendable {
  let message: String
  var terminal = false
  var errorDescription: String? { message }
}

/// A non-2xx response from one of the event-bus endpoints.
struct BusTransportError: LocalizedError, Equatable, Sendable {
  enum Phase: String, Sendable { case open, control, ack }
  let status: Int
  let phase: Phase
  var errorDescription: String? { "Event bus \(phase.rawValue) failed (\(status))" }
}

/// Strict validation and encoding of event-bus v1 records (`protocol.ts`).
enum BusWire {
  static let errorCodes: Set<String> = [
    "unauthorized", "unsupported_topic", "invalid_scope", "invalid_control", "stale_request",
    "not_found", "unavailable", "slow_consumer", "revoked", "shutdown",
  ]
  static let gapReasons: Set<String> = [
    "replay_expired", "epoch_changed", "source_lag", "retention_boundary",
  ]
  static let persistenceFailures: Set<String> = [
    "source_conflict", "source_busy", "storage_unavailable", "encode", "durability_uncertain",
    "owner_unavailable",
  ]

  // MARK: Primitive validators

  static func keys(_ value: [String: JSON], _ required: [String], _ optional: [String] = []) -> Bool {
    required.allSatisfy { value[$0] != nil }
      && value.keys.allSatisfy { required.contains($0) || optional.contains($0) }
  }

  static func text(_ value: JSON?) -> String? {
    guard case .string(let s)? = value, !s.isEmpty else { return nil }
    return s
  }

  static func integer(_ value: JSON?, min: Double = 1, max: Double = BusLimits.maxSafeInteger) -> Int? {
    guard case .number(let n)? = value, n.isFinite, n.rounded(.towardZero) == n,
      abs(n) <= BusLimits.maxSafeInteger, n >= min, n <= max
    else { return nil }
    return Int(exactly: n)
  }

  static func seq(_ value: JSON?) -> UInt64? {
    guard case .string(let s)? = value else { return nil }
    return seq(s)
  }

  static func seq(_ s: String) -> UInt64? {
    let bytes = Array(s.utf8)
    guard (1...20).contains(bytes.count), bytes.allSatisfy({ (48...57).contains($0) }),
      bytes.count == 1 || bytes[0] != 48
    else { return nil }
    return UInt64(s)
  }

  static func record(_ value: JSON?) -> [String: JSON]? {
    guard case .object(let o)? = value else { return nil }
    return o
  }

  // MARK: Scopes

  static func scopeMatchesTopic(_ topic: String, _ value: [String: JSON]) -> Bool {
    guard let kind = BusTopics.scopes[topic] else { return false }
    func has(_ key: String) -> Bool { value[key] != nil }
    let isProject = value["kind"] == .string("project")
    if kind == .daemon { return value["kind"] == .string("daemon") && keys(value, ["kind"]) }
    var required = ["kind", "project_id"]
    if BusTopics.accountScoped.contains(topic) {
      var optional = ["resource_id"]
      if topic == "agents.status" { optional.append("chat_id") }
      if BusTopics.variantSelectable.contains(topic) { optional.append("variant") }
      return isProject && keys(value, required, optional) && text(value["project_id"]) != nil
        && optional.allSatisfy { !has($0) || text(value[$0]) != nil }
    }
    if topic == "python.workspace" {
      return isProject && keys(value, required + ["chat_id"]) && text(value["project_id"]) != nil
        && text(value["chat_id"]) != nil
    }
    if BusTopics.chatSelectable.contains(topic) {
      return isProject && keys(value, required, ["chat_id", "variant"])
        && text(value["project_id"]) != nil
        && (!has("chat_id") || text(value["chat_id"]) != nil)
        && (!has("variant") || text(value["variant"]) != nil)
    }
    if topic == "exec.list" || topic == "exec.process" {
      let list = topic == "exec.list"
      return isProject
        && keys(value, list ? required : required + ["resource_id", "variant"], ["chat_id"])
        && text(value["project_id"]) != nil
        && (!has("chat_id") || text(value["chat_id"]) != nil)
        && (list
          || (text(value["resource_id"]) != nil
            && (value["variant"] == .string("raw") || value["variant"] == .string("transcript"))))
    }
    if kind == .chat || kind == .chatResource { required.append("chat_id") }
    if kind == .resource || kind == .chatResource { required.append("resource_id") }
    return isProject && keys(value, required, ["variant"])
      && required.dropFirst().allSatisfy { text(value[$0]) != nil }
      && (!has("variant") || text(value["variant"]) != nil)
  }

  static func scopeMatchesTopic(_ key: TopicKey) -> Bool {
    var raw: [String: JSON] = [:]
    for (name, value) in key.scope.fields { raw[name] = .string(value) }
    return scopeMatchesTopic(key.topic, raw)
  }

  static func scope(_ topic: String, _ value: JSON?) -> BusScope? {
    guard let raw = record(value), scopeMatchesTopic(topic, raw) else { return nil }
    if raw["kind"] == .string("daemon") { return .daemon }
    guard let project = text(raw["project_id"]) else { return nil }
    return .project(
      projectID: project, chatID: text(raw["chat_id"]), resourceID: text(raw["resource_id"]),
      variant: text(raw["variant"]))
  }

  // MARK: Records

  static func isCollaborationSignal(_ value: JSON) -> Bool {
    guard let fields = record(value), keys(fields, ["revision", "presence"]) else { return false }
    return (fields["revision"] == .null || integer(fields["revision"], min: 0) != nil)
      && integer(fields["presence"], min: 0) != nil
  }

  static func isChatPersistence(_ value: JSON) -> Bool {
    guard let value = record(value) else { return false }
    let required = ["incarnation", "live_version", "saved_version", "pending_since", "status"]
    guard text(value["incarnation"]) != nil, let live = integer(value["live_version"], min: 0)
    else { return false }
    let saved = value["saved_version"]
    let pending = value["pending_since"]
    if saved != .null && integer(saved, min: 0, max: Double(live)) == nil { return false }
    if pending != .null && integer(pending, min: 0) == nil { return false }
    let savedNumber = integer(saved, min: 0)
    if value["status"] == .string("saved") {
      return keys(value, required) && savedNumber == live && pending == .null
    }
    if savedNumber == live || pending == .null { return false }
    if value["status"] == .string("pending") { return keys(value, required) }
    guard value["status"] == .string("failed"), keys(value, required + ["reason"]),
      case .string(let reason)? = value["reason"]
    else { return false }
    return persistenceFailures.contains(reason)
  }

  static func identity(_ value: JSON?) -> BusIdentity? {
    guard let value = record(value), let instance = text(value["instance_id"]) else { return nil }
    if value["kind"] == .string("daemon") {
      guard keys(value, ["kind", "instance_id"], ["launch_nonce", "project_id"]),
        value["launch_nonce"] == nil || text(value["launch_nonce"]) != nil,
        value["project_id"] == nil || text(value["project_id"]) != nil
      else { return nil }
      return BusIdentity(
        kind: "daemon", instanceID: instance, launchNonce: text(value["launch_nonce"]),
        projectID: text(value["project_id"]))
    }
    guard value["kind"] == .string("worker"), keys(value, ["kind", "instance_id", "project_id"]),
      let project = text(value["project_id"])
    else { return nil }
    return BusIdentity(kind: "worker", instanceID: instance, projectID: project)
  }

  static func ack(_ value: JSON?) -> BusAck? {
    guard let value = record(value), keys(value, ["request_id", "subscription_revision"]),
      let request = integer(value["request_id"]),
      let revision = integer(value["subscription_revision"])
    else { return nil }
    return BusAck(requestID: request, subscriptionRevision: revision)
  }

  static func control(_ type: String?, _ payload: JSON?) -> BusFrame? {
    guard let payload = record(payload) else { return nil }
    switch type {
    case "hello":
      guard
        keys(payload, [
          "connection_id", "identity", "heartbeat_interval_ms", "heartbeat_deadline_ms",
        ]), let connection = text(payload["connection_id"]),
        let identity = identity(payload["identity"]),
        payload["heartbeat_interval_ms"] == .number(Double(BusLimits.heartbeatIntervalMs)),
        payload["heartbeat_deadline_ms"] == .number(Double(BusLimits.heartbeatDeadlineMs))
      else { return nil }
      return .hello(
        BusHello(
          connectionID: connection, identity: identity,
          heartbeatIntervalMs: BusLimits.heartbeatIntervalMs))
    case "heartbeat":
      return keys(payload, []) ? .heartbeat : nil
    case "subscription_ack":
      return ack(.object(payload)).map(BusFrame.subscriptionAck)
    case "topic_error":
      guard keys(payload, ["topic", "scope", "code"], ["request_id"]),
        case .string(let topic)? = payload["topic"], BusTopics.isTopic(topic),
        let scope = scope(topic, payload["scope"]),
        case .string(let code)? = payload["code"], errorCodes.contains(code)
      else { return nil }
      var request: Int?
      if payload["request_id"] != nil {
        guard let value = integer(payload["request_id"]) else { return nil }
        request = value
      }
      return .topicError(
        BusTopicError(key: TopicKey(topic: topic, scope: scope), code: code, requestID: request))
    case "closing":
      guard keys(payload, ["code"]), case .string(let code)? = payload["code"],
        errorCodes.contains(code)
      else { return nil }
      return .closing(code: code)
    default:
      return nil
    }
  }

  static func validData(_ type: BusDataType, _ payload: JSON) -> Bool {
    switch type {
    case .snapshot, .delta: return true
    default: break
    }
    guard let payload = record(payload) else { return false }
    switch type {
    case .snapshotBegin:
      return keys(payload, ["encoding", "byte_length", "chunk_count"])
        && payload["encoding"] == .string("base64-json")
        && integer(payload["byte_length"], min: 1, max: Double(BusLimits.maxSnapshotBytes)) != nil
        && integer(payload["chunk_count"], min: 1, max: 8192) != nil
    case .snapshotChunk:
      guard keys(payload, ["index", "data"]), integer(payload["index"], min: 0, max: 8191) != nil,
        let data = text(payload["data"])
      else { return false }
      return data.utf8.count <= BusLimits.maxRecordBytes && data.utf8.count % 4 == 0
        && isBase64(data)
    case .snapshotEnd:
      return keys(payload, ["chunk_count"])
        && integer(payload["chunk_count"], min: 1, max: 8192) != nil
    case .unavailable:
      guard keys(payload, ["code"]), case .string(let code)? = payload["code"] else { return false }
      return errorCodes.contains(code)
    case .gap:
      guard keys(payload, ["reason"]), case .string(let reason)? = payload["reason"] else {
        return false
      }
      return gapReasons.contains(reason)
    case .snapshot, .delta:
      return true
    }
  }

  /// `^[a-zA-Z0-9+/]+={0,2}$`
  static func isBase64(_ s: String) -> Bool {
    var padding = 0
    var body = 0
    for byte in s.utf8 {
      let alphabet =
        (65...90).contains(byte) || (97...122).contains(byte) || (48...57).contains(byte)
        || byte == 43 || byte == 47
      if byte == 61 {
        padding += 1
        if padding > 2 { return false }
      } else if alphabet && padding == 0 {
        body += 1
      } else {
        return false
      }
    }
    return body > 0
  }

  static func parseFrame(_ value: JSON) throws -> BusFrame {
    guard let value = record(value) else { throw BusProtocolError(message: "Invalid event bus frame") }
    if case .number(let version)? = value["v"], version != 1 {
      throw BusProtocolError(message: "Unsupported event bus protocol version", terminal: true)
    }
    if value["v"] == .number(1) {
      if value["topic"] == .string("_bus") {
        if keys(value, ["v", "topic", "type", "payload"]), case .string(let type)? = value["type"],
          let frame = control(type, value["payload"])
        {
          return frame
        }
      } else if keys(value, [
        "v", "topic", "scope", "epoch", "seq", "subscription_revision", "type", "payload",
      ]), case .string(let topic)? = value["topic"], BusTopics.isTopic(topic),
        let scope = scope(topic, value["scope"]), let epoch = text(value["epoch"]),
        let seq = seq(value["seq"]), let revision = integer(value["subscription_revision"]),
        case .string(let rawType)? = value["type"], let type = BusDataType(rawValue: rawType),
        let payload = value["payload"], validData(type, payload),
        topic != "chat.persistence" || (type != .snapshot && type != .delta)
          || isChatPersistence(payload),
        topic != "chat.collaboration" || (type != .snapshot && type != .delta)
          || isCollaborationSignal(payload)
      {
        return .data(
          BusDataFrame(
            key: TopicKey(topic: topic, scope: scope), epoch: epoch, seq: seq, revision: revision,
            type: type, payload: payload))
      }
    }
    throw BusProtocolError(message: "Invalid event bus frame")
  }

  /// Parses one SSE `data` record (UTF-8 JSON text).
  static func decodeRecord(_ text: String) throws -> BusFrame {
    let value: JSON
    do {
      value = try JSONDecoder().decode(JSON.self, from: Data(text.utf8))
    } catch {
      throw BusProtocolError(message: "Invalid bus JSON")
    }
    return try parseFrame(value)
  }

  // MARK: Encoding

  static func encode(_ key: TopicKey) -> String {
    let scope = key.scope.fields.map { "\(BusJSONText.quote($0.0)):\(BusJSONText.quote($0.1))" }
    return "{\"topic\":\(BusJSONText.quote(key.topic)),\"scope\":{\(scope.joined(separator: ","))}}"
  }

  static func encode(_ interest: BusInterest) -> String {
    var body = String(encode(interest.key).dropLast())
    if let cursor = interest.cursor {
      body += ",\"cursor\":{\"epoch\":\(BusJSONText.quote(cursor.epoch)),\"seq\":\"\(cursor.seq)\"}"
    }
    if let credits = interest.credits { body += ",\"credits\":\(credits)" }
    return body + "}"
  }

  /// Validates and encodes a control request; byte-identical to the web `encodeControl`.
  static func encodeControl(_ request: ControlRequest) throws -> String {
    let invalid = BusProtocolError(message: "Invalid event bus control", terminal: true)
    guard !request.connectionID.isEmpty, request.requestID >= 1,
      Double(request.requestID) <= BusLimits.maxSafeInteger,
      request.replace != nil || request.reset != nil,
      (request.replace?.count ?? 0) <= BusLimits.maxTopics,
      (request.reset?.count ?? 0) <= BusLimits.maxTopics
    else { throw invalid }
    var replaceIDs = Set<String>()
    for interest in request.replace ?? [] {
      let credits = interest.credits.map {
        BusTopics.supportsCredits(interest.key.topic) && (1...BusLimits.maxCredits).contains($0)
      }
      guard scopeMatchesTopic(interest.key), credits != false,
        interest.cursor.map({ !$0.epoch.isEmpty }) != false,
        replaceIDs.insert(interest.key.id).inserted
      else { throw BusProtocolError(message: "Invalid event bus interest", terminal: true) }
    }
    var resetIDs = Set<String>()
    for key in request.reset ?? [] {
      guard scopeMatchesTopic(key), resetIDs.insert(key.id).inserted else {
        throw BusProtocolError(message: "Invalid event bus reset", terminal: true)
      }
    }
    var parts = [
      "\"connection_id\":\(BusJSONText.quote(request.connectionID))",
      "\"request_id\":\(request.requestID)",
    ]
    if let replace = request.replace {
      parts.append("\"replace\":[\(replace.map(encode).joined(separator: ","))]")
    }
    if let reset = request.reset {
      parts.append("\"reset\":[\(reset.map(encode).joined(separator: ","))]")
    }
    let body = "{\(parts.joined(separator: ","))}"
    guard body.utf8.count <= BusLimits.maxControlBytes else {
      throw BusProtocolError(message: "Event bus control exceeds limit", terminal: true)
    }
    return body
  }

  /// Validates and encodes a `browser.frame` credit acknowledgment.
  static func encodeFrameAck(_ ack: FrameAck) throws -> String {
    guard !ack.connectionID.isEmpty, BusTopics.supportsCredits(ack.key.topic),
      scopeMatchesTopic(ack.key)
    else { throw BusProtocolError(message: "Invalid event bus frame ack") }
    let key = String(encode(ack.key).dropFirst().dropLast())
    let body =
      "{\"connection_id\":\(BusJSONText.quote(ack.connectionID)),\(key),\"seq\":\"\(ack.seq)\"}"
    guard body.utf8.count <= BusLimits.maxAckBytes else {
      throw BusProtocolError(message: "Event bus frame ack exceeds limit")
    }
    return body
  }
}

/// JSON text output compatible with JavaScript `JSON.stringify` for strings and safe numbers.
enum BusJSONText {
  static func quote(_ s: String) -> String {
    var out = "\""
    for scalar in s.unicodeScalars {
      switch scalar {
      case "\"": out += "\\\""
      case "\\": out += "\\\\"
      case "\n": out += "\\n"
      case "\r": out += "\\r"
      case "\t": out += "\\t"
      case "\u{08}": out += "\\b"
      case "\u{0C}": out += "\\f"
      default:
        if scalar.value < 0x20 {
          let hex = String(scalar.value, radix: 16)
          out += "\\u" + String(repeating: "0", count: 4 - hex.count) + hex
        } else {
          out.unicodeScalars.append(scalar)
        }
      }
    }
    return out + "\""
  }

  static func array(_ strings: [String]) -> String {
    "[" + strings.map(quote).joined(separator: ",") + "]"
  }

  static func number(_ n: Double) -> String {
    guard n.isFinite else { return "null" }
    if n == n.rounded(.towardZero), abs(n) <= BusLimits.maxSafeInteger { return String(Int64(n)) }
    return "\(n)"
  }

  /// Encodes a value; object keys are sorted for a deterministic result.
  static func encode(_ value: JSON) -> String {
    switch value {
    case .null: return "null"
    case .bool(let b): return b ? "true" : "false"
    case .number(let n): return number(n)
    case .string(let s): return quote(s)
    case .array(let a): return "[" + a.map(encode).joined(separator: ",") + "]"
    case .object(let o):
      return "{" + o.keys.sorted().map { quote($0) + ":" + encode(o[$0]!) }.joined(separator: ",")
        + "}"
    }
  }
}

/// Bus selector variants (`variant.ts`): `<kind>-<base64url(JSON params)>`, at most 512 bytes.
enum BusVariant {
  static let maxBytes = 512

  /// Params keep their order (the engine encodes struct fields in declaration order);
  /// `nil` values are omitted like JavaScript `undefined`.
  static func encode(_ kind: String, _ params: KeyValuePairs<String, JSON?>) -> String? {
    let fields = params.compactMap { name, value in
      value.map { BusJSONText.quote(name) + ":" + BusJSONText.encode($0) }
    }
    let json = "{" + fields.joined(separator: ",") + "}"
    let encoded = Data(json.utf8).base64EncodedString()
      .replacingOccurrences(of: "+", with: "-")
      .replacingOccurrences(of: "/", with: "_")
      .replacingOccurrences(of: "=", with: "")
    let variant = "\(kind)-\(encoded)"
    return variant.utf8.count <= maxBytes ? variant : nil
  }
}
