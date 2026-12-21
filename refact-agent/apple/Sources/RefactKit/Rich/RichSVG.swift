import Foundation

/// A sanitized SVG drawing ready for the script-free drawing sandbox.
struct RichSVGDocument: Hashable, Sendable {
  /// Serialized, allowlisted SVG markup. When the natural size is known the
  /// root is rewritten to `width="100%"` without a height so it scales with
  /// its `viewBox` (`makeCrispSvg`).
  let markup: String
  /// Natural size in CSS pixels, or 0 when the source gives no usable size.
  let width: Double
  let height: Double

  var aspectRatio: Double? { width > 0 && height > 0 ? width / height : nil }
}

enum RichSVGError: Error, Equatable, LocalizedError {
  case notSVG
  case tooLarge
  case declarations
  case malformed(String)

  var errorDescription: String? {
    switch self {
    case .notSVG: return "The source is not an SVG document."
    case .tooLarge: return "The SVG is too large to draw."
    case .declarations: return "SVG files with entity declarations are not drawn."
    case .malformed(let detail): return "The SVG could not be parsed: \(detail)"
    }
  }
}

/// Allowlist sanitizer for SVG (the web uses DOMPurify's svg profile plus
/// `stripExternalRefs`). Scripts, event handlers, foreign content, external
/// references (`href`, `url(…)`, `@import`) and unknown elements are removed.
/// The result is drawn with content JavaScript disabled, a CSP without network
/// and a dead proxy, so the sanitizer is one of several layers.
enum RichSVG {
  static let maxBytes = 2 * 1024 * 1024
  static let maxElements = 60_000

  static func sanitize(_ source: String, allowForeignObject: Bool = false) -> Result<RichSVGDocument, RichSVGError> {
    guard source.utf8.count <= maxBytes else { return .failure(.tooLarge) }
    guard let start = source.range(of: "<svg", options: .caseInsensitive) else { return .failure(.notSVG) }
    if source.range(of: "<!ENTITY", options: .caseInsensitive) != nil
      || source.range(of: "<!DOCTYPE[^>]*\\[", options: [.regularExpression, .caseInsensitive]) != nil
    {
      return .failure(.declarations)
    }
    var body = source[start.lowerBound...]
    if let end = body.range(of: "</svg>", options: [.caseInsensitive, .backwards]) {
      body = body[..<end.upperBound]
    }
    let writer = SVGWriter(allowForeignObject: allowForeignObject)
    let parser = XMLParser(data: Data(body.utf8))
    parser.shouldResolveExternalEntities = false
    parser.shouldProcessNamespaces = false
    parser.shouldReportNamespacePrefixes = false
    parser.delegate = writer
    let ok = parser.parse()
    if let failure = writer.failure { return .failure(failure) }
    guard ok else {
      return .failure(.malformed(parser.parserError?.localizedDescription ?? "invalid XML"))
    }
    guard writer.sawRoot else { return .failure(.notSVG) }
    return .success(RichSVGDocument(markup: writer.output, width: writer.width, height: writer.height))
  }

  /// Port of `parseSvgMeta` (`renderUtils.ts`).
  static func meta(viewBox: String?, width: String?, height: String?) -> (viewBox: String, width: Double, height: Double)? {
    var vbWidth = 0.0
    var vbHeight = 0.0
    if let viewBox {
      let parts = viewBox.split(whereSeparator: { $0 == "," || $0.isWhitespace }).map { parseFloat(String($0)) }
      if parts.count == 4, parts.allSatisfy({ $0 != nil && $0!.isFinite }) {
        vbWidth = parts[2]!
        vbHeight = parts[3]!
      }
    }
    func absolute(_ value: String?, fallback: Double) -> Double {
      guard let value, !value.isEmpty, !value.contains("%") else { return fallback }
      let parsed = parseFloat(value) ?? 0
      return parsed != 0 && parsed.isFinite ? parsed : fallback
    }
    let w = absolute(width, fallback: vbWidth)
    let h = absolute(height, fallback: vbHeight)
    guard w > 0, h > 0 else { return nil }
    return (viewBox ?? "0 0 \(format(w)) \(format(h))", w, h)
  }

