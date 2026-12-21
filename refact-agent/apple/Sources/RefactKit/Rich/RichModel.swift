import Foundation

/// Parsed Markdown document rendered by `RichContent`.
///
/// The grammar follows the web transcript renderer (`gui/src/components/Markdown`):
/// CommonMark + GFM (tables, task lists, strikethrough, autolink literals),
/// `remark-breaks` (every newline inside a paragraph is a line break), math
/// (`$…$`, `$$…$$`, `\(…\)`, `\[…\]`), artifact cards for lines holding only a
/// `refact://artifact/…` link, and special fences (`mermaid`, `svg`, `html`).
struct RichDocument: Hashable, Sendable {
  var blocks: [RichBlock]
}

/// Where a Markdown link may lead. Anything else renders as plain text.
enum RichLink: Hashable, Sendable {
  /// `http`, `https` or `mailto`, opened by the system.
  case external(URL)
  /// A chat artifact, resolved and previewed through the authorized API.
  case artifact(RichArtifactLink)
  /// Other `refact://` targets and `#/…` content routes, handed to the host app.
  case app(URL)
}

/// `refact://artifact/<chat id>/<relative path>` (see `gui/src/utils/artifactLinks.ts`).
struct RichArtifactLink: Hashable, Sendable, Identifiable {
  let chatID: String
  let relPath: String

  var id: String { url.absoluteString }
  var fileName: String { relPath.split(separator: "/").last.map(String.init) ?? relPath }
  var url: URL {
    let path = relPath.split(separator: "/", omittingEmptySubsequences: false)
      .map { APIClient.segment(String($0)) }.joined(separator: "/")
    return URL(string: "refact://artifact/\(chatID)/\(path)")!
  }
}

indirect enum RichInline: Hashable, Sendable {
  case text(String)
  case code(String)
  case emphasis([RichInline])
  case strong([RichInline])
  case strike([RichInline])
  /// A link whose target failed the URL policy keeps its text and has a `nil` target.
  case link(RichLink?, [RichInline])
  case image(alt: String, source: String)
  case math(String)
  case lineBreak
}

enum RichAlignment: Hashable, Sendable {
  case none, left, center, right
}

struct RichTable: Hashable, Sendable {
  var alignments: [RichAlignment]
  var header: [[RichInline]]
  var rows: [[[RichInline]]]
}

struct RichListItem: Hashable, Sendable {
  /// `nil` for ordinary items, otherwise the GFM task checkbox state.
  var task: Bool?
  var blocks: [RichBlock]
}

struct RichList: Hashable, Sendable {
  var ordered: Bool
  var start: Int
  var tight: Bool
  var items: [RichListItem]
}

enum RichBlock: Hashable, Sendable {
  case heading(level: Int, content: [RichInline])
  case paragraph([RichInline])
  /// `language` is the lowercased first word of the info string. `closed` is
  /// false for a fence still open at the end of the text (streaming).
  case code(language: String, code: String, closed: Bool)
  case quote([RichBlock])
  case list(RichList)
  case table(RichTable)
  case rule
  case math(String)
  case artifact(RichArtifactLink, title: String)
  case image(alt: String, source: String, link: RichLink?)
}

/// How a fenced code block is presented.
enum RichFence: Hashable, Sendable {
  case code, mermaid, svg, html

  /// Mirrors `DIAGRAM_LANGUAGES` / `ARTIFACT_LANGUAGES` in `renderUtils.ts`.
  /// An unterminated fence is always plain code, the native equivalent of
  /// `maskIncompleteSpecialCodeFences`: partial HTML, SVG or diagrams never
  /// reach a renderer while a message is still streaming.
  static func kind(language: String, closed: Bool) -> RichFence {
    guard closed else { return .code }
    switch language {
    case "mermaid": return .mermaid
    case "svg": return .svg
    case "html": return .html
    default: return .code
    }
  }
}

extension RichInline {
  /// Visible text without formatting, used for titles, alt text and summaries.
  static func plainText(_ inlines: [RichInline]) -> String {
    var out = ""
    for inline in inlines {
      switch inline {
      case .text(let s), .code(let s), .math(let s): out += s
      case .emphasis(let c), .strong(let c), .strike(let c), .link(_, let c): out += plainText(c)
      case .image(let alt, _): out += alt
      case .lineBreak: out += "\n"
      }
    }
    return out
  }
}
