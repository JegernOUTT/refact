import ImageIO
import SwiftUI

struct WatchDrawing {
  enum Mark {
    case shape(Path, Color?, Color?, CGFloat)
    case text(String, CGPoint, CGFloat, Color, UnitPoint)
  }

  let box: CGRect
  let marks: [Mark]
  let labels: [String]

  init?(_ source: String) {
    guard source.utf8.count <= 64 * 1024, case .success(let document) = RichSVG.sanitize(source)
    else { return nil }
    let reader = WatchSVGReader()
    let parser = XMLParser(data: Data(document.markup.utf8))
    parser.shouldResolveExternalEntities = false
    parser.delegate = reader
    guard parser.parse(), !reader.failed, let box = reader.box, !reader.marks.isEmpty else {
      return nil
    }
    self.box = box
    marks = reader.marks
    labels = reader.labels
  }

  func draw(in context: inout GraphicsContext, size: CGSize) {
    let scale = min(size.width / box.width, size.height / box.height)
    context.translateBy(x: size.width / 2, y: size.height / 2)
    context.scaleBy(x: scale, y: scale)
    context.translateBy(x: -box.midX, y: -box.midY)
    for mark in marks {
      switch mark {
      case .shape(let path, let fill, let stroke, let width):
        if let fill { context.fill(path, with: .color(fill)) }
        if let stroke, width > 0 { context.stroke(path, with: .color(stroke), lineWidth: width) }
      case .text(let value, let point, let font, let color, let anchor):
        let text = context.resolve(
          Text(verbatim: value).font(.system(size: font)).foregroundColor(color))
        let baseline = text.firstBaseline(in: text.measure(in: box.size))
        context.draw(text, at: CGPoint(x: point.x, y: point.y - baseline), anchor: anchor)
      }
    }
  }
}

private final class WatchSVGReader: NSObject, XMLParserDelegate {
  struct Paint {
    var fill: Color? = .black
    var stroke: Color?
    var width: CGFloat = 1
    var font: CGFloat = 16
    var anchor: UnitPoint = .topLeading
  }
  var box: CGRect?
  var marks = [WatchDrawing.Mark]()
  var labels = [String]()
  var failed = false
  private var stack = [Paint()]
  private var text = ""
  private var point: CGPoint?
  private var count = 0
  private enum Invalid: Error { case unsupported }

  private func number(_ raw: String) throws -> CGFloat {
    guard let n = Double(raw), n.isFinite, abs(n) <= 16_384 else { throw Invalid.unsupported }
    return CGFloat(n)
  }

  private func color(_ raw: String) throws -> Color? {
    let name = raw.lowercased()
    if name == "none" { return nil }
    if name == "currentcolor" { return .primary }
    let names = [
      "black": "000000", "white": "ffffff", "red": "ff0000", "blue": "0000ff", "green": "008000",
      "gray": "808080",
    ]
    guard var hex = names[name] ?? (name.hasPrefix("#") ? String(name.dropFirst()) : nil) else {
      throw Invalid.unsupported
    }
    if hex.count == 3 { hex = hex.map { "\($0)\($0)" }.joined() }
    guard hex.count == 6, hex.allSatisfy(\.isHexDigit), let rgb = UInt32(hex, radix: 16) else {
      throw Invalid.unsupported
    }
    return Color(
      red: Double(rgb >> 16) / 255, green: Double((rgb >> 8) & 255) / 255,
      blue: Double(rgb & 255) / 255)
  }

  func parser(
    _ parser: XMLParser, didStartElement name: String, namespaceURI: String?,
    qualifiedName: String?,
    attributes attrs: [String: String]
  ) {
    do { try add(name, attrs) } catch {
      failed = true
      parser.abortParsing()
    }
  }

