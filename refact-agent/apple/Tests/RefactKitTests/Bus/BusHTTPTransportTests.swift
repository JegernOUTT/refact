import Foundation
import Testing

@testable import RefactKit

/// Serves canned HTTP replies to a private URLSession so the real transport runs without a network.
final class BusStubURLProtocol: URLProtocol, @unchecked Sendable {
  struct Reply {
    var status = 200
    var headers: [String: String] = [:]
    var chunks: [Data] = []
  }

  private static let lock = NSLock()
  nonisolated(unsafe) private static var replies: [String: Reply] = [:]
  nonisolated(unsafe) private static var seen: [String: [(request: URLRequest, body: Data)]] = [:]

  static func serve(_ url: String, _ reply: Reply) {
    lock.lock()
    replies[url] = reply
    lock.unlock()
  }

  static func requests(_ url: String) -> [(request: URLRequest, body: Data)] {
    lock.lock()
    defer { lock.unlock() }
    return seen[url] ?? []
  }

  static func session() -> URLSession {
    let config = URLSessionConfiguration.ephemeral
    config.protocolClasses = [BusStubURLProtocol.self]
    return URLSession(configuration: config)
  }

  override class func canInit(with request: URLRequest) -> Bool { request.url?.host == "bus.stub" }
  override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }

  override func startLoading() {
    let url = request.url!.absoluteString
    var body = request.httpBody ?? Data()
    if let stream = request.httpBodyStream {
      stream.open()
      var buffer = [UInt8](repeating: 0, count: 4096)
      while stream.hasBytesAvailable {
        let count = stream.read(&buffer, maxLength: buffer.count)
        if count <= 0 { break }
        body.append(buffer, count: count)
      }
      stream.close()
    }
    Self.lock.lock()
    Self.seen[url, default: []].append((request, body))
    let reply = Self.replies[url] ?? Reply(status: 404)
    Self.lock.unlock()
    let response = HTTPURLResponse(
      url: request.url!, statusCode: reply.status, httpVersion: "HTTP/1.1", headerFields: reply.headers)!
    client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
    for chunk in reply.chunks { client?.urlProtocol(self, didLoad: chunk) }
    client?.urlProtocolDidFinishLoading(self)
  }

  override func stopLoading() {}
}

@MainActor final class BusFrameBox {
  var frames: [BusFrame] = []
}

@Suite("Event bus HTTP transport")
@MainActor struct BusHTTPTransportTests {
  typealias F = BusFixtures

  func transport(_ project: String, daemon: Bool = false) -> HTTPBusTransport {
    let api = APIClient(
      baseURL: URL(string: "https://bus.stub/p/\(project)/")!, token: "secret", session: BusStubURLProtocol.session())
    return HTTPBusTransport(api: api, daemon: daemon)
  }

  static let hello = #"{"v":1,"topic":"_bus","type":"hello","payload":{"connection_id":"c1","identity":{"kind":"worker","instance_id":"w","project_id":"t1"},"heartbeat_interval_ms":15000,"heartbeat_deadline_ms":45000}}"#

  @Test("streams SSE frames through URLSession with auth and the event-stream accept header")
  func streamsFrames() async throws {
    let url = "https://bus.stub/p/t1/v1/event-bus"
    let text = ": ready\r\n\r\ndata: \(Self.hello)\r\n\r\ndata: {\"v\":1,\"topic\":\"_bus\",\"type\":\"heartbeat\",\"payload\":{}}\n\n"
    let bytes = Array(text.utf8)
    BusStubURLProtocol.serve(
      url,
      .init(
        headers: ["Content-Type": "text/event-stream; charset=utf-8"],
        chunks: stride(from: 0, to: bytes.count, by: 7).map { Data(bytes[$0..<min(bytes.count, $0 + 7)]) }))
    let box = BusFrameBox()
    try await transport("t1").stream { frame in box.frames.append(frame) }
    #expect(box.frames.count == 2)
    #expect(box.frames.last == F.heartbeat)
    guard case .hello(let hello)? = box.frames.first else {
      Issue.record("expected hello")
      return
    }
    #expect(hello.connectionID == "c1")
    let request = try #require(BusStubURLProtocol.requests(url).first?.request)
    #expect(request.value(forHTTPHeaderField: "Accept") == "text/event-stream")
    #expect(request.value(forHTTPHeaderField: "Authorization") == "Bearer secret")
    #expect(request.httpMethod == "GET")
  }

