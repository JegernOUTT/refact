import Combine
import CoreGraphics
import Foundation
import ImageIO

/// The pane a view asks for: its CSS size and scale, and the page zoom.
struct DesiredPane: Equatable, Sendable {
  var pane: BrowserFrameViewport
  var zoom: Double
}

/// The pane size the engine accepted for one tab, in device metrics (zoom applied).
struct AppliedPane: Equatable, Sendable {
  var fence: BrowserFence
  var metrics: BrowserFrameViewport
  var zoom: Double
  var toolOverride: Bool
}

struct PaneResize: Equatable, Sendable {
  enum Kind: Sendable { case resize, reassert, claim }
  enum Blocked: Sendable { case tabBusy, busy }
  var kind: Kind
  var blocked: Blocked?
}

enum FrameDisplay: Equatable, Sendable { case otherView, claiming, foreign }

struct DecodedFrameImage: @unchecked Sendable {
  let image: CGImage
}

/// A frame on screen: its metadata (raster dropped), the decoded image and how it may be used.
struct BrowserDisplayedFrame {
  var meta: BrowserFrame
  var image: CGImage
  var display: FrameDisplay?
  var promote: Int?
  var epoch: Int
  var spatialInput: Bool { display == nil && meta.spatialInput }
}

enum BrowserFrameDecoder {
  /// Decodes a frame raster; nil unless it decodes to exactly the advertised pixel size.
  static func decode(base64: String, width: Double, height: Double) -> DecodedFrameImage? {
    guard let data = Data(base64Encoded: base64, options: .ignoreUnknownCharacters),
      let source = CGImageSourceCreateWithData(data as CFData, nil),
      let image = CGImageSourceCreateImageAtIndex(
        source, 0, [kCGImageSourceShouldCacheImmediately: true] as CFDictionary),
      Double(image.width) == width, Double(image.height) == height
    else { return nil }
    return DecodedFrameImage(image: image)
  }
}

enum BrowserInputOutcome: Equatable, Sendable {
  case sent(defaultPrevented: Bool?)
  case dropped
  case refused
  case failed
}

/// User-facing notices, worded as in `useBrowserTabFrame.ts`.
enum BrowserNotice {
  static let background = "The live view is paused while this pane is in the background."
  static let hidden = "The live view is paused while this window is hidden."
  static let checking = "Checking project browser…"
  static let connecting = "Connecting to browser…"
  static let noRoom = "The browser view has no room to show the page."
  static let firstFrame = "Waiting for a browser frame…"
  static let reconnecting = "Reconnecting to browser…"
  static let navigating = "Loading the page…"
  static let tabBusy = "This tab is busy; the pane size will update when it is free"
  static let busy = "The browser is busy; the pane size will update when it is free"
  static let claiming = "Taking control of this tab here…"
  static let resizing = "Resizing the browser pane…"
  static let restoring = "Restoring this view's pane size…"
  static let otherView = "Shown in another view - click to control it here"
  static let otherViewTouch = "Shown in another view - tap to control it here"
  static let foreign =
    "This tab was resized elsewhere. Clicking and scrolling are paused until it matches this view."
  static let unverified =
    "Browser geometry is not yet verified. Clicking and scrolling are unavailable for this frame."
  static let toolViewport =
    "The agent set this tab's viewport; the pane follows it until the agent resets it"
  static let toolViewportUnverified =
    "The agent set this tab's viewport; clicks are mapped to it once this frame is verified."
  static let capturePending = "The page is being captured; try again"
  static let inputBusy = "This tab is busy; the input was not sent"
  static let staleSpatialInput = "stale browser frame; the input was not sent"
  static let queueFull = "Browser input queue is full. Wait for the page to catch up."
  static let inputLost = "Browser input connection was lost"
  static let decodeFailed = "Could not decode browser frame"
  static let stalledAck = "The page is not responding to browser input. Input is paused until it recovers."
  static let stalledBacklog = "The page has too much unconfirmed input. Input is paused until it catches up."
  static let invalidAddress = "Enter an http or https address, such as example.com or localhost:3000."
}

/// One BrowserView's connection to the project browser: the `browser.status` projection while the view
/// is on screen, the selected tab's live frames while it can show them, its pane (viewer) and the input
/// queue. Mirrors `useProjectBrowserStatus`, `useBrowserViewport`, `useBrowserFrameStream` and
/// `useBrowserTabFrame` in the web GUI.
@MainActor
final class BrowserSession: ObservableObject {
  static let maxPendingInputs = 32
  static let wheelBucket = 16.0
  static let hintSeconds = 2.5
  static let awaitingTabSeconds = 10.0
  static let spatialRefreshSeconds = 1.0

  let api: APIClient
  let bus: EventBus
  let viewerID = BrowserWire.newViewerID()

  // MARK: Published state

  @Published private(set) var status: BrowserStatus?
  @Published private(set) var statusFresh = false
  @Published private(set) var statusLoading = false
  @Published private(set) var statusError: String?
  @Published private(set) var selectedTabID: String?
  @Published private(set) var frame: BrowserDisplayedFrame?
  @Published private(set) var role: PaneRole = .owner
  @Published private(set) var pane: AppliedPane?
  @Published private(set) var resize: PaneResize?
  @Published private(set) var sized: Bool?
  @Published private(set) var ready = false
  @Published private(set) var reconnecting = false
  @Published private(set) var spatialMapped = false
  @Published private(set) var streamError: String?
  @Published private(set) var resizeError: String?
  @Published private(set) var inputError: String?
  @Published private(set) var actionError: String?
  @Published private(set) var hint: String?
  @Published private(set) var starting = false
  @Published private(set) var navigating = false
  @Published private(set) var health: [BrowserFence: BrowserInputHealth] = [:]
  @Published private(set) var closed: Set<BrowserFence> = []
  @Published private(set) var zoom: [String: Double] = [:]
  @Published private(set) var visible = false
  @Published private(set) var sceneActive = true

  // MARK: Status

  private var rawStatus: BrowserStatus?
  private var stableStatus: BrowserStatus?
  private var hasSnapshot = false
  private var statusRefreshing = false
  private var statusTask: Task<Void, Never>?
  private var busWatch: AnyCancellable?
  private var awaitingTabs: [String: Date] = [:]
  private var statusURL: String?

  // MARK: Stream, pane and frames

  private(set) var streamKey: BrowserFence?
  private var paneRequest: (size: CGSize, scale: Double)?
  private var desired: DesiredPane?
  private var applied: BrowserFrameViewport?
  private var appliedFor: DesiredPane?
  private var previous: BrowserFrameViewport?
  private var appliedZoom: Double?
  private var reasserted: DesiredPane?
  private var claiming: Int?
  private var resizeWanted = false
  private var resizeTask: Task<Void, Never>?
  private var resizeToken = 0
  private var retryTask: Task<Void, Never>?
  private var retryDelay = 0.5
  private var resizeFailed = false
  private var lastMappingRefresh = Date.distantPast
  private var frameTask: Task<Void, Never>?
  private var frameToken = 0
  private var frameConnection = 0
  private var decodeTask: Task<Void, Never>?
  private var latest: (frame: BrowserFrame, epoch: Int, display: FrameDisplay?, promote: Int?)?
  private var receiptEpoch = 0
  private var rejectedEpoch: Int?
  private var mappingEpoch: Int?
  private var paintedEpoch: Int?
  private var displayed: BrowserFrame?
  private var afterSpatialRevision: String?
  private var blockedRevision: String?
  private var paintedSpatialRevision: String?
  private var lastProof: String?
  private var frameInterrupted = false
  private var connectionLost = false
  private var toolOverrideSeen: Bool?
  private lazy var ownership = PaneOwnership(
    onRole: { [weak self] next in
      self?.role = next
      if next != .owner { self?.cancelInput() }
    },
    onClaimConfirmed: { [weak self] in self?.restartFrames() })

  // MARK: Input

  private struct QueuedInput {
    var fence: BrowserFence
    var kind: String
    var body: [String: JSON] = [:]
    var pointer: PointerBatch?
    var release = false
    var task: (() async throws -> Void)?
    var epoch: Int
    var owner: Int
    var spatialEpoch: Int?
    var mappingEpoch: Int?
    var enqueued: BrowserInputHealth?
    var done: [(BrowserInputOutcome) -> Void] = []
    var spatial: Bool { pointer != nil || ["click", "wheel", "pointer"].contains(kind) }
  }

