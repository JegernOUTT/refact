import Foundation
import Testing

@testable import RefactKit

@Suite struct ModelPickerTests {
  private let caps = ComposerCatalog.caps(ComposerFixtures.standardCaps)!

  private func ids(_ sections: [ModelPickerSection]) -> [[String]] {
    sections.map { $0.rows.map(\.id) }
  }

  private func row(_ id: String, current: String = "openai/gpt-test", query: String = "") -> ModelPickerRow? {
    ModelPickerLogic.sections(caps, current: current, query: query).flatMap(\.rows).first { $0.id == id }
  }

  @Test func catalogKeepsRolesAndPrices() throws {
    let id = "example/model"
    var model = ComposerFixtures.model(id).object
    model["pricing"] = .object(["prompt": .number(0.005), "generated": .number(2)])
    var payload = ComposerFixtures.caps([id: .object(model)], default: id).object
    for key in ["chat_thinking_model", "chat_light_model", "chat_buddy_model", "task_planner_agent_model", "chat_model_2"] {
      payload[key] = .string(id)
    }
    let catalog = try #require(ComposerCatalog.caps(.object(payload)))
    let row = try #require(ModelPickerLogic.sections(catalog, current: id).first?.rows.first)
    #expect(row.badges == [.defaultModel, .reasoning, .light, .buddy, .taskAgent, .chat2])
    #expect(row.pricing == "$0.005 / $2.00 per 1M")
    #expect(ComposerCatalog.pricing(.object(["prompt": .number(2)])) == nil)
  }

  @Test func groupsSelectableModelsByProviderInWebOrder() {
    let sections = ModelPickerLogic.sections(caps, current: "openai/gpt-test")
    #expect(sections.map(\.id) == ["openai", "anthropic"])
    #expect(sections.map(\.title) == ["OpenAI", "Anthropic"])
    // Default model first, then by name; legacy and disabled models are excluded.
    #expect(ids(sections) == [["openai/gpt-test", "openai/gpt-budget"], ["anthropic/claude-test"]])
    #expect(sections.flatMap(\.rows).allSatisfy { $0.available })
  }

  @Test func rowsCarryContextCapabilitiesBadgesAndActiveState() throws {
    let gpt = try #require(row("openai/gpt-test", current: "anthropic/claude-test"))
    #expect(gpt.context == "128K")
    #expect(gpt.badges == [.defaultModel])
    #expect(gpt.capabilities == [.vision])
    #expect(gpt.providerTitle == "OpenAI")
    #expect(!gpt.active)

    let claude = try #require(row("anthropic/claude-test", current: "anthropic/claude-test"))
    #expect(claude.context == "200K")
    #expect(claude.badges.isEmpty)
    #expect(claude.capabilities == [.reasoning])
    #expect(claude.active)

    let budget = try #require(row("openai/gpt-budget"))
    #expect(budget.capabilities == [.reasoning])
  }

  @Test func zeroContextAndRedundantDisplayNameAreOmitted() throws {
    let models: [String: JSON] = [
      "openai/gpt-zero": ComposerFixtures.model("openai/gpt-zero", context: 0)
    ]
    let zeroCaps = try #require(ComposerCatalog.caps(ComposerFixtures.caps(models, default: "openai/gpt-zero")))
    let row = try #require(ModelPickerLogic.sections(zeroCaps, current: "").first?.rows.first)
    #expect(row.context == nil)
    #expect(row.displayName == nil)
    #expect(ModelPickerLogic.triggerTitle(zeroCaps, current: "openai/gpt-zero", compact: false) == "openai/gpt-zero")
  }

