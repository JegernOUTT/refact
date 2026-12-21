import Foundation
import Testing

@testable import RefactKit

private func json(_ text: String) -> JSON {
  try! JSONDecoder().decode(JSON.self, from: Data(text.utf8))
}

private let health = #"{"state":"ready","reason":null,"pending_events":0,"oldest_pending_ms":null,"revision":3,"connection_epoch":1,"last_error":null}"#

@Suite("Browser wire models")
struct BrowserModelsTests {
  @Test func parsesStatusLikeWeb() throws {
    let status = try #require(
      BrowserStatus(
        json: json(
          #"{"project_id":"p1","running":true,"runtime_id":"rt","connected":true,"active_tab":"t1","new_tab_id":"","tool_viewport_override":false,"tabs":[{"tab_id":"t1","url":"https://example.test/","title":"Example","active":true,"name":"","opened_by_chat":"chat-1","last_chat":null,"last_used_ms":12,"input":\#(health),"zoom":1.25},{"tab_id":"t2","url":"about:blank","title":"","active":false}]}"#
        )))
    #expect(status.running && status.connected && !status.busy)
    #expect(status.runtimeID == "rt" && status.activeTab == "t1" && status.newTabID == nil)
    #expect(status.tabs.map(\.id) == ["t1", "t2"])
    #expect(status.tabs[0].name == nil && status.tabs[0].openedByChat == "chat-1")
    #expect(status.tabs[0].input?.revision == 3 && status.tabs[0].zoom == 1.25)
    #expect(status.tabs[1].displayTitle == "New tab")
  }

  @Test func rejectsMalformedStatus() {
    #expect(BrowserStatus(json: json(#"{"connected":true,"tabs":[]}"#)) == nil)
    #expect(BrowserStatus(json: json(#"{"running":true,"connected":true,"tabs":[],"runtime_id":5}"#)) == nil)
    #expect(
      BrowserStatus(json: json(#"{"running":true,"connected":true,"tabs":[{"tab_id":"","url":"","title":""}]}"#))
        == nil)
    #expect(
      BrowserStatus(
        json: json(#"{"running":true,"connected":true,"tabs":[{"tab_id":"a","url":"u","title":"t","name":3}]}"#))
        == nil)
  }

  @Test func busyStatusKeepsStableTabsOfSameRuntime() throws {
    let stable = try #require(
      BrowserStatus(
        json: json(#"{"running":true,"connected":true,"runtime_id":"rt","active_tab":"a","tabs":[{"tab_id":"a","url":"u","title":"t"}]}"#)))
    let busy = try #require(
      BrowserStatus(json: json(#"{"running":true,"connected":true,"busy":true,"runtime_id":null,"tabs":[]}"#)))
    let merged = try #require(BrowserStatus.withStableTabs(busy, stable: stable))
    #expect(merged.tabs.map(\.id) == ["a"] && merged.runtimeID == "rt" && merged.activeTab == "a")
    var other = busy
    other.runtimeID = "rt2"
    #expect(BrowserStatus.withStableTabs(other, stable: stable)?.tabs.isEmpty == true)
  }

  private let frameJSON =
    #"{"runtime_id":"rt","mime":"image/png","data":"AAAA","tab_id":"t1","url":"https://example.test/","title":"T","width":800,"height":600,"viewport":{"width":400,"height":300,"device_scale_factor":2},"spatial_input":true,"spatial_revision":"r1","mapping_id":"m1","owner_viewer_id":"v1","owner_epoch":4}"#

  @Test func parsesFrame() throws {
    let frame = try #require(BrowserFrame(json: json(frameJSON)))
    #expect(frame.viewport == BrowserFrameViewport(width: 400, height: 300, deviceScaleFactor: 2))
    #expect(frame.spatialInput && frame.spatialRevision == "r1" && frame.mappingID == "m1")
    #expect(frame.ownerViewerID == "v1" && frame.ownerEpoch == 4)
  }

  @Test func rejectsInconsistentFrames() {
    func variant(_ edit: (inout [String: JSON]) -> Void) -> BrowserFrame? {
      var fields = json(frameJSON).object
      edit(&fields)
      return BrowserFrame(json: .object(fields))
    }
    #expect(variant { $0["spatial_revision"] = .string("") } == nil)
    #expect(variant { $0["spatial_input"] = .bool(false) } == nil)
    #expect(
      variant {
        $0["spatial_input"] = .bool(false)
        $0["spatial_revision"] = .string("")
      } == nil, "mapping_id needs spatial input")
    #expect(
      variant {
        $0["spatial_input"] = .bool(false)
        $0["spatial_revision"] = .string("")
        $0["mapping_id"] = nil
      } != nil)
    #expect(variant { $0["mapping_id"] = .null } == nil)
    #expect(variant { $0["mime"] = .string("image/gif") } == nil)
    #expect(variant { $0["data"] = .string("") } == nil)
    #expect(variant { $0["owner_viewer_id"] = .string("") } == nil)
    #expect(variant { $0["owner_viewer_id"] = .null }?.ownerViewerID == nil)
    #expect(variant { $0["owner_epoch"] = .number(1.5) } == nil)
    #expect(variant { $0["owner_epoch"] = .number(-1) } == nil)
    #expect(variant { $0["viewport"] = .object(["width": .number(1), "height": .number(1)]) } == nil)
    #expect(variant { $0["width"] = .number(0) } == nil)
  }

  @Test func parsesResizeAck() throws {
    let elsewhere = try #require(
      BrowserResizeAck(json: json(#"{"applied":false,"reason":"pane_owned_by_another_viewer","owner_epoch":7,"zoom":1}"#)))
    #expect(elsewhere.paneOwnedElsewhere && !elsewhere.toolOverride && elsewhere.ownerEpoch == 7)
    let tool = try #require(
      BrowserResizeAck(json: json(#"{"applied":false,"reason":"tool_viewport_override_active"}"#)))
    #expect(tool.toolOverride && !tool.paneOwnedElsewhere && tool.zoom == nil)
    #expect(BrowserResizeAck(json: json(#"{"applied":true,"zoom":9}"#)) == nil)
    #expect(BrowserResizeAck(json: json(#"{"applied":true,"owner_epoch":-2}"#)) == nil)
    #expect(BrowserResizeAck(json: json(#"{"reason":"x"}"#)) == nil)
  }

  @Test func inputHealthRequiresWebShape() {
    #expect(BrowserInputHealth(json: json(health)) != nil)
    #expect(
      BrowserInputHealth(
        json: json(#"{"state":"stalled","reason":"backlog","pending_events":2,"oldest_pending_ms":40,"revision":1,"connection_epoch":1,"last_error":{"code":"input_unconfirmed","detail":"x"}}"#)
      )?.lastError == "x")
    #expect(
      BrowserInputHealth(
        json: json(#"{"state":"ready","reason":"backlog","pending_events":0,"oldest_pending_ms":null,"revision":1,"connection_epoch":1,"last_error":null}"#)
      ) == nil)
    #expect(
      BrowserInputHealth(json: json(#"{"state":"ready","reason":null,"pending_events":0,"revision":1,"connection_epoch":1,"last_error":null}"#))
        == nil, "oldest_pending_ms must be present")
  }

  @Test func inputHealthOrdersByEpochThenRevision() throws {
    let base = try #require(BrowserInputHealth(json: json(health)))
    var newer = base
    newer.revision += 1
    var reconnect = base
    reconnect.connectionEpoch += 1
    reconnect.revision = 0
    #expect(newer.isNewer(than: base) && reconnect.isNewer(than: newer) && !base.isNewer(than: base))
    #expect(base.isNewer(than: nil))
  }

  @Test func classifiesInputReceipts() {
    let fence = BrowserFence(runtimeID: "rt", tabID: "t1")
    #expect(
      BrowserInputReceipt(status: 200, json: json(#"{"ok":true}"#), fence: fence, kind: "text", reportDefaultPrevented: false)
        == .legacy)
    let sent = BrowserInputReceipt(
      status: 202,
      json: json(#"{"ok":true,"runtime_id":"rt","tab_id":"t1","input_delivery":"sent","input":\#(health),"default_prevented":true}"#),
      fence: fence, kind: "key", reportDefaultPrevented: true)
    guard case .sent(_, let prevented, _) = sent else {
      Issue.record("expected a sent receipt")
      return
    }
    #expect(prevented == true)
    #expect(
      BrowserInputReceipt(
        status: 202,
        json: json(#"{"ok":true,"runtime_id":"rt","tab_id":"other","input_delivery":"sent","input":\#(health)}"#),
        fence: fence, kind: "key", reportDefaultPrevented: false) == nil)
    #expect(
      BrowserInputReceipt(status: 200, json: json(#"{"ok":true,"runtime_id":"old"}"#), fence: fence, kind: "text", reportDefaultPrevented: false)
        == nil)
  }

  @Test func classifiesFailuresLikeWeb() throws {
    func failure(_ status: Int, _ body: String) -> BrowserFailure {
      BrowserFailure(HTTPFailure(status: status, body: Data(body.utf8)))
    }
    let stale = failure(409, #"{"code":"stale_frame","detail":"stale browser frame; the input was not sent"}"#)
    #expect(stale.isStaleFrame && stale.isRefused && stale.isConflict)
    #expect(stale.message == BrowserNotice.staleSpatialInput)
    #expect(failure(410, #"{"detail":"stale tab_id: no such tab"}"#).isTabGone)
    #expect(!failure(410, "{}").isRefused, "a 410 may come after dispatch")
    #expect(failure(422, #"{"detail":"bad"}"#).isRefused)
    #expect(failure(503, #"{"code":"engine_shutting_down","detail":"x"}"#).isShutdown)
    #expect(failure(500, "<html>").message == "Browser request failed (500)")
    #expect(failure(500, "plain words").message == "plain words")
    #expect(failure(409, #"{"error":"busy"}"#).message == "busy")
    let fence = BrowserFence(runtimeID: "rt", tabID: "t1")
    let stall = failure(
      409,
      #"{"code":"page_not_responding","detail":"d","runtime_id":"rt","tab_id":"t1","input":{"state":"stalled","reason":"ack_timeout","pending_events":3,"oldest_pending_ms":900,"revision":4,"connection_epoch":1,"last_error":null}}"#
    )
    #expect(stall.stall(fence)?.pendingEvents == 3)
    #expect(stall.stall(BrowserFence(runtimeID: "rt", tabID: "t2")) == nil)
  }

  @Test func viewerIDsMatchEngineRule() {
    let id = BrowserWire.newViewerID()
    #expect(id.count == 32 && id.allSatisfy { $0.isHexDigit })
    #expect(id != BrowserWire.newViewerID())
  }

  @Test func pointerWireUsesIntegers() throws {
    let event = BrowserPointerEvent(
      phase: .down, x: 10.5, y: 20, button: .left, buttons: 1, clickCount: 2, t: 1234.4, press: 9)
    let data = try JSONEncoder().encode(event.wire)
    let text = String(decoding: data, as: UTF8.self)
    #expect(text.contains(#""buttons":1"#) && text.contains(#""click_count":2"#) && text.contains(#""t":1234"#))
    #expect(!text.contains("press"))
  }
}
