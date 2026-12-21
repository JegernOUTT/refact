import Foundation
import Network
import Observation

/// Both preferences travel in one replacement context, never as a queue of stale updates.
struct CompanionSnapshot: Equatable {
  static let allowedCategories: Set<String> = ["questions", "turns", "reports", "failures", "approvals"]
  let servers: [SavedServer]
  let categories: Set<String>?

  init(addresses: [String], categories: Set<String>?) {
    var seen = Set<URL>()
    servers = addresses.prefix(ConnectHistory.limit).compactMap { address in
      guard address.utf8.count <= 2048,
        let url = try? APIClient.validatedURL(address), url.absoluteString == address,
        let host = url.host(percentEncoded: false), Self.canShare(host), seen.insert(url).inserted
      else { return nil }
      return SavedServer(url: url, name: nil)
    }
    self.categories = categories?.intersection(Self.allowedCategories)
  }

  init(context: [String: Any]) {
    self.init(
      addresses: context["addresses.v1"] as? [String] ?? [],
      categories: (context["notifications.v1"] as? [String]).map { Set($0) })
  }

  var context: [String: [String]] {
    var result = ["addresses.v1": servers.map(\.url.absoluteString)]
    result["notifications.v1"] = categories?.sorted()
    return result
  }

  private static func canShare(_ value: String) -> Bool {
    let host = value.lowercased().trimmingCharacters(in: CharacterSet(charactersIn: "[]."))
    if host.isEmpty || host == "localhost" || host.hasSuffix(".localhost") { return false }
    if let ip = IPv6Address(host) {
      return !ip.isLoopback && ip != .any && ip.asIPv4?.rawValue.first != 127
    }
    // inet_aton also recognizes shorthand, octal and single-number loopback literals.
    var ip = in_addr()
    if inet_aton(host, &ip) != 0 {
      let first = UInt32(bigEndian: ip.s_addr) >> 24
      return first != 127 && first != 0
    }
    return NearbyRules.hostName(fromTarget: host) != nil
  }
}

enum CompanionEvent { case changed, deactivated, activationFailed }

@MainActor protocol CompanionTransport: AnyObject {
  var onEvent: ((CompanionEvent) -> Void)? { get set }
  var isAvailable: Bool { get }
  var receivedContext: [String: Any] { get }
  func activate()
  func updateApplicationContext(_ context: [String: [String]]) throws
}

@MainActor @Observable final class CompanionSync {
  enum Role { case phone, watch }
  private static let sharingKey = "refact.connect.shareWithWatch.v1"
  #if os(iOS)
    static let shared = CompanionSync(role: .phone, defaults: .standard, transport: CompanionSession())
  #elseif os(watchOS)
    static let shared = CompanionSync(role: .watch, defaults: .standard, transport: CompanionSession())
  #else
    static let shared = CompanionSync(role: .phone, defaults: .standard, transport: nil)
  #endif

  private let role: Role
  private let defaults: UserDefaults
  private let transport: CompanionTransport?
  private var started = false
  private(set) var sharesAddresses: Bool
  private(set) var isAvailable = false
  private(set) var syncFailed = false
  private(set) var suggestions: [SavedServer] = []
  private(set) var notificationCategories: Set<String>?

  init(role: Role, defaults: UserDefaults, transport: CompanionTransport?) {
    self.role = role
    self.defaults = defaults
    self.transport = transport
    sharesAddresses = role == .phone && defaults.bool(forKey: Self.sharingKey)
    transport?.onEvent = { [weak self] event in self?.handle(event) }
  }

  func start() {
    guard let transport else { return }
    started = true
    syncFailed = false
    transport.activate()
    refresh()
  }

  func setSharesAddresses(_ enabled: Bool) {
    guard role == .phone else { return }
    sharesAddresses = enabled
    defaults.set(enabled, forKey: Self.sharingKey)
    refresh()
  }

  func setNotificationCategories(_ categories: Set<String>?) {
    guard role == .phone else { return }
    notificationCategories = categories?.intersection(CompanionSnapshot.allowedCategories)
    refresh()
  }

  func historyChanged() {
    if role == .phone && sharesAddresses { refresh() }
  }

  private func handle(_ event: CompanionEvent) {
    switch event {
    case .changed: refresh()
    case .deactivated: start()
    case .activationFailed:
      isAvailable = false
      if role == .watch {
        suggestions = []
        notificationCategories = nil
      }
      syncFailed = true
    }
  }

  private func refresh() {
    guard started, let transport else { return }
    isAvailable = transport.isAvailable
    if isAvailable { syncFailed = false }
    if role == .watch {
      let snapshot = CompanionSnapshot(context: isAvailable ? transport.receivedContext : [:])
      suggestions = snapshot.servers
      notificationCategories = snapshot.categories
    } else if isAvailable {
      let addresses = sharesAddresses ? ConnectHistory(defaults: defaults).load().map(\.url.absoluteString) : []
      let snapshot = CompanionSnapshot(addresses: addresses, categories: notificationCategories)
      do {
        try transport.updateApplicationContext(snapshot.context)
      } catch {
        syncFailed = true
      }
    }
  }
}
