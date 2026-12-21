import Foundation
import Testing

@testable import RefactKit

@Suite struct AppDocumentTests {
  private let channel = "0123456789abcdef0123456789abcdef"

  @Test func documentCarriesLockedDownCSPAndSDKBeforeAppMarkup() throws {
    let html = try AppDocumentBuilder.build(
      html: "\u{FEFF}  <!DOCTYPE html><body><script>refactApp.ready()</script></body>", channel: channel,
      generation: 1, appearance: "dark", tokens: ["--rf-bg": "#101010"],
      initialState: .object(["note": .string("</script><!-- x")]), title: "Weather <Board>")
    #expect(html.hasPrefix("<!doctype html><html data-refact-appearance=\"dark\""))
    #expect(html.contains("default-src 'none'"))
    #expect(html.contains("connect-src 'none'"))
    #expect(html.contains("frame-src 'none'"))
    #expect(html.contains("form-action 'none'"))
    #expect(html.contains("<title>Weather &#60;Board&#62;</title>"))
    #expect(html.contains(":root{--rf-bg:#101010;}"))
    #expect(!html.lowercased().contains("<!doctype html><body"))
    let sdk = try #require(html.range(of: "window.webkit"))
    let app = try #require(html.range(of: "<script>refactApp.ready()"))
    #expect(sdk.lowerBound < app.lowerBound)
    // State is embedded with <, >, & escaped so it cannot close the SDK script.
    #expect(html.contains("\\u003c\\/script\\u003e\\u003c!-- x"))
    #expect(html.components(separatedBy: "</script>").count == 3)
  }

  @Test func builderRejectsBadChannelsAndEscapesScriptData() {
    #expect(throws: AppDocumentError.self) {
      try AppDocumentBuilder.build(
        html: "", channel: "short", generation: 1, appearance: "light", tokens: [:], initialState: .null,
        title: nil)
    }
    #expect(throws: AppDocumentError.self) {
      try AppDocumentBuilder.build(
        html: "", channel: "0123456789abcdef", generation: -1, appearance: "light", tokens: [:],
        initialState: .null, title: nil)
    }
    #expect(
      AppDocumentBuilder.serializeForScript(.string("<&>\u{2028}\u{2029}"))
        == "\"\\u003c\\u0026\\u003e\\u2028\\u2029\"")
    #expect(AppDocumentBuilder.escapeHTML("\"a\" & 'b'") == "&#34;a&#34; &#38; &#39;b&#39;")
    #expect(AppDocumentBuilder.stripDoctype("<html>") == "<html>")
  }

  @Test func sdkRuntimeIsSelfContainedAndUsesOnlyTheAppPort() throws {
    let script = try AppDocumentBuilder.sdkScript(
      channel: channel, generation: 1, appearance: "light", initialState: .null)
    #expect(!script.lowercased().contains("</script"))
    #expect(!script.contains("<!--"))
    #expect(script.contains("handlers.refactApp"))
    #expect(script.contains("\"__refactAppHost\""))
    #expect(script.contains("configurable: false, writable: false"))
    #expect(!script.contains("fetch("))
    #expect(!script.contains("XMLHttpRequest"))
  }

  @Test func themeTokensAreAllowlistedAndInert() {
    let tokens = AppTheme.sanitize([
      "--rf-bg": " #fff ",
      "--rf-color-fg": "rgba(1, 2, 3, 0.5)",
      "--rf-border": "url(https://evil.example/x)",
      "--rf-surface-1": "red;} body{display:none",
      "--rf-surface-2": "a /* b */",
      "--rf-surface-3": "\"unbalanced",
      "--rf-radius-card": "calc((1px)",
      "--rf-custom": "#000",
      "color": "#000",
    ])
    #expect(tokens == ["--rf-bg": "#fff", "--rf-color-fg": "rgba(1, 2, 3, 0.5)"])
    #expect(AppTheme.serialize(["--rf-bg": "#fff", "--rf-app-font-size": "13px"]) == ":root{--rf-bg:#fff;--rf-app-font-size:13px;}")
    #expect(!AppTheme.isSafeValue("image (x)"))
    #expect(!AppTheme.isSafeValue(String(repeating: "a", count: 241)))
    #expect(!AppTheme.baseCSS.contains("<"))
  }

  #if canImport(WebKit) && !os(watchOS)
    @Test func navigationIsLimitedToTheInitialDocument() {
      #expect(AppWebPolicy.allows(url: URL(string: "about:blank"), isMainFrame: true, initialPending: true))
      #expect(!AppWebPolicy.allows(url: URL(string: "about:blank"), isMainFrame: true, initialPending: false))
      #expect(!AppWebPolicy.allows(url: URL(string: "https://example.com"), isMainFrame: true, initialPending: true))
      #expect(!AppWebPolicy.allows(url: URL(string: "about:blank"), isMainFrame: false, initialPending: true))
      #expect(!AppWebPolicy.allows(url: URL(string: "file:///etc/hosts"), isMainFrame: true, initialPending: true))
    }
  #endif
}
