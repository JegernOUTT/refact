import SwiftUI

// Native multipane layout for the macOS chat detail area, mirroring the web workspace panes
// (gui/src/features/ChatPanes/panesTree.ts and Workspace/GroupSplitView.tsx): a tree of splits
// whose leaves hold chat tabs. Every open chat (`WorkspaceModel.tabs`) lives in exactly one pane,
// so a chat keeps one identity and one draft binding wherever it is shown. Pane edits are local
// view state; only explicit actions in the Workspaces sheet write to the shared catalog.

enum MacPaneAxis: String, Equatable, Sendable {
  /// Children side by side, separated by vertical dividers (web `row`).
  case row
  /// Children stacked, separated by horizontal dividers (web `col`).
  case col
}

enum MacPaneDropZone: Equatable, Sendable {
  case center, leading, trailing, top, bottom

  /// The split a drop on this zone creates; `nil` merges into the pane.
  var split: (axis: MacPaneAxis, before: Bool)? {
    switch self {
    case .center: return nil
    case .leading: return (.row, true)
    case .trailing: return (.row, false)
    case .top: return (.col, true)
    case .bottom: return (.col, false)
    }
  }

  /// The outer quarter of each side splits; the middle moves the tab into the pane.
  static func zone(at point: CGPoint, in size: CGSize) -> MacPaneDropZone {
    guard size.width > 0, size.height > 0 else { return .center }
    let x = point.x / size.width
    let y = point.y / size.height
    let edges: [(MacPaneDropZone, CGFloat)] = [
      (.leading, x), (.trailing, 1 - x), (.top, y), (.bottom, 1 - y),
    ]
    guard let nearest = edges.min(by: { $0.1 < $1.1 }), nearest.1 < 0.25 else { return .center }
    return nearest.0
  }
}

struct MacPaneLeaf: Equatable, Identifiable, Sendable {
  let id: String
  var tabs: [String]
  var active: String?
}

indirect enum MacPaneNode: Equatable, Sendable {
  case leaf(MacPaneLeaf)
  case split(id: String, axis: MacPaneAxis, children: [MacPaneNode], sizes: [Double])

  var id: String {
    switch self {
    case .leaf(let leaf): return leaf.id
    case .split(let id, _, _, _): return id
    }
  }
  var leafID: String? {
    if case .leaf(let leaf) = self { return leaf.id }
    return nil
  }
}

struct MacPaneDivider: Identifiable, Equatable {
  let split: String
  let index: Int
  let axis: MacPaneAxis
  /// The divider's own rectangle.
  let rect: CGRect
  /// The whole split's rectangle, used to turn a pointer location into a fraction.
  let span: CGRect
  let gap: CGFloat
  let count: Int
  var id: String { "\(split)#\(index)" }

  /// Pointer coordinate along the split axis → boundary fraction of the split's content.
  func boundary(at location: CGPoint) -> Double {
    let available = (axis == .row ? span.width : span.height) - gap * CGFloat(count - 1)
    guard available > 0 else { return .nan }
    let offset = axis == .row ? location.x - span.minX : location.y - span.minY
    return Double((offset - gap * (CGFloat(index) + 0.5)) / available)
  }
}

struct MacPaneFrames: Equatable {
  var panes: [String: CGRect] = [:]
  var dividers: [MacPaneDivider] = []
}

struct MacPaneLayout: Equatable, Sendable {
  /// Same caps as the web workspace (MAX_GROUP_LEAVES, MIN_RESIZE_FRACTION).
  static let maxLeaves = 6
  static let minFraction = 0.12
  static let keyboardStep = 0.02
  static let minimumChatSize = CGSize(width: 340, height: 300)

  private(set) var root: MacPaneNode
  private(set) var focused: String
  private(set) var zoomed: String?
  private var serial: Int

  init(tabs: [String] = [], selected: String? = nil) {
    root = .leaf(MacPaneLeaf(id: "pane-0", tabs: [], active: nil))
    focused = "pane-0"
    serial = 0
    reconcile(tabs: tabs, selected: selected, follow: true)
  }
  init(root: MacPaneNode, focused: String, serial: Int) {
    self.root = root
    self.focused = focused
    self.serial = serial
  }

  // MARK: Queries

  var leaves: [MacPaneLeaf] { Self.leaves(root) }
  var chats: [String] { leaves.flatMap(\.tabs) }
  var focusedLeaf: MacPaneLeaf? { leaf(focused) }
  var focusedChat: String? { focusedLeaf?.active }
  var canSplit: Bool { leaves.count < Self.maxLeaves }
  /// Chats with a mounted view: the active tab of every pane. Zoom hides, never unmounts.
  var mountedChats: [String] { leaves.compactMap(\.active) }
  /// Logical visibility before automatic folding for the chat viewport.
  var visibleLeaves: [String] { zoomed.map { [$0] } ?? leaves.map(\.id) }

  func leaf(_ id: String) -> MacPaneLeaf? { leaves.first { $0.id == id } }
  func leaf(containing chat: String) -> MacPaneLeaf? { leaves.first { $0.tabs.contains(chat) } }
  func sizes(of split: String) -> [Double]? { Self.sizes(of: split, in: root) }

  /// Sum of sizes before the divider (the divider's position as a fraction).
  func boundary(_ split: String, divider index: Int) -> Double? {
    guard let sizes = self.sizes(of: split), index >= 0, index + 1 < sizes.count else { return nil }
    return sizes[...index].reduce(0, +)
  }

  /// Next/previous tab of the focused pane, wrapping.
  func adjacentTab(_ offset: Int) -> String? {
    guard let leaf = focusedLeaf, !leaf.tabs.isEmpty else { return nil }
    let count = leaf.tabs.count
    let index = leaf.active.flatMap { leaf.tabs.firstIndex(of: $0) } ?? 0
    return leaf.tabs[((index + offset) % count + count) % count]
  }

  /// Next/previous pane in reading order, wrapping.
  func adjacentPane(_ offset: Int) -> String? {
    let ids = leaves.map(\.id)
    guard ids.count > 1, let index = ids.firstIndex(of: focused) else { return nil }
    return ids[((index + offset) % ids.count + ids.count) % ids.count]
  }