  private func add(_ name: String, _ a: [String: String]) throws {
    count += 1
    guard count <= 256, stack.count < 20, point == nil, var paint = stack.last else {
      throw Invalid.unsupported
    }
    let keys: Set<String> = [
      "viewBox", "xmlns", "id", "role", "x", "y", "x1", "x2", "y1", "y2", "width", "height", "fill",
      "stroke", "stroke-width", "font-family", "font-size", "text-anchor", "rx", "ry", "r", "cx",
      "cy", "points", "d",
    ]
    guard a.keys.allSatisfy({ keys.contains($0) || $0.hasPrefix("aria-") }) else {
      throw Invalid.unsupported
    }
    func n(_ key: String, _ fallback: CGFloat = 0) throws -> CGFloat {
      guard let raw = a[key] else { return fallback }
      return try number(raw)
    }
    if let fill = a["fill"] { paint.fill = try color(fill) }
    if let stroke = a["stroke"] { paint.stroke = try color(stroke) }
    paint.width = try n("stroke-width", paint.width)
    paint.font = try n("font-size", paint.font)
    guard (0...128).contains(paint.width), (1...256).contains(paint.font) else {
      throw Invalid.unsupported
    }
    if let anchor = a["text-anchor"] {
      guard ["start", "middle", "end"].contains(anchor) else { throw Invalid.unsupported }
      paint.anchor = anchor == "middle" ? .top : anchor == "end" ? .topTrailing : .topLeading
    }
    stack.append(paint)
    var path = Path()
    switch name {
    case "svg":
      guard box == nil, let value = a["viewBox"] else { throw Invalid.unsupported }
      let b = try value.split { $0.isWhitespace || $0 == "," }.map { try number(String($0)) }
      guard b.count == 4, b[2] >= 1, b[3] >= 1 else { throw Invalid.unsupported }
      box = CGRect(x: b[0], y: b[1], width: b[2], height: b[3])
      return
    case "g", "desc", "title": return
    case "text":
      guard paint.fill != nil, paint.stroke == nil else { throw Invalid.unsupported }
      point = try CGPoint(x: n("x"), y: n("y"))
      text = ""
      return
    case "line":
      path.move(to: try CGPoint(x: n("x1"), y: n("y1")))
      path.addLine(to: try CGPoint(x: n("x2"), y: n("y2")))
    case "rect":
      let rect = try CGRect(x: n("x"), y: n("y"), width: n("width"), height: n("height"))
      let r = try n("rx", n("ry"))
      guard rect.size.width > 0, rect.size.height > 0, r >= 0, try n("ry", r) == r else {
        throw Invalid.unsupported
      }
      path.addRoundedRect(in: rect, cornerSize: CGSize(width: r, height: r))
    case "circle", "ellipse":
      let rx = try n(name == "circle" ? "r" : "rx")
      let ry = try n(name == "circle" ? "r" : "ry")
      guard rx > 0, ry > 0 else { throw Invalid.unsupported }
      path.addEllipse(
        in: try CGRect(x: n("cx") - rx, y: n("cy") - ry, width: rx * 2, height: ry * 2))
    case "polygon", "polyline":
      let points = try (a["points"] ?? "").split { $0.isWhitespace || $0 == "," }.map {
        try number(String($0))
      }
      guard points.count >= 4, points.count <= 1024, points.count.isMultiple(of: 2) else {
        throw Invalid.unsupported
      }
      path.addLines(
        stride(from: 0, to: points.count, by: 2).map { CGPoint(x: points[$0], y: points[$0 + 1]) })
      if name == "polygon" { path.closeSubpath() }
    case "path": path = try linearPath(a["d"] ?? "")
    default: throw Invalid.unsupported
    }
    guard paint.fill != nil || paint.stroke != nil else { return }
    marks.append(.shape(path, paint.fill, paint.stroke, paint.width))
  }

  private func linearPath(_ source: String) throws -> Path {
    let scanner = Scanner(string: source)
    scanner.charactersToBeSkipped = CharacterSet.whitespacesAndNewlines.union(
      CharacterSet(charactersIn: ","))
    var path = Path()
    var command = ""
    var p = CGPoint.zero
    var origin = CGPoint.zero
    func coordinate() throws -> CGFloat {
      guard let value = scanner.scanDouble(), value.isFinite, abs(value) <= 16_384 else {
        throw Invalid.unsupported
      }
      return CGFloat(value)
    }
    for _ in 0..<512 {
      if scanner.isAtEnd, !path.isEmpty { return path }
      if let op = scanner.scanCharacters(from: .letters) { command = op }
      if path.isEmpty && command.lowercased() != "m" { throw Invalid.unsupported }
      let base = command == command.lowercased() ? p : CGPoint.zero
      switch command.lowercased() {
      case "m", "l": p = try CGPoint(x: base.x + coordinate(), y: base.y + coordinate())
      case "h": p.x = try base.x + coordinate()
      case "v": p.y = try base.y + coordinate()
      case "z":
        path.closeSubpath()
        p = origin
        command = ""
        continue
      default: throw Invalid.unsupported
      }
      if command.lowercased() == "m" {
        path.move(to: p)
        origin = p
        command = command == "m" ? "l" : "L"
      } else {
        path.addLine(to: p)
      }
    }
    throw Invalid.unsupported
  }

  func parser(_ parser: XMLParser, foundCharacters string: String) {
    if point != nil { text += string }
  }

