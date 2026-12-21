import Foundation

/// CommonMark/GFM inline parser: code spans, emphasis (delimiter runs),
/// strikethrough, links/images (inline and reference), autolinks, GFM
/// autolink literals, entities, math, and `remark-breaks` line breaks.
struct RichInlineParser {
  private enum Item {
    case node(RichInline, emphasisDepth: Int = 0)
    case delim(Delim)
  }

  private struct Delim {
    let char: Unicode.Scalar
    var count: Int
    let original: Int
    let canOpen: Bool
    let canClose: Bool
  }

  /// Link text and image alt text are parsed by nested parsers; deeper
  /// nesting is kept as literal text.
  static let maxDepth = 6
  /// Upper bound on delimiter matching work per parse, so adversarial
  /// emphasis runs degrade to literal text instead of quadratic time.
  static let emphasisBudget = 2_000_000
  static let maxEmphasisDepth = 24

  private let s: [Unicode.Scalar]
  private let definitions: [String: String]
  private let allowLinks: Bool
  private let depth: Int
  /// Code span end (exclusive) for every backtick run that opens one.
  private let codeSpans: [Int: Int]
  /// Matching `]` for every `[` outside code spans and escapes.
  private let brackets: [Int: Int]
  private var pos = 0
  private var items: [Item] = []
  private var buffer = String.UnicodeScalarView()

  private init(_ scalars: [Unicode.Scalar], definitions: [String: String], allowLinks: Bool, depth: Int) {
    s = scalars
    self.definitions = definitions
    self.allowLinks = allowLinks
    self.depth = depth
    codeSpans = Self.codeSpanTable(scalars)
    brackets = Self.bracketTable(scalars, codeSpans: codeSpans)
  }

  static func parse(_ text: String, definitions: [String: String] = [:]) -> [RichInline] {
    var parser = RichInlineParser(Array(text.unicodeScalars), definitions: definitions, allowLinks: true, depth: 0)
    return parser.run()
  }

  /// Pairs backtick runs in one linear pass: a run opens a code span closed
  /// by the next run of exactly the same length.
  static func codeSpanTable(_ s: [Unicode.Scalar]) -> [Int: Int] {
    // Backslashes don't escape inside code spans, so any run may close; a
    // run preceded by an odd number of backslashes can't open one.
    var runs: [(start: Int, length: Int, escaped: Bool)] = []
    var i = 0
    while i < s.count {
      if s[i] == "`" {
        var slashes = 0
        while i - slashes - 1 >= 0, s[i - slashes - 1] == "\\" { slashes += 1 }
        var length = 0
        while i + length < s.count, s[i + length] == "`" { length += 1 }
        runs.append((i, length, slashes % 2 == 1))
        i += length
      } else {
        i += 1
      }
    }
    var next = Array(repeating: -1, count: runs.count)
    var lastByLength: [Int: Int] = [:]
    for index in stride(from: runs.count - 1, through: 0, by: -1) {
      next[index] = lastByLength[runs[index].length] ?? -1
      lastByLength[runs[index].length] = index
    }
    var table: [Int: Int] = [:]
    var index = 0
    while index < runs.count {
      let partner = next[index]
      if !runs[index].escaped, partner >= 0 {
        table[runs[index].start] = runs[partner].start + runs[partner].length
        index = partner + 1
      } else {
        index += 1
      }
    }
    return table
  }

  /// Matches brackets with a stack in one pass (equivalent to scanning for
  /// the first `]` that balances each `[`), skipping escapes and code spans.
  static func bracketTable(_ s: [Unicode.Scalar], codeSpans: [Int: Int]) -> [Int: Int] {
    var table: [Int: Int] = [:]
    var stack: [Int] = []
    var i = 0
    while i < s.count {
      let c = s[i]
      if c == "\\" {
        i += 2
        continue
      }
      if c == "`" {
        if let end = codeSpans[i] {
          i = end
        } else {
          while i < s.count, s[i] == "`" { i += 1 }
        }
        continue
      }
      if c == "[" {
        stack.append(i)
      } else if c == "]", let open = stack.popLast() {
        table[open] = i
      }
      i += 1
    }
    return table
  }

  // MARK: Driver

