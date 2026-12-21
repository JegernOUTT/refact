import Foundation

/// A chat model from the `catalog.caps` projection, validated like web `readModel` (services/refact/caps.ts).
struct ComposerModelInfo: Identifiable, Equatable, Sendable {
  let id: String
  let displayName: String?
  let contextWindow: Int
  let enabled: Bool
  let multimodal: Bool
  let reasoningEfforts: [String]
  let thinkingBudget: Bool
  let adaptiveThinking: Bool
  var pricing: String?

  var supportsReasoning: Bool { !reasoningEfforts.isEmpty || thinkingBudget || adaptiveThinking }
  var provider: String { ComposerCatalog.provider(id) }
}

struct ComposerCaps: Equatable, Sendable {
  let version: Double
  let defaultModel: String
  let models: [String: ComposerModelInfo]
  var roles: [String: String] = [:]
  /// Matches web `enabledChatModels`: enabled and not a legacy Refact model.
  var selectable: [ComposerModelInfo] {
    models.values.filter { $0.enabled && !ComposerCatalog.isLegacyRefact($0.id) }
  }
}

struct ComposerModelGroup: Identifiable, Equatable, Sendable {
  let id: String
  let title: String
  let models: [ComposerModelInfo]
}

enum ComposerCatalog {
  /// Web `readMetadataSection`: full `{schema_version:1, sections:{…}}` or a `{section, value}` update.
  static func section(_ payload: JSON, named name: String) -> JSON? {
    guard payload["schema_version"].int == 1 else { return nil }
    if case .object(let sections) = payload["sections"] { return sections[name] }
    return payload["section"].string == name ? payload["value"] : nil
  }

  static func caps(_ value: JSON) -> ComposerCaps? {
    let metadata = value["metadata"]
    guard let version = value["caps_version"].double, version.isFinite,
      let defaultModel = value["chat_default_model"].string,
      ["chat_model_2", "task_planner_agent_model", "chat_thinking_model", "chat_light_model",
        "chat_buddy_model"].allSatisfy({ value[$0].string != nil }),
      value["chat_memory_model"] == .null || value["chat_memory_model"].string != nil,
      case .object = metadata, case .array(let features) = metadata["features"],
      features.allSatisfy({ $0.string != nil }),
      case .object(let raw) = value["chat_models"]
    else { return nil }
    var models = [String: ComposerModelInfo]()
    for (id, entry) in raw {
      guard let model = model(id, entry) else { return nil }
      models[id] = model
    }
    let roles = ["chat_thinking_model", "chat_light_model", "chat_buddy_model", "task_planner_agent_model", "chat_model_2"]
    return ComposerCaps(version: version, defaultModel: defaultModel, models: models,
      roles: value.object.filter { roles.contains($0.key) }.compactMapValues(\.string))
  }

  static func pricing(_ value: JSON) -> String? {
    guard let input = value["prompt"].double, let output = value["generated"].double,
      input.isFinite, output.isFinite, input >= 0, output >= 0 else { return nil }
    func price(_ cost: Double) -> String {
      String(format: cost < 0.01 ? "$%.3f" : "$%.2f", locale: Locale(identifier: "en_US_POSIX"), cost)
    }
    return "\(price(input)) / \(price(output)) per 1M"
  }

  static func model(_ id: String, _ value: JSON) -> ComposerModelInfo? {
    guard case .object = value, value["id"].string == id, value["type"].string == "chat",
      value["name"].string != nil, let context = value["n_ctx"].int,
      context >= 0, let enabled = value["enabled"].bool,
      value["supports_tools"].bool != nil, let multimodal = value["supports_multimodality"].bool,
      value["supports_clicks"].bool != nil, value["supports_agent"].bool != nil
    else { return nil }
    let efforts = value["reasoning_effort_options"]
    let options: [String] =
      efforts.array.allSatisfy({ $0.string != nil }) ? efforts.array.compactMap(\.string) : []
    return ComposerModelInfo(
      id: id,
      displayName: value["display_name"].string,
      contextWindow: context,
      enabled: enabled,
      multimodal: value["supports_vision"].bool ?? multimodal,
      reasoningEfforts: options,
      thinkingBudget: value["supports_thinking_budget"].bool == true,
      adaptiveThinking: value["supports_adaptive_thinking_budget"].bool == true,
      pricing: pricing(value["pricing"]))
  }

  static func isLegacyRefact(_ id: String) -> Bool {
    let name = id.trimmingCharacters(in: .whitespaces)
    return name == "refact" || name.hasPrefix("refact/") || name.contains("/refact/")
  }

  /// Web `extractProvider` (utils/modelProviders.ts).
  static func provider(_ id: String) -> String {
    let name = id.lowercased()
    let table: [(String, [String])] = [
      ("openai", ["gpt", "o1", "o3"]), ("anthropic", ["claude"]), ("google", ["gemini", "palm"]),
      ("x.ai", ["grok"]), ("meta", ["llama"]), ("mistral", ["mistral", "mixtral"]),
      ("alibaba", ["qwen"]), ("deepseek", ["deepseek"]),
    ]
    return table.first { $0.1.contains(where: name.contains) }?.0 ?? "other"
  }

  static func providerTitle(_ provider: String) -> String {
    let names = [
      "openai": "OpenAI", "anthropic": "Anthropic", "google": "Google", "x.ai": "xAI",
      "meta": "Meta", "mistral": "Mistral AI", "alibaba": "Alibaba", "deepseek": "DeepSeek",
      "other": "Other",
    ]
    return names[provider] ?? provider
  }

  /// Web `groupModelsByProvider`: provider priority, then the default model first, then by name.
  static func groups(_ caps: ComposerCaps) -> [ComposerModelGroup] {
    let priority = ["openai": 1, "anthropic": 2, "google": 3, "x.ai": 4, "meta": 5, "mistral": 6]
    let grouped = Dictionary(grouping: caps.selectable, by: \.provider)
    return grouped.map { provider, models in
      ComposerModelGroup(
        id: provider, title: providerTitle(provider),
        models: models.sorted {
          if ($0.id == caps.defaultModel) != ($1.id == caps.defaultModel) {
            return $0.id == caps.defaultModel
          }
          return $0.id.localizedStandardCompare($1.id) == .orderedAscending
        })
    }.sorted {
      let (a, b) = (priority[$0.id] ?? 999, priority[$1.id] ?? 999)
      return a != b ? a < b : $0.title.localizedStandardCompare($1.title) == .orderedAscending
    }
  }
}

enum ComposerFormat {
  /// Web `formatTokens` in ChatSettingsDropdown.
  static func tokens(_ count: Int) -> String {
    if count >= 1_000_000 {
      return count % 1_000_000 == 0
        ? "\(count / 1_000_000)M" : String(format: "%.1fM", Double(count) / 1_000_000)
    }
    return "\(Int((Double(count) / 1000).rounded()))K"
  }

  /// Effort labels as in ChatSettingsDropdown: chat-only levels are capitalised, others stay as sent.
  static func effort(_ level: String) -> String {
    ComposerSettings.isChatOnlyEffort(level) ? level.prefix(1).uppercased() + level.dropFirst() : level
  }

  static func shortModel(_ id: String) -> String {
    guard let slash = id.lastIndex(of: "/"), slash > id.startIndex else { return id }
    return String(id[id.index(after: slash)...])
  }
}
