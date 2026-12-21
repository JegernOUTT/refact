import Foundation
import Testing

@testable import RefactKit

@MainActor private final class TestCompanion: CompanionTransport {
  enum Failure: Error { case notActivated }
  var onEvent: ((CompanionEvent) -> Void)?
  var isAvailable = false
  var receivedContext: [String: Any] = [:]
  var activations = 0
  var failUpdate = false
  var sent: [[String: [String]]] = []

  func activate() { activations += 1 }
  func updateApplicationContext(_ context: [String: [String]]) throws {
    if failUpdate { throw Failure.notActivated }
    sent.append(context)
  }
}

@MainActor @Suite("Apple Watch companion")
struct CompanionSyncTests {
  private func withDefaults(_ body: (UserDefaults) throws -> Void) throws {
    let suite = "refact.companion.tests.\(UUID().uuidString)"
    let defaults = try #require(UserDefaults(suiteName: suite))
    defer { defaults.removePersistentDomain(forName: suite) }
    try body(defaults)
  }

  @Test func projectsOnlyShareTheirBaseAddressAfterOptIn() throws {
    try withDefaults { defaults in
      let history = ConnectHistory(defaults: defaults)
      let request = try ConnectAddress.parse("https://engine.example/p/abc/?chat=private-chat")
      history.remember(request.baseURL, name: "private account name")
      history.remember(try APIClient.validatedURL("http://127.0.0.2:8000/"))
      let link = TestCompanion()
      link.isAvailable = true
      let phone = CompanionSync(role: .phone, defaults: defaults, transport: link)
      phone.start()
      #expect(!phone.sharesAddresses)
      #expect(link.sent.last == ["addresses.v1": []])
      phone.setNotificationCategories(["approvals", "questions", "unrecognized", "private-chat"])
      #expect(link.sent.last == ["addresses.v1": [], "notifications.v1": ["approvals", "questions"]])
      phone.setSharesAddresses(true)
      #expect(link.sent.last == [
        "addresses.v1": ["https://engine.example/p/abc/"],
        "notifications.v1": ["approvals", "questions"],
      ])
      #expect(CompanionSync(role: .phone, defaults: defaults, transport: nil).sharesAddresses)
      phone.setNotificationCategories([])
      #expect(link.sent.last?["notifications.v1"] == [])
      history.forget(request.baseURL)
      phone.historyChanged()
      #expect(link.sent.last == ["addresses.v1": [], "notifications.v1": []])
      history.remember(request.baseURL)
      phone.historyChanged()
      phone.setNotificationCategories(nil)
      #expect(link.sent.last == ["addresses.v1": [request.baseURL.absoluteString]])
      phone.setSharesAddresses(false)
      #expect(link.sent.last == ["addresses.v1": []])
      #expect(!CompanionSync(role: .phone, defaults: defaults, transport: nil).sharesAddresses)
      #expect(history.load().first?.url == request.baseURL)
    }
  }

  @Test func activationAndDeviceChangesSendCurrentStateNotAnOfflineQueue() throws {
    try withDefaults { defaults in
      let history = ConnectHistory(defaults: defaults)
      history.remember(try APIClient.validatedURL("https://server.example/"))
      let link = TestCompanion()
      let phone = CompanionSync(role: .phone, defaults: defaults, transport: link)
      phone.setNotificationCategories(["turns", "reports", "failures"])
      phone.start()
      link.onEvent?(.activationFailed)
      #expect(phone.syncFailed)
      phone.setSharesAddresses(false)
      #expect(phone.syncFailed)
      phone.start()
      phone.setSharesAddresses(true)
      #expect(!phone.isAvailable && link.sent.isEmpty)
      link.isAvailable = true
      link.onEvent?(.changed)
      #expect(phone.isAvailable && !phone.syncFailed)
      #expect(link.sent == [[
        "addresses.v1": ["https://server.example/"],
        "notifications.v1": ["failures", "reports", "turns"],
      ]])
      link.isAvailable = false
      link.onEvent?(.deactivated)
      #expect(link.activations == 3)
      phone.setNotificationCategories(["approvals"])
      phone.setSharesAddresses(false)
      #expect(link.sent.count == 1)
      link.isAvailable = true
      link.failUpdate = true
      link.onEvent?(.changed)
      #expect(phone.syncFailed && link.sent.count == 1)
      link.failUpdate = false
      link.onEvent?(.changed)
      #expect(!phone.syncFailed && link.sent.count == 2)
      #expect(link.sent.last == ["addresses.v1": [], "notifications.v1": ["approvals"]])
    }
  }

  @Test func watchOnlyOffersReceivedAddressesAndPreservesLocalRecents() throws {
    try withDefaults { defaults in
      let history = ConnectHistory(defaults: defaults)
      let local = history.remember(try APIClient.validatedURL("https://local.example/"), name: "Local")
      let link = TestCompanion()
      let address = "http://lan.example/p/a/"
      link.receivedContext = [
        "addresses.v1": [address, address, "https://localhost/", "https://lan.example/?token=x"],
        "notifications.v1": ["reports", "unknown"], "account": "ignored",
      ]
      let watch = CompanionSync(role: .watch, defaults: defaults, transport: link)
      link.isAvailable = true
      watch.start()
      #expect(watch.notificationCategories == ["reports"])
      #expect(watch.suggestions.count == 1)
      let server = try #require(watch.suggestions.first)
      #expect(server.name == nil)
      #expect(ConnectAddress.requiresHTTPConfirmation(server.url))
      let fields = ServerFields(address: address)
      fields.token = "private"
      fields.fillSuggestion(server)
      #expect(fields.token.isEmpty && fields.address == address)
      watch.setNotificationCategories(["approvals"])
      watch.setSharesAddresses(true)
      #expect(!watch.sharesAddresses && watch.notificationCategories == ["reports"])
      link.receivedContext = ["addresses.v1": [], "notifications.v1": [String]()]
      link.onEvent?(.changed)
      #expect(watch.suggestions.isEmpty && watch.notificationCategories == [])
      link.receivedContext = ["addresses.v1": [address]]
      link.onEvent?(.changed)
      #expect(watch.suggestions.count == 1 && watch.notificationCategories == nil)
      link.isAvailable = false
      link.onEvent?(.changed)
      #expect(watch.suggestions.isEmpty && watch.notificationCategories == nil)
      #expect(history.load() == local)
      #expect(link.sent.isEmpty)
    }
  }

  @Test func rejectsSecretsMalformedAndLocalAddressesInBothDirections() {
    let rejected = [
      "http://localhost/", "https://LOCALHOST.:8000/", "https://x.localhost/",
      "http://127.0.0.1:9000/", "http://127.30.40.50/", "http://127.1/", "http://2130706433/",
      "http://0177.0.0.1/", "http://[::1]/", "http://[0:0:0:0:0:0:0:1]/", "http://[::ffff:127.0.0.1]/",
      "http://0.0.0.0/", "https://example.org/#/chat/x", "https://example.org/p/a/?chat=x",
      "https://example.org/?daemon_token=x", "https://user:pw@example.org/", "file:///tmp/",
      "https://example.org/chat/x/", "https://example.org/p/" + String(repeating: "a", count: 2048) + "/",
    ]
    for (index, address) in rejected.enumerated() {
      let snapshot = CompanionSnapshot(context: ["addresses.v1": [address]])
      #expect(snapshot.servers.isEmpty, "Rejected address at index \(index)")
    }
    let addresses = (0..<15).map { "https://host\($0).example/" }
    let snapshot = CompanionSnapshot(context: ["addresses.v1": addresses])
    #expect(snapshot.servers.map(\.url.absoluteString) == Array(addresses.prefix(ConnectHistory.limit)))
    let malformed = CompanionSnapshot(context: ["addresses.v1": [true], "notifications.v1": [2]])
    #expect(malformed.servers.isEmpty && malformed.categories == nil)
  }
}