  private mutating func run() -> [RichInline] {
    let n = s.count
    while pos < n {
      let c = s[pos]
      switch c {
      case "\\": backslash()
      case "`": codeSpan()
      case "*", "_", "~": delimiterRun(c)
      case "$": dollar()
      case "!":
        if pos + 1 < n, s[pos + 1] == "[", let (node, end) = linkOrImage(at: pos + 1, image: true) {
          emit(node)
          pos = end
        } else {
          buffer.append(c)
          pos += 1
        }
      case "[":
        if allowLinks, let (node, end) = linkOrImage(at: pos, image: false) {
          emit(node)
          pos = end
        } else {
          buffer.append(c)
          pos += 1
        }
      case "<": angle()
      case "&": entity()
      case "\n":
        lineBreak()
        pos += 1
        while pos < n, s[pos] == " " || s[pos] == "\t" { pos += 1 }
      case "@":
        if !email() {
          buffer.append(c)
          pos += 1
        }
      default:
        if allowLinks, (c == "h" || c == "H" || c == "w" || c == "W"), autolinkLiteral() { continue }
        buffer.append(c)
        pos += 1
      }
    }
    flush()
    processEmphasis()
    return Self.merge(items.map { item -> RichInline in
      switch item {
      case .node(let node, _): return node
      case .delim(let d): return .text(String(repeating: String(d.char), count: d.count))
      }
    })
  }

  private mutating func flush() {
    guard !buffer.isEmpty else { return }
    items.append(.node(.text(String(buffer))))
    buffer = String.UnicodeScalarView()
  }

  private mutating func emit(_ node: RichInline) {
    flush()
    items.append(.node(node))
  }

  private mutating func lineBreak() {
    while let last = buffer.last, last == " " || last == "\t" { buffer.removeLast() }
    emit(.lineBreak)
  }

  private func text(_ range: Range<Int>) -> String {
    var view = String.UnicodeScalarView()
    view.append(contentsOf: s[range])
    return String(view)
  }

  // MARK: Escapes, code, math

  private mutating func backslash() {
    let n = s.count
    guard pos + 1 < n else {
      buffer.append("\\")
      pos += 1
      return
    }
    let next = s[pos + 1]
    if next == "\n" {
      pos += 2
      lineBreak()
      while pos < n, s[pos] == " " || s[pos] == "\t" { pos += 1 }
      return
    }
    if next == "(" || next == "[" {
      let closer: Unicode.Scalar = next == "(" ? ")" : "]"
      var i = pos + 2
      while i + 1 < n {
        if s[i] == "\\" {
          if s[i + 1] == closer {
            emit(.math(text((pos + 2)..<i).trimmingCharacters(in: .whitespacesAndNewlines)))
            pos = i + 2
            return
          }
          i += 2
          continue
        }
        i += 1
      }
    }
    if Self.isASCIIPunctuation(next) {
      buffer.append(next)
      pos += 2
      return
    }
    buffer.append("\\")
    pos += 1
  }

  private mutating func codeSpan() {
    let n = s.count
    let start = pos
    var run = 0
    while start + run < n, s[start + run] == "`" { run += 1 }
    if let end = codeSpans[start], end - run > start + run - 1 {
      var content = text((start + run)..<(end - run)).replacingOccurrences(of: "\n", with: " ")
      if content.count >= 2, content.first == " ", content.last == " ",
        content.contains(where: { $0 != " " })
      {
        content = String(content.dropFirst().dropLast())
      }
      emit(.code(content))
      pos = end
      return
    }
    buffer.append(contentsOf: s[start..<(start + run)])
    pos = start + run
  }

  private mutating func dollar() {
    let n = s.count
    if pos + 1 < n, s[pos + 1] == "$" {
      var i = pos + 2
      while i + 1 < n, i - pos < 4000 {
        if s[i] == "\\" {
          i += 2
          continue
        }
        if s[i] == "$", s[i + 1] == "$", i > pos + 2 {
          emit(.math(text((pos + 2)..<i).trimmingCharacters(in: .whitespacesAndNewlines)))
          pos = i + 2
          return
        }
        i += 1
      }
      buffer.append(contentsOf: ["$", "$"])
      pos += 2
      return
    }
    // `$x$`: the opener must touch its content and the closer must not be
    // followed by a digit, so prices such as "$5 and $10" stay text.
    if pos + 1 < n, !Self.isWhitespace(s[pos + 1]), s[pos + 1] != "$" {
      var i = pos + 1
      while i < n, i - pos < 1000, s[i] != "\n" {
        if s[i] == "\\" {
          i += 2
          continue
        }
        if s[i] == "$" {
          let closes = !Self.isWhitespace(s[i - 1]) && !(i + 1 < n && Self.isDigit(s[i + 1]))
          if closes, i > pos + 1 {
            emit(.math(text((pos + 1)..<i)))
            pos = i + 1
            return
          }
          if !closes { break }
        }
        i += 1
      }
    }
    buffer.append("$")
    pos += 1
  }

