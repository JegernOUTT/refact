import Foundation

/// Markdown → `RichDocument`. Pure, deterministic and platform independent.
enum RichMarkdown {
  /// Upper bound for the parsed text; longer input is cut with a visible note
  /// instead of stalling the main thread.
  static let maxCharacters = 400_000
  static let maxTableCells = 4_096

  static func parse(_ text: String) -> RichDocument {
    var source = text
    var truncated = false
    if source.utf16.count > maxCharacters {
      source = String(source.prefix(maxCharacters))
      truncated = true
    }
    source = source.replacingOccurrences(of: "\r\n", with: "\n")
      .replacingOccurrences(of: "\r", with: "\n")
      .replacingOccurrences(of: "\u{0}", with: "\u{FFFD}")
    var parser = RichBlockParser()
    let raw = parser.blocks(source.components(separatedBy: "\n").map(MDLine.init), depth: 0)
    var blocks = parser.finalize(raw)
    if truncated {
      blocks.append(.paragraph([.emphasis([.text("Message truncated for display.")])]))
    }
    return RichDocument(blocks: blocks)
  }

  /// Link reference label matching: case-insensitive, whitespace collapsed.
  static func normalizeLabel(_ label: String) -> String {
    label.lowercased().split(whereSeparator: { $0.isWhitespace }).joined(separator: " ")
  }
}

// MARK: - Lines

struct MDLine {
  let text: String
  let b: [UInt8]

  init(_ text: String) {
    self.text = text
    b = Array(text.utf8)
  }

  var isBlank: Bool { b.allSatisfy { $0 == 32 || $0 == 9 } }

  /// Leading whitespace width in columns (tabs stop every 4) and the byte
  /// offset of the first non-whitespace character.
  var indent: (cols: Int, index: Int) {
    var col = 0
    var i = 0
    while i < b.count {
      if b[i] == 32 {
        col += 1
      } else if b[i] == 9 {
        col += 4 - col % 4
      } else {
        break
      }
      i += 1
    }
    return (col, i)
  }

  func rest(from index: Int) -> String { String(decoding: b[min(index, b.count)...], as: UTF8.self) }

  static func strip(_ text: String, columns n: Int) -> String {
    let u = text.utf8
    var col = 0
    var idx = u.startIndex
    while idx < u.endIndex, col < n {
      let c = u[idx]
      if c == 32 {
        col += 1
      } else if c == 9 {
        let width = 4 - col % 4
        if col + width > n {
          return String(repeating: " ", count: col + width - n) + String(text[u.index(after: idx)...])
        }
        col += width
      } else {
        break
      }
      idx = u.index(after: idx)
    }
    return String(text[idx...])
  }
}

private func isDigit(_ c: UInt8) -> Bool { c >= 48 && c <= 57 }
private func isSpaceOrTab(_ c: UInt8) -> Bool { c == 32 || c == 9 }

private indirect enum RawBlock {
  case heading(Int, String)
  case paragraph(String)
  case code(String, String, Bool)
  case quote([RawBlock])
  case list(ordered: Bool, start: Int, tight: Bool, items: [RawItem])
  case table([RichAlignment], [String], [[String]])
  case rule
  case math(String)
}

private struct RawItem {
  var task: Bool?
  var blocks: [RawBlock]
}

struct MDFence {
  let indent: Int
  let char: UInt8
  let count: Int
  let info: String

  var language: String {
    String(info.split(whereSeparator: { $0 == " " || $0 == "\t" }).first ?? "").lowercased()
  }

  static func open(_ l: MDLine) -> MDFence? {
    let (cols, i) = l.indent
    guard cols <= 3, i < l.b.count, l.b[i] == 96 || l.b[i] == 126 else { return nil }
    let ch = l.b[i]
    var j = i
    while j < l.b.count, l.b[j] == ch { j += 1 }
    guard j - i >= 3 else { return nil }
    if ch == 96, l.b[j...].contains(96) { return nil }
    let info = String(decoding: l.b[j...], as: UTF8.self).trimmingCharacters(in: .whitespaces)
    return MDFence(indent: cols, char: ch, count: j - i, info: info)
  }

  func closes(_ l: MDLine) -> Bool {
    let (cols, i) = l.indent
    guard cols <= 3 else { return false }
    var j = i
    while j < l.b.count, l.b[j] == char { j += 1 }
    return j - i >= count && l.b[j...].allSatisfy(isSpaceOrTab)
  }
}