  private var waiting: [QueuedInput] = []
  private var delivering = false
  private var generation = 0
  private var lifetime = 0
  private var expiredEpoch: Int?
  private var lastPress = 0
  private var hintTask: Task<Void, Never>?
  let ledger = PointerPressLedger()
  private lazy var batcher = PointerBatcher { [weak self] batch in self?.deliverPointer(batch) }
  private var drag: (buttons: Int, last: CGPoint, presses: [PointerButton: Int])?

  /// Whether this account may see the project browser (`browser.status` and `browser.frame` are
  /// admin-only topics; a legacy single-user engine allows every topic).
  let permitted: Bool

  init(api: APIClient, bus: EventBus) {
    self.api = api
    self.bus = bus
    self.permitted = BusAccount(whoami: api.account).map {
      $0.canSubscribe(BrowserWire.statusTopic) && $0.canSubscribe(BrowserWire.frameTopic)
    } ?? true
  }

  // MARK: Lifecycle

  /// The view appeared or disappeared: the status projection and everything else run only while visible.
  func setVisible(_ value: Bool) {
    guard visible != value else { return }
    visible = value
    if value {
      subscribeStatus()
    } else {
      statusTask?.cancel()
      statusTask = nil
      busWatch = nil
      hasSnapshot = false
      statusRefreshing = false
      statusFresh = false
    }
    reconcile()
  }

  /// The app became active or inactive: live frames pause while it is not.
  func setSceneActive(_ value: Bool) {
    guard sceneActive != value else { return }
    sceneActive = value
    lifetime += 1
    reconcile()
  }

  func retryStatus() {
    statusTask?.cancel()
    statusTask = nil
    statusError = nil
    hasSnapshot = false
    if visible { subscribeStatus() }
  }

  private func subscribeStatus() {
    guard statusTask == nil, permitted else { return }
    statusLoading = rawStatus == nil
    statusError = nil
    busWatch = bus.$status.removeDuplicates().sink { [weak self] _ in
      Task { @MainActor in self?.busChanged() }
    }
    let stream = bus.events(BrowserWire.statusTopic)
    statusTask = Task { [weak self] in
      do {
        for try await event in stream {
          guard let self, !Task.isCancelled else { return }
          self.receiveStatus(event)
        }
      } catch is CancellationError {
      } catch {
        guard let self, !Task.isCancelled else { return }
        self.statusError = BrowserFailure(error).message
        self.statusLoading = false
        self.clearStatus()
      }
    }
  }

  private func receiveStatus(_ event: BusEvent) {
    switch event.type {
    case "snapshot":
      guard let parsed = BrowserStatus(json: event.payload),
        parsed.projectID == nil || api.projectID.isEmpty || parsed.projectID == api.projectID
      else {
        statusError = "The project browser sent a status this app cannot read."
        statusLoading = false
        return
      }
      statusError = nil
      statusLoading = false
      hasSnapshot = true
      statusRefreshing = false
      rawStatus = parsed
      if !parsed.busy {
        stableStatus = parsed
        for tab in parsed.tabs { awaitingTabs[tab.id] = nil }
      }
      statusChanged()
    case "refreshing":
      statusRefreshing = true
      statusChanged()
    case "reset":
      clearStatus()
    case "unavailable":
      // `unavailable` is transient (the stream stays open and a snapshot follows): keep checking.
      let code = event.payload["code"].string
      if code == nil || code == "unavailable" {
        statusError = nil
        statusLoading = true
      } else {
        let message = event.payload["message"].string ?? event.payload["detail"].string ?? code ?? ""
        statusError = "Project browser status is unavailable: \(message)"
        statusLoading = false
      }
      clearStatus()
    default:
      break
    }
  }

  private func clearStatus() {
    rawStatus = nil
    stableStatus = nil
    hasSnapshot = false
    statusRefreshing = false
    statusChanged()
  }

  private func busChanged() {
    statusChanged()
  }

  private func statusChanged() {
    let shown = BrowserStatus.withStableTabs(rawStatus, stable: stableStatus)
    if shown != status { status = shown }
    let fresh = bus.status == "connected" && hasSnapshot && !statusRefreshing
    if fresh != statusFresh { statusFresh = fresh }
    if let shown, let runtime = shown.runtimeID {
      for tab in shown.tabs {
        if let input = tab.input { observeHealth(BrowserFence(runtimeID: runtime, tabID: tab.id), input) }
      }
    }
    pruneAwaiting()
    chooseTab()
    if fresh, let status = shown, status.connected, !status.busy, resizeFailed { flushResize() }
    reconcile()
    syncStreamWithStatus()
  }

  private func pruneAwaiting() {
    let now = Date()
    awaitingTabs = awaitingTabs.filter { $0.value > now }
  }

  private var observed: BrowserStatus? { status ?? stableStatus }

  #if os(macOS)
    private var pinRequest: BrowserFence?
    private var pinResult: ((Bool) -> Void)?
    private var missingPin = false

    func reveal(_ target: BrowserFence, result: @escaping (Bool) -> Void) {
      guard permitted else { result(false); return }
      pinRequest = target
      pinResult = result
      chooseTab()
      reconcile()
    }

    func cancelPinRequest() {
      guard pinRequest != nil else { return }
      pinRequest = nil
      pinResult = nil
      chooseTab()
      reconcile()
    }

    private func resolvePin(_ target: BrowserFence) {
      guard statusFresh, let status, !status.busy,
        !status.running || status.connected else { return }
      let available = status.running && status.runtimeID == target.runtimeID
        && status.tab(target.tabID) != nil && !closed.contains(target)
      let completion = pinResult
      pinRequest = nil
      pinResult = nil
      selectTab(available ? target.tabID : nil)
      missingPin = !available
      completion?(available)
    }
  #endif

  /// Keeps a selection the status still lists (or a tab still awaited), else the active or first tab.
  private func chooseTab() {
    #if os(macOS)
      if let pinRequest { resolvePin(pinRequest); return }
      if missingPin { return }
    #endif
    guard let observed else { return }
    if let selected = selectedTabID {
      if observed.tab(selected) != nil || awaitingTabs[selected] != nil { return }
      if !(statusFresh && !observed.busy) && observed.running { return }
    }
    let next = observed.tab(observed.activeTab)?.id ?? observed.tabs.first?.id
    if next != selectedTabID { selectTab(next) }
  }

  func selectTab(_ id: String?) {
    #if os(macOS)
      missingPin = false
      if pinRequest != nil { return }
    #endif
    guard id != selectedTabID else { return }
    selectedTabID = id
    actionError = nil
    reconcile()
  }

  /// Whether the selected tab is known to be gone (web `closed`): not listed by a fresh status of a
  /// connected runtime, the runtime stopped, or the tab answered 410.
  var selectedClosed: Bool {
    #if os(macOS)
      if missingPin { return true }
    #endif
    guard let tab = selectedTabID else { return false }
    if let runtime = observed?.runtimeID, closed.contains(BrowserFence(runtimeID: runtime, tabID: tab)) {
      return true
    }
    guard awaitingTabs[tab] == nil, statusFresh, let status, !status.busy else { return false }
    if !status.running { return true }
    return status.connected && status.tab(tab) == nil
  }

  /// Live frames run while the view is visible and active, the tab is listed by a connected runtime and
  /// the canvas has room.
  var streamEnabled: Bool {
    #if os(macOS)
      if pinRequest != nil || missingPin { return false }
    #endif
    guard visible, sceneActive, let tab = selectedTabID, let observed, observed.connected,
      observed.runtimeID != nil, observed.tab(tab) != nil, awaitingTabs[tab] == nil
    else { return false }
    return !selectedClosed
  }

  private func reconcile() {
    let key: BrowserFence? =
      streamEnabled ? observed?.runtimeID.flatMap { runtime in
        selectedTabID.map { BrowserFence(runtimeID: runtime, tabID: $0) }
      } : nil
    if key != streamKey {
      tearDownStream()
      streamKey = key
      if key != nil {
        ownership.reset()
        role = ownership.role
        ledger.clear()
        lifetime += 1
        statusURL = selectedTab?.url
        toolOverrideSeen = toolOverrideActive
        measure()
      }
    } else if key != nil {
      measure()
    }
  }

  var selectedTab: BrowserTab? { observed?.tab(selectedTabID) }

  private var toolOverrideActive: Bool {
    guard let tab = selectedTab else { return false }
    if let flag = tab.toolViewportOverride { return flag }
    return status?.activeTab == tab.id ? status?.toolViewportOverride == true : false
  }