  @Test("maps open failures to transport and terminal protocol errors")
  func openFailures() async {
    BusStubURLProtocol.serve("https://bus.stub/p/t2/v1/event-bus", .init(status: 401))
    await #expect(throws: BusTransportError(status: 401, phase: .open)) {
      try await transport("t2").stream { _ in }
    }
    BusStubURLProtocol.serve(
      "https://bus.stub/p/t3/v1/event-bus", .init(headers: ["Content-Type": "application/json"], chunks: [Data("{}".utf8)]))
    await #expect(throws: BusProtocolError(message: "Expected an event bus stream", terminal: true)) {
      try await transport("t3").stream { _ in }
    }
    BusStubURLProtocol.serve(
      "https://bus.stub/p/t4/v1/event-bus",
      .init(headers: ["Content-Type": "text/event-stream"], chunks: [Data("data: {\"v\":2}\n\n".utf8)]))
    await #expect(throws: BusProtocolError(message: "Unsupported event bus protocol version", terminal: true)) {
      try await transport("t4").stream { _ in }
    }
  }

  @Test("posts byte-exact controls and frame acks next to the stream endpoint")
  func controlAndAck() async throws {
    let control = "https://bus.stub/p/t5/v1/event-bus/control"
    let ack = "https://bus.stub/p/t5/v1/event-bus/ack"
    BusStubURLProtocol.serve(
      control,
      .init(headers: ["Content-Type": "application/json"], chunks: [Data(#"{"request_id":1,"subscription_revision":1}"#.utf8)]))
    BusStubURLProtocol.serve(ack, .init(status: 204))
    let bus = transport("t5")
    let request = ControlRequest(connectionID: "c1", requestID: 1, replace: [BusInterest(key: F.roots)])
    let controlError: Error?? = await withCheckedContinuation { continuation in
      _ = bus.control(request) { error in continuation.resume(returning: error) }
    }
    #expect(controlError! == nil)
    let sent = try #require(BusStubURLProtocol.requests(control).first)
    #expect(String(decoding: sent.body, as: UTF8.self) == (try BusWire.encodeControl(request)))
    #expect(sent.request.httpMethod == "POST")
    #expect(sent.request.value(forHTTPHeaderField: "Content-Type") == "application/json")
    #expect(sent.request.value(forHTTPHeaderField: "Authorization") == "Bearer secret")
    #expect(!String(decoding: sent.body, as: UTF8.self).contains("secret"))
    let frame = TopicKey(topic: "browser.frame", scope: .project(projectID: "t5", resourceID: "tab"))
    let ackError: Error?? = await withCheckedContinuation { continuation in
      _ = bus.ack(FrameAck(connectionID: "c1", key: frame, seq: 9)) { error in continuation.resume(returning: error) }
    }
    #expect(ackError! == nil)
    let acked = try #require(BusStubURLProtocol.requests(ack).first)
    #expect(F.json(String(decoding: acked.body, as: UTF8.self))["seq"] == .string("9"))
    let missing = TopicKey(topic: "browser.frame", scope: .project(projectID: "t6", resourceID: "tab"))
    let refused: Error?? = await withCheckedContinuation { continuation in
      _ = transport("t6").ack(FrameAck(connectionID: "c1", key: missing, seq: 1)) { error in
        continuation.resume(returning: error)
      }
    }
    #expect(refused! as? BusTransportError == BusTransportError(status: 404, phase: .ack))
  }

  @Test("routes the daemon bus to the server root")
  func daemonRoot() async throws {
    let url = "https://bus.stub/daemon/v1/event-bus"
    BusStubURLProtocol.serve(url, .init(headers: ["Content-Type": "text/event-stream"], chunks: []))
    try await transport("t7", daemon: true).stream { _ in }
    #expect(BusStubURLProtocol.requests(url).count == 1)
  }
}
