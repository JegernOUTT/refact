import Foundation
import Testing

@testable import RefactKit

private func json(_ text: String) throws -> JSON {
  try JSONDecoder().decode(JSON.self, from: Data(text.utf8))
}

private func near(_ a: [Double], _ b: [Double]) -> Bool {
  a.count == b.count && zip(a, b).allSatisfy { abs($0 - $1) < 1e-9 }
}

private func near(_ a: CGRect?, _ b: CGRect) -> Bool {
  guard let a else { return false }
  return abs(a.minX - b.minX) < 1e-9 && abs(a.minY - b.minY) < 1e-9 && abs(a.width - b.width) < 1e-9
    && abs(a.height - b.height) < 1e-9
}

private func splitSizes(_ node: MacPaneNode) -> [Double]? {
  if case .split(_, _, _, let sizes) = node { return sizes }
  return nil
}

private func splitAxis(_ node: MacPaneNode) -> MacPaneAxis? {
  if case .split(_, let axis, _, _) = node { return axis }
  return nil
}

@Suite struct MacPaneLayoutTests {
  @Test func openTabsStartInOneFocusedPane() {
    let layout = MacPaneLayout(tabs: ["a", "b", "b"], selected: "b")
    #expect(layout.leaves.count == 1)
    #expect(layout.chats == ["a", "b"])
    #expect(layout.focusedChat == "b")
    #expect(layout.mountedChats == ["b"], "only the active tab of each pane is mounted")
    let empty = MacPaneLayout()
    #expect(empty.leaves.count == 1 && empty.chats.isEmpty && empty.focusedChat == nil)
  }

  @Test func splittingMovesTheActiveTabIntoAFocusedSibling() {
    var layout = MacPaneLayout(tabs: ["a", "b"], selected: "b")
    let first = layout.focused
    let r1 = layout.split(first, axis: .row)
    #expect(r1)
    #expect(splitAxis(layout.root) == .row)
    #expect(near(splitSizes(layout.root) ?? [], [0.5, 0.5]))
    #expect(layout.leaves.map(\.tabs) == [["a"], ["b"]])
    #expect(layout.leaves.map(\.active) == ["a", "b"])
    #expect(layout.focused != first && layout.focusedChat == "b")
    #expect(Set(layout.mountedChats) == ["a", "b"])
  }

  @Test func splittingASingleTabPaneAddsAnEmptyPaneThatReceivesTheNextChat() {
    var layout = MacPaneLayout(tabs: ["a"], selected: "a")
    let r2 = layout.split(layout.focused, axis: .col, before: true)
    #expect(r2)
    #expect(splitAxis(layout.root) == .col)
    #expect(layout.leaves.map(\.tabs) == [[], ["a"]], "before: true puts the new pane on top")
    #expect(layout.focusedChat == nil && layout.focusedLeaf?.tabs == [])
    layout.reconcile(tabs: ["a", "c"], selected: "c", follow: true)
    #expect(layout.leaves.map(\.tabs) == [["c"], ["a"]])
    #expect(layout.focusedChat == "c")
  }

  @Test func sameAxisSplitsBecomeSiblingsAndPaneCountIsCapped() {
    var layout = MacPaneLayout(tabs: ["a", "b", "c"], selected: "c")
    let first = layout.focused
    let r3 = layout.split(first, axis: .row)
    #expect(r3)
    let r4 = layout.split(first, axis: .row)
    #expect(r4)
    #expect(layout.leaves.map(\.tabs) == [["a"], ["b"], ["c"]])
    #expect(near(splitSizes(layout.root) ?? [], [0.25, 0.25, 0.5]), "the split pane gives up half its share")
    while layout.canSplit {
      let grew = layout.split(layout.focused, axis: .col)
      #expect(grew)
    }
    #expect(layout.leaves.count == MacPaneLayout.maxLeaves)
    let before = layout
    let r5 = layout.split(layout.focused, axis: .row)
    #expect(!r5)
    #expect(layout == before)
  }

  @Test func closingChatsAndPanesCollapsesTheTree() {
    var layout = MacPaneLayout(tabs: ["a", "b", "c"], selected: "c")
    let first = layout.focused
    layout.split(first, axis: .row)
    layout.split(first, axis: .row)
    let middle = layout.leaves[1].id
    let r6 = layout.closePane(middle)
    #expect(r6 == ["b"])
    #expect(near(splitSizes(layout.root) ?? [], [1.0 / 3, 2.0 / 3]), "space goes back proportionally")
    layout.reconcile(tabs: ["a"], selected: "a", follow: true)
    #expect(layout.leaves.count == 1, "a pane emptied by closing its last chat closes")
    #expect(layout.root.leafID != nil && layout.focusedChat == "a")
    let r7 = layout.closePane(layout.focused)
    #expect(r7 == ["a"])
    #expect(layout.leaves.count == 1 && layout.chats.isEmpty, "the last pane empties instead of vanishing")
  }

