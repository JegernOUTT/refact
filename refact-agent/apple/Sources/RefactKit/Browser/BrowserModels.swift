import Foundation

// Wire models of the project browser, mirroring `services/refact/browser.ts` in the web GUI
// (normalizeProjectBrowserStatus / normalizeProjectBrowserFrame / projectBrowserResizeAck) and the
// engine routes under `v1/browser/project/*`. Parsers reject what the web rejects.

enum BrowserWire {
  static let start = "v1/browser/project/start"
  static let tab = "v1/browser/project/tab"
  static let navigate = "v1/browser/project/navigate"
  static let input = "v1/browser/project/input"
  static let resize = "v1/browser/project/resize"
  static let viewerRelease = "v1/browser/project/viewer/release"
  static let clipboardCopy = "v1/browser/project/clipboard/copy"
  static let clipboardPaste = "v1/browser/project/clipboard/paste"
  static let statusTopic = "browser.status"
  static let frameTopic = "browser.frame"
  static let frameMimes: Set<String> = ["image/jpeg", "image/png", "image/webp"]
  static let pointerEventsMax = 16
  static let maxWheelDelta = 10_000.0
  static let clipboardPasteMaxChars = 60_000
  static let clipboardBodyMaxBytes = 64 * 1024

  /// A safe integer >= 0, as `Number.isSafeInteger(value) && value >= 0`.
  static func nonnegativeInteger(_ value: JSON) -> Int? {
    guard let d = value.double, d.isFinite, d >= 0, d <= 9_007_199_254_740_991, d.rounded() == d
    else { return nil }
    return Int(exactly: d)
  }

  static func positiveSize(_ value: JSON) -> Double? {
    guard let d = value.double, d.isFinite, d > 0 else { return nil }
    return d
  }

  /// `optionalString`: absent or null is nil, a string is itself, anything else is invalid.
  static func optionalString(_ value: JSON) -> (valid: Bool, value: String?) {
    switch value {
    case .null: return (true, nil)
    case .string(let s): return (true, s)
    default: return (false, nil)
    }
  }

  static func optionalNonEmptyString(_ value: JSON) -> (valid: Bool, value: String?) {
    let parsed = optionalString(value)
    return parsed.value == "" ? (true, nil) : parsed
  }

  static func zoom(_ value: JSON) -> Double? {
    guard let d = value.double, d >= 0.25, d <= 5 else { return nil }
    return d
  }

  /// A fresh viewer id: 16 random bytes in hex, as `newBrowserViewerId`.
  static func newViewerID() -> String {
    var generator = SystemRandomNumberGenerator()
    return (0..<16).map { _ in String(format: "%02x", UInt8.random(in: .min ... .max, using: &generator)) }
      .joined()
  }
}

struct BrowserInputHealth: Equatable, Sendable {
  enum State: String, Sendable { case ready, stalled, unavailable }
  var state: State
  var reason: String?
  var pendingEvents: Int
  var oldestPendingMs: Int?
  var revision: Int
  var connectionEpoch: Int
  var lastError: String?

  init?(json: JSON) {
    // Like the web guard, `reason`, `oldest_pending_ms` and `last_error` must be present (null allowed).
    guard case .object(let fields) = json, let raw = json["state"].string,
      let state = State(rawValue: raw), fields["reason"] != nil, fields["oldest_pending_ms"] != nil,
      fields["last_error"] != nil
    else { return nil }
    let reason = json["reason"]
    switch state {
    case .ready: guard reason == .null else { return nil }
    case .stalled:
      guard ["ack_timeout", "backlog"].contains(reason.string ?? "") else { return nil }
    case .unavailable: guard reason.string == "connection_lost" else { return nil }
    }
    guard let pending = BrowserWire.nonnegativeInteger(json["pending_events"]),
      let revision = BrowserWire.nonnegativeInteger(json["revision"]),
      let epoch = BrowserWire.nonnegativeInteger(json["connection_epoch"])
    else { return nil }
    let oldest = json["oldest_pending_ms"]
    if oldest != .null && BrowserWire.nonnegativeInteger(oldest) == nil { return nil }
    let lastError = json["last_error"]
    if lastError != .null {
      guard lastError["code"].string == "input_unconfirmed", lastError["detail"].string != nil
      else { return nil }
    }
    self.state = state
    self.reason = reason.string
    self.pendingEvents = pending
    self.oldestPendingMs = BrowserWire.nonnegativeInteger(oldest)
    self.revision = revision
    self.connectionEpoch = epoch
    self.lastError = lastError["detail"].string
  }