  // MARK: Emphasis

  private mutating func delimiterRun(_ c: Unicode.Scalar) {
    let n = s.count
    let start = pos
    while pos < n, s[pos] == c { pos += 1 }
    let count = pos - start
    if c == "~", count > 2 {
      buffer.append(contentsOf: s[start..<pos])
      return
    }
    let before: Unicode.Scalar = start > 0 ? s[start - 1] : "\n"
    let after: Unicode.Scalar = pos < n ? s[pos] : "\n"
    let wsBefore = Self.isWhitespace(before)
    let wsAfter = Self.isWhitespace(after)
    let pBefore = Self.isPunctuation(before)
    let pAfter = Self.isPunctuation(after)
    let left = !wsAfter && (!pAfter || wsBefore || pBefore)
    let right = !wsBefore && (!pBefore || wsAfter || pAfter)
    var canOpen = left
    var canClose = right
    if c == "_" {
      canOpen = left && (!right || pBefore)
      canClose = right && (!left || pAfter)
    }
    flush()
    items.append(.delim(Delim(char: c, count: count, original: count, canOpen: canOpen, canClose: canClose)))
  }

  private mutating func processEmphasis() {
    var budget = Self.emphasisBudget
    var i = 0
    while i < items.count, budget > 0 {
      guard case .delim(let closer) = items[i], closer.canClose, closer.count > 0 else {
        i += 1
        continue
      }
      var found = -1
      var j = i - 1
      while j >= 0, budget > 0 {
        budget -= 1
        if case .delim(let opener) = items[j], opener.char == closer.char, opener.canOpen, opener.count > 0 {
          if closer.char == "~" {
            if opener.count == closer.count {
              found = j
              break
            }
          } else {
            let oddMatch =
              (opener.canClose || closer.canOpen) && (opener.original + closer.original) % 3 == 0
              && !(opener.original % 3 == 0 && closer.original % 3 == 0)
            if !oddMatch {
              found = j
              break
            }
          }
        }
        j -= 1
      }
      guard found >= 0, case .delim(var opener) = items[found] else {
        i += 1
        continue
      }
      var close = closer
      let use = closer.char == "~" ? closer.count : (opener.count >= 2 && close.count >= 2 ? 2 : 1)
      var nesting = 1
      let inner = Self.merge(items[(found + 1)..<i].map { item -> RichInline in
        switch item {
        case .node(let node, let depth):
          nesting = max(nesting, depth + 1)
          return node
        case .delim(let d): return .text(String(repeating: String(d.char), count: d.count))
        }
      })
      // Matching is iterative, but rendering and destroying the resulting tree recurse.
      guard nesting <= Self.maxEmphasisDepth else { return }
      let node: RichInline =
        closer.char == "~" ? .strike(inner) : use == 2 ? .strong(inner) : .emphasis(inner)
      opener.count -= use
      close.count -= use
      items.replaceSubrange(found...i, with: [.delim(opener), .node(node, emphasisDepth: nesting), .delim(close)])
      i = found + 2
    }
  }

  static func merge(_ nodes: [RichInline]) -> [RichInline] {
    var out: [RichInline] = []
    for node in nodes {
      if case .text(let t) = node {
        if t.isEmpty { continue }
        if case .text(let previous)? = out.last {
          out[out.count - 1] = .text(previous + t)
          continue
        }
      }
      out.append(node)
    }
    return out
  }

  // MARK: Links and images

  private func bracketEnd(from open: Int) -> Int? { brackets[open] }

  private func linkOrImage(at open: Int, image: Bool) -> (RichInline, Int)? {
    guard depth < Self.maxDepth, let close = bracketEnd(from: open) else { return nil }
    if !image, open + 1 < close, s[open + 1] == "^" { return nil }
    let label = (open + 1)..<close
    var destination: String?
    var end = close + 1
    if close + 1 < s.count, s[close + 1] == "(", let inline = inlineDestination(from: close + 2) {
      destination = inline.destination
      end = inline.end
    } else if definitions.isEmpty {
      return nil
    } else if close + 1 < s.count, s[close + 1] == "[", let refEnd = bracketEnd(from: close + 1) {
      guard refEnd - close - 2 <= 999 else { return nil }
      var key = RichMarkdown.normalizeLabel(text((close + 2)..<refEnd))
      if key.isEmpty {
        guard label.count <= 999 else { return nil }
        key = RichMarkdown.normalizeLabel(text(label))
      }
      if let found = definitions[key] {
        destination = found
        end = refEnd + 1
      }
    } else if label.count <= 999, let found = definitions[RichMarkdown.normalizeLabel(text(label))] {
      destination = found
    }
    guard let destination else { return nil }
    var inner = RichInlineParser(Array(s[(open + 1)..<close]), definitions: definitions, allowLinks: false, depth: depth + 1)
    let children = inner.run()
    if image {
      return (.image(alt: RichInline.plainText(children), source: destination), end)
    }
    return (.link(RichURLPolicy.link(destination), children), end)
  }

