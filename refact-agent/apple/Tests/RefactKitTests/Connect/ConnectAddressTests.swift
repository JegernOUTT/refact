import Foundation
import Testing

@testable import RefactKit

@Suite("Connect address parsing")
struct ConnectAddressTests {
  private func parse(_ text: String) throws -> ConnectRequest { try ConnectAddress.parse(text) }

  private func issue(_ text: String) -> ConnectIssue? {
    do {
      _ = try ConnectAddress.parse(text)
      return nil
    } catch let issue as ConnectIssue {
      return issue
    } catch {
      Issue.record("unexpected error \(error) for \(text)")
      return nil
    }
  }

  @Test func serverEditsClearTheTokenImmediately() {
    let fields = ServerFields(address: "  ")
    #expect(!fields.canConnect)
    fields.address = "server.local:8488"
    #expect(fields.canConnect)
    fields.token = "synthetic"
    fields.address = "server.local:8488"
    #expect(fields.token == "synthetic")
    fields.address = "server.local:8489"
    #expect(fields.token.isEmpty)
    fields.address = ""
    #expect(!fields.canConnect)
  }

  @Test(arguments: ["http", "https"])
  func standaloneHostKeepsExplicitSchemeAndPort(_ scheme: String) throws {
    let address = "\(scheme)://engine-1.example.test:6362/"
    let request = try parse(address)
    #expect(request.baseURL.absoluteString == address && !request.isProject)
    #expect(ConnectAddress.requiresHTTPConfirmation(request.baseURL) == (scheme == "http"))
    let client = APIClient(baseURL: request.baseURL)
    #expect(try client.request("v1/auth/whoami").url?.absoluteString == address + "v1/auth/whoami")
    #expect(try client.request("v1/event-bus").url?.absoluteString == address + "v1/event-bus")
  }

  @Test func serverRootGetsTrailingSlash() throws {
    let request = try parse("https://refact.example.com")
    #expect(request.baseURL.absoluteString == "https://refact.example.com/")
    #expect(request.chatID == nil)
    #expect(!request.isProject)
    #expect(request.projectID == nil)
  }

  @Test func projectRootIsRecognised() throws {
    let request = try parse("https://refact.example.com:8443/p/abc_DEF-1")
    #expect(request.baseURL.absoluteString == "https://refact.example.com:8443/p/abc_DEF-1/")
    #expect(request.projectID == "abc_DEF-1")
    #expect(request.isProject)
  }

  @Test(arguments: [
    ("refact.example.com", "https://refact.example.com/"),
    ("refact.example.com/p/abc/", "https://refact.example.com/p/abc/"),
    ("localhost:8488", "http://localhost:8488/"),
    ("127.0.0.1:8488/p/abc/", "http://127.0.0.1:8488/p/abc/"),
    ("[::1]:8488", "http://[::1]:8488/"),
    ("  https://refact.example.com/p/abc/ \n", "https://refact.example.com/p/abc/"),
  ])
  func schemeIsInferredAndInputTrimmed(input: String, expected: String) throws {
    #expect(try parse(input).baseURL.absoluteString == expected)
  }

  @Test func loopbackHTTPIsAllowed() throws {
    #expect(try parse("http://localhost:8488/").baseURL.absoluteString == "http://localhost:8488/")
    #expect(try parse("http://127.0.0.1:8488/p/x/").projectID == "x")
  }

  @Test(arguments: [
    "http://refact.example.com", "http://192.168.1.5:8488/", "http://mac-studio.local:8488/",
  ])
  func explicitHTTPRequiresConsent(input: String) throws {
    let request = try parse(input)
    #expect(request.baseURL.scheme == "http")
    #expect(ConnectAddress.requiresHTTPConfirmation(request.baseURL))
  }

  @Test func onlyExplicitOffDeviceHTTPRequiresConfirmation() throws {
    for source in ["localhost:8488", "http://127.0.0.1:8001", "http://[::1]", "host.local:8488", "192.168.2.2:9000"] {
      #expect(!ConnectAddress.requiresHTTPConfirmation(try parse(source).baseURL))
    }
    for source in ["http://localhost.example.org", "HTTP://host.local", "http://[fd00::1]:8488/"] {
      #expect(ConnectAddress.requiresHTTPConfirmation(try parse(source).baseURL))
    }
    #expect(issue("http://server.local/?daemon_token=example") == .tokenInLink)
    #expect(issue("http://server.local/p/a/b") == .path)
    #expect(issue("http://server.local/#/share/test") == .link)
  }

