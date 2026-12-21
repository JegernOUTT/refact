#if canImport(WebKit) && !os(watchOS)
import Network
import SwiftUI
import WebKit

/// What a sandboxed web view may do.
enum RichWebMode: Equatable {
  /// Untrusted interactive HTML: page JavaScript on, Lockdown Mode on.
  case interactive
  /// Sanitized SVG drawing: page JavaScript off.
  case drawing
}

/// Status reported by a sandboxed web view.
struct RichWebStatus: Equatable {
  var error: String?
  var blockedNavigation: String?
  var blockedRequests = 0
  var terminated = false
}

/// Builds the isolated configuration shared by every Rich web view and the
/// Mermaid renderer. Each view gets its own non-persistent data store (no
/// cookies, storage or credentials shared with anything), a proxy pointing to
/// a dead loopback port so no connection can leave the device even if the CSP
/// were bypassed (fetch, beacon and preconnect were verified to route through
/// it), no script message handlers, no link previews and no inspection.
@MainActor
enum RichWebFactory {
  static var deadProxy: ProxyConfiguration {
    var proxy = ProxyConfiguration(httpCONNECTProxy: .hostPort(host: "127.0.0.1", port: 9))
    proxy.allowFailover = false
    return proxy
  }

  static func configuration(javaScript: Bool, lockdown: Bool) -> WKWebViewConfiguration {
    let config = WKWebViewConfiguration()
    let store = WKWebsiteDataStore.nonPersistent()
    store.proxyConfigurations = [deadProxy]
    config.websiteDataStore = store
    config.defaultWebpagePreferences.allowsContentJavaScript = javaScript
    if lockdown { config.defaultWebpagePreferences.isLockdownModeEnabled = true }
    config.preferences.javaScriptCanOpenWindowsAutomatically = false
    config.preferences.isFraudulentWebsiteWarningEnabled = false
    config.preferences.isElementFullscreenEnabled = false
    config.mediaTypesRequiringUserActionForPlayback = .all
    config.allowsAirPlayForMediaPlayback = false
    config.upgradeKnownHostsToHTTPS = false
    #if os(iOS) || os(visionOS)
      config.allowsInlineMediaPlayback = true
      config.allowsPictureInPictureMediaPlayback = false
      config.dataDetectorTypes = []
    #endif
    return config
  }

  static func webView(mode: RichWebMode) -> RichSandboxWebView {
    let config = configuration(javaScript: mode == .interactive, lockdown: mode == .interactive)
    if mode == .interactive {
      config.userContentController.addUserScript(
        WKUserScript(source: RichSandboxDocument.errorProbe, injectionTime: .atDocumentStart, forMainFrameOnly: true, in: .page))
    }
    let web = RichSandboxWebView(frame: CGRect(x: 0, y: 0, width: 320, height: 200), configuration: config)
    web.allowsLinkPreview = false
    web.allowsBackForwardNavigationGestures = false
    web.isInspectable = false
    web.underPageBackgroundColor = .clear
    #if os(macOS)
      web.allowsMagnification = false
    #else
      web.isOpaque = false
      web.backgroundColor = .clear
      web.scrollView.backgroundColor = .clear
      web.scrollView.bounces = false
      web.scrollView.contentInsetAdjustmentBehavior = .never
    #endif
    return web
  }
}

/// `WKWebView` that hands scroll gestures to the transcript when its content
/// fits, and (on macOS) trims the context menu to copy actions.
final class RichSandboxWebView: WKWebView {
  var passesHorizontalScroll = true
  var passesScroll = true {
    didSet {
      #if os(iOS) || os(visionOS)
        scrollView.isScrollEnabled = !passesScroll
      #endif
    }
  }

  #if os(macOS)
    override func scrollWheel(with event: NSEvent) {
      let horizontal = abs(event.scrollingDeltaX) > abs(event.scrollingDeltaY)
      if passesScroll && (passesHorizontalScroll || !horizontal) {
        nextResponder?.scrollWheel(with: event)
      } else {
        super.scrollWheel(with: event)
      }
    }

