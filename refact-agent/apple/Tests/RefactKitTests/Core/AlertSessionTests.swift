import Foundation
import Testing
@testable import RefactKit

private final class VerificationFixture: URLProtocol, @unchecked Sendable {
  override class func canInit(with request: URLRequest) -> Bool { true }
  override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
  override func startLoading() {
    let url = request.url!
    let scenario = url.pathComponents[2]
    guard url.path.hasSuffix("/auth/whoami") else { preconditionFailure() }
    if scenario == "offline" {
      client?.urlProtocol(self, didFailWithError: URLError(.notConnectedToInternet))
      return
    }
    let status = Int(scenario) ?? 200
    client?.urlProtocol(self, didReceive: HTTPURLResponse(url: url, statusCode: status,
      httpVersion: nil, headerFields: nil)!, cacheStoragePolicy: .notAllowed)
    let who = #"{"mode":"off","caller":{"kind":"owner","account":null}}"#
    client?.urlProtocol(self, didLoad: Data(who.utf8))
    client?.urlProtocolDidFinishLoading(self)
  }
  override func stopLoading() {}
}

@Suite @MainActor struct AlertSessionTests {
  private func session(_ scenario: String) throws -> Connection {
    let config = URLSessionConfiguration.ephemeral
    config.protocolClasses = [VerificationFixture.self]
    let api = APIClient(baseURL: try APIClient.validatedURL("http://127.0.0.1:1/p/\(scenario)/"),
      account: .object(["mode": .string("off"), "caller": .object(["kind": .string("owner"), "account": .null]),
        "workspaceSyncAllowed": .bool(scenario == "changed")]), session: URLSession(configuration: config))
    let connection = Connection()
    let model = WorkspaceModel(api: api, bus: EventBus(api: api), initial: "demo")
    connection.workspace = model
    model.drafts["demo"] = "unsent"
    model.staging.stage(StagedAppContext(id: UUID().uuidString, appID: "notes", bindingID: "id",
      revision: "a", title: "note", text: "text", viewID: nil, capturedAt: nil), chatID: "demo")
    return connection
  }

  @Test(arguments: ["503", "429", "offline"]) func transient(_ scenario: String) async throws {
    let connection = try session(scenario)
    defer { connection.disconnect() }
    let model = try #require(connection.workspace)
    model.files = FilesExplorerStore(service: FilesService(transport: FilesScriptedTransport { _ in
      FilesFixtures.file("/w/main.swift")
    }), live: FilesScriptedLive(), defaults: nil)
    let target = FileTarget(path: "/w/main.swift")
    let doc = model.files.document(for: target)
    doc.loadIfNeeded()
    await doc.settle()
    doc.requestEdit()
    doc.updateDraft("dirty")
    let check = try #require(connection.resume())
    #expect(connection.access == .checking)
    await check.value
    guard case .unavailable = connection.access else { Issue.record("Access not held"); return }
    model.bus.resume()
    #expect(model.bus.verifyingAccess)
    #expect(throws: ClientIssue.identity) { try model.api.request("v1/chats", method: "POST") }
    #expect(connection.workspace === model)
    #expect(model.files.document(for: target) === doc && doc.draft == "dirty" && doc.isDirty)
    #expect(model.drafts["demo"] == "unsent" && model.staging.items(chatID: "demo").count == 1)
  }

  @Test(arguments: ["changed", "401", "403"]) func revoked(_ scenario: String) async throws {
    let connection = try session(scenario)
    let model = try #require(connection.workspace)
    await connection.resume()?.value
    #expect(connection.workspace == nil && connection.notice != nil)
    #expect(model.staging.items(chatID: "demo").isEmpty)
  }

  @Test func newVerificationSupersedesPrevious() async throws {
    let connection = try session("200")
    let old = try #require(connection.resume())
    let new = try #require(connection.resume())
    await old.value
    await new.value
    let model = try #require(connection.workspace)
    #expect(connection.access == .verified && !model.bus.verifyingAccess)
    _ = try model.api.request("v1/chats", method: "POST")
    let controller = model.controller(for: "demo")
    controller.beginImport()
    model.close("demo")
    model.open("demo")
    #expect(model.controller(for: "demo") === controller)
    #expect(controller.editor === model.drafts.editor(for: "demo"))
    try model.history.update(.object(["id": .string("demo"), "type": .string("created"), "title": .string("private")]))
    model.bus.onChatDenied?("demo")
    #expect(model.history.entries.isEmpty)
    #expect(model.drafts["demo"] == nil && model.controller(for: "demo") !== controller)
    let late = connection.resume()
    connection.disconnect()
    await late?.value
    #expect(connection.workspace == nil && connection.notice == nil)
    #expect(throws: ClientIssue.identity) { try model.api.request("v1/auth/whoami") }
    #expect(throws: ClientIssue.identity) { try model.api.request("v1/chats") }
  }