  /// JavaScript `parseFloat`: the longest numeric prefix.
  static func parseFloat(_ text: String) -> Double? {
    let trimmed = text.trimmingCharacters(in: .whitespaces)
    var end = trimmed.startIndex
    var seenDigit = false
    var seenDot = false
    var seenExp = false
    var i = trimmed.startIndex
    while i < trimmed.endIndex {
      let c = trimmed[i]
      if c.isASCII, c.isNumber {
        seenDigit = true
        end = trimmed.index(after: i)
      } else if (c == "+" || c == "-"), i == trimmed.startIndex || "eE".contains(trimmed[trimmed.index(before: i)]) {
      } else if c == ".", !seenDot, !seenExp {
        seenDot = true
      } else if (c == "e" || c == "E"), seenDigit, !seenExp {
        seenExp = true
      } else {
        break
      }
      i = trimmed.index(after: i)
    }
    guard seenDigit else { return nil }
    return Double(trimmed[..<end])
  }

  static func format(_ value: Double) -> String {
    value.rounded() == value && abs(value) < 1e15 ? String(Int64(value)) : String(value)
  }

  /// True when the value references anything but an in-document fragment.
  static func hasExternalURL(_ value: String) -> Bool {
    var rest = Substring(value)
    while let range = rest.range(of: "url(", options: .caseInsensitive) {
      let after = rest[range.upperBound...].drop(while: { $0 == " " || $0 == "'" || $0 == "\"" })
      if !after.hasPrefix("#") { return true }
      rest = rest[range.upperBound...]
    }
    return false
  }

  static func sanitizeCSS(_ css: String) -> String {
    var out = css.replacingOccurrences(
      of: "@import[^;]*;?", with: "", options: [.regularExpression, .caseInsensitive])
    out = out.replacingOccurrences(
      of: "url\\(\\s*(?![\\s'\"]*#)[^)]*\\)", with: "none", options: [.regularExpression, .caseInsensitive])
    out = out.replacingOccurrences(of: "expression\\(", with: "(", options: [.regularExpression, .caseInsensitive])
    return out
  }

  static func escapeText(_ text: String) -> String {
    text.replacingOccurrences(of: "&", with: "&amp;").replacingOccurrences(of: "<", with: "&lt;")
      .replacingOccurrences(of: ">", with: "&gt;")
  }

  static func escapeAttribute(_ text: String) -> String {
    escapeText(text).replacingOccurrences(of: "\"", with: "&quot;")
  }

  static let elements: Set<String> = [
    "svg", "g", "defs", "symbol", "use", "title", "desc", "path", "rect", "circle", "ellipse",
    "line", "polyline", "polygon", "text", "tspan", "textPath", "marker", "clipPath", "mask",
    "pattern", "image", "linearGradient", "radialGradient", "stop", "filter", "feBlend",
    "feColorMatrix", "feComponentTransfer", "feComposite", "feConvolveMatrix",
    "feDiffuseLighting", "feDisplacementMap", "feDistantLight", "feDropShadow", "feFlood",
    "feFuncA", "feFuncB", "feFuncG", "feFuncR", "feGaussianBlur", "feImage", "feMerge",
    "feMergeNode", "feMorphology", "feOffset", "fePointLight", "feSpecularLighting",
    "feSpotLight", "feTile", "feTurbulence", "style", "switch", "view", "animate",
    "animateMotion", "animateTransform", "mpath", "set",
  ]

  static let foreignElements: Set<String> = [
    "div", "span", "p", "br", "b", "strong", "i", "em", "u", "s", "code", "pre", "small", "sub",
    "sup", "ul", "ol", "li", "table", "thead", "tbody", "tr", "td", "th", "hr", "label",
  ]

