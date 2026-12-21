import Foundation
import SwiftUI

// Native rendering of model-authored app icons. The engine reduces bundle SVG to
// bounded geometry (apps/icon.rs); this re-validates it like isAppIconArtwork in
// apps.ts and draws it with SwiftUI paths. No markup is ever parsed or rendered.

struct AppIconNode: Equatable, Hashable, Sendable {
  let tag: String
  let attrs: [String: String]
  let children: [AppIconNode]
}

struct AppIconArtwork: Equatable, Hashable, Sendable {
  let viewBox: [Double]
  let nodes: [AppIconNode]

  static let tags: Set<String> = [
    "g", "path", "line", "polyline", "polygon", "rect", "circle", "ellipse",
  ]
  static let numeric: Set<String> = [
    "x", "y", "x1", "y1", "x2", "y2", "cx", "cy", "r", "rx", "ry", "width", "height",
    "stroke-width", "stroke-miterlimit", "opacity", "fill-opacity", "stroke-opacity",
  ]

  static func parse(_ value: JSON) -> AppIconArtwork? {
    guard value.appsIsObject, value["nodes"].appsIsArray else { return nil }
    let box = value["view_box"].array
    guard value["view_box"].appsIsArray, box.count == 4 else { return nil }
    var numbers: [Double] = []
    for item in box {
      guard let n = item.double, n.isFinite, abs(n) <= 4096 else { return nil }
      numbers.append(n)
    }
    guard numbers[2] > 0, numbers[3] > 0 else { return nil }
    var count = 0
    var bytes = 0
    func node(_ n: JSON, _ depth: Int) -> AppIconNode? {
      count += 1
      guard count <= 64, depth <= 8, n.appsIsObject, let tag = n["tag"].string,
        tags.contains(tag), n["attrs"].appsIsObject, n["children"].appsIsArray
      else { return nil }
      if tag != "g" && !n["children"].array.isEmpty { return nil }
      var attrs: [String: String] = [:]
      for (key, raw) in n["attrs"].object {
        guard let v = raw.string, AppsText.jsLength(v) <= 4096 else { return nil }
        bytes += AppsText.jsLength(v)
        guard bytes <= 16384, valid(key: key, value: v, tag: tag) else { return nil }
        attrs[key] = v
      }
      var children: [AppIconNode] = []
      for child in n["children"].array {
        guard let parsed = node(child, depth + 1) else { return nil }
        children.append(parsed)
      }
      return AppIconNode(tag: tag, attrs: attrs, children: children)
    }
    var nodes: [AppIconNode] = []
    for n in value["nodes"].array {
      guard let parsed = node(n, 0) else { return nil }
      nodes.append(parsed)
    }
    return AppIconArtwork(viewBox: numbers, nodes: nodes)
  }

  static func valid(key: String, value v: String, tag: String) -> Bool {
    switch key {
    case "fill", "stroke": return AppIconPaint.parse(v) != nil
    case "stroke-linecap": return ["butt", "round", "square"].contains(v)
    case "stroke-linejoin": return ["miter", "round", "bevel"].contains(v)
    case "fill-rule", "clip-rule": return ["nonzero", "evenodd"].contains(v)
    case "d" where tag == "path":
      guard let first = v.unicodeScalars.first, first == "M" || first == "m",
        v.unicodeScalars.count > 1
      else { return false }
      return v.unicodeScalars.allSatisfy {
        "MmZzLlHhVvCcSsQqTtAaeE0123456789+.,-".unicodeScalars.contains($0)
          || $0.properties.isWhitespace
      }
    case "points" where tag == "polyline" || tag == "polygon":
      return !v.isEmpty
        && v.unicodeScalars.allSatisfy {
          "0123456789eE+.,-".unicodeScalars.contains($0) || $0.properties.isWhitespace
        }
    default:
      let trimmed = v.trimmingCharacters(in: .whitespacesAndNewlines)
      guard numeric.contains(key), !trimmed.isEmpty, let n = Double(trimmed), n.isFinite
      else { return false }
      return abs(n) <= 4096
    }
  }
}

enum AppIconPaint: Equatable {
  case none
  case current
  case rgba(Double, Double, Double, Double)

