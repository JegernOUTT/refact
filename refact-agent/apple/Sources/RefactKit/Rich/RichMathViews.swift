#if canImport(WebKit) && !os(watchOS)
import SwiftUI
import WebKit

/// Typesets TeX offline with the bundled KaTeX in one hidden page.
///
/// The page has `script-src 'none'`; KaTeX is injected as a native user
/// script and called natively, so no page script and no message handler
/// exist. Options are `trust: false` with bounded expansion and size; the
/// HTML+MathML result is checked by `RichMath.isSafeOutput` and shown in a
/// separate web view with JavaScript disabled.
@MainActor
final class RichMathRenderer {
  static let shared = RichMathRenderer()
  static let timeout: UInt64 = 5_000_000_000

  private let scriptURL: URL?
  private var webView: WKWebView?
  private var coordinator: RichMermaidLoader?
  private var loading: Task<WKWebView, Error>?
  private var cache: [String: Result<String, RichMathFailure>] = [:]
  private var cacheOrder: [String] = []

  init(scriptURL: URL? = RichMathResources.scriptURL) {
    self.scriptURL = scriptURL
  }

  func render(_ tex: String, display: Bool) async throws -> String {
    let source = tex.trimmingCharacters(in: .whitespacesAndNewlines)
    guard source.count <= RichMath.maxSourceLength else { throw RichMathFailure.tooLarge }
    let key = RichMath.cacheKey(source, display: display)
    if let hit = cache[key] { return try hit.get() }
    let web = try await page()
    let value = try await call(web, tex: source, display: display)
    let result: Result<String, RichMathFailure>
    if let dict = value as? [String: Any], let html = dict["html"] as? String {
      result = RichMath.isSafeOutput(html) ? .success(html) : .failure(.output("unexpected markup"))
    } else if let dict = value as? [String: Any], let message = dict["error"] as? String {
      result = .failure(.syntax(message.isEmpty ? "KaTeX could not parse this formula." : message))
    } else {
      result = .failure(.output("no result"))
    }
    remember(key, result)
    return try result.get()
  }

  private func remember(_ key: String, _ result: Result<String, RichMathFailure>) {
    cache[key] = result
    cacheOrder.removeAll { $0 == key }
    cacheOrder.append(key)
    while cacheOrder.count > 256 { cache[cacheOrder.removeFirst()] = nil }
  }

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
      throw RichMathFailure.notBundled
    }
    let loader = RichMermaidLoader { [weak self] in self?.reset() }
    coordinator = loader
    let task = Task { @MainActor () throws -> WKWebView in
      let config = RichWebFactory.configuration(javaScript: true, lockdown: false)
      config.userContentController.addUserScript(
        WKUserScript(source: script, injectionTime: .atDocumentEnd, forMainFrameOnly: true, in: .page))
      let web = WKWebView(frame: CGRect(x: 0, y: 0, width: 800, height: 600), configuration: config)
      web.isInspectable = false
      web.navigationDelegate = loader
      web.uiDelegate = loader
      try await loader.load(RichSandboxDocument.rendererShell(), into: web)
      let ready = try await web.callAsyncJavaScript(
        "return typeof katex === 'object' && typeof katex.renderToString === 'function';",
        arguments: [:], in: nil, contentWorld: .page)
      guard ready as? Bool == true else { throw RichMathFailure.notBundled }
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

  static let renderScript = """
    try { return { html: katex.renderToString(String(tex), options) }; }
    catch (e) { return { error: String(e && e.message ? e.message : e).slice(0, 500) }; }
    """

  private func call(_ web: WKWebView, tex: String, display: Bool) async throws -> Any? {
    let gate = RichOnce()
    return try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Any?, Error>) in
      Task { @MainActor in
        do {
          let value = try await web.callAsyncJavaScript(
            Self.renderScript, arguments: ["tex": tex, "options": RichMath.options(display: display)],
            in: nil, contentWorld: .page)
          if gate.claim() { continuation.resume(returning: value) }
        } catch {
          if gate.claim() { continuation.resume(throwing: self.webView == nil ? RichMathFailure.stopped : error) }
        }
      }
      Task { @MainActor in
        try? await Task.sleep(nanoseconds: Self.timeout)
        if gate.claim() {
          self.reset()
          continuation.resume(throwing: RichMathFailure.timeout)
        }
      }
    }
  }
}

enum RichMathMetrics {
  #if os(macOS)
    static let baseFontSize: CGFloat = 13
  #else
    static let baseFontSize: CGFloat = 17
  #endif
}