  @MainActor @Test func projectAndDaemonKeepExplicitHTTP() throws {
    let request = try parse("http://server.local:8488/p/test/#/chat/abc")
    #expect(request.chatID == "abc")
    let root = try parse("http://server.local:8488").baseURL
    #expect(try ConnectAddress.projectURL(root: root, projectID: "test") == request.baseURL)
    for daemon in [true, false] {
      let api = APIClient(baseURL: daemon ? root : request.baseURL, token: "synthetic")
      defer { api.session.invalidateAndCancel() }
      let url = try HTTPBusTransport(api: api, daemon: daemon).endpoint("/control", method: "POST")
      let mount = daemon ? "daemon" : "p/test"
      #expect(url.url?.absoluteString == "http://server.local:8488/\(mount)/v1/event-bus/control")
      #expect(url.value(forHTTPHeaderField: "Origin") == "http://server.local:8488")
      #expect(url.value(forHTTPHeaderField: "Authorization") == "Bearer synthetic")
    }
  }

  @Test func webChatFragmentYieldsChatID() throws {
    let request = try parse("https://refact.example.com/p/abc/#/chat/chat-123_X")
    #expect(request.baseURL.absoluteString == "https://refact.example.com/p/abc/")
    #expect(request.chatID == "chat-123_X")
  }

  @Test func percentEncodedChatIDIsDecoded() throws {
    #expect(try parse("https://h.example/p/abc/#/chat/abc%2Dd").chatID == "abc-d")
  }

  @Test func webChatDeepLinkQueryYieldsChatID() throws {
    let request = try parse("https://refact.example.com/p/abc/?chat=xyz")
    #expect(request.baseURL.absoluteString == "https://refact.example.com/p/abc/")
    #expect(request.chatID == "xyz")
  }

  @Test func standaloneEngineChatLinkKeepsRoot() throws {
    let request = try parse("http://127.0.0.1:8001/#/chat/c1")
    #expect(request.baseURL.absoluteString == "http://127.0.0.1:8001/")
    #expect(!request.isProject)
    #expect(request.chatID == "c1")
  }

  @Test func matchingChatInQueryAndFragmentIsAccepted() throws {
    #expect(try parse("https://h.example/p/a/?chat=c1#/chat/c1").chatID == "c1")
  }

  @Test func differentChatsAreRejected() {
    #expect(issue("https://h.example/p/a/?chat=c1#/chat/c2") == .conflictingChat)
  }

  @Test(arguments: [
    "https://h.example/p/a/#/chat/a.b",
    "https://h.example/p/a/#/chat/",
    "https://h.example/p/a/#/chat/a/b",
    "https://h.example/p/a/#/chat/" + String(repeating: "a", count: 129),
    "https://h.example/p/a/?chat=",
    "https://h.example/p/a/?chat=a%20b",
  ])
  func invalidChatIDsAreRejected(input: String) {
    #expect(issue(input) == .chatID)
  }

  @Test func longestValidChatIDIsAccepted() throws {
    let id = String(repeating: "a", count: 128)
    #expect(try parse("https://h.example/p/a/#/chat/\(id)").chatID == id)
  }

  @Test(arguments: [
    // `refact --background` prints `…/p/<id>/?daemon_token=<form-encoded token>`; credentials are
    // only accepted through the secure token field, so such links are refused, not mined.
    "http://127.0.0.1:8488/p/project-id/?daemon_token=secret+token%26more",
    "http://127.0.0.1:8488/p/project-id/?daemon_token=6f1e4b0a",
    "https://h.example/p/a/?chat=c9&daemon_token=t0k",
    "https://h.example/p/a/?daemon_token=",
    "https://h.example/?access_token=x",
    "https://h.example/?Password=x",
    "https://h.example/?api_key=x",
  ])
  func credentialsInQueryAreRejected(input: String) {
    #expect(issue(input) == .tokenInLink)
  }

  @Test func unknownQueryParametersAreRejected() {
    #expect(issue("https://h.example/p/a/?page=providers") == .query("page"))
    #expect(issue("https://h.example/?theme=dark&chat=c1") == .query("theme"))
  }