  private func tearDownStream() {
    guard let key = streamKey else { return }
    batcher.flush()
    drag = nil
    if ledger.pressed || ledger.owed { postRelease(key) }
    releaseViewer(key)
    cancelInput()
    lifetime += 1
    waiting.removeAll()
    resizeTask?.cancel()
    resizeTask = nil
    resizeToken += 1
    retryTask?.cancel()
    retryTask = nil
    stopFrames()
    ownership.abandonClaim()
    desired = nil
    applied = nil
    appliedFor = nil
    previous = nil
    appliedZoom = nil
    reasserted = nil
    claiming = nil
    resizeWanted = false
    resizeFailed = false
    retryDelay = 0.5
    pane = nil
    resize = nil
    sized = nil
    resizeError = nil
    streamError = nil
    inputError = nil
    hint = nil
    displayed = nil
    frame = nil
    paintedEpoch = nil
    mappingEpoch = nil
    spatialMapped = false
    ready = false
    reconnecting = false
    afterSpatialRevision = nil
    blockedRevision = nil
    paintedSpatialRevision = nil
    lastProof = nil
    streamKey = nil
  }

  /// Gives up the viewer's pane standing (web `releaseProjectBrowserViewer`, idempotent on the engine).
  private func releaseViewer(_ key: BrowserFence) {
    let api = api
    let body: JSON = .object([
      "runtime_id": .string(key.runtimeID), "tab_id": .string(key.tabID), "viewer_id": .string(viewerID),
    ])
    Task.detached {
      _ = try? await api.response(BrowserWire.viewerRelease, method: "POST", body: body)
    }
  }

  /// Releases every button the page holds for this viewer before it goes (blur, hide, tab switch).
  private func postRelease(_ key: BrowserFence) {
    ledger.releaseAll()
    let events = ledger.reconcile([], now: Self.now())
    ledger.clear()
    guard !events.isEmpty else { return }
    let api = api
    let viewer = viewerID
    for chunk in stride(from: 0, to: events.count, by: BrowserWire.pointerEventsMax) {
      let slice = events[chunk..<min(events.count, chunk + BrowserWire.pointerEventsMax)]
      let body: JSON = .object([
        "runtime_id": .string(key.runtimeID), "tab_id": .string(key.tabID), "viewer_id": .string(viewer),
        "kind": .string("pointer"), "modifiers": .array([]), "events": .array(slice.map(\.wire)),
      ])
      Task.detached { _ = try? await api.response(BrowserWire.input, method: "POST", body: body) }
    }
  }

  nonisolated static func now() -> Double { (ProcessInfo.processInfo.systemUptime * 1000).rounded() }

  // MARK: Pane (viewer) — `useBrowserViewport`

  /// The canvas size in points (CSS px) and the display scale.
  func updatePane(size: CGSize, scale: Double) {
    paneRequest = (size, scale)
    measure()
  }

  private func measure() {
    guard let key = streamKey, let request = paneRequest else { return }
    guard request.size.width >= 1, request.size.height >= 1 else {
      sized = false
      guard desired != nil else { return }
      desired = nil
      applied = nil
      appliedFor = nil
      previous = nil
      claiming = nil
      ownership.abandonClaim()
      pane = nil
      resize = nil
      stopFrames()
      cancelInput()
      return
    }
    sized = true
    let clamped = BrowserGeometry.clampPaneSize(
      width: Double(request.size.width), height: Double(request.size.height))
    let size = BrowserFrameViewport(
      width: clamped.width, height: clamped.height,
      deviceScaleFactor: BrowserGeometry.paneScale(request.scale))
    let nextZoom = BrowserGeometry.clampPaneZoom(size, requested: zoom[key.tabID] ?? BrowserGeometry.defaultZoom)
    if let desired, desired.zoom == nextZoom, BrowserGeometry.samePaneSize(desired.pane, size) { return }
    desired = DesiredPane(pane: size, zoom: nextZoom)
    appliedZoom = nil
    retryTask?.cancel()
    cancelInput()
    resize = PaneResize(kind: claiming != nil ? .claim : .resize, blocked: resize?.blocked)
    flushResize()
  }

  var zoomLevel: Double { selectedTabID.flatMap { zoom[$0] } ?? selectedTab?.zoom ?? BrowserGeometry.defaultZoom }

  func setZoom(_ action: BrowserGeometry.ZoomAction) {
    guard let tab = selectedTabID else { return }
    let current = zoom[tab] ?? selectedTab?.zoom ?? BrowserGeometry.defaultZoom
    zoom[tab] = BrowserGeometry.stepZoom(current, action)
    measure()
  }

  private func flushResize() {
    guard streamKey != nil, desired != nil else { return }
    resizeWanted = true
    guard resizeTask == nil else { return }
    resizeToken += 1
    let token = resizeToken
    resizeTask = Task { [weak self] in
      while let self, self.resizeWanted, self.resizeToken == token, !Task.isCancelled {
        self.resizeWanted = false
        await self.sendResize()
      }
      if let self, self.resizeToken == token { self.resizeTask = nil }
    }
  }

  private func resizeBody(_ size: DesiredPane, _ key: BrowserFence, claim: Bool) -> JSON {
    var body: [String: JSON] = [
      "width": .number(size.pane.width), "height": .number(size.pane.height),
      "device_scale_factor": .number(size.pane.deviceScaleFactor), "tab_id": .string(key.tabID),
      "runtime_id": .string(key.runtimeID), "viewer_id": .string(viewerID),
    ]
    if size.zoom != BrowserGeometry.defaultZoom { body["zoom"] = .number(size.zoom) }
    if claim { body["claim"] = .bool(true) }
    return .object(body)
  }

  private func postResize(_ size: DesiredPane, _ key: BrowserFence, claim: Bool) async throws
    -> BrowserResizeAck
  {
    let json = try await api.json(
      BrowserWire.resize, method: "POST", body: resizeBody(size, key, claim: claim))
    guard let ack = BrowserResizeAck(json: json) else {
      throw BrowserFailure(status: nil, message: "Unexpected response from \(BrowserWire.resize)")
    }
    return ack
  }

  private func sendResize() async {
    guard let key = streamKey, let size = desired else { return }
    let claim = claiming
    let request = ownership.resizeSent()
    resizeFailed = false
    do {
      let ack = try await postResize(size, key, claim: claim != nil)
      guard key == streamKey else { return }
      if ack.paneOwnedElsewhere {
        if let claim {
          claiming = nil
          ownership.claimAnswered(claim, ownedElsewhere: true, epoch: ack.ownerEpoch)
        } else {
          ownership.resizeAnswered(ownedElsewhere: true, request: request, epoch: ack.ownerEpoch)
        }
      } else if claim == nil {
        ownership.resizeAnswered(ownedElsewhere: false, request: request, epoch: ack.ownerEpoch)
      }
      guard desired == size else { return }
      if !ack.applied && !ack.toolOverride && !ack.paneOwnedElsewhere {
        throw BrowserFailure(status: nil, message: "The browser could not apply the pane size")
      }
      if claim != nil { claiming = nil }
      let nextZoom = ack.zoom ?? BrowserGeometry.defaultZoom
      let metrics = BrowserGeometry.paneDeviceMetrics(size.pane, zoom: nextZoom)
      if ack.paneOwnedElsewhere {
        applied = nil
        appliedFor = nil
        previous = nil
        appliedZoom = nil
      } else {
        if let applied, !BrowserGeometry.samePaneSize(applied, metrics) { previous = applied }
        applied = metrics
        appliedFor = size
        appliedZoom = ack.toolOverride ? nil : nextZoom
      }
      retryDelay = 0.5
      let next = AppliedPane(fence: key, metrics: metrics, zoom: nextZoom, toolOverride: ack.toolOverride)
      if let current = pane, current.fence == key,
        ack.paneOwnedElsewhere || ownership.role != .owner
          || (current.toolOverride == ack.toolOverride && current.zoom == nextZoom
            && BrowserGeometry.samePaneSize(current.metrics, metrics))
      {
      } else {
        pane = next
      }
      resize = nil
      resizeError = nil
      if let claim, !ack.paneOwnedElsewhere {
        ownership.claimAnswered(claim, ownedElsewhere: false, epoch: ack.ownerEpoch)
      }
      startFramesIfReady()
    } catch {
      guard key == streamKey, !(error is CancellationError), !Task.isCancelled else { return }
      let failure = BrowserFailure(error)
      if failure.isTabGone {
        markClosed(key)
        return
      }
      guard desired == size else { return }
      if failure.isConflict {
        resize = PaneResize(
          kind: resize?.kind ?? (claim != nil ? .claim : .resize),
          blocked: failure.isTabBusy ? .tabBusy : .busy)
        let delay = retryDelay
        retryDelay = min(8, retryDelay * 2)
        retryTask?.cancel()
        retryTask = Task { [weak self] in
          try? await Task.sleep(nanoseconds: UInt64(delay * 1_000_000_000))
          guard !Task.isCancelled else { return }
          self?.flushResize()
        }
      } else {
        resizeError = failure.message
        resizeFailed = true
      }
    }
  }

