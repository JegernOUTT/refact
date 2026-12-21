import Foundation
import Testing

@testable import RefactKit

@Suite struct RichURLPolicyTests {
  @Test func onlyWebAndMailLinksLeaveTheApp() {
    #expect(RichURLPolicy.link("https://example.com/a b") == .external(URL(string: "https://example.com/a%20b")!))
    #expect(RichURLPolicy.link("HTTP://Example.com") != nil)
    #expect(RichURLPolicy.link("mailto:a@b.co") == .external(URL(string: "mailto:a@b.co")!))
    for blocked in [
      "javascript:alert(1)", " javascript:alert(1)", "data:image/png;base64,AAAA", "data:text/html,x",
      "file:///etc/hosts", "vbscript:x", "ftp://host/x", "relative/path", "/root", "#anchor", "http://",
      "https:///nohost", "mailto:", "x-apple.systempreferences:", "https://e.com/\u{0}",
    ] {
      #expect(RichURLPolicy.link(blocked) == nil, "\(blocked)")
    }
  }

  @Test func internalLinksGoToTheHostApp() {
    #expect(RichURLPolicy.link("refact://chat/abc") == .app(URL(string: "refact://chat/abc")!))
    #expect(RichURLPolicy.link("refact://task/t1/card/c2") == .app(URL(string: "refact://task/t1/card/c2")!))
    #expect(RichURLPolicy.link("#/chat/abc") == .app(URL(string: "#/chat/abc")!))
    #expect(RichURLPolicy.link("#/settings/privacy") != nil)
    #expect(RichURLPolicy.link("#/task/t1/card/c2") != nil)
    #expect(RichURLPolicy.link("#/file/%2Ftmp%2Fa.txt") != nil)
    #expect(RichURLPolicy.link("#/chat/bad id") == nil)
    #expect(RichURLPolicy.link("#/unknown") == nil)
    #expect(RichURLPolicy.link("#/file/a%00b") == nil)
  }

  @Test func artifactLinksMirrorTheWebParser() {
    #expect(RichURLPolicy.artifact("refact://artifact/chat-1/plots/a%20b.png") == RichArtifactLink(chatID: "chat-1", relPath: "plots/a b.png"))
    #expect(RichURLPolicy.artifact("refact://artifact/c/folder/report%20%C3%BC.html")?.relPath == "folder/report ü.html")
    let invalid = [
      "refact://artifact/", "refact://artifact/chat", "refact://artifact//x", "refact://artifact/chat/",
      "refact://artifact/chat/a//b", "refact://artifact/chat/../x", "refact://artifact/chat/a/./b",
      "refact://artifact/chat/%2E%2E", "refact://artifact/chat/a%2Fb", "refact://artifact/chat/a%5Cb",
      "refact://artifact/chat/a%00b", "refact://artifact/chat/a%7Fb", "refact://artifact/chat/a?x=1",
      "refact://artifact/chat/a#frag", "refact://artifact/bad.id/x", "refact://artifact/a%20b/x",
      "refact://artifact/chat/%E0%A4%A", "refact://artifact/\(String(repeating: "c", count: 129))/x",
      "refact://artifact/chat/\(String(repeating: "x", count: 1025))", "https://artifact/chat/x",
    ]
    for href in invalid {
      #expect(RichURLPolicy.artifact(href) == nil, "\(href)")
    }
  }

  @Test func artifactURLRoundTrips() {
    let link = RichArtifactLink(chatID: "chat_1-A", relPath: "dir/a b+c.png")
    #expect(link.url.absoluteString == "refact://artifact/chat_1-A/dir/a%20b%2Bc.png")
    #expect(RichURLPolicy.artifact(link.url.absoluteString) == link)
    #expect(link.fileName == "a b+c.png")
  }