  @Test func closingTheActiveTabActivatesItsNeighbour() {
    var layout = MacPaneLayout(tabs: ["a", "b", "c"], selected: "b")
    let r8 = layout.remove("b")
    #expect(r8)
    #expect(layout.focusedChat == "c")
    let r9 = layout.remove("c")
    #expect(r9)
    #expect(layout.focusedChat == "a")
    let r10 = layout.remove("missing")
    #expect(!r10)
  }

  @Test func dragMovesTabsBetweenPanesReordersAndSplitsAtEdges() {
    var layout = MacPaneLayout(tabs: ["a", "b", "c"], selected: "c")
    layout.split(layout.focused, axis: .row)
    let left = layout.leaves[0].id
    let right = layout.leaves[1].id
    let r11 = layout.move("a", to: right, zone: .center, index: 0)
    #expect(r11)
    #expect(layout.leaf(right)?.tabs == ["a", "c"] && layout.leaf(right)?.active == "a")
    #expect(layout.leaf(left)?.tabs == ["b"] && layout.focused == right)
    let r12 = layout.move("c", to: right, zone: .center, index: 0)
    #expect(r12)
    #expect(layout.leaf(right)?.tabs == ["c", "a"])
    let r13 = layout.move("c", to: right, zone: .center)
    #expect(!r13, "dropping on its own pane body is a no-op")
    let r14 = layout.move("b", to: left, zone: .trailing)
    #expect(!r14, "a lone tab cannot split its own pane")
    let r15 = layout.move("b", to: right, zone: .leading)
    #expect(r15)
    #expect(layout.leaves.map(\.tabs) == [["b"], ["c", "a"]], "the emptied source pane closes")
    #expect(layout.focusedChat == "b")
    let r16 = layout.move("a", to: right, zone: .bottom)
    #expect(r16)
    #expect(layout.leaves.map(\.tabs) == [["b"], ["c"], ["a"]])
    let r17 = layout.move("zzz", to: right)
    #expect(!r17)
  }

  @Test func zoomShowsOnlyTheFocusedPaneAndKeepsOthersMounted() {
    var single = MacPaneLayout(tabs: ["a"], selected: "a")
    single.toggleZoom()
    #expect(single.zoomed == nil, "nothing to zoom with one pane")
    var layout = MacPaneLayout(tabs: ["a", "b"], selected: "b")
    layout.split(layout.focused, axis: .row)
    layout.toggleZoom()
    #expect(layout.zoomed == layout.focused)
    #expect(layout.visibleLeaves == [layout.focused])
    let bounds = CGRect(x: 0, y: 0, width: 300, height: 200)
    let frames = layout.frames(in: bounds, gap: 1)
    #expect(frames.panes.count == 1 && frames.dividers.isEmpty && near(frames.panes[layout.focused], bounds))
    #expect(Set(layout.mountedChats) == ["a", "b"])
    layout.reconcile(tabs: ["a", "b"], selected: "a", follow: true)
    #expect(layout.zoomed == nil && layout.focusedChat == "a", "selecting a hidden chat restores the panes")
    layout.toggleZoom()
    layout.toggleZoom()
    #expect(layout.zoomed == nil)
  }

  @Test func reconcileWithoutFollowKeepsFocus() {
    var layout = MacPaneLayout(tabs: ["a", "b"], selected: "b")
    layout.split(layout.focused, axis: .row)
    layout.focus(layout.leaves[0].id)
    layout.reconcile(tabs: ["a", "b", "c"], selected: "b", follow: false)
    #expect(layout.leaves[0].tabs == ["a", "c"] && layout.focusedChat == "c")
    layout.reconcile(tabs: ["b"], selected: "b", follow: false)
    #expect(layout.leaves.count == 1 && layout.chats == ["b"])
  }