  func retryResize() {
    resizeError = nil
    flushResize()
  }

  /// A frame at another size: ask for this view's pane once more before showing it read-only.
  private func reassert() -> Bool {
    guard let desired, reasserted != desired, streamKey != nil else { return false }
    reasserted = desired
    retryTask?.cancel()
    resize = PaneResize(kind: resize?.kind ?? .reassert, blocked: resize?.blocked)
    flushResize()
    return true
  }

  private func matchesDesired(_ viewport: BrowserFrameViewport) -> Bool {
    guard let desired else { return false }
    return BrowserGeometry.samePaneSize(
      BrowserGeometry.paneDeviceMetrics(desired.pane, zoom: appliedZoom ?? desired.zoom), viewport)
  }

  private func acceptViewport(_ viewport: BrowserFrameViewport) -> Bool {
    if let applied, BrowserGeometry.samePaneSize(applied, viewport) {
      previous = nil
      return true
    }
    return matchesDesired(viewport) || previous.map { BrowserGeometry.samePaneSize($0, viewport) } == true
  }

  /// Takes the pane back from another view (a click on a frame shown read-only).
  func claim() {
    guard desired != nil, streamKey != nil, let id = ownership.startClaim() else { return }
    applied = nil
    appliedFor = nil
    previous = nil
    reasserted = nil
    appliedZoom = nil
    claiming = id
    retryTask?.cancel()
    resize = PaneResize(kind: .claim, blocked: nil)
    flushResize()
  }

  /// Display-only frame of an owned pane: re-send the applied size (at most once a second) for a fresh
  /// spatial mapping (`recoverSpatialInput`).
  func recoverSpatialInput() {
    guard frameInputEnabled, ownership.role == .owner, readDisplayOnlyEpoch() != nil,
      let size = appliedFor, desired == size, resizeTask == nil,
      Date().timeIntervalSince(lastMappingRefresh) >= Self.spatialRefreshSeconds
    else { return }
    lastMappingRefresh = Date()
    flushResize()
  }

  private func markClosed(_ key: BrowserFence) {
    cancelInput()
    closed.insert(key)
    bus.refresh(BrowserWire.statusTopic)
    reconcile()
  }

  // MARK: Frames — `useBrowserFrameStream`

  private func startFramesIfReady() {
    guard frameTask == nil, let key = streamKey, pane?.fence == key else { return }
    subscribeFrames(key)
  }

  private func restartFrames() {
    guard streamKey != nil else { return }
    stopFrames()
    startFramesIfReady()
  }

  private func stopFrames() {
    frameTask?.cancel()
    frameTask = nil
    frameToken += 1
    decodeTask?.cancel()
    decodeTask = nil
    latest = nil
    receiptEpoch += 1
    frameInterrupted = false
    connectionLost = false
  }

  private func subscribeFrames(_ key: BrowserFence) {
    frameToken += 1
    let token = frameToken
    let connection = ownership.connectionStarted()
    frameConnection = connection
    frameInterrupted = false
    connectionLost = bus.status != "connected"
    if mappingEpoch != nil, let displayed, ownership.role == .owner, !(pane?.toolOverride ?? false),
      let pane, BrowserGeometry.samePaneSize(displayed.viewport, pane.metrics),
      statusURL == displayed.url
    {
      ready = true
      spatialMapped = true
    } else {
      clearMapping()
    }
    let stream = bus.events(BrowserWire.frameTopic, resourceID: key.tabID)
    frameTask = Task { [weak self] in
      do {
        for try await event in stream {
          guard let self, !Task.isCancelled, self.frameToken == token else { return }
          self.receiveFrame(event, key: key, connection: connection)
        }
      } catch is CancellationError {
      } catch {
        guard let self, !Task.isCancelled, self.frameToken == token else { return }
        self.streamError = BrowserFailure(error).message
        self.interrupt(connection: true)
      }
    }
  }

  private func clearMapping() {
    mappingEpoch = nil
    spatialMapped = false
  }

  private func advanceSpatialFence(keepMapping: Bool = false) {
    receiptEpoch += 1
    if !keepMapping { clearMapping() }
  }

  private func invalidatePixels(frameOnly: Bool = false) {
    advanceSpatialFence(keepMapping: frameOnly)
    latest = nil
    lastProof = nil
    if !frameOnly { ready = false }
  }

  private func invalidate() {
    invalidatePixels()
    reconnecting = false
    cancelInput()
  }

  private func interrupt(connection: Bool) {
    invalidatePixels(frameOnly: !connection)
    if connection {
      cancelInput()
      reconnecting = true
    }
    streamError = nil
  }

  /// `invalidateFrame`: the frame that was on screen is out of date (a navigation went through).
  func invalidateFrame(_ previous: BrowserFrame?) {
    if let previous, previous.spatialInput {
      guard displayed?.spatialRevision == previous.spatialRevision else { return }
      afterSpatialRevision = previous.spatialRevision
    } else if let previous, displayed != previous {
      return
    }
    invalidate()
  }

  private func readSpatialEpoch() -> Int? {
    guard let paintedEpoch, displayed?.spatialInput == true, paintedEpoch == receiptEpoch else { return nil }
    return paintedEpoch
  }

  private func readDisplayOnlyEpoch() -> Int? {
    if (displayed?.spatialInput == false && paintedEpoch == receiptEpoch) || rejectedEpoch == receiptEpoch {
      return receiptEpoch
    }
    return nil
  }

  private func receiveFrame(_ event: BusEvent, key: BrowserFence, connection: Int) {
    guard key == streamKey else { return }
    switch event.type {
    case "snapshot":
      frameInterrupted = false
      acceptFrame(event.payload, key: key, connection: connection)
    case "unavailable":
      let code = event.payload["code"].string
      if code == "not_found" {
        invalidate()
        markClosed(key)
      } else {
        frameInterrupted = true
        interrupt(connection: code != "unavailable")
      }
    case "refreshing":
      frameInterrupted = true
      interrupt(connection: false)
    case "reset":
      frameInterrupted = true
      interrupt(connection: true)
    default:
      break
    }
  }

  private func acceptFrame(_ payload: JSON, key: BrowserFence, connection: Int) {
    guard let parsed = BrowserFrame(json: payload) else {
      invalidate()
      streamError = BrowserNotice.decodeFailed
      return
    }
    guard parsed.runtimeID == key.runtimeID, parsed.tabID == key.tabID else {
      invalidate()
      return
    }
    let overridden = (pane?.toolOverride ?? false) || toolOverrideActive
    let promote = ownership.header(
      PaneOwnership.Header(
        paneOwner: parsed.ownerViewerID.map { $0 == viewerID } ?? true, ownerEpoch: parsed.ownerEpoch,
        spatialInput: parsed.spatialInput, viewport: parsed.viewport,
        spatialRevision: parsed.spatialRevision, url: parsed.url),
      from: connection,
      qualifies: { [weak self] viewport in
        guard let self else { return false }
        return self.toolOverrideActive || self.matchesDesired(viewport)
      })
    var received = parsed
    var display: FrameDisplay?
    let owner = ownership.role == .owner
    if received.spatialInput,
      received.spatialRevision == afterSpatialRevision || received.spatialRevision == blockedRevision
    {
      return
    }
    let fits = pane.map { BrowserGeometry.samePaneSize(received.viewport, $0.metrics) } ?? false
    if owner, received.spatialInput, !overridden, !fits, !acceptViewport(received.viewport) {
      if reassert() {
        advanceSpatialFence()
        latest = nil
        lastProof = nil
        cancelInput()
        ready = false
        return
      }
      received.spatialInput = false
      display = .foreign
    }
    let proof = [
      "\(received.spatialInput)", received.spatialRevision, received.mappingID ?? "", received.url,
      "\(received.width)", "\(received.height)", "\(received.viewport.width)", "\(received.viewport.height)",
      "\(Float(received.viewport.deviceScaleFactor))",
    ].joined(separator: "\u{1F}")
    if proof != lastProof {
      lastProof = proof
      var keep = false
      if owner, received.spatialInput, let displayed {
        keep =
          received.mappingID == displayed.mappingID && received.url == displayed.url
          && BrowserGeometry.geometryKey(received) == BrowserGeometry.geometryKey(displayed)
      }
      advanceSpatialFence(keepMapping: keep)
    }
    latest = (received, receiptEpoch, display, promote)
    scheduleDecode()
  }