    /// Only plain Copy survives: no open-in-new-window, download, share,
    /// search or reload entries.
    override func willOpenMenu(_ menu: NSMenu, with event: NSEvent) {
      let copy = NSSelectorFromString("copy:")
      for item in menu.items where item.action != copy {
        menu.removeItem(item)
      }
      super.willOpenMenu(menu, with: event)
    }
  #endif
}

/// Navigation and UI policy: only our own initial `about:blank` document may
/// load; every other navigation, window, download, permission request and
/// authentication challenge is refused.
@MainActor
final class RichWebCoordinator: NSObject, WKNavigationDelegate, WKUIDelegate {
  static let world = WKContentWorld.world(name: "refact-rich")
  /// Documents get their own tuple origin on a reserved, never-resolving
  /// host (RFC 2606 `.invalid`), so script errors keep their real message (an
  /// opaque `about:blank` origin mutes them to "Script error."). Plain `http`
  /// keeps the page out of secure-context-only APIs; anything requested from
  /// it is blocked by the CSP and could only reach the dead proxy.
  static let baseURL = URL(string: "http://refact-sandbox.invalid/")!

  var onHeight: (Double) -> Void = { _ in }
  var onStatus: (RichWebStatus) -> Void = { _ in }
  /// Receives activated links (already policy-checked hrefs written by Rich
  /// itself); the page never navigates.
  var onLink: ((URL) -> Void)?
  var measures = true
  var continuous = true
  private(set) var loadedKey: String?
  private var allowInitialLoad = false
  private var pollTask: Task<Void, Never>?
  private var status = RichWebStatus()
  private weak var webView: WKWebView?

  func load(_ html: String, key: String, into web: WKWebView) {
    webView = web
    loadedKey = key
    status = RichWebStatus()
    pollTask?.cancel()
    allowInitialLoad = true
    #if os(macOS)
      web.loadHTMLString(Self.matchCanvas(html), baseURL: Self.baseURL)
    #else
      web.loadHTMLString(html, baseURL: Self.baseURL)
    #endif
  }

  #if os(macOS)
    static func matchCanvas(_ html: String) -> String {
      func color(_ name: NSAppearance.Name) -> String {
        var css = "Canvas"
        NSAppearance(named: name)?.performAsCurrentDrawingAppearance {
          if let rgb = NSColor.windowBackgroundColor.usingColorSpace(.sRGB) {
            let channels = [rgb.redComponent, rgb.greenComponent, rgb.blueComponent]
            css = "rgb(" + channels.map { String(Int(($0 * 255).rounded())) }.joined(separator: ",") + ")"
          }
        }
        return css
      }
      guard let head = html.range(of: "</head>") else { return html }
      let style = "<style>:where(html){background-color:\(color(.aqua))}@media(prefers-color-scheme:dark){:where(html){background-color:\(color(.darkAqua))}}</style>"
      var page = html
      page.insert(contentsOf: style, at: head.lowerBound)
      return page
    }
  #endif

  func stop() {
    pollTask?.cancel()
    pollTask = nil
  }

  private var requestedZoom: Double = 1

  func setZoom(_ zoom: Double, in web: WKWebView) {
    guard requestedZoom != zoom else { return }
    requestedZoom = zoom
    applyZoom(web)
  }

  private func applyZoom(_ web: WKWebView) {
    let zoom = requestedZoom
    let value = String(format: "%.3f", max(0.1, min(zoom, 10)))
    Task {
      _ = try? await web.callAsyncJavaScript(
        "document.documentElement && document.documentElement.style.setProperty('--rf-zoom', z); return null;",
        arguments: ["z": value], in: nil, contentWorld: Self.world)
      self.pollSoon()
    }
  }

  private func publish() {
    let snapshot = status
    DispatchQueue.main.async { [weak self] in self?.onStatus(snapshot) }
  }

  private func pollSoon() {
    pollTask?.cancel()
    pollTask = Task { [weak self] in
      let schedule: [UInt64] = [30, 120, 300, 600, 1_000]
      var index = 0
      while !Task.isCancelled {
        let delay = index < schedule.count ? schedule[index] : 1_000
        try? await Task.sleep(nanoseconds: delay * 1_000_000)
        index += 1
        guard let self, !Task.isCancelled, let web = self.webView else { return }
        if index > schedule.count, !self.continuous { return }
        if index > schedule.count, web.window == nil { continue }
        await self.sample(web)
      }
    }
  }