  /// The nearest pane on one side of `id`, overlapping it across the axis.
  func pane(from id: String, toward side: MacPaneDropZone) -> String? {
    var tree = MacPaneFrames()
    Self.layout(root, in: CGRect(x: 0, y: 0, width: 1, height: 1), gap: 0, into: &tree)
    let rects = tree.panes
    guard let origin = rects[id], side != .center else { return nil }
    let epsilon: CGFloat = 1e-6
    var best: (id: String, score: CGFloat)?
    for (key, rect) in rects where key != id {
      let overlapsY = rect.minY < origin.maxY - epsilon && rect.maxY > origin.minY + epsilon
      let overlapsX = rect.minX < origin.maxX - epsilon && rect.maxX > origin.minX + epsilon
      let distance: CGFloat
      let drift: CGFloat
      switch side {
      case .leading:
        guard overlapsY, rect.maxX <= origin.minX + epsilon else { continue }
        distance = origin.minX - rect.maxX
        drift = abs(rect.midY - origin.midY)
      case .trailing:
        guard overlapsY, rect.minX >= origin.maxX - epsilon else { continue }
        distance = rect.minX - origin.maxX
        drift = abs(rect.midY - origin.midY)
      case .top:
        guard overlapsX, rect.maxY <= origin.minY + epsilon else { continue }
        distance = origin.minY - rect.maxY
        drift = abs(rect.midX - origin.midX)
      case .bottom:
        guard overlapsX, rect.minY >= origin.maxY - epsilon else { continue }
        distance = rect.minY - origin.maxY
        drift = abs(rect.midX - origin.midX)
      case .center: continue
      }
      let score = distance * 10 + drift
      if best == nil || score < best!.score || (score == best!.score && key < best!.id) {
        best = (id: key, score: score)
      }
    }
    return best?.id
  }

  /// Pane and divider rectangles for a container; `gap` is the divider thickness.
  func frames(in rect: CGRect, gap: CGFloat) -> MacPaneFrames {
    var result = MacPaneFrames()
    if let zoomed {
      result.panes[zoomed] = rect
      return result
    }
    Self.layout(root, in: rect, gap: gap, into: &result)
    return result
  }

  /// Project the chat viewport only. Apps and spatial navigation use the original split geometry.
  func chatFrames(in bounds: CGRect, gap: CGFloat) -> MacPaneFrames {
    let result = frames(in: bounds, gap: gap)
    let minimum = Self.minimumChatSize
    guard result.panes.count > 1,
      result.panes.values.contains(where: { $0.width < minimum.width || $0.height < minimum.height })
    else { return result }
    return MacPaneFrames(panes: [focused: bounds])
  }

  /// A drag or keyboard adjustment must not make its own divider disappear.
  mutating func resizeChat(_ divider: MacPaneDivider, to fraction: Double, in bounds: CGRect) {
    guard fraction.isFinite, let sizes = sizes(of: divider.split), sizes.indices.contains(divider.index),
      sizes.indices.contains(divider.index + 1) else { return }
    let row = divider.axis == .row
    let length = row ? divider.span.width : divider.span.height
    let available = length - divider.gap * CGFloat(divider.count - 1)
    guard available > 0 else { return }
    let minimum = Double((row ? Self.minimumChatSize.width : Self.minimumChatSize.height) / available)
    let start = sizes.prefix(divider.index).reduce(0, +)
    let end = start + sizes[divider.index] + sizes[divider.index + 1]
    let edge = min(max(fraction, start + minimum), end - minimum)
    var trial = self
    guard trial.resize(divider.split, divider: divider.index, to: edge),
      trial.chatFrames(in: bounds, gap: divider.gap).panes.count > 1
    else { return }
    self = trial
  }

  // MARK: Synchronising with WorkspaceModel

  @MainActor func syncSelection(in model: WorkspaceModel) {
    guard model.selected != focusedChat else { return }
    if let focusedChat { model.open(focusedChat) } else { model.selected = nil }
  }

  /// Mirrors `WorkspaceModel.tabs`: closed chats leave their pane, newly opened ones join the
  /// focused pane. With `follow`, the selected chat becomes the focused pane's active tab.
  mutating func reconcile(tabs: [String], selected: String?, follow: Bool) {
    let open = Set(tabs)
    for chat in chats where !open.contains(chat) { remove(chat) }
    var present = Set(chats)
    for chat in tabs where present.insert(chat).inserted { insert(chat, into: focused) }
    if follow, let selected { activate(selected) }
    if leaf(focused) == nil, let first = leaves.first { focused = first.id }
    if let zoomed, zoomed != focused || leaves.count < 2 { self.zoomed = nil }
  }

  // MARK: Editing

  /// Makes a chat its pane's active tab and focuses that pane.
  @discardableResult mutating func activate(_ chat: String) -> Bool {
    guard let owner = leaf(containing: chat) else { return false }
    update(owner.id) { $0.active = chat }
    focus(owner.id)
    return true
  }

  mutating func focus(_ id: String) {
    guard leaf(id) != nil else { return }
    focused = id
    if zoomed != nil && zoomed != id { zoomed = nil }
  }

  /// Removes a chat from its pane. A pane left empty closes unless it is the last one.
  @discardableResult mutating func remove(_ chat: String) -> Bool {
    guard let owner = leaf(containing: chat), let index = owner.tabs.firstIndex(of: chat) else {
      return false
    }
    var tabs = owner.tabs
    tabs.remove(at: index)
    if tabs.isEmpty && leaves.count > 1 {
      removeLeaf(owner.id)
    } else {
      var active = owner.active
      if active == chat { active = tabs.isEmpty ? nil : tabs[min(index, tabs.count - 1)] }
      update(owner.id) {
        $0.tabs = tabs
        $0.active = active
      }
    }
    return true
  }

  /// Splits a pane. With several tabs its active tab moves into the new pane; otherwise the
  /// new pane starts empty and focused, ready for the next opened or dropped chat.
  @discardableResult mutating func split(_ id: String, axis: MacPaneAxis, before: Bool = false) -> Bool {
    guard let target = leaf(id), canSplit else { return false }
    return place(target.tabs.count > 1 ? target.active : nil, beside: id, axis: axis, before: before)
  }

  /// Drag and drop: a center drop moves the tab into the pane (at `index` when given), an edge
  /// drop splits the pane and puts the tab on that side.
  @discardableResult mutating func move(
    _ chat: String, to id: String, zone: MacPaneDropZone = .center, index: Int? = nil
  ) -> Bool {
    guard let source = leaf(containing: chat), let target = leaf(id) else { return false }
    if let edge = zone.split {
      if source.id == target.id && source.tabs.count == 1 { return false }
      // A source pane emptied by the move closes, so the pane count does not grow.
      let freesPane = source.id != target.id && source.tabs.count == 1
      guard canSplit || freesPane else { return false }
      return place(chat, beside: id, axis: edge.axis, before: edge.before)
    }
    if source.id == target.id {
      // Reordering within a pane: dropping on its body or on its own slot changes nothing.
      guard let index, let current = source.tabs.firstIndex(of: chat),
        min(max(index, 0), source.tabs.count - 1) != current
      else { return false }
    } else {
      remove(chat)
    }
    insert(chat, into: id, at: index)
    focus(id)
    return true
  }