  static func parse(_ v: String) -> AppIconPaint? {
    if v == "none" { return AppIconPaint.none }
    if v == "currentColor" { return .current }
    guard v.hasPrefix("#") else { return nil }
    let hex = Array(v.utf8.dropFirst())
    guard [3, 6, 8].contains(hex.count), hex.allSatisfy(AppsText.isHex) else { return nil }
    func value(_ b: UInt8) -> Int {
      switch b {
      case 48...57: return Int(b) - 48
      case 65...70: return Int(b) - 55
      default: return Int(b) - 87
      }
    }
    if hex.count == 3 {
      let c = hex.map { Double(value($0) * 17) / 255 }
      return .rgba(c[0], c[1], c[2], 1)
    }
    var parts: [Double] = []
    var i = 0
    while i < hex.count {
      parts.append(Double(value(hex[i]) * 16 + value(hex[i + 1])) / 255)
      i += 2
    }
    return .rgba(parts[0], parts[1], parts[2], parts.count == 4 ? parts[3] : 1)
  }
}

/// Bounded SVG path data parser producing a SwiftUI Path (M L H V C S Q T A Z).
struct AppSVGPath {
  private let chars: [UInt8]
  private var i = 0

  static func path(_ d: String) -> Path? {
    var parser = AppSVGPath(chars: Array(d.utf8))
    return parser.run()
  }

  private init(chars: [UInt8]) { self.chars = chars }

  private mutating func skip() {
    while i < chars.count, chars[i] == 32 || chars[i] == 44 || (9...13).contains(chars[i]) {
      i += 1
    }
  }

  private mutating func number() -> Double? {
    skip()
    let start = i
    if i < chars.count, chars[i] == 43 || chars[i] == 45 { i += 1 }
    var digits = false
    while i < chars.count, (48...57).contains(chars[i]) {
      i += 1
      digits = true
    }
    if i < chars.count, chars[i] == 46 {
      i += 1
      while i < chars.count, (48...57).contains(chars[i]) {
        i += 1
        digits = true
      }
    }
    guard digits else {
      i = start
      return nil
    }
    if i < chars.count, chars[i] == 101 || chars[i] == 69 {
      var j = i + 1
      if j < chars.count, chars[j] == 43 || chars[j] == 45 { j += 1 }
      var exp = false
      while j < chars.count, (48...57).contains(chars[j]) {
        j += 1
        exp = true
      }
      if exp { i = j }
    }
    let text = String(decoding: chars[start..<i], as: UTF8.self)
    guard let n = Double(text), n.isFinite, abs(n) <= 1_000_000 else { return nil }
    return n
  }

  private mutating func flag() -> Bool? {
    skip()
    guard i < chars.count, chars[i] == 48 || chars[i] == 49 else { return nil }
    defer { i += 1 }
    return chars[i] == 49
  }

  private mutating func hasNumber() -> Bool {
    skip()
    guard i < chars.count else { return false }
    let c = chars[i]
    return (48...57).contains(c) || c == 43 || c == 45 || c == 46
  }

