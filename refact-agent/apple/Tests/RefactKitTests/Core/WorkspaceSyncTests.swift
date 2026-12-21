import Foundation
import Testing

@testable import RefactKit

private final class FakeWorkspaceTransport: WorkspaceSyncTransport, @unchecked Sendable {
  struct Call {
    let path: String
    let method: String
    let query: [String: String]
    let body: JSON?
  }
  private let lock = NSLock()
  private var replies = [Result<JSON, Error>]()
  private var statuses = [Result<Int, Error>]()
  private var log = [Call]()

  var calls: [Call] { lock.withLock { log } }
  func reply(_ value: JSON) { lock.withLock { replies.append(.success(value)) } }
  func fail(_ error: Error) { lock.withLock { replies.append(.failure(error)) } }
  func deleteStatus(_ result: Result<Int, Error>) { lock.withLock { statuses.append(result) } }

  func json(_ path: String, method: String, query: [String: String], body: JSON?) async throws -> JSON {
    let next: Result<JSON, Error> = lock.withLock {
      log.append(Call(path: path, method: method, query: query, body: body))
      return replies.isEmpty ? .failure(ClientIssue.payload) : replies.removeFirst()
    }
    return try next.get()
  }

  func workspaceDeleteStatus(_ path: String, query: [String: String]) async throws -> Int {
    let next: Result<Int, Error> = lock.withLock {
      log.append(Call(path: path, method: "DELETE", query: query, body: nil))
      return statuses.isEmpty ? .failure(ClientIssue.payload) : statuses.removeFirst()
    }
    return try next.get()
  }
}

private let hash = String(repeating: "a", count: 64)
private let newerHash = String(repeating: "b", count: 64)

private func strings(_ values: [String]) -> JSON { .array(values.map(JSON.string)) }

private func flat(_ tabs: [String], active: String?) -> JSON {
  .object(["tabs": strings(tabs), "activeTabId": active.map(JSON.string) ?? .null, "groups": .object([:])])
}

private func leaf(_ id: String, _ tabs: [String], active: String? = nil) -> JSON {
  .object([
    "kind": .string("leaf"), "id": .string(id), "tabIds": strings(tabs),
    "activeTabId": (active ?? tabs.first).map(JSON.string) ?? .null,
  ])
}

private func split(_ id: String, _ dir: String, _ children: [JSON], _ sizes: [Double]) -> JSON {
  .object([
    "kind": .string("split"), "id": .string(id), "dir": .string(dir), "children": .array(children),
    "sizes": .array(sizes.map(JSON.number)),
  ])
}

private func record(_ id: String, _ name: String, _ revision: Int, _ layout: JSON, projection: String? = nil) -> JSON {
  var fields: [String: JSON] = [
    "id": .string(id), "name": .string(name), "revision": .number(Double(revision)), "layout": layout,
  ]
  if let projection { fields["projection"] = .string(projection) }
  return .object(fields)
}

private func listing(_ records: [JSON], defaultUnavailable: Bool? = nil) -> JSON {
  var fields: [String: JSON] = ["workspaces": .array(records)]
  if let defaultUnavailable { fields["defaultUnavailable"] = .bool(defaultUnavailable) }
  return .object(fields)
}

private func surfaces(_ layout: JSON) -> [String] {
  var keys = layout["tabs"].array.compactMap(\.string)
  for (_, group) in layout["groups"].object {
    for tab in WorkspaceLayoutExport.leafTabs(group["root"]).joined() where !keys.contains(tab) { keys.append(tab) }
  }
  return keys
}

/// A web workspace: chats a+b split, a file beside chat a, git and a task tab, and a file group
/// holding a chat the Mac never showed.
private func mixedLayout() -> JSON {
  let main = split(
    "n0", "row", [leaf("n1", ["chat:a", "file:/p/a.swift"]), leaf("n2", ["chat:b"])], [0.6, 0.4])
  let notes = leaf("n0", ["file:/p/notes.md", "chat:z"])
  return .object([
    "tabs": strings(["chat:a", "git:main", "file:/p/notes.md", "task:t1"]),
    "activeTabId": .string("chat:a"),
    "groups": .object([
      "chat:a": .object(["root": main, "focusedLeafId": .string("n1")]),
      "file:/p/notes.md": .object(["root": notes, "focusedLeafId": .string("n0")]),
    ]),
  ])
}

