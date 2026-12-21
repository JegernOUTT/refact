import Foundation

/// Locates the bundled KaTeX distribution. The Mac and iPhone app targets copy
/// `katex.min.js`, `katex.min.css` and the `fonts/` folder (as-is from the
/// GUI's locked `node_modules/katex/dist`) into the main bundle. Nothing is
/// fetched at runtime; without the files math falls back to its TeX source.
enum RichMathResources {
  static var scriptURL: URL? { resource("katex.min", "js") }
  static var styleURL: URL? { resource("katex.min", "css") }

  static func fontURL(_ file: String) -> URL? {
    let name = (file as NSString).deletingPathExtension
    let ext = (file as NSString).pathExtension
    guard !name.isEmpty, !name.contains("/"), !name.contains("..") else { return nil }
    return Bundle.main.url(forResource: name, withExtension: ext, subdirectory: "fonts")
      ?? Bundle.main.url(forResource: name, withExtension: ext)
  }

  private static func resource(_ name: String, _ ext: String) -> URL? {
    Bundle.main.url(forResource: name, withExtension: ext)
      ?? Bundle.main.url(forResource: name, withExtension: ext, subdirectory: "katex")
  }
}

enum RichMathFailure: Error, Equatable, LocalizedError {
  case notBundled
  case tooLarge
  case timeout
  case stopped
  case syntax(String)
  case output(String)

  var errorDescription: String? {
    switch self {
    case .notBundled: return "KaTeX is not bundled with this build."
    case .tooLarge: return "This formula is too large to typeset."
    case .timeout: return "Typesetting timed out."
    case .stopped: return "The math renderer stopped. Try again."
    case .syntax(let message): return message
    case .output(let message): return "KaTeX output was rejected: \(message)"
    }
  }

  /// Errors the user should see next to the source (web: `.katex-error` title).
  var isUserVisible: Bool {
    switch self {
    case .notBundled: return false
    default: return true
    }
  }
}

/// KaTeX policy shared by the renderer and tests.
///
/// The web transcript uses `rehype-katex` with defaults (`trust: false`); a
/// formula that fails to parse is shown as red source with the error as its
/// title. Here the input and the expansion work are additionally bounded.
enum RichMath {
  static let maxSourceLength = 4_000
  static let maxOutputBytes = 768 * 1024

  static func options(display: Bool) -> [String: Any] {
    [
      "displayMode": display,
      "throwOnError": true,
      "trust": false,
      "strict": "ignore",
      "output": "htmlAndMathml",
      "maxSize": 20,
      "maxExpand": 500,
      "globalGroup": false,
      "errorColor": "#cc0000",
    ]
  }

  static func cacheKey(_ tex: String, display: Bool) -> String {
    (display ? "D\u{0}" : "I\u{0}") + tex
  }

  /// Elements KaTeX emits for HTML+MathML output with `trust: false`.
  static let allowedTags: Set<String> = [
    "span", "math", "semantics", "annotation", "mrow", "mi", "mn", "mo", "ms", "mtext", "mspace", "msup", "msub",
    "msubsup", "mfrac", "msqrt", "mroot", "mover", "munder", "munderover", "mtable", "mtr", "mtd", "mlabeledtr",
    "mstyle", "mpadded", "mphantom", "menclose", "svg", "path", "line", "rect", "g",
  ]

  /// Tag-level allowlist over KaTeX output (text is entity-escaped by KaTeX):
  /// only known elements, no event handlers, links, sources or CSS URLs.
  /// Anything else falls back to the TeX source; the display page also has
  /// scripts off.
  static func isSafeOutput(_ html: String) -> Bool {
    guard html.utf8.count <= maxOutputBytes else { return false }
    var rest = html[...]
    while let open = rest.firstIndex(of: "<") {
      guard let close = rest[open...].firstIndex(of: ">") else { return false }
      var tag = rest[rest.index(after: open)..<close].lowercased()
      rest = rest[rest.index(after: close)...]
      if tag.hasPrefix("/") { tag.removeFirst() }
      let name = String(tag.prefix { $0.isLetter || $0.isNumber })
      guard allowedTags.contains(name) else { return false }
      let attributes = tag.dropFirst(name.count)
      if attributes.contains("url(") || attributes.contains("javascript:") || attributes.contains("expression(") {
        return false
      }
      if attributes.range(of: "(^|[\\s/])(on[a-z]+|href|xlink:href|src|srcdoc|formaction|action)\\s*=", options: .regularExpression) != nil {
        return false
      }
    }
    return true
  }