  @Test func tappedLinksRouteSafely() {
    #expect(RichLinkRoute(URL(string: "https://e.com")!) == .system)
    #expect(RichLinkRoute(URL(string: "mailto:a@b.co")!) == .system)
    #expect(RichLinkRoute(URL(string: "refact://chat/x")!) == .internal)
    #expect(RichLinkRoute(URL(string: "#/chat/x")!) == .internal)
    #expect(RichLinkRoute(URL(string: "refact://artifact/c/a.png")!) == .artifact(RichArtifactLink(chatID: "c", relPath: "a.png")))
    #expect(RichLinkRoute(URL(string: "refact://artifact/c/../a.png")!) == .blocked)
    #expect(RichLinkRoute(URL(string: "javascript:alert(1)")!) == .blocked)
    #expect(RichLinkRoute(URL(string: "file:///etc/hosts")!) == .blocked)
  }

  @Test func imageSourcesNeverFetchWhileClassifying() {
    #expect(RichImageSource("data:image/png;base64,iVBORw0KGgo=") == .raster(mime: "image/png", payload: "iVBORw0KGgo="))
    #expect(RichImageSource("data:image/svg+xml,%3Csvg%2F%3E") == .svg("<svg/>"))
    #expect(RichImageSource("data:image/svg+xml;base64,PHN2Zy8+") == .svg("<svg/>"))
    #expect(RichImageSource("data:image/bmp;base64,AAAA") == .unsupported)
    #expect(RichImageSource("data:image/png,notbase64") == .unsupported)
    #expect(RichImageSource("data:text/html;base64,AAAA") == .unsupported)
    #expect(RichImageSource("refact://artifact/c/a.png") == .artifact(RichArtifactLink(chatID: "c", relPath: "a.png")))
    #expect(RichImageSource("https://e.com/i.png") == .remote(URL(string: "https://e.com/i.png")!))
    #expect(RichImageSource("mailto:a@b.co") == .unsupported)
    #expect(RichImageSource("file:///tmp/x.png") == .unsupported)
    #expect(RichImageSource("img.png") == .unsupported)
    #expect(RichImageSource.decode(payload: "iVBO Rw0K\nGgo=") == Data(base64Encoded: "iVBORw0KGgo="))
    #expect(RichImageSource.decode(payload: "@@@") == nil)
  }
}

@Suite struct RichSVGTests {
  private func markup(_ svg: String, foreign: Bool = false) -> String? {
    if case .success(let document) = RichSVG.sanitize(svg, allowForeignObject: foreign) { return document.markup }
    return nil
  }