  private func sample(_ web: WKWebView) async {
    guard let value = try? await web.callAsyncJavaScript(
      RichSandboxDocument.measureScript, arguments: [:], in: nil, contentWorld: Self.world),
      let result = value as? [String: Any]
    else { return }
    if measures, let height = (result["h"] as? NSNumber)?.doubleValue {
      onHeight(height)
    }
    var changed = false
    if let error = result["e"] as? String, !error.isEmpty, error != status.error {
      status.error = error
      changed = true
    }
    if let blocked = result["x"] as? String, let count = Int(blocked.split(separator: " ").first ?? ""),
      count != status.blockedRequests
    {
      status.blockedRequests = count
      changed = true
    }
    if changed { publish() }
  }

  private func blocked(_ url: URL?) {
    let target = url?.host(percentEncoded: false) ?? url?.scheme ?? "an external page"
    guard status.blockedNavigation != target else { return }
    status.blockedNavigation = target
    publish()
  }

  // MARK: WKNavigationDelegate

  func webView(
    _ webView: WKWebView, decidePolicyFor navigationAction: WKNavigationAction,
    decisionHandler: @escaping @MainActor (WKNavigationActionPolicy) -> Void
  ) {
    let url = navigationAction.request.url
    if allowInitialLoad, navigationAction.targetFrame?.isMainFrame == true, url == Self.baseURL {
      allowInitialLoad = false
      decisionHandler(.allow)
      return
    }
    decisionHandler(.cancel)
    if navigationAction.navigationType == .linkActivated, let onLink, let url {
      onLink(url)
      return
    }
    if navigationAction.targetFrame?.isMainFrame != false || navigationAction.navigationType == .linkActivated {
      blocked(url)
    }
  }

  func webView(
    _ webView: WKWebView, decidePolicyFor navigationResponse: WKNavigationResponse,
    decisionHandler: @escaping @MainActor (WKNavigationResponsePolicy) -> Void
  ) {
    let local = navigationResponse.isForMainFrame && navigationResponse.response.url == Self.baseURL
    decisionHandler(local ? .allow : .cancel)
  }

  func webView(_ webView: WKWebView, navigationAction: WKNavigationAction, didBecome download: WKDownload) {
    download.cancel { _ in }
  }

  func webView(_ webView: WKWebView, navigationResponse: WKNavigationResponse, didBecome download: WKDownload) {
    download.cancel { _ in }
  }

  func webView(
    _ webView: WKWebView, didReceive challenge: URLAuthenticationChallenge,
    completionHandler: @escaping @MainActor (URLSession.AuthChallengeDisposition, URLCredential?) -> Void
  ) {
    completionHandler(.cancelAuthenticationChallenge, nil)
  }