  @Test func searchMatchesIdProviderContextBadgesAndCapabilities() {
    func search(_ query: String) -> [String] {
      ModelPickerLogic.sections(caps, current: "openai/gpt-test", query: query).flatMap { $0.rows.map(\.id) }
    }
    #expect(search("claude") == ["anthropic/claude-test"])
    #expect(search("ANTHROPIC") == ["anthropic/claude-test"])
    #expect(search("budget") == ["openai/gpt-budget"])
    #expect(search("vision") == ["openai/gpt-test"])
    #expect(search("images") == ["openai/gpt-test"])
    #expect(search("default") == ["openai/gpt-test"])
    #expect(search("reasoning") == ["openai/gpt-budget", "anthropic/claude-test"])
    #expect(search("128k") == ["openai/gpt-test"])
    #expect(search("  openai   200k ") == ["openai/gpt-budget"])
    #expect(search("legacy").isEmpty)
    #expect(search("nothing-like-this").isEmpty)
    #expect(search("   ") == ["openai/gpt-test", "openai/gpt-budget", "anthropic/claude-test"])
  }

  @Test func searchDropsEmptySections() {
    let sections = ModelPickerLogic.sections(caps, current: "openai/gpt-test", query: "claude")
    #expect(sections.map(\.id) == ["anthropic"])
  }

  @Test func unavailableCurrentModelIsListedFirstAndDisabled() throws {
    let disabled = ModelPickerLogic.sections(caps, current: "other/off")
    #expect(disabled.first?.id == ModelPickerLogic.currentSectionID)
    let off = try #require(disabled.first?.rows.first)
    #expect(off.id == "other/off")
    #expect(!off.available)
    #expect(off.active)
    #expect(off.badges == [.unavailable])
    #expect(off.context == "200K")
    #expect(!ModelPickerLogic.selectableIDs(disabled).contains("other/off"))

    let legacy = ModelPickerLogic.sections(caps, current: "refact/legacy")
    #expect(legacy.first?.rows.map(\.id) == ["refact/legacy"])

    let missing = try #require(ModelPickerLogic.sections(caps, current: "anthropic/claude-gone").first?.rows.first)
    #expect(missing.id == "anthropic/claude-gone")
    #expect(missing.providerTitle == "Anthropic")
    #expect(missing.context == nil)
    #expect(!missing.available)

    #expect(ModelPickerLogic.sections(caps, current: "").first?.id == "openai")
    #expect(ModelPickerLogic.sections(caps, current: "other/off", query: "claude").map(\.id) == ["anthropic"])
  }

  @Test func highlightStartsOnCurrentAndFollowsSearch() {
    let all = ModelPickerLogic.sections(caps, current: "anthropic/claude-test")
    #expect(ModelPickerLogic.highlight(in: all, current: "anthropic/claude-test", query: "") == "anthropic/claude-test")
    let filtered = ModelPickerLogic.sections(caps, current: "anthropic/claude-test", query: "openai")
    #expect(ModelPickerLogic.highlight(in: filtered, current: "anthropic/claude-test", query: "openai") == "openai/gpt-test")
    let unavailable = ModelPickerLogic.sections(caps, current: "other/off")
    #expect(ModelPickerLogic.highlight(in: unavailable, current: "other/off", query: "") == "openai/gpt-test")
    #expect(ModelPickerLogic.highlight(in: [], current: "openai/gpt-test", query: "") == nil)
  }

  @Test func keyboardMovementClampsAndSkipsUnavailableRows() {
    let sections = ModelPickerLogic.sections(caps, current: "other/off")
    let ids = ModelPickerLogic.selectableIDs(sections)
    #expect(ids == ["openai/gpt-test", "openai/gpt-budget", "anthropic/claude-test"])
    #expect(ModelPickerLogic.move(nil, by: 1, in: ids) == "openai/gpt-test")
    #expect(ModelPickerLogic.move(nil, by: -1, in: ids) == "anthropic/claude-test")
    #expect(ModelPickerLogic.move("openai/gpt-test", by: 1, in: ids) == "openai/gpt-budget")
    #expect(ModelPickerLogic.move("openai/gpt-test", by: -1, in: ids) == "openai/gpt-test")
    #expect(ModelPickerLogic.move("anthropic/claude-test", by: 1, in: ids) == "anthropic/claude-test")
    #expect(ModelPickerLogic.move("gone", by: 1, in: ids) == "openai/gpt-test")
    #expect(ModelPickerLogic.move("openai/gpt-test", by: 1, in: []) == nil)
  }

