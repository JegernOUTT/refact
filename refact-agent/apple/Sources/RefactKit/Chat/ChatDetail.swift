import Foundation

/// Where full message details come from (web `fetchChatMessageDetail` targets).
enum ChatDetailTarget: Hashable, Sendable {
  /// `GET v1/chats/{id}/messages/{message_id}` for compact rows with `deferred_output`.
  case id(String)
  /// `GET v1/chats/{id}/history/message?index=&revision=` for `deferred_history_row` placeholders.
  case index(Int, revision: String)

  var revision: String? {
    if case .index(_, let revision) = self { return revision }
    return nil
  }
}

/// Cache identity: authority epoch, window start for positional rows, target and the exact
/// compact row, so an updated row never reuses an older body.
struct ChatDetailKey: Hashable {
  let epoch: Int
  let start: Int
  let target: ChatDetailTarget
  let row: JSON
}

/// Bounded LRU of loaded details (web `useDeferredDetail`: 64 entries, 8 MiB).
struct ChatDetailCache {
  static let maxEntries = 64
  static let maxBytes = 8 * 1024 * 1024

  private var entries: [ChatDetailKey: (value: JSON, bytes: Int)] = [:]
  private var order: [ChatDetailKey] = []
  private(set) var totalBytes = 0

  var count: Int { order.count }

  mutating func value(for key: ChatDetailKey) -> JSON? {
    guard let entry = entries[key] else { return nil }
    if let i = order.firstIndex(of: key) {
      order.remove(at: i)
      order.append(key)
    }
    return entry.value
  }

  mutating func insert(_ value: JSON, for key: ChatDetailKey) {
    let bytes = (try? JSONEncoder().encode(value).count) ?? Int.max
    guard bytes <= Self.maxBytes else { return }
    remove(key)
    while let oldest = order.first,
      totalBytes + bytes > Self.maxBytes || order.count >= Self.maxEntries
    {
      remove(oldest)
    }
    entries[key] = (value, bytes)
    order.append(key)
    totalBytes += bytes
  }

  mutating func remove(_ key: ChatDetailKey) {
    guard let entry = entries.removeValue(forKey: key) else { return }
    totalBytes -= entry.bytes
    order.removeAll { $0 == key }
  }

  mutating func removeAll() {
    entries = [:]
    order = []
    totalBytes = 0
  }
}
