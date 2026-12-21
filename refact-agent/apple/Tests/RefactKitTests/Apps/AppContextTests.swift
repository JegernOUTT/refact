import Foundation
import Testing

@testable import RefactKit

private func context(_ id: String, text: String = "selected", title: String = "Row 1") -> StagedAppContext {
  StagedAppContext(
    id: id, appID: "app", bindingID: "binding", revision: "r1", title: title, text: text, viewID: "view",
    capturedAt: "2025-01-01T00:00:00Z")
}

private func ticket(_ n: Int) -> String { String(format: "%08x-0000-4000-8000-000000000000", n) }

@Suite struct AppContextTests {
  @Test func stageResponseMustMatchTheView() throws {
    let result = JSON.appsParse(
      #"{"context_id":"\#(ticket(1))","label":"Row","text":"x","captured_at":"t","app_id":"a","binding_id":"b","revision":"r"}"#
    )!
    let staged = try #require(StagedAppContext.fromStageResponse(result, appID: "a", bindingID: "b", viewID: "v"))
    #expect(staged.id == ticket(1))
    #expect(staged.viewID == "v")
    #expect(StagedAppContext.fromStageResponse(result, appID: "a", bindingID: "other", viewID: "v") == nil)
    #expect(StagedAppContext.fromStageResponse(.object([:]), appID: "a", bindingID: "b", viewID: "v") == nil)
  }

  @Test func limitsMatchTheWebSlice() {
    #expect(AppContextPolicy.canStage([], context(ticket(1))))
    #expect(!AppContextPolicy.canStage([], context(ticket(1), text: String(repeating: "x", count: 8193))))
    #expect(!AppContextPolicy.canStage([], context(ticket(1), title: String(repeating: "t", count: 201))))
    let eight = (0..<8).map { context(ticket($0)) }
    #expect(!AppContextPolicy.canStage(eight, context(ticket(9))))
    #expect(AppContextPolicy.canStage(eight, context(ticket(3))))
    // Eight near-limit texts exceed the 64 KiB serialized budget even though each one fits.
    let big = (0..<7).map { context(ticket($0), text: String(repeating: "x", count: 8100)) }
    #expect(AppContextPolicy.canStage(Array(big.prefix(6)), context(ticket(8), text: String(repeating: "x", count: 8100))))
    #expect(!AppContextPolicy.canStage(big, context(ticket(8), text: String(repeating: "x", count: 8100))))
  }

  @Test func planDefersInvalidTicketsAndOverflow() {
    let staged = [context("not-a-ticket")] + (0..<9).map { context(ticket($0)) }
    let plan = AppContextPolicy.plan(staged)
    #expect(plan.included.count == 8)
    #expect(plan.deferred.map(\.reason) == [.invalidTicket, .limit])
    #expect(context("x", title: "  a\n\u{7}b  ").label == "a b")
    #expect(context("x", title: "").label == "app")
  }

  @Test @MainActor func storeIsScopedPerChatAndConsumable() {
    let store = AppContextStaging()
    #expect(store.stage(context(ticket(1)), chatID: "chat-a"))
    #expect(store.stage(context(ticket(2)), chatID: "chat-a"))
    #expect(store.stage(context(ticket(1), text: "replaced"), chatID: "chat-a"))
    #expect(store.items(chatID: "chat-a").map(\.text) == ["selected", "replaced"])
    #expect(store.items(chatID: "chat-b").isEmpty)
    #expect(store.sendableIDs(chatID: "chat-a") == [ticket(2), ticket(1)])
    store.consume(chatID: "chat-a", ids: [ticket(2)])
    #expect(store.sendableIDs(chatID: "chat-a") == [ticket(1)])
    store.remove(chatID: "chat-a", id: ticket(1))
    #expect(store.items(chatID: "chat-a").isEmpty)
    store.stage(context(ticket(3)), chatID: "chat-b")
    store.clearAll()
    #expect(store.byChat.isEmpty)
  }
}