  /// Removes a pane and returns the chats it held so the caller can close them.
  mutating func closePane(_ id: String) -> [String] {
    guard let target = leaf(id) else { return [] }
    removeLeaf(id)
    return target.tabs
  }

  mutating func toggleZoom() {
    if zoomed != nil {
      zoomed = nil
    } else if leaves.count > 1 {
      zoomed = focused
    }
  }

  @discardableResult mutating func resize(_ split: String, divider index: Int, to boundary: Double) -> Bool {
    guard let sizes = self.sizes(of: split) else { return false }
    let next = Self.resized(sizes, divider: index, boundary: boundary)
    guard next != sizes else { return false }
    root = Self.rewriteSplit(root, split) { _ in next }
    return true
  }

  /// Web `resizeAtDivider`: move one boundary, keeping both neighbours above the minimum.
  static func resized(_ sizes: [Double], divider: Int, boundary: Double) -> [Double] {
    guard boundary.isFinite, divider >= 0, divider + 1 < sizes.count else { return sizes }
    var next = normalized(sizes, count: sizes.count)
    let before = next[..<divider].reduce(0, +)
    let pair = next[divider] + next[divider + 1]
    guard pair > 0 else { return next }
    let minimum = min(minFraction, pair / 2)
    let edge = min(max(boundary, before + minimum), before + pair - minimum)
    next[divider] = edge - before
    next[divider + 1] = before + pair - edge
    return normalized(next, count: next.count)
  }

  static func normalized(_ sizes: [Double], count: Int) -> [Double] {
    guard count > 0 else { return [] }
    let even = Array(repeating: 1 / Double(count), count: count)
    guard sizes.count == count else { return even }
    let positive = sizes.map { $0.isFinite && $0 > 0 ? $0 : 0 }
    let sum = positive.reduce(0, +)
    return sum > 0 ? positive.map { $0 / sum } : even
  }

  // MARK: Shared workspace import

  /// Builds a layout from a shared web workspace record (`GET v1/workspaces`). Only chat
  /// surfaces carry over; panes holding nothing else close. The active group's tree is kept and
  /// other top-level chat tabs join its focused pane. Malformed trees are rejected.
  static func imported(_ record: JSON) -> MacPaneLayout? {
    let layout = record["layout"]
    guard case .array(let raw) = layout["tabs"], raw.count <= 4096 else { return nil }
    let topTabs = raw.compactMap(\.string)
    let groups = layout["groups"]
    let candidates = (layout["activeTabId"].string.map { [$0] } ?? []) + topTabs
    let groupKey = candidates.first { groups[$0]["root"] != .null }
    let webFocus = groupKey.flatMap { groups[$0]["focusedLeafId"].string }
    var serial = 0
    var seen = Set<String>()
    var budget = 8192
    var focusID: String?
    func build(_ node: JSON, depth: Int) -> MacPaneNode? {
      budget -= 1
      guard budget > 0, depth < 64 else { return nil }
      serial += 1
      switch node["kind"].string ?? "" {
      case "leaf":
        guard case .array(let ids) = node["tabIds"], ids.count <= 4096 else { return nil }
        let tabs = ids.compactMap { Self.chatID($0.string) }.filter { seen.insert($0).inserted }
        let id = "pane-\(serial)"
        if let webFocus, node["id"].string == webFocus { focusID = id }
        let preferred = Self.chatID(node["activeTabId"].string)
        let active = preferred.flatMap { tabs.contains($0) ? $0 : nil } ?? tabs.first
        return .leaf(MacPaneLeaf(id: id, tabs: tabs, active: active))
      case "split":
        guard let axis = MacPaneAxis(rawValue: node["dir"].string ?? ""),
          case .array(let rawChildren) = node["children"], (1...64).contains(rawChildren.count)
        else { return nil }
        let id = "split-\(serial)"
        var children = [MacPaneNode]()
        for child in rawChildren {
          guard let built = build(child, depth: depth + 1) else { return nil }
          children.append(built)
        }
        let sizes = node["sizes"].array.map { $0.double ?? 0 }
        if children.count == 1 { return children[0] }
        return .split(id: id, axis: axis, children: children, sizes: Self.normalized(sizes, count: children.count))
      default: return nil
      }
    }
    var root = MacPaneNode.leaf(MacPaneLeaf(id: "pane-0", tabs: [], active: nil))
    if let groupKey {
      guard let built = build(groups[groupKey]["root"], depth: 0) else { return nil }
      root = built
    }
    var result = MacPaneLayout(root: root, focused: root.id, serial: serial)
    for leaf in result.leaves where leaf.tabs.isEmpty && result.leaves.count > 1 {
      result.removeLeaf(leaf.id)
    }
    while result.leaves.count > maxLeaves, let last = result.leaves.last, let first = result.leaves.first {
      for chat in result.closePane(last.id) { result.insert(chat, into: first.id, activate: false) }
    }
    let focus = focusID.flatMap { result.leaf($0) } ?? result.leaves.first(where: { !$0.tabs.isEmpty })
    result.focused = focus?.id ?? result.leaves.first?.id ?? result.focused
    for key in topTabs {
      if let chat = Self.chatID(key), seen.insert(chat).inserted {
        result.insert(chat, into: result.focused, activate: false)
      }
    }
    if groupKey == nil, let chat = Self.chatID(layout["activeTabId"].string), result.leaf(containing: chat) != nil {
      result.activate(chat)
    }
    result.zoomed = nil
    return result
  }