  @Test(arguments: [
    "https://h.example/p/a/#/invite/abc",
    "https://h.example/p/a/#/reset/abc",
    "https://h.example/p/a/#/share/abc",
    "https://h.example/#/SHARE?x",
  ])
  func secretBearingWebLinksAreRejected(input: String) {
    #expect(issue(input) == .link)
  }

  @Test(arguments: [
    "https://h.example/p/a/#/sign-in",
    "https://h.example/p/a/#/dashboard",
    "https://h.example/p/a/#/task/t1/card/c2",
    "https://h.example/p/a/#section",
    "https://h.example/p/a/#",
    "https://h.example/p/a/?",
  ])
  func inAppRoutesAreDropped(input: String) throws {
    let request = try parse(input)
    #expect(request.baseURL.absoluteString == "https://h.example/p/a/")
    #expect(request.chatID == nil)
  }

  @Test(arguments: ["https://user:pass@h.example/", "https://user@h.example/p/a/"])
  func credentialsInAddressAreRejected(input: String) {
    #expect(issue(input) == .credentials)
  }

  @Test(arguments: [
    "https://h.example/foo", "https://h.example/p/", "https://h.example/p/a/b",
    "https://h.example/p/a%2Fb/", "https://h.example/P/abc/", "https://h.example/p/a/v1/ping",
  ])
  func unsupportedPathsAreRejected(input: String) {
    #expect(issue(input) == .path)
  }

  @Test func emptyInputIsRejected() {
    #expect(issue("") == .empty)
    #expect(issue("  \n ") == .empty)
  }

  @Test(arguments: [
    "https://exa mple.com", "ftp://h.example/", "https://", "https://h.example\\p", "refact://chat/1",
  ])
  func malformedInputIsRejected(input: String) {
    #expect(issue(input) == .malformed)
  }

  @Test func invalidPortIsRejectedByAPIClient() {
    #expect(throws: (any Error).self) { try ConnectAddress.parse("https://h.example:70000/") }
  }

  @Test(arguments: [
    "https://refact.example.com", "localhost:8488", "https://h.example/p/a/#/chat/c1",
    "https://h.example/p/a/?chat=c1",
  ])
  func resultIsAlreadyAValidatedAPIClientURL(input: String) throws {
    let url = try parse(input).baseURL
    #expect(try APIClient.validatedURL(url.absoluteString) == url)
    #expect(url.query == nil)
    #expect(url.fragment == nil)
  }

  @Test func projectURLIsBuiltFromDaemonRoot() throws {
    let root = try APIClient.validatedURL("https://h.example:8488")
    let id = String(repeating: "ab12", count: 16)
    #expect(
      try ConnectAddress.projectURL(root: root, projectID: id).absoluteString
        == "https://h.example:8488/p/\(id)/")
  }

  @Test func projectURLRejectsUnsafeIDsAndNonRootBases() throws {
    let root = try APIClient.validatedURL("https://h.example/")
    #expect(throws: ConnectIssue.path) { try ConnectAddress.projectURL(root: root, projectID: "../x") }
    #expect(throws: ConnectIssue.path) { try ConnectAddress.projectURL(root: root, projectID: "") }
    let project = try APIClient.validatedURL("https://h.example/p/a/")
    #expect(throws: ConnectIssue.path) { try ConnectAddress.projectURL(root: project, projectID: "b") }
  }

  @Test func displayHostShowsPortAndBracketsIPv6() throws {
    #expect(ConnectAddress.displayHost(try parse("https://h.example:8443/").baseURL) == "h.example:8443")
    #expect(ConnectAddress.displayHost(try parse("https://h.example/").baseURL) == "h.example")
    #expect(ConnectAddress.displayHost(try parse("http://[::1]:8488/").baseURL) == "[::1]:8488")
  }

  @Test func tokenRules() {
    #expect(ConnectAddress.isToken("6f1e4b0a-2c3d-4e5f-8a9b-0c1d2e3f4a5b"))
    #expect(!ConnectAddress.isToken(""))
    #expect(!ConnectAddress.isToken("a b"))
    #expect(!ConnectAddress.isToken("a\nb"))
    #expect(!ConnectAddress.isToken("tökén"))
    #expect(!ConnectAddress.isToken(String(repeating: "a", count: 4097)))
  }
}