private struct MDMarker {
  let indent: Int
  let ordered: Bool
  let char: UInt8
  let start: Int
  let contentIndent: Int
  let content: String
  let empty: Bool
}

// MARK: - Block parser

private struct RichBlockParser {
  var definitions: [String: String] = [:]

  mutating func blocks(_ lines: [MDLine], depth: Int) -> [RawBlock] {
    if depth > 24 {
      return [.paragraph(lines.map(\.text).joined(separator: "\n"))]
    }
    var out: [RawBlock] = []
    var i = 0
    while i < lines.count {
      let l = lines[i]
      if l.isBlank {
        i += 1
        continue
      }
      if let fence = MDFence.open(l) {
        var body: [String] = []
        var j = i + 1
        var closed = false
        while j < lines.count {
          if fence.closes(lines[j]) {
            closed = true
            j += 1
            break
          }
          body.append(MDLine.strip(lines[j].text, columns: fence.indent))
          j += 1
        }
        out.append(.code(fence.language, body.joined(separator: "\n"), closed))
        i = j
        continue
      }
      if let heading = Self.atx(l) {
        out.append(.heading(heading.0, heading.1))
        i += 1
        continue
      }
      if Self.isRule(l) {
        out.append(.rule)
        i += 1
        continue
      }
      if Self.quoteContent(l) != nil {
        i = quote(lines, i, depth: depth, into: &out)
        continue
      }
      if Self.marker(l) != nil {
        i = list(lines, i, depth: depth, into: &out)
        continue
      }
      if Self.mathOpen(l) != nil {
        i = math(lines, i, into: &out)
        continue
      }
      if l.indent.cols >= 4 {
        var body: [String] = []
        var j = i
        while j < lines.count, lines[j].isBlank || lines[j].indent.cols >= 4 {
          body.append(MDLine.strip(lines[j].text, columns: 4))
          j += 1
        }
        while let last = body.last, last.trimmingCharacters(in: .whitespaces).isEmpty { body.removeLast() }
        out.append(.code("", body.joined(separator: "\n"), true))
        i = j
        continue
      }
      if let aligns = Self.tableStart(lines, i) {
        i = table(lines, i, aligns, into: &out)
        continue
      }
      i = paragraph(lines, i, into: &out)
    }
    return out
  }

  // MARK: Leaf blocks

  static func atx(_ l: MDLine) -> (Int, String)? {
    let (cols, i) = l.indent
    guard cols <= 3 else { return nil }
    var j = i
    while j < l.b.count, l.b[j] == 35 { j += 1 }
    let level = j - i
    guard (1...6).contains(level), j == l.b.count || isSpaceOrTab(l.b[j]) else { return nil }
    var content = Array(l.b[j...])
    while let f = content.first, isSpaceOrTab(f) { content.removeFirst() }
    while let e = content.last, isSpaceOrTab(e) { content.removeLast() }
    var k = content.count
    while k > 0, content[k - 1] == 35 { k -= 1 }
    if k < content.count, k == 0 || isSpaceOrTab(content[k - 1]) {
      content.removeSubrange(k...)
      while let e = content.last, isSpaceOrTab(e) { content.removeLast() }
    }
    return (level, String(decoding: content, as: UTF8.self))
  }

  static func isRule(_ l: MDLine) -> Bool {
    let (cols, i) = l.indent
    guard cols <= 3, i < l.b.count, [42, 45, 95].contains(l.b[i]) else { return false }
    let ch = l.b[i]
    var count = 0
    for c in l.b[i...] {
      if c == ch {
        count += 1
      } else if !isSpaceOrTab(c) {
        return false
      }
    }
    return count >= 3
  }

  static func setext(_ l: MDLine) -> Int? {
    let (cols, i) = l.indent
    guard cols <= 3, i < l.b.count, l.b[i] == 61 || l.b[i] == 45 else { return nil }
    let ch = l.b[i]
    var j = i
    while j < l.b.count, l.b[j] == ch { j += 1 }
    guard l.b[j...].allSatisfy(isSpaceOrTab) else { return nil }
    return ch == 61 ? 1 : 2
  }

  static func quoteContent(_ l: MDLine) -> String? {
    let (cols, i) = l.indent
    guard cols <= 3, i < l.b.count, l.b[i] == 62 else { return nil }
    var rest = l.rest(from: i + 1)
    if rest.hasPrefix(" ") {
      rest.removeFirst()
    } else if rest.hasPrefix("\t") {
      rest = "  " + rest.dropFirst()
    }
    return rest
  }

