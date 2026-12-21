import Foundation

typealias BusReceive = @MainActor @Sendable (BusFrame) throws -> Void
typealias BusCompletion = @MainActor @Sendable (Error?) -> Void

/// A cancellation handle for timers and in-flight requests.
@MainActor final class BusHandle {
  private var onCancel: (() -> Void)?
  private(set) var isCancelled = false

  init(_ onCancel: (() -> Void)? = nil) { self.onCancel = onCancel }

  func cancel() {
    guard !isCancelled else { return }
    isCancelled = true
    let action = onCancel
    onCancel = nil
    action?()
  }
}

/// One event-bus connection: an SSE stream plus control and credit-ack POSTs (`transport.ts`).
@MainActor protocol BusTransport: AnyObject {
  /// `browser.frame` credits are requested only when the transport can acknowledge frames.
  var acknowledgesFrames: Bool { get }
  /// Opens the stream. The task finishes when the stream ends and throws on failure;
  /// cancelling it closes the stream.
  func open(_ receive: @escaping BusReceive) -> Task<Void, Error>
  /// Sends a membership change; the acknowledgment itself arrives on the stream.
  func control(_ request: ControlRequest, completion: @escaping BusCompletion) -> BusHandle
  /// Returns one `browser.frame` credit.
  func ack(_ request: FrameAck, completion: @escaping BusCompletion) -> BusHandle
}

/// Incremental `text/event-stream` decoder with the web limits (`readBusSse`):
/// BOM, CR/LF/CRLF split anywhere, comments, `event`/`data` fields and bounded records.
struct BusSSEParser {
  private var line: [UInt8] = []
  private var data: [String] = []
  private var dataBytes = 0
  private var event = ""
  private var skipLF = false
  private var firstLine = true

  init() { line.reserveCapacity(1024) }

  /// Feeds a chunk and returns the completed `data` records in order.
  mutating func push<S: Sequence>(_ bytes: S) throws -> [String] where S.Element == UInt8 {
    var records: [String] = []
    for byte in bytes {
      if let record = try push(byte) { records.append(record) }
    }
    return records
  }

  mutating func push(_ byte: UInt8) throws -> String? {
    if skipLF {
      skipLF = false
      if byte == 10 { return nil }
    }
    if byte == 10 || byte == 13 {
      skipLF = byte == 13
      return try endLine()
    }
    guard line.count < BusLimits.maxRecordBytes + 6 else {
      throw BusProtocolError(message: "Event bus line exceeds limit")
    }
    line.append(byte)
    return nil
  }

  private mutating func endLine() throws -> String? {
    let offset = firstLine && line.count >= 3 && line[0] == 0xEF && line[1] == 0xBB && line[2] == 0xBF ? 3 : 0
    firstLine = false
    defer { line.removeAll(keepingCapacity: true) }
    if line.count == offset {
      defer {
        data = []
        dataBytes = 0
        event = ""
      }
      guard !data.isEmpty else { return nil }
      if !event.isEmpty && event != "message" {
        throw BusProtocolError(message: "Unexpected SSE event type")
      }
      return data.joined(separator: "\n")
    }
    let bytes = line[offset...]
    guard let raw = String(bytes: bytes, encoding: .utf8) else {
      throw BusProtocolError(message: "Invalid event bus text")
    }
    if raw.hasPrefix(":") { return nil }
    let colon = bytes.firstIndex(of: 58)
    let field = String(decoding: bytes[..<(colon ?? bytes.endIndex)], as: UTF8.self)
    var value = ""
    var valueBytes = 0
    if let colon {
      var start = bytes.index(after: colon)
      if start < bytes.endIndex && bytes[start] == 32 { start = bytes.index(after: start) }
      value = String(decoding: bytes[start...], as: UTF8.self)
      valueBytes = bytes.endIndex - start
    }
    if field == "event" { event = value }
    if field == "data" {
      dataBytes += valueBytes + (data.isEmpty ? 0 : 1)
      if dataBytes > BusLimits.maxRecordBytes {
        throw BusProtocolError(message: "Event bus record exceeds limit")
      }
      data.append(value)
    }
    return nil
  }
}

/// The URLSession transport for `/v1/event-bus` (project) or `/daemon/v1/event-bus` (daemon root).
/// Requests are built by `APIClient` so authentication, origin and redirect policy stay in one place.
@MainActor final class HTTPBusTransport: BusTransport {
  nonisolated let api: APIClient
  nonisolated let daemon: Bool
  let acknowledgesFrames = true

  init(api: APIClient, daemon: Bool) {
    self.api = api
    self.daemon = daemon
  }

