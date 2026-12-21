import SwiftUI

protocol WorkspaceSyncTransport: Sendable {
  func json(_ path: String, method: String, query: [String: String], body: JSON?) async throws -> JSON
  func workspaceDeleteStatus(_ path: String, query: [String: String]) async throws -> Int
}

extension APIClient: WorkspaceSyncTransport {
  func workspaceDeleteStatus(_ path: String, query: [String: String]) async throws -> Int {
    try await response(path, method: "DELETE", query: query).1.statusCode
  }
}

/// Naming and identity rules shared with the engine (`v1/workspaces`) and the web catalog.
enum WorkspaceNames {
  static let defaultID = "default"
  static let defaultName = "Default"
  static let maxRevision = Int(clamping: (Int64(1) << 53) - 1)

  static func validID(_ id: String) -> Bool { id.wholeMatch(of: #/[A-Za-z0-9_-]{1,128}/#) != nil }

  static func trimmed(_ name: String) -> String {
    name.trimmingCharacters(in: CharacterSet.whitespacesAndNewlines.union(CharacterSet(charactersIn: "\u{FEFF}")))
  }

  private static func hasControl(_ name: String) -> Bool {
    name.unicodeScalars.contains { $0.properties.generalCategory == .control }
  }

  static func storable(_ name: String, id: String) -> Bool {
    name == trimmed(name) && !name.isEmpty && name.utf16.count <= 64 && !hasControl(name)
      && (id == defaultID ? name == defaultName : name.lowercased() != defaultName.lowercased())
  }

  /// Why `raw` cannot name a workspace (`id` is the record being renamed, if any).
  static func problem(_ raw: String, renaming id: String?, in records: [SavedWorkspaceRecord]) -> String? {
    let name = trimmed(raw)
    if name.isEmpty { return "Enter a name." }
    if name.utf16.count > 64 { return "Use 64 characters or fewer." }
    if hasControl(name) { return "Remove control characters from the name." }
    if name.lowercased() == defaultName.lowercased() && id != defaultID { return "“\(defaultName)” is reserved." }
    if records.contains(where: { $0.id != id && $0.name.lowercased() == name.lowercased() }) {
      return "A workspace named “\(name)” already exists."
    }
    return nil
  }

  /// Deleted ids are retired by the engine, so every new workspace gets a fresh random id.
  static func freshID() -> String { "w" + UUID().uuidString.lowercased().replacingOccurrences(of: "-", with: "") }
}

/// One listed record of `GET v1/workspaces` (web `savedRecord`).
struct SavedWorkspaceRecord: Identifiable, Equatable, Sendable {
  let id: String
  let name: String
  let revision: Int
  let projection: String?
  let layout: JSON
  let chats: [String]
  let surfaceCount: Int

  init?(_ value: JSON) {
    guard let id = value["id"].string, WorkspaceNames.validID(id),
      let name = value["name"].string, WorkspaceNames.storable(name, id: id),
      let revision = value["revision"].int, revision > 0, revision <= WorkspaceNames.maxRevision,
      case .object(let fields) = value["layout"], Set(fields.keys) == ["tabs", "activeTabId", "groups"],
      WorkspaceLayoutCheck.valid(value["layout"]), let saved = SavedChatLayout(value)
    else { return nil }
    switch value["projection"] {
    case .null: projection = nil
    case .string(let hash) where hash.wholeMatch(of: #/[a-f0-9]{64}/#) != nil: projection = hash
    default: return nil
    }
    self.id = id
    self.name = name
    self.revision = revision
    self.layout = value["layout"]
    chats = saved.chats
    surfaceCount = saved.surfaceCount
  }

  var isDefault: Bool { id == WorkspaceNames.defaultID }
  var source: JSON { .object(["id": .string(id), "name": .string(name), "layout": layout]) }
}

/// The whole catalog; like the web client it is rejected when any record is malformed.
struct WorkspaceCatalog: Equatable, Sendable {
  var records: [SavedWorkspaceRecord]
  var defaultUnavailable: Bool

  init(records: [SavedWorkspaceRecord], defaultUnavailable: Bool = false) {
    self.records = records
    self.defaultUnavailable = defaultUnavailable
  }

  init?(_ value: JSON) {
    guard case .array(let rows) = value["workspaces"] else { return nil }
    var records = [SavedWorkspaceRecord]()
    for row in rows {
      guard let record = SavedWorkspaceRecord(row) else { return nil }
      records.append(record)
    }
    let unavailable: Bool
    switch value["defaultUnavailable"] {
    case .null: unavailable = false
    case .bool(let flag): unavailable = flag
    default: return nil
    }
    guard Set(records.map(\.id)).count == records.count,
      Set(records.map { $0.name.lowercased() }).count == records.count,
      !(unavailable && records.contains(where: \.isDefault))
    else { return nil }
    self.records = records
    defaultUnavailable = unavailable
  }

  func record(_ id: String) -> SavedWorkspaceRecord? { records.first { $0.id == id } }
}

/// Mirrors the engine's layout validation (`workspaces/layout.rs`), so exported layouts are known
/// to be accepted before any request is made.
enum WorkspaceLayoutCheck {
  static let maxSurfaces = 4096

  static func shareable(_ key: String) -> Bool {
    if key == "git:main" || key == "buddy:home" { return true }
    if let match = key.wholeMatch(of: #/(?:chat|task|app(?::standalone)?):([A-Za-z0-9_-]{1,128})/#) {
      return !reserved.contains(String(match.1))
    }
    if key.hasPrefix("browser:") {
      let id = key.dropFirst(8)
      return id != "main" && id.wholeMatch(of: #/[A-Za-z0-9_.:~-]{1,256}/#) != nil
    }
    if key.hasPrefix("file:") {
      let path = key.dropFirst(5)
      return path.utf8.count <= 4096 && !path.unicodeScalars.contains { $0.properties.generalCategory == .control }
        && (path.hasPrefix("/") || path.wholeMatch(of: #/[A-Za-z]:[\\/].*/#) != nil)
    }
    return false
  }

  private static let reserved: Set<String> = [
    "__proto__", "constructor", "toString", "toLocaleString", "valueOf", "hasOwnProperty", "isPrototypeOf",
    "propertyIsEnumerable", "__defineGetter__", "__defineSetter__", "__lookupGetter__", "__lookupSetter__",
  ]

  static func valid(_ layout: JSON) -> Bool {
    guard case .array(let raw) = layout["tabs"], raw.count <= maxSurfaces else { return false }
    let tabs = raw.compactMap(\.string)
    guard tabs.count == raw.count, Set(tabs).count == tabs.count, activeValid(layout["activeTabId"], tabs),
      case .object(let groups) = layout["groups"]
    else { return false }
    var surfaces = Set(tabs)
    for (anchor, group) in groups {
      var state = GroupState()
      guard tabs.contains(anchor), node(group["root"], depth: 1, &state),
        let focus = group["focusedLeafId"].string, state.leaves.contains(focus),
        state.tabs.remove(anchor) != nil
      else { return false }
      for tab in state.tabs {
        guard surfaces.insert(tab).inserted, surfaces.count <= maxSurfaces else { return false }
      }
    }
    return surfaces.allSatisfy(shareable)
  }

  private struct GroupState {
    var nodes = Set<String>()
    var leaves = Set<String>()
    var tabs = Set<String>()
  }

  private static func activeValid(_ active: JSON, _ tabs: [String]) -> Bool {
    switch active {
    case .null: return tabs.isEmpty
    case .string(let id): return tabs.contains(id)
    default: return false
    }
  }

  private static func node(_ value: JSON, depth: Int, _ state: inout GroupState) -> Bool {
    guard depth <= MacPaneLayout.maxLeaves, let id = value["id"].string,
      id.wholeMatch(of: #/n[0-9]{1,16}/#) != nil, state.nodes.insert(id).inserted
    else { return false }
    switch value["kind"].string {
    case "leaf":
      guard case .array(let raw) = value["tabIds"] else { return false }
      let ids = raw.compactMap(\.string)
      state.leaves.insert(id)
      guard ids.count == raw.count, state.leaves.count <= MacPaneLayout.maxLeaves,
        activeValid(value["activeTabId"], ids)
      else { return false }
      for tab in ids {
        guard state.tabs.insert(tab).inserted, state.tabs.count <= maxSurfaces else { return false }
      }
      return true
    case "split":
      guard ["row", "col"].contains(value["dir"].string ?? ""), case .array(let children) = value["children"],
        (2...MacPaneLayout.maxLeaves).contains(children.count), case .array(let sizes) = value["sizes"],
        sizes.count == children.count,
        sizes.allSatisfy({ ($0.double ?? 0).isFinite && ($0.double ?? 0) > 0 })
      else { return false }
      for child in children {
        guard node(child, depth: depth + 1, &state) else { return false }
      }
      return true
    default: return false
    }
  }
}

/// Native panes → web workspace layout (`portableWorkspace`): node ids `n0…` in preorder, chats as
/// `chat:<id>`. With a `base` record, the Mac only owns the chats it showed (`MacPaneLayout.imported`)
/// or shows now; every other surface keeps its place: chat-free groups stay untouched, and
/// files, browser, apps or tasks sharing a pane with Mac chats stay in that pane.
enum WorkspaceLayoutExport {
  typealias Entry = (key: String, group: JSON?)

  static func key(_ chat: String) -> String { "chat:" + chat }

  static func layout(_ mac: MacPaneLayout, preserving base: JSON?) -> JSON {
    let macKeys = Set(mac.chats.map(key))
    let shown = base.flatMap { MacPaneLayout.imported(.object(["layout": $0])) }?.chats ?? []
    let covered = Set(shown.map(key))
    let owned = macKeys.union(covered)
    let groups = base?["groups"] ?? .null
    var entries = [Entry]()
    var slot: Int?
    var attached = [String: [String]]()
    var anchors = [String]()
    if let active = base?["activeTabId"].string { anchors.append(active) }
    for tab in base?["tabs"].array.compactMap(\.string) ?? [] {
      let root = groups[tab]["root"]
      if root == .null {
        if owned.contains(tab) { slot = slot ?? entries.count } else { entries.append((key: tab, group: nil)) }
        continue
      }
      let leaves = leafTabs(root)
      guard leaves.joined().contains(where: { covered.contains($0) }) else {
        if let kept = pruned(groups[tab], anchor: tab, removing: macKeys) { entries.append(kept) }
        continue
      }
      slot = slot ?? entries.count
      anchors.append(tab)
      for tabs in leaves {
        let extras = tabs.filter { !owned.contains($0) }
        guard !extras.isEmpty else { continue }
        let host = tabs.compactMap { MacPaneLayout.chatID($0) }.compactMap { mac.leaf(containing: $0)?.id }.first
        if let host {
          attached[host, default: []] += extras
        } else {
          for extra in extras { entries.append((key: extra, group: nil)) }
        }
      }
    }
    let part = macEntries(mac, attached: attached, anchors: anchors)
    entries.insert(contentsOf: part.entries, at: min(slot ?? entries.count, entries.count))
    let keys = entries.map { $0.key }
    let active = part.active ?? base?["activeTabId"].string.flatMap { keys.contains($0) ? $0 : nil } ?? keys.first
    var out = [String: JSON]()
    for entry in entries { if let group = entry.group { out[entry.key] = group } }
    return .object([
      "tabs": .array(keys.map(JSON.string)), "activeTabId": active.map(JSON.string) ?? .null, "groups": .object(out),
    ])
  }

  private static func macEntries(_ mac: MacPaneLayout, attached: [String: [String]], anchors: [String])
    -> (entries: [Entry], active: String?)
  {
    guard let root = trimmed(mac.root, attached: attached) else { return ([], nil) }
    let focusKey = mac.focusedChat.map(key)
    func tabs(_ leaf: MacPaneLeaf) -> [String] { leaf.tabs.map(key) + (attached[leaf.id] ?? []) }
    if case .leaf(let leaf) = root {
      let all = tabs(leaf)
      let active = focusKey.flatMap { all.contains($0) ? $0 : nil } ?? leaf.active.map(key) ?? all.first
      return (all.map { (key: $0, group: JSON?.none) }, active)
    }
    var serial = 0
    var focused: String?
    var first: String?
    var treeTabs = [String]()
    func encode(_ node: MacPaneNode) -> JSON {
      let id = "n\(serial)"
      serial += 1
      switch node {
      case .leaf(let leaf):
        let ids = tabs(leaf)
        treeTabs += ids
        first = first ?? id
        if leaf.id == mac.focused { focused = id }
        return .object([
          "kind": .string("leaf"), "id": .string(id), "tabIds": .array(ids.map(JSON.string)),
          "activeTabId": (leaf.active.map(key) ?? ids.first).map(JSON.string) ?? .null,
        ])
      case .split(_, let axis, let children, let sizes):
        let encoded = children.map { encode($0) }
        let shares = MacPaneLayout.normalized(sizes, count: children.count).map { max($0, 1e-6) }
        let total = shares.reduce(0, +)
        return .object([
          "kind": .string("split"), "id": .string(id), "dir": .string(axis.rawValue),
          "children": .array(encoded), "sizes": .array(shares.map { JSON.number($0 / total) }),
        ])
      }
    }
    let tree = encode(root)
    let anchor = anchors.first(where: { treeTabs.contains($0) })
      ?? focusKey.flatMap { treeTabs.contains($0) ? $0 : nil } ?? treeTabs[0]
    let group = JSON.object(["root": tree, "focusedLeafId": .string(focused ?? first ?? "n0")])
    return ([(key: anchor, group: Optional(group))], anchor)
  }

  /// Drops panes with nothing to save and collapses splits left with one child.
  private static func trimmed(_ node: MacPaneNode, attached: [String: [String]]) -> MacPaneNode? {
    switch node {
    case .leaf(let leaf):
      return leaf.tabs.isEmpty && (attached[leaf.id] ?? []).isEmpty ? nil : node
    case .split(let id, let axis, let children, let sizes):
      let shares = MacPaneLayout.normalized(sizes, count: children.count)
      var kept = [(node: MacPaneNode, size: Double)]()
      for (index, child) in children.enumerated() {
        if let next = trimmed(child, attached: attached) { kept.append((next, shares[index])) }
      }
      if kept.isEmpty { return nil }
      if kept.count == 1 { return kept[0].node }
      return .split(id: id, axis: axis, children: kept.map { $0.node }, sizes: kept.map { $0.size })
    }
  }

  static func leafTabs(_ node: JSON, depth: Int = 0) -> [[String]] {
    guard depth < 64 else { return [] }
    switch node["kind"].string {
    case "leaf": return [node["tabIds"].array.compactMap(\.string)]
    case "split": return node["children"].array.flatMap { leafTabs($0, depth: depth + 1) }
    default: return []
    }
  }

  private static func leafIDs(_ node: JSON, depth: Int = 0) -> [String] {
    guard depth < 64 else { return [] }
    switch node["kind"].string {
    case "leaf": return node["id"].string.map { [$0] } ?? []
    case "split": return node["children"].array.flatMap { leafIDs($0, depth: depth + 1) }
    default: return []
    }
  }

  /// A chat-free (or uncovered) group minus chats now shown on the Mac, re-anchored if needed.
  private static func pruned(_ group: JSON, anchor: String, removing: Set<String>) -> Entry? {
    guard leafTabs(group["root"]).joined().contains(where: { removing.contains($0) }) else {
      return (key: anchor, group: Optional(group))
    }
    guard let root = prune(group["root"], removing, depth: 0) else { return nil }
    let remaining = leafTabs(root).flatMap { $0 }
    let leaves = leafIDs(root)
    let replacement = remaining.first(where: { $0.hasPrefix("chat:") }) ?? remaining.first
    guard let key = remaining.contains(anchor) ? anchor : replacement, let fallback = leaves.first else { return nil }
    let focus = group["focusedLeafId"].string.flatMap { leaves.contains($0) ? $0 : nil } ?? fallback
    return (key: key, group: Optional(JSON.object(["root": root, "focusedLeafId": .string(focus)])))
  }

  private static func prune(_ node: JSON, _ removing: Set<String>, depth: Int) -> JSON? {
    guard depth < 64 else { return nil }
    switch node["kind"].string {
    case "leaf":
      let tabs = node["tabIds"].array.compactMap(\.string)
      let kept = tabs.filter { !removing.contains($0) }
      if kept.isEmpty && !tabs.isEmpty { return nil }
      var next = node
      next["tabIds"] = .array(kept.map(JSON.string))
      let active = node["activeTabId"].string.flatMap { kept.contains($0) ? $0 : nil } ?? kept.first
      next["activeTabId"] = active.map(JSON.string) ?? .null
      return next
    case "split":
      let sizes = node["sizes"].array
      var children = [JSON]()
      var shares = [JSON]()
      for (index, child) in node["children"].array.enumerated() {
        guard let next = prune(child, removing, depth: depth + 1) else { continue }
        children.append(next)
        shares.append(index < sizes.count ? sizes[index] : .number(1))
      }
      if children.isEmpty { return nil }
      if children.count == 1 { return children[0] }
      var next = node
      next["children"] = .array(children)
      next["sizes"] = .array(shares)
      return next
    default: return nil
    }
  }
}

extension MacPaneLayout {
  /// The web layout for this pane tree, keeping `base`'s surfaces the Mac does not show.
  func webLayout(preserving base: JSON? = nil) -> JSON { WorkspaceLayoutExport.layout(self, preserving: base) }
}

/// Saved workspace layouts synchronised with the web catalog. Reads happen on demand; every write is
/// a single explicit user action guarded by the record's revision (and projection) so concurrent
/// web edits surface as a conflict instead of being overwritten. Results from a previous account
/// or project scope are discarded.
@MainActor final class WorkspaceSyncModel: ObservableObject {
  @Published private(set) var catalog: WorkspaceCatalog?
  @Published private(set) var loading = false
  @Published private(set) var busy = false
  @Published var problem: String?
  @Published private(set) var notice: String?
  /// Workspace whose save met a newer web revision; the user chooses reload or overwrite.
  @Published private(set) var conflict: String?
  /// Workspace this device opened, created or saved last; `linkedRevision` is the revision it saw.
  @Published private(set) var linked: String?
  @Published private(set) var linkedRevision: Int?
  private(set) var scope: String?
  private var transport: (any WorkspaceSyncTransport)?
  private var generation = 0
  private var loads = 0

  convenience init(api: APIClient) {
    self.init(transport: api.workspaceCaller == nil ? nil : api, scope: Self.scope(of: api))
  }

  init(transport: (any WorkspaceSyncTransport)?, scope: String?) {
    self.transport = scope == nil ? nil : transport
    self.scope = scope
  }

  /// Account + project identity; `nil` when the server does not allow workspace sync for the caller.
  static func scope(of api: APIClient) -> String? {
    api.workspaceCaller.map { api.baseURL.absoluteString + "\n" + $0 }
  }

  var enabled: Bool { transport != nil }
  var records: [SavedWorkspaceRecord] { catalog?.records ?? [] }
  func record(_ id: String) -> SavedWorkspaceRecord? { catalog?.record(id) }
  var canCreateDefault: Bool {
    guard let catalog else { return false }
    return !catalog.defaultUnavailable && catalog.record(WorkspaceNames.defaultID) == nil
  }
  /// The open workspace was saved elsewhere since this device loaded or saved it.
  var remoteChanged: Bool {
    guard let linked, let linkedRevision, let current = record(linked) else { return false }
    return current.revision != linkedRevision
  }

  func rebind(api: APIClient) {
    rebind(transport: api.workspaceCaller == nil ? nil : api, scope: Self.scope(of: api))
  }

  func rebind(transport: (any WorkspaceSyncTransport)?, scope: String?) {
    let next = scope == nil ? nil : transport
    guard scope != self.scope else {
      self.transport = next
      return
    }
    generation += 1
    self.scope = scope
    self.transport = next
    catalog = nil
    loading = false
    busy = false
    problem = nil
    notice = nil
    conflict = nil
    linked = nil
    linkedRevision = nil
  }

  func refresh() async {
    guard let transport else { return }
    let ticket = generation
    loads += 1
    let load = loads
    loading = true
    defer { if ticket == generation && load == loads { loading = false } }
    do {
      let value = try await transport.json("v1/workspaces", method: "GET", query: [:], body: nil)
      guard ticket == generation, load == loads else { return }
      guard let next = WorkspaceCatalog(value) else { throw ClientIssue.payload }
      catalog = next
      problem = nil
      if let linked, next.record(linked) == nil {
        self.linked = nil
        linkedRevision = nil
        if conflict == linked { conflict = nil }
        notice = "The open workspace was deleted on the web."
      }
    } catch {
      guard ticket == generation, load == loads, !(error is CancellationError) else { return }
      problem = Self.message(error)
    }
  }

  /// Links a saved workspace and returns its panes for the caller to show. Local only.
  func open(_ id: String) -> MacPaneLayout? {
    guard let record = record(id), let layout = MacPaneLayout.imported(record.source) else {
      problem = "This workspace can’t be opened here."
      return nil
    }
    link(record)
    conflict = nil
    notice = nil
    return layout
  }

  func dismissConflict() { conflict = nil }

  @discardableResult func create(name raw: String, layout: MacPaneLayout) async -> Bool {
    let typed = WorkspaceNames.trimmed(raw)
    let asDefault = typed.lowercased() == WorkspaceNames.defaultName.lowercased() && canCreateDefault
    if let issue = WorkspaceNames.problem(typed, renaming: asDefault ? WorkspaceNames.defaultID : nil, in: records) {
      problem = issue
      return false
    }
    let id = asDefault ? WorkspaceNames.defaultID : WorkspaceNames.freshID()
    let name = asDefault ? WorkspaceNames.defaultName : typed
    let body = Self.body(revision: 0, name: name, layout: layout.webLayout(), projection: nil)
    return await write(id: id, conflict: "A workspace with this name was created elsewhere. Pick another name.") {
      transport, ticket in
      let value = try await transport.json("v1/workspaces/\(id)", method: "PUT", query: [:], body: body)
      let saved = try Self.saved(value, id: id, after: 0)
      if ticket == self.generation {
        self.store(saved)
        self.link(saved)
      }
    }
  }

  /// Replaces a workspace's panes with `layout`. Without `overwrite`, a linked workspace that
  /// changed on the web since it was opened raises a conflict before any request is made.
  @discardableResult func save(id: String, layout: MacPaneLayout, overwrite: Bool = false) async -> Bool {
    guard let base = record(id) else {
      problem = "This workspace is no longer available. Refresh and try again."
      return false
    }
    if !overwrite, id == linked, let linkedRevision, linkedRevision != base.revision {
      conflict = id
      return false
    }
    let body = Self.body(
      revision: base.revision, name: base.name, layout: layout.webLayout(preserving: base.layout),
      projection: base.projection)
    return await write(id: id, conflict: nil) { transport, ticket in
      let value = try await transport.json("v1/workspaces/\(id)", method: "PUT", query: [:], body: body)
      let saved = try Self.saved(value, id: id, after: base.revision)
      if ticket == self.generation {
        self.store(saved)
        self.link(saved)
      }
    }
  }

  @discardableResult func rename(id: String, to raw: String) async -> Bool {
    guard let base = record(id), !base.isDefault else { return false }
    let name = WorkspaceNames.trimmed(raw)
    if let issue = WorkspaceNames.problem(name, renaming: id, in: records) {
      problem = issue
      return false
    }
    guard name != base.name else { return true }
    let body = Self.body(revision: base.revision, name: name, layout: base.layout, projection: base.projection)
    return await write(id: id, conflict: "“\(base.name)” changed on the web. Review it and try again.") {
      transport, ticket in
      let value = try await transport.json("v1/workspaces/\(id)", method: "PUT", query: [:], body: body)
      let saved = try Self.saved(value, id: id, after: base.revision)
      if ticket == self.generation {
        self.store(saved)
        if self.linked == id && self.linkedRevision == base.revision { self.linkedRevision = saved.revision }
      }
    }
  }

  @discardableResult func delete(id: String) async -> Bool {
    guard let base = record(id), !base.isDefault else { return false }
    var query = ["revision": String(base.revision)]
    if let projection = base.projection { query["projection"] = projection }
    return await write(id: id, conflict: "“\(base.name)” changed on the web. Review it and try again.") {
      transport, ticket in
      let status = try await transport.workspaceDeleteStatus("v1/workspaces/\(id)", query: query)
      guard status == 204 else { throw HTTPFailure(status: status) }
      if ticket == self.generation {
        self.catalog?.records.removeAll { $0.id == id }
        if self.linked == id {
          self.linked = nil
          self.linkedRevision = nil
        }
        if self.conflict == id { self.conflict = nil }
      }
    }
  }

  // MARK: Plumbing

  /// Runs one write. A 409 refreshes the catalog and either records a save conflict (`conflict`
  /// message nil) or reports `conflict` as a problem.
  private func write(
    id: String, conflict message: String?,
    _ body: (any WorkspaceSyncTransport, Int) async throws -> Void
  ) async -> Bool {
    guard let transport, !busy else { return false }
    let ticket = generation
    busy = true
    problem = nil
    notice = nil
    defer { if ticket == generation { busy = false } }
    do {
      try await body(transport, ticket)
      guard ticket == generation else { return false }
      if conflict == id { conflict = nil }
      return true
    } catch {
      guard ticket == generation else { return false }
      if (error as? HTTPFailure)?.status == 409 {
        await refresh()
        guard ticket == generation else { return false }
        if let message { problem = message } else { conflict = id }
      } else {
        problem = Self.message(error)
      }
      return false
    }
  }

  private func store(_ saved: SavedWorkspaceRecord) {
    var records = catalog?.records ?? []
    if let index = records.firstIndex(where: { $0.id == saved.id }) {
      records[index] = saved
    } else {
      records.append(saved)
    }
    catalog = WorkspaceCatalog(records: records, defaultUnavailable: catalog?.defaultUnavailable ?? false)
  }

  private func link(_ record: SavedWorkspaceRecord) {
    linked = record.id
    linkedRevision = record.revision
  }

  static func body(revision: Int, name: String, layout: JSON, projection: String?) -> JSON {
    var fields: [String: JSON] = ["revision": .number(Double(revision)), "name": .string(name), "layout": layout]
    if let projection { fields["projection"] = .string(projection) }
    return .object(fields)
  }

  /// A PUT reply: the stored record (web `save` rejects a wrong id or a non-advancing revision).
  static func saved(_ value: JSON, id: String, after revision: Int) throws -> SavedWorkspaceRecord {
    guard let saved = SavedWorkspaceRecord(value), saved.id == id, saved.revision > revision else {
      throw ClientIssue.payload
    }
    return saved
  }

  static func message(_ error: Error) -> String {
    guard let http = error as? HTTPFailure else { return error.localizedDescription }
    switch http.status {
    case 400: return "The server rejected this workspace layout."
    case 401: return ClientIssue.login.rawValue
    case 403: return "You don’t have permission to change this workspace."
    case 409: return "This workspace changed on the server."
    case 503: return "Saved workspaces are temporarily unavailable."
    default: return http.detail ?? http.localizedDescription
    }
  }
}

/// Saved workspace list with create, save, switch, rename, delete and conflict handling. Pass
/// `current` to allow saving this device's panes; without it the list only reads, switches,
/// renames and deletes.
struct WorkspaceLayoutsView: View {
  @ObservedObject var sync: WorkspaceSyncModel
  let title: (String) -> String
  let current: (() -> MacPaneLayout)?
  let open: (MacPaneLayout) -> Void
  @State private var newName = ""
  @State private var renaming: SavedWorkspaceRecord?
  @State private var renameText = ""
  @State private var deleting: SavedWorkspaceRecord?
  @State private var replacing: SavedWorkspaceRecord?

  init(
    sync: WorkspaceSyncModel, title: @escaping (String) -> String, current: (() -> MacPaneLayout)?,
    open: @escaping (MacPaneLayout) -> Void
  ) {
    self.sync = sync
    self.title = title
    self.current = current
    self.open = open
  }

  var body: some View {
    List {
      if !sync.enabled {
        Text("Saved workspaces need an account with workspace sync on this server.").foregroundStyle(.secondary)
      } else {
        status
        if current != nil { createSection }
        savedSection
      }
    }
    .task { if sync.enabled && sync.catalog == nil { await sync.refresh() } }
    .refreshable { await sync.refresh() }
    .confirmationDialog(
      "Delete “\(deleting?.name ?? "")”?", isPresented: presence($deleting), titleVisibility: .visible,
      presenting: deleting
    ) { record in
      Button("Delete Workspace", role: .destructive) { Task { await sync.delete(id: record.id) } }
      Button("Cancel", role: .cancel) {}
    } message: { _ in
      Text("Removes it for everyone using this project. Chats are not deleted.")
    }
    .confirmationDialog(
      "Replace “\(replacing?.name ?? "")”?", isPresented: presence($replacing), titleVisibility: .visible,
      presenting: replacing
    ) { record in
      Button("Replace Panes") { if let current { save(record.id, layout: current()) } }
      Button("Cancel", role: .cancel) {}
    } message: { _ in
      Text("Its chat panes become this layout. Files, browser and other web surfaces in it are kept.")
    }
    .sheet(item: $renaming) { record in renameSheet(record) }
  }

  private func presence<T>(_ value: Binding<T?>) -> Binding<Bool> {
    Binding(get: { value.wrappedValue != nil }, set: { if !$0 { value.wrappedValue = nil } })
  }

  @ViewBuilder private var status: some View {
    if let id = sync.conflict, let record = sync.record(id) {
      Section {
        Label("“\(record.name)” changed on the web since you opened it.", systemImage: "exclamationmark.triangle")
        Button("Load Web Version") { switchTo(record) }
        if let current {
          Button("Overwrite with This Layout") { save(id, layout: current(), overwrite: true) }
        }
        Button("Keep Editing", role: .cancel) { sync.dismissConflict() }
      }
      .disabled(sync.busy)
    }
    if let problem = sync.problem {
      Section {
        Text(problem).foregroundStyle(.red)
        Button("Dismiss") { sync.problem = nil }
      }
    }
    if let notice = sync.notice {
      Section { Text(notice).foregroundStyle(.secondary) }
    }
  }

  private var newNameProblem: String? {
    guard !WorkspaceNames.trimmed(newName).isEmpty else { return nil }
    let asDefault = WorkspaceNames.trimmed(newName).lowercased() == WorkspaceNames.defaultName.lowercased()
      && sync.canCreateDefault
    return WorkspaceNames.problem(newName, renaming: asDefault ? WorkspaceNames.defaultID : nil, in: sync.records)
  }

  private var createSection: some View {
    Section {
      if let id = sync.linked, let record = sync.record(id), let current {
        Button {
          save(id, layout: current())
        } label: {
          Label("Save Changes to “\(record.name)”", systemImage: "square.and.arrow.down")
        }
        .disabled(sync.busy)
      }
      TextField("New workspace name", text: $newName)
        .onSubmit(create)
      Button {
        create()
      } label: {
        Label("Save as New Workspace", systemImage: "plus.rectangle.on.rectangle")
      }
      .disabled(sync.busy || sync.catalog == nil || WorkspaceNames.trimmed(newName).isEmpty || newNameProblem != nil)
    } header: {
      Text("Current layout")
    } footer: {
      Text(newNameProblem ?? "Saving changes only replaces chat panes; other web surfaces are kept.")
    }
  }

  private var savedSection: some View {
    Section {
      if sync.catalog == nil {
        if sync.loading { ProgressView() }
      } else if sync.records.isEmpty {
        Text("No saved workspaces yet").foregroundStyle(.secondary)
      }
      ForEach(sync.records) { record in row(record) }
      Button {
        Task { await sync.refresh() }
      } label: {
        Label("Refresh from Web", systemImage: "arrow.clockwise")
      }
      .disabled(sync.loading)
    } header: {
      Text("Saved workspaces")
    }
  }

  private func row(_ record: SavedWorkspaceRecord) -> some View {
    let linked = sync.linked == record.id
    return HStack(spacing: 8) {
      Button {
        switchTo(record)
      } label: {
        VStack(alignment: .leading, spacing: 2) {
          HStack(spacing: 6) {
            Text(record.name).font(.headline).lineLimit(1)
            if linked {
              Text(sync.remoteChanged ? "Updated on web" : "Open")
                .font(.caption2.weight(.semibold))
                .foregroundStyle(sync.remoteChanged ? Color.orange : Color.accentColor)
            }
          }
          Text(summary(record)).font(.caption).foregroundStyle(.secondary).lineLimit(2)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .contentShape(Rectangle())
      }
      .buttonStyle(.plain)
      .accessibilityHint(linked ? "Reloads this workspace" : "Opens this workspace")
      #if !os(watchOS)
        Menu {
          actions(record)
        } label: {
          Label("Workspace actions", systemImage: "ellipsis.circle").labelStyle(.iconOnly).actionTarget()
        }
        .menuStyle(.button)
        .buttonStyle(.borderless)
        .menuIndicator(.hidden)
        .fixedSize()
      #endif
    }
    .disabled(sync.busy)
    #if os(watchOS)
      .swipeActions {
        if !record.isDefault {
          Button("Delete", role: .destructive) { deleting = record }
          Button("Rename") { startRename(record) }
        }
      }
    #else
      .contextMenu { actions(record) }
    #endif
  }

  @ViewBuilder private func actions(_ record: SavedWorkspaceRecord) -> some View {
    Button("Open") { switchTo(record) }
    if current != nil { Button("Replace with Current Layout…") { replacing = record } }
    if !record.isDefault {
      Button("Rename…") { startRename(record) }
      Button("Delete…", role: .destructive) { deleting = record }
    }
  }

  private func renameSheet(_ record: SavedWorkspaceRecord) -> some View {
    let issue = WorkspaceNames.trimmed(renameText) == record.name
      ? nil : WorkspaceNames.problem(renameText, renaming: record.id, in: sync.records)
    return NavigationStack {
      Form {
        TextField("Name", text: $renameText).onSubmit { commitRename(record, issue: issue) }
        if let issue { Text(issue).font(.caption).foregroundStyle(.red) }
      }
      .navigationTitle("Rename Workspace").compactDialogTitle()
      .toolbar {
        ToolbarItem(placement: .cancellationAction) { Button("Cancel", role: .cancel) { renaming = nil } }
        ToolbarItem(placement: .confirmationAction) {
          Button("Rename") { commitRename(record, issue: issue) }.disabled(issue != nil || sync.busy)
        }
      }
    }
    #if os(macOS)
      .frame(width: 360, height: 180)
    #elseif os(iOS)
      .presentationDetents([.medium, .large])
    #endif
  }

  private func startRename(_ record: SavedWorkspaceRecord) {
    renameText = record.name
    renaming = record
  }

  private func commitRename(_ record: SavedWorkspaceRecord, issue: String?) {
    guard issue == nil else { return }
    Task { if await sync.rename(id: record.id, to: renameText) { renaming = nil } }
  }

  private func create() {
    guard let current, newNameProblem == nil, !WorkspaceNames.trimmed(newName).isEmpty, !sync.busy else { return }
    let name = newName
    let layout = current()
    Task { if await sync.create(name: name, layout: layout) { newName = "" } }
  }

  private func save(_ id: String, layout: MacPaneLayout, overwrite: Bool = false) {
    Task { await sync.save(id: id, layout: layout, overwrite: overwrite) }
  }

  private func switchTo(_ record: SavedWorkspaceRecord) {
    if let layout = sync.open(record.id) { open(layout) }
  }

  private func summary(_ record: SavedWorkspaceRecord) -> String {
    var parts = [String]()
    if record.chats.isEmpty {
      parts.append("No chats")
    } else {
      let names = record.chats.prefix(3).map(title).joined(separator: ", ")
      parts.append(record.chats.count > 3 ? "\(names) +\(record.chats.count - 3)" : names)
    }
    let others = record.surfaceCount - record.chats.count
    if others > 0 { parts.append("\(others) other \(others == 1 ? "surface" : "surfaces")") }
    return parts.joined(separator: " · ")
  }
}