  static func marker(_ l: MDLine) -> MDMarker? {
    let (cols, i) = l.indent
    guard cols <= 3, i < l.b.count else { return nil }
    var j: Int
    var ordered = false
    var start = 1
    var ch = l.b[i]
    if ch == 45 || ch == 43 || ch == 42 {
      j = i + 1
    } else if isDigit(ch) {
      var k = i
      while k < l.b.count, isDigit(l.b[k]) { k += 1 }
      guard k - i <= 9, k < l.b.count, l.b[k] == 46 || l.b[k] == 41 else { return nil }
      start = Int(String(decoding: l.b[i..<k], as: UTF8.self)) ?? 1
      ch = l.b[k]
      ordered = true
      j = k + 1
    } else {
      return nil
    }
    let markerEnd = cols + (j - i)
    if j == l.b.count {
      return MDMarker(
        indent: cols, ordered: ordered, char: ch, start: start, contentIndent: markerEnd + 1,
        content: "", empty: true)
    }
    guard isSpaceOrTab(l.b[j]) else { return nil }
    var col = markerEnd
    var k = j
    while k < l.b.count, isSpaceOrTab(l.b[k]) {
      col = l.b[k] == 9 ? col + 4 - col % 4 : col + 1
      k += 1
    }
    if k == l.b.count {
      return MDMarker(
        indent: cols, ordered: ordered, char: ch, start: start, contentIndent: markerEnd + 1,
        content: "", empty: true)
    }
    let spaces = col - markerEnd
    if spaces > 4 {
      return MDMarker(
        indent: cols, ordered: ordered, char: ch, start: start, contentIndent: markerEnd + 1,
        content: String(repeating: " ", count: spaces - 1) + l.rest(from: k), empty: false)
    }
    return MDMarker(
      indent: cols, ordered: ordered, char: ch, start: start, contentIndent: col,
      content: l.rest(from: k), empty: false)
  }

  static func mathOpen(_ l: MDLine) -> (closer: String, rest: String)? {
    let (cols, i) = l.indent
    guard cols <= 3 else { return nil }
    let rest = l.rest(from: i)
    if rest.hasPrefix("$$") { return ("$$", String(rest.dropFirst(2))) }
    if rest.hasPrefix("\\[") { return ("\\]", String(rest.dropFirst(2))) }
    return nil
  }

  static func cells(_ text: String) -> [String] {
    var t = text.trimmingCharacters(in: .whitespaces)
    if t.hasPrefix("|") { t.removeFirst() }
    if t.hasSuffix("|"), !t.hasSuffix("\\|") { t.removeLast() }
    var cells: [String] = []
    var current = ""
    var escaped = false
    for ch in t {
      if escaped {
        if ch != "|" { current.append("\\") }
        current.append(ch)
        escaped = false
      } else if ch == "\\" {
        escaped = true
      } else if ch == "|" {
        cells.append(current)
        current = ""
      } else {
        current.append(ch)
      }
    }
    if escaped { current.append("\\") }
    cells.append(current)
    return cells.map { $0.trimmingCharacters(in: .whitespaces) }
  }

  static func delimiterRow(_ l: MDLine) -> [RichAlignment]? {
    guard l.indent.cols <= 3, l.b.contains(45) else { return nil }
    var aligns: [RichAlignment] = []
    for cell in cells(l.text) {
      let left = cell.hasPrefix(":")
      let right = cell.hasSuffix(":")
      let core = cell.trimmingCharacters(in: CharacterSet(charactersIn: ":"))
      guard !core.isEmpty, core.allSatisfy({ $0 == "-" }) else { return nil }
      aligns.append(left && right ? .center : left ? .left : right ? .right : .none)
    }
    return aligns
  }

  static func tableStart(_ lines: [MDLine], _ i: Int) -> [RichAlignment]? {
    guard i + 1 < lines.count, !lines[i].isBlank, lines[i].indent.cols <= 3,
      lines[i].b.contains(124) || lines[i + 1].b.contains(124),
      let aligns = delimiterRow(lines[i + 1]), !aligns.isEmpty,
      aligns.count <= RichMarkdown.maxTableCells, cells(lines[i].text).count == aligns.count
    else { return nil }
    return aligns
  }

  func interruptsParagraph(_ lines: [MDLine], _ j: Int) -> Bool {
    let l = lines[j]
    if l.isBlank || MDFence.open(l) != nil || Self.atx(l) != nil || Self.isRule(l)
      || Self.quoteContent(l) != nil || Self.mathOpen(l) != nil
    {
      return true
    }
    if let m = Self.marker(l), !m.empty, !m.ordered || m.start == 1 { return true }
    return Self.tableStart(lines, j) != nil
  }

