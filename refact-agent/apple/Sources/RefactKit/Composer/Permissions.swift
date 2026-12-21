import Foundation

/// Per-chat approval preferences (web ChatInputTopControls `editApproval` / `dangerousApproval`).
/// Both flags are validated settings: the web stages them with `stageValidatedSettings` and
/// sends `set_params` (chatCommands.ts `applyValidatedChatSettings`), never `set_params_versioned`.
struct ComposerPermissions: Equatable, Sendable {
  enum Availability: Equatable, Sendable { case available, draft, hidden }

  enum Change: Equatable, Sendable {
    case editing(Bool)
    case dangerous(Bool)

    var field: String {
      switch self {
      case .editing: return ComposerPermissions.editingField
      case .dangerous: return ComposerPermissions.dangerousField
      }
    }
    var value: Bool {
      switch self {
      case .editing(let on), .dangerous(let on): return on
      }
    }
    /// Turning on dangerous-command auto-approval needs an explicit confirmation.
    var needsConfirmation: Bool { self == .dangerous(true) }
    var patch: JSON { .object([field: .bool(value)]) }
  }

  static let editingField = "auto_approve_editing_tools"
  static let dangerousField = "auto_approve_dangerous_commands"
  static let fields: Set<String> = [editingField, dangerousField]
  static let draftHint = "Approval preferences are available after the chat has started."
  static let dangerousWarning =
    "Commands the engine marks as dangerous will run without asking, in this chat and agents it starts. "
    + "Protected changes and script engine changes still need your approval."

  let editing: Bool
  let dangerous: Bool
  let availability: Availability

  /// Hidden for Buddy and unloaded chats; a chat without a settings revision is still a draft.
  init(thread: JSON, revision: String?) {
    editing = thread[Self.editingField].bool ?? false
    dangerous = thread[Self.dangerousField].bool ?? false
    if thread == .null || thread["buddy_meta"] != .null {
      availability = .hidden
    } else if (revision ?? "").trimmingCharacters(in: .whitespaces).isEmpty {
      availability = .draft
    } else {
      availability = .available
    }
  }

  func value(_ change: Change) -> Bool {
    switch change {
    case .editing: return editing
    case .dangerous: return dangerous
    }
  }

  /// The change to send, or nil when it is not allowed now or changes nothing.
  func admit(_ change: Change) -> Change? {
    availability == .available && value(change) != change.value ? change : nil
  }
}

// MARK: Python approval requests (web services/refact/types.ts `normalizePythonApprovalRequest`)

enum PythonDecision: String, CaseIterable, Sendable {
  case allowOnce = "allow_once"
  case allowForRun = "allow_for_run"
  case allowForChat = "allow_for_chat"
  case deny
  case stop

  var allows: Bool { self == .allowOnce || self == .allowForRun || self == .allowForChat }

  var progress: String {
    switch self {
    case .allowOnce, .allowForRun, .allowForChat: return "Allowing…"
    case .deny: return "Denying…"
    case .stop: return "Stopping script…"
    }
  }
}

struct ComposerEngineItem: Equatable, Sendable {
  let label: String
  /// nil: the key was absent ("not set" / "removed"), not JSON null.
  let old: JSON?
  let new: JSON?
  let truncated: Bool
}

struct ComposerEngineRequest: Equatable, Sendable {
  enum Class: String, Sendable {
    case change, risky, destructive
    var label: String {
      switch self {
      case .change: return "Change"
      case .risky: return "Risky change"
      case .destructive: return "Destructive change"
      }
    }
  }

  static let unnamedItem = "(unnamed)"
  static let unreadableWarning =
    "The details of this engine change could not be read. Deny it unless you know what the script is changing."

  let function: String
  let engineClass: Class
  let title: String
  let items: [ComposerEngineItem]
  let scope: String?
  let warning: String?
  let itemsDropped: Int

  let complete: Bool
  var careful: Bool { engineClass != .change || !complete }

  /// Web `engineWarning`: destructive always says it cannot be undone.
  var shownWarning: String? {
    let text = warning?.trimmingCharacters(in: .whitespacesAndNewlines)
    switch engineClass {
    case .change: return nil
    case .destructive:
      guard let text, !text.isEmpty else { return "This cannot be undone." }
      return Self.statesUndo(text) ? text : "\(text) This cannot be undone."
    case .risky:
      guard let text, !text.isEmpty else { return "This change weakens a safety boundary." }
      return text
    }
  }

  static func statesUndo(_ text: String) -> Bool {
    let pattern =
      #"\b(cannot|can't|can not) be (undone|reversed|recovered)\b|(?<!\bnot\s)\birreversibl[ey]\b"#
    return text.range(of: pattern, options: [.regularExpression, .caseInsensitive]) != nil
  }