  /// Display page for rendered KaTeX HTML: the drawing CSP (no scripts, fonts
  /// and images only from `data:`), bundled KaTeX styles with inlined fonts.
  static func document(_ rendered: String, style: String, fontSize: Double) -> String {
    let size = String(format: "%.1f", max(8, min(fontSize, 48)))
    let safeStyle = style.replacingOccurrences(of: "<", with: "")
    return "<!DOCTYPE html><html><head>" + RichSandboxDocument.head(policy: RichSandboxDocument.drawingPolicy)
      + "<style>" + safeStyle + "</style>"
      + "<style>:root{color-scheme:light dark}html,body{margin:0;padding:0;color:CanvasText}"
      + "body{font:\(size)px/1.45 -apple-system,BlinkMacSystemFont,system-ui,sans-serif;-webkit-user-select:text;overflow-wrap:anywhere}"
      + ".katex-display{margin:0;padding:2px 0;overflow-x:auto;overflow-y:hidden}.katex-error{color:#cc0000}"
      + "a{color:LinkText;text-decoration:none}code{font:0.9em ui-monospace,Menlo,monospace;background:rgba(127,127,127,.14);border-radius:3px;padding:0 2px}"
      + "p{margin:0}</style></head><body>" + rendered + "</body></html>"
  }
}

/// HTML for a paragraph whose inline math needs real typesetting. Prose is
/// escaped here; only KaTeX fragments that passed `isSafeOutput` are spliced
/// in; links keep the targets that already passed the `RichLink` policy and
/// are routed natively when activated (the page itself navigates nowhere).
enum RichMathHTML {
  static func escape(_ s: String) -> String {
    var out = ""
    out.reserveCapacity(s.count)
    for ch in s {
      switch ch {
      case "&": out += "&amp;"
      case "<": out += "&lt;"
      case ">": out += "&gt;"
      case "\"": out += "&quot;"
      case "'": out += "&#39;"
      default: out.append(ch)
      }
    }
    return out
  }

  /// True when some inline math can't be shown faithfully as Unicode text.
  static func needsTypesetting(_ inlines: [RichInline]) -> Bool {
    mathSources(inlines).contains { !RichTeXUnicode.render($0).faithful }
  }

  static func mathSources(_ inlines: [RichInline]) -> [String] {
    var out: [String] = []
    func walk(_ items: [RichInline]) {
      for item in items {
        switch item {
        case .math(let tex): if !out.contains(tex) { out.append(tex) }
        case .emphasis(let c), .strong(let c), .strike(let c), .link(_, let c): walk(c)
        default: break
        }
      }
    }
    walk(inlines)
    return out
  }

  static func paragraph(_ inlines: [RichInline], math: [String: String], links: Bool) -> String {
    "<p>" + body(inlines, math: math, links: links) + "</p>"
  }

  private static func body(_ inlines: [RichInline], math: [String: String], links: Bool) -> String {
    var out = ""
    for inline in inlines {
      switch inline {
      case .text(let s): out += escape(s)
      case .code(let s): out += "<code>" + escape(s) + "</code>"
      case .math(let tex):
        if let html = math[tex], RichMath.isSafeOutput(html) {
          out += html
        } else {
          out += "<span class=\"katex-source\">" + escape(RichTeXUnicode.text(tex)) + "</span>"
        }
      case .emphasis(let c): out += "<em>" + body(c, math: math, links: links) + "</em>"
      case .strong(let c): out += "<strong>" + body(c, math: math, links: links) + "</strong>"
      case .strike(let c): out += "<s>" + body(c, math: math, links: links) + "</s>"
      case .link(let target, let c):
        let inner = body(c, math: math, links: links)
        if links, let target {
          out += "<a href=\"" + escape(RichAttributed.url(for: target).absoluteString) + "\">" + inner + "</a>"
        } else {
          out += inner
        }
      case .image(let alt, let source): out += "<em>" + escape(alt.isEmpty ? source : alt) + "</em>"
      case .lineBreak: out += "<br>"
      }
    }
    return out
  }

  /// Plain reading used as the accessibility label and copy fallback.
  static func plainText(_ inlines: [RichInline]) -> String {
    var out = ""
    for inline in inlines {
      switch inline {
      case .math(let tex): out += tex
      case .emphasis(let c), .strong(let c), .strike(let c), .link(_, let c): out += plainText(c)
      default: out += RichInline.plainText([inline])
      }
    }
    return out
  }
}

/// Parsed `katex.min.css`: `@font-face` rules are rewritten to embed only the
/// WOFF2 files of families the rendered HTML can use, as `data:` URLs (the
/// display page may load nothing else).
struct RichKaTeXStyle {
  struct FontFace: Equatable {
    var family: String
    var declarations: [String]
    var file: String
  }

  struct Rule {
    var selectors: [[String]]
    var families: Set<String>
    var text: String
  }

  private(set) var faces: [FontFace] = []
  private(set) var rules: [Rule] = []

