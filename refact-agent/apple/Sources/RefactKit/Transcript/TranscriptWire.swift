import Foundation

// TranscriptWire helpers for engine chat rows. The engine serializes `extra` flattened into the
// row (refact-core ChatMessage `#[serde(flatten)] extra`); web-normalized rows nest it
// under `extra`. Every reader here accepts both, matching the web `message.extra?.x ?? message.x`.

extension JSON {
  /// A row field that may live at the top level or under `extra`.
  func txWire(_ key: String) -> JSON {
    let nested = self["extra"][key]
    return nested == .null ? self[key] : nested
  }

  /// Trimmed, non-empty string.
  var txNonBlank: String? {
    guard let text = string else { return nil }
    let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
    return trimmed.isEmpty ? nil : trimmed
  }

  var txIsObject: Bool {
    if case .object = self { return true }
    return false
  }

  /// True for a non-null value that carries data: a non-blank string, a non-empty
  /// array or object, or any number or bool.
  var txHasPayload: Bool {
    switch self {
    case .null: return false
    case .string(let text): return !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    case .array(let items): return !items.isEmpty
    case .object(let fields): return !fields.isEmpty
    case .bool, .number: return true
    }
  }

  /// A JSON safe integer stamp, as the web `Number.isSafeInteger` checks.
  var txSafeInt: Int? {
    guard let value = double, value.isFinite, value == value.rounded(),
      abs(value) <= 9_007_199_254_740_991
    else { return nil }
    return Int(exactly: value)
  }
}

enum TranscriptWire {
  /// Message text: a string, or the joined text parts of a multimodal list.
  static func text(_ content: JSON) -> String {
    if let text = content.string { return text }
    var parts: [String] = []
    for part in content.array {
      if part["type"].string == "text", let text = part["text"].string {
        parts.append(text)
      } else if part["m_type"].string == "text", let text = part["m_content"].string {
        parts.append(text)
      }
    }
    return parts.joined(separator: "\n\n")
  }

  /// The first text part, as web `extractUserMessageText` reads it.
  static func firstText(_ content: JSON) -> String {
    if let text = content.string { return text }
    for part in content.array {
      if part["type"].string == "text", let text = part["text"].string { return text }
      if part["m_type"].string == "text", let text = part["m_content"].string { return text }
    }
    return ""
  }

  static func isBlank(_ value: JSON) -> Bool {
    guard let text = value.string else { return true }
    return text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
  }

  /// Tool arguments as an object; malformed or non-object JSON reads as empty.
  static func parseArgs(_ raw: String) -> JSON {
    guard !raw.isEmpty, raw.utf8.first(where: { !" \n\r\t".utf8.contains($0) }) == UInt8(ascii: "{"),
      let parsed = try? JSONDecoder().decode(JSON.self, from: Data(raw.utf8)), parsed.txIsObject
    else { return .object([:]) }
    return parsed
  }

  /// Whitespace collapsed to single spaces and cut to `max` characters with an ellipsis,
  /// as web `clip`. Scans at most `max + 1` visible characters of very long text.
  static func clip(_ text: String, _ max: Int) -> String {
    var out = ""
    var count = 0
    var pendingSpace = false
    for character in text {
      if character.isWhitespace {
        pendingSpace = count > 0
        continue
      }
      if pendingSpace {
        out.append(" ")
        count += 1
        pendingSpace = false
      }
      out.append(character)
      count += 1
      if count > max { break }
    }
    if count <= max { return out }
    return String(out.prefix(Swift.max(0, max - 1))) + "…"
  }

  /// First non-empty line, clipped.
  static func firstLine(_ text: String, _ max: Int = 120) -> String {
    for line in text.split(whereSeparator: \.isNewline) {
      let trimmed = line.trimmingCharacters(in: .whitespaces)
      if !trimmed.isEmpty { return clip(trimmed, max) }
    }
    return ""
  }

  static func basename(_ path: String) -> String {
    let trimmed = path.hasSuffix("/") ? String(path.dropLast()) : path
    return trimmed.split(separator: "/").last.map(String.init) ?? path
  }

  /// Invisible bidi and zero-width characters shown as ⟨U+XXXX⟩, as web `visibleText`.
  static func visible(_ text: String) -> String {
    guard text.unicodeScalars.contains(where: isInvisible) else { return text }
    var out = ""
    for scalar in text.unicodeScalars {
      if isInvisible(scalar) {
        out += "⟨U+" + String(format: "%04X", scalar.value) + "⟩"
      } else {
        out.unicodeScalars.append(scalar)
      }
    }
    return out
  }

  private static func isInvisible(_ scalar: Unicode.Scalar) -> Bool {
    switch scalar.value {
    case 0x061C, 0x180E, 0x200B...0x200F, 0x202A...0x202E, 0x2060...0x2064, 0x2066...0x206F,
      0xFEFF:
      return true
    default:
      return false
    }
  }

