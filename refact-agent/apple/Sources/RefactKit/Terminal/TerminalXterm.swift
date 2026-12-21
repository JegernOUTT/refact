#if canImport(WebKit) && !os(watchOS)
import Network
import SwiftUI
import WebKit

/// The locked xterm.js build shipped as flat `Bundle.main` resources.
struct TerminalXtermResources: Equatable, Sendable {
  let xterm: String
  let css: String
  let search: String?
  let unicode11: String?

  static func load(from bundle: Bundle = .main) -> TerminalXtermResources? {
    func read(_ name: String, _ ext: String) -> String? {
      guard let url = bundle.url(forResource: name, withExtension: ext),
        let text = try? String(contentsOf: url, encoding: .utf8), !text.isEmpty
      else { return nil }
      return text
    }
    guard let xterm = read("xterm", "js"), let css = read("xterm", "css") else { return nil }
    return TerminalXtermResources(
      xterm: xterm, css: css, search: read("addon-search", "js"), unicode11: read("addon-unicode11", "js"))
  }

  @MainActor private static var cache: TerminalXtermResources??

  @MainActor static var main: TerminalXtermResources? {
    if let cache { return cache }
    let loaded = load()
    cache = .some(loaded)
    return loaded
  }
}

/// Static page and bootstrap for the emulator. Terminal output never becomes markup: it is
/// only passed as a JavaScript call argument to `term.write`, which renders it as text.
enum TerminalXtermDocument {
  static let handlerName = "refactTerminal"
  static let contentSecurityPolicy =
    "default-src 'none'; style-src 'unsafe-inline'; img-src data:; base-uri 'none'; form-action 'none'"

  static func html(css: String) -> String {
    let safeCSS = css.replacingOccurrences(of: "</", with: "<\\/")
    return """
      <!doctype html><html><head><meta charset="utf-8">
      <meta http-equiv="Content-Security-Policy" content="\(contentSecurityPolicy)">
      <meta name="viewport" content="width=device-width,initial-scale=1,maximum-scale=1,user-scalable=no">
      <style>\(safeCSS)
      html,body{margin:0;padding:0;height:100%;overflow:hidden;background:transparent;-webkit-user-select:none}
      #terminal{position:absolute;top:4px;left:6px;right:2px;bottom:2px}
      </style></head><body><div id="terminal"></div></body></html>
      """
  }

  struct Theme: Equatable, Sendable {
    let background, foreground, accent, muted, faint, red, green, yellow, cyan, magenta: String

    static let dark = Theme(
      background: "#0c0d0f", foreground: "#f5f7fb", accent: "#7aa2f7", muted: "#8b93a3", faint: "#5c6370",
      red: "#f7768e", green: "#9ece6a", yellow: "#e0af68", cyan: "#7dcfff", magenta: "#bb9af7")
    static let light = Theme(
      background: "#fcfcfd", foreground: "#1f2328", accent: "#2f6feb", muted: "#5f6772", faint: "#8c959f",
      red: "#cf222e", green: "#1a7f37", yellow: "#9a6700", cyan: "#1b7c83", magenta: "#8250df")

    /// Same palette mapping as `TerminalSession.tsx`.
    var json: [String: String] {
      [
        "background": background, "foreground": foreground, "cursor": accent, "cursorAccent": background,
        "selectionBackground": accent, "selectionForeground": background, "selectionInactiveBackground": muted,
        "black": background, "red": red, "green": green, "yellow": yellow, "blue": accent, "magenta": magenta,
        "cyan": cyan, "white": foreground, "brightBlack": faint, "brightRed": red, "brightGreen": green,
        "brightYellow": yellow, "brightBlue": accent, "brightMagenta": magenta, "brightCyan": cyan,
        "brightWhite": foreground,
      ]
    }
  }

  static func options(readOnly: Bool, dark: Bool, mac: Bool, fontSize: Double) -> String {
    let object: [String: Any] = [
      "readOnly": readOnly, "mac": mac, "fontSize": fontSize,
      "fontFamily": "ui-monospace, SFMono-Regular, Menlo, monospace",
      "theme": (dark ? Theme.dark : Theme.light).json,
    ]
    let data = (try? JSONSerialization.data(withJSONObject: object, options: [.sortedKeys])) ?? Data("{}".utf8)
    return String(decoding: data, as: UTF8.self)
  }