  // MARK: Containers

  mutating func quote(_ lines: [MDLine], _ start: Int, depth: Int, into out: inout [RawBlock]) -> Int {
    var content: [String] = []
    var j = start
    var fence: MDFence?
    var lastText = false
    while j < lines.count {
      let l = lines[j]
      if let c = Self.quoteContent(l) {
        content.append(c)
        let cl = MDLine(c)
        if let f = fence {
          if f.closes(cl) { fence = nil }
        } else if let f = MDFence.open(cl) {
          fence = f
        }
        lastText = fence == nil && !cl.isBlank && MDFence.open(cl) == nil
        j += 1
        continue
      }
      if !l.isBlank, lastText, fence == nil, !interruptsParagraph(lines, j) {
        content.append(l.text)
        j += 1
        continue
      }
      break
    }
    out.append(.quote(blocks(content.map(MDLine.init), depth: depth + 1)))
    return j
  }

  mutating func list(_ lines: [MDLine], _ start: Int, depth: Int, into out: inout [RawBlock]) -> Int {
    guard let first = Self.marker(lines[start]) else { return start + 1 }
    var items: [RawItem] = []
    var loose = false
    var j = start
    while j < lines.count, !Self.isRule(lines[j]), let m = Self.marker(lines[j]),
      m.ordered == first.ordered, m.char == first.char
    {
      var itemLines = [m.content]
      var fence = MDFence.open(MDLine(m.content))
      var lastText = !m.empty && fence == nil
      var blankRun = 0
      var k = j + 1
      while k < lines.count {
        let l = lines[k]
        if l.isBlank {
          if m.empty, itemLines.allSatisfy({ $0.isEmpty }) { break }
          itemLines.append("")
          blankRun += 1
          lastText = false
          k += 1
          continue
        }
        if l.indent.cols >= m.contentIndent {
          if blankRun > 0, fence == nil { loose = true }
          blankRun = 0
          let stripped = MDLine(MDLine.strip(l.text, columns: m.contentIndent))
          itemLines.append(stripped.text)
          if let f = fence {
            if f.closes(stripped) { fence = nil }
          } else if let f = MDFence.open(stripped) {
            fence = f
          }
          lastText = fence == nil && MDFence.open(stripped) == nil && !Self.isRule(stripped)
            && Self.atx(stripped) == nil
          k += 1
          continue
        }
        if blankRun == 0, lastText, fence == nil, Self.marker(l) == nil, !interruptsParagraph(lines, k) {
          itemLines.append(l.text)
          k += 1
          continue
        }
        break
      }
      var trailing = 0
      while itemLines.count > 1, let last = itemLines.last,
        last.trimmingCharacters(in: .whitespaces).isEmpty
      {
        itemLines.removeLast()
        trailing += 1
      }
      var task: Bool?
      if let firstLine = itemLines.first {
        for (prefix, state) in [("[ ]", false), ("[x]", true), ("[X]", true)] where firstLine.hasPrefix(prefix) {
          let rest = firstLine.dropFirst(prefix.count)
          if rest.isEmpty || rest.first == " " || rest.first == "\t" {
            task = state
            itemLines[0] = String(rest.drop(while: { $0 == " " || $0 == "\t" }))
          }
          break
        }
      }
      items.append(RawItem(task: task, blocks: blocks(itemLines.map(MDLine.init), depth: depth + 1)))
      j = k
      if trailing > 0, j < lines.count, !Self.isRule(lines[j]), let next = Self.marker(lines[j]),
        next.ordered == first.ordered, next.char == first.char
      {
        loose = true
      }
    }
    out.append(.list(ordered: first.ordered, start: first.start, tight: !loose, items: items))
    return max(j, start + 1)
  }

  mutating func math(_ lines: [MDLine], _ start: Int, into out: inout [RawBlock]) -> Int {
    guard let open = Self.mathOpen(lines[start]) else { return start + 1 }
    let firstRest = open.rest.trimmingCharacters(in: .whitespaces)
    if firstRest.hasSuffix(open.closer), firstRest.count >= open.closer.count {
      out.append(.math(String(firstRest.dropLast(open.closer.count)).trimmingCharacters(in: .whitespaces)))
      return start + 1
    }
    var body = firstRest.isEmpty ? [String]() : [firstRest]
    var j = start + 1
    while j < lines.count {
      let line = lines[j].text.trimmingCharacters(in: .whitespaces)
      j += 1
      if line.hasSuffix(open.closer) {
        let last = String(line.dropLast(open.closer.count)).trimmingCharacters(in: .whitespaces)
        if !last.isEmpty { body.append(last) }
        break
      }
      body.append(lines[j - 1].text)
    }
    out.append(.math(body.joined(separator: "\n")))
    return j
  }

