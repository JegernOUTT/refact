import Foundation

@testable import RefactKit

/// Decodes a JSON literal used as synthetic wire data.
func chatJSON(_ text: String) -> JSON {
  // swiftlint:disable:next force_try
  try! JSONDecoder().decode(JSON.self, from: Data(text.utf8))
}

/// Synthetic `chat.thread` frames; no real chat data.
enum ChatFixture {
  static let chatID = "chat-1"
  static let revision = "rev-1"

  static func thread(_ extra: String = "") -> String {
    """
    {"id":"\(chatID)","title":"T","model":"m","tool_use":"agent",
     "include_project_info":true,"auto_approve_editing_tools":false,
     "auto_approve_dangerous_commands":false\(extra)}
    """
  }

  static func snapshot(
    seq: Int, messages: String = "[]", start: Int = 0, revision: String = revision,
    runtime: String = #"{"state":"idle","paused":false,"error":null,"queue_size":0,"pause_reasons":[],"queued_items":[]}"#,
    extra: String = ""
  ) -> ChatFrame {
    ChatFrame(
      type: "snapshot",
      payload: chatJSON(
        """
        {"chat_id":"\(chatID)","seq":"\(seq)","type":"snapshot","thread":\(thread()),
         "runtime":\(runtime),"messages":\(messages),"background_agents":[],
         "history":{"start":\(start),"revision":"\(revision)"}\(extra)}
        """))
  }

  static func delta(_ seq: Int, _ type: String, _ fields: String = "") -> ChatFrame {
    let body = fields.isEmpty ? "" : ",\(fields)"
    return ChatFrame(
      type: "delta",
      payload: chatJSON(#"{"chat_id":"\#(chatID)","seq":"\#(seq)","type":"\#(type)"\#(body)}"#))
  }

  static func user(_ id: String, _ text: String) -> String {
    #"{"role":"user","message_id":"\#(id)","content":"\#(text)"}"#
  }

  static func assistant(_ id: String, _ text: String, calls: String? = nil, usage: String? = nil)
    -> String
  {
    var fields = #""role":"assistant","message_id":"\#(id)","content":"\#(text)""#
    if let calls { fields += #","tool_calls":\#(calls)"# }
    if let usage { fields += #","usage":\#(usage)"# }
    return "{\(fields)}"
  }

  static func call(_ id: String, _ name: String = "python") -> String {
    #"{"id":"\#(id)","type":"function","function":{"name":"\#(name)","arguments":"{}"}}"#
  }
}

/// Deterministic URL loading for `APIClient`, routed by the per-test bearer token.
final class ChatStubProtocol: URLProtocol, @unchecked Sendable {
  struct Reply: Sendable {
    var status = 200
    var body: JSON?
    var delay: TimeInterval = 0
    var gate: DispatchGroup?
  }

  struct Seen: Sendable {
    let method: String
    let path: String
    let query: [String: String]
    let body: JSON?
  }

  typealias Handler = @Sendable (Seen) -> Reply

  private static let lock = NSLock()
  nonisolated(unsafe) private static var handlers: [String: Handler] = [:]
  nonisolated(unsafe) private static var seen: [String: [Seen]] = [:]

  static func register(_ token: String, _ handler: @escaping Handler) {
    lock.withLock {
      handlers[token] = handler
      seen[token] = []
    }
  }

  static func requests(_ token: String) -> [Seen] { lock.withLock { seen[token] ?? [] } }

  override class func canInit(with request: URLRequest) -> Bool { true }
  override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }

  override func startLoading() {
    let request = self.request
    let token = (request.value(forHTTPHeaderField: "Authorization") ?? "")
      .replacingOccurrences(of: "Bearer ", with: "")
    var data = request.httpBody
    if data == nil, let stream = request.httpBodyStream {
      var buffer = Data()
      stream.open()
      var chunk = [UInt8](repeating: 0, count: 4096)
      while stream.hasBytesAvailable {
        let read = stream.read(&chunk, maxLength: chunk.count)
        if read <= 0 { break }
        buffer.append(chunk, count: read)
      }
      stream.close()
      data = buffer
    }
    guard let url = request.url else { return }
    let items = URLComponents(url: url, resolvingAgainstBaseURL: false)?.queryItems ?? []
    let seen = Seen(
      method: request.httpMethod ?? "GET", path: url.path,
      query: Dictionary(items.map { ($0.name, $0.value ?? "") }, uniquingKeysWith: { a, _ in a }),
      body: data.flatMap { $0.isEmpty ? nil : try? JSONDecoder().decode(JSON.self, from: $0) })
    let handler = Self.lock.withLock { () -> Handler? in
      Self.seen[token, default: []].append(seen)
      return Self.handlers[token]
    }
    let reply = handler?(seen) ?? Reply(status: 599)
    let respond: @Sendable () -> Void = { [weak self] in
      guard let self else { return }
      let body = reply.body.flatMap { try? JSONEncoder().encode($0) } ?? Data()
      let response = HTTPURLResponse(
        url: url, statusCode: reply.status, httpVersion: "HTTP/1.1",
        headerFields: ["Content-Type": "application/json"])!
      self.client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
      self.client?.urlProtocol(self, didLoad: body)
      self.client?.urlProtocolDidFinishLoading(self)
    }
    if let gate = reply.gate {
      gate.notify(queue: .global(), execute: respond)
    } else if reply.delay > 0 {
      DispatchQueue.global().asyncAfter(deadline: .now() + reply.delay, execute: respond)
    } else {
      respond()
    }
  }

  override func stopLoading() {}
}

/// A store wired to a controllable frame stream and stubbed HTTP.
@MainActor
final class ChatHarness {
  let token = UUID().uuidString
  let store: ChatStore
  let continuation: AsyncThrowingStream<ChatFrame, Error>.Continuation
  private(set) var refreshes: [Bool] = []
  private var runner: Task<Void, Never>?

  init(_ handler: @escaping ChatStubProtocol.Handler = { _ in .init(status: 404) }) {
    ChatStubProtocol.register(token, handler)
    let config = URLSessionConfiguration.ephemeral
    config.protocolClasses = [ChatStubProtocol.self]
    let api = APIClient(
      baseURL: URL(string: "http://localhost:8001/")!, token: token,
      session: URLSession(configuration: config))
    let (stream, continuation) = AsyncThrowingStream<ChatFrame, Error>.makeStream()
    self.continuation = continuation
    var refresh: (Bool) -> Void = { _ in }
    store = ChatStore(
      api: api, chatID: ChatFixture.chatID, subscribe: { stream }, refresh: { refresh($0) })
    store.streamFlushDelay = .zero
    store.historyRetryDelay = .milliseconds(20)
    refresh = { [weak self] in self?.refreshes.append($0) }
  }

  var requests: [ChatStubProtocol.Seen] { ChatStubProtocol.requests(token) }

  func start() { runner = Task { await store.run() } }

  func send(_ frame: ChatFrame) async {
    continuation.yield(frame)
    await settle()
  }

  /// Lets the run loop and in-flight loads make progress.
  func settle(_ rounds: Int = 20) async {
    for _ in 0..<rounds { await Task.yield() }
  }

  func until(_ timeout: Duration = .seconds(3), _ condition: () -> Bool) async -> Bool {
    let deadline = ContinuousClock.now + timeout
    while !condition() {
      if ContinuousClock.now >= deadline { return false }
      try? await Task.sleep(for: .milliseconds(5))
    }
    return true
  }

  func stop() async {
    continuation.finish()
    await runner?.value
  }
}
