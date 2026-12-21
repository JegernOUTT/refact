import Foundation
import Testing

@testable import RefactKit

@Suite("Event bus wire v1")
struct BusProtocolTests {
  typealias F = BusFixtures

  @Test("GUI golden corpus equals the engine corpus")
  func goldenCorporaMatch() throws {
    #expect(try F.golden(gui: true) == F.golden())
  }

  @Test("every engine golden topic, record and control validates")
  func goldenRecords() throws {
    let golden = try F.golden()
    let topics = golden["topics"].array
    #expect(topics.count == BusTopics.scopes.count)
    for topic in topics {
      let name = try #require(topic["topic"].string)
      #expect(BusTopics.isTopic(name), "\(name)")
      let expected: BusScopeKind? =
        switch topic["scope"].string {
        case "project": .project
        case "chat": .chat
        case "resource": .resource
        case "chat_resource": .chatResource
        case "daemon": .daemon
        default: nil
        }
      #expect(BusTopics.scopes[name] == expected, "\(name)")
    }
    let records = golden["records"].array
    #expect(records.count == 89)
    for record in records {
      let frame = try BusWire.parseFrame(record)
      switch frame {
      case .data(let data):
        #expect(data.topic == record["topic"].string)
        #expect(data.type.rawValue == record["type"].string)
        #expect(String(data.seq) == record["seq"].string)
        #expect(data.epoch == record["epoch"].string)
        #expect(data.payload == record["payload"])
        #expect(F.scopeJSON(data.key.scope) == record["scope"])
      case .hello(let hello):
        #expect(record["type"] == .string("hello"))
        #expect(hello.connectionID == record["payload"]["connection_id"].string)
      case .heartbeat: #expect(record["type"] == .string("heartbeat"))
      case .subscriptionAck: #expect(record["type"] == .string("subscription_ack"))
      case .topicError(let error):
        #expect(record["type"] == .string("topic_error"))
        #expect(F.scopeJSON(error.key.scope) == record["payload"]["scope"])
      case .closing(let code): #expect(record["payload"]["code"].string == code)
      }
    }
    let expected = [
      #"{"connection_id":"00000000-0000-4000-8000-000000000001","request_id":1,"replace":[{"topic":"workspace.roots","scope":{"kind":"project","project_id":"project-fixture"}},{"topic":"chat.thread","scope":{"kind":"project","project_id":"project-fixture","chat_id":"chat-fixture"},"cursor":{"epoch":"a","seq":"18446744073709551615"}}]}"#,
      #"{"connection_id":"00000000-0000-4000-8000-000000000001","request_id":2,"reset":[{"topic":"chat.thread","scope":{"kind":"project","project_id":"project-fixture","chat_id":"chat-fixture"}}]}"#,
    ]
    let controls = golden["controls"].array
    #expect(controls.count == expected.count)
    for (control, text) in zip(controls, expected) {
      let encoded = try BusWire.encodeControl(try Self.request(control))
      #expect(encoded == text)
      #expect(F.json(encoded) == control)
    }
  }