  @Test func returnChoosesHighlightOrFirstMatch() {
    let filtered = ModelPickerLogic.sections(caps, current: "openai/gpt-test", query: "reasoning")
    #expect(ModelPickerLogic.submission("anthropic/claude-test", in: filtered) == "anthropic/claude-test")
    #expect(ModelPickerLogic.submission("openai/gpt-test", in: filtered) == "openai/gpt-budget")
    #expect(ModelPickerLogic.submission(nil, in: filtered) == "openai/gpt-budget")
    let none = ModelPickerLogic.sections(caps, current: "openai/gpt-test", query: "zzz")
    #expect(ModelPickerLogic.submission("openai/gpt-test", in: none) == nil)
  }

  @Test func reconcileKeepsHighlightAcrossLiveCatalogUpdates() throws {
    let before = ModelPickerLogic.sections(caps, current: "openai/gpt-test")
    #expect(ModelPickerLogic.reconcile("anthropic/claude-test", in: before, current: "openai/gpt-test", query: "") == "anthropic/claude-test")
    let models: [String: JSON] = [
      "openai/gpt-test": ComposerFixtures.model("openai/gpt-test"),
      "anthropic/claude-test": ComposerFixtures.model("anthropic/claude-test", enabled: false),
    ]
    let updated = try #require(ComposerCatalog.caps(ComposerFixtures.caps(models, default: "openai/gpt-test")))
    let after = ModelPickerLogic.sections(updated, current: "openai/gpt-test")
    #expect(ids(after) == [["openai/gpt-test"]])
    #expect(ModelPickerLogic.reconcile("anthropic/claude-test", in: after, current: "openai/gpt-test", query: "") == "openai/gpt-test")
  }

  @Test func accessibilityLabelsBeginWithModelID() throws {
    let gpt = try #require(row("openai/gpt-test"))
    #expect(gpt.accessibilityLabel.hasPrefix("openai/gpt-test"))
    #expect(gpt.accessibilityLabel == "openai/gpt-test, OpenAI, 128K context, Default, Vision, Current")
    let off = try #require(ModelPickerLogic.sections(caps, current: "other/off").first?.rows.first)
    #expect(off.accessibilityLabel.hasPrefix("other/off"))
    #expect(off.accessibilityLabel.contains("Unavailable"))
  }

  @Test func triggerTitleIsCompactOrDetailed() {
    #expect(ModelPickerLogic.triggerTitle(caps, current: "openai/gpt-test", compact: true) == "gpt-test")
    #expect(ModelPickerLogic.triggerTitle(caps, current: "openai/gpt-test", compact: false) == "openai/gpt-test · 128K")
    #expect(ModelPickerLogic.triggerTitle(caps, current: "unknown", compact: false) == "unknown")
    #expect(ModelPickerLogic.triggerTitle(caps, current: "", compact: true) == "Select model")
  }

  @Test func summaryAndEmptyMessages() throws {
    #expect(ModelPickerLogic.summary(1) == "1 model")
    #expect(ModelPickerLogic.summary(3) == "3 models")
    #expect(ModelPickerLogic.emptyMessage(caps) == "No models match your search.")
    let models: [String: JSON] = ["other/off": ComposerFixtures.model("other/off", enabled: false)]
    let empty = try #require(ComposerCatalog.caps(ComposerFixtures.caps(models, default: "other/off")))
    #expect(ModelPickerLogic.emptyMessage(empty) == "No models available")
    #expect(ModelPickerLogic.sections(empty, current: "").isEmpty)
  }
}
