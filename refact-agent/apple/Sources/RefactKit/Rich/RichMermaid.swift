import Foundation

/// Locates bundled Rich resources. The app target copies `mermaid.min.js`
/// (and its LICENSE) from the GUI's locked `node_modules/mermaid/dist` into
/// the main bundle; nothing is fetched at runtime.
enum RichResources {
  static var mermaidScriptURL: URL? {
    for bundle in [Bundle.main, Bundle(for: RichBundleToken.self)] {
      if let url = bundle.url(forResource: "mermaid.min", withExtension: "js")
        ?? bundle.url(forResource: "mermaid.min", withExtension: "js", subdirectory: "RichResources")
      {
        return url
      }
    }
    return nil
  }
}

private final class RichBundleToken {}

enum RichMermaidFailure: Error, Equatable, LocalizedError {
  case notBundled
  case unavailable
  case timeout
  case stopped
  case syntax(String)
  case output(String)

  var errorDescription: String? {
    switch self {
    case .notBundled: return "Mermaid renderer is not bundled with this build."
    case .unavailable: return "Diagrams can't be drawn on this device."
    case .timeout: return "Mermaid render timed out after 15 seconds."
    case .stopped: return "The diagram renderer stopped. Try again."
    case .syntax(let message): return message
    case .output(let message): return "Mermaid output could not be drawn: \(message)"
    }
  }
}

/// Diagram type from the first meaningful line, for labels and summaries.
enum RichMermaidKind {
  static func name(_ code: String) -> String {
    var inFrontmatter = false
    for raw in code.split(whereSeparator: \.isNewline) {
      let line = raw.trimmingCharacters(in: .whitespaces)
      if line == "---" {
        inFrontmatter.toggle()
        continue
      }
      if inFrontmatter || line.isEmpty || line.hasPrefix("%%") { continue }
      let word = line.split(whereSeparator: { $0 == " " || $0 == "\t" }).first.map(String.init) ?? ""
      let names: [String: String] = [
        "graph": "Flowchart", "flowchart": "Flowchart", "flowchart-elk": "Flowchart",
        "sequenceDiagram": "Sequence diagram", "classDiagram": "Class diagram",
        "classDiagram-v2": "Class diagram", "stateDiagram": "State diagram",
        "stateDiagram-v2": "State diagram", "erDiagram": "ER diagram", "journey": "User journey",
        "gantt": "Gantt chart", "pie": "Pie chart", "quadrantChart": "Quadrant chart",
        "requirementDiagram": "Requirement diagram", "gitGraph": "Git graph", "mindmap": "Mind map",
        "timeline": "Timeline", "sankey-beta": "Sankey diagram", "xychart-beta": "XY chart",
        "block-beta": "Block diagram", "packet-beta": "Packet diagram", "architecture-beta": "Architecture diagram",
        "kanban": "Kanban board", "C4Context": "C4 diagram", "radar-beta": "Radar chart",
      ]
      return names[word] ?? "Diagram"
    }
    return "Diagram"
  }
}

#if canImport(WebKit) && !os(watchOS)
import WebKit

/// Renders Mermaid offline in one hidden, isolated web view.
///
/// The page has `script-src 'none'`; Mermaid itself is injected as a
/// native user script (user scripts are not subject to the page CSP), so text
/// in a diagram can never run script even if it smuggled markup through.
/// Mermaid runs with `securityLevel: 'strict'`, its SVG is re-serialized as
/// XML, sanitized natively by `RichSVG`, and finally drawn in a separate web
/// view with page JavaScript disabled. Renders are serialized in the page so
/// `mermaid.initialize` (global theme state) can't race.
@MainActor
final class RichMermaidRenderer {
  static let shared = RichMermaidRenderer()
  static let timeout: UInt64 = 15_000_000_000

  private let scriptURL: URL?
  private var webView: WKWebView?
  private var coordinator: RichMermaidLoader?
  private var loading: Task<WKWebView, Error>?
  private var cache: [String: RichSVGDocument] = [:]
  private var cacheOrder: [String] = []

  init(scriptURL: URL? = RichResources.mermaidScriptURL) {
    self.scriptURL = scriptURL
  }