  static func request(_ value: JSON) throws -> ControlRequest {
    func key(_ value: JSON) throws -> TopicKey {
      let topic = try #require(value["topic"].string)
      return TopicKey(topic: topic, scope: try #require(BusWire.scope(topic, value["scope"])))
    }
    var request = ControlRequest(
      connectionID: try #require(value["connection_id"].string),
      requestID: try #require(value["request_id"].int))
    if value.object["replace"] != nil {
      request.replace = try value["replace"].array.map { interest in
        let cursor = interest.object["cursor"].map {
          BusCursor(epoch: $0["epoch"].string ?? "", seq: UInt64($0["seq"].string ?? "") ?? 0)
        }
        return BusInterest(key: try key(interest), cursor: cursor, credits: interest["credits"].int)
      }
    }
    if value.object["reset"] != nil { request.reset = try value["reset"].array.map(key) }
    return request
  }

  static func delta(seq: JSON, extra: [String: JSON] = [:]) -> JSON {
    var fields: [String: JSON] = [
      "v": .number(1), "topic": .string("workspace.roots"),
      "scope": .object(["kind": .string("project"), "project_id": .string("test")]),
      "seq": seq, "type": .string("delta"), "subscription_revision": .number(1),
      "epoch": .string("e"), "payload": .object([:]),
    ]
    fields.merge(extra) { $1 }
    return .object(fields)
  }

  @Test(
    "rejects a noncanonical sequence",
    arguments: [
      JSON.number(0), .number(12), .string("01"), .string("+2"), .string("1.0"),
      .string("18446744073709551616"), .string(""), .string("-1"),
    ])
  func noncanonicalSequence(seq: JSON) {
    #expect(throws: BusProtocolError(message: "Invalid event bus frame")) {
      try BusWire.parseFrame(Self.delta(seq: seq))
    }
  }

  @Test("accepts the maximum 64-bit sequence")
  func maximumSequence() throws {
    let frame = try BusWire.parseFrame(Self.delta(seq: .string("18446744073709551615")))
    guard case .data(let data) = frame else { Issue.record("expected data"); return }
    #expect(data.seq == UInt64.max)
  }

  @Test("rejects a mismatched scope, absent payload, unsafe revision and unsupported version")
  func rejectsInvalidRecords() {
    let invalid = BusProtocolError(message: "Invalid event bus frame")
    #expect(throws: invalid) {
      try BusWire.parseFrame(Self.delta(seq: .string("1"), extra: ["scope": .object(["kind": .string("daemon")])]))
    }
    #expect(throws: invalid) {
      try BusWire.parseFrame(Self.delta(seq: .string("1"), extra: ["subscription_revision": .number(9_007_199_254_740_992)]))
    }
    #expect(throws: invalid) {
      try BusWire.parseFrame(Self.delta(seq: .string("1"), extra: ["payload_missing": .bool(true)]))
    }
    var noPayload = Self.delta(seq: .string("1")).object
    noPayload["payload"] = nil
    #expect(throws: invalid) { try BusWire.parseFrame(.object(noPayload)) }
    #expect(throws: BusProtocolError(message: "Unsupported event bus protocol version", terminal: true)) {
      try BusWire.parseFrame(Self.delta(seq: .string("1"), extra: ["v": .number(2)]))
    }
    #expect(throws: invalid) {
      try BusWire.parseFrame(Self.delta(seq: .string("1"), extra: ["topic": .string("unknown.topic")]))
    }
  }

  @Test("validates chat persistence as live chat-scoped state")
  func persistence() throws {
    let key = F.chat("chat-a", topic: "chat.persistence")
    let payload = F.json(
      #"{"status":"failed","reason":"source_conflict","incarnation":"a","live_version":4,"saved_version":3,"pending_since":100}"#)
    guard case .data(let frame) = F.record(key, "snapshot", "1", 1, payload) else {
      Issue.record("expected data")
      return
    }
    #expect(frame.payload == payload)
    var future = payload.object
    future["saved_version"] = .number(5)
    #expect(!BusWire.isChatPersistence(.object(future)))
    #expect(BusWire.isChatPersistence(F.json(
      #"{"status":"saved","incarnation":"a","live_version":4,"saved_version":4,"pending_since":null}"#)))
    #expect(!BusWire.isChatPersistence(F.json(
      #"{"status":"pending","incarnation":"a","live_version":4,"saved_version":4,"pending_since":1}"#)))
    #expect(throws: BusProtocolError.self) {
      try BusWire.parseFrame(
        .object([
          "v": .number(1), "topic": .string("chat.persistence"),
          "scope": .object(["kind": .string("project"), "project_id": .string("test")]),
          "epoch": .string("a"), "seq": .string("1"), "subscription_revision": .number(1),
          "type": .string("snapshot"), "payload": payload,
        ]))
    }
    #expect(!cacheBusProjection(key))
  }

  @Test func collaborationOnlyAcceptsScopedInvalidations() throws {
    let key = F.chat("a", topic: "chat.collaboration")
    #expect(!cacheBusProjection(key))
    #expect(BusAccount(id: "m", role: "user").canSubscribe(key.topic))
    #expect(!BusWire.scopeMatchesTopic(key.topic, ["kind": .string("project"), "project_id": .string("p")]))
    #expect(BusWire.isCollaborationSignal(F.json(#"{"revision":null,"presence":0}"#)))
    for invalid in [#"{"revision":1}"#, #"{"revision":0,"presence":-1}"#,
      #"{"revision":1.5,"presence":0}"#, #"{"revision":0,"presence":0,"message":"text"}"#] {
      #expect(!BusWire.isCollaborationSignal(F.json(invalid)))
    }
  }

  @Test("matches scope selectors per topic family")
  func scopes() {
    let project: [String: JSON] = ["kind": .string("project"), "project_id": .string("p")]
    func with(_ extra: [String: JSON]) -> [String: JSON] { project.merging(extra) { $1 } }
    #expect(BusWire.scopeMatchesTopic("workspace.roots", project))
    #expect(!BusWire.scopeMatchesTopic("workspace.roots", with(["chat_id": .string("c")])))
    #expect(BusWire.scopeMatchesTopic("history.list", with(["variant": .string("v"), "resource_id": .string("u")])))
    #expect(!BusWire.scopeMatchesTopic("tasks.list", with(["variant": .string("v")])))
    #expect(BusWire.scopeMatchesTopic("agents.status", with(["chat_id": .string("c")])))
    #expect(!BusWire.scopeMatchesTopic("chat.thread", project))
    #expect(!BusWire.scopeMatchesTopic("chat.thread", with(["chat_id": .string("")])))
    #expect(BusWire.scopeMatchesTopic("jobs.status", with(["chat_id": .string("c"), "resource_id": .string("r")])))
    #expect(BusWire.scopeMatchesTopic("python.workspace", with(["chat_id": .string("c")])))
    #expect(!BusWire.scopeMatchesTopic("python.workspace", project))
    #expect(BusWire.scopeMatchesTopic("apps.views", with(["chat_id": .string("c"), "variant": .string("v")])))
    #expect(BusWire.scopeMatchesTopic("exec.process", with(["resource_id": .string("r"), "variant": .string("raw")])))
    #expect(!BusWire.scopeMatchesTopic("exec.process", with(["resource_id": .string("r"), "variant": .string("x")])))
    #expect(BusWire.scopeMatchesTopic("daemon.projects", ["kind": .string("daemon")]))
    #expect(!BusWire.scopeMatchesTopic("daemon.projects", project))
    #expect(BusWire.scopeMatchesTopic("browser.frame", with(["resource_id": .string("tab")])))
  }

  // MARK: SSE

  @Test("parses SSE split at every byte, including BOM, UTF-8, CRLF, comments and fields")
  func sseEveryByte() throws {
    let frame = F.record(F.roots, "snapshot", "0", 1, F.json(#"{"label":"café 🐸"}"#))
    let record = #"{"v":1,"topic":"workspace.roots","scope":{"kind":"project","project_id":"test"},"epoch":"a","seq":"0","subscription_revision":1,"type":"snapshot","payload":{"label":"café 🐸"}}"#
    let text = "\u{FEFF}: comment\r\nevent: message\r\ndata: " + record + "\r\n\r\n"
    var parser = BusSSEParser()
    var records: [String] = []
    for byte in Array(text.utf8) { records += try parser.push([byte]) }
    #expect(records == [record])
    #expect(try BusWire.decodeRecord(records[0]) == frame)
  }

  @Test("joins multi-line data, accepts CR-only lines and ignores unknown fields")
  func sseFields() throws {
    var parser = BusSSEParser()
    let records = try parser.push(Array("id: 7\rdata:a\rdata: b\rretry: 10\r\rdata\r\r".utf8))
    #expect(records == ["a\nb", ""])
  }

  @Test("rejects non-message SSE events and invalid UTF-8")
  func sseRejects() {
    var parser = BusSSEParser()
    #expect(throws: BusProtocolError(message: "Unexpected SSE event type")) {
      _ = try parser.push(Array("event: ping\ndata: {}\n\n".utf8))
    }
    var invalid = BusSSEParser()
    #expect(throws: BusProtocolError.self) { _ = try invalid.push([100, 97, 116, 97, 58, 0xC3, 0x28, 10]) }
  }

  @Test("rejects oversized records even when multiple data lines fit independently")
  func sseRecordLimit() {
    let half = String(repeating: "é", count: BusLimits.maxRecordBytes / 4)
    var parser = BusSSEParser()
    #expect(throws: BusProtocolError(message: "Event bus record exceeds limit")) {
      _ = try parser.push(Array("data: \(half)\ndata: \(half)\n\n".utf8))
    }
    var long = BusSSEParser()
    #expect(throws: BusProtocolError(message: "Event bus line exceeds limit")) {
      _ = try long.push(Array(repeating: 97, count: BusLimits.maxRecordBytes + 7))
    }
  }

  @Test("accepts only text/event-stream responses")
  func contentType() {
    #expect(HTTPBusTransport.isEventStream("text/event-stream"))
    #expect(HTTPBusTransport.isEventStream("Text/Event-Stream; charset=utf-8"))
    #expect(HTTPBusTransport.isEventStream("text/event-stream charset"))
    #expect(!HTTPBusTransport.isEventStream("text/event-streams"))
    #expect(!HTTPBusTransport.isEventStream("application/json"))
    #expect(!HTTPBusTransport.isEventStream(nil))
  }

  // MARK: Controls and credits

  @Test("validates credits, cursors, duplicates and control size")
  func controlValidation() throws {
    let frame = TopicKey(topic: "browser.frame", scope: .project(projectID: "t", resourceID: "tab"))
    let status = TopicKey(topic: "browser.status", scope: .project(projectID: "t"))
    func control(_ interests: [BusInterest]) throws -> String {
      try BusWire.encodeControl(ControlRequest(connectionID: "c", requestID: 1, replace: interests))
    }
    #expect(try control([BusInterest(key: frame, credits: 4)]).contains(#""credits":4"#))
    for bad in [
      [BusInterest(key: frame, credits: 0)], [BusInterest(key: frame, credits: 5)],
      [BusInterest(key: status, credits: 1)],
      [BusInterest(key: status, cursor: BusCursor(epoch: "", seq: 1))],
      [BusInterest(key: status), BusInterest(key: status)],
      [BusInterest(key: TopicKey(topic: "chat.thread", scope: .project(projectID: "t")))],
    ] {
      #expect(throws: BusProtocolError.self) { try control(bad) }
    }
    #expect(throws: BusProtocolError.self) {
      try BusWire.encodeControl(ControlRequest(connectionID: "c", requestID: 1))
    }
    let many = (0..<129).map {
      BusInterest(key: TopicKey(topic: "task.detail", scope: .project(projectID: "t", resourceID: "r\($0)")))
    }
    #expect(throws: BusProtocolError.self) { try control(many) }
    let wide = (0..<128).map {
      BusInterest(
        key: TopicKey(
          topic: "task.detail",
          scope: .project(projectID: "t", resourceID: String(repeating: "r", count: 300) + "\($0)")))
    }
    #expect(throws: BusProtocolError(message: "Event bus control exceeds limit", terminal: true)) {
      try control(wide)
    }
  }

  @Test("encodes frame acks next to the key and rejects other topics")
  func frameAcks() throws {
    let frame = TopicKey(topic: "browser.frame", scope: .project(projectID: "test", resourceID: "tab-a"))
    #expect(
      try BusWire.encodeFrameAck(FrameAck(connectionID: "c", key: frame, seq: 9))
        == #"{"connection_id":"c","topic":"browser.frame","scope":{"kind":"project","project_id":"test","resource_id":"tab-a"},"seq":"9"}"#
    )
    #expect(throws: BusProtocolError.self) {
      try BusWire.encodeFrameAck(
        FrameAck(connectionID: "c", key: TopicKey(topic: "browser.status", scope: .project(projectID: "t")), seq: 1))
    }
    #expect(throws: BusProtocolError.self) {
      try BusWire.encodeFrameAck(FrameAck(connectionID: "", key: frame, seq: 1))
    }
  }

  @Test("escapes JSON text like JavaScript")
  func jsonText() {
    #expect(BusJSONText.quote("a\"b\\c\n\u{01}é/") == #""a\"b\\c\n\u0001é/""#)
    #expect(BusJSONText.number(5) == "5")
    #expect(BusJSONText.number(0.5) == "0.5")
  }

  // MARK: Variants

  @Test("matches the engine variant encoder byte for byte")
  func variants() {
    #expect(
      EventBus.variant("diff", ["path": .string("src/main.rs"), "staged": .bool(true)])
        == "diff-eyJwYXRoIjoic3JjL21haW4ucnMiLCJzdGFnZWQiOnRydWV9")
    #expect(
      EventBus.variant("search", ["q": .string("ünïcode ✓ \"quoted\"\n"), "limit": .number(5)])
        == "search-eyJxIjoiw7xuw69jb2RlIOKckyBcInF1b3RlZFwiXG4iLCJsaW1pdCI6NX0")
    let omitted = EventBus.variant("diff", ["path": .string("src/main.rs"), "staged": nil])
    #expect(omitted == EventBus.variant("diff", ["path": .string("src/main.rs")]))
    #expect(omitted?.allSatisfy { $0.isLetter || $0.isNumber || $0 == "-" || $0 == "_" } == true)
    #expect(EventBus.variant("diff", ["path": .string(String(repeating: "x", count: 512))]) == nil)
  }

  // MARK: Accounts

  @Test("scopes topics by account role like topic_access")
  func accounts() {
    let member = BusAccount(
      whoami: F.json(#"{"mode":"on","caller":{"kind":"account","account":{"id":"u1","username":"m","role":"user"}}}"#))
    let admin = BusAccount(
      whoami: F.json(#"{"mode":"on","caller":{"kind":"owner","account":{"id":"a1","username":"o","role":"admin"}}}"#))
    #expect(BusAccount(whoami: F.json(#"{"mode":"off","caller":{"kind":"owner","account":null}}"#)) == nil)
    #expect(member == BusAccount(id: "u1", role: "user"))
    #expect(member?.canSubscribe("history.list") == true)
    #expect(member?.canSubscribe("chat.thread") == true)
    #expect(member?.canSubscribe("daemon.projects") == false)
    #expect(member?.canSubscribe("browser.frame") == false)
    #expect(member?.ownResourceID == "u1")
    #expect(admin?.canSubscribe("browser.frame") == true)
    #expect(admin?.canSubscribe("daemon.settings") == false)
    #expect(admin?.canSubscribe("browser.selection") == false)
    #expect(admin?.ownResourceID == nil)
  }

  // MARK: HTTP transport

  @Test("authenticates every endpoint through APIClient without secrets in URL or body")
  @MainActor func endpoints() throws {
    let project = APIClient(baseURL: URL(string: "https://example.test/p/proj_1/")!, token: "secret")
    let bus = HTTPBusTransport(api: project, daemon: false)
    let open = try bus.endpoint("", method: "GET")
    #expect(open.url?.absoluteString == "https://example.test/p/proj_1/v1/event-bus")
    #expect(open.value(forHTTPHeaderField: "Authorization") == "Bearer secret")
    #expect(open.cachePolicy == .reloadIgnoringLocalAndRemoteCacheData)
    #expect(try bus.endpoint("/control", method: "POST").url?.absoluteString
      == "https://example.test/p/proj_1/v1/event-bus/control")
    #expect(try bus.endpoint("/ack", method: "POST").url?.absoluteString
      == "https://example.test/p/proj_1/v1/event-bus/ack")
    let daemon = HTTPBusTransport(api: project, daemon: true)
    let root = try daemon.endpoint("/control", method: "POST")
    #expect(root.url?.absoluteString == "https://example.test/daemon/v1/event-bus/control")
    #expect(root.value(forHTTPHeaderField: "Authorization") == "Bearer secret")
    let local = HTTPBusTransport(api: APIClient(baseURL: URL(string: "http://127.0.0.1:8001/")!), daemon: false)
    #expect(try local.endpoint("", method: "GET").url?.absoluteString == "http://127.0.0.1:8001/v1/event-bus")
    #expect(!(try BusWire.encodeControl(ControlRequest(connectionID: "c", requestID: 1, replace: [])).contains("secret")))
  }

  @Test("accepts only the matching control acknowledgment")
  func controlOutcome() {
    let url = URL(string: "https://example.test/v1/event-bus/control")!
    let ok = HTTPURLResponse(url: url, statusCode: 200, httpVersion: nil, headerFields: nil)
    let denied = HTTPURLResponse(url: url, statusCode: 403, httpVersion: nil, headerFields: nil)
    let body = Data(#"{"request_id":3,"subscription_revision":7}"#.utf8)
    #expect(HTTPBusTransport.controlOutcome(body, ok, nil, 3) == nil)
    #expect(HTTPBusTransport.controlOutcome(body, ok, nil, 4) as? BusProtocolError
      == BusProtocolError(message: "Invalid event bus acknowledgment"))
    #expect(HTTPBusTransport.controlOutcome(body, denied, nil, 3) as? BusTransportError
      == BusTransportError(status: 403, phase: .control))
  }
}
