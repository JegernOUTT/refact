import Foundation
import Testing

@testable import RefactKit

private let app = "11111111-1111-4111-8111-111111111111"
private let otherApp = "44444444-4444-4444-8444-444444444444"
private let binding = "22222222-2222-4222-8222-222222222222"
private let fresh = "33333333-3333-4333-8333-333333333333"

private func json(_ text: String) -> JSON { JSON.appsParse(text)! }

@Suite struct AppWorkspaceTests {
  @Test func validatesBindingsAndLayout() {
    #expect(AppWorkspaceModel.isValid(AppWorkspaceModel.empty()))
    let valid = json(
      #"{"schema_version":1,"revision":4,"bindings":[{"binding_id":"\#(binding)","app_id":"\#(app)","params":{},"state":{}}],"layout":{"kind":"split","direction":"horizontal","sizes":[0.5,0.5],"children":[{"kind":"leaf","tabs":[{"kind":"chat","ref":"self"}]},{"kind":"leaf","tabs":[{"kind":"app","binding_id":"\#(binding)"}],"active":0}]}}"#
    )
    #expect(AppWorkspaceModel.isValid(valid))
    #expect(AppWorkspaceModel.revision(valid) == 4)
    // Unknown binding in layout, duplicate tab, bad active index, bad schema, non-UUID ids.
    #expect(!AppWorkspaceModel.isValid(json(#"{"schema_version":1,"revision":0,"bindings":[],"layout":{"kind":"leaf","tabs":[{"kind":"app","binding_id":"\#(binding)"}]}}"#)))
    #expect(!AppWorkspaceModel.isValid(json(#"{"schema_version":1,"revision":0,"bindings":[],"layout":{"kind":"leaf","tabs":[{"kind":"chat","ref":"self"},{"kind":"chat","ref":"self"}]}}"#)))
    #expect(!AppWorkspaceModel.isValid(json(#"{"schema_version":1,"revision":0,"bindings":[],"layout":{"kind":"leaf","tabs":[{"kind":"chat","ref":"self"}],"active":1}}"#)))
    #expect(!AppWorkspaceModel.isValid(json(#"{"schema_version":2,"revision":0,"bindings":[],"layout":{"kind":"leaf","tabs":[{"kind":"chat","ref":"self"}]}}"#)))
    #expect(!AppWorkspaceModel.isValid(json(#"{"schema_version":1,"revision":0,"bindings":[{"binding_id":"b","app_id":"\#(app)","params":{},"state":{}}],"layout":{"kind":"leaf","tabs":[{"kind":"chat","ref":"self"}]}}"#)))
    #expect(!AppWorkspaceModel.isValid(json(#"{"schema_version":1,"revision":0,"bindings":[],"layout":{"kind":"split","direction":"diagonal","sizes":[1,1],"children":[{"kind":"leaf","tabs":[{"kind":"chat","ref":"self"}]},{"kind":"leaf","tabs":[{"kind":"chat","ref":"self"}]}]}}"#)))
  }

  @Test func pinAddsBindingBesideTheChat() throws {
    let pinned = try #require(AppWorkspaceModel.pin(AppWorkspaceModel.empty(), appID: app, bindingID: fresh))
    #expect(pinned.created)
    #expect(pinned.bindingID == fresh)
    #expect(AppWorkspaceModel.isValid(pinned.workspace))
    let layout = pinned.workspace["layout"]
    #expect(layout["kind"].string == "split")
    #expect(layout["direction"].string == "horizontal")
    #expect(layout["children"].array[0]["tabs"].array[0]["kind"].string == "chat")
    #expect(layout["children"].array[1]["tabs"].array[0]["binding_id"].string == fresh)
    let bindings = AppWorkspaceModel.bindings(pinned.workspace)
    #expect(bindings.count == 1)
    #expect(bindings[0].appID == app)
    #expect(pinned.workspace["bindings"].array[0]["params"] == .object([:]))
  }

  @Test func pinReusesExistingBindingWithoutChanges() throws {
    let first = try #require(AppWorkspaceModel.pin(AppWorkspaceModel.empty(), appID: app, bindingID: fresh))
    let again = try #require(AppWorkspaceModel.pin(first.workspace, appID: app, bindingID: binding))
    #expect(!again.created)
    #expect(again.bindingID == fresh)
    #expect(again.workspace == first.workspace)
    let second = try #require(AppWorkspaceModel.pin(first.workspace, appID: otherApp, bindingID: binding))
    #expect(second.created)
    #expect(AppWorkspaceModel.bindings(second.workspace).map(\.appID) == [app, otherApp])
  }

