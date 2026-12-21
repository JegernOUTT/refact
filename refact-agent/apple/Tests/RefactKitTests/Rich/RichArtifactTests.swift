import Foundation
import Testing

@testable import RefactKit

/// Local stub transport: records requests and answers from a table. No
/// network is touched.
final class RichStubProtocol: URLProtocol {
  nonisolated(unsafe) static var routes: [String: (Int, String)] = [:]
  nonisolated(unsafe) static var seen: [URLRequest] = []

  override class func canInit(with request: URLRequest) -> Bool { true }
  override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }

  override func startLoading() {
    var recorded = request
    if recorded.httpBody == nil, let stream = request.httpBodyStream {
      stream.open()
      var data = Data()
      var buffer = [UInt8](repeating: 0, count: 4096)
      while stream.hasBytesAvailable {
        let count = stream.read(&buffer, maxLength: buffer.count)
        if count <= 0 { break }
        data.append(buffer, count: count)
      }
      stream.close()
      recorded.httpBody = data
    }
    Self.seen.append(recorded)
    let key = "\(request.httpMethod ?? "GET") \(request.url?.path ?? "")"
    let (status, body) = Self.routes[key] ?? (404, "{\"detail\":\"no route\"}")
    let response = HTTPURLResponse(
      url: request.url!, statusCode: status, httpVersion: "HTTP/1.1", headerFields: ["Content-Type": "application/json"])!
    client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
    client?.urlProtocol(self, didLoad: Data(body.utf8))
    client?.urlProtocolDidFinishLoading(self)
  }

  override func stopLoading() {}

  static func api() -> APIClient {
    let config = URLSessionConfiguration.ephemeral
    config.protocolClasses = [RichStubProtocol.self]
    return APIClient(baseURL: URL(string: "https://refact.test/")!, token: "t", session: URLSession(configuration: config))
  }

  static func body(_ json: JSON) -> String {
    String(decoding: (try? JSONEncoder().encode(json)) ?? Data(), as: UTF8.self)
  }
}

@Suite(.serialized) struct RichArtifactTests {
  private let link = RichArtifactLink(chatID: "chat-1", relPath: "plots/a b.csv")

  private func resolution(_ overrides: [String: JSON] = [:]) -> JSON {
    var json: [String: JSON] = [
      "chat_id": .string("chat-1"), "rel_path": .string("plots/a b.csv"), "path": .string("/w/.refact/a/plots/a b.csv"),
      "artifacts_dir": .string("/w/.refact/a"), "exists": .bool(true), "bytes": .number(42), "modified_at_ms": .number(7),
    ]
    for (key, value) in overrides { json[key] = value }
    return .object(json)
  }

  @Test func resolutionIsValidatedLikeTheWeb() {
    #expect(RichArtifactResolution(resolution(), link: link)?.bytes == 42)
    #expect(RichArtifactResolution(resolution(["bytes": .null, "modified_at_ms": .null]), link: link)?.bytes == nil)
    #expect(RichArtifactResolution(resolution(["chat_id": .string("other")]), link: link) == nil)
    #expect(RichArtifactResolution(resolution(["rel_path": .string("plots/x.csv")]), link: link) == nil)
    #expect(RichArtifactResolution(resolution(["path": .string("")]), link: link) == nil)
    #expect(RichArtifactResolution(resolution(["bytes": .number(-1)]), link: link) == nil)
    #expect(RichArtifactResolution(resolution(["bytes": .number(1.5)]), link: link) == nil)
    #expect(RichArtifactResolution(resolution(["exists": .string("yes")]), link: link) == nil)
  }