  func render(_ code: String, dark: Bool) async throws -> RichSVGDocument {
    let key = (dark ? "d\u{0}" : "l\u{0}") + code
    if let hit = cache[key] { return hit }
    let web = try await page()
    let value = try await call(web, code: code, dark: dark)
    guard let result = value as? [String: Any] else { throw RichMermaidFailure.output("no result") }
    if let message = result["error"] as? String {
      throw RichMermaidFailure.syntax(message.isEmpty ? "Mermaid could not parse this diagram." : message)
    }
    guard let svg = result["svg"] as? String else { throw RichMermaidFailure.output("no SVG") }
    switch RichSVG.sanitize(svg, allowForeignObject: true) {
    case .success(let document):
      remember(key, document)
      return document
    case .failure(let error):
      throw RichMermaidFailure.output(error.localizedDescription)
    }
  }

  private func remember(_ key: String, _ document: RichSVGDocument) {
    cache[key] = document
    cacheOrder.removeAll { $0 == key }
    cacheOrder.append(key)
    while cacheOrder.count > 48 { cache[cacheOrder.removeFirst()] = nil }
  }

  /// Tears the page down (timeouts, crashes); the next render starts fresh.
  func reset() {
    webView?.stopLoading()
    webView?.navigationDelegate = nil
    webView?.uiDelegate = nil
    webView = nil
    coordinator = nil
    loading?.cancel()
    loading = nil
  }

  private func page() async throws -> WKWebView {
    if let webView { return webView }
    if let loading { return try await loading.value }
    guard let scriptURL, let script = try? String(contentsOf: scriptURL, encoding: .utf8), !script.isEmpty else {
      throw RichMermaidFailure.notBundled
    }
    let loader = RichMermaidLoader { [weak self] in self?.reset() }
    coordinator = loader
    let bootstrap = Self.bootstrap
    let task = Task { @MainActor () throws -> WKWebView in
      let config = RichWebFactory.configuration(javaScript: true, lockdown: false)
      let content = config.userContentController
      content.addUserScript(WKUserScript(source: script, injectionTime: .atDocumentEnd, forMainFrameOnly: true, in: .page))
      content.addUserScript(WKUserScript(source: bootstrap, injectionTime: .atDocumentEnd, forMainFrameOnly: true, in: .page))
      let web = WKWebView(frame: CGRect(x: 0, y: 0, width: 1200, height: 900), configuration: config)
      web.isInspectable = false
      web.navigationDelegate = loader
      web.uiDelegate = loader
      try await loader.load(RichSandboxDocument.rendererShell(), into: web)
      let ready = try await web.callAsyncJavaScript(
        "return typeof window.__refactRenderMermaid === 'function';", arguments: [:], in: nil, contentWorld: .page)
      guard ready as? Bool == true else { throw RichMermaidFailure.notBundled }
      return web
    }
    loading = task
    do {
      let web = try await task.value
      webView = web
      loading = nil
      return web
    } catch {
      loading = nil
      coordinator = nil
      throw error
    }
  }

