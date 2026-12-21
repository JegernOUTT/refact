import Foundation

/// A failed terminal request with the server's own explanation when it gave one.
struct TerminalFailure: LocalizedError, Equatable, Sendable {
  let message: String
  var status: Int? = nil
  var errorDescription: String? { message }

  /// The caller may no longer use this process (`useExecSession` `commandError`).
  var closesSession: Bool { [401, 403, 404].contains(status ?? 0) }

  static func from(_ error: Error) -> TerminalFailure {
    if let failure = error as? TerminalFailure { return failure }
    if let http = error as? HTTPFailure {
      let text = http.detail?.trimmingCharacters(in: .whitespacesAndNewlines)
      let body = String(decoding: http.body.prefix(2_048), as: UTF8.self)
        .trimmingCharacters(in: .whitespacesAndNewlines)
      let fallback = "Terminal request failed (HTTP \(http.status))"
      let message = text.flatMap { $0.isEmpty ? nil : $0 } ?? (body.hasPrefix("{") || body.isEmpty ? fallback : body)
      return TerminalFailure(message: message, status: http.status)
    }
    return TerminalFailure(message: error.localizedDescription)
  }
}

struct TerminalSpawned: Equatable, Sendable {
  let id: String
  let status: TerminalStatus
  let commandPreview: String?
}

/// Engine exec commands used by the drawer (`gui/src/services/refact/exec.ts`).
protocol TerminalCommands: Sendable {
  func spawn(chatID: String, rows: Int, cols: Int) async throws -> TerminalSpawned
  func kill(processID: String, chatID: String) async throws
  func resize(processID: String, chatID: String, rows: Int, cols: Int) async throws
  func write(processID: String, chatID: String, chars: String) async throws
}

/// Live commands over the project `APIClient`. The interactive shell is only ever started by
/// an explicit `spawn` (the "New terminal" action); nothing here runs a command by itself.
struct TerminalAPI: TerminalCommands {
  /// Matches `INTERACTIVE_SHELL_ENV` in `TerminalPanel.tsx`.
  static let shellEnvironment: [String: String] = [
    "TERM": "xterm-256color", "COLORTERM": "truecolor", "NO_COLOR": "",
  ]
  static let maxDimension = 1_000

  let api: APIClient

  static func clamp(_ value: Int) -> Int { min(max(1, value), maxDimension) }

  static func processPath(_ id: String, _ action: String) -> String {
    "v1/exec/\(APIClient.segment(id))/\(action)"
  }

  static func spawnBody(chatID: String, rows: Int, cols: Int) -> JSON {
    .object([
      "chat_id": .string(chatID),
      "env": .object(shellEnvironment.mapValues { .string($0) }),
      "pty": .bool(true),
      "rows": .number(Double(clamp(rows))),
      "cols": .number(Double(clamp(cols))),
    ])
  }

  static func parseSpawned(_ value: JSON) throws -> TerminalSpawned {
    guard let id = value["process_id"].string, !id.isEmpty,
      let status = value["status"].string.flatMap(TerminalStatus.init(rawValue:))
    else { throw TerminalFailure(message: "Invalid terminal response from Refact.") }
    let preview = value["command_preview"]
    guard preview == .null || preview.string != nil else {
      throw TerminalFailure(message: "Invalid terminal response from Refact.")
    }
    return TerminalSpawned(id: id, status: status, commandPreview: preview.string)
  }

  private func call(_ path: String, query: [String: String] = [:], body: JSON) async throws -> JSON {
    do {
      return try await api.json(path, method: "POST", query: query, body: body)
    } catch is CancellationError {
      throw CancellationError()
    } catch {
      throw TerminalFailure.from(error)
    }
  }

  func spawn(chatID: String, rows: Int, cols: Int) async throws -> TerminalSpawned {
    try Self.parseSpawned(
      await call("v1/exec/spawn", body: Self.spawnBody(chatID: chatID, rows: rows, cols: cols)))
  }

  func kill(processID: String, chatID: String) async throws {
    _ = try await call(
      Self.processPath(processID, "kill"), query: ["chat_id": chatID], body: .object([:]))
  }

  func resize(processID: String, chatID: String, rows: Int, cols: Int) async throws {
    _ = try await call(
      Self.processPath(processID, "resize"),
      body: .object([
        "rows": .number(Double(Self.clamp(rows))), "cols": .number(Double(Self.clamp(cols))),
        "chat_id": .string(chatID),
      ]))
  }

  func write(processID: String, chatID: String, chars: String) async throws {
    _ = try await call(
      Self.processPath(processID, "stdin"),
      body: .object(["chars": .string(chars), "chat_id": .string(chatID)]))
  }
}

/// Live projections the drawer reads: `exec.list` and `exec.process` for the current chat.
@MainActor protocol TerminalFeed: AnyObject {
  func list(chatID: String) -> AsyncThrowingStream<BusEvent, Error>
  func process(chatID: String, processID: String, mode: TerminalOutputMode)
    -> AsyncThrowingStream<BusEvent, Error>
  func refreshList(chatID: String)
  func refreshProcess(chatID: String, processID: String, mode: TerminalOutputMode)
}

/// `TerminalFeed` over the shared, multiplexed `EventBus` (no extra connection).
@MainActor final class TerminalBusFeed: TerminalFeed {
  let bus: EventBus
  init(bus: EventBus) { self.bus = bus }

  func list(chatID: String) -> AsyncThrowingStream<BusEvent, Error> {
    bus.events("exec.list", chatID: chatID)
  }

  func process(chatID: String, processID: String, mode: TerminalOutputMode)
    -> AsyncThrowingStream<BusEvent, Error>
  {
    bus.events("exec.process", chatID: chatID, resourceID: processID, variant: mode.rawValue)
  }

  func refreshList(chatID: String) { bus.refresh("exec.list", chatID: chatID) }

  func refreshProcess(chatID: String, processID: String, mode: TerminalOutputMode) {
    bus.refresh("exec.process", chatID: chatID, resourceID: processID, variant: mode.rawValue)
  }
}