  /// `chat:<id>` web surface key → chat id (same grammar as `SavedChatLayout`).
  static func chatID(_ key: String?) -> String? {
    guard let key, key.wholeMatch(of: #/chat:[a-zA-Z0-9_-]{1,128}/#) != nil else { return nil }
    return String(key.dropFirst(5))
  }

  // MARK: Tree plumbing

  private mutating func insert(_ chat: String, into id: String, at index: Int? = nil, activate: Bool = true) {
    update(id) { leaf in
      leaf.tabs.removeAll { $0 == chat }
      let position = min(max(index ?? leaf.tabs.count, 0), leaf.tabs.count)
      leaf.tabs.insert(chat, at: position)
      if activate || leaf.active == nil { leaf.active = chat }
    }
  }

  private mutating func place(_ chat: String?, beside id: String, axis: MacPaneAxis, before: Bool) -> Bool {
    if let chat { remove(chat) }
    guard leaf(id) != nil else { return false }
    serial += 1
    let fresh = MacPaneLeaf(id: "pane-\(serial)", tabs: chat.map { [$0] } ?? [], active: chat)
    root = Self.inserting(fresh, beside: id, axis: axis, before: before, splitID: "split-\(serial)", in: root)
    focus(fresh.id)
    return true
  }

  /// Closes a pane, giving its space to its siblings; the last pane is emptied instead.
  private mutating func removeLeaf(_ id: String) {
    let ids = leaves.map(\.id)
    guard let index = ids.firstIndex(of: id) else { return }
    guard ids.count > 1, let next = Self.removing(id, from: root)?.node else {
      update(id) {
        $0.tabs = []
        $0.active = nil
      }
      return
    }
    root = next
    if zoomed == id { zoomed = nil }
    if focused == id { focused = ids[index == 0 ? 1 : index - 1] }
  }

  private mutating func update(_ id: String, _ change: (inout MacPaneLeaf) -> Void) {
    root = Self.rewrite(root) { leaf in
      guard leaf.id == id else { return .leaf(leaf) }
      var next = leaf
      change(&next)
      return .leaf(next)
    }
  }

  private static func leaves(_ node: MacPaneNode) -> [MacPaneLeaf] {
    switch node {
    case .leaf(let leaf): return [leaf]
    case .split(_, _, let children, _): return children.flatMap { leaves($0) }
    }
  }

  private static func sizes(of split: String, in node: MacPaneNode) -> [Double]? {
    guard case .split(let id, _, let children, let sizes) = node else { return nil }
    if id == split { return normalized(sizes, count: children.count) }
    for child in children {
      if let found = Self.sizes(of: split, in: child) { return found }
    }
    return nil
  }

  private static func rewrite(_ node: MacPaneNode, _ change: (MacPaneLeaf) -> MacPaneNode) -> MacPaneNode {
    switch node {
    case .leaf(let leaf): return change(leaf)
    case .split(let id, let axis, let children, let sizes):
      return .split(id: id, axis: axis, children: children.map { rewrite($0, change) }, sizes: sizes)
    }
  }

  private static func rewriteSplit(
    _ node: MacPaneNode, _ split: String, _ change: ([Double]) -> [Double]
  ) -> MacPaneNode {
    guard case .split(let id, let axis, let children, let sizes) = node else { return node }
    if id == split {
      return .split(id: id, axis: axis, children: children, sizes: normalized(change(sizes), count: children.count))
    }
    return .split(id: id, axis: axis, children: children.map { rewriteSplit($0, split, change) }, sizes: sizes)
  }

  /// Puts `fresh` beside leaf `id`. Inside a split along the same axis it becomes a sibling that
  /// takes half of the target's share; otherwise the target turns into a two-pane split.
  private static func inserting(
    _ fresh: MacPaneLeaf, beside id: String, axis: MacPaneAxis, before: Bool, splitID: String,
    in node: MacPaneNode
  ) -> MacPaneNode {
    switch node {
    case .leaf(let leaf):
      guard leaf.id == id else { return node }
      let pair: [MacPaneNode] = before ? [.leaf(fresh), node] : [node, .leaf(fresh)]
      return .split(id: splitID, axis: axis, children: pair, sizes: [0.5, 0.5])
    case .split(let splitIDHere, let splitAxis, let children, let sizes):
      if splitAxis == axis, let index = children.firstIndex(where: { $0.leafID == id }) {
        var shares = normalized(sizes, count: children.count)
        var nodes = children
        let half = shares[index] / 2
        shares[index] = half
        let position = before ? index : index + 1
        nodes.insert(.leaf(fresh), at: position)
        shares.insert(half, at: position)
        return .split(id: splitIDHere, axis: splitAxis, children: nodes, sizes: shares)
      }
      return .split(
        id: splitIDHere, axis: splitAxis,
        children: children.map {
          inserting(fresh, beside: id, axis: axis, before: before, splitID: splitID, in: $0)
        },
        sizes: sizes)
    }
  }

  /// Web `closeLeafNode`: drop a leaf, hand its share to the remaining siblings and collapse
  /// single-child splits into their child.
  private static func removing(_ leafID: String, from node: MacPaneNode, size: Double = 1)
    -> (node: MacPaneNode, size: Double)?
  {
    switch node {
    case .leaf(let leaf):
      if leaf.id == leafID { return nil }
      return (node: node, size: size)
    case .split(let id, let axis, let children, let sizes):
      let shares = normalized(sizes, count: children.count)
      let kept = children.indices.compactMap { Self.removing(leafID, from: children[$0], size: shares[$0]) }
      if kept.isEmpty { return nil }
      if kept.count == 1 { return (node: kept[0].node, size: size) }
      return (
        node: .split(
          id: id, axis: axis, children: kept.map { $0.node },
          sizes: normalized(kept.map { $0.size }, count: kept.count)),
        size: size
      )
    }
  }

  private static func layout(_ node: MacPaneNode, in rect: CGRect, gap: CGFloat, into result: inout MacPaneFrames) {
    switch node {
    case .leaf(let leaf): result.panes[leaf.id] = rect
    case .split(let id, let axis, let children, let sizes):
      let shares = normalized(sizes, count: children.count)
      let length = axis == .row ? rect.width : rect.height
      let available = max(length - gap * CGFloat(children.count - 1), 0)
      var cursor = axis == .row ? rect.minX : rect.minY
      for (index, child) in children.enumerated() {
        let extent = available * CGFloat(shares[index])
        let childRect = axis == .row
          ? CGRect(x: cursor, y: rect.minY, width: extent, height: rect.height)
          : CGRect(x: rect.minX, y: cursor, width: rect.width, height: extent)
        layout(child, in: childRect, gap: gap, into: &result)
        cursor += extent
        if index < children.count - 1 {
          let dividerRect = axis == .row
            ? CGRect(x: cursor, y: rect.minY, width: gap, height: rect.height)
            : CGRect(x: rect.minX, y: cursor, width: rect.width, height: gap)
          result.dividers.append(
            MacPaneDivider(split: id, index: index, axis: axis, rect: dividerRect, span: rect, gap: gap, count: children.count))
          cursor += gap
        }
      }
    }
  }
}

struct MacPaneDropTarget: Equatable, Sendable {
  let leaf: String
  let zone: MacPaneDropZone
  /// Slot among the pane's other tabs, for drops on its tab strip.
  let index: Int?
}

extension MacPaneLayout {
  /// Where a dragged tab lands: over a tab strip it joins that pane at the pointer's slot; over a
  /// pane body the drop zone decides between joining and splitting.
  func dropTarget(
    for chat: String, at point: CGPoint, frames: MacPaneFrames, header: CGFloat, tabFrames: [String: CGRect]
  ) -> MacPaneDropTarget? {
    for leaf in leaves {
      guard let rect = frames.panes[leaf.id], rect.contains(point) else { continue }
      if point.y < rect.minY + header {
        let slot = leaf.tabs.filter { tab in tab != chat && (tabFrames[tab]?.midX ?? .infinity) < point.x }.count
        return MacPaneDropTarget(leaf: leaf.id, zone: .center, index: slot)
      }
      let body = CGRect(x: rect.minX, y: rect.minY + header, width: rect.width, height: max(rect.height - header, 0))
      let zone = MacPaneDropZone.zone(at: CGPoint(x: point.x - body.minX, y: point.y - body.minY), in: body.size)
      return MacPaneDropTarget(leaf: leaf.id, zone: zone, index: nil)
    }
    return nil
  }