  /// Mirrors the web `TerminalSession` setup without fit, clipboard, links or WebGL addons.
  static func bootstrap(options: String) -> String {
    """
    (function () {
      'use strict';
      var opts = \(options);
      function post(m) { try { window.webkit.messageHandlers.\(handlerName).postMessage(m); } catch (e) {} }
      function pick(v, name) { return v && typeof v[name] === 'function' ? v[name] : (typeof v === 'function' ? v : null); }
      var T = pick(window.Terminal, 'Terminal');
      if (!T) { post({ type: 'error', message: 'xterm.js is not available' }); return; }
      var HIDE = '\\u001b[?25l';
      var term = new T({
        allowProposedApi: true, convertEol: opts.readOnly, cursorBlink: !opts.readOnly,
        cursorInactiveStyle: opts.readOnly ? 'none' : 'outline', disableStdin: true,
        fontFamily: opts.fontFamily, fontSize: opts.fontSize, lineHeight: 1.2, macOptionIsMeta: true,
        scrollback: 5000, theme: opts.theme,
        linkHandler: { activate: function () {}, allowNonHttpProtocols: false }
      });
      var S = pick(window.SearchAddon, 'SearchAddon');
      var U = pick(window.Unicode11Addon, 'Unicode11Addon');
      var search = null;
      if (S) { search = new S(); term.loadAddon(search); }
      if (U) { term.loadAddon(new U()); term.unicode.activeVersion = '11'; }
      term.attachCustomKeyEventHandler(function (ev) {
        if (ev.type !== 'keydown') return true;
        var primary = opts.mac ? ev.metaKey : ev.ctrlKey;
        var key = String(ev.key || '').toLowerCase();
        if (key === 'c' && primary && !ev.altKey) {
          if (!(ev.shiftKey || opts.mac) && !term.hasSelection()) return true;
          return false;
        }
        if (key === 'v' && primary && !ev.altKey) return false;
        if (key === 'f' && primary && (ev.shiftKey || opts.mac)) { post({ type: 'find' }); return false; }
        return true;
      });
      term.onData(function (d) { post({ type: 'data', data: d }); });
      term.onBinary(function (d) { post({ type: 'data', data: d }); });
      var el = document.getElementById('terminal');
      term.open(el);
      if (opts.readOnly) term.write(HIDE);
      function metrics() {
        var core = term._core, dims = core && core._renderService && core._renderService.dimensions;
        var cell = dims && dims.css && dims.css.cell;
        var r = el.getBoundingClientRect();
        post({ type: 'metrics', width: r.width, height: r.height,
          cellWidth: cell && cell.width > 0 ? cell.width : 0, cellHeight: cell && cell.height > 0 ? cell.height : 0 });
      }
      if (typeof ResizeObserver === 'function') new ResizeObserver(metrics).observe(el);
      window.addEventListener('resize', metrics);
      if (document.fonts && document.fonts.ready) document.fonts.ready.then(metrics);
      if (search && search.onDidChangeResults) {
        search.onDidChangeResults(function (e) { post({ type: 'results', index: e.resultIndex, count: e.resultCount }); });
      }
      var find = { caseSensitive: false, regex: false, decorations: {
        matchBackground: '#e0af6855', activeMatchBackground: '#e0af68', matchOverviewRuler: '#e0af68',
        activeMatchColorOverviewRuler: '#ff9e64' } };
      window.__refactTerminal = Object.freeze({
        write: function (text) { term.write(String(text)); },
        reset: function (text) { term.reset(); if (opts.readOnly) term.write(HIDE); term.write(String(text)); },
        resize: function (rows, cols) {
          if (rows > 0 && cols > 0 && (rows !== term.rows || cols !== term.cols)) term.resize(cols, rows);
        },
        setInput: function (on) { term.options.disableStdin = !on; },
        focus: function () { term.focus(); },
        find: function (query, back, incremental) {
          if (!search) return false;
          var o = Object.assign({ incremental: !!incremental }, find);
          return back ? search.findPrevious(String(query), o) : search.findNext(String(query), o);
        },
        clearFind: function () { if (search) search.clearDecorations(); term.clearSelection(); },
        theme: function (t) { term.options.theme = t; }
      });
      post({ type: 'ready' });
      metrics();
    })();
    """
  }
}

/// Sandboxed WebKit host for one emulator page: its own non-persistent store, a dead proxy,
/// no navigation, no windows, no permissions, no inspection.
@MainActor final class TerminalXtermBridge: NSObject, WKNavigationDelegate, WKUIDelegate {
  let webView: WKWebView
  weak var controller: TerminalController?
  var onFind: () -> Void = {}
  var onResults: (Int, Int) -> Void = { _, _ in }
  var onFailure: (String?) -> Void = { _ in }