  private func scheduleDecode() {
    guard decodeTask == nil, latest != nil else { return }
    let token = frameToken
    decodeTask = Task { [weak self] in
      while let self, !Task.isCancelled, self.frameToken == token, let next = self.latest {
        self.latest = nil
        let raster = next.frame
        let decoded = await Task.detached(priority: .userInitiated) {
          BrowserFrameDecoder.decode(base64: raster.data, width: raster.width, height: raster.height)
        }.value
        guard !Task.isCancelled, self.frameToken == token else { return }
        let publishable = !self.frameInterrupted && next.epoch == self.receiptEpoch
        guard publishable else { continue }
        guard let decoded else {
          let pending = self.latest
          self.invalidate()
          if let pending {
            self.latest = (pending.frame, self.receiptEpoch, pending.display, pending.promote)
          }
          self.streamError = BrowserNotice.decodeFailed
          continue
        }
        self.publish(next.frame, image: decoded.image, display: next.display, promote: next.promote, epoch: next.epoch)
      }
      if let self, self.frameToken == token { self.decodeTask = nil }
    }
  }

  private func publish(_ raw: BrowserFrame, image: CGImage, display: FrameDisplay?, promote: Int?, epoch: Int) {
    var meta = raw
    meta.data = ""
    displayed = meta
    if meta.spatialInput {
      paintedSpatialRevision = meta.spatialRevision
      if mappingEpoch == nil { mappingEpoch = epoch }
      spatialMapped = true
    }
    paintedEpoch = epoch
    frame = BrowserDisplayedFrame(meta: meta, image: image, display: display, promote: promote, epoch: epoch)
    afterSpatialRevision = nil
    ready = true
    streamError = nil
    reconnecting = false
    if let promote { ownership.presented(promote, epoch: meta.ownerEpoch) }
    if frameInputEnabled, ledger.owed { enqueuePointer(PointerBatch(modifiers: [], samples: [])) }
  }

  /// Status updates that touch the stream (`syncBus` in the web hook): a lost bus or stream, the tab's
  /// URL moving ahead of the frames, the agent's viewport override turning on or off.
  private func syncStreamWithStatus() {
    guard let key = streamKey else { return }
    let lost = bus.status != "connected"
    if lost && !connectionLost {
      interrupt(connection: true)
    }
    connectionLost = lost
    if !lost, statusFresh, let url = selectedTab?.url, url != statusURL {
      let previous = statusURL
      statusURL = url
      if let incoming = latest?.frame, incoming.url == previous {
        invalidate()
      } else if let displayed, displayed.url == previous {
        clearMapping()
        ready = false
        cancelInput()
      }
    }
    let override = toolOverrideActive
    if statusFresh, let status, status.connected, !status.busy, override != toolOverrideSeen {
      toolOverrideSeen = override
      if key == streamKey, appliedFor != nil {
        blockedRevision = paintedSpatialRevision
        advanceSpatialFence()
        lastMappingRefresh = .distantPast
        flushResize()
      }
    }
  }

  /// What a frame on screen may do now: other views and claims show it read-only.
  var shownFrame: BrowserDisplayedFrame? {
    guard var shown = frame, !selectedClosed, shown.meta.runtimeID == observed?.runtimeID,
      shown.meta.tabID == selectedTabID
    else { return nil }
    switch role {
    case .other: shown.display = .otherView
    case .claiming: shown.display = .claiming
    case .owner: break
    }
    return shown
  }

  // MARK: Input — `useBrowserTabFrame`

  var currentHealth: BrowserInputHealth? { streamKey.flatMap { health[$0] } }

  private func observeHealth(_ fence: BrowserFence, _ next: BrowserInputHealth) {
    if next.isNewer(than: health[fence]) { health[fence] = next }
  }

  /// Input reaches the page only from the pane owner, on a verified frame of a fresh status.
  var frameInputEnabled: Bool {
    ready && streamKey != nil && statusFresh && !navigating && pane != nil
      && currentHealth?.state != .unavailable && resize?.kind != .resize
  }

  var inputBlocked: Bool { !frameInputEnabled || currentHealth?.state == .stalled }

  private func cancelInput() {
    generation += 1
  }

  private func showHint(_ text: String) {
    hint = text
    hintTask?.cancel()
    hintTask = Task { [weak self] in
      try? await Task.sleep(nanoseconds: UInt64(Self.hintSeconds * 1_000_000_000))
      guard !Task.isCancelled else { return }
      self?.hint = nil
    }
  }

  private func enqueue(_ item: QueuedInput) -> Bool {
    var item = item
    let spatial = item.spatial
    let enqueued = health[item.fence]
    item.enqueued = enqueued
    item.spatialEpoch = spatial ? readSpatialEpoch() : nil
    item.mappingEpoch = spatial ? mappingEpoch : nil
    let stalled = currentHealth?.state == .stalled
    if ownership.role != .owner
      || (!item.release
        && (!frameInputEnabled || (spatial && item.mappingEpoch == nil) || stalled
          || (enqueued.map { $0.state != .ready } ?? false)))
    {
      unsent(item)
      return false
    }
    let full = waiting.count + (delivering ? 1 : 0) >= Self.maxPendingInputs
    if var tail = waiting.last, coalesce(&tail, with: item, full: full) {
      tail.done += item.done
      waiting[waiting.count - 1] = tail
      return true
    }
    if full && !item.release {
      inputError = BrowserNotice.queueFull
      unsent(item)
      return false
    }
    waiting.append(item)
    pump()
    return true
  }

  private func unsent(_ item: QueuedInput) {
    if let pointer = item.pointer { ledger.unsent(pointer.samples) }
    if item.release { ledger.releaseAll() }
    item.done.forEach { $0(.dropped) }
  }

  private func sameQueueFence(_ a: QueuedInput, _ b: QueuedInput) -> Bool {
    a.epoch == b.epoch && a.owner == b.owner && a.spatialEpoch == b.spatialEpoch
      && a.mappingEpoch == b.mappingEpoch && a.fence == b.fence
  }

  private func coalesce(_ queued: inout QueuedInput, with next: QueuedInput, full: Bool) -> Bool {
    guard sameQueueFence(queued, next), !queued.release, !next.release, queued.task == nil,
      next.task == nil
    else { return false }
    if let a = queued.pointer, let b = next.pointer, a.modifiers == b.modifiers,
      queued.body["spatial_revision"] == next.body["spatial_revision"]
    {
      guard let samples = PointerPath.merge(a.samples, b.samples, full: full) else { return false }
      queued.pointer = PointerBatch(modifiers: a.modifiers, samples: samples)
      return true
    }
    if queued.kind == "wheel", next.kind == "wheel",
      queued.body["modifiers"] == next.body["modifiers"],
      let ax = queued.body["x"]?.double, let ay = queued.body["y"]?.double,
      let bx = next.body["x"]?.double, let by = next.body["y"]?.double,
      (ax / Self.wheelBucket).rounded(.down) == (bx / Self.wheelBucket).rounded(.down),
      (ay / Self.wheelBucket).rounded(.down) == (by / Self.wheelBucket).rounded(.down)
    {
      let dx = (queued.body["dx"]?.double ?? 0) + (next.body["dx"]?.double ?? 0)
      let dy = (queued.body["dy"]?.double ?? 0) + (next.body["dy"]?.double ?? 0)
      guard abs(dx) <= BrowserWire.maxWheelDelta, abs(dy) <= BrowserWire.maxWheelDelta else { return false }
      queued.body["dx"] = .number(dx)
      queued.body["dy"] = .number(dy)
      return true
    }
    return false
  }

  private func pump() {
    guard !delivering, !waiting.isEmpty else { return }
    delivering = true
    Task { [weak self] in
      while let self, !self.waiting.isEmpty {
        let item = self.waiting.removeFirst()
        let outcome = await self.deliver(item)
        item.done.forEach { $0(outcome) }
      }
      self?.delivering = false
    }
  }