  @Test func pinFallsBackWhenTheLayoutIsFull() throws {
    // A layout with empty leaves is invalid and must never be rewritten.
    var node = json(#"{"kind":"leaf","tabs":[{"kind":"chat","ref":"self"}]}"#)
    for _ in 0..<6 {
      node = .object([
        "kind": .string("split"), "direction": .string("vertical"), "sizes": .array([.number(1), .number(1)]),
        "children": .array([node, json(#"{"kind":"leaf","tabs":[]}"#)]),
      ])
    }
    var workspace = AppWorkspaceModel.empty()
    workspace["layout"] = node
    #expect(!AppWorkspaceModel.isValid(workspace))
    #expect(AppWorkspaceModel.pin(workspace, appID: app, bindingID: fresh) == nil)

    // Chat leaf at the maximum depth: another split would exceed it, so the tab joins the chat leaf.
    var deep = json(#"{"kind":"leaf","tabs":[{"kind":"chat","ref":"self"}]}"#)
    var ids: [String] = []
    for index in 0..<6 {
      let id = String(format: "5555555%01x-5555-4555-8555-555555555555", index)
      ids.append(id)
      deep = .object([
        "kind": .string("split"), "direction": .string("vertical"), "sizes": .array([.number(1), .number(1)]),
        "children": .array([deep, .object(["kind": .string("leaf"), "tabs": .array([.object(["kind": .string("app"), "binding_id": .string(id)])])])]),
      ])
    }
    var full = AppWorkspaceModel.empty()
    full["bindings"] = .array(ids.map { .object(["binding_id": .string($0), "app_id": .string(otherApp), "params": .object([:]), "state": .object([:])]) })
    full["layout"] = deep
    #expect(AppWorkspaceModel.isValid(full))
    let pinned = try #require(AppWorkspaceModel.pin(full, appID: app, bindingID: fresh))
    #expect(pinned.created)
    #expect(AppWorkspaceModel.isValid(pinned.workspace))
    var leaf = pinned.workspace["layout"]
    while leaf["kind"].string == "split" { leaf = leaf["children"].array[0] }
    #expect(leaf["tabs"].array.map { $0["binding_id"].string } == [nil, fresh])
  }

  @Test func pinRefusesInvalidInputs() {
    #expect(AppWorkspaceModel.pin(.null, appID: app) == nil)
    #expect(AppWorkspaceModel.pin(AppWorkspaceModel.empty(), appID: "not-a-uuid") == nil)
    #expect(AppWorkspaceModel.pin(AppWorkspaceModel.empty(), appID: app, bindingID: "AAAAAAAA-BBBB-4CCC-8DDD-EEEEEEEEEEEE") == nil)
  }
}

#if os(macOS)
  @Suite struct MacAppLayoutTests {
    private let wide = CGRect(x: 0, y: 0, width: 1001, height: 802)
    private let narrow = CGRect(x: 0, y: 0, width: 650, height: 800)

    private func saved() throws -> JSON {
      try #require(AppWorkspaceModel.pin(AppWorkspaceModel.empty(), appID: app, bindingID: binding)).workspace
    }

    @MainActor @Test func alertRevealsChatBeforeAndAfterRestoringApps() throws {
      let session = MacAppSession()
      let initial = try saved()
      session.revealChat()
      session.restore(initial)
      #expect(session.layout.presentation(in: narrow).focusedChat == MacAppLayout.chat)
      session.layout.activate(binding)
      #expect(session.layout.presentation(in: narrow).focusedChat == binding)
      session.revealChat()
      #expect(session.layout.presentation(in: narrow).focusedChat == MacAppLayout.chat)
      #expect(session.layout.bindings[binding] == app)
    }

    @MainActor @Test func reopeningAClosedBindingLeavesOtherClosedAppsAlone() throws {
      let session = MacAppSession()
      let initial = try saved()
      let pair = try #require(AppWorkspaceModel.pin(initial, appID: otherApp, bindingID: fresh))
      session.restore(pair.workspace)
      session.layout.close(binding)
      session.layout.close(fresh)
      session.open(binding: binding, app: app, revision: AppWorkspaceModel.revision(pair.workspace))
      #expect(session.layout.bindings == [binding: app])
      #expect(!session.layout.panes.chats.contains(fresh))
    }

    @MainActor @Test func localChangesSurviveRemountButDoNotOverrideNewBindings() throws {
      let session = MacAppSession()
      let snapshot = try saved()
      session.restore(snapshot)
      session.layout.close(binding)
      session.restore(snapshot)
      #expect(session.layout.bindings.isEmpty)
      session.open(binding: binding, app: app, revision: AppWorkspaceModel.revision(snapshot))
      session.open(binding: binding, app: app, revision: AppWorkspaceModel.revision(snapshot))
      #expect(session.layout.panes.chats.filter { $0 == binding }.count == 1)
      #expect(session.layout.presentation(in: narrow).focusedChat == binding)
      session.layout.activate(MacAppLayout.chat)
      session.restore(snapshot)
      #expect(session.layout.presentation(in: narrow).focusedChat == MacAppLayout.chat)
      session.restore(.null)
      #expect(session.layout.bindings.isEmpty)
      session.open(binding: binding, app: otherApp, revision: 1)
      var next = snapshot
      next["revision"] = .number(1)
      session.restore(next)
      #expect(session.layout.panes.focusedChat == MacAppLayout.chat)
    }

    @Test func restoresFromChatStreamAndClearsOnUpdateOrReset() throws {
      let workspace = try saved()
      var payload = ChatFixture.snapshot(seq: 10).payload
      payload["thread"]["app_workspace"] = workspace
      let snapshot = ChatFrame(type: "snapshot", payload: payload)
      var state = ChatState(chatID: ChatFixture.chatID)
      _ = state.receive(snapshot)
      let layout = MacAppLayout(state.thread["app_workspace"])
      #expect(layout.bindings == [binding: app])
      #expect(layout.panes.mountedChats == [MacAppLayout.chat, binding])
      #expect(state.thread["auto_approve_editing_tools"] == .bool(false))
      _ = state.receive(ChatFixture.delta(11, "thread_updated", #""app_workspace":null"#))
      #expect(MacAppLayout(state.thread["app_workspace"]).bindings.isEmpty)
      _ = state.receive(ChatFixture.delta(12, "thread_updated", #""app_workspace":\#(workspace.appsText)"#))
      #expect(MacAppLayout(state.thread["app_workspace"]) == layout)
      _ = state.receive(ChatFrame(type: "reset", payload: .null))
      #expect(MacAppLayout(state.thread["app_workspace"]) == MacAppLayout())
    }

    @Test func sizesAndTabSelectionAreLocal() throws {
      let workspace = try saved()
      var layout = MacAppLayout(workspace)
      let frames = layout.presentation(in: wide).frames(in: wide, gap: 1)
      let handle = try #require(frames.dividers.first)
      #expect(handle.axis == .row)
      #expect(handle.rect.minX == 500)
      layout.resize(handle, to: 0.6, in: wide)
      #expect(layout.panes.boundary(handle.split, divider: 0) == 0.6)
      layout.resize(handle, to: 1, in: wide)
      #expect(layout.panes.boundary(handle.split, divider: 0) == 0.6)
      #expect(layout.presentation(in: narrow).mountedChats == [MacAppLayout.chat])
      layout.activate(binding)
      #expect(layout.presentation(in: narrow).mountedChats == [binding])
      #expect(layout.presentation(in: wide).mountedChats == [MacAppLayout.chat, binding])
      layout.toggleFold()
      #expect(layout.presentation(in: wide).mountedChats == [MacAppLayout.chat])
      layout.toggleFold()
      #expect(layout.presentation(in: wide).mountedChats == [MacAppLayout.chat, binding])
      layout.close(binding)
      #expect(layout.bindings.isEmpty)
      #expect(layout.panes.mountedChats == [MacAppLayout.chat])
      #expect(MacAppLayout(workspace).panes.boundary(handle.split, divider: 0) == 0.5)
    }

    @Test func preservesVerticalPanesAndSavedActiveTab() throws {
      var workspace = try saved()
      var second = workspace["bindings"].array[0]
      second["binding_id"] = .string(fresh)
      workspace["bindings"] = .array(workspace["bindings"].array + [second])
      workspace["layout"] = json(#"""
        {"kind":"split","direction":"vertical","sizes":[2,1],"children":[
          {"kind":"leaf","tabs":[{"kind":"chat","ref":"self"},{"kind":"app","binding_id":"\#(binding)"}],"active":1},
          {"kind":"leaf","tabs":[{"kind":"app","binding_id":"\#(fresh)"}]}
        ]}
        """#)
      var layout = MacAppLayout(workspace)
      #expect(layout.panes.mountedChats == [binding, fresh])
      #expect(layout.presentation(in: narrow).mountedChats == [binding])
      let handle = try #require(layout.presentation(in: wide).frames(in: wide, gap: 1).dividers.first)
      #expect(handle.axis == .col)
      #expect(handle.rect.minY == 534)
      layout.activate(MacAppLayout.chat)
      #expect(layout.panes.mountedChats == [MacAppLayout.chat, fresh])
      #expect(layout.bindings == [binding: app, fresh: app])
    }

    @Test func emptyInvalidAndUnusedBindingsNeverMount() throws {
      var workspace = try saved()
      workspace["layout"] = AppWorkspaceModel.empty()["layout"]
      #expect(MacAppLayout(workspace).bindings.isEmpty)
      #expect(!MacAppLayout(.null).invalid)
      workspace["schema_version"] = .number(2)
      let invalid = MacAppLayout(workspace)
      #expect(invalid.invalid)
      #expect(invalid.panes.mountedChats == [MacAppLayout.chat])
      #expect(invalid.bindings.isEmpty)
    }

    @Test @MainActor func catalogRecoversAndDiscardsUnavailableRevisions() {
      let catalog = AppsCatalogModel()
      let valid = BusEvent(type: "snapshot", payload: json(#"{"apps":[],"diagnostics":[]}"#))
      catalog.apply(valid)
      catalog.apply(BusEvent(type: "refreshing", payload: .null))
      #expect(catalog.stale && !catalog.unavailable)
      catalog.apply(BusEvent(type: "unavailable", payload: .null))
      #expect(catalog.unavailable)
      catalog.apply(valid)
      #expect(!catalog.stale && catalog.phase == .ready)
      catalog.apply(BusEvent(type: "reset", payload: .null))
      #expect(catalog.catalog == nil && catalog.phase == .loading)
    }

    @Test @MainActor func liveScopeUsesActiveRevisionAndPublishedModeHasNoHostAccess() async throws {
      let layout = MacAppLayout(try saved())
      let counter = CatalogApp(
        slug: "counter", manifest: AppManifestSummary(appID: app, name: "Counter", description: "",
          icon: nil, entrypoint: "ui/index.html"), revision: "draft", activeRevision: "published", artwork: nil)
      let chat = ChatFixture.chatID
      let live = try #require(layout.target(for: binding, app: counter, chatID: chat, account: .null))
      #expect(live.live && live.chatID == chat && live.bindingID == binding)
      #expect(live.revision == "published")
      #expect(layout.target(for: fresh, app: counter, chatID: chat, account: .null) == nil)
      #expect(layout.target(for: binding, app: nil, chatID: chat, account: .null) == nil)

      let member = json(#"{"caller":{"account":{"role":"user"}}}"#)
      let published = try #require(layout.target(for: binding, app: counter, chatID: chat, account: member))
      #expect(!published.live && published.chatID == nil && published.bindingID == nil)
      let api = APIClient(baseURL: try #require(URL(string: "https://example.invalid/")), account: member)
      let surface = AppSurfaceModel(target: published, api: api, bus: EventBus(api: api), staging: nil)
      let ready = try await surface.respond(to: .ready(sdkVersion: "1"))
      #expect(!ready.appsHas("chat_id") && !ready.appsHas("binding_id"))
      #expect(ready["state"] == .null)
      for request in [AppChildRequest.actionRequest(name: "test", payload: .null),
                      .contextStage(text: "test", label: nil), .eventEmit(name: "test", payload: .null)] {
        await #expect(throws: AppBridgeError.self) { try await surface.respond(to: request) }
      }
      surface.stop()

      let bound = AppSurfaceModel(target: live, api: api, bus: EventBus(api: api), staging: nil)
      bound.handle(BusEvent(type: "unavailable", payload: .null))
      #expect(bound.notice?.reconnect == true)
      #expect(bound.lease.active(connected: true) == nil)
      bound.stop()
    }
  }
#endif