  private func inlineDestination(from start: Int) -> (destination: String, end: Int)? {
    let n = s.count
    var i = start
    func skipSpace() {
      var newlines = 0
      while i < n, s[i] == " " || s[i] == "\t" || (s[i] == "\n" && newlines == 0) {
        if s[i] == "\n" { newlines += 1 }
        i += 1
      }
    }
    skipSpace()
    var destination = String.UnicodeScalarView()
    if i < n, s[i] == "<" {
      i += 1
      while i < n, s[i] != ">" {
        if s[i] == "\n" || s[i] == "<" { return nil }
        if s[i] == "\\", i + 1 < n, Self.isASCIIPunctuation(s[i + 1]) { i += 1 }
        destination.append(s[i])
        i += 1
      }
      guard i < n else { return nil }
      i += 1
    } else {
      var depth = 0
      while i < n {
        let c = s[i]
        if c == "\\", i + 1 < n, Self.isASCIIPunctuation(s[i + 1]) {
          destination.append(s[i + 1])
          i += 2
          continue
        }
        if Self.isWhitespace(c) || c.value < 0x20 { break }
        if c == "(" { depth += 1 }
        if c == ")" {
          if depth == 0 { break }
          depth -= 1
        }
        destination.append(c)
        i += 1
      }
    }
    skipSpace()
    if i < n, s[i] == "\"" || s[i] == "'" || s[i] == "(" {
      let close: Unicode.Scalar = s[i] == "(" ? ")" : s[i]
      i += 1
      while i < n, s[i] != close {
        if s[i] == "\\" { i += 1 }
        i += 1
      }
      guard i < n else { return nil }
      i += 1
      skipSpace()
    }
    guard i < n, s[i] == ")" else { return nil }
    return (Self.decodeEntities(String(destination)), i + 1)
  }

  // MARK: Autolinks

  private mutating func angle() {
    let n = s.count
    var i = pos + 1
    // <br>, <br/>, <br /> become line breaks; other raw HTML stays literal
    // text, like react-markdown without rehype-raw.
    if i + 1 < n, s[i] == "b" || s[i] == "B", s[i + 1] == "r" || s[i + 1] == "R" {
      var k = i + 2
      while k < n, s[k] == " " { k += 1 }
      if k < n, s[k] == "/" { k += 1 }
      if k < n, s[k] == ">" {
        lineBreak()
        pos = k + 1
        return
      }
    }
    if i < n, Self.isASCIILetter(s[i]) {
      var k = i
      while k < n, Self.isASCIILetter(s[k]) || Self.isDigit(s[k]) || s[k] == "+" || s[k] == "." || s[k] == "-" {
        k += 1
      }
      if k < n, s[k] == ":", (2...32).contains(k - i) {
        var e = k + 1
        while e < n, s[e] != ">", s[e] != "<", !Self.isWhitespace(s[e]), s[e].value >= 0x20 { e += 1 }
        if e < n, s[e] == ">" {
          let raw = text((pos + 1)..<e)
          emit(.link(RichURLPolicy.link(raw), [.text(raw)]))
          pos = e + 1
          return
        }
      }
    }
    var e = i
    while e < n, s[e] != ">", s[e] != "<", !Self.isWhitespace(s[e]) { e += 1 }
    if e < n, s[e] == ">", e > i {
      let raw = text(i..<e)
      if Self.isEmailAddress(raw) {
        emit(.link(RichURLPolicy.link("mailto:" + raw), [.text(raw)]))
        pos = e + 1
        return
      }
    }
    i = pos
    buffer.append(s[i])
    pos += 1
  }