  private func canDeliver(_ item: QueuedInput) -> Bool {
    guard ownership.role == .owner, !closed.contains(item.fence), statusFresh, let status,
      status.connected, status.runtimeID == item.fence.runtimeID, item.fence.tabID == selectedTabID,
      status.tab(item.fence.tabID) != nil
    else { return false }
    if item.release { return true }
    let target = health[item.fence]
    return item.owner == lifetime && item.epoch == generation
      && (!item.spatial || item.mappingEpoch == mappingEpoch)
      && (target.map { $0.state == .ready } ?? true)
      && visible && sceneActive
  }

  private func post(_ body: [String: JSON], fence: BrowserFence, kind: String) async throws
    -> BrowserInputOutcome
  {
    var body = body
    body["runtime_id"] = .string(fence.runtimeID)
    body["tab_id"] = .string(fence.tabID)
    body["viewer_id"] = .string(viewerID)
    body["kind"] = .string(kind)
    let (data, http) = try await api.response(BrowserWire.input, method: "POST", body: .object(body))
    let json = data.isEmpty ? JSON.null : ((try? JSONDecoder().decode(JSON.self, from: data)) ?? .null)
    let report = body["report_default_prevented"]?.bool == true
    guard
      let receipt = BrowserInputReceipt(
        status: http.statusCode, json: json, fence: fence, kind: kind, reportDefaultPrevented: report)
    else {
      throw BrowserFailure(status: nil, message: "Unexpected response from \(BrowserWire.input)")
    }
    if let next = receipt.health { observeHealth(fence, next) }
    if case .sent(_, let prevented, _) = receipt { return .sent(defaultPrevented: prevented) }
    return .sent(defaultPrevented: nil)
  }

  private func send(_ item: QueuedInput, body: [String: JSON], kind: String, postedEpoch: inout Int?)
    async throws -> BrowserInputOutcome
  {
    if item.release || kind == "key" || kind == "text" {
      return try await post(body, fence: item.fence, kind: kind)
    }
    let shown = displayed
    let current = readSpatialEpoch()
    postedEpoch = current == expiredEpoch ? nil : current
    var mapped = body
    mapped["spatial_revision"] = nil
    if let mapping = shown?.mappingID { mapped["mapping_id"] = .string(mapping) }
    guard postedEpoch != nil, let revision = shown?.spatialRevision, !revision.isEmpty else {
      postedEpoch = nil
      return try await post(mapped, fence: item.fence, kind: kind)
    }
    var tokened = body
    tokened["spatial_revision"] = .string(revision)
    do {
      return try await post(tokened, fence: item.fence, kind: kind)
    } catch {
      // A coded stale_frame refusal happens before the first event in the batch.
      guard BrowserFailure(error).isStaleFrame, canDeliver(item) else { throw error }
      expiredEpoch = postedEpoch
      postedEpoch = nil
      return try await post(mapped, fence: item.fence, kind: kind)
    }
  }

  private func deliver(_ item: QueuedInput) async -> BrowserInputOutcome {
    if item.release { ledger.releaseAll() }
    var events: [BrowserPointerEvent] = []
    var sentEvents = 0
    var postedEpoch: Int?
    guard canDeliver(item) else {
      if let pointer = item.pointer { ledger.unsent(pointer.samples) }
      return .dropped
    }
    do {
      var outcome = BrowserInputOutcome.sent(defaultPrevented: nil)
      if let task = item.task {
        try await task()
      } else if item.pointer != nil || item.release {
        events = ledger.reconcile(item.pointer?.samples ?? [], now: Self.now())
        if events.isEmpty { return .dropped }
        while sentEvents < events.count {
          let chunk = Array(events[sentEvents..<min(events.count, sentEvents + BrowserWire.pointerEventsMax)])
          if sentEvents > 0 && !canDeliver(item) {
            ledger.settle(Array(events[sentEvents...]), .refused)
            return .dropped
          }
          var body = item.body
          body["modifiers"] = .array((item.pointer?.modifiers ?? []).map(JSON.string))
          body["events"] = .array(chunk.map(\.wire))
          outcome = try await send(item, body: body, kind: "pointer", postedEpoch: &postedEpoch)
          ledger.settle(chunk, .sent)
          sentEvents += chunk.count
        }
      } else {
        outcome = try await send(item, body: item.body, kind: item.kind, postedEpoch: &postedEpoch)
      }
      if item.epoch == generation, currentHealth.map({ $0.state == .ready }) ?? true { inputError = nil }
      return outcome
    } catch {
      return handleInputFailure(BrowserFailure(error), item: item, events: events, sent: sentEvents,
        postedEpoch: postedEpoch)
    }
  }

  private func handleInputFailure(
    _ failure: BrowserFailure, item: QueuedInput, events: [BrowserPointerEvent], sent: Int,
    postedEpoch: Int?
  ) -> BrowserInputOutcome {
    let refused = failure.isRefused
    let outcome: BrowserInputOutcome = refused ? .refused : .failed
    if !events.isEmpty {
      let end = min(events.count, sent + BrowserWire.pointerEventsMax)
      ledger.settle(Array(events[sent..<end]), refused ? .refused : .failed)
      if end < events.count { ledger.settle(Array(events[end...]), .refused) }
    }
    if item.release {
      if failure.isTabGone { markClosed(item.fence) }
      return outcome
    }
    if let stall = failure.stall(item.fence) {
      observeHealth(item.fence, stall)
      return outcome
    }
    if item.owner != lifetime || !sceneActive { return outcome }
    if failure.isStaleFrame { return outcome }
    if postedEpoch != nil, failure.isConflict, failure.message == BrowserNotice.staleSpatialInput {
      if postedEpoch == readSpatialEpoch() {
        inputError = BrowserNotice.staleSpatialInput
        blockedRevision = paintedSpatialRevision
        latest = nil
        advanceSpatialFence()
        rejectedEpoch = receiptEpoch
      }
      return outcome
    }
    let hoverOnly = !events.isEmpty && events.allSatisfy { $0.phase == .move }
    if hoverOnly && (failure.isCapturePending || failure.isTabBusy) { return outcome }
    if failure.isCapturePending {
      showHint(BrowserNotice.capturePending)
      return outcome
    }
    cancelInput()
    if failure.isTabGone {
      markClosed(item.fence)
    } else if failure.isTabBusy {
      showHint(BrowserNotice.inputBusy)
    } else {
      inputError = failure.message
      if !failure.isShutdown { invalidateFrame(displayed) }
    }
    return outcome
  }

  private func newItem(kind: String, body: [String: JSON] = [:]) -> QueuedInput? {
    guard let key = streamKey else { return nil }
    return QueuedInput(fence: key, kind: kind, body: body, epoch: generation, owner: lifetime)
  }

  // MARK: Pointer — `createPointerInput`

  /// Whether a press should claim the pane instead of reaching the page.
  var claimable: Bool {
    guard let display = shownFrame?.display, frameInputEnabledIgnoringRole else { return false }
    return display == .otherView || display == .claiming
  }

  private var frameInputEnabledIgnoringRole: Bool {
    streamKey != nil && statusFresh && !navigating && pane != nil
  }

  private var spatialBlocked: Bool {
    inputBlocked || !spatialMapped || shownFrame?.spatialInput != true
  }

  /// The page point under `point` of the canvas `bounds`, or nil when the frame cannot take spatial input.
  func pagePoint(_ point: CGPoint, in bounds: CGRect, clamp: Bool = false) -> CGPoint? {
    guard !spatialBlocked, let shown = shownFrame else { return nil }
    return BrowserGeometry.framePosition(shown.meta, bounds: bounds, point: point, clamp: clamp)
  }

  private func sample(
    _ phase: PointerPhase, _ point: CGPoint, button: PointerButton, buttons: Int, clicks: Int, t: Double,
    modifiers: [String], press: Int? = nil
  ) -> PointerSample {
    PointerSample(
      event: BrowserPointerEvent(
        phase: phase, x: Double(point.x), y: Double(point.y), button: button, buttons: buttons,
        clickCount: clicks, t: t, press: press),
      modifiers: modifiers)
  }

  /// A button went down on the canvas. Returns false when the frame cannot take it.
  @discardableResult
  func pointerDown(
    at location: CGPoint, in bounds: CGRect, button: PointerButton, clickCount: Int, modifiers: [String],
    t: Double = BrowserSession.now()
  ) -> Bool {
    if claimable {
      claim()
      return false
    }
    guard button != .none, let point = pagePoint(location, in: bounds) else {
      recoverSpatialInput()
      return false
    }
    lastPress += 1
    var presses = drag?.presses ?? [:]
    presses[button] = lastPress
    let buttons = (drag?.buttons ?? 0) | PointerBits.bit(button)
    drag = (buttons, point, presses)
    batcher.push(
      sample(.down, point, button: button, buttons: buttons, clicks: max(1, clickCount), t: t,
        modifiers: modifiers, press: lastPress))
    return true
  }