  /// The first `lines` lines (at most `chars` UTF-16 units) of `text`, without splitting the
  /// whole string.
  static func head(_ text: String, lines: Int, chars: Int) -> (text: String, truncated: Bool, shownLines: Int) {
    var count = 0
    var end = text.startIndex
    var units = 0
    var index = text.startIndex
    while index < text.endIndex {
      let character = text[index]
      units += character.utf16.count
      if units > chars { break }
      index = text.index(after: index)
      end = index
      if character.isNewline {
        count += 1
        if count >= lines { break }
      }
    }
    if end == text.endIndex { return (text, false, count + 1) }
    var shown = String(text[..<end])
    while shown.last?.isNewline == true { shown.removeLast() }
    return (shown, true, max(1, count))
  }

  static func plural(_ count: Int, _ one: String, _ many: String) -> String {
    "\(count) \(count == 1 ? one : many)"
  }
}

/// Tool name normalization ported from gui/src/utils/toolNameAliases.ts.
enum TranscriptToolNames {
  private static let cc: [String: String] = [
    "patch_ln": "update_textdoc_by_lines", "patch_at": "update_textdoc_anchored",
    "patch_re": "update_textdoc_regex", "patch": "update_textdoc", "write": "create_textdoc",
    "undo": "undo_textdoc", "apply": "apply_patch", "add_workspace": "add_workspace_folder",
    "symbol_def": "search_symbol_definition", "regex_search": "search_pattern", "glob": "glob",
    "delegate": "subagent", "set_tasks": "tasks_set", "finish": "task_done",
    "ask": "ask_questions", "render_controls": "buddy_render_controls",
    "get_context": "buddy_get_internal_context", "open_setup_flow": "buddy_open_setup_flow",
    "launch_investigation": "buddy_launch_investigation", "create_issue": "buddy_create_issue",
    "create_draft": "buddy_create_draft", "get_logs": "buddy_get_logs",
    "open_view": "buddy_open_view", "say": "buddy_say", "merge_worktree": "worktree_merge",
    "ctx_probe": "compress_chat_probe", "ctx_apply": "compress_chat_apply",
    "save_knowledge": "create_knowledge", "hist_search": "search_trajectories",
    "hist_get": "get_trajectory_context", "load_skill": "activate_skill",
  ]
  private static let claude: [String: String] = [
    "task": "subagent", "bash": "shell", "glob": "glob", "grep": "search_pattern", "ls": "tree",
    "read": "cat", "write": "create_textdoc", "edit": "update_textdoc",
    "multi_edit": "update_textdoc_by_lines", "todoread": "tasks_set", "todo_read": "tasks_set",
    "todowrite": "tasks_set", "todo_write": "tasks_set", "notebookread": "cat",
    "notebook_read": "cat", "notebookedit": "update_textdoc", "notebook_edit": "update_textdoc",
    "webfetch": "web", "web_fetch": "web", "websearch": "web_search", "web_search": "web_search",
  ]
  private static let mcp: [String: String] = [
    "call": "mcp_call", "tool_search": "mcp_tool_search",
    "github_create_issue": "mcp_github_create_issue",
    "github_create_pull_request": "mcp_github_create_pull_request",
    "postgres_query": "mcp_postgres_query",
  ]

  static func snakeCase(_ name: String) -> String {
    let chars = Array(name.trimmingCharacters(in: .whitespacesAndNewlines))
    func alnum(_ c: Character) -> Bool { c.isASCII && (c.isLetter || c.isNumber) }
    func upper(_ c: Character) -> Bool { c.isASCII && c.isUppercase }
    func lowerOrDigit(_ c: Character) -> Bool { c.isASCII && (c.isLowercase || c.isNumber) }
    var out = ""
    for (index, char) in chars.enumerated() {
      guard alnum(char) else {
        if out.last != "_" { out.append("_") }
        continue
      }
      if upper(char), index > 0 {
        let previous = chars[index - 1]
        let nextLower = index + 1 < chars.count && chars[index + 1].isASCII
          && chars[index + 1].isLowercase
        if lowerOrDigit(previous) || (upper(previous) && nextLower), out.last != "_" {
          out.append("_")
        }
      }
      out.append(char)
    }
    while out.hasPrefix("_") { out.removeFirst() }
    while out.hasSuffix("_") { out.removeLast() }
    return out.lowercased()
  }

  static func normalize(_ name: String?) -> String {
    guard let name else { return "" }
    let normalized = snakeCase(name)
    if normalized.isEmpty { return name }
    if normalized.hasPrefix("t_") {
      let base = String(normalized.dropFirst(2))
      return cc[base] ?? base
    }
    return cc[normalized] ?? claude[normalized] ?? mcp[normalized] ?? normalized
  }

  /// "search_pattern" → "Search pattern", with acronyms kept, as web `humanizeToolName`.
  static func humanize(_ name: String) -> String {
    let acronyms = [
      "mcp": "MCP", "url": "URL", "sql": "SQL", "api": "API", "id": "ID", "pr": "PR", "ui": "UI",
      "js": "JS", "ide": "IDE",
    ]
    let words = name.split(whereSeparator: { $0 == "_" || $0 == "-" || $0.isWhitespace })
      .map(String.init).filter { $0.lowercased() != "unsafe" }
    guard !words.isEmpty else { return "Tool" }
    return words.enumerated().map { index, word in
      let lower = word.lowercased()
      if let acronym = acronyms[lower] { return acronym }
      return index == 0 ? lower.prefix(1).uppercased() + lower.dropFirst() : lower
    }.joined(separator: " ")
  }
}