  func parser(
    _ parser: XMLParser, didEndElement name: String, namespaceURI: String?, qualifiedName: String?
  ) {
    guard let paint = stack.popLast() else {
      failed = true
      return
    }
    if name == "text", let point, let fill = paint.fill {
      let value = RichSummary.collapse(text)
      guard value.utf8.count <= 512 else {
        failed = true
        parser.abortParsing()
        return
      }
      labels.append(value)
      marks.append(.text(value, point, paint.font, fill, paint.anchor))
      self.point = nil
    }
  }
}

enum WatchMedia {
  static func thumbnail(_ data: Data) -> CGImage? {
    guard data.count <= 2_000_000, let source = CGImageSourceCreateWithData(data as CFData, nil),
      let type = CGImageSourceGetType(source) as String?,
      ["public.png", "public.jpeg", "com.compuserve.gif", "org.webmproject.webp"].contains(type),
      let info = CGImageSourceCopyPropertiesAtIndex(source, 0, nil) as? [CFString: Any],
      let width = info[kCGImagePropertyPixelWidth] as? Int,
      let height = info[kCGImagePropertyPixelHeight] as? Int,
      (1...8192).contains(width), (1...8192).contains(height), width * height <= 12_000_000
    else { return nil }
    let options: [CFString: Any] = [
      kCGImageSourceCreateThumbnailFromImageAlways: true,
      kCGImageSourceCreateThumbnailWithTransform: true, kCGImageSourceThumbnailMaxPixelSize: 640,
    ]
    return CGImageSourceCreateThumbnailAtIndex(source, 0, options as CFDictionary)
  }
}

#if os(watchOS)
  struct WatchGraphic: View {
    let source: RichImageSource
    let title: String
    var context: RichContext?
    @State private var preview: Preview?
    @State private var expanded = false
    private enum Preview {
      case vector(WatchDrawing)
      case raster(CGImage)
      case unavailable
    }

    var body: some View {
      VStack(alignment: .leading, spacing: 4) {
        switch preview {
        case .vector(let drawing):
          button(description: drawing.labels.joined(separator: ", ")) {
            Canvas { context, size in drawing.draw(in: &context, size: size) }
              .aspectRatio(drawing.box.width / drawing.box.height, contentMode: .fit)
          }
        case .raster(let image):
          button(description: "") { Image(decorative: image, scale: 1).resizable().scaledToFit() }
        case .unavailable:
          Label(title, systemImage: "photo").font(.footnote)
          Text("View on iPhone or Mac").font(.caption2).foregroundStyle(.secondary)
        case nil:
          HistoryLoading(label: "Loading \(title)", compact: true)
            .frame(minHeight: NativeLayout.target)
        }
      }
      .task(id: source) {
        preview = nil
        let result = await load()
        if !Task.isCancelled { preview = result }
      }
    }

    private func button<Graphic: View>(description: String, @ViewBuilder graphic: () -> Graphic)
      -> some View
    {
      let image = graphic()
      return Button {
        expanded = true
      } label: {
        image.frame(maxWidth: .infinity, maxHeight: 128).actionTarget()
      }
      .buttonStyle(.plain).accessibilityLabel(title).accessibilityValue(description)
      .accessibilityHint("Opens a larger view")
      .sheet(isPresented: $expanded) {
        ScrollView([.horizontal, .vertical]) { image.frame(width: 330).padding(6) }
          .navigationTitle(title)
      }
    }

    private func load() async -> Preview {
      switch source {
      case .svg(let code): return WatchDrawing(code).map(Preview.vector) ?? .unavailable
      case .raster(_, let payload):
        guard payload.utf8.count < 2_700_000, let data = RichImageSource.decode(payload: payload)
        else { return .unavailable }
        return WatchMedia.thumbnail(data).map(Preview.raster) ?? .unavailable
      case .artifact(let link):
        let kind = RichArtifactKind(fileName: link.fileName)
        guard let context, !context.inert, context.chatID == link.chatID,
          kind == .image || kind == .svg
        else { return .unavailable }
        do {
          let resolution = try await RichArtifactLoader.resolve(link, api: context.api)
          guard resolution.exists, let size = resolution.bytes,
            size <= (kind == .svg ? 65_536 : 2_000_000), !Task.isCancelled
          else { return .unavailable }
          switch try await RichArtifactLoader.read(
            resolution, kind: kind, api: context.api, manual: false)
          {
          case .image(let data):
            return WatchMedia.thumbnail(data).map(Preview.raster) ?? .unavailable
          case .svg(let document):
            return WatchDrawing(document.markup).map(Preview.vector) ?? .unavailable
          default: return .unavailable
          }
        } catch { return .unavailable }
      default: return .unavailable
      }
    }
  }
#endif