private func threePaneLayout() -> MacPaneLayout {
  var mac = MacPaneLayout(tabs: ["a", "b", "c"], selected: "c")
  _ = mac.split(mac.focused, axis: .row)
  let right = mac.focused
  _ = mac.move("b", to: right, zone: .bottom)
  if case .split(let id, _, _, _) = mac.root { _ = mac.resize(id, divider: 0, to: 0.3) }
  return mac
}

@Suite struct WorkspaceCatalogTests {
  @Test func parsesTheWebCatalogContract() throws {
    let value = listing([
      record("default", "Default", 2, flat(["chat:a"], active: "chat:a")),
      record("team", "Team", 7, mixedLayout(), projection: hash),
    ])
    let catalog = try #require(WorkspaceCatalog(value))
    #expect(catalog.records.map(\.id) == ["default", "team"])
    #expect(catalog.record("team")?.projection == hash)
    #expect(catalog.record("team")?.chats == ["a", "b", "z"])
    #expect(catalog.record("team")?.surfaceCount == 7)
    #expect(catalog.record("default")?.isDefault == true)
  }

  @Test func rejectsCatalogsTheWebWouldReject() {
    let ok = flat(["chat:a"], active: "chat:a")
    #expect(WorkspaceCatalog(listing([record("x", "Team", 1, ok), record("y", "team", 1, ok)])) == nil)
    #expect(WorkspaceCatalog(listing([record("x", "Team", 0, ok)])) == nil)
    #expect(WorkspaceCatalog(listing([record("x", "default", 1, ok)])) == nil)
    #expect(WorkspaceCatalog(listing([record("default", "Default", 1, ok)], defaultUnavailable: true)) == nil)
    #expect(WorkspaceCatalog(listing([record("x", " Team", 1, ok)])) == nil)
    #expect(WorkspaceCatalog(listing([record("x", "Team", 1, ok, projection: "nothex")])) == nil)
    #expect(WorkspaceCatalog(listing([record("x", "Team", 1, flat(["chat:a"], active: nil))])) == nil)
    #expect(WorkspaceCatalog(listing([record("x", "Team", 1, flat(["mail:a"], active: "mail:a"))])) == nil)
    let badNode = JSON.object([
      "tabs": strings(["chat:a"]), "activeTabId": .string("chat:a"),
      "groups": .object(["chat:a": .object(["root": leaf("pane-1", ["chat:a"]), "focusedLeafId": .string("pane-1")])]),
    ])
    #expect(WorkspaceCatalog(listing([record("x", "Team", 1, badNode)])) == nil)
    #expect(WorkspaceCatalog(listing([]))?.records.isEmpty == true)
  }

  @Test func nameRulesMatchTheEngine() {
    let records = [SavedWorkspaceRecord(record("team", "Team", 1, flat([], active: nil)))].compactMap { $0 }
    #expect(WorkspaceNames.problem("  ", renaming: nil, in: records) == "Enter a name.")
    #expect(WorkspaceNames.problem("TEAM", renaming: nil, in: records) != nil)
    #expect(WorkspaceNames.problem("TEAM", renaming: "team", in: records) == nil)
    #expect(WorkspaceNames.problem("default", renaming: nil, in: records) != nil)
    #expect(WorkspaceNames.problem(String(repeating: "x", count: 65), renaming: nil, in: records) != nil)
    #expect(WorkspaceNames.problem("a\u{7}b", renaming: nil, in: records) != nil)
    #expect(WorkspaceNames.problem(" Review ", renaming: nil, in: records) == nil)
    let id = WorkspaceNames.freshID()
    #expect(WorkspaceNames.validID(id) && id != WorkspaceNames.freshID())
  }
}