  /// `isProjectBrowserInputNewer`.
  func isNewer(than current: BrowserInputHealth?) -> Bool {
    guard let current else { return true }
    return connectionEpoch > current.connectionEpoch
      || (connectionEpoch == current.connectionEpoch && revision > current.revision)
  }
}

struct BrowserTab: Equatable, Identifiable, Sendable {
  var id: String
  var url: String
  var title: String
  var active: Bool
  var name: String?
  var openedByChat: String?
  var lastChat: String?
  var lastUsedMs: Double?
  var input: BrowserInputHealth?
  var toolViewportOverride: Bool?
  var zoom: Double?

  init?(json: JSON) {
    guard case .object = json, let id = json["tab_id"].string, !id.isEmpty,
      let url = json["url"].string, let title = json["title"].string
    else { return nil }
    let name = BrowserWire.optionalNonEmptyString(json["name"])
    let opened = BrowserWire.optionalNonEmptyString(json["opened_by_chat"])
    let last = BrowserWire.optionalNonEmptyString(json["last_chat"])
    guard name.valid, opened.valid, last.valid else { return nil }
    self.id = id
    self.url = url
    self.title = title
    self.active = json["active"].bool == true
    self.name = name.value
    self.openedByChat = opened.value
    self.lastChat = last.value
    self.lastUsedMs = json["last_used_ms"].double.flatMap { $0.isFinite ? $0 : nil }
    self.input = BrowserInputHealth(json: json["input"])
    self.toolViewportOverride = json["tool_viewport_override"].bool
    self.zoom = BrowserWire.zoom(json["zoom"])
  }

  /// What a tab strip shows: the page title, a host for an untitled page, or "New tab".
  var displayTitle: String {
    let trimmed = title.trimmingCharacters(in: .whitespacesAndNewlines)
    if !trimmed.isEmpty { return trimmed }
    if let name, !name.isEmpty { return name }
    if url.isEmpty || url == "about:blank" { return "New tab" }
    return URLComponents(string: url)?.host ?? url
  }
}

struct BrowserStatus: Equatable, Sendable {
  var projectID: String?
  var running: Bool
  var runtimeID: String?
  var connected: Bool
  var busy: Bool
  var activeTab: String?
  var toolViewportOverride: Bool?
  var tabs: [BrowserTab]
  var newTabID: String?

  init(
    projectID: String? = nil, running: Bool, runtimeID: String?, connected: Bool, busy: Bool = false,
    activeTab: String? = nil, toolViewportOverride: Bool? = nil, tabs: [BrowserTab] = [],
    newTabID: String? = nil
  ) {
    self.projectID = projectID
    self.running = running
    self.runtimeID = runtimeID
    self.connected = connected
    self.busy = busy
    self.activeTab = activeTab
    self.toolViewportOverride = toolViewportOverride
    self.tabs = tabs
    self.newTabID = newTabID
  }

  init?(json: JSON) {
    guard case .object = json, let running = json["running"].bool,
      let connected = json["connected"].bool, case .array(let rawTabs) = json["tabs"]
    else { return nil }
    let runtime = BrowserWire.optionalString(json["runtime_id"])
    let active = BrowserWire.optionalString(json["active_tab"])
    let project = BrowserWire.optionalString(json["project_id"])
    let newTab = BrowserWire.optionalNonEmptyString(json["new_tab_id"])
    guard runtime.valid, active.valid, project.valid, newTab.valid else { return nil }
    var tabs: [BrowserTab] = []
    for raw in rawTabs {
      guard let tab = BrowserTab(json: raw) else { return nil }
      tabs.append(tab)
    }
    self.projectID = project.value
    self.running = running
    self.runtimeID = runtime.value
    self.connected = connected
    self.busy = json["busy"].bool == true
    self.activeTab = active.value
    self.toolViewportOverride = json["tool_viewport_override"].bool
    self.tabs = tabs
    self.newTabID = newTab.value
  }

  func tab(_ id: String?) -> BrowserTab? {
    guard let id else { return nil }
    return tabs.first { $0.id == id }
  }

