import Foundation

/// Exec process status (`gui/src/services/refact/exec.ts` `ExecStatus`).
enum TerminalStatus: String, Sendable, Equatable, CaseIterable {
  case starting, running, exited, failed, killed
  case sandboxLauncherFailed = "sandbox_launcher_failed"
  case timedOut = "timed_out"

  /// Mirrors `isFinishedStatus`: anything but `starting` and `running`.
  var isFinished: Bool { self != .starting && self != .running }

  var label: String {
    switch self {
    case .sandboxLauncherFailed: return "sandbox failed"
    case .timedOut: return "timed out"
    default: return rawValue
    }
  }
}

/// One `exec.list` row (`ExecProcessSnapshot`).
struct TerminalProcess: Equatable, Sendable {
  let id: String
  let status: TerminalStatus
  let commandPreview: String
  let createdAtMs: Int
  let tty: Bool
  let serviceName: String?
  let exitCode: Int?
  let endedAtMs: Int?

  /// Strict like the web `processRow`: one malformed field rejects the row.
  static func parse(_ value: JSON) -> TerminalProcess? {
    guard case .object(let row) = value, let id = row["process_id"]?.string, !id.isEmpty,
      let status = row["status"]?.string.flatMap(TerminalStatus.init(rawValue:)),
      let preview = row["command_preview"]?.string,
      let created = TerminalWire.counter(row["created_at_ms"] ?? .null),
      let tty = row["tty"]?.bool
    else { return nil }
    let service = row["service_name"] ?? .null
    guard service == .null || service.string != nil else { return nil }
    let exit = row["exit_code"] ?? .null
    guard exit == .null || exit.int != nil else { return nil }
    let ended = row["ended_at_ms"] ?? .null
    guard ended == .null || TerminalWire.counter(ended) != nil else { return nil }
    return TerminalProcess(
      id: id, status: status, commandPreview: preview, createdAtMs: created, tty: tty,
      serviceName: service.string, exitCode: exit.int, endedAtMs: TerminalWire.counter(ended))
  }
}

/// Output chunk of `exec.process` (`ExecOutputChunk`). `seq`/`offset` are byte positions in
/// `raw` mode and chunk indices in `transcript` mode.
struct TerminalChunk: Equatable, Sendable {
  let seq: Int
  let stream: String
  let text: String
  let offset: Int?
}

enum TerminalOutputMode: String, Sendable, Equatable {
  case raw, transcript
}

/// `exec.process` snapshot `output` (`ExecProcessOutput`).
struct TerminalOutput: Equatable, Sendable {
  let mode: TerminalOutputMode
  let start: Int
  let next: Int
  let chunks: [TerminalChunk]
  let truncated: Bool
}

enum TerminalWire {
  static let maxSafeInteger: Double = 9_007_199_254_740_991

  /// A non-negative safe integer (`counter` in `exec.ts`).
  static func counter(_ value: JSON) -> Int? {
    guard let n = value.double, n >= 0, n <= maxSafeInteger, n.rounded() == n else { return nil }
    return Int(n)
  }

  /// `isExecList`: the whole snapshot is rejected when any row is malformed.
  static func list(_ value: JSON) -> [TerminalProcess]? {
    guard case .array(let rows)? = value.object["processes"] else { return nil }
    var out: [TerminalProcess] = []
    for row in rows {
      guard let process = TerminalProcess.parse(row) else { return nil }
      out.append(process)
    }
    return out
  }

  static func chunks(_ value: JSON) -> [TerminalChunk]? {
    guard case .array(let rows) = value else { return nil }
    var out: [TerminalChunk] = []
    for row in rows {
      guard case .object(let o) = row, let seq = counter(o["seq"] ?? .null),
        let stream = o["stream"]?.string, ["combined", "stdout", "stderr"].contains(stream),
        let text = o["text"]?.string
      else { return nil }
      var offset: Int?
      if let raw = o["offset"] {
        guard let value = counter(raw), value > seq else { return nil }
        offset = value
      }
      out.append(TerminalChunk(seq: seq, stream: stream, text: text, offset: offset))
    }
    return out
  }

  static func output(_ value: JSON) -> TerminalOutput? {
    guard case .object(let o) = value,
      let mode = o["mode"]?.string.flatMap(TerminalOutputMode.init(rawValue:)),
      let start = counter(o["start"] ?? .null), let next = counter(o["next"] ?? .null),
      start <= next, let truncated = o["truncated"]?.bool,
      let chunks = chunks(o["chunks"] ?? .null)
    else { return nil }
    return TerminalOutput(mode: mode, start: start, next: next, chunks: chunks, truncated: truncated)
  }