  static let attributes: Set<String> = Set("""
    accent-height accumulate additive alignment-baseline amplitude ascent attributeName attributeType azimuth baseFrequency baseline-shift begin bias by class clip clipPathUnits clip-path clip-rule color color-interpolation color-interpolation-filters color-rendering cx cy d dx dy diffuseConstant direction display divisor dominant-baseline dur edgeMode elevation end exponent fill fill-opacity fill-rule filter filterUnits flood-color flood-opacity font-family font-size font-size-adjust font-stretch font-style font-variant font-weight fr from fx fy gradientTransform gradientUnits height href id image-rendering in in2 intercept k k1 k2 k3 k4 kernelMatrix kernelUnitLength keyPoints keySplines keyTimes lang lengthAdjust letter-spacing lighting-color limitingConeAngle marker-end marker-mid marker-start markerHeight markerUnits markerWidth mask maskContentUnits maskUnits max min mode numOctaves offset opacity operator order orient origin overflow paint-order path pathLength patternContentUnits patternTransform patternUnits points pointsAtX pointsAtY pointsAtZ preserveAlpha preserveAspectRatio primitiveUnits r radius refX refY repeatCount repeatDur restart result role rotate rx ry scale seed shape-rendering slope specularConstant specularExponent spreadMethod startOffset stdDeviation stitchTiles stop-color stop-opacity stroke stroke-dasharray stroke-dashoffset stroke-linecap stroke-linejoin stroke-miterlimit stroke-opacity stroke-width style surfaceScale systemLanguage tableValues targetX targetY text-anchor text-decoration text-rendering textLength to transform transform-origin type values vector-effect version viewBox visibility width word-spacing writing-mode x x1 x2 xChannelSelector xlink:href xlink:title xml:space xmlns xmlns:xlink y y1 y2 yChannelSelector z
    """.split(whereSeparator: { $0 == " " || $0 == "\n" }).map(String.init))

  static let namespaces: Set<String> = [
    "http://www.w3.org/2000/svg", "http://www.w3.org/1999/xlink", "http://www.w3.org/1999/xhtml",
  ]
}

private final class SVGWriter: NSObject, XMLParserDelegate {
  let allowForeignObject: Bool
  var output = ""
  var failure: RichSVGError?
  var sawRoot = false
  var width = 0.0
  var height = 0.0

  private enum Frame {
    case emitted(String)
    case unwrapped
    case void
  }

  private var stack: [Frame] = []
  private var skipDepth = 0
  private var foreignDepth = 0
  private var styleDepth = 0
  private var styleBuffer = ""
  private var elementCount = 0

  init(allowForeignObject: Bool) {
    self.allowForeignObject = allowForeignObject
  }

  private func fail(_ parser: XMLParser, _ error: RichSVGError) {
    if failure == nil { failure = error }
    parser.abortParsing()
  }

  func parser(
    _ parser: XMLParser, didStartElement elementName: String, namespaceURI: String?,
    qualifiedName qName: String?, attributes attributeDict: [String: String] = [:]
  ) {
    if skipDepth > 0 {
      skipDepth += 1
      return
    }
    let name = elementName.hasPrefix("svg:") ? String(elementName.dropFirst(4)) : elementName
    if !sawRoot {
      guard name == "svg" else { return fail(parser, .notSVG) }
      sawRoot = true
    }
    elementCount += 1
    guard elementCount <= RichSVG.maxElements, stack.count < 256 else { return fail(parser, .tooLarge) }
    if foreignDepth > 0 {
      let lower = name.lowercased()
      guard RichSVG.foreignElements.contains(lower) else {
        skipDepth = 1
        return
      }
      let attrs = attributeDict.filter { ["class", "style", "xmlns"].contains($0.key) }
      output += "<\(lower)\(serialize(attrs, element: lower))>"
      if ["br", "hr"].contains(lower) {
        stack.append(.void)
      } else {
        stack.append(.emitted(lower))
      }
      return
    }
    if name == "a" {
      stack.append(.unwrapped)
      return
    }
    let allowed = RichSVG.elements.contains(name) || (name == "foreignObject" && allowForeignObject)
    guard allowed else {
      skipDepth = 1
      return
    }
    var attrs = attributeDict
    if stack.isEmpty {
      attrs = rootAttributes(attributeDict)
    }
    output += "<\(name)\(serialize(attrs, element: name))>"
    stack.append(.emitted(name))
    if name == "foreignObject" { foreignDepth += 1 }
    if name == "style" {
      styleDepth += 1
      styleBuffer = ""
    }
  }