  nonisolated func endpoint(_ suffix: String, method: String) throws -> URLRequest {
    var request = try api.request("v1/event-bus" + suffix, method: method)
    if daemon {
      guard let url = request.url, var components = URLComponents(url: url, resolvingAgainstBaseURL: false)
      else { throw BusProtocolError(message: "Invalid event bus address", terminal: true) }
      components.percentEncodedPath = "/daemon/v1/event-bus" + suffix
      request.url = components.url
    }
    request.cachePolicy = .reloadIgnoringLocalAndRemoteCacheData
    return request
  }

  func open(_ receive: @escaping BusReceive) -> Task<Void, Error> {
    let transport = self
    return Task.detached(priority: .userInitiated) {
      try await transport.stream(receive)
    }
  }

  nonisolated func stream(_ receive: @escaping BusReceive) async throws {
    var request = try endpoint("", method: "GET")
    request.setValue("text/event-stream", forHTTPHeaderField: "Accept")
    request.timeoutInterval = TimeInterval(BusLimits.heartbeatDeadlineMs / 1000 + 15)
    let (bytes, response) = try await api.session.bytes(for: request)
    defer { bytes.task.cancel() }
    guard let http = response as? HTTPURLResponse else {
      throw BusProtocolError(message: "Expected an event bus stream", terminal: true)
    }
    guard (200..<300).contains(http.statusCode) else {
      throw BusTransportError(status: http.statusCode, phase: .open)
    }
    guard Self.isEventStream(http.value(forHTTPHeaderField: "Content-Type")) else {
      throw BusProtocolError(message: "Expected an event bus stream", terminal: true)
    }
    var parser = BusSSEParser()
    for try await byte in bytes {
      guard let record = try parser.push(byte) else { continue }
      let frame = try BusWire.decodeRecord(record)
      try await receive(frame)
    }
    try Task.checkCancellation()
  }

  /// `^text/event-stream(?:[;\s]|$)`, case-insensitive.
  nonisolated static func isEventStream(_ contentType: String?) -> Bool {
    guard let contentType else { return false }
    let prefix = "text/event-stream"
    guard contentType.lowercased().hasPrefix(prefix) else { return false }
    guard let next = contentType.dropFirst(prefix.count).first else { return true }
    return next == ";" || next.isWhitespace
  }

  func control(_ request: ControlRequest, completion: @escaping BusCompletion) -> BusHandle {
    let body: Data
    var urlRequest: URLRequest
    do {
      body = Data(try BusWire.encodeControl(request).utf8)
      urlRequest = try endpoint("/control", method: "POST")
    } catch {
      Task { @MainActor in completion(error) }
      return BusHandle()
    }
    urlRequest.setValue("application/json", forHTTPHeaderField: "Accept")
    urlRequest.setValue("application/json", forHTTPHeaderField: "Content-Type")
    urlRequest.httpBody = body
    let expected = request.requestID
    let task = api.session.dataTask(with: urlRequest) { data, response, error in
      let outcome = Self.controlOutcome(data, response, error, expected)
      Task { @MainActor in completion(outcome) }
    }
    task.resume()
    return BusHandle { task.cancel() }
  }

  nonisolated static func controlOutcome(
    _ data: Data?, _ response: URLResponse?, _ error: Error?, _ requestID: Int
  ) -> Error? {
    if let error { return error }
    guard let http = response as? HTTPURLResponse else {
      return BusProtocolError(message: "Invalid event bus acknowledgment")
    }
    guard (200..<300).contains(http.statusCode) else {
      return BusTransportError(status: http.statusCode, phase: .control)
    }
    guard let data, let json = try? JSONDecoder().decode(JSON.self, from: data),
      let ack = BusWire.ack(json), ack.requestID == requestID
    else { return BusProtocolError(message: "Invalid event bus acknowledgment") }
    return nil
  }

  func ack(_ request: FrameAck, completion: @escaping BusCompletion) -> BusHandle {
    var urlRequest: URLRequest
    do {
      let body = Data(try BusWire.encodeFrameAck(request).utf8)
      urlRequest = try endpoint("/ack", method: "POST")
      urlRequest.httpBody = body
    } catch {
      Task { @MainActor in completion(error) }
      return BusHandle()
    }
    urlRequest.setValue("application/json", forHTTPHeaderField: "Content-Type")
    let task = api.session.dataTask(with: urlRequest) { _, response, error in
      var outcome = error
      if outcome == nil {
        let status = (response as? HTTPURLResponse)?.statusCode ?? 0
        if !(200..<300).contains(status) { outcome = BusTransportError(status: status, phase: .ack) }
      }
      let result = outcome
      Task { @MainActor in completion(result) }
    }
    task.resume()
    return BusHandle { task.cancel() }
  }
}