  /// GFM extended autolinks: `http://`, `https://` and `www.` literals.
  private mutating func autolinkLiteral() -> Bool {
    let n = s.count
    if pos > 0 {
      let before = s[pos - 1]
      guard Self.isWhitespace(before) || ["*", "_", "~", "("].contains(before) else { return false }
    }
    func has(_ prefix: String) -> Bool {
      let p = Array(prefix.unicodeScalars)
      guard pos + p.count <= n else { return false }
      for (k, ch) in p.enumerated() where Character(s[pos + k]).lowercased() != String(ch) { return false }
      return true
    }
    var schemeLength = 0
    var www = false
    if has("https://") {
      schemeLength = 8
    } else if has("http://") {
      schemeLength = 7
    } else if has("www.") {
      www = true
    } else {
      return false
    }
    var end = pos + schemeLength
    while end < n, !Self.isWhitespace(s[end]), s[end] != "<", s[end].value >= 0x20 { end += 1 }
    var candidate = Array(s[pos..<end])
    // Trailing punctuation is not part of the link.
    while let last = candidate.last {
      if "?!.,:*_~'\"".unicodeScalars.contains(last) {
        candidate.removeLast()
      } else if last == ")" {
        let opens = candidate.filter { $0 == "(" }.count
        let closes = candidate.filter { $0 == ")" }.count
        if closes > opens { candidate.removeLast() } else { break }
      } else if last == ";" {
        var k = candidate.count - 2
        while k >= 0, Self.isASCIILetter(candidate[k]) || Self.isDigit(candidate[k]) { k -= 1 }
        if k >= 0, candidate[k] == "&", k < candidate.count - 2 {
          candidate.removeSubrange(k...)
        } else {
          break
        }
      } else {
        break
      }
    }
    var view = String.UnicodeScalarView()
    view.append(contentsOf: candidate)
    let literal = String(view)
    let domainPart = literal.dropFirst(www ? 0 : schemeLength).prefix(while: { $0 != "/" && $0 != "?" && $0 != "#" })
    let labels = domainPart.split(separator: ".", omittingEmptySubsequences: false)
    guard labels.count >= 2, labels.allSatisfy({ label in
      !label.isEmpty && label.allSatisfy { $0.isLetter || $0.isNumber || $0 == "-" || $0 == "_" }
    }), !labels.suffix(2).contains(where: { $0.contains("_") })
    else { return false }
    let href = www ? "http://" + literal : literal
    emit(.link(RichURLPolicy.link(href), [.text(literal)]))
    pos += candidate.count
    return true
  }

  /// GFM email autolink literal, found when the parser reaches `@`.
  private mutating func email() -> Bool {
    guard allowLinks else { return false }
    var local = String.UnicodeScalarView()
    for ch in buffer.reversed() {
      guard Self.isASCIILetter(ch) || Self.isDigit(ch) || ".+-_".unicodeScalars.contains(ch) else { break }
      local.insert(ch, at: local.startIndex)
      if local.count > 64 { return false }
    }
    guard !local.isEmpty, local.last != "." else { return false }
    let n = s.count
    var end = pos + 1
    while end < n, Self.isASCIILetter(s[end]) || Self.isDigit(s[end]) || s[end] == "-" || s[end] == "_" || s[end] == "." {
      end += 1
    }
    while end > pos + 1, s[end - 1] == "." { end -= 1 }
    let domain = text((pos + 1)..<end)
    let labels = domain.split(separator: ".", omittingEmptySubsequences: false)
    guard labels.count >= 2, labels.allSatisfy({ !$0.isEmpty }),
      let lastChar = domain.last, lastChar != "-", lastChar != "_"
    else { return false }
    buffer.removeLast(local.count)
    let address = String(local) + "@" + domain
    emit(.link(RichURLPolicy.link("mailto:" + address), [.text(address)]))
    pos = end
    return true
  }

  // MARK: Entities

  private mutating func entity() {
    let n = s.count
    var i = pos + 1
    while i < n, i - pos <= 32, s[i] != ";", Self.isASCIILetter(s[i]) || Self.isDigit(s[i]) || s[i] == "#" { i += 1 }
    if i < n, s[i] == ";", i > pos + 1, let decoded = Self.entityValue(text((pos + 1)..<i)) {
      buffer.append(contentsOf: decoded.unicodeScalars)
      pos = i + 1
      return
    }
    buffer.append("&")
    pos += 1
  }