  /// `withStableBrowserTabs`: a busy status keeps the tabs of the last stable one of its runtime.
  static func withStableTabs(_ status: BrowserStatus?, stable: BrowserStatus?) -> BrowserStatus? {
    guard var status, status.busy, let stable else { return status }
    if let runtime = status.runtimeID, stable.runtimeID != runtime { return status }
    status.runtimeID = status.runtimeID ?? stable.runtimeID
    status.activeTab = status.activeTab ?? stable.activeTab
    status.tabs = stable.tabs
    return status
  }
}

struct BrowserFrameViewport: Equatable, Sendable {
  var width: Double
  var height: Double
  var deviceScaleFactor: Double
}

/// One `browser.frame` snapshot. `data` is the base64 raster, decoded off the main actor.
struct BrowserFrame: Equatable, Sendable {
  var runtimeID: String
  var mime: String
  var data: String
  var tabID: String
  var url: String
  var title: String
  var width: Double
  var height: Double
  var viewport: BrowserFrameViewport
  var spatialInput: Bool
  var spatialRevision: String
  var mappingID: String?
  var ownerViewerID: String?
  var ownerEpoch: Int?

  init?(json: JSON) {
    guard case .object = json, let runtime = json["runtime_id"].string, !runtime.isEmpty,
      let spatial = json["spatial_input"].bool, let revision = json["spatial_revision"].string,
      spatial == !revision.isEmpty
    else { return nil }
    let mapping = json["mapping_id"]
    if case .object(let fields) = json, fields["mapping_id"] != nil {
      guard spatial, let id = mapping.string, !id.isEmpty else { return nil }
    }
    let viewport = json["viewport"]
    guard case .object = viewport, let vw = BrowserWire.positiveSize(viewport["width"]),
      let vh = BrowserWire.positiveSize(viewport["height"]),
      let dpr = BrowserWire.positiveSize(viewport["device_scale_factor"]),
      let mime = json["mime"].string, BrowserWire.frameMimes.contains(mime),
      let data = json["data"].string, !data.isEmpty,
      let tab = json["tab_id"].string, !tab.isEmpty,
      let width = BrowserWire.positiveSize(json["width"]),
      let height = BrowserWire.positiveSize(json["height"])
    else { return nil }
    let owner = json["owner_viewer_id"]
    if owner != .null {
      guard let id = owner.string, !id.isEmpty else { return nil }
    }
    let epoch = json["owner_epoch"]
    if epoch != .null && BrowserWire.nonnegativeInteger(epoch) == nil { return nil }
    self.runtimeID = runtime
    self.mime = mime
    self.data = data
    self.tabID = tab
    self.url = json["url"].string ?? ""
    self.title = json["title"].string ?? ""
    self.width = width
    self.height = height
    self.viewport = BrowserFrameViewport(width: vw, height: vh, deviceScaleFactor: dpr)
    self.spatialInput = spatial
    self.spatialRevision = revision
    self.mappingID = mapping.string
    self.ownerViewerID = owner.string
    self.ownerEpoch = BrowserWire.nonnegativeInteger(epoch)
  }
}

struct BrowserResizeAck: Equatable, Sendable {
  var applied: Bool
  var zoom: Double?
  var toolOverride: Bool
  var paneOwnedElsewhere: Bool
  var ownerEpoch: Int?

  init?(json: JSON) {
    guard case .object(let fields) = json, let applied = json["applied"].bool else { return nil }
    if fields["owner_epoch"] != nil && BrowserWire.nonnegativeInteger(json["owner_epoch"]) == nil {
      return nil
    }
    if fields["zoom"] != nil && BrowserWire.zoom(json["zoom"]) == nil { return nil }
    let elsewhere = json["reason"].string == "pane_owned_by_another_viewer"
    self.applied = applied
    self.zoom = BrowserWire.zoom(json["zoom"])
    self.paneOwnedElsewhere = elsewhere
    self.toolOverride = !elsewhere && json["reason"].string == "tool_viewport_override_active"
    self.ownerEpoch = BrowserWire.nonnegativeInteger(json["owner_epoch"])
  }
}

struct BrowserFence: Equatable, Hashable, Sendable {
  var runtimeID: String
  var tabID: String
}