  func parser(_ parser: XMLParser, didEndElement elementName: String, namespaceURI: String?, qualifiedName qName: String?) {
    if skipDepth > 0 {
      skipDepth -= 1
      return
    }
    guard let frame = stack.popLast() else { return }
    switch frame {
    case .unwrapped, .void:
      return
    case .emitted(let name):
      if name == "style", styleDepth > 0 {
        output += RichSVG.escapeText(RichSVG.sanitizeCSS(styleBuffer))
        styleBuffer = ""
        styleDepth -= 1
      }
      if name == "foreignObject" { foreignDepth -= 1 }
      output += "</\(name)>"
    }
  }

  func parser(_ parser: XMLParser, foundCharacters string: String) {
    guard skipDepth == 0, !stack.isEmpty else { return }
    if styleDepth > 0 {
      styleBuffer += string
    } else {
      output += RichSVG.escapeText(string)
    }
  }

  func parser(_ parser: XMLParser, foundCDATA CDATABlock: Data) {
    self.parser(parser, foundCharacters: String(decoding: CDATABlock, as: UTF8.self))
  }

  func parser(_ parser: XMLParser, parseErrorOccurred parseError: Error) {
    if failure == nil, !sawRoot || output.isEmpty {
      failure = .malformed(parseError.localizedDescription)
    } else if failure == nil {
      failure = .malformed(parseError.localizedDescription)
    }
  }

  private func rootAttributes(_ attrs: [String: String]) -> [String: String] {
    var out = attrs
    out["xmlns"] = "http://www.w3.org/2000/svg"
    if let meta = RichSVG.meta(viewBox: attrs["viewBox"], width: attrs["width"], height: attrs["height"]) {
      width = meta.width
      height = meta.height
      out["viewBox"] = meta.viewBox
      out["width"] = "100%"
      out["height"] = nil
      out["style"] = nil
    }
    return out
  }

  private func serialize(_ attrs: [String: String], element: String) -> String {
    var out = ""
    for key in attrs.keys.sorted() {
      guard let raw = attrs[key] else { continue }
      let allowed =
        RichSVG.attributes.contains(key) || key.hasPrefix("data-") || key.hasPrefix("aria-")
      guard allowed, !key.lowercased().hasPrefix("on") else { continue }
      let compact = raw.lowercased().filter { !$0.isWhitespace && !($0.unicodeScalars.first.map(RichURLPolicy.isControl) ?? false) }
      if compact.contains("javascript:") || compact.contains("vbscript:") || compact.contains("data:text/html") { continue }
      if key == "href" || key == "xlink:href" {
        guard raw.hasPrefix("#") || compact.hasPrefix("data:image/") else { continue }
      }
      if key == "xmlns" || key == "xmlns:xlink" {
        guard RichSVG.namespaces.contains(raw) else { continue }
      }
      if key == "attributeName", ["href", "xlink:href"].contains(compact) { continue }
      if key == "style", compact.contains("expression(") || compact.contains("@import") || compact.contains("-moz-binding") || compact.contains("behavior:") {
        continue
      }
      if RichSVG.hasExternalURL(raw) { continue }
      out += " \(key)=\"\(RichSVG.escapeAttribute(raw))\""
    }
    return out
  }
}