  /// The pointer moved; with a button held it follows outside the frame, clamped to its edge.
  func pointerMove(at location: CGPoint, in bounds: CGRect, modifiers: [String], t: Double = BrowserSession.now()) {
    if let held = drag {
      guard let point = pagePoint(location, in: bounds, clamp: true) else { return }
      drag?.last = point
      batcher.push(
        sample(.move, point, button: PointerBits.held(held.buttons), buttons: held.buttons, clicks: 0, t: t,
          modifiers: modifiers))
    } else if !claimable, let point = pagePoint(location, in: bounds) {
      batcher.push(sample(.move, point, button: .none, buttons: 0, clicks: 0, t: t, modifiers: modifiers))
    }
  }

  func pointerUp(
    at location: CGPoint, in bounds: CGRect, button: PointerButton, clickCount: Int, modifiers: [String],
    t: Double = BrowserSession.now()
  ) {
    guard var held = drag, held.buttons & PointerBits.bit(button) != 0 else { return }
    if let point = pagePoint(location, in: bounds, clamp: true) { held.last = point }
    held.buttons &= ~PointerBits.bit(button)
    let press = held.presses.removeValue(forKey: button)
    batcher.push(
      sample(.up, held.last, button: button, buttons: held.buttons, clicks: max(1, clickCount), t: t,
        modifiers: modifiers, press: press))
    drag = held.buttons == 0 ? nil : held
  }

  /// A secondary click: down and up of the right button at one point (the page shows its own menu).
  func contextClick(at location: CGPoint, in bounds: CGRect, modifiers: [String]) {
    if claimable {
      claim()
      return
    }
    guard let point = pagePoint(location, in: bounds) else { return }
    batcher.flush()
    lastPress += 1
    let t = Self.now()
    batcher.push(sample(.down, point, button: .right, buttons: 2, clicks: 1, t: t, modifiers: modifiers, press: lastPress))
    batcher.push(sample(.up, point, button: .right, buttons: 0, clicks: 1, t: t, modifiers: modifiers, press: lastPress))
  }

  /// Blur, hidden window or disappearance: let go of every button through the release-only path.
  func letGo() {
    batcher.flush()
    drag = nil
    guard let item = newItem(kind: "pointer") else { return }
    var release = item
    release.release = true
    _ = enqueue(release)
  }

  private func deliverPointer(_ batch: PointerBatch) {
    guard var item = newItem(kind: "pointer"), let shown = displayed else {
      ledger.unsent(batch.samples)
      return
    }
    item.pointer = batch
    if !shown.spatialRevision.isEmpty { item.body["spatial_revision"] = .string(shown.spatialRevision) }
    _ = enqueue(item)
  }

  private func enqueuePointer(_ batch: PointerBatch) {
    deliverPointer(batch)
  }

  /// A scroll on the canvas, in CSS px (DOM `deltaX`/`deltaY` signs).
  func wheel(at location: CGPoint, in bounds: CGRect, dx: Double, dy: Double, modifiers: [String]) {
    if claimable {
      claim()
      return
    }
    if spatialBlocked || readSpatialEpoch() == nil { recoverSpatialInput() }
    guard let point = pagePoint(location, in: bounds) else { return }
    batcher.flush()
    let clampDelta = { (value: Double) in
      min(BrowserWire.maxWheelDelta, max(-BrowserWire.maxWheelDelta, value))
    }
    var body: [String: JSON] = [
      "x": .number(Double(point.x)), "y": .number(Double(point.y)), "dx": .number(clampDelta(dx)),
      "dy": .number(clampDelta(dy)),
    ]
    if !modifiers.isEmpty { body["modifiers"] = .array(modifiers.map(JSON.string)) }
    guard let item = newItem(kind: "wheel", body: body) else { return }
    _ = enqueue(item)
  }

  // MARK: Keys and text

  /// Routes a key pressed on the canvas. Returns true when the browser handled (or swallowed) it.
  @discardableResult
  func key(_ event: BrowserKeyEvent) -> Bool {
    let route = BrowserKeys.route(event, navigating: navigating)
    switch route {
    case .host: return false
    case .none: return true
    case .shell(let command):
      batcher.flush()
      runShellCommand(command)
      return true
    case .pageFirst(let command):
      batcher.flush()
      if claimable || inputBlocked {
        if let command { runShellCommand(command) }
        return true
      }
      guard let body = BrowserKeys.keyInput(event, reportDefaultPrevented: command != nil)?.object,
        var item = newItem(kind: "key", body: body)
      else {
        if let command { runShellCommand(command) }
        return true
      }
      if let command {
        let document = displayed.map { "\($0.runtimeID)|\($0.tabID)|\($0.url)|\($0.spatialRevision)" }
        item.done = [{ [weak self] outcome in
          guard let self else { return }
          let current = self.displayed.map { "\($0.runtimeID)|\($0.tabID)|\($0.url)|\($0.spatialRevision)" }
          let declined: Bool
          switch outcome {
          case .sent(let prevented): declined = prevented != true
          case .failed: declined = false
          case .dropped, .refused: declined = true
          }
          if declined && current == document { self.runShellCommand(command) }
        }]
      }
      // A dropped key reports `.dropped` through `done`, which runs the command.
      _ = enqueue(item)
      return true
    case .clipboard(let action):
      batcher.flush()
      if claimable {
        claim()
        return true
      }
      switch action {
      case .copy, .cut: copy(cut: action == .cut)
      case .paste: paste(plain: false)
      case .pastePlainText: paste(plain: true)
      }
      return true
    case .text:
      return false
    case .key(let commands):
      batcher.flush()
      if claimable {
        claim()
        return true
      }
      if inputBlocked { return true }
      guard let body = BrowserKeys.keyInput(event, commands: commands)?.object,
        let item = newItem(kind: "key", body: body)
      else { return true }
      _ = enqueue(item)
      return true
    }
  }

  /// Committed text (typing, IME, the on-screen keyboard), sent as `kind:"text"` in 8192-character parts.
  func text(_ value: String) {
    guard !value.isEmpty else { return }
    if claimable {
      claim()
      return
    }
    batcher.flush()
    var rest = Substring(value)
    while !rest.isEmpty {
      let part = rest.prefix(8192)
      rest = rest.dropFirst(part.count)
      guard let item = newItem(kind: "text", body: ["text": .string(String(part))]) else { return }
      _ = enqueue(item)
    }
  }

  func runShellCommand(_ command: BrowserShellCommand) {
    switch command {
    case .focusAddress: focusAddressRequest += 1
    case .reload: Task { await history("reload") }
    case .hardReload: Task { await history("reload", ignoreCache: true) }
    case .back: Task { await history("back") }
    case .forward: Task { await history("forward") }
    case .stop: Task { await history("stop") }
    case .newTab: Task { await newTab() }
    case .zoomIn: setZoom(.zoomIn)
    case .zoomOut: setZoom(.zoomOut)
    case .zoomReset: setZoom(.reset)
    }
  }

  /// Bumped when a key asks for the address bar; the view focuses it.
  @Published private(set) var focusAddressRequest = 0

  // MARK: Clipboard (explicit user action only)

  private func clipboardTarget() -> [String: JSON]? {
    guard let key = streamKey, let shown = displayed, !shown.spatialRevision.isEmpty else { return nil }
    return [
      "runtime_id": .string(key.runtimeID), "tab_id": .string(key.tabID),
      "spatial_revision": .string(shown.spatialRevision),
    ]
  }

  /// Copies (or cuts) the page selection to the system pasteboard through `clipboard/copy`.
  func copy(cut: Bool = false) {
    guard var body = clipboardTarget(), var item = newItem(kind: "clipboard") else {
      showHint("Nothing to copy from this frame yet.")
      return
    }
    body["action"] = .string(cut ? "cut" : "copy")
    let api = api
    item.task = { [weak self] in
      let json = try await api.json(BrowserWire.clipboardCopy, method: "POST", body: .object(body))
      guard case .object(let fields) = json,
        fields["text"].map({ $0 == .null || $0.string != nil }) ?? false,
        fields["html"].map({ $0 == .null || $0.string != nil }) ?? false
      else { throw BrowserFailure(status: nil, message: "Unexpected response from clipboard/copy") }
      let text = json["text"].string
      let html = json["html"].string
      if text == nil && html == nil {
        self?.showHint("Nothing is selected on the page.")
        return
      }
      BrowserPasteboard.write(text: text, html: html)
    }
    _ = enqueue(item)
  }

