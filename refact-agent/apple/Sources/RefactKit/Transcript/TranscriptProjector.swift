import Foundation

/// Views can retain previous drafts without forcing a copy of the grouped history.
struct TranscriptSnapshot: RandomAccessCollection {
  let history: ArraySlice<TranscriptRow>
  fileprivate(set) var last: TranscriptRow?
  #if os(watchOS)
    let watchHistory: [TranscriptItem]
  #endif

  init(_ rows: [TranscriptRow] = []) {
    history = rows.dropLast()
    #if os(watchOS)
      watchHistory = WatchMessages.items(rows.dropLast())
    #endif
    last = rows.last
  }

  var startIndex: Int { 0 }
  var endIndex: Int { history.count + (last == nil ? 0 : 1) }

  subscript(position: Int) -> TranscriptRow {
    if position == history.endIndex, let last { return last }
    return history[position]
  }
}

final class TranscriptProjector {
  private var lastMessages: [JSON]?
  private var lastRows = TranscriptSnapshot()
  private var materializedRows: [TranscriptRow]?
  private var tailRepeated = false
  private let cache = TranscriptArgsCache()
  private(set) var fullProjectionCount = 0

  func rows(for messages: [JSON]) -> [TranscriptRow] {
    let snapshot = snapshot(for: messages)
    if let materializedRows { return materializedRows }
    let rows = Array(snapshot)
    materializedRows = rows
    return rows
  }

  func snapshot(for messages: [JSON]) -> TranscriptSnapshot {
    if let last = lastMessages, last.count == messages.count {
      if JSON.sameChatTail(last.last, messages.last) {
        if last == messages { return lastRows }
      } else if let tail = messages.last, let item = updatedTail(tail, index: messages.count - 1),
        last.dropLast() == messages.dropLast()
      {
        lastRows.last = .item(item)
        materializedRows = nil
        lastMessages = messages
        return lastRows
      }
    }
    fullProjectionCount += 1
    let rows = Self.project(messages, cache: cache)
    cache.sweep()
    lastRows = TranscriptSnapshot(rows)
    materializedRows = rows
    // With duplicate keys, restoring split pieces can materialize the same
    // source item more than once. Updating only the last copy would be stale.
    tailRepeated = lastRows.history.contains { row in
      guard case .item(let item) = row else { return false }
      return item.index == messages.count - 1
    }
    lastMessages = messages
    return lastRows
  }

  // An unsplit assistant with the same prose/reasoning visibility keeps its reply
  // boundary in both grouping modes. All other fields may affect earlier rows.
  private func updatedTail(_ message: JSON, index: Int) -> TranscriptItem? {
    guard !tailRepeated, case .item(var item) = lastRows.last, item.kind == .assistant,
      item.index == index, item.view == nil,
      case .object(var old) = item.message, case .object(let new) = message
    else { return nil }
    for key in ["content", "reasoning_content"] {
      guard (old[key]?.txNonBlank != nil) == (new[key]?.txNonBlank != nil) else { return nil }
      old[key] = new[key]
    }
    old["usage"] = new["usage"]
    guard old == new else { return nil }
    item.message = message
    return item
  }

  static func project(_ messages: [JSON], cache: TranscriptArgsCache? = nil) -> [TranscriptRow] {
    let items = TranscriptBuilder.build(messages, cache: cache)
    let start = messages.first?["_index"].txSafeInt ?? 0
    return TranscriptGrouping.group(items, historySize: start + messages.count)
  }

  static func rowHeads(_ messages: [JSON]) -> [Int] {
    project(messages).map { heads($0).min() ?? 0 }
  }

  /// Head message positions each row renders, for anchoring.
  static func heads(_ row: TranscriptRow) -> [Int] {
    switch row {
    case .item(let item): return [item.index]
    case .run(let run): return run.members.map(\.index)
    }
  }
}

extension ToolTranscript {
  /// Row ids in display order; each row view carries `.id(rowID)`.
  static func anchorIDs(_ messages: [JSON]) -> [String] {
    TranscriptProjector.project(messages).map(\.id)
  }

  /// The id of the row that renders the message with absolute history index
  /// `absoluteIndex` (its `_index`, or its position when rows carry no `_index`). Use it to
  /// restore the reading position after older pages are prepended: a prepended page can
  /// merge into the top group and change that group's id, so anchor by message.
  static func anchorID(forMessageAt absoluteIndex: Int?, in messages: [JSON]) -> String? {
    guard let absoluteIndex else { return nil }
    let position =
      messages.firstIndex { $0["_index"].txSafeInt == absoluteIndex }
      ?? (messages.indices.contains(absoluteIndex) && messages.allSatisfy { $0["_index"] == .null }
        ? absoluteIndex : nil)
    guard let position else { return nil }
    var best: (head: Int, id: String)?
    for row in TranscriptProjector.project(messages) {
      for head in TranscriptProjector.heads(row) where head <= position {
        if head > (best?.head ?? -1) { best = (head, row.id) }
      }
    }
    return best?.id
  }
}

enum TranscriptDetailError: LocalizedError, Equatable {
  case wrongTool
  case wrongMessage
  case unavailable

  var errorDescription: String? {
    switch self {
    case .wrongTool: return "The engine returned the wrong tool output."
    case .wrongMessage: return "The engine returned the wrong message details."
    case .unavailable: return "Message details are unavailable."
    }
  }
}

/// Requests and checks for full rows behind compact ones. Caching lives in the chat
/// store's `detail(_:)`; rows keep only what they currently display.
enum TranscriptDetails {
  /// The compact row handed to `loadDetail`, with `_index` set to its position when the
  /// chat store did not stamp one.
  static func request(_ message: JSON, position: Int) -> JSON {
    guard message["_index"] == .null else { return message }
    var copy = message
    copy["_index"] = .number(Double(position))
    return copy
  }

  /// Identity of a request, so a row reloads when it starts showing a different message.
  static func key(chatID: String, _ message: JSON) -> String {
    [
      chatID, message["_index"].txSafeInt.map(String.init) ?? "", message["role"].string ?? "",
      message["message_id"].string ?? "", message["tool_call_id"].string ?? "",
    ].joined(separator: "\u{1F}")
  }

  /// Web `useDeferredDetail` checks: the full row must not be compact and must match the
  /// requested role, id and tool call.
  static func validate(compact: JSON, full: JSON) throws -> JSON {
    let role = compact["role"].string
    let positional = compact.txWire("deferred_history_row").bool == true
    if TranscriptBuilder.isDeferred(full) {
      throw role == "tool" ? TranscriptDetailError.wrongTool : TranscriptDetailError.wrongMessage
    }
    if !positional {
      let id = compact["message_id"].string ?? ""
      let fullID = full["message_id"].string ?? ""
      let callID = compact["tool_call_id"].string
      if full["role"].string != role || fullID != id
        || (callID != nil && callID != "" && full["tool_call_id"].string != callID)
      {
        throw role == "tool" ? TranscriptDetailError.wrongTool : TranscriptDetailError.wrongMessage
      }
    }
    return full
  }
}

/// What every row needs from the transcript; equality ignores the closure and client.
struct TranscriptContext: Equatable {
  let api: APIClient
  let chatID: String
  let load: (JSON) async throws -> JSON

  static func == (lhs: TranscriptContext, rhs: TranscriptContext) -> Bool {
    lhs.chatID == rhs.chatID
  }
}
