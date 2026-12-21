import Foundation

/// Block structure of a Markdown file for the native preview, built from Foundation's
/// CommonMark parser (`AttributedString(markdown:)` with full syntax). Links other than
/// http(s)/mailto are removed and images render as their alt text; nothing is fetched.
struct FilesMarkdownBlock: Identifiable, Equatable {
  enum Kind: Equatable {
    case paragraph
    case heading(Int)
    case code(language: String?)
    case listItem(marker: String, depth: Int)
    case quote
    case rule
    case table(rows: [[AttributedString]], header: Bool)
  }

  var id: Int
  var kind: Kind
  var content: AttributedString
}

enum FilesMarkdown {
  /// Larger Markdown files open as source.
  static let maxPreviewBytes = 1024 * 1024
  static let allowedLinkSchemes: Set<String> = ["http", "https", "mailto"]

  static func blocks(_ text: String) -> [FilesMarkdownBlock] {
    let options = AttributedString.MarkdownParsingOptions(
      allowsExtendedAttributes: false, interpretedSyntax: .full,
      failurePolicy: .returnPartiallyParsedIfPossible)
    guard var parsed = try? AttributedString(markdown: text, options: options) else {
      return [FilesMarkdownBlock(id: 0, kind: .paragraph, content: AttributedString(text))]
    }
    sanitize(&parsed)

    var blocks: [FilesMarkdownBlock] = []
    var currentIntent: PresentationIntent?
    var current = AttributedString()
    var tableID: Int?
    var tableRows: [Int: [Int: AttributedString]] = [:]
    var tableHeader = false

    func flushTable() {
      guard tableID != nil else { return }
      let rows = tableRows.keys.sorted().map { row in
        let cells = tableRows[row] ?? [:]
        let count = (cells.keys.max() ?? -1) + 1
        return (0..<count).map { cells[$0] ?? AttributedString() }
      }
      blocks.append(
        FilesMarkdownBlock(
          id: blocks.count, kind: .table(rows: rows, header: tableHeader), content: AttributedString()))
      tableID = nil
      tableRows = [:]
      tableHeader = false
    }

    func flush() {
      guard let intent = currentIntent else { return }
      let kind = Self.kind(for: intent)
      var content = current
      if case .code = kind {
        while content.characters.last == "\n" || content.characters.last == "\r\n" {
          content.removeSubrange(content.characters.index(before: content.endIndex)..<content.endIndex)
        }
      }
      blocks.append(FilesMarkdownBlock(id: blocks.count, kind: kind, content: content))
      current = AttributedString()
    }

    for run in parsed.runs {
      let intent = run.presentationIntent
      let slice = AttributedString(parsed[run.range])
      if let intent, let table = intent.components.first(where: Self.isTable) {
        if currentIntent != nil { flush(); currentIntent = nil }
        if tableID != table.identity { flushTable(); tableID = table.identity }
        var row = 0
        var column = 0
        for component in intent.components {
          switch component.kind {
          case .tableHeaderRow:
            row = 0
            tableHeader = true
          case .tableRow(let index): row = index
          case .tableCell(let index): column = index
          default: break
          }
        }
        tableRows[row, default: [:]][column, default: AttributedString()].append(slice)
        continue
      }
      flushTable()
      if intent != currentIntent {
        flush()
        currentIntent = intent
      }
      current.append(slice)
    }
    flush()
    flushTable()
    return blocks
  }

  private static func isTable(_ component: PresentationIntent.IntentType) -> Bool {
    if case .table = component.kind { return true }
    return false
  }

  static func kind(for intent: PresentationIntent) -> FilesMarkdownBlock.Kind {
    var depth = 0
    var ordinal: Int?
    var quote = false
    for component in intent.components {
      switch component.kind {
      case .orderedList, .unorderedList:
        depth += 1
      case .listItem(let value):
        if ordinal == nil { ordinal = value }
      case .blockQuote:
        quote = true
      default:
        break
      }
    }
    for component in intent.components {
      switch component.kind {
      case .header(let level): return .heading(level)
      case .codeBlock(let language): return .code(language: language)
      case .thematicBreak: return .rule
      default: continue
      }
    }
    if let ordinal {
      let innermostOrdered = intent.components.first { component in
        switch component.kind {
        case .orderedList, .unorderedList: return true
        default: return false
        }
      }
      if case .orderedList = innermostOrdered?.kind {
        return .listItem(marker: "\(ordinal).", depth: max(depth - 1, 0))
      }
      return .listItem(marker: "•", depth: max(depth - 1, 0))
    }
    return quote ? .quote : .paragraph
  }

  static func sanitize(_ text: inout AttributedString) {
    for run in text.runs {
      if let link = run.link {
        let scheme = link.scheme?.lowercased() ?? ""
        if !allowedLinkSchemes.contains(scheme) { text[run.range].link = nil }
      }
      if run.imageURL != nil { text[run.range].imageURL = nil }
    }
  }
}