  private let resources: TerminalXtermResources
  private let readOnly: Bool
  private var dark: Bool
  private var allowInitialLoad = false
  private(set) var ready = false
  private var sessionID: String?
  private var cursor: TerminalReplay.Cursor?
  private var writable: Bool?
  private var grid: [Int]?

  static var deadProxy: ProxyConfiguration {
    var proxy = ProxyConfiguration(httpCONNECTProxy: .hostPort(host: "127.0.0.1", port: 9))
    proxy.allowFailover = false
    return proxy
  }

  init(resources: TerminalXtermResources, readOnly: Bool, dark: Bool) {
    self.resources = resources
    self.readOnly = readOnly
    self.dark = dark
    let config = WKWebViewConfiguration()
    let store = WKWebsiteDataStore.nonPersistent()
    store.proxyConfigurations = [Self.deadProxy]
    config.websiteDataStore = store
    config.defaultWebpagePreferences.allowsContentJavaScript = true
    config.preferences.javaScriptCanOpenWindowsAutomatically = false
    config.preferences.isFraudulentWebsiteWarningEnabled = false
    config.preferences.isElementFullscreenEnabled = false
    config.mediaTypesRequiringUserActionForPlayback = .all
    config.allowsAirPlayForMediaPlayback = false
    config.upgradeKnownHostsToHTTPS = false
    #if os(iOS)
      config.allowsPictureInPictureMediaPlayback = false
      config.dataDetectorTypes = []
    #endif
    #if os(macOS)
      let mac = true
    #else
      let mac = ProcessInfo.processInfo.isiOSAppOnMac
    #endif
    let content = config.userContentController
    for script in [resources.xterm, resources.unicode11, resources.search].compactMap({ $0 }) {
      content.addUserScript(
        WKUserScript(source: script, injectionTime: .atDocumentEnd, forMainFrameOnly: true, in: .page))
    }
    let options = TerminalXtermDocument.options(
      readOnly: readOnly, dark: dark, mac: mac, fontSize: Double(TerminalGrid.fontSize))
    content.addUserScript(
      WKUserScript(
        source: TerminalXtermDocument.bootstrap(options: options), injectionTime: .atDocumentEnd,
        forMainFrameOnly: true, in: .page))
    webView = WKWebView(frame: CGRect(x: 0, y: 0, width: 640, height: 320), configuration: config)
    super.init()
    content.add(TerminalScriptProxy(self), contentWorld: .page, name: TerminalXtermDocument.handlerName)
    webView.navigationDelegate = self
    webView.uiDelegate = self
    webView.allowsLinkPreview = false
    webView.allowsBackForwardNavigationGestures = false
    webView.isInspectable = false
    #if os(macOS)
      webView.allowsMagnification = false
      webView.setValue(false, forKey: "drawsBackground")
    #else
      webView.isOpaque = false
      webView.backgroundColor = .clear
      webView.scrollView.backgroundColor = .clear
      webView.scrollView.isScrollEnabled = false
      webView.scrollView.bounces = false
      webView.scrollView.contentInsetAdjustmentBehavior = .never
      webView.accessibilityIdentifier = "terminal-emulator"
    #endif
    load()
  }

  func teardown() {
    webView.configuration.userContentController.removeAllScriptMessageHandlers()
    webView.stopLoading()
    webView.navigationDelegate = nil
    webView.uiDelegate = nil
  }

  private func load() {
    ready = false
    cursor = nil
    writable = nil
    grid = nil
    allowInitialLoad = true
    webView.loadHTMLString(TerminalXtermDocument.html(css: resources.css), baseURL: nil)
  }

  /// Pushes whatever the active session produced since the last call.
  func sync(sessionID: String?, replay: TerminalReplay?, writable: Bool, dark: Bool) {
    guard ready else { return }
    if dark != self.dark {
      self.dark = dark
      call("window.__refactTerminal.theme(t)", ["t": (dark ? TerminalXtermDocument.Theme.dark : .light).json])
    }
    if sessionID != self.sessionID {
      self.sessionID = sessionID
      cursor = nil
      grid = nil
    }
    let update = replay?.since(cursor) ?? (cursor == nil ? .reset("") : nil)
    cursor = replay?.end
    switch update {
    case .append(let text)?: call("window.__refactTerminal.write(text)", ["text": text])
    case .reset(let text)?: call("window.__refactTerminal.reset(text)", ["text": text])
    case nil: break
    }
    let input = writable && !readOnly
    if input != self.writable {
      self.writable = input
      call("window.__refactTerminal.setInput(on)", ["on": input])
      if input { focus() }
    }
  }