  @Test func kindsLimitsAndLabels() {
    #expect(RichArtifactKind(fileName: "a.PNG") == .image)
    #expect(RichArtifactKind(fileName: "a.svg") == .svg)
    #expect(RichArtifactKind(fileName: "a.htm") == .html)
    #expect(RichArtifactKind(fileName: "a.mdx") == .markdown)
    #expect(RichArtifactKind(fileName: "a.tsv") == .tsv)
    #expect(RichArtifactKind(fileName: "a.swift") == .text)
    #expect(RichArtifactKind(fileName: "archive.zip") == .none)
    #expect(RichArtifactKind(fileName: ".env") == .none)
    #expect(RichArtifactKind.typeLabel("x.htm") == "HTML")
    #expect(RichArtifactKind.typeLabel("x.json") == "JSON")
    #expect(RichArtifactKind.typeLabel("Makefile") == "File")
    #expect(RichArtifactKind.image.byteLimit == 10 * 1024 * 1024)
    #expect(RichArtifactKind.html.byteLimit == 1024 * 1024)
    #expect(RichArtifactKind.none.byteLimit == 0)
    #expect(RichArtifactKind.markdown.lineCount == 40)
    #expect(RichArtifactKind.csv.lineCount == 24)
    #expect(RichArtifactKind.text.lineCount == 12)
    #expect(RichFenceView.language(forFileName: "page.HTM") == "html")
    #expect(RichFenceView.language(forFileName: "flow.mmd") == "mermaid")
    #expect(RichFenceView.language(forFileName: "draw.svg") == "svg")
    #expect(RichFenceView.language(forFileName: "main.py") == "py")
  }

  @Test func previewsFollowPreviewFromFile() {
    let png = Data([0x89, 0x50, 0x4E, 0x47])
    #expect(RichArtifactLoader.preview(kind: .image, file: .object(["image_mime": .string(" image/PNG "), "image_data": .string(png.base64EncodedString())])) == .image(png))
    #expect(RichArtifactLoader.preview(kind: .image, file: .object(["image_mime": .string("image/svg+xml"), "image_data": .string("AAAA")])) == nil)
    #expect(RichArtifactLoader.preview(kind: .image, file: .object(["image_mime": .string("image/png"), "image_data": .string("AAA")])) == nil)
    #expect(RichArtifactLoader.preview(kind: .text, file: .object(["binary": .bool(true), "content": .string("")])) == nil)
    #expect(RichArtifactLoader.preview(kind: .html, file: .object(["content": .string("<p>x</p>"), "truncated": .bool(true)])) == nil)
    #expect(RichArtifactLoader.preview(kind: .html, file: .object(["content": .string("<p>x</p>")])) == .html("<p>x</p>"))
    #expect(RichArtifactLoader.preview(kind: .svg, file: .object(["content": .string("<svg><script>x</script></svg>")])) != nil)
    #expect(RichArtifactLoader.preview(kind: .svg, file: .object(["content": .string("not svg")])) == nil)
    let lines = (1...50).map { "line \($0)" }.joined(separator: "\n")
    #expect(RichArtifactLoader.preview(kind: .text, file: .object(["content": .string(lines)])) == .text((1...12).map { "line \($0)" }.joined(separator: "\n")))
    #expect(RichArtifactLoader.preview(kind: .csv, file: .object(["content": .string("")])) == nil)
  }

  @Test func delimitedRowsMatchTheWebParser() {
    #expect(RichArtifactLoader.delimitedRows("a,\"b,c\",\"d \"\"q\"\"\"\r\n\n1,2,3", delimiter: ",") == [["a", "b,c", "d \"q\""], ["1", "2", "3"]])
    #expect(RichArtifactLoader.delimitedRows("1\t2\n3\t4", delimiter: "\t") == [["1", "2"], ["3", "4"]])
    #expect(RichArtifactLoader.delimitedRows("a,b\r\nc,d\r\n", delimiter: ",") == [["a", "b"], ["c", "d"]])
    #expect(RichArtifactLoader.head("1\r\n2\r\n3", 2) == "1\n2")
    let wide = (1...9).map(String.init).joined(separator: ",")
    let many = Array(repeating: wide, count: 9).joined(separator: "\n")
    let rows = RichArtifactLoader.delimitedRows(many, delimiter: ",")
    #expect(rows.count == 6 && rows.allSatisfy { $0.count == 6 })
  }

