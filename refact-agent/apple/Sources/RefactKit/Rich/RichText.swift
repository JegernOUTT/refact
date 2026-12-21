import SwiftUI

#if os(macOS)
  import AppKit
#elseif canImport(UIKit)
  import UIKit
#endif

/// Shared rendering context for Rich views.
struct RichContext {
  let api: APIClient
  let chatID: String
  /// Untrusted excerpts (artifact Markdown previews): links are display-only,
  /// images show their alt text and URL, special fences render as code.
  var inert = false
}

/// Converts parsed inline Markdown into a SwiftUI `AttributedString`.
enum RichAttributed {
  static func make(_ inlines: [RichInline], links: Bool = true) -> AttributedString {
    var out = AttributedString()
    append(inlines, to: &out, intent: [], strike: false, links: links)
    return out
  }

  static func url(for link: RichLink) -> URL {
    switch link {
    case .external(let url), .app(let url): return url
    case .artifact(let artifact): return artifact.url
    }
  }

  private static func append(
    _ inlines: [RichInline], to out: inout AttributedString, intent: InlinePresentationIntent, strike: Bool, links: Bool
  ) {
    for inline in inlines {
      switch inline {
      case .text(let text):
        out += styled(links ? text : TranscriptWire.visible(text), intent: intent, strike: strike)
      case .code(let code):
        var piece = styled(code, intent: intent.union(.code), strike: strike)
        piece.backgroundColor = Color.secondary.opacity(0.14)
        out += piece
      case .math(let tex):
        #if os(watchOS)
          out += styled(RichTeXUnicode.watchText(tex), intent: intent, strike: strike)
        #else
          out += styled(RichTeXUnicode.text(tex), intent: intent, strike: strike)
        #endif
      case .emphasis(let children):
        append(children, to: &out, intent: intent.union(.emphasized), strike: strike, links: links)
      case .strong(let children):
        append(children, to: &out, intent: intent.union(.stronglyEmphasized), strike: strike, links: links)
      case .strike(let children):
        append(children, to: &out, intent: intent, strike: true, links: links)
      case .link(let target, let children):
        var piece = AttributedString()
        append(children, to: &piece, intent: intent, strike: strike, links: links)
        if links, let target {
          piece.link = url(for: target)
          if case .artifact = target {
            piece = styled("⧉ ", intent: intent, strike: false) + piece
            piece.link = url(for: target)
          }
        }
        out += piece
      case .image(let alt, let source):
        let title = alt.isEmpty ? (links ? source : "Image") : alt
        var piece = styled(links ? title : TranscriptWire.visible(title), intent: intent.union(.emphasized), strike: strike)
        piece.foregroundColor = Color.secondary
        out += piece
      case .lineBreak:
        out += AttributedString("\n")
      }
    }
  }

  private static func styled(_ text: String, intent: InlinePresentationIntent, strike: Bool) -> AttributedString {
    var piece = AttributedString(text)
    if !intent.isEmpty { piece.inlinePresentationIntent = intent }
    if strike { piece.strikethroughStyle = .single }
    return piece
  }

  static func headingFont(_ level: Int) -> Font {
    switch level {
    case 1: return .title2.weight(.bold)
    case 2: return .title3.weight(.semibold)
    case 3: return .headline
    default: return .subheadline.weight(.semibold)
    }
  }

  static func color(_ token: RichToken, dark: Bool) -> Color {
    let rgb: Int
    switch token {
    case .keyword: rgb = dark ? 0xff8ad8 : 0x95236a
    case .string, .deleted: rgb = dark ? 0xff9487 : 0xa93024
    case .comment: rgb = dark ? 0xadb5bf : 0x56616f
    case .number, .tag: rgb = dark ? 0x89bdff : 0x16549b
    case .literal, .meta: rgb = dark ? 0xd0adff : 0x6538a5
    case .type: rgb = dark ? 0x7cd6d1 : 0x006360
    case .attribute: rgb = dark ? 0xf3be78 : 0x884407
    case .inserted: rgb = dark ? 0x8ed997 : 0x206c39
    }
    return Color(.sRGB, red: Double(rgb >> 16) / 255, green: Double((rgb >> 8) & 255) / 255,
                 blue: Double(rgb & 255) / 255)
  }

  static func highlighted(_ code: String, language: String, dark: Bool) -> AttributedString {
    var out = AttributedString()
    for segment in RichHighlighter.segments(code, language: language) {
      var piece = AttributedString(segment.text)
      if let token = segment.token {
        piece.foregroundColor = RichAttributed.color(token, dark: dark)
        if token == .comment { piece.inlinePresentationIntent = .emphasized }
      }
      out += piece
    }
    return out
  }
}

/// Swift String equality deliberately ignores canonical Unicode differences.
/// Rendered source (including code, URL paths and copyable text) must not.
struct RichSource: Equatable, Sendable {
  let text: String

  static func == (lhs: Self, rhs: Self) -> Bool {
    lhs.text.utf8.count == rhs.text.utf8.count && lhs.text.utf8.elementsEqual(rhs.text.utf8)
  }
}