  private mutating func run() -> Path? {
    var path = Path()
    var current = CGPoint.zero
    var start = CGPoint.zero
    var lastCubic: CGPoint?
    var lastQuad: CGPoint?
    var command: UInt8 = 0
    var segments = 0
    skip()
    while i < chars.count {
      segments += 1
      if segments > 4096 { return nil }
      let c = chars[i]
      if (65...90).contains(c) || (97...122).contains(c) {
        command = c
        i += 1
      } else if command == 0 || command == 90 || command == 122 || !hasNumber() {
        return nil
      }
      let relative = (97...122).contains(command)
      let base = relative ? current : .zero
      func pt(_ x: Double, _ y: Double) -> CGPoint { CGPoint(x: base.x + x, y: base.y + y) }
      switch command {
      case 77, 109:  // M m
        guard let x = number(), let y = number() else { return nil }
        current = pt(x, y)
        start = current
        path.move(to: current)
        command = relative ? 108 : 76
        lastCubic = nil
        lastQuad = nil
      case 76, 108:  // L l
        guard let x = number(), let y = number() else { return nil }
        current = pt(x, y)
        path.addLine(to: current)
        lastCubic = nil
        lastQuad = nil
      case 72, 104:  // H h
        guard let x = number() else { return nil }
        current = CGPoint(x: relative ? current.x + x : x, y: current.y)
        path.addLine(to: current)
        lastCubic = nil
        lastQuad = nil
      case 86, 118:  // V v
        guard let y = number() else { return nil }
        current = CGPoint(x: current.x, y: relative ? current.y + y : y)
        path.addLine(to: current)
        lastCubic = nil
        lastQuad = nil
      case 67, 99:  // C c
        guard let x1 = number(), let y1 = number(), let x2 = number(), let y2 = number(),
          let x = number(), let y = number()
        else { return nil }
        let c2 = pt(x2, y2)
        let end = pt(x, y)
        path.addCurve(to: end, control1: pt(x1, y1), control2: c2)
        lastCubic = c2
        lastQuad = nil
        current = end
      case 83, 115:  // S s
        guard let x2 = number(), let y2 = number(), let x = number(), let y = number()
        else { return nil }
        let c1 = lastCubic.map { CGPoint(x: 2 * current.x - $0.x, y: 2 * current.y - $0.y) }
          ?? current
        let c2 = pt(x2, y2)
        let end = pt(x, y)
        path.addCurve(to: end, control1: c1, control2: c2)
        lastCubic = c2
        lastQuad = nil
        current = end
      case 81, 113:  // Q q
        guard let x1 = number(), let y1 = number(), let x = number(), let y = number()
        else { return nil }
        let control = pt(x1, y1)
        let end = pt(x, y)
        path.addQuadCurve(to: end, control: control)
        lastQuad = control
        lastCubic = nil
        current = end
      case 84, 116:  // T t
        guard let x = number(), let y = number() else { return nil }
        let control = lastQuad.map { CGPoint(x: 2 * current.x - $0.x, y: 2 * current.y - $0.y) }
          ?? current
        let end = pt(x, y)
        path.addQuadCurve(to: end, control: control)
        lastQuad = control
        lastCubic = nil
        current = end
      case 65, 97:  // A a
        guard let rx = number(), let ry = number(), let rotation = number(),
          let large = flag(), let sweep = flag(), let x = number(), let y = number()
        else { return nil }
        let end = pt(x, y)
        Self.arc(
          &path, from: current, to: end, rx: rx, ry: ry, degrees: rotation, large: large,
          sweep: sweep)
        current = end
        lastCubic = nil
        lastQuad = nil
      case 90, 122:  // Z z
        path.closeSubpath()
        current = start
        lastCubic = nil
        lastQuad = nil
      default:
        return nil
      }
      skip()
    }
    return path
  }

  /// SVG 1.1 F.6.5 endpoint-to-center conversion, emitted as cubic segments.
  static func arc(
    _ path: inout Path, from p0: CGPoint, to p1: CGPoint, rx rxIn: Double, ry ryIn: Double,
    degrees: Double, large: Bool, sweep: Bool
  ) {
    if p0 == p1 { return }
    var rx = abs(rxIn)
    var ry = abs(ryIn)
    if rx == 0 || ry == 0 {
      path.addLine(to: p1)
      return
    }
    let phi = degrees * .pi / 180
    let cosPhi = cos(phi)
    let sinPhi = sin(phi)
    let dx = (p0.x - p1.x) / 2
    let dy = (p0.y - p1.y) / 2
    let x1p = cosPhi * dx + sinPhi * dy
    let y1p = -sinPhi * dx + cosPhi * dy
    let lambda = (x1p * x1p) / (rx * rx) + (y1p * y1p) / (ry * ry)
    if lambda > 1 {
      rx *= lambda.squareRoot()
      ry *= lambda.squareRoot()
    }
    let num = rx * rx * ry * ry - rx * rx * y1p * y1p - ry * ry * x1p * x1p
    let den = rx * rx * y1p * y1p + ry * ry * x1p * x1p
    var coef = den == 0 ? 0 : (max(0, num) / den).squareRoot()
    if large == sweep { coef = -coef }
    let cxp = coef * rx * y1p / ry
    let cyp = -coef * ry * x1p / rx
    let cx = cosPhi * cxp - sinPhi * cyp + (p0.x + p1.x) / 2
    let cy = sinPhi * cxp + cosPhi * cyp + (p0.y + p1.y) / 2
    func angle(_ ux: Double, _ uy: Double, _ vx: Double, _ vy: Double) -> Double {
      let dot = ux * vx + uy * vy
      let len = (ux * ux + uy * uy).squareRoot() * (vx * vx + vy * vy).squareRoot()
      var a = acos(max(-1, min(1, dot / len)))
      if ux * vy - uy * vx < 0 { a = -a }
      return a
    }
    let theta1 = angle(1, 0, (x1p - cxp) / rx, (y1p - cyp) / ry)
    var delta = angle((x1p - cxp) / rx, (y1p - cyp) / ry, (-x1p - cxp) / rx, (-y1p - cyp) / ry)
    if !sweep && delta > 0 { delta -= 2 * .pi }
    if sweep && delta < 0 { delta += 2 * .pi }
    let count = max(1, Int((abs(delta) / (.pi / 2)).rounded(.up)))
    let step = delta / Double(count)
    let k = 4.0 / 3.0 * tan(step / 4)
    var t = theta1
    func point(_ a: Double) -> CGPoint {
      CGPoint(
        x: cx + rx * cos(a) * cosPhi - ry * sin(a) * sinPhi,
        y: cy + rx * cos(a) * sinPhi + ry * sin(a) * cosPhi)
    }
    func derivative(_ a: Double) -> CGPoint {
      CGPoint(
        x: -rx * sin(a) * cosPhi - ry * cos(a) * sinPhi,
        y: -rx * sin(a) * sinPhi + ry * cos(a) * cosPhi)
    }
    for index in 0..<count {
      let t2 = t + step
      let a = point(t)
      let b = index == count - 1 ? p1 : point(t2)
      let da = derivative(t)
      let db = derivative(t2)
      path.addCurve(
        to: b, control1: CGPoint(x: a.x + k * da.x, y: a.y + k * da.y),
        control2: CGPoint(x: b.x - k * db.x, y: b.y - k * db.y))
      t = t2
    }
  }

