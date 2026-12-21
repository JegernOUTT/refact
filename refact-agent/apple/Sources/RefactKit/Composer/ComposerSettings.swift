import Foundation

/// Effective chat settings as the web composer derives them from the thread
/// (features/Chat/Thread/selectors.ts) plus the ordinary patches it stages for
/// `set_params_versioned` (app/middleware.ts, Thread/types.ts `chatModelPatch`).
struct ComposerSettings: Equatable, Sendable {
  let model: String
  let boost: Bool?
  let effort: String?
  let thinkingBudget: Int?
  let contextCap: Int?
  let ordinaryRoot: Bool
  let started: Bool

  static let efforts: Set<String> = [
    "none", "minimal", "low", "medium", "high", "xhigh", "max", "persistent", "ultra",
  ]
  static let budgetRange = 1024...32768
  static let defaultBudget = 16384

  /// Web versionedSettings.ts `ORDINARY_FIELDS`: the only keys `set_params_versioned` may carry.
  static let ordinaryFields: Set<String> = [
    "model", "tool_use", "parallel_tool_calls", "context_tokens_cap", "auto_compression_cap",
    "include_project_info", "auto_enrichment_enabled", "auto_compact_enabled", "boost_reasoning",
    "reasoning_effort", "thinking_budget", "temperature", "frequency_penalty", "max_tokens",
  ]

  /// True for a non-empty patch of ordinary fields only; approval flags never pass.
  static func isOrdinary(_ patch: JSON) -> Bool {
    guard case .object(let fields) = patch, !fields.isEmpty else { return false }
    return fields.keys.allSatisfy(ordinaryFields.contains)
  }

  static func isChatOnlyEffort(_ level: String?) -> Bool { level == "persistent" || level == "ultra" }

  init(thread: JSON, caps: ComposerCaps?, started: Bool) {
    let selected = thread["model"].string?.trimmingCharacters(in: .whitespaces) ?? ""
    model = selected.isEmpty ? caps?.defaultModel ?? "" : selected
    let baseline = thread["generation_baseline"]
    let pinned = baseline["model"].string == thread["model"].string ? baseline : .null
    boost = thread["boost_reasoning"].bool ?? pinned["boost_reasoning"].bool
    let inherited = boost == false ? nil : pinned["reasoning_effort"].string
    effort =
      thread["reasoning_effort"].string
      ?? inherited.flatMap { Self.efforts.contains($0) && !Self.isChatOnlyEffort($0) ? $0 : nil }
    thinkingBudget = thread["thinking_budget"].int
    contextCap = thread["context_tokens_cap"].int
    let id = thread["id"].string
    ordinaryRoot =
      thread != .null && thread["is_task_chat"].bool != true
      && thread["task_meta"] == .null && thread["buddy_meta"] == .null
      && thread["parent_id"] == .null && thread["link_type"] == .null
      && (thread["root_chat_id"] == .null || thread["root_chat_id"].string == id)
    self.started = started
  }

  /// Effort levels offered for the model; chat-only levels only in ordinary root chats.
  func effortOptions(_ info: ComposerModelInfo?) -> [String] {
    (info?.reasoningEfforts ?? []).filter { ordinaryRoot || !Self.isChatOnlyEffort($0) }
  }

  func reasoningEnabled(_ info: ComposerModelInfo?) -> Bool {
    let options = effortOptions(info)
    let chatOnly = Self.isChatOnlyEffort(effort) && options.contains(effort ?? "")
    return boost == true || chatOnly || (effort == "max" && options.contains("max"))
  }

  /// The effort shown as selected; the web segmented control treats an unset effort as medium.
  var displayedEffort: String { effort ?? "medium" }

  func modelPatch(_ id: String) -> JSON {
    var patch: [String: JSON] = ["model": .string(id)]
    if id != model && Self.isChatOnlyEffort(effort) { patch["reasoning_effort"] = .null }
    return .object(patch)
  }

  /// The web toggle stages boost and clears temperature on enable; on disable it
  /// also clears effort and thinking budget so the backend stops reasoning.
  func reasoningPatch(_ enabled: Bool) -> JSON {
    enabled
      ? .object(["boost_reasoning": .bool(true), "temperature": .null])
      : .object(["boost_reasoning": .bool(false), "reasoning_effort": .null, "thinking_budget": .null])
  }

  func effortPatch(_ level: String) -> JSON {
    .object(["reasoning_effort": .string(level), "temperature": .null])
  }

  func budgetPatch(_ tokens: Int) -> JSON {
    let value = min(max(tokens, Self.budgetRange.lowerBound), Self.budgetRange.upperBound)
    return .object(["thinking_budget": .number(Double(value)), "temperature": .null])
  }
}