  /// Pastes the system pasteboard into the page through `clipboard/paste`, within its size limits.
  func paste(plain: Bool = false) {
    let contents = BrowserPasteboard.read(includeHTML: !plain)
    guard let text = contents.text ?? (contents.html != nil ? "" : nil) else {
      showHint("The clipboard has no text to paste.")
      return
    }
    guard let target = clipboardTarget(), var item = newItem(kind: "clipboard") else {
      showHint("The page cannot take a paste yet.")
      return
    }
    guard let bounded = BrowserClipboard.boundedPaste(target: target, text: text, html: contents.html) else {
      showHint("The clipboard has no text to paste.")
      return
    }
    if bounded.reduced { showHint("The pasted text was shortened to fit the browser's limit.") }
    let api = api
    let body = bounded.body
    item.task = {
      let json = try await api.json(BrowserWire.clipboardPaste, method: "POST", body: .object(body))
      guard ["paste_event", "insert_text"].contains(json["mode"].string ?? "") else {
        throw BrowserFailure(status: nil, message: "Unexpected response from clipboard/paste")
      }
    }
    _ = enqueue(item)
  }

  // MARK: Tabs, navigation and start

  private func adopt(_ json: JSON) -> BrowserStatus? {
    // Mutation answers are the engine's status at that moment; the next bus snapshot replaces them.
    guard let parsed = BrowserStatus(json: json),
      parsed.projectID == nil || api.projectID.isEmpty || parsed.projectID == api.projectID
    else { return nil }
    rawStatus = parsed
    if !parsed.busy {
      stableStatus = parsed
      for tab in parsed.tabs { awaitingTabs[tab.id] = nil }
    }
    statusChanged()
    return parsed
  }

  private func run(_ work: () async throws -> Void) async {
    actionError = nil
    do {
      try await work()
    } catch is CancellationError {
    } catch {
      let failure = BrowserFailure(error)
      actionError = failure.message
      if failure.isTabGone, let key = streamKey { markClosed(key) }
    }
  }

  /// Starts the project browser (`POST v1/browser/project/start`).
  func start() async {
    guard !starting else { return }
    starting = true
    defer { starting = false }
    await run {
      let json = try await api.json(BrowserWire.start, method: "POST", body: .object([:]))
      guard adopt(json) != nil else {
        throw BrowserFailure(status: nil, message: "Unexpected response from \(BrowserWire.start)")
      }
    }
  }

  /// Opens a tab (optionally at a checked address) and shows it.
  func newTab(address: String? = nil) async {
    var body: [String: JSON] = ["op": .string("new")]
    if let address {
      guard let url = BrowserAddress.normalize(address) else {
        actionError = BrowserNotice.invalidAddress
        return
      }
      body["url"] = .string(url)
    }
    await run {
      let json = try await api.json(BrowserWire.tab, method: "POST", body: .object(body))
      guard let parsed = adopt(json) else {
        throw BrowserFailure(status: nil, message: "Unexpected response from \(BrowserWire.tab)")
      }
      if let id = parsed.newTabID {
        if status?.tab(id) == nil { awaitingTabs[id] = Date().addingTimeInterval(Self.awaitingTabSeconds) }
        selectTab(id)
        scheduleAwaitingCheck()
      }
    }
  }

  private func scheduleAwaitingCheck() {
    Task { [weak self] in
      try? await Task.sleep(nanoseconds: UInt64((Self.awaitingTabSeconds + 0.1) * 1_000_000_000))
      self?.statusChanged()
    }
  }

  func closeTab(_ id: String) async {
    await run {
      let json = try await api.json(
        BrowserWire.tab, method: "POST", body: .object(["op": .string("close"), "tab_id": .string(id)]))
      guard adopt(json) != nil else {
        throw BrowserFailure(status: nil, message: "Unexpected response from \(BrowserWire.tab)")
      }
      if selectedTabID == id {
        let remaining = observed?.tabs.filter { $0.id != id } ?? []
        selectTab(remaining.first(where: \.active)?.id ?? remaining.first?.id)
      }
    }
  }

  /// Navigates the selected tab to a typed address. Returns false when the address is refused locally.
  @discardableResult
  func navigate(_ text: String) async -> Bool {
    guard let url = BrowserAddress.normalize(text) else {
      actionError = BrowserNotice.invalidAddress
      return false
    }
    guard let tab = selectedTabID else {
      await newTab(address: url)
      return true
    }
    await navigation(["url": .string(url), "tab_id": .string(tab), "transition": .string("typed")])
    return true
  }

  /// Back, forward, reload (optionally ignoring the cache) or stop for the selected tab.
  func history(_ op: String, ignoreCache: Bool = false) async {
    guard let tab = selectedTabID else { return }
    var body: [String: JSON] = ["op": .string(op), "tab_id": .string(tab)]
    if ignoreCache { body["ignore_cache"] = .bool(true) }
    if op == "stop" {
      await run {
        _ = try await api.json(BrowserWire.navigate, method: "POST", body: .object(body))
      }
    } else {
      await navigation(body)
    }
  }

  private func navigation(_ body: [String: JSON]) async {
    let before = displayed
    navigating = true
    lifetime += 1
    cancelInput()
    defer {
      navigating = false
      lifetime += 1
    }
    await run {
      let json = try await api.json(BrowserWire.navigate, method: "POST", body: .object(body))
      guard adopt(json) != nil else {
        throw BrowserFailure(status: nil, message: "Unexpected response from \(BrowserWire.navigate)")
      }
      invalidateFrame(before)
    }
  }

  func dismissErrors() {
    actionError = nil
    inputError = nil
    streamError = nil
  }

  // MARK: Notices

  /// The line shown over a live frame (`statusNotice`).
  var notice: String? {
    let streamReconnecting = reconnecting || !statusFresh || observed?.connected == false
    if !sceneActive { return BrowserNotice.hidden }
    if streamReconnecting { return BrowserNotice.reconnecting }
    if navigating { return BrowserNotice.navigating }
    if sized == false { return BrowserNotice.noRoom }
    if resize?.blocked == .tabBusy { return BrowserNotice.tabBusy }
    if resize?.blocked == .busy { return BrowserNotice.busy }
    if resize?.kind == .resize { return BrowserNotice.resizing }
    if !ready {
      if role == .claiming { return BrowserNotice.claiming }
      if resize?.kind == .reassert { return BrowserNotice.restoring }
    }
    if let state = currentHealth, state.state == .stalled {
      return state.reason == "backlog" ? BrowserNotice.stalledBacklog : BrowserNotice.stalledAck
    }
    return nil
  }

  /// The placeholder while no frame is shown (`emptyNotice`).
  var emptyNotice: String {
    let streamReconnecting = reconnecting || !statusFresh || observed?.connected == false
    if !sceneActive { return BrowserNotice.hidden }
    guard let status else { return BrowserNotice.checking }
    if navigating || !status.connected { return BrowserNotice.connecting }
    if !streamEnabled { return BrowserNotice.firstFrame }
    if sized == false { return BrowserNotice.noRoom }
    if resize?.blocked == .tabBusy { return BrowserNotice.tabBusy }
    if resize?.blocked == .busy { return BrowserNotice.busy }
    if resize != nil { return BrowserNotice.resizing }
    if streamReconnecting { return BrowserNotice.reconnecting }
    return BrowserNotice.firstFrame
  }

  /// Why a shown frame takes no clicks (`displayNotice`), or nil when it does.
  func displayNotice(touch: Bool) -> String? {
    guard let shown = shownFrame else { return nil }
    switch shown.display {
    case .otherView: return touch ? BrowserNotice.otherViewTouch : BrowserNotice.otherView
    case .claiming: return BrowserNotice.claiming
    case .foreign: return BrowserNotice.foreign
    case nil:
      if shown.meta.spatialInput && spatialMapped { return nil }
      if !ready { return nil }
      return toolOverrideActive ? BrowserNotice.toolViewportUnverified : BrowserNotice.unverified
    }
  }

  var toolViewportNotice: String? { toolOverrideActive && !selectedClosed ? BrowserNotice.toolViewport : nil }

  /// The most relevant error to show, if any.
  var visibleError: String? {
    inputError ?? streamError ?? resizeError
      ?? (currentHealth?.state == .unavailable ? BrowserNotice.inputLost : nil)
  }
}
