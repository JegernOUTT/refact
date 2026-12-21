#if os(macOS)
  import Combine
  import Foundation
  import Testing
  @testable import RefactKit

  @Suite("Rail navigation") @MainActor struct MacRailTests {
    func client(member: Bool = false) throws -> APIClient {
      let user = BusFixtures.json(#"{"mode":"on","caller":{"kind":"account","account":{"id":"m","role":"user"}}}"#)
      return APIClient(baseURL: try #require(URL(string: "https://fixture.test/p/test/")), account: member ? user : .null)
    }

    @Test func dockKeepsSpaceForChatAndRestoresTheListAfterClosing() {
      let files = MacDockLayout(width: 1220, panel: .files, requested: nil, showList: false)
      #expect(files.panelWidth == 280 && files.listWidth == 0)
      let narrow = MacDockLayout(width: 720, panel: .files, requested: 500, showList: true)
      #expect(narrow.listWidth == 0 && narrow.panelWidth <= 330)
      let restored = MacDockLayout(width: 720, panel: nil, requested: 500, showList: true)
      #expect(restored.listWidth >= 230 && restored.panelWidth == 0)
      for width: CGFloat in [720, 880, 990, 1220, 1600] {
        for panel in [Destination.files, .browser, .git, .apps] {
          for drag: CGFloat in [-100, 310, 10000] {
            let layout = MacDockLayout(width: width, panel: panel, requested: drag, showList: true)
            #expect(layout.panelWidth >= 260)
            #expect(width - layout.listWidth - layout.panelWidth - 53 >= 340)
            if width >= 990 { #expect(layout.listWidth > 0) }
          }
        }
      }
    }

    @Test func labeledGroupsMatchAuthorizedIconsAndToggleTheSamePanel() throws {
      for member in [false, true] {
        let nav = MacNavigation(api: try client(member: member))
        let items = nav.groups.flatMap { nav.destinations.filter($0.includes) }
        #expect(items == nav.destinations)
        #expect(items.contains(.browser) == !member)
        #expect(!items.contains(.active) && !items.contains(.chats))
        if member { #expect(!items.contains(.layouts)) }
        nav.togglePanel(.files)
        #expect(nav.panel == .files)
        nav.togglePanel(.browser)
        #expect(nav.panel == (member ? .files : .browser))
        nav.togglePanel(.git)
        nav.togglePanel(.git)
        #expect(nav.panel == nil)
      }
    }

    @Test func alertsRemainIndependentOfPanelAndConnection() throws {
      let api = try client()
      let model = WorkspaceModel(api: api, bus: EventBus(api: api), initial: "a")
      model.navigation.show(.files)
      var opened = 0
      let rail = MacRail(model: model, connected: false, listVisible: false, toggleList: {}, create: {},
        disconnect: {}, alerts: { opened += 1 }, unread: 143)
      rail.alerts()
      #expect(opened == 1 && model.navigation.panel == .files && model.selected == "a")
      #expect(MacDockLayout.railWidth == 50)
      #expect(RailBadge(count: 0).text == nil && RailBadge(count: -1).text == nil)
      #expect(RailBadge(count: 99).text == "99" && RailBadge(count: rail.unread).text == "99+")
    }

    @Test func foldedKeyboardFocusRetainsSessionsAndDrafts() throws {
      let api = try client()
      let model = WorkspaceModel(api: api, bus: EventBus(api: api), initial: "first")
      model.open("second")
      let state = model.panes
      let tab = model.session(for: "first")
      model.drafts["first"] = "unsent  \n"
      state.layout.split(state.layout.focused, axis: .row)
      let narrow = CGRect(x: 0, y: 0, width: 340, height: 480)
      for expected in ["first", "second", "first"] {
        let next = try #require(state.layout.adjacentPane(1))
        state.focus(next, in: model)
        #expect(state.layout.chatFrames(in: narrow, gap: 1).panes == [next: narrow])
        #expect(model.selected == expected && state.layout.focusedChat == expected)
      }
      #expect(model.session(for: "first").apps === tab.apps)
      #expect(model.session(for: "first").composer === tab.composer)
      #expect(model.drafts["first"] == "unsent  \n" && model.tabs == ["first", "second"])
    }

    @Test func localShortcutsNeverSwitchChatsOrSurviveDisconnect() throws {
      let api = try client()
      let model = WorkspaceModel(api: api, bus: EventBus(api: api), initial: "first")
      let nav = model.navigation
      let first = RailTarget.app("one")
      let next = RailTarget.file("/fixture/Report.txt")
      nav.toggle(first, title: "Chart")
      nav.toggle(next, title: "Report.txt")
      nav.reveal(first)
      #expect(nav.panel == .apps && nav.request == first)
      nav.reveal(next)
      nav.resolve(first, available: false)
      #expect(nav.request == next && nav.panel == .files && nav.contains(first))
      nav.resolve(next, available: false)
      #expect(!nav.contains(next) && nav.notice != nil)
      nav.toggle(first, title: "Chart")
      nav.reveal(first)
      #expect(nav.pins.isEmpty && nav.request == nil)
      #expect(model.selected == "first" && model.bus.status == "idle")
      nav.toggle(first, title: "Another")
      #expect(MacNavigation(api: api).pins.isEmpty)
    }

    @Test func tabSessionPreservesAttachmentsAndReleasesThemOnClose() throws {
      let api = try client()
      let model = WorkspaceModel(api: api, bus: EventBus(api: api), initial: "first")
      let original = model.session(for: "first")
      let image = ComposerImage(dataURL: "data:image/png;base64,AA==", width: 1, height: 1, thumbnail: nil)
      original.composer.beginImport()
      original.composer.finishImport(.success(image))
      model.open("second")
      #expect(model.session(for: "second").composer.images.isEmpty)
      model.open("first")
      #expect(model.session(for: "first") === original)
      #expect(model.session(for: "first").composer.images == [image])
      model.close("first")
      model.open("first")
      #expect(model.session(for: "first").composer.images.isEmpty)
    }

    @Test func memberCannotPinOrOpenBrowser() throws {
      let nav = MacNavigation(api: try client(member: true))
      let target = RailTarget.browser(BrowserFence(runtimeID: "r", tabID: "t"))
      nav.toggle(target, title: "No access")
      nav.show(.browser)
      nav.reveal(target)
      #expect(nav.pins.isEmpty && nav.panel == nil && nav.request == nil)
      #expect(!nav.destinations.contains(.layouts))
    }

    @Test func cancelledPinReleasesSelectionWithoutCallingBack() throws {
      let api = try client()
      let session = BrowserSession(api: api, bus: EventBus(api: api))
      session.reveal(BrowserFence(runtimeID: "r", tabID: "pending")) { _ in Issue.record("cancelled") }
      session.cancelPinRequest()
      session.selectTab("chosen")
      #expect(session.selectedTabID == "chosen")
    }

    @Test func resolvesOnlyFreshBrowserTabOfPinnedRuntime() async throws {
      let h = EventBusHarness()
      let session = BrowserSession(api: try client(), bus: h.bus)
      defer { session.setVisible(false); h.bus.stop() }
      let key = TopicKey(topic: "browser.status", scope: BusFixtures.scope)
      let existing = BrowserFence(runtimeID: "r", tabID: "second")
      var outcomes = [Bool]()
      session.reveal(existing) { outcomes.append($0) }
      session.setVisible(true)
      await h.admit()
      #expect(outcomes.isEmpty && !session.streamEnabled)
      let payload = BusFixtures.json(#"{"project_id":"test","runtime_id":"r","running":true,"connected":true,"active_tab":"first","tabs":[{"tab_id":"first","url":"","title":"A"},{"tab_id":"second","url":"","title":"B"}]}"#)
      h.send(BusFixtures.record(key, "snapshot", "0", 1, payload))
      #expect(await busEventually(h.scheduler) { outcomes == [true] })
      #expect(session.selectedTabID == "second")
      session.reveal(BrowserFence(runtimeID: "other", tabID: "second")) { outcomes.append($0) }
      #expect(outcomes == [true, false] && session.selectedTabID == nil && !session.streamEnabled)
      session.reveal(BrowserFence(runtimeID: "r", tabID: "gone")) { outcomes.append($0) }
      #expect(outcomes == [true, false, false] && session.selectedClosed)
      session.selectTab("first")
      #expect(session.selectedTabID == "first" && !session.selectedClosed)
    }

    @Test func paneFocusAndDraftPublication() throws {
      let api = try client()
      let model = WorkspaceModel(api: api, bus: EventBus(api: api), initial: "a")
      let state = model.panes
      let original = state.layout.focused
      let draft = model.drafts.editor(for: "a")
      var changes = 0
      let sink = model.objectWillChange.sink { changes += 1 }
      defer { sink.cancel() }
      for _ in 0..<100 { draft.text += "x" }
      model.navigation.showsChats.toggle()
      model.navigation.showsChats.toggle()
      #expect(changes == 0 && model.drafts["a"]?.count == 100)
      state.layout.split(original, axis: .row)
      let empty = state.layout.focused
      state.layout.toggleZoom()
      state.focus(original, in: model)
      #expect(model.selected == "a" && state.layout.zoomed == nil)
      state.focus(empty, in: model)
      #expect(model.selected == nil && model.tabs == ["a"])
      state.focus(original, in: model)
      #expect(model.drafts.editor(for: "a") === draft)
      model.drafts["a"] = nil
      #expect(draft.text.isEmpty && model.drafts["a"] == nil)
    }
  }
#endif