  private func call(_ web: WKWebView, code: String, dark: Bool) async throws -> Any? {
    let gate = RichOnce()
    return try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Any?, Error>) in
      Task { @MainActor in
        do {
          let value = try await web.callAsyncJavaScript(
            "return await window.__refactRenderMermaid(code, dark);", arguments: ["code": code, "dark": dark],
            in: nil, contentWorld: .page)
          if gate.claim() { continuation.resume(returning: value) }
        } catch {
          if gate.claim() { continuation.resume(throwing: self.webView == nil ? RichMermaidFailure.stopped : error) }
        }
      }
      Task { @MainActor in
        try? await Task.sleep(nanoseconds: Self.timeout)
        if gate.claim() {
          self.reset()
          continuation.resume(throwing: RichMermaidFailure.timeout)
        }
      }
    }
  }

  /// Theme values follow `MERMAID_THEME_TOKENS` fallbacks in `MermaidBlock.tsx`.
  static let bootstrap = """
    window.__refactRenderMermaid = (function () {
      var tail = Promise.resolve();
      var count = 0;
      var font = '-apple-system, BlinkMacSystemFont, "SF Pro Text", "Helvetica Neue", sans-serif';
      var dark = { primaryColor: '#1a1c22', primaryTextColor: '#f5f7fb', primaryBorderColor: '#343946', lineColor: '#8b93a3', secondaryColor: '#14161b', tertiaryColor: '#0c0d0f', nodeTextColor: '#f5f7fb', mainBkg: '#14161b', nodeBorder: '#343946', clusterBkg: '#1a1c22', clusterBorder: '#282d38', titleColor: '#f5f7fb', edgeLabelBackground: '#0c0d0f', noteBkgColor: '#1a1c22', noteTextColor: '#f5f7fb', noteBorderColor: '#343946' };
      var light = { primaryColor: '#eef1f5', primaryTextColor: '#1f2328', primaryBorderColor: '#c8d0dc', lineColor: '#5f6772', secondaryColor: '#f7f8fa', tertiaryColor: '#fcfcfd', nodeTextColor: '#1f2328', mainBkg: '#f7f8fa', nodeBorder: '#c8d0dc', clusterBkg: '#eef1f5', clusterBorder: '#d9dee7', titleColor: '#1f2328', edgeLabelBackground: '#fcfcfd', noteBkgColor: '#eef1f5', noteTextColor: '#1f2328', noteBorderColor: '#c8d0dc' };
      function config(isDark) {
        var vars = Object.assign({ fontFamily: font }, isDark ? dark : light);
        return { startOnLoad: false, securityLevel: 'strict', theme: isDark ? 'dark' : 'default', fontFamily: font, htmlLabels: false, themeVariables: vars,
          flowchart: { htmlLabels: false, curve: 'linear', nodeSpacing: 20, padding: 8, rankSpacing: 40, wrappingWidth: 240 } };
      }
      function cleanup(id) {
        ['d' + id, id].forEach(function (name) { var node = document.getElementById(name); if (node) node.remove(); });
      }
      return function (code, isDark) {
        var run = tail.then(function () {
          var id = 'refact-mermaid-' + (++count);
          mermaid.initialize(config(!!isDark));
          return mermaid.render(id, String(code)).then(function (out) {
            cleanup(id);
            var holder = document.createElement('div');
            holder.innerHTML = out.svg;
            var svg = holder.querySelector('svg');
            if (!svg) return { error: 'Mermaid produced no drawing.' };
            return { svg: new XMLSerializer().serializeToString(svg) };
          }, function (error) {
            cleanup(id);
            var message = error && (error.message || error.str) ? (error.message || error.str) : String(error);
            return { error: String(message).slice(0, 2000) };
          });
        });
        tail = run.then(function () {}, function () {});
        return run;
      };
    })();
    """
}

/// One-shot loader for the renderer page with the same deny-all policy as
/// `RichWebCoordinator`.
@MainActor
final class RichMermaidLoader: NSObject, WKNavigationDelegate, WKUIDelegate {
  private var continuation: CheckedContinuation<Void, Error>?
  private var allowInitial = false
  private let onTerminate: () -> Void

  init(onTerminate: @escaping () -> Void) {
    self.onTerminate = onTerminate
  }

  func load(_ html: String, into web: WKWebView) async throws {
    try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Void, Error>) in
      self.continuation = continuation
      allowInitial = true
      web.loadHTMLString(html, baseURL: nil)
    }
  }

  func webView(
    _ webView: WKWebView, decidePolicyFor navigationAction: WKNavigationAction,
    decisionHandler: @escaping @MainActor (WKNavigationActionPolicy) -> Void
  ) {
    if allowInitial, navigationAction.targetFrame?.isMainFrame == true,
      navigationAction.request.url?.absoluteString == "about:blank"
    {
      allowInitial = false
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

  func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
    continuation?.resume()
    continuation = nil
  }

  func webView(_ webView: WKWebView, didFail navigation: WKNavigation!, withError error: Error) {
    continuation?.resume(throwing: error)
    continuation = nil
  }

  func webView(_ webView: WKWebView, didFailProvisionalNavigation navigation: WKNavigation!, withError error: Error) {
    continuation?.resume(throwing: error)
    continuation = nil
  }

  func webViewWebContentProcessDidTerminate(_ webView: WKWebView) {
    continuation?.resume(throwing: RichMermaidFailure.stopped)
    continuation = nil
    onTerminate()
  }

  func webView(
    _ webView: WKWebView, createWebViewWith configuration: WKWebViewConfiguration,
    for navigationAction: WKNavigationAction, windowFeatures: WKWindowFeatures
  ) -> WKWebView? { nil }
}

/// Resume-once guard for racing a JavaScript call against a timeout.
@MainActor
final class RichOnce {
  private var done = false
  func claim() -> Bool {
    if done { return false }
    done = true
    return true
  }
}
#endif