  @Test func resizeClampsLikeTheWebDivider() {
    #expect(near(MacPaneLayout.resized([0.5, 0.5], divider: 0, boundary: 0.01), [0.12, 0.88]))
    #expect(near(MacPaneLayout.resized([0.5, 0.5], divider: 0, boundary: 0.7), [0.7, 0.3]))
    #expect(near(MacPaneLayout.resized([0.25, 0.25, 0.5], divider: 1, boundary: 1), [0.25, 0.63, 0.12]))
    #expect(MacPaneLayout.resized([0.5, 0.5], divider: 0, boundary: .nan) == [0.5, 0.5])
    #expect(MacPaneLayout.resized([0.5, 0.5], divider: 3, boundary: 0.2) == [0.5, 0.5])
    #expect(near(MacPaneLayout.normalized([2, -1, .infinity], count: 3), [1, 0, 0]))
    #expect(near(MacPaneLayout.normalized([1], count: 2), [0.5, 0.5]))
    var layout = MacPaneLayout(tabs: ["a", "b"], selected: "b")
    layout.split(layout.focused, axis: .row)
    let split = layout.root.id
    let r18 = layout.resize(split, divider: 0, to: 0.3)
    #expect(r18)
    #expect(near(layout.sizes(of: split) ?? [], [0.3, 0.7]))
    #expect(layout.boundary(split, divider: 0).map { abs($0 - 0.3) < 1e-9 } == true)
    let r19 = layout.resize("missing", divider: 0, to: 0.5)
    #expect(!r19)
  }

  @Test func framesPlacePanesAndDividers() throws {
    var layout = MacPaneLayout(tabs: ["a", "b", "c"], selected: "c")
    layout.split(layout.focused, axis: .row)
    let right = layout.focused
    let r20 = layout.move("b", to: right, zone: .bottom)
    #expect(r20)
    let frames = layout.frames(in: CGRect(x: 0, y: 0, width: 201, height: 101), gap: 1)
    let ids = layout.leaves.map(\.id)
    #expect(near(frames.panes[ids[0]], CGRect(x: 0, y: 0, width: 100, height: 101)))
    #expect(near(frames.panes[ids[1]], CGRect(x: 101, y: 0, width: 100, height: 50)))
    #expect(near(frames.panes[ids[2]], CGRect(x: 101, y: 51, width: 100, height: 50)))
    #expect(frames.dividers.count == 2)
    let vertical = try #require(frames.dividers.first(where: { $0.axis == .row }))
    #expect(near(vertical.rect, CGRect(x: 100, y: 0, width: 1, height: 101)))
    #expect(abs(vertical.boundary(at: CGPoint(x: 100.5, y: 10)) - 0.5) < 1e-9)
    #expect(abs(vertical.boundary(at: CGPoint(x: 50.5, y: 10)) - 0.25) < 1e-9)
  }

  @Test func keyboardNavigationWrapsTabsAndFollowsGeometry() {
    var layout = MacPaneLayout(tabs: ["a", "b", "c"], selected: "c")
    #expect(layout.adjacentTab(1) == "a" && layout.adjacentTab(-1) == "b")
    #expect(layout.adjacentPane(1) == nil)
    layout.split(layout.focused, axis: .row)
    let right = layout.focused
    layout.move("b", to: right, zone: .bottom)
    let ids = layout.leaves.map(\.id)
    #expect(layout.pane(from: ids[1], toward: .leading) == ids[0])
    #expect(layout.pane(from: ids[1], toward: .bottom) == ids[2])
    #expect(layout.pane(from: ids[2], toward: .top) == ids[1])
    #expect(layout.pane(from: ids[0], toward: .leading) == nil)
    #expect(layout.pane(from: ids[0], toward: .center) == nil)
    layout.focus(ids[2])
    #expect(layout.adjacentPane(1) == ids[0] && layout.adjacentPane(-1) == ids[1])
  }