/// A serial worker per workload. Checking the cache *inside* the actor
/// coalesces equal cold requests without a task per key or detached work.
actor RichRenderWorker<Input: Sendable, Output: Sendable> {
  private let prepare: @Sendable (Input) -> Output

  init(prepare: @escaping @Sendable (Input) -> Output) { self.prepare = prepare }

  func render(_ input: Input) -> Output? {
    guard !Task.isCancelled else { return nil }
    let output = prepare(input)
    return Task.isCancelled ? nil : output
  }
}

/// NSCache supports concurrent access; no API/session or view state is stored here.
final class RichRenderCache<Value: Sendable>: @unchecked Sendable {
  private final class Box {
    let value: Value
    init(_ value: Value) { self.value = value }
  }
  private let cache = NSCache<NSData, Box>()

  init(count: Int, bytes: Int) {
    cache.countLimit = count
    cache.totalCostLimit = bytes
  }

  func cached(_ key: Data) -> Value? { cache.object(forKey: key as NSData)?.value }

  func value(_ key: Data, create: () -> Value) -> Value {
    if let hit = cached(key) { return hit }
    let value = create()
    cache.setObject(Box(value), forKey: key as NSData, cost: key.count)
    return value
  }
}

struct RichHighlightRequest: Equatable, Sendable {
  let source: RichSource
  let language: RichSource
  let dark: Bool

  init(code: String, language: String, dark: Bool) {
    source = RichSource(text: code)
    self.language = RichSource(text: language)
    self.dark = dark
  }

  private static let cache = RichRenderCache<AttributedString>(count: 160, bytes: 4 * 1024 * 1024)
  static let worker = RichRenderWorker<Self, AttributedString> { request in
    let code = request.source.text
    let language = request.language.text
    var key = Data("\(request.dark):\(language.utf8.count):".utf8)
    key.append(contentsOf: language.utf8)
    key.append(contentsOf: code.utf8)
    return cache.value(key) { RichAttributed.highlighted(code, language: language, dark: request.dark) }
  }
}

struct RichHighlightedText: View {
  let request: RichHighlightRequest
  @State private var result: (RichHighlightRequest, AttributedString)?

  init(_ code: String, language: String, dark: Bool) {
    request = RichHighlightRequest(code: code, language: language, dark: dark)
  }

  var body: some View {
    let code = request.source.text
    let text = result.flatMap { $0.0 == request ? Text($0.1) : nil } ?? Text(verbatim: code)
    text.task(id: request) {
      guard result?.0 != request, code.utf8.count <= 3 * RichHighlighter.maxCharacters,
        code.utf16.count <= RichHighlighter.maxCharacters,
        let output = await RichHighlightRequest.worker.render(request), !Task.isCancelled else { return }
      result = (request, output)
    }
  }
}

final class RichDocumentCache: Sendable {
  static let shared = RichDocumentCache()
  static let worker = RichRenderWorker<String, RichDocument> { shared.document($0) }
  static let immediateBytes = 2_048
  private let cache = RichRenderCache<RichDocument>(count: 240, bytes: 8 * 1024 * 1024)

  func immediate(_ text: String) -> RichDocument? {
    if text.utf8.count <= Self.immediateBytes { return document(text) }
    return cache.cached(Data(text.utf8))
  }

  func document(_ text: String) -> RichDocument {
    cache.value(Data(text.utf8)) { RichMarkdown.parse(text) }
  }
}

enum RichPlatform {
  static func image(_ data: Data) -> Image? {
    #if os(macOS)
      return NSImage(data: data).map { Image(nsImage: $0) }
    #else
      return UIImage(data: data).map { Image(uiImage: $0) }
    #endif
  }

  static func pixelSize(_ data: Data) -> CGSize? {
    #if os(macOS)
      guard let rep = NSImage(data: data)?.representations.first else { return nil }
      return CGSize(width: rep.pixelsWide, height: rep.pixelsHigh)
    #else
      guard let image = UIImage(data: data) else { return nil }
      return CGSize(width: image.size.width * image.scale, height: image.size.height * image.scale)
    #endif
  }

  static var canCopy: Bool {
    #if os(macOS) || os(iOS) || os(visionOS)
      return true
    #else
      return false
    #endif
  }

  static func copy(_ text: String) {
    #if os(macOS)
      NSPasteboard.general.clearContents()
      NSPasteboard.general.setString(text, forType: .string)
    #elseif os(iOS) || os(visionOS)
      UIPasteboard.general.string = text
    #endif
  }
}

private struct RichInternalLinkKey: EnvironmentKey {
  static let defaultValue: (@MainActor (URL) -> Bool)? = nil
}

extension EnvironmentValues {
  /// Opens `refact://chat|task|worktree…` links and `#/…` content routes.
  /// Returns whether the link was opened; without a handler internal links
  /// show "Internal link navigation is unavailable here." like the web GUI.
  var richInternalLinkHandler: (@MainActor (URL) -> Bool)? {
    get { self[RichInternalLinkKey.self] }
    set { self[RichInternalLinkKey.self] = newValue }
  }
}

extension View {
  func richInternalLinkHandler(_ handler: @escaping @MainActor (URL) -> Bool) -> some View {
    environment(\.richInternalLinkHandler, handler)
  }
}