  @Test func loaderUsesAuthorizedWorkspaceReadsOnly() async throws {
    RichStubProtocol.seen = []
    RichStubProtocol.routes = [
      "GET /v1/artifacts/resolve": (200, RichStubProtocol.body(resolution())),
      "GET /v1/files/read": (200, "{\"content\":\"a,b\\n1,2\"}"),
    ]
    let api = RichStubProtocol.api()
    let resolved = try await RichArtifactLoader.resolve(link, api: api)
    let preview = try await RichArtifactLoader.read(resolved, kind: .csv, api: api, manual: false)
    #expect(preview == .table([["a", "b"], ["1", "2"]]))
    let requests = RichStubProtocol.seen
    #expect(requests.count == 2)
    let resolveURL = try #require(requests.first?.url)
    let resolve = try #require(URLComponents(url: resolveURL, resolvingAgainstBaseURL: false))
    #expect(resolve.path == "/v1/artifacts/resolve")
    #expect(Set(resolve.queryItems ?? []) == [URLQueryItem(name: "chat_id", value: "chat-1"), URLQueryItem(name: "path", value: "plots/a b.csv")])
    let readURL = try #require(requests.last?.url)
    let read = try #require(URLComponents(url: readURL, resolvingAgainstBaseURL: false))
    #expect(read.path == "/v1/files/read")
    #expect(Set(read.queryItems ?? []) == [
      URLQueryItem(name: "path", value: "/w/.refact/a/plots/a b.csv"), URLQueryItem(name: "line_start", value: "1"),
      URLQueryItem(name: "line_end", value: "24"),
    ])
    #expect(requests.allSatisfy { $0.value(forHTTPHeaderField: "Authorization") == "Bearer t" })
    #expect(!requests.contains { $0.url?.path == "/v1/files/open" })
  }

  @Test func mismatchedResolveResponseIsRejected() async {
    RichStubProtocol.routes = ["GET /v1/artifacts/resolve": (200, RichStubProtocol.body(resolution(["chat_id": .string("x")])))]
    await #expect(throws: RichArtifactError.invalidResponse) {
      _ = try await RichArtifactLoader.resolve(link, api: RichStubProtocol.api())
    }
  }

  @MainActor @Test func outsideWorkspaceNeedsAnExplicitOpen() async throws {
    let md = RichArtifactLink(chatID: "chat-1", relPath: "notes.md")
    var resolved = resolution(["rel_path": .string("notes.md"), "path": .string("/elsewhere/notes.md")])
    resolved["bytes"] = .number(10)
    RichStubProtocol.seen = []
    RichStubProtocol.routes = [
      "GET /v1/artifacts/resolve": (200, RichStubProtocol.body(resolved)),
      "GET /v1/files/read": (403, "{\"detail\":\"outside workspace\"}"),
      "POST /v1/files/open": (200, "{\"content\":\"# Hi\"}"),
    ]
    let model = RichArtifactModel(link: md)
    let api = RichStubProtocol.api()
    await model.load(api: api)
    #expect(model.preview == .needsExplicitOpen("outside workspace"))
    #expect(!RichStubProtocol.seen.contains { $0.httpMethod == "POST" }, "files/open must never run automatically")
    await model.openExplicitly(api: api)
    #expect(model.preview == .ready(.markdown("# Hi")))
    let open = try #require(RichStubProtocol.seen.last)
    #expect(open.httpMethod == "POST" && open.url?.path == "/v1/files/open")
    #expect(try JSONDecoder().decode(JSON.self, from: open.httpBody ?? Data()) == .object(["path": .string("/elsewhere/notes.md")]))
  }

  @MainActor @Test func missingTooLargeAndUnresolvableFilesSkipReads() async throws {
    RichStubProtocol.seen = []
    RichStubProtocol.routes = ["GET /v1/artifacts/resolve": (200, RichStubProtocol.body(resolution(["exists": .bool(false), "bytes": .null])))]
    let model = RichArtifactModel(link: link)
    await model.load(api: RichStubProtocol.api())
    #expect(model.preview == .skipped(nil))
    RichStubProtocol.routes = ["GET /v1/artifacts/resolve": (200, RichStubProtocol.body(resolution(["bytes": .number(3 * 1024 * 1024)])))]
    await model.load(api: RichStubProtocol.api())
    guard case .skipped(let reason?) = model.preview else {
      Issue.record("expected a size reason, got \(model.preview)")
      return
    }
    #expect(reason.hasPrefix("Too large to preview ("))
    #expect(!RichStubProtocol.seen.contains { $0.url?.path == "/v1/files/read" })
    RichStubProtocol.routes = ["GET /v1/artifacts/resolve": (404, "{\"detail\":\"Chat has no resolvable artifacts location\"}")]
    await model.load(api: RichStubProtocol.api())
    #expect(model.resolve == .failed("Chat has no resolvable artifacts location"))
  }
}