  func focus() { call("window.__refactTerminal.focus()", [:]) }

  func find(_ query: String, backwards: Bool = false, incremental: Bool = false) {
    guard !query.isEmpty else { return clearFind() }
    call(
      "return window.__refactTerminal.find(q, back, inc)", ["q": query, "back": backwards, "inc": incremental])
  }

  func clearFind() { call("window.__refactTerminal.clearFind()", [:]) }

  private func call(_ body: String, _ arguments: [String: Any]) {
    guard ready else { return }
    webView.callAsyncJavaScript(body, arguments: arguments, in: nil, in: .page) { _ in }
  }

  fileprivate func receive(_ body: Any) {
    guard let message = TerminalBridgeMessage.parse(body) else { return }
    switch message {
    case .ready:
      ready = true
      onFailure(nil)
      controller?.emulatorAttached()
    case .data(let chars):
      controller?.send(chars)
    case .metrics(let width, let height, let cellWidth, let cellHeight):
      guard let fit = TerminalFit.grid(width: width, height: height, cellWidth: cellWidth, cellHeight: cellHeight)
      else { return }
      let size = [fit.rows, fit.cols]
      if size != grid {
        grid = size
        call("window.__refactTerminal.resize(r, c)", ["r": fit.rows, "c": fit.cols])
      }
      controller?.resize(rows: fit.rows, cols: fit.cols)
    case .find:
      onFind()
    case .results(let index, let count):
      onResults(index, count)
    case .failed(let message):
      onFailure(message)
    }
  }

  func webView(
    _ webView: WKWebView, decidePolicyFor navigationAction: WKNavigationAction,
    decisionHandler: @escaping @MainActor (WKNavigationActionPolicy) -> Void
  ) {
    if allowInitialLoad, navigationAction.targetFrame?.isMainFrame == true,
      navigationAction.request.url?.absoluteString == "about:blank"
    {
      allowInitialLoad = false
      decisionHandler(.allow)
    } else {
      decisionHandler(.cancel)
    }
  }

  func webView(
    _ webView: WKWebView, didReceive challenge: URLAuthenticationChallenge,
    completionHandler: @escaping @MainActor (URLSession.AuthChallengeDisposition, URLCredential?) -> Void
  ) {
    completionHandler(.cancelAuthenticationChallenge, nil)
  }

  func webView(
    _ webView: WKWebView, createWebViewWith configuration: WKWebViewConfiguration,
    for navigationAction: WKNavigationAction, windowFeatures: WKWindowFeatures
  ) -> WKWebView? { nil }

  func webView(
    _ webView: WKWebView, requestMediaCapturePermissionFor origin: WKSecurityOrigin,
    initiatedByFrame frame: WKFrameInfo, type: WKMediaCaptureType,
    decisionHandler: @escaping @MainActor (WKPermissionDecision) -> Void
  ) {
    decisionHandler(.deny)
  }

  func webView(_ webView: WKWebView, didFail navigation: WKNavigation!, withError error: Error) {
    onFailure(error.localizedDescription)
  }

  func webView(
    _ webView: WKWebView, didFailProvisionalNavigation navigation: WKNavigation!, withError error: Error
  ) {
    onFailure(error.localizedDescription)
  }

  /// A crashed page is rebuilt and replays the session from the retained output.
  func webViewWebContentProcessDidTerminate(_ webView: WKWebView) {
    load()
  }
}

/// Breaks the retain cycle between the content controller and the bridge.
private final class TerminalScriptProxy: NSObject, WKScriptMessageHandler {
  weak var bridge: TerminalXtermBridge?
  init(_ bridge: TerminalXtermBridge) { self.bridge = bridge }

  func userContentController(_ controller: WKUserContentController, didReceive message: WKScriptMessage) {
    guard message.frameInfo.isMainFrame else { return }
    let body = message.body
    MainActor.assumeIsolated { bridge?.receive(body) }
  }
}

/// The active session rendered by xterm.js, with a native find bar.
struct TerminalEmulatorView: View {
  @ObservedObject var controller: TerminalController
  let resources: TerminalXtermResources
  @Binding var searching: Bool
  @Environment(\.colorScheme) private var colorScheme
  @State private var query = ""
  @State private var results: (index: Int, count: Int)?
  @State private var failure: String?
  @State private var bridge: TerminalXtermBridge?
  @FocusState private var searchFocused: Bool

