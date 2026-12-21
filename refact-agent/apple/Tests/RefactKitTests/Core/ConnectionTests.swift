import Foundation
import Testing

@testable import RefactKit

struct ConnectionTests {
  @Test func workspaceCallerStaysOnValidResources() throws {
    let url = try APIClient.validatedURL("https://dev.invalid/p/demo/")
    let client = APIClient(baseURL: url, account: .object([
      "mode": .string("off"), "workspaceSyncAllowed": .bool(true)
    ]))
    let denied = APIClient(baseURL: url)
    let key = "x-refact-workspace-caller"
    for method in ["GET", "PUT", "DELETE"] {
      let path = "v1/workspaces/layout_2-a"
      #expect(try client.request(path, method: method).value(forHTTPHeaderField: key) == "off:owner")
      #expect(throws: ClientIssue.identity) { try denied.request(path, method: method) }
    }
    #expect(try client.request("v1/workspaces").value(forHTTPHeaderField: key) == "off:owner")
    #expect(try client.request("v1/workspaces-other").value(forHTTPHeaderField: key) == nil)
    for id in ["", "x/y", "x.y", "%41", String(repeating: "a", count: 129)] {
      #expect(throws: ClientIssue.path) { try client.request("v1/workspaces/" + id) }
    }
  }
  @Test(arguments: [
    "https://server/p/project/", "http://localhost:8488/", "http://127.0.0.1:8488/p/project_2",
    "http://[::1]:8488/", "http://example.org/", "http://localhost.example.org/",
  ])
  func allowedEndpoint(_ input: String) throws {
    let url = try APIClient.validatedURL(input)
    #expect(url.absoluteString.hasSuffix("/"))
  }
  @Test(arguments: [
    "http://server:0/", "http://host/p/../", "https://name:pass@example.org",
    "https://example.org/p/../", "https://example.org/p/%2e%2e", "https://example.org/p/a?secret=b",
    "https://example.org/#/chat/xyz", "https://example.org:70000/", "file:///etc/passwd",
  ])
  func invalidEndpoint(_ input: String) {
    #expect(throws: ClientIssue.address) { try APIClient.validatedURL(input) }
  }
  @Test func requestsStayInVerifiedMount() throws {
    let client = APIClient(
      baseURL: try APIClient.validatedURL("https://dev.invalid:9443/p/test-project"),
      token: "unit-test")
    defer { client.session.invalidateAndCancel() }
    let request = try client.request(
      "v1/chats/a/commands", method: "POST", query: ["x": "1+2&3"],
      body: .object(["type": .string("abort")]))
    #expect(client.projectID == "test-project")
    #expect(
      request.url?.absoluteString
        == "https://dev.invalid:9443/p/test-project/v1/chats/a/commands?x=1%2B2%263")
    #expect(request.value(forHTTPHeaderField: "Origin") == "https://dev.invalid:9443")
    #expect(request.value(forHTTPHeaderField: "Authorization") == "Bearer unit-test")
    #expect(request.httpMethod == "POST")
    #expect(
      try JSONDecoder().decode(JSON.self, from: #require(request.httpBody))["type"]
        == .string("abort"))
    for path in [
      "v1/../escape", "v1/%2e%2E/a", "v1/one%2f..%2ftwo", "v1/a?b", "v1/a#b", "v1/a%5cb",
      "//elsewhere.invalid", "daemon/v1/event-bus", "https://elsewhere.invalid/",
    ] {
      #expect(throws: ClientIssue.path) { try client.request(path) }
    }
  }
  @Test func identityRequiresAnExplicitRoleAndProjectMatch() throws {
    let client = APIClient(baseURL: try APIClient.validatedURL("https://dev.invalid/p/test"))
    defer { client.session.invalidateAndCancel() }
    var result: JSON = .object([
      "mode": .string("off"), "caller": .object(["kind": .string("owner")]),
    ])
    #expect(throws: ClientIssue.identity) { try client.validateIdentity(result) }
    result["caller"]["account"] = .null
    try client.validateIdentity(result)
    result["mode"] = .string("on")
    result["caller"] = .object(["kind": .string("unauthenticated")])
    #expect(throws: ClientIssue.login) { try client.validateIdentity(result) }
    result["caller"] = .object([
      "kind": .string("owner"),
      "account": .object([
        "role": .string("user"), "id": .string("1"), "username": .string("member"),
      ]),
    ])
    #expect(throws: ClientIssue.identity) { try client.validateIdentity(result) }
    result["caller"]["kind"] = .string("account")
    try client.validateIdentity(result)
    result["projectId"] = .string("other")
    #expect(throws: ClientIssue.identity) { try client.validateIdentity(result) }
  }
  @Test func paginatedHistoryDoesNotReviveStaleRows() throws {
    func page(_ id: String, _ cursor: String?) throws -> HistoryPage {
      try HistoryPage(
        .object([
          "trajectories": .array([
            .object(["id": .string(id), "updated_at": .string("2026-01-02")])
          ]),
          "pagination": .object([
            "total_count": .number(3), "has_more": .bool(cursor != nil),
            "next_cursor": cursor.map(JSON.string) ?? .null,
          ]),
        ]))
    }
    var index = ConversationIndex()
    try index.accept(page("a", "1"))
    let first = index.generation
    try index.update(
      .object(["id": .string("a"), "type": .string("updated"), "title": .string("Updated")]))
    try index.accept(page("a", "2"), after: "1", at: first)
    #expect(index.entries.map(\.title) == ["Updated"])
    #expect(throws: ClientIssue.payload) { try index.accept(page("b", "1"), after: "2", at: first) }
    try index.accept(page("fresh", "2"))
    try index.accept(page("stale", nil), after: "2", at: first)
    #expect(index.entries.map(\.id) == ["fresh"])
    try index.update(.object(["id": .string("fresh"), "type": .string("deleted")]))
    #expect(index.entries.isEmpty)
    try index.accept(page("fresh", "3"), after: "2", at: index.generation)
    #expect(index.entries.isEmpty)
    try index.update(
      .object(["id": .string("older"), "type": .string("updated"), "title": .string("New title")]))
    try index.accept(page("older", nil), after: "3", at: index.generation)
    #expect(index.entries.first?.title == "New title")
    #expect(index.entries.first?.fields["updated_at"].string == "2026-01-02")
  }
  @Test func viewportPrefetchStopsForLongCollapsedRuns() {
    let near = HistoryDemand(
      before: 1200, revision: "rev", nearTop: true, atTop: false, following: false)
    #expect(near.needsPage(consecutive: 7))
    #expect(!near.needsPage(consecutive: 8))
    let edge = HistoryDemand(
      before: 900, revision: "rev", nearTop: true, atTop: true, following: false)
    #expect(edge.needsPage(consecutive: 8))
    let tail = HistoryDemand(
      before: 900, revision: "rev", nearTop: true, atTop: false, following: true)
    #expect(!tail.needsPage(consecutive: 0))
  }
}
