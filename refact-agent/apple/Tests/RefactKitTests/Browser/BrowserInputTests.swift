import Foundation
import Testing

@testable import RefactKit

private func sample(
  _ phase: PointerPhase, _ x: Double, _ y: Double, button: PointerButton = .none, buttons: Int = 0,
  press: Int? = nil, modifiers: [String] = []
) -> PointerSample {
  PointerSample(
    event: BrowserPointerEvent(
      phase: phase, x: x, y: y, button: button, buttons: buttons, clickCount: phase == .move ? 0 : 1, t: 1,
      press: press),
    modifiers: modifiers)
}

@Suite("Browser pointer, keys and ownership")
struct BrowserInputTests {
  @Test func batcherCoalescesHoverAndKeepsPresses() {
    var batches: [PointerBatch] = []
    let batcher = PointerBatcher(deliver: { batches.append($0) }, schedule: { _ in })
    batcher.push(sample(.move, 1, 1))
    batcher.push(sample(.move, 2, 2))
    batcher.push(sample(.down, 2, 2, button: .left, buttons: 1, press: 1))
    batcher.push(sample(.move, 2.5, 2, button: .left, buttons: 1))
    batcher.push(sample(.move, 6, 2, button: .left, buttons: 1))
    batcher.push(sample(.up, 6, 2, button: .left, buttons: 0, press: 1))
    batcher.flush()
    let events = batches.flatMap(\.samples).map(\.event)
    #expect(events.map(\.phase) == [.move, .down, .move, .up])
    #expect(events[0].x == 2, "hover moves collapse to the latest")
    #expect(events[2].x == 6, "held moves closer than 2 px are dropped")
  }

  @Test func batcherSplitsByModifiersAndSixteen() {
    var batches: [PointerBatch] = []
    let batcher = PointerBatcher(deliver: { batches.append($0) }, schedule: { _ in })
    batcher.push(sample(.down, 0, 0, button: .left, buttons: 1, press: 1))
    for i in 1...20 { batcher.push(sample(.move, Double(i * 3), 0, button: .left, buttons: 1)) }
    batcher.push(sample(.up, 60, 0, button: .left, press: 1, modifiers: ["Shift"]))
    batcher.flush()
    #expect(batches.map(\.samples.count) == [16, 5, 1])
    #expect(batches.last?.modifiers == ["Shift"])
  }

  @Test func discardStaleKeepsOnlyReleases() {
    var batches: [PointerBatch] = []
    let batcher = PointerBatcher(deliver: { batches.append($0) }, schedule: { _ in })
    batcher.push(sample(.down, 0, 0, button: .left, buttons: 1, press: 1))
    batcher.push(sample(.up, 0, 0, button: .left, press: 1))
    batcher.discardStale()
    batcher.flush()
    #expect(batches.flatMap(\.samples).map(\.event.phase) == [.up])
  }

  @Test func mergeRefusesOrDecimatesLongPaths() throws {
    let first = [sample(.down, 0, 0, button: .left, buttons: 1, press: 1)]
      + (1...10).map { sample(.move, Double($0), 0, button: .left, buttons: 1) }
    let second = (11...20).map { sample(.move, Double($0), $0 == 15 ? 9 : 0, button: .left, buttons: 1) }
    #expect(PointerPath.merge(first, second, full: false) == nil)
    let merged = try #require(PointerPath.merge(first, second, full: true))
    #expect(merged.count == 16)
    #expect(merged.first?.event.phase == .down)
    #expect(merged.contains { $0.event.y == 9 }, "the corner bends the path most and survives")
    let hover = PointerPath.merge([sample(.move, 1, 1)], [sample(.move, 3, 3)], full: false)
    #expect(hover?.count == 1 && hover?.first?.event.x == 3)
    let presses = (1...9).map { sample(.down, 0, 0, button: .left, buttons: 1, press: $0) }
    #expect(PointerPath.merge(presses, presses, full: true) == nil)
  }