  init(css: String) {
    for chunk in css.components(separatedBy: "}") {
      guard let open = chunk.firstIndex(of: "{") else { continue }
      let selector = chunk[..<open].trimmingCharacters(in: .whitespacesAndNewlines)
      let body = String(chunk[chunk.index(after: open)...])
      if selector.isEmpty || selector.contains("@") && selector != "@font-face" { continue }
      if selector == "@font-face" {
        var family = ""
        var file = ""
        var declarations: [String] = []
        for decl in body.components(separatedBy: ";") {
          let trimmed = decl.trimmingCharacters(in: .whitespaces)
          if trimmed.hasPrefix("src:") {
            file = Self.woff2(in: trimmed) ?? ""
          } else if !trimmed.isEmpty {
            if trimmed.hasPrefix("font-family:") {
              family = trimmed.dropFirst("font-family:".count).trimmingCharacters(in: CharacterSet(charactersIn: " \"'"))
            }
            declarations.append(trimmed)
          }
        }
        if !family.isEmpty, !file.isEmpty { faces.append(FontFace(family: family, declarations: declarations, file: file)) }
        continue
      }
      if body.range(of: "url(", options: .caseInsensitive) != nil { continue }
      let selectors = selector.components(separatedBy: ",").map(Self.classes)
      rules.append(Rule(selectors: selectors, families: Self.families(in: body), text: selector + "{" + body + "}"))
    }
  }

  /// Families referenced by rules whose class selectors all occur in `html`.
  func families(usedBy html: String) -> Set<String> {
    var classes: Set<String> = ["katex"]
    var rest = html[...]
    while let start = rest.range(of: "class=\"") {
      let tail = rest[start.upperBound...]
      guard let end = tail.firstIndex(of: "\"") else { break }
      for name in tail[..<end].split(separator: " ") { classes.insert(String(name)) }
      rest = tail[end...]
    }
    var used: Set<String> = []
    for rule in rules where !rule.families.isEmpty {
      if rule.selectors.contains(where: { !$0.isEmpty && $0.allSatisfy(classes.contains) }) {
        used.formUnion(rule.families)
      }
    }
    return used
  }

  func stylesheet(for html: String, font: (String) -> String?) -> String {
    let used = families(usedBy: html)
    var out = ""
    for face in faces where used.contains(face.family) {
      guard let base64 = font(face.file) else { continue }
      out += "@font-face{" + face.declarations.joined(separator: ";")
        + ";src:url(data:font/woff2;base64," + base64 + ") format(\"woff2\")}"
    }
    for rule in rules { out += rule.text }
    return out
  }

  private static func woff2(in src: String) -> String? {
    guard let range = src.range(of: "[A-Za-z0-9_-]+\\.woff2", options: .regularExpression) else { return nil }
    return String(src[range])
  }

  private static func classes(_ selector: String) -> [String] {
    var out: [String] = []
    var current: String?
    for ch in selector {
      if ch == "." {
        if let c = current, !c.isEmpty { out.append(c) }
        current = ""
      } else if var c = current {
        if ch.isLetter || ch.isNumber || ch == "-" || ch == "_" {
          c.append(ch)
          current = c
        } else {
          if !c.isEmpty { out.append(c) }
          current = nil
        }
      }
    }
    if let c = current, !c.isEmpty { out.append(c) }
    return out
  }

  private static func families(in body: String) -> Set<String> {
    var out: Set<String> = []
    var rest = body[...]
    while let range = rest.range(of: "KaTeX_[A-Za-z0-9]+", options: .regularExpression) {
      out.insert(String(rest[range]))
      rest = rest[range.upperBound...]
    }
    return out
  }
}

/// Loads and memoizes the bundled stylesheet and fonts.
@MainActor
final class RichMathStyleProvider {
  static let shared = RichMathStyleProvider()

  private var parsed: RichKaTeXStyle?
  private var fonts: [String: String] = [:]
  private let styleURL: URL?
  private let fontURL: (String) -> URL?

  init(styleURL: URL? = RichMathResources.styleURL, fontURL: @escaping (String) -> URL? = RichMathResources.fontURL) {
    self.styleURL = styleURL
    self.fontURL = fontURL
  }

  func stylesheet(for html: String) throws -> String {
    if parsed == nil {
      guard let styleURL, let css = try? String(contentsOf: styleURL, encoding: .utf8), !css.isEmpty else {
        throw RichMathFailure.notBundled
      }
      parsed = RichKaTeXStyle(css: css)
    }
    return parsed!.stylesheet(for: html) { file in
      if let hit = fonts[file] { return hit }
      guard let url = fontURL(file), let data = try? Data(contentsOf: url), data.count <= 512 * 1024 else { return nil }
      let encoded = data.base64EncodedString()
      fonts[file] = encoded
      return encoded
    }
  }

  func document(_ rendered: String, fontSize: Double) throws -> String {
    RichMath.document(rendered, style: try stylesheet(for: rendered), fontSize: fontSize)
  }
}