/// The `/input` answer: a legacy 200, or a 202 `sent` receipt with the tab's input health.
enum BrowserInputReceipt: Equatable, Sendable {
  case legacy
  case sent(health: BrowserInputHealth, defaultPrevented: Bool?, droppedPointerEvents: Int?)

  init?(status: Int, json: JSON, fence: BrowserFence, kind: String, reportDefaultPrevented: Bool) {
    guard json["ok"].bool == true else { return nil }
    let runtime = json["runtime_id"]
    let tab = json["tab_id"]
    if status == 200, json["input"] == .null, json["input_delivery"] == .null,
      runtime == .null || runtime.string == fence.runtimeID, tab == .null || tab.string == fence.tabID
    {
      self = .legacy
      return
    }
    guard status == 202, json["input_delivery"].string == "sent",
      runtime.string == fence.runtimeID, tab.string == fence.tabID,
      let health = BrowserInputHealth(json: json["input"])
    else { return nil }
    let prevented: Bool? =
      kind == "key" && reportDefaultPrevented ? json["default_prevented"].bool : nil
    let dropped = kind == "pointer" ? BrowserWire.nonnegativeInteger(json["dropped_pointer_events"]) : nil
    self = .sent(health: health, defaultPrevented: prevented, droppedPointerEvents: dropped)
  }

  var health: BrowserInputHealth? {
    if case .sent(let health, _, _) = self { return health }
    return nil
  }
}

/// A failed browser request, classified like the web helpers (`isProjectBrowser*`).
struct BrowserFailure: Error, Equatable, Sendable {
  var status: Int?
  var code: String?
  var data: JSON
  var message: String

  static let refusalCodes: Set<String> = [
    "stale_frame", "capture_pending", "capture_unresolved", "tab_busy", "page_not_responding",
    "stale_runtime", "untrusted_caller", "invalid_request", "engine_shutting_down",
  ]

  init(status: Int?, data: JSON = .null, message: String? = nil) {
    self.status = status
    self.data = data
    self.code = data["code"].string
    self.message = message ?? BrowserFailure.message(status: status, data: data, text: nil)
  }

  init(_ error: Error) {
    if let failure = error as? BrowserFailure {
      self = failure
    } else if let http = error as? HTTPFailure {
      let data = (try? JSONDecoder().decode(JSON.self, from: http.body)) ?? .null
      let text = String(data: http.body, encoding: .utf8)
      self.status = http.status
      self.data = data
      self.code = data["code"].string
      self.message = BrowserFailure.message(status: http.status, data: data, text: text)
    } else {
      self.status = nil
      self.data = .null
      self.code = nil
      let text = error.localizedDescription
      self.message = text.isEmpty ? "Browser request failed" : text
    }
  }

  /// `projectBrowserErrorMessage`.
  static func message(status: Int?, data: JSON, text: String?) -> String {
    if let detail = data["detail"].string, !detail.isEmpty { return detail }
    if let error = data["error"].string, !error.isEmpty { return error }
    if case .null = data, let text, !text.isEmpty,
      !text.drop(while: { $0.isWhitespace }).hasPrefix("<")
    {
      return String(text.prefix(500))
    }
    if let status { return "Browser request failed (\(status))" }
    return "Browser request failed"
  }

  var isConflict: Bool { status == 409 }
  var isTabGone: Bool { status == 410 }
  var isStaleFrame: Bool { status == 409 && code == "stale_frame" }
  var isTabBusy: Bool { status == 409 && code == "tab_busy" }
  var isCapturePending: Bool { status == 409 && code == "capture_pending" }
  var isShutdown: Bool { status == 503 && code == "engine_shutting_down" }

  /// The engine refused the input before dispatching any of it; anything else may have applied in part.
  var isRefused: Bool {
    guard let status, status != 410 else { return false }
    if status == 403 || status == 422 { return true }
    return code.map(BrowserFailure.refusalCodes.contains) ?? false
  }

  /// `projectBrowserInputStall`: the page is not responding to input for this fence.
  func stall(_ fence: BrowserFence) -> BrowserInputHealth? {
    guard status == 409, code == "page_not_responding", data["detail"].string != nil,
      data["runtime_id"].string == fence.runtimeID, data["tab_id"].string == fence.tabID,
      let health = BrowserInputHealth(json: data["input"]), health.state == .stalled
    else { return nil }
    return health
  }
}
