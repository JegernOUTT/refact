import Foundation

/// Pure Bonjour helpers, shared by every platform so they can be tested anywhere.
///
/// The daemon (`refact-app/src/daemon/mdns.rs`) and the standalone engine
/// (`refact-server/src/http.rs`) advertise `_refact-lsp._tcp` with TXT `app=refact`, `path=/`;
/// the daemon adds `auth=required|none`, the engine adds `id=`. Both serve plain HTTP.
enum NearbyRules {
  static let serviceType = "_refact-lsp._tcp"

  enum Kind: Hashable, Sendable {
    case daemon(authRequired: Bool)
    case engine
    case unknown
  }

  /// `nil` when the TXT record names another app.
  static func kind(txt: [String: String]?) -> Kind? {
    guard let txt else { return .unknown }
    guard txt["app"] == "refact" else { return nil }
    switch txt["auth"] {
    case "required": return .daemon(authRequired: true)
    case "none": return .daemon(authRequired: false)
    default: return txt["id"] != nil ? .engine : .unknown
    }
  }

  /// Mirrors `sanitize_mdns_label` so this Mac can recognise the host label its own daemon
  /// advertises (`<label>.local.`).
  static func mdnsLabel(_ hostname: String) -> String {
    let mapped = hostname.unicodeScalars.map { scalar -> Character in
      scalar.isASCII && (CharacterSet.alphanumerics.contains(scalar) || scalar == "-")
        ? Character(String(scalar).lowercased()) : "-"
    }
    return String(mapped).trimmingCharacters(in: CharacterSet(charactersIn: "-"))
  }

  /// A resolved SRV target that is safe to place in a URL authority: DNS letters, digits, hyphens
  /// and dots only, so an advertised name can never inject a path, query or credentials.
  static func hostName(fromTarget target: String) -> String? {
    let host = (target.hasSuffix(".") ? String(target.dropLast()) : target).lowercased()
    guard !host.isEmpty, host.count <= 253,
      host.split(separator: ".", omittingEmptySubsequences: false).allSatisfy({ label in
        (1...63).contains(label.count) && !label.hasPrefix("-") && !label.hasSuffix("-")
          && label.allSatisfy { $0.isASCII && ($0.isLetter || $0.isNumber || $0 == "-") }
      })
    else { return nil }
    return host
  }

  /// Whether a resolved target names this device: localhost, or the label this machine's own
  /// daemon would advertise.
  static func isSameDevice(host: String, localHostname: String) -> Bool {
    if host == "localhost" { return true }
    let label = mdnsLabel(localHostname)
    return !label.isEmpty && host == "\(label).local"
  }

  /// The address a chosen nearby service fills in. This device maps to loopback HTTP; another
  /// device defaults to HTTPS until the user explicitly chooses HTTP.
  static func address(host: String, port: UInt16, sameDevice: Bool) -> String {
    sameDevice ? "http://127.0.0.1:\(port)/" : "https://\(host):\(port)/"
  }
}

#if !os(watchOS)
import Network
import dnssd

/// A `_refact-lsp._tcp` service seen on the local network. Never trusted: choosing one only fills
/// the address field.
struct NearbyServer: Identifiable, Hashable, Sendable {
  let id: String
  let name: String
  let type: String
  let domain: String
  let interfaceIndex: UInt32
  let kind: NearbyRules.Kind
  let loopback: Bool

  var detail: String {
    switch kind {
    case .daemon(true): "Daemon · sign-in required"
    case .daemon(false): "Daemon"
    case .engine: "Engine"
    case .unknown: "Refact"
    }
  }
}

/// The address a resolved service maps to, plus whether it is this device.
struct NearbyAddress: Equatable, Sendable {
  let text: String
  let sameDevice: Bool
}

enum NearbyIssue: LocalizedError, Equatable {
  case denied
  case unresolved
  case timeout
  case dns(Int32)

  var errorDescription: String? {
    switch self {
    case .denied:
      "Local network access is off. Allow Refact under Settings › Privacy & Security › Local Network."
    case .unresolved: "That server didn’t publish a usable address."
    case .timeout: "That server didn’t answer. Make sure it’s still running."
    case .dns(let code): "Bonjour error \(code)."
    }
  }
}

@MainActor
final class NearbyBrowser: ObservableObject {
  enum Status: Equatable {
    case idle
    case searching
    case failed(String)
  }

  static let enabledKey = "refact.connect.nearby.v1"

  @Published private(set) var servers: [NearbyServer] = []
  @Published private(set) var status: Status = .idle
  private var browser: NWBrowser?
  private let discoveryQueue = DispatchQueue(label: "ai.refact.connect.discovery", qos: .utility)

  func start() {
    guard browser == nil else { return }
    status = .searching
    let browser = NWBrowser(
      for: .bonjourWithTXTRecord(type: NearbyRules.serviceType, domain: nil), using: .tcp)
    browser.stateUpdateHandler = { [weak self, weak browser] state in
      DispatchQueue.main.async { [weak self, weak browser] in
        guard let self, let browser, self.browser === browser else { return }
        self.update(state)
      }
    }
    browser.browseResultsChangedHandler = { [weak self, weak browser] results, _ in
      let servers = Self.servers(from: results)
      DispatchQueue.main.async { [weak self, weak browser] in
        guard let self, let browser, self.browser === browser, self.servers != servers else { return }
        self.servers = servers
      }
    }
    self.browser = browser
    browser.start(queue: discoveryQueue)
  }

