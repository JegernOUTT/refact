import Foundation
#if os(watchOS)
import SwiftUI
#endif

/// An inert reading model, not an HTML sanitizer. Only the rows below reach
/// SwiftUI; there is no URL, form, action, or script execution path.
struct WatchHTMLDocument {
  struct Row: Equatable {
    enum Content: Equatable {
      case text, heading
      case progress(Double?)
      case checkbox(Bool)
      case range(Double, ClosedRange<Double>, step: Double?)
      case details(open: Bool)
      case svg(String)
    }

    var label: String
    let content: Content
    let parents: [Int]
    let disabled: Bool
  }

  let rows: [Row]
  let hasScripts: Bool
  var isEmpty: Bool { rows.isEmpty }
  var summary: String {
    RichSummary.truncate(rows.filter { $0.parents.isEmpty }.map(\.label).joined(separator: " "), limit: 160)
  }

  init(_ source: String) {
    guard source.utf8.count <= 64 * 1024 else {
      rows = []
      hasScripts = false
      return
    }
    let reader = WatchHTMLReader(source)
    rows = reader.read()
    hasScripts = reader.hasScripts
  }
}

/// Single forward pass over UTF-8. Use ASCII delimiters rather than Character
/// boundaries: e.g. a combining mark after '>' must not affect raw-text mode.
private final class WatchHTMLReader {
  typealias Row = WatchHTMLDocument.Row
  private let bytes: [UInt8]
  private var i = 0
  private var rows = [Row]()
  private var parents = [Int]()
  private var text = ""
  private var heading = false
  private var inSummary = false
  private var inLabel = false
  private var labelID: String?
  private var wrapped: Int?
  private var labels = [String: String]()
  private var ids = [Int: String]()
  private(set) var hasScripts = false

  init(_ source: String) { bytes = Array(source.utf8) }

  func read() -> [Row] {
    var tags = 0
    var svg: (start: Int, title: String)?
    var omitSVG = false
    var suppressed: [String] = []
    while i < bytes.count {
      let start = i
      guard take(60) else { // <
        while i < bytes.count, bytes[i] != 60 { i += 1 }
        if suppressed.isEmpty, svg == nil { text += string(start..<i) }
        continue
      }
      tags += 1
      guard tags <= 1024, rows.count <= 96 else { return [] }
      if bytes[i...].starts(with: [33, 45, 45]) { // !--
        i += 3
        while i < bytes.count, !bytes[i...].starts(with: [45, 45, 62]) { i += 1 }
        i = min(i + 3, bytes.count)
        continue
      }
      // A less-than sign in ordinary prose is not a tag opener.
      if i < bytes.count, !(65...90).contains(bytes[i]), !(97...122).contains(bytes[i]),
         ![33, 47, 63].contains(bytes[i]) {
        if suppressed.isEmpty, svg == nil { text += "<" }
        continue
      }
      let end = take(47) // /
      let name = word()
      if name.isEmpty {
        if suppressed.isEmpty, svg == nil { text += "<" }
        continue
      }
      guard !name.contains("<") else { break }
      if !end, name == "script" { hasScripts = true }
      guard let attrs = attributes() else { break }
      if !end, ["script", "style", "title", "textarea", "iframe", "xmp"].contains(name) {
        if svg != nil, name != "title" { omitSVG = true }
        skipRawText(name)
        continue
      }
      if let drawing = svg {
        if end, name == "svg" {
          if !omitSVG { add(drawing.title, .svg(string(drawing.start..<i))) }
          svg = nil
        }
        continue
      }
      if !end, name == "body", suppressed == ["head"] { suppressed.removeLast() }
      if end, suppressed.last == name {
        suppressed.removeLast()
      } else if !end, ["head", "template", "object", "select", "button", "noscript"].contains(name) {
        suppressed.append(name)
      } else if suppressed.isEmpty {
        if !end, name == "svg" {
          flush()
          omitSVG = false
          svg = (start, attrs["aria-label"] ?? "SVG drawing")
        } else {
          consume(name, end, attrs)
          if !end, name == "progress", bytes[i - 2] != 47 { suppressed.append(name) }
        }
      }
    }
    flush()
    guard rows.count <= 96 else { return [] }
    for (index, id) in ids {
      if let label = labels[id] { rows[index].label = label }
    }
    return rows
  }

