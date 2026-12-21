import Foundation

/// Bounded plain-text terminal screen for the native drawer.
///
/// A deliberately small, reliable subset of a VT parser: printable text, `CR`, `LF`, `BS`,
/// `TAB`, erase-in-line (`CSI K`), horizontal cursor moves (`CSI C/D/G`) and clear-screen
/// (`CSI 2J`/`3J`). Colors and every other escape sequence (CSI, OSC, DCS, charset selects)
/// are parsed and dropped, also when split across chunks, so they never show as garbage.
/// Full-screen programs (vim, top) are not emulated. Output is capped by line count and
/// line length; trimmed lines are counted in `droppedLines`.
struct TerminalScreen: Equatable, Sendable {
  static let defaultMaxLines = 2_000
  static let defaultMaxColumns = 1_000
  static let maxSequenceBytes = 64

  private enum Parse: Equatable, Sendable {
    case ground, escape, csi, csiSkip, osc, oscEscape, string, stringEscape, charset
  }

  let maxLines: Int
  let maxColumns: Int
  private(set) var lines: [String] = []
  private(set) var droppedLines = 0
  private var current: [Unicode.Scalar] = []
  private var column = 0
  private var state = Parse.ground
  private var params = ""

  init(maxLines: Int = defaultMaxLines, maxColumns: Int = defaultMaxColumns) {
    self.maxLines = max(1, maxLines)
    self.maxColumns = max(8, maxColumns)
  }

  /// Committed lines plus the line being written.
  var allLines: [String] { lines + [String(String.UnicodeScalarView(current))] }
  var text: String { allLines.joined(separator: "\n") }
  var isEmpty: Bool { lines.isEmpty && current.isEmpty }

  mutating func clear() {
    droppedLines += lines.count
    lines.removeAll()
    current.removeAll()
    column = 0
  }

  /// Writes a plain notice on its own line (exit status, gaps), never parsed as controls.
  mutating func notice(_ text: String) {
    if !current.isEmpty { newline() }
    for scalar in text.unicodeScalars where scalar.value >= 32 && scalar.value != 127 {
      put(scalar)
    }
    newline()
  }

  mutating func write(_ text: String) {
    for scalar in text.unicodeScalars { feed(scalar) }
  }

  private mutating func feed(_ s: Unicode.Scalar) {
    let v = s.value
    switch state {
    case .ground:
      switch v {
      case 0x1B: state = .escape
      case 0x9B: begin(.csi)
      case 0x9D: state = .osc
      case 0x0A, 0x0B, 0x0C: newline()
      case 0x0D: column = 0
      case 0x08: column = max(0, column - 1)
      case 0x09:
        let target = min(maxColumns, (column / 8 + 1) * 8)
        while column < target { put(" ") }
      case 0..<0x20, 0x7F, 0x80..<0xA0: break
      default: put(s)
      }
    case .escape:
      switch s {
      case "[": begin(.csi)
      case "]": state = .osc
      case "P", "X", "^", "_": state = .string
      case "(", ")", "*", "+", "-", ".", "/", "#", "%", " ": state = .charset
      default: state = .ground
      }
    case .charset:
      state = .ground
    case .csi:
      if (0x40...0x7E).contains(v) {
        state = .ground
        csi(s)
      } else if v == 0x1B {
        state = .escape
      } else if params.unicodeScalars.count < Self.maxSequenceBytes {
        params.unicodeScalars.append(s)
      } else {
        state = .csiSkip
      }
    case .csiSkip:
      // An overlong sequence is dropped up to its final byte, never echoed.
      if (0x40...0x7E).contains(v) { state = .ground } else if v == 0x1B { state = .escape }
    case .osc:
      if v == 0x07 || v == 0x9C { state = .ground } else if v == 0x1B { state = .oscEscape }
    case .oscEscape:
      state = s == "\\" ? .ground : .osc
    case .string:
      if v == 0x9C { state = .ground } else if v == 0x1B { state = .stringEscape }
    case .stringEscape:
      state = s == "\\" ? .ground : .string
    }
  }

  private mutating func begin(_ next: Parse) {
    params = ""
    state = next
  }

  private func numbers() -> [Int] {
    params.split(separator: ";", omittingEmptySubsequences: false).map {
      Int($0.filter(\.isNumber)) ?? 0
    }
  }

  private mutating func csi(_ final: Unicode.Scalar) {
    // Private-mode and intermediate sequences (`?25l`, `>c`, ...) carry no text.
    if params.first.map({ "?<>=".contains($0) }) == true { return }
    let n = numbers()
    let first = n.first ?? 0
    switch final {
    case "K":
      switch first {
      case 0: if column < current.count { current.removeSubrange(column...) }
      case 1:
        for i in 0..<min(column + 1, current.count) { current[i] = " " }
      default: current.removeAll()
      }
    case "C": moveTo(column + max(1, first))
    case "D": column = max(0, column - max(1, first))
    case "G": moveTo(max(1, first) - 1)
    case "J" where first == 2 || first == 3: clear()
    default: break
    }
  }

  private mutating func moveTo(_ target: Int) {
    column = max(0, min(target, maxColumns - 1))
  }

  private mutating func put(_ s: Unicode.Scalar) {
    if column >= maxColumns { newline() }
    while current.count < column { current.append(" ") }
    if column < current.count { current[column] = s } else { current.append(s) }
    column += 1
  }

  private mutating func newline() {
    lines.append(String(String.UnicodeScalarView(current)))
    current.removeAll(keepingCapacity: true)
    column = 0
    if lines.count >= maxLines {
      let excess = lines.count - maxLines + 1
      lines.removeFirst(excess)
      droppedLines += excess
    }
  }
}