  @Test func ledgerPostsOnlyReleasesThePageHolds() {
    let ledger = PointerPressLedger()
    let down = ledger.reconcile([sample(.down, 5, 5, button: .left, buttons: 1, press: 1)], now: 10)
    #expect(down.map(\.buttons) == [1])
    ledger.settle(down, .sent)
    #expect(ledger.pressed)
    #expect(ledger.reconcile([sample(.up, 5, 5, button: .left, press: 2)], now: 11).isEmpty, "a late release of another press is dropped")
    let up = ledger.reconcile([sample(.up, 7, 7, button: .left, press: 1)], now: 12)
    #expect(up.count == 1 && up[0].buttons == 0)
    ledger.settle(up, .failed)
    #expect(ledger.owed)
    let retry = ledger.reconcile([], now: 13)
    #expect(retry.count == 1 && retry[0].phase == .up && retry[0].x == 5)
    ledger.settle(retry, .failed)
    ledger.settle(retry, .failed)
    #expect(!ledger.pressed, "a release is given up after three attempts")
  }

  @Test func ledgerReleasesEverythingOnLetGo() {
    let ledger = PointerPressLedger()
    let events = ledger.reconcile(
      [sample(.down, 1, 1, button: .left, buttons: 1, press: 1), sample(.down, 1, 1, button: .middle, buttons: 5, press: 2)],
      now: 1)
    ledger.settle(events, .sent)
    ledger.releaseAll()
    let releases = ledger.reconcile([], now: 2)
    #expect(releases.map(\.phase) == [.up, .up] && releases.last?.buttons == 0)
    let moves = PointerPressLedger().reconcile([sample(.move, 1, 1, button: .left, buttons: 1)], now: 1)
    #expect(moves.first?.buttons == 0 && moves.first?.button == PointerButton.none, "moves describe what the page holds")
  }

  @Test func routesKeysLikeWebShell() {
    func key(_ k: String, code: String? = nil, cmd: Bool = false, ctrl: Bool = false, alt: Bool = false, shift: Bool = false)
      -> BrowserKeyEvent
    {
      BrowserKeyEvent(key: k, code: code, shift: shift, control: ctrl, option: alt, command: cmd)
    }
    #expect(BrowserKeys.route(key("l", cmd: true)) == .shell(.focusAddress))
    #expect(BrowserKeys.route(key("[", cmd: true)) == .shell(.back))
    #expect(BrowserKeys.route(key("R", cmd: true, shift: true)) == .shell(.hardReload))
    #expect(BrowserKeys.route(key("a", cmd: true)) == .key(commands: ["selectAll"]))
    #expect(BrowserKeys.route(key("Z", cmd: true, shift: true)) == .key(commands: ["redo"]))
    #expect(BrowserKeys.route(key("c", cmd: true)) == .clipboard(.copy))
    #expect(BrowserKeys.route(key("V", cmd: true, shift: true)) == .clipboard(.pastePlainText))
    #expect(BrowserKeys.route(key("=", cmd: true)) == .pageFirst(.zoomIn))
    #expect(BrowserKeys.route(key("f", cmd: true)) == .pageFirst(nil))
    #expect(BrowserKeys.route(key("w", cmd: true)) == .host)
    #expect(BrowserKeys.route(key("Tab", ctrl: true)) == .host)
    #expect(BrowserKeys.route(key("F12")) == .none)
    #expect(BrowserKeys.route(key("x")) == .text)
    #expect(BrowserKeys.route(key("∂", code: "KeyD", alt: true)) == .text, "macOS Option characters are text")
    #expect(BrowserKeys.route(key("a", ctrl: true)) == .key(commands: []))
    #expect(BrowserKeys.route(key("Enter")) == .key(commands: []))
    #expect(BrowserKeys.route(key("Escape")) == .key(commands: []))
    #expect(BrowserKeys.route(key("Escape"), navigating: true) == .shell(.stop))
    #expect(BrowserKeys.route(key("Shift")) == .none)
  }

  @Test func buildsKeyBodies() {
    #expect(BrowserKeys.pageKey(BrowserKeyEvent(key: "д", code: "KeyL", control: true)) == "l")
    #expect(BrowserKeys.pageKey(BrowserKeyEvent(key: "Д", code: "KeyL", shift: true)) == "L")
    #expect(BrowserKeys.pageKey(BrowserKeyEvent(key: "é")) == nil)
    let body = BrowserKeys.keyInput(
      BrowserKeyEvent(key: "ArrowDown", code: "ArrowDown", shift: true, command: true, isRepeat: true),
      commands: [], reportDefaultPrevented: true)
    #expect(body?["key"].string == "ArrowDown")
    #expect(body?["modifiers"].array == [.string("Meta"), .string("Shift")])
    #expect(body?["auto_repeat"].bool == true && body?["report_default_prevented"].bool == true)
    #expect(BrowserKeys.namedKey(forScalar: 0xF700) == "ArrowUp" && BrowserKeys.namedKey(forScalar: 0xF70F) == "F12")
    #expect(BrowserKeys.code(macKeyCode: 0) == "KeyA" && BrowserKeys.code(hidUsage: 0x04) == "KeyA")
    #expect(BrowserKeys.code(hidUsage: 0x27) == "Digit0" && BrowserKeys.namedKey(hidUsage: 0x52) == "ArrowUp")
  }