  private func consume(_ tag: String, _ end: Bool, _ attrs: [String: String]) {
    switch tag {
    case "label":
      if end {
        let label = takeText()
        if !label.isEmpty {
          if let wrapped { rows[wrapped].label = label }
          else if let labelID { labels[labelID] = label }
          else { add(label, .text) }
        }
      } else {
        flush()
        labelID = attrs["for"]
        wrapped = nil
      }
      inLabel = !end
    case "summary":
      if end, inSummary, let index = parents.last {
        let title = takeText()
        if !title.isEmpty { rows[index].label = title }
      } else { flush() }
      inSummary = !end
    case "details":
      flush()
      if end { _ = parents.popLast() }
      else {
        add("Details", .details(open: attrs["open"] != nil))
        parents.append(rows.count - 1)
      }
    case "input", "progress":
      guard !end, attrs["hidden"] == nil else { return }
      let content: Row.Content
      let fallback: String
      if tag == "progress" {
        let total = number(attrs["max"]) ?? 1
        let ratio = number(attrs["value"]).map { min(1, max(0, $0 / (total > 0 ? total : 1))) }
        content = .progress(ratio)
        fallback = "Progress"
      } else {
        switch attrs["type"]?.lowercased() {
        case "checkbox":
          content = .checkbox(attrs["checked"] != nil)
          fallback = "Checkbox"
        case "range":
          guard let range = slider(attrs) else { return }
          content = range
          fallback = "Range"
        default: return
        }
      }
      if !inLabel { flush() }
      let label = [attrs["aria-label"], attrs["name"]].compactMap { $0 }.first { !$0.isEmpty }
      add(label ?? fallback, content, disabled: attrs["disabled"] != nil)
      if inLabel { wrapped = rows.count - 1 }
      ids[rows.count - 1] = attrs["id"]
    case "h1", "h2", "h3", "h4", "h5", "h6":
      flush()
      heading = !end
    case "p", "div", "br", "hr", "li", "section", "article", "tr", "header", "footer", "pre":
      if inSummary || inLabel { text += " " } else { flush() }
    case "td", "th": text += " "
    default: break
    }
  }

  private func takeText() -> String {
    defer { text = "" }
    return RichSummary.collapse(RichInlineParser.decodeEntities(text))
  }

  private func flush() {
    let value = takeText()
    if !value.isEmpty { add(value, heading ? .heading : .text) }
  }

  private func add(_ label: String, _ content: Row.Content, disabled: Bool = false) {
    rows.append(Row(label: label, content: content, parents: parents, disabled: disabled))
  }

  private func number(_ raw: String?) -> Double? {
    guard let raw, let n = Double(raw), n.isFinite, abs(n) <= 1_000_000 else { return nil }
    return n
  }

  private func slider(_ attrs: [String: String]) -> Row.Content? {
    let low = number(attrs["min"]) ?? 0
    let high = number(attrs["max"]) ?? 100
    let span = high - low
    guard span >= 0.000001 else { return nil }
    let value = min(high, max(low, number(attrs["value"]) ?? (low + span / 2)))
    if attrs["step"] == "any" { return .range(value, low...high, step: nil) }
    let step = number(attrs["step"]) ?? 1
    guard step > 0, (1...10_000).contains(span / step) else { return nil }
    let ticks = min((span / step).rounded(.down), ((value - low) / step).rounded())
    return .range(min(high, low + ticks * step), low...high, step: step)
  }

  // MARK: Tokenization

  private func string(_ range: Range<Int>) -> String { String(decoding: bytes[range], as: UTF8.self) }

  private func take(_ byte: UInt8) -> Bool {
    guard i < bytes.count, bytes[i] == byte else { return false }
    i += 1
    return true
  }

  private func space(_ byte: UInt8) -> Bool { byte == 32 || byte == 9 || byte == 10 || byte == 12 || byte == 13 }

  private func word() -> String {
    let start = i
    while i < bytes.count, !space(bytes[i]), ![47, 61, 62].contains(bytes[i]) { i += 1 }
    return string(start..<i).lowercased()
  }

