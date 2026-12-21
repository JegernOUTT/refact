import Foundation

/// Bounded raw output log of one session, replayed into a freshly created emulator view
/// (after hide/show, tab switch or a web content crash). Trimming happens on whole pieces.
struct TerminalReplay: Equatable, Sendable {
  static let defaultLimit = 1_000_000
  static let trimmedNotice = "\u{1b}[2m[earlier output was trimmed]\u{1b}[22m\r\n"

  struct Cursor: Equatable, Sendable {
    let epoch: Int
    let index: Int
  }

  enum Update: Equatable, Sendable {
    case append(String)
    case reset(String)
  }

  let limit: Int
  private(set) var epoch = 0
  private(set) var start = 0
  private(set) var pieces: [String] = []
  private(set) var bytes = 0

  init(limit: Int = defaultLimit) { self.limit = max(1_024, limit) }

  var end: Cursor { Cursor(epoch: epoch, index: start + pieces.count) }
  var text: String { pieces.joined() }

  mutating func append(_ text: String) {
    guard !text.isEmpty else { return }
    pieces.append(text)
    bytes += text.utf8.count
    while bytes > limit, pieces.count > 1 {
      bytes -= pieces.removeFirst().utf8.count
      start += 1
    }
  }

  mutating func clear() {
    epoch += 1
    start = 0
    pieces.removeAll()
    bytes = 0
  }

  /// What a view that already consumed up to `cursor` must write next.
  func since(_ cursor: Cursor?) -> Update? {
    if let cursor, cursor.epoch == epoch, cursor.index >= start {
      let from = cursor.index - start
      guard from < pieces.count else { return nil }
      return .append(pieces[from...].joined())
    }
    return .reset((start > 0 ? Self.trimmedNotice : "") + text)
  }
}

/// Grid fitting from measured cell dimensions (the job of xterm's addon-fit, done natively).
enum TerminalFit {
  /// Matches addon-fit: room is kept for the scrollbar when scrollback is enabled.
  static let scrollbarWidth: Double = 14

  static func grid(
    width: Double, height: Double, cellWidth: Double, cellHeight: Double,
    scrollbar: Double = scrollbarWidth
  ) -> (rows: Int, cols: Int)? {
    guard [width, height, cellWidth, cellHeight, scrollbar].allSatisfy(\.isFinite),
      cellWidth > 0, cellHeight > 0
    else { return nil }
    let cols = Int(((width - max(0, scrollbar)) / cellWidth).rounded(.down))
    let rows = Int((height / cellHeight).rounded(.down))
    guard cols >= 2, rows >= 1 else { return nil }
    return (min(rows, TerminalAPI.maxDimension), min(cols, TerminalAPI.maxDimension))
  }
}

/// A message posted by the emulator page. Everything is validated: the page is ours, but the
/// native side never trusts shape or size.
enum TerminalBridgeMessage: Equatable, Sendable {
  static let maxDataLength = 65_536

  case ready
  case data(String)
  case metrics(width: Double, height: Double, cellWidth: Double, cellHeight: Double)
  case find
  case results(index: Int, count: Int)
  case failed(String)

  static func parse(_ body: Any) -> TerminalBridgeMessage? {
    guard let object = body as? [String: Any], let type = object["type"] as? String else { return nil }
    func number(_ key: String) -> Double? {
      guard let value = object[key] as? NSNumber, CFGetTypeID(value) != CFBooleanGetTypeID() else { return nil }
      let double = value.doubleValue
      return double.isFinite ? double : nil
    }
    switch type {
    case "ready": return .ready
    case "find": return .find
    case "data":
      guard let data = object["data"] as? String, !data.isEmpty, data.utf16.count <= maxDataLength else {
        return nil
      }
      return .data(data)
    case "metrics":
      guard let width = number("width"), let height = number("height"),
        let cellWidth = number("cellWidth"), let cellHeight = number("cellHeight"),
        width >= 0, height >= 0, cellWidth >= 0, cellHeight >= 0
      else { return nil }
      return .metrics(width: width, height: height, cellWidth: cellWidth, cellHeight: cellHeight)
    case "results":
      guard let index = number("index"), let count = number("count"), count >= 0, index >= -1,
        index.rounded() == index, count.rounded() == count, count <= 1e9
      else { return nil }
      return .results(index: Int(index), count: Int(count))
    case "error":
      let message = (object["message"] as? String).map { String($0.prefix(500)) } ?? "Terminal failed"
      return .failed(message)
    default:
      return nil
    }
  }
}

/// How the active session is shown: the full xterm.js emulator, or the accessible line view
/// (VoiceOver, UI tests, missing resources).
enum TerminalDisplay: String, Sendable, Equatable, CaseIterable {
  case emulator, lines
}