  var body: some View {
    ZStack(alignment: .topTrailing) {
      TerminalWebHost(
        controller: controller, resources: resources, dark: colorScheme == .dark,
        bridge: $bridge, onFind: { searching = true }, onResults: { results = ($0, $1) },
        onFailure: { failure = $0 })
      if searching { findBar }
      if let failure {
        Label(failure, systemImage: "exclamationmark.triangle")
          .font(.caption2).foregroundStyle(.red).padding(6)
      }
    }
    .onChange(of: searching) { _, open in
      if open { searchFocused = true } else { closeFind() }
    }
  }

  private var findBar: some View {
    HStack(spacing: 4) {
      TextField("Find", text: $query)
        .textFieldStyle(.roundedBorder)
        .font(.caption)
        .frame(maxWidth: 180)
        .autocorrectionDisabled()
        #if os(iOS)
          .textInputAutocapitalization(.never)
        #endif
        .focused($searchFocused)
        .onChange(of: query) { _, value in
          if value.isEmpty { results = nil }
          bridge?.find(value, incremental: true)
        }
        .onSubmit { bridge?.find(query) }
        .onKeyPress(.escape) {
          searching = false
          return .handled
        }
        .accessibilityLabel("Find in terminal")
        .accessibilityIdentifier("terminal-find")
      if let results, !query.isEmpty {
        Text(results.count == 0 ? "No results" : "\(max(results.index + 1, 0))/\(results.count)")
          .font(.caption2).foregroundStyle(.secondary).monospacedDigit()
      }
      Button { bridge?.find(query, backwards: true) } label: { Image(systemName: "chevron.up") }
        .accessibilityLabel("Previous match")
      Button { bridge?.find(query) } label: { Image(systemName: "chevron.down") }
        .accessibilityLabel("Next match")
      Button { searching = false } label: { Image(systemName: "xmark") }
        .accessibilityLabel("Close find")
    }
    .buttonStyle(.borderless)
    .padding(6)
    .background(.regularMaterial, in: RoundedRectangle(cornerRadius: 6))
    .padding(6)
  }

  private func closeFind() {
    results = nil
    bridge?.clearFind()
    bridge?.focus()
  }
}

#if os(macOS)
  private typealias TerminalHostBase = NSViewRepresentable
#else
  private typealias TerminalHostBase = UIViewRepresentable
#endif

private struct TerminalWebHost: TerminalHostBase {
  let controller: TerminalController
  let resources: TerminalXtermResources
  let dark: Bool
  @Binding var bridge: TerminalXtermBridge?
  let onFind: () -> Void
  let onResults: (Int, Int) -> Void
  let onFailure: (String?) -> Void

  final class Coordinator {
    var bridge: TerminalXtermBridge?
  }

  func makeCoordinator() -> Coordinator { Coordinator() }

  @MainActor private func make(_ context: Context) -> WKWebView {
    let bridge = TerminalXtermBridge(
      resources: resources, readOnly: controller.active?.tty == false, dark: dark)
    bridge.controller = controller
    context.coordinator.bridge = bridge
    DispatchQueue.main.async { self.bridge = bridge }
    return bridge.webView
  }

  @MainActor private func update(_ context: Context) {
    guard let bridge = context.coordinator.bridge else { return }
    bridge.onFind = onFind
    bridge.onResults = onResults
    bridge.onFailure = onFailure
    bridge.sync(
      sessionID: controller.tabs.activeID, replay: controller.activeReplay, writable: controller.writable,
      dark: dark)
  }

  @MainActor private static func dismantle(_ coordinator: Coordinator) {
    coordinator.bridge?.teardown()
    coordinator.bridge = nil
  }

  #if os(macOS)
    func makeNSView(context: Context) -> WKWebView { make(context) }
    func updateNSView(_ view: WKWebView, context: Context) { update(context) }
    static func dismantleNSView(_ view: WKWebView, coordinator: Coordinator) { dismantle(coordinator) }
  #else
    func makeUIView(context: Context) -> WKWebView { make(context) }
    func updateUIView(_ view: WKWebView, context: Context) { update(context) }
    static func dismantleUIView(_ view: WKWebView, coordinator: Coordinator) { dismantle(coordinator) }
  #endif
}
#endif
