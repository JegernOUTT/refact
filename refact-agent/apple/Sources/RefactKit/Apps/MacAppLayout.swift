#if os(macOS)
  import Foundation
  import Observation

  @MainActor @Observable final class MacAppSession {
    private var source: MacAppLayout?
    private var revision: Int?
    private var requested: (binding: String, app: String, revision: Int)?
    var layout = MacAppLayout()
    private var revealOnRestore = false

    func revealChat() {
      requested = nil
      revealOnRestore = source == nil
      layout.activate(MacAppLayout.chat)
    }

    func restore(_ snapshot: JSON) {
      let incoming = MacAppLayout(snapshot)
      let version = snapshot["revision"].int
      if source != incoming || revision != version {
        source = incoming
        revision = version
        layout = incoming
      }
      if revealOnRestore {
        layout.activate(MacAppLayout.chat)
        revealOnRestore = false
      }
      if let requested {
        if version == nil || (version ?? 0) >= requested.revision {
          self.requested = nil
          layout.reveal(requested.binding, app: requested.app, source: incoming)
        }
      }
    }

    func open(binding: String, app: String, revision expected: Int) {
      revealOnRestore = false
      if let revision, revision >= expected, let source {
        layout.reveal(binding, app: app, source: source)
      } else {
        requested = (binding, app, expected)
      }
    }
  }

  /// Local projection only. Tab identities are binding UUIDs, never catalog or chat IDs.
  struct MacAppLayout: Equatable {
    static let chat = "self"
    private(set) var panes = MacPaneLayout(tabs: [chat])
    private(set) var bindings: [String: String] = [:]
    private var available: [String: String] = [:]
    private(set) var invalid = false
    private(set) var folded = false

    init(_ workspace: JSON = .null) {
      guard workspace != .null else { return }
      guard AppWorkspaceModel.isValid(workspace) else {
        invalid = true
        return
      }
      var serial = 0
      var chatPane: String?
      func build(_ node: JSON) -> MacPaneNode {
        serial += 1
        let id = "app-pane-\(serial)"
        if node["kind"].string == "leaf" {
          let tabs = node["tabs"].array.map { tab in
            tab["kind"].string == "chat" ? Self.chat : tab["binding_id"].string ?? ""
          }
          if tabs.contains(Self.chat) { chatPane = id }
          return .leaf(MacPaneLeaf(id: id, tabs: tabs, active: tabs[node["active"].int ?? 0]))
        }
        let sizes = node["sizes"].array.compactMap(\.double)
        let scale = sizes.max() ?? 1
        return .split(
          id: id, axis: node["direction"].string == "horizontal" ? .row : .col,
          children: node["children"].array.map(build),
          sizes: MacPaneLayout.normalized(sizes.map { $0 / scale }, count: sizes.count))
      }
      let root = build(workspace["layout"])
      panes = MacPaneLayout(root: root, focused: chatPane ?? root.id, serial: serial)
      if chatPane == nil, let first = panes.leaves.first {
        // The wire format allows zero self tabs. Always leave a way back to the conversation.
        panes.focus(first.id)
        panes.reconcile(tabs: panes.chats + [Self.chat], selected: nil, follow: false)
        if let active = first.active { panes.activate(active) }
      }
      let displayed = Set(panes.chats)
      for binding in AppWorkspaceModel.bindings(workspace) {
        available[binding.bindingID] = binding.appID
        if displayed.contains(binding.bindingID) { bindings[binding.bindingID] = binding.appID }
      }
    }

    func target(for binding: String, app: CatalogApp?, chatID: String, account: JSON) -> AppSurfaceTarget? {
      guard !chatID.isEmpty, let app, bindings[binding] == app.id,
        let revision = app.activeRevision, !revision.isEmpty
      else { return nil }
      let live = AppsAccess.canManage(account)
      return AppSurfaceTarget(
        appID: app.id, name: app.name, revision: revision,
        bindingID: live ? binding : nil, chatID: live ? chatID : nil, live: live)
    }

    mutating func activate(_ tab: String) {
      if panes.focusedChat != tab { panes.activate(tab) }
    }

    mutating func reveal(_ binding: String, app: String, source: MacAppLayout) {
      guard source.available[binding] == app else { return }
      if bindings[binding] == nil {
        if source.bindings.count == 1 && source.bindings[binding] != nil && bindings.isEmpty {
          self = source
        } else {
          bindings[binding] = app
          panes.reconcile(tabs: panes.chats + [binding], selected: binding, follow: true)
        }
      }
      activate(binding)
    }

    mutating func close(_ binding: String) {
      guard bindings.removeValue(forKey: binding) != nil else { return }
      panes.remove(binding)
      if panes.leaves.count == 1 { folded = false }
    }

    mutating func toggleFold() {
      folded.toggle()
      if folded { panes.activate(Self.chat) }
    }

    /// Folding is temporary, so widening the window restores the saved split and local sizes.
    func presentation(in bounds: CGRect) -> MacPaneLayout {
      guard panes.leaves.count > 1 else { return panes }
      if !folded, bounds.width >= 840, panes.leaves.count <= MacPaneLayout.maxLeaves,
        fits(panes, in: bounds)
      { return panes }
      return MacPaneLayout(tabs: panes.chats, selected: panes.focusedChat)
    }

    private func fits(_ layout: MacPaneLayout, in bounds: CGRect) -> Bool {
      let frames = layout.frames(in: bounds, gap: 1)
      return layout.leaves.allSatisfy { leaf in
        guard let rect = frames.panes[leaf.id] else { return false }
        return leaf.tabs.contains(Self.chat)
          ? rect.width >= 360 && rect.height >= 300
          : rect.width >= 220 && rect.height >= 150
      }
    }

    mutating func resize(_ divider: MacPaneDivider, to fraction: Double, in bounds: CGRect) {
      var trial = panes
      if trial.resize(divider.split, divider: divider.index, to: fraction), fits(trial, in: bounds) {
        panes = trial
      }
    }
  }
#endif
