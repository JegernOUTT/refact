import Foundation
import Testing

@testable import RefactKit

@Suite struct ComposerSettingsTests {
  let caps = ComposerCatalog.caps(ComposerFixtures.standardCaps)

  func thread(_ fields: [String: JSON]) -> JSON {
    var base: [String: JSON] = ["id": .string("c1"), "model": .string("anthropic/claude-test")]
    base.merge(fields) { $1 }
    return .object(base)
  }

  @Test func fallsBackToCatalogDefaultModel() {
    let settings = ComposerSettings(thread: thread(["model": .string("  ")]), caps: caps, started: false)
    #expect(settings.model == "openai/gpt-test")
    #expect(ComposerSettings(thread: thread([:]), caps: nil, started: false).model == "anthropic/claude-test")
  }

  @Test func inheritsReasoningOnlyFromMatchingBaseline() {
    let baseline = JSON.object([
      "model": .string("anthropic/claude-test"), "boost_reasoning": .bool(true),
      "reasoning_effort": .string("high"),
    ])
    let pinned = ComposerSettings(thread: thread(["generation_baseline": baseline]), caps: caps, started: true)
    #expect(pinned.boost == true && pinned.effort == "high")
    var other = baseline
    other["model"] = .string("openai/gpt-test")
    let stale = ComposerSettings(thread: thread(["generation_baseline": other]), caps: caps, started: true)
    #expect(stale.boost == nil && stale.effort == nil)
    var chatOnly = baseline
    chatOnly["reasoning_effort"] = .string("ultra")
    #expect(ComposerSettings(thread: thread(["generation_baseline": chatOnly]), caps: caps, started: true).effort == nil)
    let off = ComposerSettings(
      thread: thread(["generation_baseline": baseline, "boost_reasoning": .bool(false)]), caps: caps, started: true)
    #expect(off.boost == false && off.effort == nil)
  }

  @Test func chatOnlyEffortsOnlyInOrdinaryRootChats() {
    let info = caps?.models["anthropic/claude-test"]
    let root = ComposerSettings(thread: thread([:]), caps: caps, started: false)
    #expect(root.ordinaryRoot && root.effortOptions(info).contains("persistent"))
    let task = ComposerSettings(thread: thread(["task_meta": .object(["task_id": .string("t")])]), caps: caps, started: false)
    #expect(!task.ordinaryRoot && !task.effortOptions(info).contains("persistent"))
    let child = ComposerSettings(thread: thread(["root_chat_id": .string("parent")]), caps: caps, started: false)
    #expect(!child.ordinaryRoot)
    let selfRoot = ComposerSettings(thread: thread(["root_chat_id": .string("c1")]), caps: caps, started: false)
    #expect(selfRoot.ordinaryRoot)
  }

  @Test func reasoningEnabledMatchesWeb() {
    let info = caps?.models["anthropic/claude-test"]
    #expect(!ComposerSettings(thread: thread([:]), caps: caps, started: false).reasoningEnabled(info))
    #expect(ComposerSettings(thread: thread(["boost_reasoning": .bool(true)]), caps: caps, started: false).reasoningEnabled(info))
    #expect(ComposerSettings(thread: thread(["reasoning_effort": .string("persistent")]), caps: caps, started: false).reasoningEnabled(info))
    #expect(!ComposerSettings(thread: thread(["reasoning_effort": .string("high")]), caps: caps, started: false).reasoningEnabled(info))
    #expect(ComposerSettings(thread: thread([:]), caps: caps, started: false).displayedEffort == "medium")
  }

  @Test func ordinaryPatchesExcludeApprovalFlags() {
    #expect(ComposerSettings.isOrdinary(.object(["model": .string("m"), "temperature": .null])))
    #expect(!ComposerSettings.isOrdinary(.object([:])))
    #expect(!ComposerSettings.isOrdinary(.object(["auto_approve_editing_tools": .bool(true)])))
    #expect(!ComposerSettings.isOrdinary(.object(["model": .string("m"), "auto_approve_dangerous_commands": .bool(true)])))
    #expect(ComposerPermissions.fields.isDisjoint(with: ComposerSettings.ordinaryFields))
  }

  @Test func buildsOrdinaryPatches() {
    let plain = ComposerSettings(thread: thread([:]), caps: caps, started: true)
    #expect(plain.modelPatch("openai/gpt-test") == .object(["model": .string("openai/gpt-test")]))
    let persistent = ComposerSettings(thread: thread(["reasoning_effort": .string("persistent")]), caps: caps, started: true)
    #expect(persistent.modelPatch("openai/gpt-test") == .object(["model": .string("openai/gpt-test"), "reasoning_effort": .null]))
    #expect(persistent.modelPatch("anthropic/claude-test") == .object(["model": .string("anthropic/claude-test")]))
    #expect(!ComposerSettings.isOrdinary(.object(["mode": .string("ask")])))
    #expect(plain.reasoningPatch(true) == .object(["boost_reasoning": .bool(true), "temperature": .null]))
    #expect(
      plain.reasoningPatch(false)
        == .object(["boost_reasoning": .bool(false), "reasoning_effort": .null, "thinking_budget": .null]))
    #expect(plain.effortPatch("high") == .object(["reasoning_effort": .string("high"), "temperature": .null]))
    #expect(plain.budgetPatch(99_999) == .object(["thinking_budget": .number(32768), "temperature": .null]))
    #expect(plain.budgetPatch(10) == .object(["thinking_budget": .number(1024), "temperature": .null]))
  }
}