/// Display math (`$$…$$`, `\[…\]`): KaTeX in a script-free web view with
/// selectable output; the TeX source is shown while typesetting, when KaTeX
/// is missing, and (in red, error as tooltip, like the web) on parse errors.
struct RichMathBlock: View {
  let tex: String
  @ScaledMetric(relativeTo: .body) private var fontSize: CGFloat = RichMathMetrics.baseFontSize
  @State private var document: String?
  @State private var failure: RichMathFailure?
  @State private var height: Double = 36

  var body: some View {
    HStack(spacing: 4) {
      if let document {
        RichWebView(
          html: document, mode: .drawing, scrollsHorizontally: true, title: "Equation: \(String(tex.prefix(400)))",
          onHeight: { measured in
            if let next = RichHeightPolicy.next(current: height, measured: measured, maxHeight: 600) { height = next }
          }
        )
        .frame(height: height)
        .frame(maxWidth: .infinity)
      } else {
        RichMathSource(tex: tex, failure: failure)
      }
      RichCopyButton(text: tex, label: "Copy TeX")
    }
    .task(id: "\(fontSize)\u{0}\(tex)") { await render() }
  }

  private func render() async {
    if document != nil || failure != nil {
      try? await Task.sleep(nanoseconds: 180_000_000)
      if Task.isCancelled { return }
    }
    do {
      let html = try await RichMathRenderer.shared.render(tex, display: true)
      let page = try RichMathStyleProvider.shared.document(html, fontSize: Double(fontSize))
      if Task.isCancelled { return }
      document = page
      failure = nil
    } catch {
      if Task.isCancelled { return }
      document = nil
      failure = error as? RichMathFailure ?? .output(error.localizedDescription)
    }
  }
}

struct RichMathSource: View {
  let tex: String
  var failure: RichMathFailure?

  var body: some View {
    let visible = failure?.isUserVisible == true
    ScrollView(.horizontal, showsIndicators: false) {
      Text(tex)
        .font(.system(.callout, design: .monospaced))
        .foregroundStyle(visible ? AnyShapeStyle(Color(red: 0.8, green: 0, blue: 0)) : AnyShapeStyle(.secondary))
        .textSelection(.enabled)
        .padding(.horizontal, 12)
        .padding(.vertical, 8)
    }
    .help(visible ? failure?.errorDescription ?? "" : "")
    .accessibilityLabel("Equation: \(tex)")
    .accessibilityHint(visible ? failure?.errorDescription ?? "" : "")
  }
}

/// A paragraph whose inline math needs typesetting (fractions, integrals,
/// matrices…). It is native, selectable `Text` with Unicode math until the
/// KaTeX page is ready, then one script-free web view holding the prose and
/// the typeset formulas; links are routed through `openURL` like `Text` links.
struct RichMathParagraph: View {
  let content: [RichInline]
  let links: Bool
  @Environment(\.openURL) private var openURL
  @ScaledMetric(relativeTo: .body) private var fontSize: CGFloat = RichMathMetrics.baseFontSize
  @State private var document: String?
  @State private var height: Double = 24

  var body: some View {
    Group {
      if let document {
        RichWebView(
          html: document, mode: .drawing, title: String(RichMathHTML.plainText(content).prefix(2000)),
          onHeight: { measured in
            if let next = RichHeightPolicy.next(current: height, measured: measured, maxHeight: 2000) { height = next }
          },
          onLink: linkHandler
        )
        .frame(height: height)
        .frame(maxWidth: .infinity)
      } else {
        Text(RichAttributed.make(content, links: links))
          .fixedSize(horizontal: false, vertical: true)
          .textSelection(.enabled)
      }
    }
    .task(id: RichMathParagraphKey(content: content, size: fontSize)) { await render() }
  }

  private var linkHandler: ((URL) -> Void)? {
    guard links else { return nil }
    let open = openURL
    return { url in open(url) }
  }

  private func render() async {
    if document != nil {
      try? await Task.sleep(nanoseconds: 180_000_000)
      if Task.isCancelled { return }
    }
    var fragments: [String: String] = [:]
    for tex in RichMathHTML.mathSources(content) {
      if let html = try? await RichMathRenderer.shared.render(tex, display: false) { fragments[tex] = html }
      if Task.isCancelled { return }
    }
    let html = RichMathHTML.paragraph(content, math: fragments, links: links)
    guard !fragments.isEmpty, let page = try? RichMathStyleProvider.shared.document(html, fontSize: Double(fontSize))
    else {
      document = nil
      return
    }
    if Task.isCancelled { return }
    document = page
  }
}

private struct RichMathParagraphKey: Hashable {
  let content: [RichInline]
  let size: CGFloat
}
#endif