  func stop() {
    browser?.cancel()
    browser = nil
    servers = []
    status = .idle
  }

  func restart() {
    stop()
    start()
  }

  private func update(_ state: NWBrowser.State) {
    switch state {
    case .failed(let error):
      browser?.cancel()
      browser = nil
      servers = []
      status = .failed(Self.message(error))
    case .waiting(let error):
      servers = []
      status = .failed(Self.message(error))
    case .ready:
      status = .searching
    default:
      break
    }
  }

  nonisolated private static func message(_ error: NWError) -> String {
    if case .dns(let code) = error, code == DNSServiceErrorType(kDNSServiceErr_PolicyDenied) {
      return NearbyIssue.denied.localizedDescription
    }
    return "Nearby search stopped: \(error.localizedDescription)"
  }

  nonisolated private static func servers(from results: Set<NWBrowser.Result>) -> [NearbyServer] {
    results.compactMap { result -> NearbyServer? in
      guard case .service(let name, let type, let domain, let interface) = result.endpoint else {
        return nil
      }
      var txt: [String: String]?
      if case .bonjour(let record) = result.metadata { txt = record.dictionary }
      guard let kind = NearbyRules.kind(txt: txt) else { return nil }
      return NearbyServer(
        id: "\(name)\u{1F}\(type)\u{1F}\(domain)", name: name, type: type, domain: domain,
        interfaceIndex: UInt32(clamping: interface?.index ?? 0), kind: kind,
        loopback: result.interfaces.contains { $0.type == .loopback })
    }.sorted { $0.name.localizedStandardCompare($1.name) == .orderedAscending }
  }

  /// Resolves the SRV record without opening a connection, so nothing is sent to the service.
  nonisolated static func address(of server: NearbyServer) async throws -> NearbyAddress {
    let (target, port) = try await BonjourResolve.run(server)
    guard port > 0, let host = NearbyRules.hostName(fromTarget: target) else {
      throw NearbyIssue.unresolved
    }
    let same = server.loopback || NearbyRules.isSameDevice(host: host, localHostname: localHostname())
    return NearbyAddress(
      text: NearbyRules.address(host: host, port: port, sameDevice: same), sameDevice: same)
  }

  nonisolated private static func localHostname() -> String {
    var buffer = [CChar](repeating: 0, count: 256)
    guard gethostname(&buffer, buffer.count) == 0 else { return "" }
    return String(cString: buffer)
  }
}

/// One `DNSServiceResolve` operation. All state is touched only on `queue`.
private final class BonjourResolve: @unchecked Sendable {
  private let queue = DispatchQueue(label: "ai.refact.connect.resolve")
  private var ref: DNSServiceRef?
  private var continuation: CheckedContinuation<(String, UInt16), Error>?
  private var done = false

  static func run(_ server: NearbyServer, timeout: TimeInterval = 8) async throws -> (String, UInt16)
  {
    let op = BonjourResolve()
    return try await withTaskCancellationHandler {
      try await withCheckedThrowingContinuation { continuation in
        op.queue.async { op.start(server, timeout: timeout, continuation) }
      }
    } onCancel: {
      op.queue.async { op.finish(.failure(CancellationError())) }
    }
  }

  private func start(
    _ server: NearbyServer, timeout: TimeInterval,
    _ continuation: CheckedContinuation<(String, UInt16), Error>
  ) {
    guard !done else {
      continuation.resume(throwing: CancellationError())
      return
    }
    self.continuation = continuation
    let context = Unmanaged.passUnretained(self).toOpaque()
    var created: DNSServiceRef?
    let status = DNSServiceResolve(
      &created, 0, server.interfaceIndex, server.name, server.type, server.domain,
      { _, _, _, error, _, target, port, _, _, context in
        guard let context else { return }
        let op = Unmanaged<BonjourResolve>.fromOpaque(context).takeUnretainedValue()
        if error != DNSServiceErrorType(kDNSServiceErr_NoError) {
          op.finish(.failure(NearbyIssue.dns(error)))
        } else if let target {
          op.finish(.success((String(cString: target), UInt16(bigEndian: port))))
        } else {
          op.finish(.failure(NearbyIssue.unresolved))
        }
      }, context)
    guard status == DNSServiceErrorType(kDNSServiceErr_NoError), let created else {
      finish(.failure(NearbyIssue.dns(status)))
      return
    }
    ref = created
    DNSServiceSetDispatchQueue(created, queue)
    queue.asyncAfter(deadline: .now() + timeout) { [self] in finish(.failure(NearbyIssue.timeout)) }
  }

  /// Runs on `queue`; the callback holds an unretained pointer, so the continuation (which
  /// retains `self` through `run`) is resumed only after the service ref is deallocated.
  private func finish(_ result: Result<(String, UInt16), Error>) {
    guard !done else { return }
    done = true
    if let ref {
      DNSServiceRefDeallocate(ref)
      self.ref = nil
    }
    continuation?.resume(with: result)
    continuation = nil
  }
}
#endif