@Suite struct WorkspaceLayoutExportTests {
  @Test func macSplitsRoundTripThroughTheWebLayout() throws {
    let mac = threePaneLayout()
    #expect(mac.leaves.map(\.tabs) == [["a"], ["c"], ["b"]])
    let web = mac.webLayout()
    #expect(WorkspaceLayoutCheck.valid(web))
    #expect(web["tabs"] == strings(["chat:b"]), "one group anchored at the focused chat")
    let group = web["groups"]["chat:b"]
    #expect(group["root"]["id"] == .string("n0"))
    #expect(group["root"]["dir"] == .string("row"))
    try #require(group["root"]["children"].array.count == 2)
    #expect(group["root"]["children"].array[1]["dir"] == .string("col"))
    #expect(group["focusedLeafId"] == .string("n4"))
    let sizes = group["root"]["sizes"].array.compactMap(\.double)
    #expect(sizes.count == 2 && abs(sizes[0] - 0.3) < 1e-9)

    let back = try #require(MacPaneLayout.imported(record("x", "X", 1, web)))
    #expect(back.leaves.map(\.tabs) == mac.leaves.map(\.tabs))
    #expect(back.leaves.map(\.active) == mac.leaves.map(\.active))
    #expect(back.focusedChat == mac.focusedChat)
    #expect(back.webLayout() == web, "export is stable across a round trip")
  }

  @Test func singlePaneExportsTabsAndKeepsTheActiveChat() throws {
    let mac = MacPaneLayout(tabs: ["a", "b"], selected: "b")
    let web = mac.webLayout()
    #expect(web == flat(["chat:a", "chat:b"], active: "chat:b"))
    let back = try #require(MacPaneLayout.imported(record("x", "X", 1, web)))
    #expect(back.leaves.map(\.tabs) == [["a", "b"]] && back.focusedChat == "b")
    #expect(MacPaneLayout().webLayout() == flat([], active: nil))
    #expect(WorkspaceLayoutCheck.valid(MacPaneLayout().webLayout()))
  }

  @Test func emptyPanesAreDroppedFromTheExport() {
    var mac = MacPaneLayout(tabs: ["a"], selected: "a")
    _ = mac.split(mac.focused, axis: .row)
    #expect(mac.leaves.count == 2)
    #expect(mac.webLayout() == flat(["chat:a"], active: "chat:a"))
  }

  @Test func savingKeepsSurfacesTheMacDoesNotShow() throws {
    let base = mixedLayout()
    var mac = try #require(MacPaneLayout.imported(record("team", "Team", 1, base)))
    #expect(mac.leaves.map(\.tabs) == [["a"], ["b"]])
    mac.reconcile(tabs: ["a", "b", "c"], selected: "c", follow: true)
    let web = mac.webLayout(preserving: base)
    #expect(WorkspaceLayoutCheck.valid(web))
    #expect(web["tabs"] == strings(["chat:a", "git:main", "file:/p/notes.md", "task:t1"]))
    #expect(web["activeTabId"] == .string("chat:a"), "the group keeps its web anchor")
    let root = web["groups"]["chat:a"]["root"]
    try #require(root["children"].array.count == 2)
    #expect(root["children"].array[0]["tabIds"] == strings(["chat:a", "chat:c", "file:/p/a.swift"]))
    #expect(root["children"].array[0]["activeTabId"] == .string("chat:c"))
    #expect(root["children"].array[1]["tabIds"] == strings(["chat:b"]))
    #expect(web["groups"]["file:/p/notes.md"] == base["groups"]["file:/p/notes.md"])
  }

  @Test func closingMacChatsRemovesOnlyThoseChats() throws {
    let base = mixedLayout()
    var mac = try #require(MacPaneLayout.imported(record("team", "Team", 1, base)))
    _ = mac.remove("b")
    let web = mac.webLayout(preserving: base)
    #expect(WorkspaceLayoutCheck.valid(web))
    let kept = Set(surfaces(web))
    #expect(!kept.contains("chat:b"))
    #expect(kept.isSuperset(of: ["chat:a", "file:/p/a.swift", "git:main", "file:/p/notes.md", "chat:z", "task:t1"]))
    #expect(web["tabs"] == strings(["chat:a", "file:/p/a.swift", "git:main", "file:/p/notes.md", "task:t1"]))
  }

  @Test func aChatOpenedOnTheMacLeavesItsOtherGroupWithoutDuplicates() throws {
    let base = mixedLayout()
    var mac = try #require(MacPaneLayout.imported(record("team", "Team", 1, base)))
    mac.reconcile(tabs: ["a", "b", "z"], selected: "z", follow: true)
    let web = mac.webLayout(preserving: base)
    #expect(WorkspaceLayoutCheck.valid(web))
    #expect(web["groups"]["file:/p/notes.md"]["root"]["tabIds"] == strings(["file:/p/notes.md"]))
    #expect(surfaces(web).filter { $0 == "chat:z" }.count == 1)
  }
}