  static func points(_ text: String) -> [CGPoint]? {
    var parser = AppSVGPath(chars: Array(text.utf8))
    var values: [Double] = []
    while parser.hasNumber() {
      guard let n = parser.number() else { return nil }
      values.append(n)
    }
    parser.skip()
    guard parser.i == parser.chars.count, values.count >= 4, values.count % 2 == 0 else {
      return nil
    }
    return stride(from: 0, to: values.count, by: 2).map { CGPoint(x: values[$0], y: values[$0 + 1]) }
  }
}

struct AppIconStyle {
  var fill: AppIconPaint = .rgba(0, 0, 0, 1)
  var stroke: AppIconPaint = .none
  var strokeWidth = 1.0
  var lineCap: CGLineCap = .butt
  var lineJoin: CGLineJoin = .miter
  var miterLimit = 4.0
  var evenOdd = false
  var opacity = 1.0
  var fillOpacity = 1.0
  var strokeOpacity = 1.0

  func applying(_ attrs: [String: String]) -> AppIconStyle {
    var s = self
    func n(_ key: String) -> Double? {
      attrs[key].flatMap { Double($0.trimmingCharacters(in: .whitespacesAndNewlines)) }
    }
    if let v = attrs["fill"], let p = AppIconPaint.parse(v) { s.fill = p }
    if let v = attrs["stroke"], let p = AppIconPaint.parse(v) { s.stroke = p }
    if let v = n("stroke-width") { s.strokeWidth = max(0, v) }
    if let v = n("stroke-miterlimit") { s.miterLimit = max(1, v) }
    if let v = n("opacity") { s.opacity *= min(1, max(0, v)) }
    if let v = n("fill-opacity") { s.fillOpacity = min(1, max(0, v)) }
    if let v = n("stroke-opacity") { s.strokeOpacity = min(1, max(0, v)) }
    switch attrs["stroke-linecap"] {
    case "round": s.lineCap = .round
    case "square": s.lineCap = .square
    case "butt": s.lineCap = .butt
    default: break
    }
    switch attrs["stroke-linejoin"] {
    case "round": s.lineJoin = .round
    case "bevel": s.lineJoin = .bevel
    case "miter": s.lineJoin = .miter
    default: break
    }
    if let rule = attrs["fill-rule"] { s.evenOdd = rule == "evenodd" }
    return s
  }
}

enum AppIconRenderer {
  static func geometry(_ node: AppIconNode) -> Path? {
    func n(_ key: String) -> Double {
      node.attrs[key].flatMap { Double($0.trimmingCharacters(in: .whitespacesAndNewlines)) } ?? 0
    }
    switch node.tag {
    case "path":
      return node.attrs["d"].flatMap(AppSVGPath.path)
    case "line":
      var p = Path()
      p.move(to: CGPoint(x: n("x1"), y: n("y1")))
      p.addLine(to: CGPoint(x: n("x2"), y: n("y2")))
      return p
    case "polyline", "polygon":
      guard let points = node.attrs["points"].flatMap(AppSVGPath.points) else { return nil }
      var p = Path()
      p.addLines(points)
      if node.tag == "polygon" { p.closeSubpath() }
      return p
    case "rect":
      let w = n("width")
      let h = n("height")
      guard w > 0, h > 0 else { return nil }
      var rx = node.attrs["rx"] != nil ? n("rx") : n("ry")
      var ry = node.attrs["ry"] != nil ? n("ry") : n("rx")
      rx = min(max(0, rx), w / 2)
      ry = min(max(0, ry), h / 2)
      let rect = CGRect(x: n("x"), y: n("y"), width: w, height: h)
      return rx > 0 && ry > 0
        ? Path(roundedRect: rect, cornerSize: CGSize(width: rx, height: ry)) : Path(rect)
    case "circle":
      let r = n("r")
      guard r > 0 else { return nil }
      return Path(ellipseIn: CGRect(x: n("cx") - r, y: n("cy") - r, width: 2 * r, height: 2 * r))
    case "ellipse":
      let rx = n("rx")
      let ry = n("ry")
      guard rx > 0, ry > 0 else { return nil }
      return Path(
        ellipseIn: CGRect(x: n("cx") - rx, y: n("cy") - ry, width: 2 * rx, height: 2 * ry))
    default:
      return nil
    }
  }