  mutating func table(_ lines: [MDLine], _ start: Int, _ aligns: [RichAlignment], into out: inout [RawBlock]) -> Int {
    let width = aligns.count
    func fit(_ row: [String]) -> [String] {
      row.count >= width ? Array(row.prefix(width)) : row + Array(repeating: "", count: width - row.count)
    }
    let header = fit(Self.cells(lines[start].text))
    var rows: [[String]] = []
    var j = start + 2
    // Sparse rows are padded to full width. Parse overflow as ordinary Markdown.
    let rowLimit = RichMarkdown.maxTableCells / width - 1
    while j < lines.count, rows.count < rowLimit {
      let l = lines[j]
      if l.isBlank || MDFence.open(l) != nil || Self.atx(l) != nil || Self.quoteContent(l) != nil
        || (Self.isRule(l) && !l.b.contains(124))
      {
        break
      }
      rows.append(fit(Self.cells(l.text)))
      j += 1
    }
    out.append(.table(aligns, header, rows))
    return j
  }

  mutating func paragraph(_ lines: [MDLine], _ start: Int, into out: inout [RawBlock]) -> Int {
    var parts = [String(lines[start].text.drop(while: { $0 == " " || $0 == "\t" }))]
    var j = start + 1
    while j < lines.count {
      let l = lines[j]
      if let level = Self.setext(l) {
        let remaining = definitionsRemoved(parts)
        if !remaining.isEmpty {
          let text = remaining.joined(separator: "\n").trimmingCharacters(in: .whitespaces)
          out.append(.heading(level, text))
          return j + 1
        }
        if level == 2, Self.isRule(l) {
          return j
        }
      }
      if interruptsParagraph(lines, j) { break }
      parts.append(String(l.text.drop(while: { $0 == " " || $0 == "\t" })))
      j += 1
    }
    let remaining = definitionsRemoved(parts)
    if !remaining.isEmpty {
      var text = remaining.joined(separator: "\n")
      while let last = text.last, last == " " || last == "\t" { text.removeLast() }
      out.append(.paragraph(text))
    }
    return j
  }

  /// Collects leading link reference definitions (`[label]: url "title"`).
  mutating func definitionsRemoved(_ lines: [String]) -> [String] {
    var index = 0
    while index < lines.count, let definition = Self.definition(lines[index]) {
      if definitions[definition.label] == nil { definitions[definition.label] = definition.destination }
      index += 1
    }
    return Array(lines[index...])
  }

  static func definition(_ line: String) -> (label: String, destination: String)? {
    let s = Array(line.unicodeScalars)
    guard s.first == "[", s.count > 3, s[1] != "^" else { return nil }
    var i = 1
    var label = String.UnicodeScalarView()
    while i < s.count, s[i] != "]" {
      if s[i] == "[" { return nil }
      if s[i] == "\\", i + 1 < s.count {
        label.append(s[i])
        i += 1
      }
      label.append(s[i])
      i += 1
    }
    guard i + 1 < s.count, s[i] == "]", s[i + 1] == ":" else { return nil }
    let key = normalizeLabel(String(label))
    guard !key.isEmpty, key.count <= 999 else { return nil }
    i += 2
    while i < s.count, s[i] == " " || s[i] == "\t" { i += 1 }
    var destination = String.UnicodeScalarView()
    if i < s.count, s[i] == "<" {
      i += 1
      while i < s.count, s[i] != ">" {
        destination.append(s[i])
        i += 1
      }
      guard i < s.count else { return nil }
      i += 1
    } else {
      while i < s.count, s[i] != " ", s[i] != "\t" {
        destination.append(s[i])
        i += 1
      }
    }
    guard !destination.isEmpty else { return nil }
    while i < s.count, s[i] == " " || s[i] == "\t" { i += 1 }
    if i < s.count {
      let open = s[i]
      let close: Unicode.Scalar = open == "(" ? ")" : open
      guard open == "\"" || open == "'" || open == "(" else { return nil }
      i += 1
      while i < s.count, s[i] != close { i += 1 }
      guard i < s.count else { return nil }
      i += 1
      while i < s.count, s[i] == " " || s[i] == "\t" { i += 1 }
      guard i == s.count else { return nil }
    }
    return (key, RichInlineParser.unescape(String(destination)))
  }

