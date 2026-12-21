#if os(macOS) && canImport(WebKit)
  import AppKit
  import Foundation
  import Testing
  import WebKit

  @testable import RefactKit

  /// Real WebKit, no network: sandbox configuration, policy and Mermaid.
  @Suite(.serialized) @MainActor struct RichWebKitTests {
    @Test func borderlessCanvasPreservesAuthoredStylesAndSandbox() {
      let source = "<div style='border:1px solid red'>Authored</div>"
      let html = RichSandboxDocument.interactive(source)
      let output = RichWebCoordinator.matchCanvas(html)
      #expect(output.contains(source))
      #expect(output.contains("prefers-color-scheme:dark"))
      #expect(output.contains(RichSandboxDocument.interactivePolicy))
      #expect(output.components(separatedBy: "border:").count == 2)
    }

    @Test func watchTapsRequireTheVisibleEnabledTarget() async throws {
      let web = RichWebFactory.webView(mode: .interactive)
      let coordinator = RichWebCoordinator()
      web.navigationDelegate = coordinator
      web.uiDelegate = coordinator
      let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 210, height: 224), styleMask: [.borderless], backing: .buffered, defer: false)
      window.contentView = web
      defer { coordinator.stop(); window.contentView = nil }
      let page = """
        <style>button,input{position:fixed;left:0;top:0;width:100%;height:50%;margin:0}input{top:50%}</style>
        <button onclick="document.title='wrong'">Underneath</button>
        <button id="top" onclick="document.title='correct'">Visible</button>
        <input disabled type="range" value="18" oninput="document.title='disabled'">
        <script>document.title='ready'</script>
        """
      coordinator.load(RichSandboxDocument.interactive(page), key: "overlap", into: web)
      let deadline = ContinuousClock.now + .seconds(8)
      while web.title != "ready", .now < deadline { try await Task.sleep(for: .milliseconds(25)) }
      try #require(web.title == "ready")
      @MainActor func evaluate(_ script: String, _ y: Double = 0.25) async throws -> Bool {
        let result = try await web.callAsyncJavaScript(script, arguments: ["x": 0.25, "y": y],
          in: nil, contentWorld: RichWebCoordinator.world)
        return try #require(result as? Bool)
      }
      #expect(try await evaluate(WatchPreviewScript.capture))
      #expect(try await evaluate(WatchPreviewScript.tap))
      #expect(try await evaluate("return document.title === 'correct'"))
      #expect(try await evaluate("document.getElementById('top').style.display='none'; return true;"))
      let covered = try await evaluate(WatchPreviewScript.tap)
      #expect(!covered)
      let disabled = try await evaluate(WatchPreviewScript.tap, 0.75)
      #expect(!disabled)
      #expect(try await evaluate("return document.title === 'correct' && document.querySelector('input').value === '18'"))
    }

    @Test func configurationIsIsolated() throws {
      let interactive = RichWebFactory.configuration(javaScript: true, lockdown: true)
      #expect(interactive.defaultWebpagePreferences.isLockdownModeEnabled)
      #expect(interactive.defaultWebpagePreferences.allowsContentJavaScript)
      #expect(!interactive.websiteDataStore.isPersistent)
      #expect(interactive.websiteDataStore.proxyConfigurations.count == 1)
      #expect(!interactive.preferences.javaScriptCanOpenWindowsAutomatically)
      #expect(interactive.userContentController.userScripts.isEmpty)

      // Regression: lockdown:false must leave the system setting untouched
      // (assigning false crashes without the web-browser entitlement).
      let renderer = RichWebFactory.configuration(javaScript: true, lockdown: false)
      #expect(renderer.defaultWebpagePreferences.isLockdownModeEnabled == WKWebpagePreferences().isLockdownModeEnabled)

      let drawing = RichWebFactory.webView(mode: .drawing)
      #expect(!drawing.configuration.defaultWebpagePreferences.allowsContentJavaScript)
      #expect(!drawing.allowsLinkPreview)
      #expect(!drawing.isInspectable)
      let html = RichWebFactory.webView(mode: .interactive)
      #expect(html.configuration.userContentController.userScripts.map(\.source) == [RichSandboxDocument.errorProbe])
      #expect(html.configuration.websiteDataStore !== drawing.configuration.websiteDataStore)
    }

    @Test func interactiveSandboxBlocksNetworkNavigationAndBridges() async throws {
      let web = RichWebFactory.webView(mode: .interactive)
      let coordinator = RichWebCoordinator()
      var heights: [Double] = []
      var status = RichWebStatus()
      coordinator.onHeight = { heights.append($0) }
      coordinator.onStatus = { status = $0 }
      web.navigationDelegate = coordinator
      web.uiDelegate = coordinator
      let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 400, height: 300), styleMask: [.borderless], backing: .buffered, defer: false)
      window.contentView = web
      let page = """
        <div style="height:240px">box</div>
        <img src="https://img.rich-test.invalid/x.png">
        <script>
          fetch('https://fetch.rich-test.invalid/leak').catch(function(){});
          document.title = [typeof RTCPeerConnection, typeof WebAssembly, String(window.isSecureContext), typeof window.webkit].join('|');
          setTimeout(function(){ throw new Error('boom'); }, 30);
          setTimeout(function(){ location.href = 'https://nav.rich-test.invalid/'; }, 80);
          setTimeout(function(){ window.open('https://popup.rich-test.invalid/'); }, 120);
        </script>
        """
      coordinator.load(RichSandboxDocument.interactive(page), key: "t", into: web)
      let deadline = Date().addingTimeInterval(15)
      while Date() < deadline, status.error == nil || status.blockedNavigation == nil || heights.isEmpty {
        try await Task.sleep(nanoseconds: 50_000_000)
      }
      #expect(web.title == "undefined|undefined|false|undefined")
      #expect(web.url == RichWebCoordinator.baseURL)
      #expect(status.error == "Error: boom")
      #expect(status.blockedNavigation != nil)
      #expect(status.blockedRequests >= 2)
      #expect(heights.last.map { $0 >= 240 && $0 < 400 } == true)
      coordinator.stop()
    }

    @Test func drawingSandboxRunsNoPageScripts() async throws {
      let web = RichWebFactory.webView(mode: .drawing)
      let coordinator = RichWebCoordinator()
      coordinator.continuous = false
      var heights: [Double] = []
      coordinator.onHeight = { heights.append($0) }
      web.navigationDelegate = coordinator
      web.uiDelegate = coordinator
      web.frame = NSRect(x: 0, y: 0, width: 300, height: 100)
      // No CSP here on purpose: only the disabled page JavaScript stops the script.
      let html = "<!DOCTYPE html><html><head><title></title><style>html,body{margin:0}svg{display:block;width:100%;height:auto}</style></head><body><svg viewBox='0 0 4 2'><rect width='4' height='2'/></svg><script>document.title='ran'</script></body></html>"
      coordinator.load(html, key: "d", into: web)
      let deadline = Date().addingTimeInterval(10)
      while Date() < deadline, heights.isEmpty { try await Task.sleep(nanoseconds: 50_000_000) }
      #expect(web.title?.isEmpty != false)
      #expect(heights.first == 150)
    }

    nonisolated private static let mermaidScript: URL = URL(fileURLWithPath: #filePath).resolvingSymlinksInPath()
      .deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
      .deletingLastPathComponent().appendingPathComponent("gui/node_modules/mermaid/dist/mermaid.min.js")

    @Test(.enabled(if: FileManager.default.fileExists(atPath: mermaidScript.path), "needs the GUI's locked node_modules/mermaid"))
    func mermaidRendersOfflineAndSanitized() async throws {
      let renderer = RichMermaidRenderer(scriptURL: Self.mermaidScript)
      let flow = try await renderer.render("flowchart LR\n  A[\"<img src=x onerror=alert(1)>\"] --> B{Ok?}\n  click A \"javascript:alert(2)\"", dark: false)
      #expect(flow.width > 0 && flow.height > 0)
      #expect(flow.markup.hasPrefix("<svg"))
      for forbidden in ["<script", "onerror", "javascript:", "<img"] {
        #expect(!flow.markup.lowercased().contains(forbidden), "\(forbidden)")
      }
      let sequence = try await renderer.render("sequenceDiagram\n  Alice->>Bob: Hi", dark: true)
      #expect(sequence.markup.contains("Alice"))
      await #expect(throws: RichMermaidFailure.self) {
        _ = try await renderer.render("flowchart LR\n  A -->", dark: false)
      }
    }

    @Test(.enabled(if: FileManager.default.fileExists(atPath: mermaidScript.path)))
    func sequencePaintsInFinalDrawingView() async throws {
      let renderer = RichMermaidRenderer(scriptURL: Self.mermaidScript)
      for dark in [false, true] {
        let svg = try await renderer.render("sequenceDiagram\nApp->>Engine: GET v1/event-bus\nEngine-->>App: hello", dark: dark)
        let snapshot = try await MacDiagram.snapshot(svg, dark: dark)
        #expect(snapshot.accessibilityDescription?.contains("hello") == true)
        #expect(snapshot.accessibilityDescription?.contains("GET v1/event-bus") == true)
        let data = try #require(snapshot.tiffRepresentation)
        let pixels = try #require(NSBitmapImageRep(data: data))
        var levels = [CGFloat]()
        for y in stride(from: 0, to: pixels.pixelsHigh, by: 3) {
          for x in stride(from: 0, to: pixels.pixelsWide, by: 3) {
            if let rgb = pixels.colorAt(x: x, y: y)?.usingColorSpace(.sRGB) { levels.append(rgb.brightnessComponent) }
          }
        }
        #expect(levels.filter { $0 > 0.65 }.count > 20)
        #expect(levels.filter { $0 < 0.45 }.count > 20)
      }
    }

    @Test func staticSVGCanResizeWithoutKeepingLiveWebContent() async throws {
      let drawing = try RichSVG.sanitize(#"<svg viewBox="0 0 170 82"><text x="0" y="16">Mac</text><rect x="50" width="87" height="14" fill="blue"/></svg>"#).get()
      #expect(MacDiagram.canFreeze(drawing))
      let image = try await MacDiagram.snapshot(drawing, dark: false)
      #expect(image.accessibilityDescription == "Mac")
      let animated = try RichSVG.sanitize(#"<svg viewBox="0 0 100 20"><animate attributeName="opacity" values="0;1" dur="1s"/></svg>"#).get()
      #expect(!MacDiagram.canFreeze(animated))
    }

    @Test func missingMermaidBundleIsAnHonestError() async {
      await #expect(throws: RichMermaidFailure.notBundled) {
        _ = try await RichMermaidRenderer(scriptURL: nil).render("flowchart LR\nA-->B", dark: false)
      }
    }
  }
#endif