  func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
    if requestedZoom != 1 { applyZoom(webView) } else { pollSoon() }
  }

  func webViewWebContentProcessDidTerminate(_ webView: WKWebView) {
    stop()
    status.terminated = true
    loadedKey = nil
    publish()
  }

  // MARK: WKUIDelegate

  func webView(
    _ webView: WKWebView, createWebViewWith configuration: WKWebViewConfiguration,
    for navigationAction: WKNavigationAction, windowFeatures: WKWindowFeatures
  ) -> WKWebView? {
    blocked(navigationAction.request.url)
    return nil
  }

  func webView(
    _ webView: WKWebView, requestMediaCapturePermissionFor origin: WKSecurityOrigin,
    initiatedByFrame frame: WKFrameInfo, type: WKMediaCaptureType,
    decisionHandler: @escaping @MainActor (WKPermissionDecision) -> Void
  ) {
    decisionHandler(.deny)
  }

  func webView(
    _ webView: WKWebView, runJavaScriptAlertPanelWithMessage message: String,
    initiatedByFrame frame: WKFrameInfo, completionHandler: @escaping @MainActor () -> Void
  ) {
    completionHandler()
  }

  func webView(
    _ webView: WKWebView, runJavaScriptConfirmPanelWithMessage message: String,
    initiatedByFrame frame: WKFrameInfo, completionHandler: @escaping @MainActor (Bool) -> Void
  ) {
    completionHandler(false)
  }

  func webView(
    _ webView: WKWebView, runJavaScriptTextInputPanelWithPrompt prompt: String, defaultText: String?,
    initiatedByFrame frame: WKFrameInfo, completionHandler: @escaping @MainActor (String?) -> Void
  ) {
    completionHandler(nil)
  }

  #if os(macOS)
    func webView(
      _ webView: WKWebView, runOpenPanelWith parameters: WKOpenPanelParameters,
      initiatedByFrame frame: WKFrameInfo, completionHandler: @escaping @MainActor ([URL]?) -> Void
    ) {
      completionHandler(nil)
    }
  #else
    func webView(
      _ webView: WKWebView, requestDeviceOrientationAndMotionPermissionFor origin: WKSecurityOrigin,
      initiatedByFrame frame: WKFrameInfo, decisionHandler: @escaping @MainActor (WKPermissionDecision) -> Void
    ) {
      decisionHandler(.deny)
    }

    func webView(
      _ webView: WKWebView, contextMenuConfigurationForElement elementInfo: WKContextMenuElementInfo,
      completionHandler: @escaping @MainActor (UIContextMenuConfiguration?) -> Void
    ) {
      completionHandler(nil)
    }
  #endif
}

/// SwiftUI host for one sandboxed document.
@MainActor
struct RichWebView {
  let html: String
  let mode: RichWebMode
  var reloadToken = 0
  var zoom: Double = 1
  var scrollable = false
  var measures = true
  var scrollsHorizontally = false
  var title: String
  var onHeight: (Double) -> Void = { _ in }
  var onStatus: (RichWebStatus) -> Void = { _ in }
  var onLink: ((URL) -> Void)?

  var key: String { "\(reloadToken):\(html.hashValue):\(html.utf8.count)" }

  func makeCoordinator() -> RichWebCoordinator { RichWebCoordinator() }

  @MainActor
  private func make(_ coordinator: RichWebCoordinator) -> RichSandboxWebView {
    let web = RichWebFactory.webView(mode: mode)
    web.navigationDelegate = coordinator
    web.uiDelegate = coordinator
    #if os(macOS)
      web.setAccessibilityLabel(title)
    #else
      web.accessibilityLabel = title
    #endif
    update(web, coordinator)
    return web
  }

  @MainActor
  private func update(_ web: RichSandboxWebView, _ coordinator: RichWebCoordinator) {
    coordinator.onHeight = onHeight
    coordinator.onStatus = onStatus
    coordinator.onLink = onLink
    coordinator.measures = measures
    coordinator.continuous = mode == .interactive
    web.passesHorizontalScroll = !scrollsHorizontally
    web.passesScroll = !scrollable
    if coordinator.loadedKey != key {
      coordinator.load(html, key: key, into: web)
    }
    if mode == .drawing { coordinator.setZoom(zoom, in: web) }
  }

  @MainActor
  static func dismantle(_ web: RichSandboxWebView, _ coordinator: RichWebCoordinator) {
    coordinator.stop()
    web.stopLoading()
    web.navigationDelegate = nil
    web.uiDelegate = nil
  }
}

#if os(macOS)
  extension RichWebView: NSViewRepresentable {
    func makeNSView(context: Context) -> RichSandboxWebView { make(context.coordinator) }
    func updateNSView(_ web: RichSandboxWebView, context: Context) { update(web, context.coordinator) }
    static func dismantleNSView(_ web: RichSandboxWebView, coordinator: RichWebCoordinator) {
      dismantle(web, coordinator)
    }
  }
#else
  extension RichWebView: UIViewRepresentable {
    func makeUIView(context: Context) -> RichSandboxWebView { make(context.coordinator) }
    func updateUIView(_ web: RichSandboxWebView, context: Context) { update(web, context.coordinator) }
    static func dismantleUIView(_ web: RichSandboxWebView, coordinator: RichWebCoordinator) {
      dismantle(web, coordinator)
    }
  }
#endif
#endif