  @Test func narrowChatFoldsWithoutChangingSplitsOrMountedChats() throws {
    var layout = MacPaneLayout(tabs: ["a", "b", "c"], selected: "c")
    layout.split(layout.focused, axis: .row)
    let saved = layout
    let narrow = CGRect(x: 12, y: 8, width: 341, height: 490)
    #expect(layout.frames(in: narrow, gap: 1).panes.values.allSatisfy { $0.width == 170 })
    let folded = layout.chatFrames(in: narrow, gap: 1)
    #expect(folded.panes == [layout.focused: narrow] && folded.dividers.isEmpty)
    #expect(layout == saved && layout.mountedChats == ["b", "c"])
    let wide = CGRect(x: 0, y: 0, width: 681, height: 490)
    #expect(layout.chatFrames(in: wide, gap: 1).panes.count == 2)
    layout.resize(layout.root.id, divider: 0, to: 0.4)
    #expect(layout.chatFrames(in: wide, gap: 1).panes.count == 1)
    let roomy = CGRect(x: 0, y: 0, width: 1001, height: 490)
    let restored = layout.chatFrames(in: roomy, gap: 1)
    #expect(restored == layout.frames(in: roomy, gap: 1))
    let first = try #require(layout.leaves.first)
    #expect(restored.panes[first.id]?.width == 400)
    layout.toggleZoom()
    #expect(layout.chatFrames(in: narrow, gap: 1).panes.count == 1)
    #expect(layout.chatFrames(in: roomy, gap: 1).panes.count == 1)
    layout.toggleZoom()
    #expect(layout.chatFrames(in: roomy, gap: 1) == restored)
  }

  @Test func directionalKeysReachHiddenPanesAndCycleInReadingOrder() throws {
    var layout = MacPaneLayout(tabs: ["a", "b", "c"], selected: "c")
    layout.split(layout.focused, axis: .row)
    layout.move("b", to: layout.focused, zone: .bottom)
    let short = CGRect(x: 0, y: 0, width: 900, height: 490)
    let mounted = layout.mountedChats
    let ids = layout.leaves.map(\.id)
    #expect(layout.chatFrames(in: short, gap: 1).panes == [ids[2]: short])
    layout.toggleZoom()
    let above = try #require(layout.pane(from: layout.focused, toward: .top))
    layout.focus(above)
    #expect(layout.zoomed == nil && layout.focusedChat == "c")
    let left = try #require(layout.pane(from: layout.focused, toward: .leading))
    layout.focus(left)
    #expect(layout.chatFrames(in: short, gap: 1).panes == [ids[0]: short])
    let previous = try #require(layout.adjacentPane(-1))
    layout.focus(previous)
    #expect(layout.focusedChat == "b" && layout.adjacentPane(1) == ids[0])
    #expect(layout.mountedChats == mounted)
    let tall = CGRect(x: 0, y: 0, width: 900, height: 601)
    #expect(layout.chatFrames(in: tall, gap: 1).dividers.count == 2)
  }

  @Test func dividerKeyboardExtremesKeepBothChatsUsable() throws {
    var layout = MacPaneLayout(tabs: ["a", "b"], selected: "a")
    layout.split(layout.focused, axis: .row)
    let bounds = CGRect(x: 0, y: 0, width: 1001, height: 600)
    let divider = try #require(layout.chatFrames(in: bounds, gap: 1).dividers.first)
    for edge in [0.0, 1.0] {
      layout.resizeChat(divider, to: edge, in: bounds)
      let frames = layout.chatFrames(in: bounds, gap: 1)
      #expect(frames.panes.count == 2 && frames.dividers.count == 1)
      let boundary = try #require(layout.boundary(divider.split, divider: divider.index))
      #expect(abs(boundary - (edge == 0 ? 0.34 : 0.66)) < 1e-9)
    }
    let before = layout
    layout.resizeChat(divider, to: .nan, in: bounds)
    #expect(layout == before)
  }

