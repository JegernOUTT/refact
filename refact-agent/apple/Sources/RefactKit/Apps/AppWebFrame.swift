#if canImport(WebKit) && !os(watchOS)
  import SwiftUI
  import WebKit
  #if canImport(AppKit)
    import AppKit
  #elseif canImport(UIKit)
    import UIKit
  #endif

  /// Navigation rules for app documents: exactly one host-initiated load of the
  /// generated document, nothing else (no links, redirects, reloads, popups,
  /// subframes or downloads).
  enum AppWebPolicy {
    static func allows(url: URL?, isMainFrame: Bool, initialPending: Bool) -> Bool {
      guard isMainFrame, initialPending else { return false }
      return url == nil || url?.absoluteString == "about:blank"
    }

    /// Defense in depth beneath the document CSP: block every network or file load.
    static let contentRules = """
      [{"trigger":{"url-filter":".*"},"action":{"type":"block"}},\
      {"trigger":{"url-filter":"^about:"},"action":{"type":"ignore-previous-rules"}},\
      {"trigger":{"url-filter":"^data:"},"action":{"type":"ignore-previous-rules"}},\
      {"trigger":{"url-filter":"^blob:"},"action":{"type":"ignore-previous-rules"}}]
      """
  }

  private final class AppMessagePort: NSObject, WKScriptMessageHandler {
    weak var frame: AppWebFrame?
    init(frame: AppWebFrame) { self.frame = frame }
    func userContentController(
      _ controller: WKUserContentController, didReceive message: WKScriptMessage
    ) {
      guard message.name == AppDocumentBuilder.portName, message.frameInfo.isMainFrame,
        let text = message.body as? String
      else { return }
      MainActor.assumeIsolated { frame?.received(text) }
    }
  }

  #if canImport(AppKit)
    final class AppWKWebView: WKWebView {
      var onFocusChange: ((Bool) -> Void)?
      override func becomeFirstResponder() -> Bool {
        let accepted = super.becomeFirstResponder()
        if accepted { onFocusChange?(true) }
        return accepted
      }
      override func resignFirstResponder() -> Bool {
        let resigned = super.resignFirstResponder()
        if resigned { onFocusChange?(false) }
        return resigned
      }
    }
  #else
    final class AppWKWebView: WKWebView {
      var onFocusChange: ((Bool) -> Void)?
    }
  #endif

  /// One isolated WebKit view hosting a generated app document.
  @MainActor
  final class AppWebFrame: NSObject, WKNavigationDelegate, WKUIDelegate {
    let webView: AppWKWebView
    var onMessage: ((String) -> Void)?
    var onFocusChange: ((Bool) -> Void)?
    var onTerminated: (() -> Void)?
    var onBlockedNavigation: ((URL?) -> Void)?
    private var initialPending = false
    private var tornDown = false
    private static var compiledRules: WKContentRuleList?

    override init() {
      let configuration = WKWebViewConfiguration()
      configuration.websiteDataStore = .nonPersistent()
      configuration.preferences.javaScriptCanOpenWindowsAutomatically = false
      configuration.preferences.isElementFullscreenEnabled = false
      configuration.defaultWebpagePreferences.allowsContentJavaScript = true
      // Lockdown mode removes WebRTC, JIT and other network or exploit surfaces.
      configuration.defaultWebpagePreferences.isLockdownModeEnabled = true
      configuration.mediaTypesRequiringUserActionForPlayback = .all
      configuration.allowsAirPlayForMediaPlayback = false
      configuration.upgradeKnownHostsToHTTPS = true
      #if os(iOS)
        configuration.allowsInlineMediaPlayback = true
        configuration.allowsPictureInPictureMediaPlayback = false
        configuration.dataDetectorTypes = []
      #endif
      webView = AppWKWebView(frame: .zero, configuration: configuration)
      super.init()
      configuration.userContentController.add(
        AppMessagePort(frame: self), contentWorld: .page, name: AppDocumentBuilder.portName)
      webView.navigationDelegate = self
      webView.uiDelegate = self
      webView.allowsLinkPreview = false
      webView.allowsBackForwardNavigationGestures = false
      webView.isInspectable = false
      webView.onFocusChange = { [weak self] focused in self?.onFocusChange?(focused) }
      #if os(iOS)
        webView.isOpaque = false
        webView.backgroundColor = .clear
        webView.scrollView.contentInsetAdjustmentBehavior = .never
      #endif
      webView.appsSetIdentity("refact-app-frame", label: nil)
    }

    /// Compiled network-blocking rules; failures are not cached so a retry recompiles.
    static func rules() async throws -> WKContentRuleList {
      if let compiledRules { return compiledRules }
      let compiled = try await WKContentRuleListStore.default().compileContentRuleList(
        forIdentifier: "refact-app-isolation-v2", encodedContentRuleList: AppWebPolicy.contentRules)
      guard let list = compiled else {
        throw AppBridgeError(
          code: "isolation", message: "App network isolation rules could not be compiled.")
      }
      compiledRules = list
      return list
    }

    /// Loads the generated document once; later navigations are refused. Fails
    /// closed: without the isolation rules nothing is loaded.
    func load(_ html: String, title: String) async throws {
      let rules = try await Self.rules()
      guard !tornDown, !Task.isCancelled else { throw CancellationError() }
      webView.configuration.userContentController.removeAllContentRuleLists()
      webView.configuration.userContentController.add(rules)
      webView.appsSetIdentity("refact-app-frame", label: title)
      initialPending = true
      webView.loadHTMLString(html, baseURL: nil)
    }

    /// Delivers one serialized host envelope to the SDK receiver.
    func deliver(_ text: String) -> Bool {
      guard !tornDown else { return false }
      webView.callAsyncJavaScript(
        "window.\(AppDocumentBuilder.receiverName)(m)", arguments: ["m": text], in: nil, in: .page,
        completionHandler: nil)
      return true
    }

    func received(_ text: String) { onMessage?(text) }

    func tearDown() {
      tornDown = true
      webView.stopLoading()
      webView.configuration.userContentController.removeAllScriptMessageHandlers()
      webView.navigationDelegate = nil
      webView.uiDelegate = nil
      onMessage = nil
      onFocusChange = nil
      onTerminated = nil
      onBlockedNavigation = nil
      webView.onFocusChange = nil
    }

    // MARK: Navigation lock-down

    func webView(
      _ webView: WKWebView, decidePolicyFor navigationAction: WKNavigationAction,
      preferences: WKWebpagePreferences
    ) async -> (WKNavigationActionPolicy, WKWebpagePreferences) {
      let main = navigationAction.targetFrame?.isMainFrame ?? false
      if AppWebPolicy.allows(
        url: navigationAction.request.url, isMainFrame: main, initialPending: initialPending)
      {
        initialPending = false
        preferences.isLockdownModeEnabled = true
        preferences.allowsContentJavaScript = true
        return (.allow, preferences)
      }
      onBlockedNavigation?(navigationAction.request.url)
      return (.cancel, preferences)
    }

    func webView(
      _ webView: WKWebView, decidePolicyFor navigationResponse: WKNavigationResponse
    ) async -> WKNavigationResponsePolicy {
      navigationResponse.canShowMIMEType ? .allow : .cancel
    }

    func webViewWebContentProcessDidTerminate(_ webView: WKWebView) { onTerminated?() }

    // MARK: UI lock-down (no popups, dialogs, devices or file access)

    func webView(
      _ webView: WKWebView, createWebViewWith configuration: WKWebViewConfiguration,
      for navigationAction: WKNavigationAction, windowFeatures: WKWindowFeatures
    ) -> WKWebView? {
      onBlockedNavigation?(navigationAction.request.url)
      return nil
    }

    func webView(
      _ webView: WKWebView, runJavaScriptAlertPanelWithMessage message: String,
      initiatedByFrame frame: WKFrameInfo
    ) async {}

    func webView(
      _ webView: WKWebView, runJavaScriptConfirmPanelWithMessage message: String,
      initiatedByFrame frame: WKFrameInfo
    ) async -> Bool { false }

    func webView(
      _ webView: WKWebView, runJavaScriptTextInputPanelWithPrompt prompt: String,
      defaultText: String?,
      initiatedByFrame frame: WKFrameInfo
    ) async -> String? { nil }

    func webView(
      _ webView: WKWebView, decideMediaCapturePermissionsFor origin: WKSecurityOrigin,
      initiatedBy frame: WKFrameInfo, type: WKMediaCaptureType
    ) async -> WKPermissionDecision { .deny }

    #if os(macOS)
      func webView(
        _ webView: WKWebView, runOpenPanelWith parameters: WKOpenPanelParameters,
        initiatedByFrame frame: WKFrameInfo
      ) async -> [URL]? { nil }
    #endif
  }

  extension WKWebView {
    fileprivate func appsSetIdentity(_ identifier: String, label: String?) {
      #if canImport(AppKit)
        setAccessibilityIdentifier(identifier)
        if let label { setAccessibilityLabel(label) }
      #else
        accessibilityIdentifier = identifier
        if let label { accessibilityLabel = label }
      #endif
    }
  }

  #if canImport(AppKit)
    struct AppWebViewHost: NSViewRepresentable {
      let frame: AppWebFrame
      func makeNSView(context: Context) -> AppWKWebView { frame.webView }
      func updateNSView(_ view: AppWKWebView, context: Context) {}
    }
  #else
    struct AppWebViewHost: UIViewRepresentable {
      let frame: AppWebFrame
      func makeUIView(context: Context) -> AppWKWebView { frame.webView }
      func updateUIView(_ view: AppWKWebView, context: Context) {}
    }
  #endif
#endif