  static func normalizeLabel(_ label: String) -> String { RichMarkdown.normalizeLabel(label) }

  // MARK: Finalization

  func finalize(_ raw: [RawBlock]) -> [RichBlock] {
    var out: [RichBlock] = []
    for block in raw {
      switch block {
      case .heading(let level, let text):
        out.append(.heading(level: level, content: inline(text)))
      case .paragraph(let text):
        out += Self.paragraphBlocks(inline(text))
      case .code(let language, let code, let closed):
        out.append(.code(language: language, code: code, closed: closed))
      case .quote(let children):
        out.append(.quote(finalize(children)))
      case .list(let ordered, let start, let tight, let items):
        out.append(
          .list(
            RichList(
              ordered: ordered, start: start, tight: tight,
              items: items.map { RichListItem(task: $0.task, blocks: finalize($0.blocks)) })))
      case .table(let aligns, let header, let rows):
        out.append(
          .table(
            RichTable(
              alignments: aligns, header: header.map(inline), rows: rows.map { $0.map(inline) })))
      case .rule:
        out.append(.rule)
      case .math(let tex):
        out.append(.math(tex))
      }
    }
    return out
  }

  func inline(_ text: String) -> [RichInline] {
    RichInlineParser.parse(text, definitions: definitions)
  }

  /// Lifts lines that hold nothing but one artifact link into artifact cards
  /// (`rehypeArtifactCards.ts`) and images into their own blocks.
  static func paragraphBlocks(_ inlines: [RichInline]) -> [RichBlock] {
    var lines: [[RichInline]] = [[]]
    for inline in inlines {
      if case .lineBreak = inline {
        lines.append([])
      } else {
        lines[lines.count - 1].append(inline)
      }
    }
    var out: [RichBlock] = []
    var pending: [RichInline] = []
    func flush() {
      out += imageBlocks(pending)
      pending = []
    }
    for line in lines {
      let meaningful = line.filter { inline in
        if case .text(let s) = inline { return !s.trimmingCharacters(in: .whitespaces).isEmpty }
        return true
      }
      if meaningful.count == 1, case .link(.artifact(let link)?, let children) = meaningful[0] {
        flush()
        out.append(
          .artifact(link, title: RichInline.plainText(children).trimmingCharacters(in: .whitespacesAndNewlines)))
        continue
      }
      if !pending.isEmpty { pending.append(.lineBreak) }
      pending += line
    }
    flush()
    return out
  }

  static func imageBlocks(_ inlines: [RichInline]) -> [RichBlock] {
    var out: [RichBlock] = []
    var run: [RichInline] = []
    func flush() {
      let trimmed = trim(run)
      if !trimmed.isEmpty { out.append(.paragraph(trimmed)) }
      run = []
    }
    for inline in inlines {
      switch inline {
      case .image(let alt, let source):
        flush()
        out.append(.image(alt: alt, source: source, link: nil))
      case .link(let target, let children):
        let visible = children.filter {
          if case .text(let s) = $0 { return !s.trimmingCharacters(in: .whitespaces).isEmpty }
          return true
        }
        if visible.count == 1, case .image(let alt, let source) = visible[0] {
          flush()
          out.append(.image(alt: alt, source: source, link: target))
        } else {
          run.append(inline)
        }
      default:
        run.append(inline)
      }
    }
    flush()
    return out
  }

  static func trim(_ inlines: [RichInline]) -> [RichInline] {
    var items: [RichInline] = []
    for inline in inlines {
      if case .lineBreak = inline, case .lineBreak? = items.last { continue }
      items.append(inline)
    }
    func blank(_ inline: RichInline) -> Bool {
      switch inline {
      case .lineBreak: return true
      case .text(let s): return s.trimmingCharacters(in: .whitespaces).isEmpty
      default: return false
      }
    }
    while let first = items.first, blank(first) { items.removeFirst() }
    while let last = items.last, blank(last) { items.removeLast() }
    if case .text(let s)? = items.first {
      items[0] = .text(String(s.drop(while: { $0 == " " || $0 == "\t" })))
    }
    if case .text(let s)? = items.last {
      var t = s
      while let c = t.last, c == " " || c == "\t" { t.removeLast() }
      items[items.count - 1] = .text(t)
    }
    return items
  }
}