  /// True when dropping would rearrange tabs or panes (activation or focus alone does not count).
  func accepts(_ target: MacPaneDropTarget, chat: String) -> Bool {
    var trial = self
    return trial.move(chat, to: target.leaf, zone: target.zone, index: target.index)
      && Self.shape(trial.root) != Self.shape(root)
  }

  /// Tabs and split structure, ignoring ids, sizes, active tabs and focus.
  private static func shape(_ node: MacPaneNode) -> String {
    switch node {
    case .leaf(let leaf): return "[" + leaf.tabs.joined(separator: ",") + "]"
    case .split(_, let axis, let children, _):
      return axis.rawValue + "(" + children.map { shape($0) }.joined(separator: ";") + ")"
    }
  }

  static func highlight(_ target: MacPaneDropTarget, in pane: CGRect, header: CGFloat) -> CGRect {
    if target.index != nil { return CGRect(x: pane.minX, y: pane.minY, width: pane.width, height: header) }
    let body = CGRect(x: pane.minX, y: pane.minY + header, width: pane.width, height: max(pane.height - header, 0))
    switch target.zone {
    case .center: return body
    case .leading: return CGRect(x: body.minX, y: body.minY, width: body.width / 2, height: body.height)
    case .trailing: return CGRect(x: body.midX, y: body.minY, width: body.width / 2, height: body.height)
    case .top: return CGRect(x: body.minX, y: body.minY, width: body.width, height: body.height / 2)
    case .bottom: return CGRect(x: body.minX, y: body.midY, width: body.width, height: body.height / 2)
    }
  }
}

/// A shared web workspace that can be opened as native panes.
struct MacPaneSharedWorkspace: Identifiable, Equatable {
  let id: String
  let name: String
  let layout: MacPaneLayout

  static func list(_ records: [JSON]) -> [MacPaneSharedWorkspace] {
    var ids = Set<String>()
    return records.compactMap { record -> MacPaneSharedWorkspace? in
      guard let saved = SavedChatLayout(record), ids.insert(saved.id).inserted,
        let layout = MacPaneLayout.imported(record), !layout.chats.isEmpty
      else { return nil }
      return MacPaneSharedWorkspace(id: saved.id, name: saved.name, layout: layout)
    }
  }
}

#if os(macOS)
  @MainActor @Observable final class MacPaneState {
    var layout: MacPaneLayout

    init(tabs: [String], selected: String?) {
      layout = MacPaneLayout(tabs: tabs, selected: selected)
    }

    func focus(_ id: String, in model: WorkspaceModel) {
      guard layout.leaf(id) != nil else { return }
      layout.focus(id)
      layout.syncSelection(in: model)
    }
  }

  private let macPaneSpace = "refact.macpanes"

  private struct MacPaneSnapshot: Equatable {
    let tabs: [String]
    let selected: String?
  }

  private struct MacPaneDrag: Equatable {
    let chat: String
    let location: CGPoint
  }

  /// The macOS chat detail area: editable split panes of chat tabs. `conversation` renders one
  /// chat (with its draft binding); `newChat` runs the caller's create flow, whose `open` lands
  /// the new chat in the focused pane.
  struct MacPanes: View {
    @ObservedObject var model: WorkspaceModel
    let conversation: (String) -> AnyView
    let newChat: () -> Void
    @Binding private var layout: MacPaneLayout
    @State private var synced = false
    @State private var tabFrames = [String: CGRect]()
    @State private var sharing = false
    @ObservedObject private var sync: WorkspaceSyncModel
    @GestureState private var dragging: MacPaneDrag?
    @GestureState private var resizing: String?
    @Environment(\.accessibilityReduceMotion) private var reduce
    private static let gap: CGFloat = 1
    private static let strip: CGFloat = 40
    private static var header: CGFloat { strip + 1 }

    init(model: WorkspaceModel, conversation: @escaping (String) -> AnyView, newChat: @escaping () -> Void) {
      _model = ObservedObject(wrappedValue: model)
      self.conversation = conversation
      self.newChat = newChat
      _sync = ObservedObject(wrappedValue: model.workspaceSync)
      _layout = Bindable(model.panes).layout
    }

    var body: some View {
      GeometryReader { geo in
        let bounds = CGRect(origin: .zero, size: geo.size)
        let frames = layout.chatFrames(in: bounds, gap: Self.gap)
        let multi = frames.panes.count > 1
        ZStack(alignment: .topLeading) {
          ForEach(layout.leaves) { leaf in
            if let rect = frames.panes[leaf.id] {
              paneChrome(leaf, frames: frames, multi: multi)
                .frame(width: rect.width, height: rect.height)
                .clipped()
                .position(x: rect.midX, y: rect.midY)
            }
          }
          ForEach(layout.mountedChats, id: \.self) { chat in
            chatView(chat, frames: frames, bounds: bounds)
          }
          ForEach(frames.dividers) { divider in
            dividerView(divider, in: bounds).zIndex(3)
          }
          if let dragging {
            dragOverlay(dragging, frames: frames).zIndex(4)
          }
        }
        .frame(width: geo.size.width, height: geo.size.height, alignment: .topLeading)
        .coordinateSpace(.named(macPaneSpace))
        .background { commands(canZoom: multi || layout.zoomed != nil) }
      }
      .onChange(of: MacPaneSnapshot(tabs: model.tabs, selected: model.selected), initial: true) { old, new in
        layout.reconcile(tabs: new.tabs, selected: new.selected, follow: !synced || old.selected != new.selected)
        if old.tabs != new.tabs {
          let current = Set(new.tabs)
          tabFrames = tabFrames.filter { current.contains($0.key) }
        }
        synced = true
      }

      .onChange(of: model.requestedLayout, initial: true) { _, requested in
        guard let requested else { return }
        model.requestedLayout = nil
        openShared(requested)
      }
      .sheet(isPresented: $sharing) { workspacesSheet }
    }