@MainActor @Suite struct WorkspaceSyncModelTests {
  private func loaded(_ records: [JSON], transport: FakeWorkspaceTransport) async -> WorkspaceSyncModel {
    let sync = WorkspaceSyncModel(transport: transport, scope: "https://r.example/p/demo/\non:user:u1")
    transport.reply(listing(records))
    await sync.refresh()
    return sync
  }

  @Test func scopeFollowsAccountAndProject() throws {
    let url = try APIClient.validatedURL("https://r.example/p/demo")
    let member: JSON = .object([
      "workspaceSyncAllowed": .bool(true), "mode": .string("on"),
      "caller": .object(["kind": .string("account"), "account": .object(["id": .string("u1"), "role": .string("user")])]),
    ])
    #expect(WorkspaceSyncModel.scope(of: APIClient(baseURL: url, account: member)) == "https://r.example/p/demo/\non:user:u1")
    var denied = member
    denied["workspaceSyncAllowed"] = .bool(false)
    #expect(WorkspaceSyncModel.scope(of: APIClient(baseURL: url, account: denied)) == nil)
    #expect(!WorkspaceSyncModel(api: APIClient(baseURL: url, account: denied)).enabled)
  }

  @Test func disabledScopeNeverRequests() async {
    let transport = FakeWorkspaceTransport()
    let sync = WorkspaceSyncModel(transport: transport, scope: nil)
    await sync.refresh()
    #expect(await !sync.create(name: "Team", layout: MacPaneLayout(tabs: ["a"])))
    #expect(transport.calls.isEmpty && !sync.enabled)
  }

  @Test func rebindingToAnotherScopeDropsState() async throws {
    let transport = FakeWorkspaceTransport()
    let sync = await loaded([record("team", "Team", 3, flat(["chat:a"], active: "chat:a"))], transport: transport)
    #expect(sync.open("team") != nil)
    sync.rebind(transport: transport, scope: "https://r.example/p/demo/\non:user:u1")
    #expect(sync.linked == "team" && sync.catalog != nil, "same scope keeps state")
    sync.rebind(transport: transport, scope: "https://r.example/p/demo/\non:user:u2")
    #expect(sync.catalog == nil && sync.linked == nil && sync.linkedRevision == nil)
  }

  @Test func createWritesRevisionZeroWithAFreshID() async throws {
    let transport = FakeWorkspaceTransport()
    let sync = await loaded([], transport: transport)
    let mac = threePaneLayout()
    transport.reply(.null)
    #expect(await !sync.create(name: "  Review ", layout: mac))
    let put = try #require(transport.calls.last)
    #expect(put.method == "PUT" && put.path.hasPrefix("v1/workspaces/w"))
    #expect(put.body?["revision"] == .number(0) && put.body?["name"] == .string("Review"))
    #expect(put.body?["projection"] == .null)
    #expect(put.body.map { WorkspaceLayoutCheck.valid($0["layout"]) } == true)
    #expect(sync.problem == ClientIssue.payload.rawValue, "a reply that is not the saved record is rejected")
    #expect(sync.linked == nil)

    transport.reply(.null)
    #expect(await !sync.create(name: "Review", layout: mac))
    let second = try #require(transport.calls.last)
    #expect(second.path != put.path, "every create uses a new id")
  }

  @Test func createStoresAndLinksTheSavedRecord() async throws {
    let transport = FakeWorkspaceTransport()
    let sync = await loaded([], transport: transport)
    let mac = MacPaneLayout(tabs: ["a"], selected: "a")
    transport.reply(record("placeholder", "Review", 1, mac.webLayout()))
    #expect(await !sync.create(name: "Review", layout: mac), "id mismatch is rejected")
    #expect(sync.canCreateDefault)
    transport.reply(record("default", "Default", 1, mac.webLayout()))
    #expect(await sync.create(name: "default", layout: mac))
    #expect(transport.calls.last?.path == "v1/workspaces/default")
    #expect(transport.calls.last?.body?["name"] == .string("Default"))
    #expect(sync.linked == "default" && sync.linkedRevision == 1 && !sync.canCreateDefault)
  }

