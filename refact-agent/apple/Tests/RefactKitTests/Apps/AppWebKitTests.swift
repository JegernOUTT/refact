#if os(macOS) && canImport(WebKit)
  import Foundation
  import Testing
  import WebKit

  @testable import RefactKit

  /// Real WebKit round trip: the generated document, injected SDK, message port,
  /// host bridge, CSP and navigation lock-down working together (no network).
  @Suite(.serialized) @MainActor struct AppWebKitTests {
    private func waitForTitle(_ frame: AppWebFrame, prefix: [String], seconds: Double = 20) async
      -> String
    {
      let deadline = Date().addingTimeInterval(seconds)
      while Date() < deadline {
        let title = frame.webView.title ?? ""
        if prefix.contains(where: { title.hasPrefix($0) }) { return title }
        try? await Task.sleep(nanoseconds: 50_000_000)
      }
      return frame.webView.title ?? ""
    }

    @Test func tornDownFrameCannotLoadOrDeliver() async throws {
      let frame = AppWebFrame()
      frame.tearDown()
      await #expect(throws: CancellationError.self) {
        try await frame.load("<p>test</p>", title: "Test")
      }
      #expect(!frame.deliver("{}"))
      #expect(frame.webView.url == nil)
    }

    @Test func appHandshakesStateAndStaysIsolated() async throws {
      let frame = AppWebFrame()
      let window = NSWindow(
        contentRect: NSRect(x: 0, y: 0, width: 320, height: 240), styleMask: [.borderless],
        backing: .buffered,
        defer: false)
      window.contentView = frame.webView
      let channel = AppBridgeProtocol.newChannel()
      var requests: [AppChildRequest] = []
      var blocked: [URL?] = []
      let bridge = AppBridgeHost(channel: channel, generation: 1) { envelope in
        frame.deliver(envelope.appsText)
      }
      bridge.handler = { request in
        requests.append(request)
        switch request {
        case .ready:
          return .object([
            "appearance": .string("dark"), "state": .object(["count": .number(1)]),
            "revision": .number(1),
            "tokens": .object(["--rf-bg": .string("#123456"), "--rf-border": .string("url(x)")]),
          ])
        case .stateSet(let state):
          return .object(["state": state, "revision": .number(2)])
        default:
          throw AppBridgeError(code: "denied", message: "not in test")
        }
      }
      bridge.attach()
      frame.onMessage = { bridge.receive(text: $0) }
      frame.onBlockedNavigation = { blocked.append($0) }
      let app = """
        <body><script>
        var violations = [];
        document.addEventListener("securitypolicyviolation", function (e) { violations.push(e.violatedDirective); });
        refactApp.ready().then(function () {
          return refactApp.setState({ count: refactApp.state.count + 1 });
        }).then(function () {
          return refactApp.emit("ping", {}).then(function () { return "allowed"; }, function (e) { return e.code; });
        }).then(function (emit) {
          return fetch("https://example.invalid/data").then(function () { return [emit, "fetched"]; },
            function () { return [emit, "blocked"]; });
        }).then(function (r) {
          var bg = getComputedStyle(document.documentElement).getPropertyValue("--rf-bg").trim();
          var border = getComputedStyle(document.documentElement).getPropertyValue("--rf-border").trim();
          setTimeout(function () {
            document.title = ["done", refactApp.state.count, document.documentElement.getAttribute("data-refact-appearance"),
              r[0], r[1], bg, border || "none", violations.indexOf("connect-src") >= 0 ? "csp" : "nocsp",
              typeof window.webkit.messageHandlers.other].join(":");
          }, 100);
        }).catch(function (e) { document.title = "error:" + e.message; });
        </script></body>
        """
      let html = try AppDocumentBuilder.build(
        html: app, channel: channel, generation: 1, appearance: "light", tokens: [:],
        initialState: .null,
        title: "Test")
      try await frame.load(html, title: "Test")
      #expect(frame.webView.configuration.defaultWebpagePreferences.isLockdownModeEnabled)
      let title = await waitForTitle(frame, prefix: ["done", "error"])
      #expect(title == "done:2:dark:denied:blocked:#123456:none:csp:undefined")
      #expect(requests.first == .ready(sdkVersion: "1.0.0"))
      #expect(requests.contains(.stateSet(state: .object(["count": .number(2)]))))

      // Script navigation and popups are refused; the document stays on about:blank.
      _ = try? await frame.webView.evaluateJavaScript(
        "window.open('https://example.invalid/'); location.href = 'https://example.invalid/'; 1")
      try? await Task.sleep(nanoseconds: 500_000_000)
      #expect(frame.webView.url?.scheme != "https")
      #expect(blocked.contains { $0?.host() == "example.invalid" })
      frame.tearDown()
      bridge.detach()
      window.contentView = nil
    }
  }
#endif