  private func attributes() -> [String: String]? {
    var result = [String: String]()
    while i < bytes.count {
      if take(62) { return result } // >
      if space(bytes[i]) || bytes[i] == 47 { i += 1; continue }
      let key = word()
      guard !key.isEmpty, !key.contains("<") else { return nil }
      if key.hasPrefix("on") { hasScripts = true }
      while i < bytes.count, space(bytes[i]) { i += 1 }
      var value = ""
      if take(61) { // =
        while i < bytes.count, space(bytes[i]) { i += 1 }
        guard i < bytes.count else { return nil }
        let quote = bytes[i]
        if quote == 34 || quote == 39 {
          i += 1
          let start = i
          while i < bytes.count, bytes[i] != quote { i += 1 }
          value = string(start..<i)
          guard take(quote) else { return nil }
        } else {
          let start = i
          while i < bytes.count, !space(bytes[i]), bytes[i] != 62 {
            if bytes[i] == 47, i + 1 < bytes.count, bytes[i + 1] == 62 { break }
            i += 1
          }
          guard !bytes[start..<i].contains(60) else { return nil }
          value = string(start..<i)
        }
      }
      if ["type", "aria-label", "id", "for", "name", "min", "max", "step", "value", "checked",
          "disabled", "hidden", "open"].contains(key), result[key] == nil {
        result[key] = RichSummary.collapse(RichInlineParser.decodeEntities(value))
      }
    }
    return nil
  }

  /// Only a matching HTML end tag can leave raw text. Never tokenize '<' in
  /// JavaScript, CSS, or a string literal as markup (including at EOF).
  private func skipRawText(_ name: String) {
    let closing = "</" + name
    while i < bytes.count {
      // Legacy script comment escaping has a double-escaped mode in which
      // even a matching end tag can be literal. Decline ambiguous tails.
      if name == "script", bytes[i...].starts(with: [60, 33, 45, 45]) {
        i = bytes.count
        return
      }
      let after = i + closing.utf8.count
      if bytes[i] == 60, after < bytes.count,
         space(bytes[after]) || bytes[after] == 47 || bytes[after] == 62,
         string(i..<after).lowercased() == closing {
        i = after
        if attributes() == nil { i = bytes.count }
        return
      }
      i += 1
    }
  }
}

#if os(watchOS)
struct WatchHTMLNative: View {
  let document: WatchHTMLDocument
  // State belongs to the reader, not lazy cells. Scrolling or collapsing
  // a disclosure preserves changes; dismissing the sheet discards them.
  @State private var flags = [Int: Bool]()
  @State private var values = [Int: Double]()

  var body: some View {
    ForEach(document.rows.indices, id: \.self) { index in
      let row = document.rows[index]
      if row.parents.allSatisfy(isOpen) {
        render(row, at: index)
          .disabled(row.disabled)
          .fixedSize(horizontal: false, vertical: true)
      }
    }
  }

  private func isOpen(_ index: Int) -> Bool {
    guard case .details(let open) = document.rows[index].content else { return false }
    return flags[index] ?? open
  }

  @ViewBuilder private func render(_ row: WatchHTMLDocument.Row, at index: Int) -> some View {
    let label = Text(verbatim: row.label)
    switch row.content {
    case .heading: label.font(.headline).accessibilityAddTraits(.isHeader)
    case .text: label
    case .svg(let source): WatchGraphic(source: .svg(source), title: row.label)
    case .details:
      let open = isOpen(index)
      Button { flags[index] = !open } label: {
        HStack {
          label
          Spacer(minLength: 0)
          Image(systemName: open ? "chevron.up" : "chevron.down")
        }
      }
      .accessibilityLabel(label)
      .accessibilityValue(open ? "Expanded" : "Collapsed")
    case .checkbox(let checked):
      Toggle(isOn: Binding(get: { flags[index] ?? checked }, set: { flags[index] = $0 })) { label }
    case .progress(let fraction):
      VStack(alignment: .leading, spacing: 4) {
        label.font(.caption).accessibilityHidden(true)
        ProgressView(value: fraction).accessibilityLabel(label)
      }
    case .range(let initial, let bounds, let step):
      let value = Binding(get: { values[index] ?? initial }, set: { values[index] = $0 })
      let number = Text(value.wrappedValue, format: .number.precision(.fractionLength(0...6)))
      VStack(alignment: .leading, spacing: 2) {
        HStack {
          label
          Spacer(minLength: 0)
          number.monospacedDigit()
        }
        .font(.caption).accessibilityHidden(true)
        Group {
          if let step { Slider(value: value, in: bounds, step: step) }
          else { Slider(value: value, in: bounds) }
        }
        .accessibilityLabel(label).accessibilityValue(number)
      }
    }
  }
}
#endif