  private func header(owner: Bool?, epoch: Int?, revision: String = "r1") -> PaneOwnership.Header {
    PaneOwnership.Header(
      paneOwner: owner, ownerEpoch: epoch, spatialInput: true,
      viewport: BrowserFrameViewport(width: 400, height: 300, deviceScaleFactor: 2), spatialRevision: revision,
      url: "https://example.test/")
  }

  @Test func ownershipLosesAndReclaimsThePane() throws {
    var roles: [PaneRole] = []
    var confirmed = 0
    let ownership = PaneOwnership(onRole: { roles.append($0) }, onClaimConfirmed: { confirmed += 1 })
    let first = ownership.connectionStarted()
    #expect(ownership.header(header(owner: false, epoch: 2), from: first, qualifies: { _ in true }) == nil)
    #expect(ownership.role == .other)
    let claim = try #require(ownership.startClaim())
    #expect(ownership.role == .claiming)
    ownership.claimAnswered(claim, ownedElsewhere: false, epoch: 3)
    #expect(confirmed == 1)
    // Frames of the connection that predates the confirmation do not promote.
    #expect(ownership.header(header(owner: true, epoch: 3), from: first, qualifies: { _ in true }) == nil)
    let second = ownership.connectionStarted()
    let promote = try #require(ownership.header(header(owner: true, epoch: 3), from: second, qualifies: { _ in true }))
    ownership.presented(promote, epoch: 3)
    #expect(ownership.role == .owner)
    #expect(roles == [.other, .claiming, .owner])
  }

  @Test func ownershipIgnoresOlderEpochsAndRefusedClaims() throws {
    let ownership = PaneOwnership()
    let connection = ownership.connectionStarted()
    _ = ownership.header(header(owner: true, epoch: 5), from: connection, qualifies: { _ in true })
    _ = ownership.header(header(owner: false, epoch: 4), from: connection, qualifies: { _ in true })
    #expect(ownership.role == .owner, "a stale frame from an older owner epoch is ignored")
    ownership.resizeAnswered(ownedElsewhere: true, request: ownership.resizeSent(), epoch: 6)
    #expect(ownership.role == .other)
    let claim = try #require(ownership.startClaim())
    ownership.claimAnswered(claim, ownedElsewhere: true, epoch: 7)
    #expect(ownership.role == .other)
    ownership.reset()
    #expect(ownership.role == .owner)
  }

  @Test func boundsClipboardPastes() throws {
    let target: [String: JSON] = ["runtime_id": .string("rt"), "tab_id": .string("t"), "spatial_revision": .string("r")]
    let small = try #require(BrowserClipboard.boundedPaste(target: target, text: "hi", html: "<b>hi</b>"))
    #expect(!small.reduced && small.body["html"]?.string == "<b>hi</b>")
    let big = String(repeating: "a", count: 70_000)
    let cut = try #require(BrowserClipboard.boundedPaste(target: target, text: big, html: big))
    #expect(cut.reduced && cut.body["html"] == nil)
    #expect(BrowserClipboard.encodedSize(cut.body) <= BrowserWire.clipboardBodyMaxBytes)
    #expect((cut.body["text"]?.string?.count ?? 0) > 60_000 - 1_000)
    let wide = String(repeating: "\u{1F600}", count: 20_000)
    let emoji = try #require(BrowserClipboard.boundedPaste(target: target, text: wide, html: nil))
    #expect(emoji.reduced && BrowserClipboard.encodedSize(emoji.body) <= BrowserWire.clipboardBodyMaxBytes)
    #expect(BrowserClipboard.boundedPaste(target: target, text: "", html: nil) == nil)
  }
}