  static func draw(_ artwork: AppIconArtwork, in context: inout GraphicsContext, size: CGSize) {
    let box = artwork.viewBox
    let scale = min(size.width / box[2], size.height / box[3])
    context.translateBy(
      x: (size.width - box[2] * scale) / 2, y: (size.height - box[3] * scale) / 2)
    context.scaleBy(x: scale, y: scale)
    context.translateBy(x: -box[0], y: -box[1])
    for node in artwork.nodes { draw(node, style: AppIconStyle(), in: &context) }
  }

  private static func shading(_ paint: AppIconPaint, opacity: Double) -> GraphicsContext.Shading? {
    switch paint {
    case .none: return nil
    case .current: return .style(.foreground.opacity(opacity))
    case .rgba(let r, let g, let b, let a):
      return .color(Color(.sRGB, red: r, green: g, blue: b, opacity: a * opacity))
    }
  }

  private static func draw(_ node: AppIconNode, style parent: AppIconStyle, in context: inout GraphicsContext) {
    let style = parent.applying(node.attrs)
    if node.tag == "g" {
      for child in node.children { draw(child, style: style, in: &context) }
      return
    }
    guard let path = geometry(node) else { return }
    if node.tag != "line",
      let fill = shading(style.fill, opacity: style.opacity * style.fillOpacity)
    {
      context.fill(path, with: fill, style: FillStyle(eoFill: style.evenOdd))
    }
    if style.strokeWidth > 0,
      let stroke = shading(style.stroke, opacity: style.opacity * style.strokeOpacity)
    {
      context.stroke(
        path, with: stroke,
        style: StrokeStyle(
          lineWidth: style.strokeWidth, lineCap: style.lineCap, lineJoin: style.lineJoin,
          miterLimit: style.miterLimit))
    }
  }
}

/// Lucide identifiers supported by the web rail, mapped to SF Symbols.
enum AppIconSymbols {
  static let fallback = "macwindow"
  static let map: [String: String] = [
    "activity": "waveform.path.ecg",
    "app-window": "macwindow",
    "bar-chart": "chart.bar",
    "book-open": "book",
    "bug": "ladybug",
    "calendar": "calendar",
    "check-square": "checkmark.square",
    "database": "cylinder.split.1x2",
    "file-text": "doc.text",
    "git-branch": "arrow.triangle.branch",
    "globe": "globe",
    "kanban": "rectangle.split.3x1",
    "layout-dashboard": "square.grid.2x2",
    "list-todo": "checklist",
    "map": "map",
    "message-square": "message",
    "network": "network",
    "notebook": "book.closed",
    "pie-chart": "chart.pie",
    "server": "server.rack",
    "settings": "gearshape",
    "table": "tablecells",
    "terminal": "terminal",
    "timer": "timer",
    "workflow": "flowchart",
  ]

  static func symbol(for icon: String?) -> String {
    guard let icon, icon.hasPrefix("lucide:") else { return fallback }
    return map[String(icon.dropFirst("lucide:".count))] ?? fallback
  }
}

/// Decorative: the adjacent app name supplies the accessible label.
struct AppIconView: View {
  let icon: String?
  let artwork: AppIconArtwork?
  var size: CGFloat = 28

  var body: some View {
    Group {
      if let artwork {
        Canvas { context, canvasSize in
          AppIconRenderer.draw(artwork, in: &context, size: canvasSize)
        }
      } else {
        Image(systemName: AppIconSymbols.symbol(for: icon))
          .resizable()
          .scaledToFit()
          .padding(size * 0.12)
      }
    }
    .frame(width: size, height: size)
    .accessibilityHidden(true)
  }
}