  @Test func liveAndReplacementSnapshots() throws {
    var delivered: [AlertKind] = []
    var withdrawn: [String] = []
    let alerts = ChatAlerts(enabled: { _ in true }, deliver: { delivered.append($0.kind) },
      withdraw: { withdrawn += $0 })
    func snapshot(_ events: [JSON]) {
      alerts.receive(BusEvent(type: "snapshot", payload: .object(["notifications": .array(events)])))
    }
    let report: JSON = .object(["type": .string("task_done"), "chat_id": .string("a"),
      "tool_call_id": .string("report"), "summary": .string("private")])
    let prompt: JSON = .object(["type": .string("ask_questions"), "chat_id": .string("b"),
      "tool_call_id": .string("prompt"), "questions": .array([.object(["id": .string("q"),
        "type": .string("yes_no"), "text": .string("private")])])])
    snapshot([report])
    #expect(delivered.isEmpty)
    snapshot([report, prompt])
    alerts.receive(BusEvent(type: "delta", payload: prompt))
    snapshot([report, prompt])
    #expect(delivered == [.questions] && alerts.unread == 1)
    let id = try #require(alerts.items.first?.id)
    snapshot([report])
    #expect(withdrawn.contains(id) && alerts.open(id) == nil)
    var next = report
    next["tool_call_id"] = .string("new")
    alerts.receive(BusEvent(type: "delta", payload: next))
    #expect(delivered == [.questions, .reports])
    #expect(alerts.open(id) == nil)
    let fresh = try #require(alerts.items.first?.id)
    #expect(alerts.open(fresh) == "a" && alerts.unread == 0)
    alerts.receive(BusEvent(type: "reset", payload: .null))
    snapshot([next])
    #expect(alerts.items.isEmpty && delivered.count == 2)
    next["chat_id"] = .string("../other")
    #expect(ChatAlert.parse(next) == nil)
  }

  @Test func draftRevisionIgnoresOnlyIdenticalWrites() {
    let draft = ChatDraft()
    draft.text = "café"
    let start = draft.revision
    draft.text = "café"
    #expect(draft.revision == start)
    draft.text = "cafe\u{301}"
    draft.text = "café"
    #expect(draft.revision == start + 2)
  }

  @Test func independentResetsAndPendingTaps() throws {
    let alerts = ChatAlerts(enabled: { _ in true }, deliver: { _ in }, withdraw: { _ in })
    alerts.receive(BusEvent(type: "snapshot", payload: .object(["notifications": .array([])])))
    alerts.resetHistory()
    let report: JSON = .object(["type": .string("task_done"), "chat_id": .string("a"),
      "tool_call_id": .string("id"), "summary": .string("private")])
    alerts.receive(BusEvent(type: "delta", payload: report))
    let id = try #require(alerts.items.first?.id)
    alerts.requestOpen(id)
    alerts.requestOpen("unrelated")
    #expect(alerts.pendingOpen == id)
    alerts.update(.object(["id": .string("a"), "session_state": .string("generating")]))
    alerts.receive(BusEvent(type: "reset", payload: .null))
    #expect(alerts.pendingOpen == nil)
    alerts.update(.object(["id": .string("a"), "session_state": .string("completed")]))
    #expect(alerts.items.map(\.kind) == [.turns])
    let regular: JSON = .object(["tool_call_id": .string("ask")])
    let approval: JSON = .object(["tool_call_id": .string("agent-approval:123")])
    #expect(WatchMessages.questions([approval, regular, .null]) == [regular])
  }

  @Test func transitionsAndLimits() throws {
    let alerts = ChatAlerts(enabled: { $0 != .approvals }, deliver: { _ in }, withdraw: { _ in })
    func row(_ state: String) -> JSON { .object(["id": .string("a"), "session_state": .string(state)]) }
    alerts.snapshot([try #require(Conversation(row("generating")))])
    for state in ["executing_tools", "waiting_ide", "paused", "waiting_user_input", "generating"] {
      alerts.update(row(state))
    }
    #expect(alerts.items.isEmpty)
    alerts.snapshot([try #require(Conversation(row("completed")))])
    alerts.update(row("idle"))
    alerts.update(row("error"))
    alerts.update(row("interrupted"))
    #expect(alerts.items.map(\.kind) == [.failures, .turns])
    for _ in 0..<80 { alerts.update(row("generating")); alerts.update(row("idle")) }
    #expect(alerts.unread == 64)
    alerts.update(.object(["type": .string("deleted"), "id": .string("a")]))
    #expect(alerts.items.isEmpty)
  }
}