  @Test func dropZonesAndTargets() {
    let size = CGSize(width: 100, height: 100)
    #expect(MacPaneDropZone.zone(at: CGPoint(x: 50, y: 50), in: size) == .center)
    #expect(MacPaneDropZone.zone(at: CGPoint(x: 5, y: 50), in: size) == .leading)
    #expect(MacPaneDropZone.zone(at: CGPoint(x: 95, y: 40), in: size) == .trailing)
    #expect(MacPaneDropZone.zone(at: CGPoint(x: 50, y: 3), in: size) == .top)
    #expect(MacPaneDropZone.zone(at: CGPoint(x: 60, y: 90), in: size) == .bottom)
    #expect(MacPaneDropZone.zone(at: .zero, in: .zero) == .center)

    var layout = MacPaneLayout(tabs: ["a", "b", "c"], selected: "c")
    layout.split(layout.focused, axis: .row)
    let ids = layout.leaves.map(\.id)
    let frames = layout.frames(in: CGRect(x: 0, y: 0, width: 201, height: 200), gap: 1)
    let tabFrames: [String: CGRect] = [
      "a": CGRect(x: 4, y: 4, width: 40, height: 24), "b": CGRect(x: 46, y: 4, width: 40, height: 24),
      "c": CGRect(x: 105, y: 4, width: 40, height: 24),
    ]
    let strip = layout.dropTarget(for: "c", at: CGPoint(x: 50, y: 10), frames: frames, header: 35, tabFrames: tabFrames)
    #expect(strip == MacPaneDropTarget(leaf: ids[0], zone: .center, index: 1))
    let edge = layout.dropTarget(for: "a", at: CGPoint(x: 195, y: 120), frames: frames, header: 35, tabFrames: tabFrames)
    #expect(edge == MacPaneDropTarget(leaf: ids[1], zone: .trailing, index: nil))
    #expect(layout.dropTarget(for: "a", at: CGPoint(x: 500, y: 10), frames: frames, header: 35, tabFrames: tabFrames) == nil)
    #expect(layout.accepts(edge!, chat: "a"))
    #expect(!layout.accepts(MacPaneDropTarget(leaf: ids[1], zone: .trailing, index: nil), chat: "c"))
    #expect(!layout.accepts(MacPaneDropTarget(leaf: ids[0], zone: .center, index: 0), chat: "a"), "same slot is a no-op")
    let unchanged = layout
    let sameSlot = layout.move("a", to: ids[0], zone: .center, index: 0)
    #expect(!sameSlot && layout == unchanged, "dropping a tab on its own slot changes nothing")
    let pane = CGRect(x: 0, y: 0, width: 100, height: 135)
    #expect(near(MacPaneLayout.highlight(edge!, in: pane, header: 35), CGRect(x: 50, y: 35, width: 50, height: 100)))
    #expect(near(MacPaneLayout.highlight(strip!, in: pane, header: 35), CGRect(x: 0, y: 0, width: 100, height: 35)))
  }

