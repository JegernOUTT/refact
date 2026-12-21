import Foundation
import Testing

@testable import RefactKit

struct IntegrationBoundaryTests {
  @Test func wireCountersAreNotNativeArrayIndexes() {
    var progress = chatJSON(#"{"version":1,"turn_id":4294967295,"stage":"provider"}"#)
    #expect(ChatWire.isTurnProgress(progress))
    progress["turn_id"] = .number(4_294_967_296)
    #expect(!ChatWire.isTurnProgress(progress))
    #expect(ChatWire.seq(.number(4_294_967_296)) == 4_294_967_296)
    let run = chatJSON(
      #"{"tool_call_id":"c","run_id":"r","status":"running","started_at_ms":1797764817531,"calls":[],"stdout_tail":""}"#)
    #expect(ChatWire.normalizePythonRunSnapshot(run)?["started_at_ms"] == .number(1_797_764_817_531))
    #expect(ComposerCatalog.model("m", ComposerFixtures.model("m", context: 1e24)) == nil)
    #expect(ComposerCatalog.model("m", ComposerFixtures.model("m", context: 7.5)) == nil)
  }

  @Test func waitSummariesCheckLargeNumbers() {
    #expect(TranscriptCallSummaries.waitDuration(.object(["seconds": .number(1e20)])) == nil)
    #expect(TranscriptCallSummaries.waitDuration(.object(["seconds": .number(-1)])) == nil)
    #expect(
      TranscriptCallSummaries.waitDuration(
        .object(["target": .object(["duration_ms": .number(1500)])])) == "1.5s")
  }
  @Test func answeredAndSkippedQuestionsStayDistinct() {
    let content =
      #"{"type":"ask_questions_answer","answers":[{"id":"a","disposition":"answered","answer":"Yes"},{"id":"b","disposition":"skipped"},{"id":"c","answer":"Unknown"}],"overall_comments":"Thanks"}"#
    #expect(
      TranscriptQuestions.answers(content, ids: ["a", "b"]) == [
        "a": "Yes", "b": "Skipped", "__additional__": "Thanks",
      ])
  }
  @Test func internalLinksAreScoped() throws {
    #expect(WorkspaceLink(try #require(URL(string: "refact://chat/one"))) == .chat("one"))
    #expect(
      WorkspaceLink(try #require(URL(string: "#/file/%2Frepo%2Fa%20b.swift")))
        == .file("/repo/a b.swift"))
    #expect(WorkspaceLink(try #require(URL(string: "refact://chat/a%2Fb"))) == nil)
    #expect(WorkspaceLink(try #require(URL(string: "refact://file/%2Frepo%2F..%2Fsecret"))) == nil)
    #expect(WorkspaceLink(try #require(URL(string: "refact://file/C%3A%5Crepo%5C..%5Csecret"))) == nil)
    #expect(WorkspaceLink(try #require(URL(string: "https://example.org/chat/one"))) == nil)
  }
  @Test func groupedWorkspaceLeavesIncludeBackgroundTabs() throws {
    let json = TXF.json(
      #"{"id":"demo","name":"Group","layout":{"tabs":["chat:a","git:main"],"groups":{"chat:a":{"root":{"kind":"split","children":[{"kind":"leaf","tabIds":["chat:a","chat:b"]},{"kind":"leaf","tabIds":["chat:c"]}]}}}}}"#
    )
    let saved = try #require(SavedChatLayout(json))
    #expect(saved.chats == ["a", "b", "c"])
    #expect(saved.surfaceCount == 4)
  }
}