  init?(_ value: JSON) {
    guard case .object(let fields) = value, let function = fields["function"]?.string,
      let title = fields["title"]?.string
    else { return nil }
    self.function = function
    self.title = title
    engineClass = fields["class"]?.string.flatMap(Class.init(rawValue:)) ?? .risky
    let rawItems = fields["items"]
    items = (rawItems?.array ?? []).map { item in
      guard case .object(let entry) = item else {
        return ComposerEngineItem(label: Self.unnamedItem, old: nil, new: item, truncated: false)
      }
      let label = entry["label"]?.string.flatMap { $0.trimmingCharacters(in: .whitespaces).isEmpty ? nil : $0 }
      return ComposerEngineItem(
        label: label ?? Self.unnamedItem, old: entry["old"], new: entry["new"],
        truncated: entry["truncated"]?.bool == true)
    }
    let reported = fields["items_dropped"].map { ChatWire.count($0) ?? 1 } ?? 0
    itemsDropped = max(reported, rawItems != nil && ChatWire.array(rawItems) == nil ? 1 : 0)
    complete = itemsDropped == 0 && !items.isEmpty && fields["incomplete"] == nil
      && fields["class"]?.string == engineClass.rawValue
      && !function.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
      && !title.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
      && ["warning", "scope"].allSatisfy { fields[$0] == nil || fields[$0]?.string != nil }
      && items.allSatisfy { $0.label != Self.unnamedItem && !$0.truncated && ($0.old != nil || $0.new != nil) }
      && (rawItems?.array ?? []).allSatisfy { $0.object["truncated"] == nil || $0["truncated"] == .bool(false) }
    scope = fields["scope"]?.string.flatMap { $0.trimmingCharacters(in: .whitespaces).isEmpty ? nil : $0 }
    warning = fields["warning"]?.string.flatMap { $0.trimmingCharacters(in: .whitespaces).isEmpty ? nil : $0 }
  }

  init(fallbackFor tool: String) {
    function = tool.hasPrefix(PythonApprovalPreview.enginePrefix)
      ? String(tool.dropFirst(PythonApprovalPreview.enginePrefix.count)) : tool
    engineClass = .risky
    title = "change the engine"
    items = []
    scope = nil
    warning = Self.unreadableWarning
    itemsDropped = 0
    complete = false
  }
}

/// Display helpers mirroring web PythonApprovalBar / pythonDisplay.ts.
enum PythonApprovalPreview {
  static let enginePrefix = "engine."
  static let runPermitHint =
    "This run: every file edit this script makes, until it ends. This chat: edits by any script in this chat."
  static let protectedHint = "Protected file: this change needs your approval every time."
  static let editPairs: [(String, String)] = [
    ("old_str", "replacement"), ("old_str", "new_str"), ("old_string", "new_string"),
    ("old_text", "new_text"), ("search", "replace"),
  ]
  static func containsCut(_ value: JSON) -> Bool {
    switch value {
    case .string(let string): return isCut(string)
    case .array(let elements): return elements.contains(where: containsCut)
    case .object(let fields): return fields.contains { isCut($0.key) || containsCut($0.value) }
    default: return false
    }
  }
  static let inlineLimit = 80

  static func isEngineTool(_ tool: String) -> Bool {
    tool.hasPrefix(enginePrefix) && tool.count > enginePrefix.count
  }

  static func args(_ preview: String) -> [String: JSON]? {
    let trimmed = preview.trimmingCharacters(in: .whitespacesAndNewlines)
    guard trimmed.hasPrefix("{"), let value = try? JSONDecoder().decode(JSON.self, from: Data(trimmed.utf8)),
      case .object(let fields) = value
    else { return nil }
    return fields
  }

  static func isCut(_ value: String) -> Bool {
    value.range(of: #"… \(\+\d+ chars\)$"#, options: .regularExpression) != nil || value.hasSuffix("…")
  }

  static func editPair(_ args: [String: JSON]?) -> (before: String, after: String, beforeKey: String, afterKey: String)? {
    guard let args else { return nil }
    for (beforeKey, afterKey) in editPairs {
      guard let before = args[beforeKey]?.string, let after = args[afterKey]?.string else { continue }
      if isCut(before) || isCut(after) { return nil }
      return (before, after, beforeKey, afterKey)
    }
    return nil
  }

  static func command(_ command: String?, tool: String, args: [String: JSON]?) -> String? {
    if let command, !command.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty, command != tool {
      return command
    }
    guard let value = args?["command"]?.string, !value.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    else { return nil }
    return value
  }

  static func text(_ value: JSON) -> String {
    switch value {
    case .string(let text): return text
    case .null: return "null"
    case .bool(let flag): return flag ? "true" : "false"
    case .number(let number):
      return number.rounded() == number && abs(number) < 1e15 ? String(Int(number)) : String(number)
    case .array, .object: return encoded(value, pretty: true)
    }
  }

  static func encoded(_ value: JSON, pretty: Bool) -> String {
    let encoder = JSONEncoder()
    encoder.outputFormatting = pretty ? [.sortedKeys, .prettyPrinted, .withoutEscapingSlashes] : [.sortedKeys, .withoutEscapingSlashes]
    return (try? encoder.encode(value)).flatMap { String(data: $0, encoding: .utf8) } ?? ""
  }

  enum Value: Equatable { case absent(String), inline(String), block(String) }

  /// Web `engineValueView`.
  static func engineValue(_ value: JSON?, old: Bool) -> Value {
    guard let value else { return .absent(old ? "not set" : "removed") }
    switch value {
    case .string(let text):
      return text.contains("\n") || text.count > inlineLimit ? .block(text) : .inline(encoded(value, pretty: false))
    case .null, .bool, .number: return .inline(Self.text(value))
    case .array, .object:
      let compact = encoded(value, pretty: false)
      return compact.count <= inlineLimit ? .inline(compact) : .block(encoded(value, pretty: true))
    }
  }
}