    // MARK: Panes

    private func paneChrome(_ leaf: MacPaneLeaf, frames: MacPaneFrames, multi: Bool) -> some View {
      let focused = layout.focused == leaf.id
      return VStack(spacing: 0) {
        tabStrip(leaf, frames: frames, focused: focused, multi: multi)
        Rectangle().fill(Color(nsColor: .separatorColor)).frame(height: 1)
        if leaf.active == nil {
          ContentUnavailableView {
            Label(
              layout.leaves.count > 1 ? "Empty pane" : "Select a chat",
              systemImage: layout.leaves.count > 1 ? "rectangle.dashed" : "bubble.left.and.bubble.right")
          } description: {
            Text("Open a chat from the sidebar or drag a tab here.")
          } actions: {
            Button("New chat") { createChat(in: leaf.id) }.disabled(model.creating)
          }
          .frame(maxWidth: .infinity, maxHeight: .infinity)
        } else {
          Color.clear.frame(maxWidth: .infinity, maxHeight: .infinity)
        }
      }
      .background(.background)
      .contentShape(Rectangle())
      .simultaneousGesture(TapGesture().onEnded { if !focused { focusPane(leaf.id) } })
      .accessibilityElement(children: .contain)
      .accessibilityLabel(paneLabel(leaf))
      .accessibilityValue(focused ? "Focused" : "")
    }

    private func paneLabel(_ leaf: MacPaneLeaf) -> String {
      let ids = layout.leaves.map(\.id)
      let position = (ids.firstIndex(of: leaf.id) ?? 0) + 1
      return ids.count > 1 ? "Pane \(position) of \(ids.count)" : "Chat pane"
    }