@Suite struct RichHighlighterTests {
  @Test func preservesSourceAcrossAppearanceAndExcerptChanges() {
    let source = "let url = \"🌿\"\r\n\t// note\nreturn 10"
    let dark = RichAttributed.highlighted(source, language: "swift", dark: true)
    let light = RichAttributed.highlighted(source, language: "swift", dark: false)
    #expect(String(dark.characters) == source)
    #expect(String(light.characters) == source)
    #expect(dark != light)
    #expect(RichHighlighter.excerpt(source, lines: 2) == "let url = \"🌿\"\r\n\t// note")
    #expect(RichHighlighter.excerpt(source, lines: nil) == source)
    #expect(RichHighlighter.excerpt("\n\nx", lines: 2) == "\n")
  }

  private func tokens(_ code: String, _ language: String) -> [(String, RichToken?)] {
    RichHighlighter.segments(code, language: language).map { ($0.text, $0.token) }
  }

  @Test func segmentsCoverTheSourceExactly() {
    let samples = [
      ("let s = \"a\\\"b\" // c\nfunc f() {}", "swift"), ("def f():\n    '''doc'''\n    return 0x1F", "python"),
      ("<a href=\"x\">t</a><!-- c -->", "html"), ("+a\n-b\n c", "diff"), ("SELECT 1 -- x", "sql"), ("plain", "unknown"),
    ]
    for (code, language) in samples {
      #expect(RichHighlighter.segments(code, language: language).map(\.text).joined() == code)
    }
  }

  @Test func classifiesCommonTokens() {
    let swift = tokens("let x = \"s\" // note\nreturn nil", "swift")
    #expect(swift.contains { $0 == ("let", .keyword) })
    #expect(swift.contains { $0 == ("\"s\"", .string) })
    #expect(swift.contains { $0 == ("// note", .comment) })
    #expect(swift.contains { $0 == ("nil", .literal) })
    #expect(tokens("SELECT * FROM t", "sql").contains { $0 == ("SELECT", .keyword) })
    #expect(tokens("x = 3.5e-2", "py").contains { $0 == ("3.5e-2", .number) })
    #expect(tokens("+added\n-removed", "diff").map(\.1) == [.inserted, .deleted])
    #expect(tokens("+a\r\n-b", "diff").map(\.1) == [.inserted, .deleted])
    #expect(tokens("x // c\r\nlet y", "swift").contains { $0 == ("let", .keyword) }, "CRLF ends a line comment")
    #expect(tokens("<b class=\"c\">", "html").contains { $0 == ("class", .attribute) })
    #expect(tokens(String(repeating: "a", count: RichHighlighter.maxCharacters + 1), "swift").count == 1)
    #expect(RichHighlighter.displayName("ts") == "TypeScript")
    #expect(RichHighlighter.displayName("") == "Text")
    #expect(RichHighlighter.displayName("zig") == "Zig")
  }
}

@Suite struct RichSummaryTests {
  @Test func compactSummariesDescribeHeavyBlocks() {
    let text = """
      # Plan
      Run **this**:
      ```swift
      let a = 1
      ```
      ```mermaid
      sequenceDiagram
      A->>B: hi
      ```
      ```html
      <p>x</p>
      ```
      | a | b |
      |---|---|
      | 1 | 2 |

      [Report](refact://artifact/c/r.html)
      ![chart](https://e.com/c.png)
      """
    #expect(RichSummary.compact(text, limit: 500) == "Plan Run this: [Swift code] [Sequence diagram] [HTML preview] [Table 2×1] 📎 Report [Image: chart]")
    #expect(RichSummary.compact("one two three four five six", limit: 12) == "one two…")
    #expect(RichSummary.compact("```html\n<p>partial", limit: 100) == "[HTML code]")
    #expect(RichMermaidKind.name("---\ntitle: x\n---\n%% c\nflowchart TD") == "Flowchart")
    #expect(RichMermaidKind.name("") == "Diagram")
  }
}