  static func entityValue(_ name: String) -> String? {
    if name.hasPrefix("#") {
      let body = name.dropFirst()
      let value: UInt32?
      if body.first == "x" || body.first == "X" {
        value = body.count > 1 && body.count <= 7 ? UInt32(body.dropFirst(), radix: 16) : nil
      } else {
        value = !body.isEmpty && body.count <= 7 ? UInt32(body) : nil
      }
      guard let value else { return nil }
      guard value != 0, let scalar = Unicode.Scalar(value) else { return "\u{FFFD}" }
      return String(scalar)
    }
    return namedEntities[name]
  }

  static func decodeEntities(_ text: String) -> String {
    guard text.contains("&") else { return text }
    var out = ""
    var rest = Substring(text)
    while let amp = rest.firstIndex(of: "&") {
      out += rest[..<amp]
      let after = rest[rest.index(after: amp)...]
      if let semi = after.prefix(33).firstIndex(of: ";"), let value = entityValue(String(after[..<semi])) {
        out += value
        rest = after[after.index(after: semi)...]
      } else {
        out += "&"
        rest = after
      }
    }
    return out + rest
  }

  static func unescape(_ text: String) -> String {
    var out = String.UnicodeScalarView()
    var it = Array(text.unicodeScalars)[...]
    while let c = it.popFirst() {
      if c == "\\", let next = it.first, isASCIIPunctuation(next) {
        out.append(next)
        it = it.dropFirst()
      } else {
        out.append(c)
      }
    }
    return decodeEntities(String(out))
  }

  private static let namedEntities: [String: String] = [
    "amp": "&", "lt": "<", "gt": ">", "quot": "\"", "apos": "'", "nbsp": "\u{00A0}",
    "copy": "©", "reg": "®", "trade": "™", "hellip": "…", "mdash": "—", "ndash": "–",
    "lsquo": "‘", "rsquo": "’", "ldquo": "“", "rdquo": "”", "laquo": "«", "raquo": "»",
    "bull": "•", "middot": "·", "times": "×", "divide": "÷", "deg": "°", "plusmn": "±",
    "larr": "←", "rarr": "→", "uarr": "↑", "darr": "↓", "harr": "↔", "rArr": "⇒", "lArr": "⇐",
    "euro": "€", "pound": "£", "yen": "¥", "cent": "¢", "sect": "§", "para": "¶",
    "frac12": "½", "frac14": "¼", "frac34": "¾", "not": "¬", "ne": "≠", "le": "≤", "ge": "≥",
    "infin": "∞", "check": "✓", "star": "☆", "hearts": "♥", "zwj": "\u{200D}", "shy": "\u{00AD}",
  ]

  // MARK: Character classes

  static func isASCIIPunctuation(_ c: Unicode.Scalar) -> Bool {
    switch c.value {
    case 0x21...0x2F, 0x3A...0x40, 0x5B...0x60, 0x7B...0x7E: return true
    default: return false
    }
  }

  static func isPunctuation(_ c: Unicode.Scalar) -> Bool {
    if c.isASCII { return isASCIIPunctuation(c) }
    switch c.properties.generalCategory {
    case .connectorPunctuation, .dashPunctuation, .openPunctuation, .closePunctuation,
      .initialPunctuation, .finalPunctuation, .otherPunctuation, .mathSymbol, .currencySymbol,
      .modifierSymbol, .otherSymbol:
      return true
    default:
      return false
    }
  }

  static func isWhitespace(_ c: Unicode.Scalar) -> Bool {
    c == " " || c == "\t" || c == "\n" || c == "\u{0C}" || c == "\r"
      || c.properties.generalCategory == .spaceSeparator
  }

  static func isDigit(_ c: Unicode.Scalar) -> Bool { c.value >= 48 && c.value <= 57 }

  static func isASCIILetter(_ c: Unicode.Scalar) -> Bool {
    (c.value >= 65 && c.value <= 90) || (c.value >= 97 && c.value <= 122)
  }

  static func isEmailAddress(_ text: String) -> Bool {
    let parts = text.split(separator: "@", omittingEmptySubsequences: false)
    guard parts.count == 2, !parts[0].isEmpty,
      parts[0].unicodeScalars.allSatisfy({ isASCIILetter($0) || isDigit($0) || ".!#$%&'*+/=?^_`{|}~-".unicodeScalars.contains($0) })
    else { return false }
    let labels = parts[1].split(separator: ".", omittingEmptySubsequences: false)
    return labels.count >= 2 && labels.allSatisfy { label in
      !label.isEmpty && label.unicodeScalars.allSatisfy { isASCIILetter($0) || isDigit($0) || $0 == "-" }
    }
  }
}