  @Test func importsSharedWebWorkspaceChatsOnly() throws {
    let record = try json(
      #"""
      {"id":"w1","name":"Review","layout":{"tabs":["chat:a","chat:z","file:readme"],"activeTabId":"chat:a",
       "groups":{"chat:a":{"focusedLeafId":"right","root":{"kind":"split","id":"root:split:row","dir":"row","sizes":[0.3,0.7],
        "children":[
          {"kind":"leaf","id":"left","tabIds":["chat:a","file:x"],"activeTabId":"file:x"},
          {"kind":"split","id":"inner","dir":"col","sizes":[1,1],"children":[
            {"kind":"leaf","id":"right","tabIds":["chat:b","chat:c"],"activeTabId":"chat:c"},
            {"kind":"leaf","id":"files","tabIds":["browser:home"],"activeTabId":"browser:home"}]}]}}}}}
      """#)
    let layout = try #require(MacPaneLayout.imported(record))
    #expect(layout.leaves.map(\.tabs) == [["a"], ["b", "c", "z"]], "non-chat panes close, other chat tabs join the focus")
    #expect(layout.leaves.map(\.active) == ["a", "c"])
    #expect(layout.focusedChat == "c")
    #expect(near(splitSizes(layout.root) ?? [], [0.3, 0.7]))
    #expect(layout.zoomed == nil)
    var edited = layout
    let r21 = edited.split(edited.focused, axis: .col)
    #expect(r21, "imported ids leave room for new panes")
    #expect(Set(edited.leaves.map(\.id)).count == edited.leaves.count)

    let flat = try json(#"{"id":"w2","name":"Flat","layout":{"tabs":["chat:a","chat:b"],"groups":{}}}"#)
    #expect(MacPaneLayout.imported(flat)?.leaves.map(\.tabs) == [["a", "b"]])
    let bad = try json(
      #"{"id":"w3","name":"Bad","layout":{"tabs":["chat:a"],"groups":{"chat:a":{"root":{"kind":"weird"}}}}}"#)
    #expect(MacPaneLayout.imported(bad) == nil)
    let wrongDir = try json(
      #"{"id":"w4","name":"Bad","layout":{"tabs":["chat:a"],"groups":{"chat:a":{"root":{"kind":"split","dir":"diagonal","children":[{"kind":"leaf","tabIds":["chat:a"]}]}}}}}"#)
    #expect(MacPaneLayout.imported(wrongDir) == nil)
    let missing = try json(#"{"layout":{}}"#)
    #expect(MacPaneLayout.imported(missing) == nil)
    #expect(MacPaneLayout.chatID("chat:abc-1") == "abc-1")
    #expect(MacPaneLayout.chatID("chat:a/b") == nil && MacPaneLayout.chatID("file:a") == nil && MacPaneLayout.chatID(nil) == nil)
  }

  @Test func importOfFlatTabsKeepsTheWebActiveChat() throws {
    let flat = try json(
      #"{"id":"w5","name":"Flat","layout":{"tabs":["chat:a","git:main","chat:b"],"activeTabId":"chat:b","groups":{}}}"#)
    let layout = try #require(MacPaneLayout.imported(flat))
    #expect(layout.leaves.map(\.tabs) == [["a", "b"]])
    #expect(layout.focusedChat == "b")
    let nonChat = try json(
      #"{"id":"w6","name":"Git","layout":{"tabs":["chat:a","git:main"],"activeTabId":"git:main","groups":{}}}"#)
    #expect(MacPaneLayout.imported(nonChat)?.focusedChat == "a")
  }

  @Test func importCapsPaneCount() throws {
    let leaves = (0..<8).map { #"{"kind":"leaf","id":"l\#($0)","tabIds":["chat:c\#($0)"]}"# }.joined(separator: ",")
    let record = try json(
      #"{"id":"w","name":"Many","layout":{"tabs":["chat:c0"],"groups":{"chat:c0":{"root":{"kind":"split","dir":"row","sizes":[],"children":[\#(leaves)]}}}}}"#)
    let layout = try #require(MacPaneLayout.imported(record))
    #expect(layout.leaves.count == MacPaneLayout.maxLeaves)
    #expect(Set(layout.chats) == Set((0..<8).map { "c\($0)" }), "chats from dropped panes are kept")
  }

  @Test func sharedWorkspaceListSkipsInvalidAndChatlessRecords() throws {
    let records = try json(
      #"""
      [{"id":"w1","name":"One","layout":{"tabs":["chat:a"],"groups":{}}},
       {"id":"w1","name":"Duplicate","layout":{"tabs":["chat:b"],"groups":{}}},
       {"id":"w2","name":"Files","layout":{"tabs":["file:x"],"groups":{}}},
       {"id":"w3","name":"","layout":{"tabs":["chat:c"],"groups":{}}}]
      """#
    ).array
    let list = MacPaneSharedWorkspace.list(records)
    #expect(list.map(\.id) == ["w1"])
    #expect(list.first?.name == "One" && list.first?.layout.chats == ["a"])
  }
}

@Suite @MainActor struct MacPaneWorkspaceModelTests {
  private func makeModel() throws -> WorkspaceModel {
    let api = APIClient(baseURL: try #require(URL(string: "https://example.test/")))
    return WorkspaceModel(api: api, bus: EventBus(api: api), initial: nil)
  }

  @Test func emptyFocusedPaneHasNoAppOrTerminalTarget() throws {
    let model = try makeModel()
    model.open("a")
    var layout = MacPaneLayout(tabs: model.tabs, selected: model.selected)
    layout.split(layout.focused, axis: .row)
    layout.syncSelection(in: model)
    #expect(model.selected == nil && model.tabs == ["a"])
    model.open("a")
    layout.reconcile(tabs: model.tabs, selected: model.selected, follow: true)
    #expect(layout.focusedChat == "a")
  }

  @Test func followsWorkspaceModelOpenAndCloseWithoutLosingDrafts() throws {
    let model = try makeModel()
    model.open("a")
    model.open("b")
    model.drafts["b"] = "unsent"
    var layout = MacPaneLayout(tabs: model.tabs, selected: model.selected)
    layout.split(layout.focused, axis: .row)
    #expect(layout.leaves.map(\.tabs) == [["a"], ["b"]])
    // Opening from the sidebar lands in the focused pane; re-opening focuses the owning pane.
    model.open("c")
    layout.reconcile(tabs: model.tabs, selected: model.selected, follow: true)
    #expect(layout.leaves.map(\.tabs) == [["a"], ["b", "c"]] && layout.focusedChat == "c")
    model.open("a")
    layout.reconcile(tabs: model.tabs, selected: model.selected, follow: true)
    #expect(layout.focusedChat == "a" && layout.focused == layout.leaves[0].id)
    // Closing tabs (local only) prunes panes and keeps drafts for reopening.
    model.close("a")
    layout.reconcile(tabs: model.tabs, selected: model.selected, follow: true)
    #expect(layout.leaves.map(\.tabs) == [["b", "c"]])
    #expect(model.tabs == ["b", "c"] && model.drafts["b"] == "unsent")
    #expect(layout.chats.sorted() == model.tabs.sorted(), "every open chat lives in exactly one pane")
  }
}
