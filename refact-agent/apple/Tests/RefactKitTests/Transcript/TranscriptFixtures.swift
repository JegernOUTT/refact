import Foundation

@testable import RefactKit

/// Transcript test fixtures shaped like engine chat rows (gui toolRunGroups.test.ts helpers).
final class TXCalls {
  private var seq = 0

  func call(_ name: String, _ args: [String: JSON] = [:], stamps: (Double, Double)? = nil) -> JSON {
    raw(name, TXF.encode(.object(args)), stamps: stamps)
  }

  func raw(_ name: String, _ arguments: String, stamps: (Double, Double)? = nil) -> JSON {
    seq += 1
    var fields: [String: JSON] = [
      "id": .string("call-\(seq)"), "index": .number(0), "type": .string("function"),
      "function": .object(["name": .string(name), "arguments": .string(arguments)]),
    ]
    if let stamps {
      fields["started_at_ms"] = .number(stamps.0)
      fields["completed_at_ms"] = .number(stamps.1)
    }
    return .object(fields)
  }
}

enum TXF {
  static func encode(_ value: JSON) -> String {
    let encoder = JSONEncoder()
    encoder.outputFormatting = [.sortedKeys]
    return String(decoding: (try? encoder.encode(value)) ?? Data("{}".utf8), as: UTF8.self)
  }

  static func json(_ text: String) -> JSON {
    (try? JSONDecoder().decode(JSON.self, from: Data(text.utf8))) ?? .null
  }

  static func s(_ text: String) -> JSON { .string(text) }

  static func assistant(
    _ id: String, _ content: String, _ calls: [JSON] = [], _ extra: [String: JSON] = [:]
  ) -> JSON {
    var fields: [String: JSON] = [
      "role": .string("assistant"), "message_id": .string(id), "content": .string(content),
    ]
    if !calls.isEmpty { fields["tool_calls"] = .array(calls) }
    for (key, value) in extra { fields[key] = value }
    return .object(fields)
  }

  static func results(_ calls: [JSON]) -> [JSON] {
    calls.map { call in
      .object([
        "role": .string("tool"), "tool_call_id": call["id"], "content": .string("ok"),
        "tool_failed": .bool(false),
      ])
    }
  }

  static func user(_ id: String, _ content: String, _ extra: [String: JSON] = [:]) -> JSON {
    var fields: [String: JSON] = [
      "role": .string("user"), "message_id": .string(id), "content": .string(content),
    ]
    for (key, value) in extra { fields[key] = value }
    return .object(fields)
  }

  static func turn(_ messages: [JSON]...) -> [JSON] {
    [user("u1", "go")] + messages.flatMap { $0 }
  }

  static func notice(_ id: String, _ content: String, _ extra: [String: JSON] = [:]) -> JSON {
    var fields: [String: JSON] = [
      "role": .string("event"), "message_id": .string(id), "content": .string(content),
      "subkind": .string("system_notice"), "source": .string("agents.message"),
    ]
    for (key, value) in extra { fields[key] = value }
    return .object(fields)
  }

  static func diffChunk(_ file: String, _ add: String, _ remove: String = "") -> JSON {
    .object([
      "file_name": .string(file), "file_action": .string("edit"), "line1": .number(1),
      "line2": .number(1), "lines_add": .string(add), "lines_remove": .string(remove),
    ])
  }

  /// Marks the last assistant row as streaming, like the chat store's `_streaming`.
  static func streaming(_ messages: [JSON]) -> [JSON] {
    var copy = messages
    if let index = copy.lastIndex(where: { $0["role"].string == "assistant" }) {
      copy[index]["_streaming"] = .bool(true)
    }
    return copy
  }

  static func group(_ messages: [JSON], streaming live: Bool = false, size: Int? = nil) -> [TranscriptRow] {
    let rows = live ? streaming(messages) : messages
    let items = TranscriptBuilder.build(rows)
    return TranscriptGrouping.group(items, historySize: size ?? items.count)
  }

  static func shape(_ rows: [TranscriptRow]) -> [String] {
    rows.map { row in
      switch row {
      case .item(let item): return item.key
      case .run(let run): return "run[\(run.members.map(\.key).joined(separator: ","))]"
      }
    }
  }

  static func runs(_ rows: [TranscriptRow]) -> [TranscriptToolRun] {
    rows.compactMap { if case .run(let run) = $0 { return run } else { return nil } }
  }

  static func item(_ row: TranscriptRow) -> TranscriptItem? {
    if case .item(let item) = row { return item }
    return nil
  }

  /// Web `runText`: the parts summary of a run without call states.
  static func runText(_ run: TranscriptToolRun) -> String {
    TranscriptRunSummaries.summarize(run.calls, diffs: run.diffsByCall, cards: run.cards).text
  }

  static func summary(_ calls: [JSON], cards: TranscriptRunCards = TranscriptRunCards(), diffs: [String: [JSON]] = [:])
    -> TranscriptRunSummary
  {
    let parsed = calls.enumerated().map {
      TranscriptCall($0.element, position: $0.offset, owner: "t", server: false)
    }
    return TranscriptRunSummaries.summarize(parsed, diffs: diffs, cards: cards)
  }

  static func viewCallNames(_ row: TranscriptRow) -> [String]? {
    item(row)?.view?.calls.map(\.rawName)
  }
}