  @Test func scriptsHandlersAndForeignContentAreRemoved() throws {
    let out = try #require(markup("""
      <svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10" onload="alert(1)">
        <script>alert(2)</script>
        <a href="https://evil.example"><rect width="5" height="5" onclick="x()" fill="red"/></a>
        <foreignObject><div>html</div></foreignObject>
        <iframe src="https://evil.example"/>
        <animate attributeName="href" values="javascript:alert(3)"/>
        <set attributeName="xlink:href" to="javascript:alert(4)"/>
      </svg>
      """))
    for forbidden in ["script", "onload", "onclick", "alert", "evil.example", "foreignObject", "iframe", "javascript"] {
      #expect(!out.contains(forbidden), "\(forbidden) in \(out)")
    }
    #expect(out.contains("<rect fill=\"red\" height=\"5\" width=\"5\"></rect>"))
  }

  @Test func externalReferencesAreStripped() throws {
    // Parity with stripExternalRefs (renderUtils.test.ts).
    let out = try #require(markup("""
      <svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><use href="#icon"/><image href="https://example.com/x.png"/><image href="data:image/png;base64,AAA"/><rect fill="url(https://evil.example/p.svg#x)" stroke="url(#grad)"/><circle filter="url(//evil.example/f)"/><path clip-path="url(#clip)" mask="url(&quot;https://evil.example&quot;)"/><rect style="fill:url('https://evil.example/x')"/><circle style="fill:url(#ok)"/><style>@import url(https://evil.example/a.css); .a{fill:url(https://evil.example/b)} .b{fill:url(#g)}</style></svg>
      """))
    #expect(!out.contains("evil.example"))
    #expect(!out.contains("example.com"))
    #expect(out.contains("href=\"#icon\""))
    #expect(out.contains("href=\"data:image/png;base64,AAA\""))
    #expect(out.contains("stroke=\"url(#grad)\""))
    #expect(out.contains("clip-path=\"url(#clip)\""))
    #expect(out.contains("url(#ok)"))
    #expect(out.contains(".b{fill:url(#g)}"))
  }

  @Test func rootIsSizedFromViewBoxAndChildrenKeepTheirSize() throws {
    // Parity with makeCrispSvg / parseSvgMeta.
    let result = RichSVG.sanitize(
      "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"100\" height=\"50\" style=\"border:1px\" viewBox=\"0 0 100 50\"><rect width=\"10\" height=\"5\" style=\"fill:red\"/></svg>")
    let document = try result.get()
    #expect(document.width == 100 && document.height == 50)
    #expect(document.markup.hasPrefix("<svg viewBox=\"0 0 100 50\" width=\"100%\" xmlns=\"http://www.w3.org/2000/svg\">"))
    #expect(document.markup.contains("<rect height=\"5\" style=\"fill:red\" width=\"10\"></rect>"))
  }

  @Test func metaMatchesTheWebHelper() throws {
    let fromSize = try #require(RichSVG.meta(viewBox: nil, width: "120", height: "60"))
    #expect(fromSize.viewBox == "0 0 120 60" && fromSize.width == 120 && fromSize.height == 60)
    #expect(RichSVG.meta(viewBox: nil, width: "100%", height: "100%") == nil)
    let fromViewBox = try #require(RichSVG.meta(viewBox: "0,0, 300 150", width: "100%", height: nil))
    #expect(fromViewBox.width == 300 && fromViewBox.height == 150 && fromViewBox.viewBox == "0,0, 300 150")
    #expect(RichSVG.meta(viewBox: "0 0 10", width: nil, height: nil) == nil)
    #expect(try #require(RichSVG.meta(viewBox: nil, width: "12.5px", height: "4em")).width == 12.5)
  }

  @Test func invalidOrHostileDocumentsAreRejected() {
    #expect(RichSVG.sanitize("<div>not an svg</div>") == .failure(.notSVG))
    #expect(RichSVG.sanitize("<html><svg></svg></html>").isSuccess)
    #expect(RichSVG.sanitize("<!DOCTYPE svg [<!ENTITY a \"aaaa\">]><svg>&a;</svg>") == .failure(.declarations))
    #expect(RichSVG.sanitize("<svg><rect></svg>").isFailure)
    #expect(RichSVG.sanitize(String(repeating: " ", count: RichSVG.maxBytes) + "<svg/>") == .failure(.tooLarge))
    #expect(RichSVG.sanitize("Here it is: <svg xmlns=\"http://www.w3.org/2000/svg\"><circle r=\"1\"/></svg> done").isSuccess)
  }

  @Test func foreignObjectIsOnlyKeptForMermaidAndStaysInert() throws {
    let source = "<svg xmlns=\"http://www.w3.org/2000/svg\"><foreignObject width=\"10\" height=\"10\"><div xmlns=\"http://www.w3.org/1999/xhtml\" class=\"label\" onclick=\"x()\">A<br/>B<img src=\"https://evil.example\"/><span style=\"color:red\">C</span></div></foreignObject></svg>"
    #expect(!(markup(source) ?? "").contains("foreignObject"))
    let out = try #require(markup(source, foreign: true))
    #expect(out.contains("<foreignObject height=\"10\" width=\"10\"><div class=\"label\" xmlns=\"http://www.w3.org/1999/xhtml\">A<br>B<span style=\"color:red\">C</span></div></foreignObject>"))
    #expect(!out.contains("onclick") && !out.contains("evil.example"))
  }

  @Test func textIsEscaped() throws {
    let out = try #require(markup("<svg xmlns=\"http://www.w3.org/2000/svg\"><text>&lt;script&gt;alert(1)&lt;/script&gt; &amp; \"q\"</text><title>a<![CDATA[<b>]]></title></svg>"))
    #expect(out.contains("<text>&lt;script&gt;alert(1)&lt;/script&gt; &amp; \"q\"</text>"))
    #expect(out.contains("<title>a&lt;b&gt;</title>"))
  }
}

@Suite struct RichSandboxDocumentTests {
  private func headIndex(_ html: String, _ needle: String) -> Int? {
    html.range(of: needle).map { html.distance(from: html.startIndex, to: $0.lowerBound) }
  }

  @Test func policiesForbidNetworkAndNavigationCapableResources() {
    let interactive = RichSandboxDocument.interactivePolicy
    for directive in [
      "default-src 'none'", "connect-src 'none'", "frame-src 'none'", "child-src 'none'", "worker-src 'none'",
      "object-src 'none'", "manifest-src 'none'", "form-action 'none'", "base-uri 'none'", "img-src data: blob:",
      "font-src data:", "script-src 'unsafe-inline'",
    ] {
      #expect(interactive.contains(directive), "\(directive)")
    }
    #expect(!interactive.contains("http"))
    #expect(!interactive.contains("*"))
    #expect(!interactive.contains("unsafe-eval"))
    #expect(RichSandboxDocument.drawingPolicy.contains("script-src 'none'"))
    #expect(RichSandboxDocument.drawingPolicy.contains("default-src 'none'"))
    #expect(RichSandboxDocument.rendererPolicy.contains("script-src 'none'"))
  }

  @Test func policyPrecedesAllAuthorMarkup() throws {
    let snippet = RichSandboxDocument.interactive("<script>window.x=1</script><p>hi</p>")
    let complete = RichSandboxDocument.interactive("<!-- <head> --><!doctype html><html lang=\"en\" data-artifact-styled><head><title>T</title><script src=\"https://cdn.example/x.js\"></script></head><body>B</body></html>")
    for html in [snippet, complete] {
      let csp = try #require(headIndex(html, "Content-Security-Policy"))
      let dns = try #require(headIndex(html, "x-dns-prefetch-control"))
      let author = try #require(headIndex(html, "<script") ?? headIndex(html, "<p>"))
      #expect(html.hasPrefix("<!DOCTYPE html><html><head><meta charset=\"utf-8\"><meta http-equiv=\"Content-Security-Policy\""))
      #expect(csp < author && dns < author)
    }
    #expect(snippet.hasSuffix("</body></html>"))
    #expect(complete.contains("<html lang=\"en\" data-artifact-styled>"))
  }

  @Test func hazardsAreStrippedBeforeLoading() {
    let html = RichSandboxDocument.interactive("""
      <base href="https://evil.example/"><meta http-equiv="refresh" content="0;url=https://evil.example">
      <link rel="prefetch" href="https://evil.example/p"><LINK rel=dns-prefetch href=//evil.example>
      <link rel="stylesheet" href="https://evil.example/s.css"><a href="#x" ping="https://evil.example/ping">x</a>
      <area shape="rect" ping='https://evil.example/2' href="#y">
      """)
    #expect(!html.contains("evil.example"))
    #expect(html.contains("<a href=\"#x\">x</a>"))
  }

  @Test func drawingDocumentHasNoScriptsAndScales() throws {
    let document = try RichSVG.sanitize("<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 4 2\"><rect width=\"4\" height=\"2\"/></svg>").get()
    let html = RichSandboxDocument.drawing(document)
    #expect(!html.lowercased().contains("<script"))
    #expect(html.contains(RichSandboxDocument.drawingPolicy))
    #expect(html.contains("width:calc(100% * var(--rf-zoom, 1))"))
    #expect(!RichSandboxDocument.rendererShell().lowercased().contains("<script"))
  }

  @Test func heightPolicyGrowsAlwaysAndIgnoresSmallShrinks() {
    #expect(RichHeightPolicy.next(current: 200, measured: 260.2) == 261)
    #expect(RichHeightPolicy.next(current: 200, measured: 197) == nil)
    #expect(RichHeightPolicy.next(current: 200, measured: 120) == 120)
    #expect(RichHeightPolicy.next(current: 200, measured: 5000) == RichHeightPolicy.maxHeight)
    #expect(RichHeightPolicy.next(current: 800, measured: 5000) == nil)
    #expect(RichHeightPolicy.next(current: 200, measured: .nan) == nil)
    #expect(RichHeightPolicy.next(current: 200, measured: -3) == nil)
    #expect(RichHeightPolicy.next(current: 200, measured: 900, maxHeight: 320) == 320)
  }
}

extension Result {
  fileprivate var isSuccess: Bool {
    if case .success = self { return true }
    return false
  }
  fileprivate var isFailure: Bool { !isSuccess }
}
