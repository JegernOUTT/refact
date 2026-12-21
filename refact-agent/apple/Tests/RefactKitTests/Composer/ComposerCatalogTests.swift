import Foundation
import Testing

@testable import RefactKit

enum ComposerFixtures {
  static func model(
    _ id: String, context: Double = 200_000, enabled: Bool = true, multimodal: Bool = false,
    efforts: [String]? = nil, budget: Bool = false
  ) -> JSON {
    var fields: [String: JSON] = [
      "id": .string(id), "type": .string("chat"), "name": .string(id), "n_ctx": .number(context),
      "enabled": .bool(enabled), "supports_tools": .bool(true),
      "supports_multimodality": .bool(multimodal), "supports_clicks": .bool(false),
      "supports_agent": .bool(true), "supports_thinking_budget": .bool(budget),
    ]
    if let efforts { fields["reasoning_effort_options"] = .array(efforts.map(JSON.string)) }
    return .object(fields)
  }

  static func caps(_ models: [String: JSON], default model: String) -> JSON {
    .object([
      "caps_version": .number(3), "chat_default_model": .string(model),
      "chat_model_2": .string(""), "task_planner_agent_model": .string(""),
      "chat_thinking_model": .string(""), "chat_light_model": .string(""),
      "chat_buddy_model": .string(""), "metadata": .object(["features": .array([])]),
      "chat_models": .object(models),
    ])
  }

  static let standardCaps = caps(
    [
      "anthropic/claude-test": model("anthropic/claude-test", efforts: ["low", "medium", "high", "persistent"]),
      "openai/gpt-test": model("openai/gpt-test", context: 128_000, multimodal: true),
      "openai/gpt-budget": model("openai/gpt-budget", budget: true),
      "refact/legacy": model("refact/legacy"),
      "other/off": model("other/off", enabled: false),
    ], default: "openai/gpt-test")
}

@Suite struct ComposerCatalogTests {
  @Test func readsFullAndSectionUpdates() {
    let value = JSON.object(["x": .number(1)])
    let full = JSON.object(["schema_version": .number(1), "sections": .object(["caps": value])])
    let update = JSON.object(["schema_version": .number(1), "section": .string("caps"), "value": value])
    #expect(ComposerCatalog.section(full, named: "caps") == value)
    #expect(ComposerCatalog.section(full, named: "tools") == nil)
    #expect(ComposerCatalog.section(update, named: "caps") == value)
    #expect(ComposerCatalog.section(update, named: "tools") == nil)
    #expect(ComposerCatalog.section(.object(["sections": .object(["caps": value])]), named: "caps") == nil)
  }

  @Test func parsesCapsAndFiltersSelectableModels() throws {
    let caps = try #require(ComposerCatalog.caps(ComposerFixtures.standardCaps))
    #expect(caps.defaultModel == "openai/gpt-test")
    #expect(caps.models.count == 5)
    #expect(Set(caps.selectable.map(\.id)) == ["anthropic/claude-test", "openai/gpt-test", "openai/gpt-budget"])
    let claude = try #require(caps.models["anthropic/claude-test"])
    #expect(claude.supportsReasoning && claude.reasoningEfforts.count == 4)
    #expect(caps.models["openai/gpt-test"]?.multimodal == true)
    #expect(caps.models["openai/gpt-test"]?.supportsReasoning == false)
    #expect(caps.models["openai/gpt-budget"]?.supportsReasoning == true)
  }

  @Test func rejectsWholeSnapshotWhenAnyModelIsMalformed() {
    var models = ComposerFixtures.standardCaps["chat_models"].object
    models["broken"] = .object(["id": .string("broken"), "type": .string("chat")])
    #expect(ComposerCatalog.caps(ComposerFixtures.caps(models, default: "openai/gpt-test")) == nil)
    var mismatched = ComposerFixtures.standardCaps["chat_models"].object
    mismatched["alias"] = ComposerFixtures.model("other-id")
    #expect(ComposerCatalog.caps(ComposerFixtures.caps(mismatched, default: "alias")) == nil)
    #expect(ComposerCatalog.caps(.object(["caps_version": .number(1)])) == nil)
  }

  @Test func groupsByProviderPriorityWithDefaultFirst() throws {
    let caps = try #require(ComposerCatalog.caps(ComposerFixtures.standardCaps))
    let groups = ComposerCatalog.groups(caps)
    #expect(groups.map(\.id) == ["openai", "anthropic"])
    #expect(groups.first?.models.map(\.id) == ["openai/gpt-test", "openai/gpt-budget"])
    #expect(groups.first?.title == "OpenAI")
  }

  @Test func providerAndFormatting() {
    #expect(ComposerCatalog.provider("Claude-Opus") == "anthropic")
    #expect(ComposerCatalog.provider("x/qwen3") == "alibaba")
    #expect(ComposerCatalog.provider("custom/model") == "other")
    #expect(ComposerCatalog.isLegacyRefact("refact") && ComposerCatalog.isLegacyRefact("a/refact/b"))
    #expect(!ComposerCatalog.isLegacyRefact("refactor-model"))
    #expect(ComposerFormat.tokens(200_000) == "200K")
    #expect(ComposerFormat.tokens(1_000_000) == "1M")
    #expect(ComposerFormat.tokens(1_500_000) == "1.5M")
    #expect(ComposerFormat.tokens(1_500) == "2K")
    #expect(ComposerFormat.shortModel("openai/gpt-test") == "gpt-test")
    #expect(ComposerFormat.effort("ultra") == "Ultra")
    #expect(ComposerFormat.effort("high") == "high")
  }
}