  @Test func staleSaveRaisesAConflictAndOverwriteKeepsNewWebSurfaces() async throws {
    let transport = FakeWorkspaceTransport()
    let first = flat(["chat:a"], active: "chat:a")
    let sync = await loaded([record("team", "Team", 3, first, projection: hash)], transport: transport)
    #expect(sync.open("team")?.chats == ["a"])
    let mac = MacPaneLayout(tabs: ["a", "c"], selected: "c")

    let newer = flat(["chat:a", "file:/p/plan.md"], active: "file:/p/plan.md")
    transport.fail(HTTPFailure(status: 409))
    transport.reply(listing([record("team", "Team", 5, newer, projection: newerHash)]))
    #expect(await !sync.save(id: "team", layout: mac))
    let put = transport.calls[1]
    #expect(put.method == "PUT" && put.path == "v1/workspaces/team")
    #expect(put.body?["revision"] == .number(3) && put.body?["projection"] == .string(hash))
    #expect(transport.calls.last?.method == "GET", "a conflict refreshes from the web")
    #expect(sync.conflict == "team" && sync.remoteChanged)

    let count = transport.calls.count
    #expect(await !sync.save(id: "team", layout: mac), "a known stale save never reaches the server")
    #expect(transport.calls.count == count && sync.conflict == "team")

    transport.reply(record("team", "Team", 6, flat(["chat:a", "chat:c", "file:/p/plan.md"], active: "chat:c")))
    #expect(await sync.save(id: "team", layout: mac, overwrite: true))
    let overwrite = try #require(transport.calls.last)
    #expect(overwrite.body?["revision"] == .number(5) && overwrite.body?["projection"] == .string(newerHash))
    #expect(overwrite.body?["layout"]["tabs"] == strings(["chat:a", "chat:c", "file:/p/plan.md"]))
    #expect(sync.conflict == nil && sync.linkedRevision == 6 && !sync.remoteChanged)
  }

  @Test func remoteDeletionUnlinksOnRefresh() async {
    let transport = FakeWorkspaceTransport()
    let sync = await loaded([record("team", "Team", 3, flat(["chat:a"], active: "chat:a"))], transport: transport)
    _ = sync.open("team")
    transport.reply(listing([]))
    await sync.refresh()
    #expect(sync.linked == nil && sync.notice != nil)
  }

  @Test func deleteSendsRevisionAndProjectionAndProtectsDefault() async throws {
    let transport = FakeWorkspaceTransport()
    let sync = await loaded(
      [
        record("default", "Default", 1, flat([], active: nil)),
        record("team", "Team", 3, flat(["chat:a"], active: "chat:a"), projection: hash),
      ], transport: transport)
    let before = transport.calls.count
    #expect(await !sync.delete(id: "default"))
    #expect(transport.calls.count == before)

    transport.deleteStatus(.failure(HTTPFailure(status: 409)))
    transport.reply(listing([record("team", "Team", 4, flat(["chat:a"], active: "chat:a"))]))
    #expect(await !sync.delete(id: "team"))
    #expect(transport.calls[before].query == ["revision": "3", "projection": hash])
    #expect(sync.problem != nil && sync.record("team")?.revision == 4)

    _ = sync.open("team")
    transport.deleteStatus(.success(204))
    #expect(await sync.delete(id: "team"))
    #expect(transport.calls.last?.query == ["revision": "4"])
    #expect(sync.records.map(\.id) == [] && sync.linked == nil)
  }

  @Test func renameKeepsTheLayoutAndValidatesFirst() async throws {
    let transport = FakeWorkspaceTransport()
    let layout = mixedLayout()
    let sync = await loaded(
      [record("team", "Team", 3, layout), record("ops", "Ops", 1, flat([], active: nil))], transport: transport)
    let before = transport.calls.count
    #expect(await !sync.rename(id: "team", to: "ops"))
    #expect(await !sync.rename(id: "team", to: "Default"))
    #expect(transport.calls.count == before && sync.problem != nil)

    _ = sync.open("team")
    transport.reply(record("team", "Design", 4, layout))
    #expect(await sync.rename(id: "team", to: " Design "))
    let put = try #require(transport.calls.last)
    #expect(put.body?["layout"] == layout && put.body?["revision"] == .number(3) && put.body?["name"] == .string("Design"))
    #expect(sync.record("team")?.name == "Design" && sync.linkedRevision == 4 && !sync.remoteChanged)
  }
}