  /// Port of `applyChunks`: the chunks that continue exactly from `cursor` up to `next`,
  /// trimming an overlapping first chunk on a UTF-8 boundary. `nil` means a gap or invalid
  /// offsets, so the caller must ask for a fresh snapshot instead of guessing.
  static func apply(
    _ mode: TerminalOutputMode, cursor start: Int, _ chunks: [TerminalChunk], next: Int
  ) -> [TerminalChunk]? {
    var cursor = start
    var pending: [TerminalChunk] = []
    for chunk in chunks {
      guard let end = mode == .raw ? chunk.offset : chunk.seq + 1, chunk.seq <= cursor, end <= next
      else { return nil }
      if end <= cursor { continue }
      if chunk.seq < cursor {
        let bytes = Array(chunk.text.utf8)
        guard bytes.count == end - chunk.seq else { return nil }
        let from = cursor - chunk.seq
        guard bytes[from] & 0xC0 != 0x80,
          let text = String(bytes: bytes[from...], encoding: .utf8)
        else { return nil }
        pending.append(TerminalChunk(seq: cursor, stream: chunk.stream, text: text, offset: chunk.offset))
      } else {
        pending.append(chunk)
      }
      cursor = end
    }
    return cursor >= next ? pending : nil
  }

  /// `exitNoticeText` from `useExecSession.ts`.
  static func exitNotice(_ status: TerminalStatus, exitCode: Int?) -> String {
    switch status {
    case .killed: return "process killed"
    case .timedOut: return "process timed out"
    case .sandboxLauncherFailed, .failed: return "process failed"
    default: return exitCode.map { "process exited with code \($0)" } ?? "process exited"
    }
  }

  /// Display-only command line: terminal controls (C0 except newline, DEL and C1) are escaped
  /// so metadata can never drive the screen (`commandHeader`).
  static func commandHeader(_ command: String) -> String {
    var out = "$ "
    let normalized = command.replacingOccurrences(of: "\r\n", with: "\n")
      .replacingOccurrences(of: "\r", with: "\n")
    for scalar in normalized.unicodeScalars {
      let v = scalar.value
      if (v < 32 && scalar != "\n") || (127...159).contains(v) {
        out += "\\x" + String(format: "%02x", v)
      } else {
        out.unicodeScalars.append(scalar)
      }
    }
    return out.replacingOccurrences(of: "\n", with: "\r\n") + "\r\n"
  }
}

/// One terminal tab (`TerminalSessionMetadata`).
struct TerminalTab: Equatable, Sendable, Identifiable {
  let id: String
  var label: String
  var status: TerminalStatus
  var tty: Bool

  init(id: String, commandPreview: String?, status: TerminalStatus, tty: Bool) {
    let preview = commandPreview?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
    self.id = id
    self.label = preview.isEmpty ? "shell" : preview
    self.status = status
    self.tty = tty
  }

  init(_ process: TerminalProcess) {
    self.init(
      id: process.id, commandPreview: process.commandPreview, status: process.status, tty: process.tty)
  }

  var title: String { "\(label) · \(id.prefix(8))" }
}

/// Session list of one chat: a port of `terminalSlice.ts` reducers for a single chat id.
struct TerminalTabs: Equatable, Sendable {
  static let maxRecentlyClosed = 256

  private(set) var tabs: [TerminalTab] = []
  private(set) var activeID: String?
  private(set) var recentlyClosed: [String] = []
  private var listed: Set<String> = []

  var active: TerminalTab? { tabs.first { $0.id == activeID } }
  var runningCount: Int { tabs.filter { !$0.status.isFinished }.count }

  private mutating func close(_ id: String) {
    if !recentlyClosed.contains(id) {
      recentlyClosed.append(id)
      if recentlyClosed.count > Self.maxRecentlyClosed { recentlyClosed.removeFirst() }
    }
    guard let index = tabs.firstIndex(where: { $0.id == id }) else { return }
    tabs.remove(at: index)
    if activeID == id {
      activeID = index < tabs.count ? tabs[index].id : (index > 0 ? tabs[index - 1].id : nil)
    }
  }

  /// `sessionAdded`: a newly spawned (or explicitly attached) session becomes active.
  mutating func added(_ tab: TerminalTab) {
    if tab.status.isFinished { return close(tab.id) }
    if recentlyClosed.contains(tab.id) { return }
    if let index = tabs.firstIndex(where: { $0.id == tab.id }) {
      tabs[index] = tab
    } else {
      tabs.append(tab)
    }
    activeID = tab.id
  }

  /// `sessionsReattached`: reconcile with an `exec.list` snapshot of this chat.
  mutating func reattached(_ incoming: [TerminalTab]) {
    let known = Set(incoming.map(\.id))
    let previouslyListed = listed
    listed = known
    let closed = Set(recentlyClosed)
    for tab in incoming where tab.status.isFinished { close(tab.id) }
    let next =
      incoming.filter { !$0.status.isFinished && !closed.contains($0.id) }
      + tabs.filter { !known.contains($0.id) && !previouslyListed.contains($0.id) }
    tabs = next
    if let activeID, next.contains(where: { $0.id == activeID }) { return }
    activeID = next.first?.id
  }

  /// `activeSessionChanged`: only known sessions can become active.
  mutating func activate(_ id: String) {
    if tabs.contains(where: { $0.id == id }) { activeID = id }
  }

  /// `sessionStatusChanged`: a finished session closes its tab.
  mutating func statusChanged(_ id: String, _ status: TerminalStatus) {
    if status.isFinished { return close(id) }
    if let index = tabs.firstIndex(where: { $0.id == id }) { tabs[index].status = status }
  }

  /// `sessionRemoved`.
  mutating func removed(_ id: String) { close(id) }
}
