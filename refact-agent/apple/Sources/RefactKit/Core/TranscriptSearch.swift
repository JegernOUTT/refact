#if !os(watchOS)
  import Foundation

  /// Search over loaded transcript rows, mirroring the web chat header "Find or jump" picker.
  /// Results point at transcript row ids (`TranscriptRow.id`, the ids rows render with).
  enum ConversationFind {
    struct Match: Equatable, Identifiable {
      let rowID: String
      let index: Int
      let label: String
      let snippet: String
      var id: String { "\(rowID)#\(index)" }
    }

    struct State {
      static let page = 60
      var query = "" {
        didSet {
          let trimmed = query.trimmingCharacters(in: .whitespacesAndNewlines)
          guard trimmed != needle else { return }
          needle = trimmed
          results = nil
          limit = Self.page
          submitted = false
        }
      }
      private(set) var needle = ""
      private(set) var results: [Match]?
      private(set) var limit = page
      private var submitted = false

      mutating func invalidateHistory() { results = nil }
      mutating func showMore() { limit += Self.page }

      mutating func submit() -> String? {
        submitted = results == nil
        return results?.first?.rowID
      }

      mutating func receive(_ hits: [Match], for search: String) -> String? {
        guard search == needle else { return nil }
        results = hits
        defer { submitted = false }
        return submitted ? hits.first?.rowID : nil
      }

      var status: String {
        guard let count = results?.count else { return "Searching loaded messages…" }
        let noun = needle.isEmpty ? (count == 1 ? "request" : "requests") : (count == 1 ? "match" : "matches")
        let total = count == 0 ? "No" : count > limit ? "Showing \(limit) of \(count)" : String(count)
        return "\(total) \(noun) in loaded messages"
      }
    }

    static func members(_ row: TranscriptRow) -> [TranscriptItem] {
      switch row {
      case .item(let item): return [item]
      case .run(let run): return run.members
      }
    }

    /// Scan a row at a time, preserving the row anchor even for split/grouped tools.
    struct Scan {
      let needle: String
      private(set) var hits: [Match] = []
      private var seen: Set<String> = []

      init(_ query: String) {
        needle = query.trimmingCharacters(in: .whitespacesAndNewlines)
      }

      mutating func append(_ row: TranscriptRow, limit: Int = .max) {
        for item in members(row) {
          guard !Task.isCancelled, hits.count < limit else { return }
          guard !needle.isEmpty || item.kind == .user else { continue }
          let text = ConversationFind.text(of: item)
          let excerpt: String
          if needle.isEmpty {
            excerpt = snippet(text, around: text.startIndex..<text.startIndex, radius: 80)
          } else {
            guard let range = text.range(of: needle, options: [.caseInsensitive, .diacriticInsensitive])
            else { continue }
            excerpt = snippet(text, around: range)
          }
          let hit = Match(
            rowID: row.id, index: item.index, label: needle.isEmpty ? "Request" : label(item),
            snippet: excerpt)
          if seen.insert(hit.id).inserted { hits.append(hit) }
        }
      }
    }

    static func matches(_ query: String, in rows: [TranscriptRow], limit: Int = .max) -> [Match] {
      var scan = Scan(query)
      for row in rows {
        guard !Task.isCancelled, scan.hits.count < limit else { break }
        scan.append(row, limit: limit)
      }
      return scan.hits
    }

    static func lastRequest(in rows: [TranscriptRow]) -> String? {
      rows.last { row in members(row).contains { $0.kind == .user } }?.id
    }

    /// Text a row shows or summarizes: prose, reasoning, event text, tool names, arguments
    /// and loaded tool results. Split assistant pieces search only the parts they render.
    static func text(of item: TranscriptItem) -> String {
      var parts: [String] = []
      var seen = Set<String>()
      func add(_ value: String?) {
        guard let value = value?.trimmingCharacters(in: .whitespacesAndNewlines), !value.isEmpty,
          seen.insert(value).inserted
        else { return }
        parts.append(value)
      }
      let view = item.view
      if view?.reasoning ?? true { add(TranscriptAssistant.reasoningText(item.message)) }
      if view?.prose ?? true { add(contentText(item.message["content"])) }
      add(item.text)
      add(item.name)
      add(item.event?.text)
      for call in item.visibleCalls {
        add(call.tool)
        add(call.arguments)
        if let id = call.callID, let result = item.results[id] {
          add(contentText(result["content"]))
        }
      }
      return parts.joined(separator: "\n")
    }

    static func contentText(_ value: JSON) -> String? {
      switch value {
      case .string(let text): return text
      case .array(let parts):
        let text = parts.compactMap { $0["text"].string ?? $0["m_content"].string }
          .joined(separator: "\n")
        return text.isEmpty ? nil : text
      default: return nil
      }
    }

    static func label(_ item: TranscriptItem) -> String {
      switch item.kind {
      case .user: return "You"
      case .assistant:
        if item.view?.prose != true, let call = item.visibleCalls.first {
          return "Tool · \(call.tool)"
        }
        return "Assistant"
      case .event:
        if let subkind = item.event?.subkind, !subkind.isEmpty {
          return words(subkind.replacingOccurrences(of: "_", with: " "))
        }
        return "Event"
      default: return words(item.kind.rawValue)
      }
    }

    /// `contextFiles` → `Context files`.
    static func words(_ raw: String) -> String {
      var out = ""
      for ch in raw {
        if ch.isUppercase { out += " " + ch.lowercased() } else { out.append(ch) }
      }
      return out.prefix(1).uppercased() + out.dropFirst()
    }

    /// One-line excerpt around `range`, with ellipses where text was cut.
    static func snippet(_ text: String, around range: Range<String.Index>, radius: Int = 60)
      -> String
    {
      let start =
        text.index(range.lowerBound, offsetBy: -radius, limitedBy: text.startIndex)
        ?? text.startIndex
      let end =
        text.index(range.upperBound, offsetBy: radius * 2, limitedBy: text.endIndex)
        ?? text.endIndex
      let body = text[start..<end].split(whereSeparator: \.isWhitespace).joined(separator: " ")
      return (start > text.startIndex ? "…" : "") + body + (end < text.endIndex ? "…" : "")
    }
  }

  /// A single query in one Find sheet. Only the last row changes on streamed prose.
  actor TranscriptSearch {
    struct Input {
      struct Revision: Equatable {
        let source: ObjectIdentifier
        let generation: Int
      }
      let revision: Revision
      let snapshot: TranscriptSnapshot

      init(projector: TranscriptProjector, messages: [JSON]) {
        snapshot = projector.snapshot(for: messages)
        revision = Revision(source: ObjectIdentifier(projector), generation: projector.fullProjectionCount)
      }
    }

    private let query: String
    private var revision: Input.Revision?
    private var scanned: ConversationFind.Scan
    private(set) var historyScans = 0

    init(query: String) {
      self.query = query
      scanned = ConversationFind.Scan(query)
    }

    func matches(in input: Input) -> [ConversationFind.Match]? {
      guard !Task.isCancelled else { return nil }
      let snapshot = input.snapshot
      if revision != input.revision {
        var next = ConversationFind.Scan(query)
        for row in snapshot.history {
          guard !Task.isCancelled else { return nil }
          next.append(row)
        }
        guard !Task.isCancelled else { return nil }
        revision = input.revision
        scanned = next
        historyScans += 1
      }
      var current = scanned
      if let last = snapshot.last { current.append(last) }
      return Task.isCancelled ? nil : current.hits
    }
  }
#endif