    private func tabStrip(_ leaf: MacPaneLeaf, frames: MacPaneFrames, focused: Bool, multi: Bool) -> some View {
      HStack(spacing: 4) {
        ScrollViewReader { proxy in
          ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 2) {
              ForEach(leaf.tabs, id: \.self) { chat in
                tabChip(chat, in: leaf, frames: frames, focused: focused).id(chat)
              }
            }
            .padding(.horizontal, 4)
          }
          .onChange(of: leaf.active, initial: true) { _, chat in
            if let chat { proxy.scrollTo(chat) }
          }
        }
        paneControls(leaf, multi: multi)
      }
      .frame(height: Self.strip)
      .overlay(alignment: .bottomLeading) {
        if multi {
          Capsule().fill(Color.accentColor).frame(width: focused ? 36 : 0, height: 2).padding(.leading, 12)
            .animation(reduce ? nil : .easeOut(duration: 0.14), value: focused)
            .allowsHitTesting(false).accessibilityHidden(true)
        }
      }
    }

    private func tabChip(_ chat: String, in leaf: MacPaneLeaf, frames: MacPaneFrames, focused: Bool) -> some View {
      let active = leaf.active == chat
      let title = model.title(chat)
      return HStack(spacing: 6) {
        Text(title)
          .font(.callout.weight(active && focused ? .medium : .regular))
          .lineLimit(1)
          .truncationMode(.tail)
          .frame(maxWidth: 180, alignment: .leading)
          .foregroundStyle(active ? Color.primary : Color.secondary)
          .accessibilityAddTraits(active ? [.isButton, .isSelected] : .isButton)
          .accessibilityAction { select(chat) }
          .accessibilityAction(named: "Move to new pane on the right") { moveToNewPane(chat, axis: .row) }
          .accessibilityAction(named: "Move to new pane below") { moveToNewPane(chat, axis: .col) }
        Button {
          closeTab(chat)
        } label: {
          Image(systemName: "xmark").font(.callout).frame(width: 24, height: 24).contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .foregroundStyle(.secondary)
        .help("Close tab")
        .accessibilityLabel("Close \(title)")
      }
      .padding(.horizontal, 8)
      .padding(.vertical, 4)
      .background(
        active ? Color.secondary.opacity(focused ? 0.11 : 0.06) : Color.clear,
        in: RoundedRectangle(cornerRadius: 7)
      )
      .contentShape(RoundedRectangle(cornerRadius: 7))
      .opacity(dragging?.chat == chat ? 0.4 : 1)
      .onTapGesture { select(chat) }
      .gesture(tabDrag(chat, frames: frames))
      .onGeometryChange(for: CGRect.self) { proxy in
        proxy.frame(in: .named(macPaneSpace))
      } action: { rect in
        tabFrames[chat] = rect
      }
      .contextMenu { tabMenu(chat) }
      .help(title)
    }

    @ViewBuilder private func tabMenu(_ chat: String) -> some View {
      Button("Move to New Pane on Right") { moveToNewPane(chat, axis: .row) }
        .disabled(!canMoveToNewPane(chat))
      Button("Move to New Pane Below") { moveToNewPane(chat, axis: .col) }
        .disabled(!canMoveToNewPane(chat))
      Divider()
      Button("Close Tab") { closeTab(chat) }
      if let owner = layout.leaf(containing: chat), owner.tabs.count > 1 {
        Button("Close Other Tabs") {
          for other in owner.tabs where other != chat { closeTab(other) }
        }
      }
    }

    private func paneSwitcher(_ leaf: MacPaneLeaf) -> some View {
      let leaves = layout.leaves
      let index = leaves.firstIndex { $0.id == leaf.id } ?? 0
      return Menu {
        ForEach(Array(leaves.enumerated()), id: \.element.id) { position, item in
          Button {
            focusPane(item.id)
          } label: {
            let title = item.active.map(model.title) ?? "Empty"
            let name = "Pane \(position + 1): \(title)"
            if item.id == leaf.id { Label(name, systemImage: "checkmark") }
            else { Text(name) }
          }
        }
        Divider()
        Button("Previous Pane (⌥⌘[)") { cyclePane(-1) }
        Button("Next Pane (⌥⌘])") { cyclePane(1) }
        if layout.zoomed == nil {
          Divider()
          Text("Panes restore when there’s room.")
        }
      } label: {
        HStack(spacing: 4) {
          Image(systemName: "rectangle.on.rectangle")
          Text("\(index + 1)/\(leaves.count)").monospacedDigit()
        }.frame(height: 28).contentShape(Rectangle())
      }
      .menuStyle(.button)
      .labelStyle(.titleAndIcon)
      .fixedSize()
      .accessibilityLabel("Switch pane")
      .accessibilityValue(paneLabel(leaf))
      .help("Switch pane (⌥⌘[ or ⌥⌘])")
    }

    private func paneControls(_ leaf: MacPaneLeaf, multi: Bool) -> some View {
      let zoomed = layout.zoomed == leaf.id
      return HStack(spacing: 2) {
        if !multi && layout.leaves.count > 1 { paneSwitcher(leaf) }
        Button {
          split(leaf.id, axis: .row)
        } label: {
          Label("Split right", systemImage: "rectangle.split.2x1").frame(width: 28, height: 28).contentShape(Rectangle())
        }
        .help("Split right (⌘\\)")
        .disabled(!layout.canSplit)
        if multi || zoomed {
          Button {
            zoom(leaf.id)
          } label: {
            Label(
              zoomed ? "Restore panes" : "Zoom pane",
              systemImage: zoomed ? "arrow.down.right.and.arrow.up.left" : "arrow.up.left.and.arrow.down.right").frame(width: 28, height: 28).contentShape(Rectangle())
          }
          .help(zoomed ? "Restore panes (⇧⌘↩)" : "Zoom pane (⇧⌘↩)")
        }
        Menu {
          Button("New Chat in This Pane") { createChat(in: leaf.id) }.disabled(model.creating)
          Divider()
          Button("Split Right") { split(leaf.id, axis: .row) }.disabled(!layout.canSplit)
          Button("Split Down") { split(leaf.id, axis: .col) }.disabled(!layout.canSplit)
          if layout.leaves.count > 1 {
            if multi || zoomed {
              Button(zoomed ? "Restore Panes" : "Zoom Pane") { zoom(leaf.id) }
            }
            Button("Close Pane") { closePane(leaf.id) }
          }
          if model.api.workspaceCaller != nil {
            Divider()
            Button("Workspaces…") { sharing = true }
          }
        } label: {
          Label("Pane options", systemImage: "ellipsis").frame(width: 28, height: 28).contentShape(Rectangle())
        }
        .menuStyle(.button)
        .menuIndicator(.hidden)
        .fixedSize()
        .help("Pane options")
      }
      .buttonStyle(.borderless)
      .labelStyle(.iconOnly)
      .padding(.trailing, 6)
    }

    private func chatView(_ chat: String, frames: MacPaneFrames, bounds: CGRect) -> some View {
      let owner = layout.leaf(containing: chat)?.id
      let pane = owner.flatMap { frames.panes[$0] }
      let rect = pane ?? bounds
      let content = CGRect(
        x: rect.minX, y: rect.minY + Self.header, width: rect.width, height: max(rect.height - Self.header, 0))
      // With several panes on screen only the focused one is enabled, so the composer shortcuts
      // (⌘↩ send, ⌘. stop) cannot fire into a chat the user is not looking at.
      let interactive = pane != nil && owner == layout.focused
      return conversation(chat)
        .environment(\.macAppPaneVisible, pane != nil)
        .disabled(!interactive)
        .frame(width: content.width, height: content.height)
        .clipped()
        .contentShape(Rectangle())
        .simultaneousGesture(TapGesture().onEnded { if let owner { focusPane(owner) } })
        .position(x: content.midX, y: content.midY)
        .opacity(pane == nil ? 0 : 1)
        .allowsHitTesting(pane != nil)
        .accessibilityHidden(pane == nil)
        .zIndex(pane == nil ? -1 : 1)
    }

    private func dividerView(_ divider: MacPaneDivider, in bounds: CGRect) -> some View {
      let vertical = divider.axis == .row
      let hit: CGFloat = 8
      let rect = vertical
        ? divider.rect.insetBy(dx: (divider.rect.width - hit) / 2, dy: 0)
        : divider.rect.insetBy(dx: 0, dy: (divider.rect.height - hit) / 2)
      let value = layout.boundary(divider.split, divider: divider.index) ?? 0.5
      let active = resizing == divider.id
      let thickness: CGFloat = active ? 3 : 1
      return Rectangle()
        .fill(active ? Color.accentColor : Color(nsColor: .separatorColor))
        .frame(width: vertical ? thickness : nil, height: vertical ? nil : thickness)
        .frame(width: rect.width, height: rect.height)
        .contentShape(Rectangle())
        .gesture(
          DragGesture(minimumDistance: 1, coordinateSpace: .named(macPaneSpace))
            .updating($resizing) { _, state, _ in state = divider.id }
            .onChanged { drag in
              layout.resizeChat(divider, to: divider.boundary(at: drag.location), in: bounds)
            }
        )
        .onHover { inside in
          if inside {
            (vertical ? NSCursor.resizeLeftRight : NSCursor.resizeUpDown).push()
          } else {
            NSCursor.pop()
          }
        }
        .focusable()
        .onKeyPress(keys: [.leftArrow, .rightArrow, .upArrow, .downArrow, .home, .end]) { press in
          let decrease: KeyEquivalent = vertical ? .leftArrow : .upArrow
          let increase: KeyEquivalent = vertical ? .rightArrow : .downArrow
          let next: Double
          if press.key == decrease {
            next = value - MacPaneLayout.keyboardStep
          } else if press.key == increase {
            next = value + MacPaneLayout.keyboardStep
          } else if press.key == .home {
            next = 0
          } else if press.key == .end {
            next = 1
          } else {
            return .ignored
          }
          layout.resizeChat(divider, to: next, in: bounds)
          return .handled
        }
        .accessibilityElement()
        .accessibilityLabel("Resize panes")
        .accessibilityValue("\(Int((value * 100).rounded())) percent")
        .accessibilityAdjustableAction { direction in
          switch direction {
          case .increment: layout.resizeChat(divider, to: value + MacPaneLayout.keyboardStep, in: bounds)
          case .decrement: layout.resizeChat(divider, to: value - MacPaneLayout.keyboardStep, in: bounds)
          @unknown default: break
          }
        }
        .position(x: rect.midX, y: rect.midY)
    }

    // MARK: Drag and drop

    private func tabDrag(_ chat: String, frames: MacPaneFrames) -> some Gesture {
      DragGesture(minimumDistance: 6, coordinateSpace: .named(macPaneSpace))
        .updating($dragging) { value, state, _ in state = MacPaneDrag(chat: chat, location: value.location) }
        .onEnded { value in
          guard
            let target = layout.dropTarget(
              for: chat, at: value.location, frames: frames, header: Self.header, tabFrames: tabFrames)
          else { return }
          animate {
            if layout.move(chat, to: target.leaf, zone: target.zone, index: target.index) { syncSelection() }
          }
        }
    }

    @ViewBuilder private func dragOverlay(_ drag: MacPaneDrag, frames: MacPaneFrames) -> some View {
      ZStack(alignment: .topLeading) {
        if let target = layout.dropTarget(
          for: drag.chat, at: drag.location, frames: frames, header: Self.header, tabFrames: tabFrames),
          layout.accepts(target, chat: drag.chat), let pane = frames.panes[target.leaf]
        {
          let zone = MacPaneLayout.highlight(target, in: pane, header: Self.header)
          RoundedRectangle(cornerRadius: 6)
            .fill(Color.accentColor.opacity(0.14))
            .overlay(RoundedRectangle(cornerRadius: 6).strokeBorder(Color.accentColor, lineWidth: 2))
            .frame(width: zone.width, height: zone.height)
            .position(x: zone.midX, y: zone.midY)
        }
        Text(model.title(drag.chat))
          .font(.callout)
          .lineLimit(1)
          .padding(.horizontal, 10)
          .padding(.vertical, 5)
          .background(.regularMaterial, in: RoundedRectangle(cornerRadius: 7))
          .shadow(radius: 4)
          .position(x: drag.location.x, y: drag.location.y)
      }
      .allowsHitTesting(false)
      .accessibilityHidden(true)
    }

    // MARK: Commands

    private func commands(canZoom: Bool) -> some View {
      ZStack {
        Button("Next Tab") { cycleTab(1) }.keyboardShortcut("]", modifiers: [.command, .shift])
        Button("Previous Tab") { cycleTab(-1) }.keyboardShortcut("[", modifiers: [.command, .shift])
        Button("Focus Pane Left") { focusToward(.leading) }.keyboardShortcut(.leftArrow, modifiers: [.command, .option])
        Button("Focus Pane Right") { focusToward(.trailing) }.keyboardShortcut(.rightArrow, modifiers: [.command, .option])
        Button("Focus Pane Above") { focusToward(.top) }.keyboardShortcut(.upArrow, modifiers: [.command, .option])
        Button("Focus Pane Below") { focusToward(.bottom) }.keyboardShortcut(.downArrow, modifiers: [.command, .option])
        Button("Split Right") { split(layout.focused, axis: .row) }.keyboardShortcut("\\", modifiers: .command)
        Button("Split Down") { split(layout.focused, axis: .col) }.keyboardShortcut("\\", modifiers: [.command, .option])
        Button("Next Pane") { cyclePane(1) }.keyboardShortcut("]", modifiers: [.command, .option])
        Button("Previous Pane") { cyclePane(-1) }.keyboardShortcut("[", modifiers: [.command, .option])
        Button("Zoom Pane") { zoom(layout.focused) }.keyboardShortcut(.return, modifiers: [.command, .shift])
          .disabled(!canZoom)
      }
      .opacity(0)
      .allowsHitTesting(false)
      .accessibilityHidden(true)
    }

    // MARK: Actions (local layout + WorkspaceModel.open/close only)

    private func animate(_ change: () -> Void) {
      withAnimation(reduce ? nil : .easeOut(duration: 0.16), change)
    }

    /// Keeps `model.selected` on the focused pane's active chat.
    private func syncSelection() {
      layout.syncSelection(in: model)
    }

    private func focusPane(_ id: String) {
      guard layout.focused != id else { return }
      layout.focus(id)
      syncSelection()
    }

    private func select(_ chat: String) {
      layout.activate(chat)
      syncSelection()
    }

    private func cycleTab(_ offset: Int) {
      if let chat = layout.adjacentTab(offset) { select(chat) }
    }

    private func cyclePane(_ offset: Int) {
      if let id = layout.adjacentPane(offset) { focusPane(id) }
    }

    private func focusToward(_ side: MacPaneDropZone) {
      if let id = layout.pane(from: layout.focused, toward: side) { focusPane(id) }
    }

    private func createChat(in id: String) {
      focusPane(id)
      newChat()
    }

    private func split(_ id: String, axis: MacPaneAxis) {
      animate {
        if layout.split(id, axis: axis) { syncSelection() }
      }
    }

    private func canMoveToNewPane(_ chat: String) -> Bool {
      guard let owner = layout.leaf(containing: chat) else { return false }
      return layout.accepts(MacPaneDropTarget(leaf: owner.id, zone: .trailing, index: nil), chat: chat)
    }

    private func moveToNewPane(_ chat: String, axis: MacPaneAxis) {
      guard let owner = layout.leaf(containing: chat) else { return }
      animate {
        if layout.move(chat, to: owner.id, zone: axis == .row ? .trailing : .bottom) { syncSelection() }
      }
    }

    private func zoom(_ id: String) {
      animate {
        layout.focus(id)
        layout.toggleZoom()
      }
      syncSelection()
    }

    private func closeTab(_ chat: String) {
      layout.remove(chat)
      model.close(chat)
      syncSelection()
    }

    private func closePane(_ id: String) {
      animate {
        for chat in layout.closePane(id) { model.close(chat) }
      }
      syncSelection()
    }

    /// Replaces the open tabs with a saved workspace. Drafts stay in `model.drafts`.
    private func openShared(_ imported: MacPaneLayout) {
      let keep = Set(imported.chats)
      layout = imported
      for chat in model.tabs where !keep.contains(chat) { model.close(chat) }
      for chat in imported.chats { model.open(chat) }
      syncSelection()
    }

    private var workspacesSheet: some View {
      VStack(spacing: 0) {
        HStack {
          Text("Workspaces").font(.title3.bold())
          Spacer()
          Button("Done") { sharing = false }.keyboardShortcut(.cancelAction)
        }
        .padding([.horizontal, .top], 20)
        .padding(.bottom, 8)
        WorkspaceLayoutsView(sync: sync, title: { model.title($0) }, current: { layout }) { imported in
          openShared(imported)
          sharing = false
        }
      }
      .frame(width: 480, height: 540)
      .onAppear { sync.rebind(api: model.api) }
    }
  }
#endif
