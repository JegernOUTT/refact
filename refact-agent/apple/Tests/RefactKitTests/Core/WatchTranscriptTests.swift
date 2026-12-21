import Foundation
import Testing

@testable import RefactKit

struct WatchTranscriptTests {
  private func items(_ messages: [JSON], size: Int? = nil) -> [TranscriptItem] {
    WatchMessages.items(TranscriptSnapshot(TXF.group(messages, size: size)))
  }

  @Test(arguments: [12, 120])
  func proseSurvivesWorkRunsAndSplitRowsExactlyOnce(size: Int) throws {
    let f = TXCalls()
    let calls = [f.call("python"), f.call("cat")]
    let more = [f.call("shell"), f.call("tree")]
    let rich = "### Results\n\n| Test | Status |\n|---|---|\n| Map | **Passed** |\n\n```swift\nlet a = 1\n```"
    let messages = TXF.turn(
      [TXF.assistant("a", "Progress", calls, ["reasoning_content": .string("internal")])], TXF.results(calls),
      [TXF.assistant("b", rich, more, ["reasoning_content": .string("private")])], TXF.results(more),
      [TXF.assistant("c", "Done.")])
    let rows = TXF.group(messages, size: size)
    #expect(!TXF.runs(rows).isEmpty)
    let visible = WatchMessages.items(TranscriptSnapshot(rows))
    #expect(visible.map(\.id) == ["u1", "a", "b", "c"])
    #expect(visible.map(\.content) == ["go", "Progress", rich, "Done."])
    #expect(visible.map(\.index) == [0, 1, 4, 7])
    #expect(try #require(visible.first { $0.id == "b" }).view?.prose != false)
  }

  @Test func noToolsReasoningSystemInstructionsOrApprovalMechanics() {
    let f = TXCalls()
    let calls = [f.call("shell", ["command": .string("private")]), f.call("ask_questions")]
    let messages = [
      TXF.json(#"{"role":"system","content":"hidden"}"#),
      TXF.assistant("a", "", [], ["reasoning_content": .string("private")]),
      TXF.assistant("b", "", calls),
      TXF.notice("c", "approval", ["source": .string("agents.approval")]),
      TXF.notice("d", "instruction", ["source": .string("chat.browser_context")]),
      TXF.notice("e", "failed", ["subkind": .string("process_completed"), "payload": .object(["exit_code": .number(1)])]),
      TXF.json(#"{"role":"plain_text","tool_call_id":"manual_memory_enrichment","content":"memory"}"#),
      TXF.json(#"{"role":"context_file","content":[{"file_name":"secret"}]}"#),
      TXF.json(#"{"role":"diff","content":[{"lines_add":"secret"}]}"#),
      TXF.json(#"{"role":"summarization","content":"summary"}"#),
      TXF.json(#"{"role":"user","content":"out","delivery":{"source":"tool_job.completed"},"tool_job_result":{"actor":"tool_completion","job_id":"j","tool_name":"shell"}}"#),
    ] + TXF.results(calls)
    #expect(items(messages).isEmpty)
    #expect(items(messages, size: 120).isEmpty)
  }

  @Test func groupedServerReportsErrorsVoiceAndRelevantNotices() {
    let messages = [
      TXF.json(#"{"role":"plain_text","goal_completion":true,"_ui_only":true,"content":"**Passed**"}"#),
      TXF.json(###"{"role":"plain_text","content":"## Skill Report: Test\nDone."}"###),
      TXF.json(#"{"role":"plain_text","content":"","extra":{"voice_speaker":"user","_ui_only":true,"voice_transcript":"Hello"}}"#),
      TXF.json(#"{"role":"error","content":"Unavailable"}"#),
      TXF.notice("timeout", "Default applied", ["source": .string("chat.attention_timeout")]),
      TXF.notice("verify", "Verified", ["subkind": .string("verifier_report")]),
      TXF.notice("stop", "Stopped", ["subkind": .string("cancellation_note")]),
      TXF.assistant("partial", "Partial", [], ["finish_reason": .string("error")]),
    ]
    let result = items(messages, size: 150)
    #expect(result.map(\.kind) == [.plainText, .skillReport, .plainText, .error, .event, .event, .event, .assistant])
    #expect(result.first?.flag == true)
    #expect(result.prefix(3).map(\.text) == ["**Passed**", "Done.", "Hello"])
    #expect(result.compactMap { $0.event?.text } == ["Default applied", "Verified", "Stopped"])
  }

  @Test func streamingAnchorStaysStableAfterPrependAndCompletion() throws {
    let projector = TranscriptProjector()
    let first = TXF.assistant("", "reply", [], ["_index": .number(81), "_streaming": .bool(true)])
    let initial = try #require(WatchMessages.items(projector.snapshot(for: [first])).first)
    var next = first
    next["content"] = .string("reply **complete**")
    let live = try #require(WatchMessages.items(projector.snapshot(for: [next])).first)
    #expect(live.id == initial.id && live.streaming)
    #expect(live.content == "reply **complete**")
    next["_streaming"] = .bool(false)
    let message = TXF.user("u", "go", ["_index": .number(80)])
    let final = try #require(WatchMessages.items(projector.snapshot(for: [message, next])).last)
    #expect(final.id == "assistant-81" && final.id == initial.id)
    #expect(!final.streaming && final.index == 1)
  }

  @Test func compactMessagesReenterTheSameFilterWithoutRecursing() throws {
    let messages = [
      TXF.json(#"{"role":"context_file","deferred_output":true}"#),
      TXF.json(#"{"role":"system","deferred_output":true}"#),
      TXF.json(#"{"role":"plain_text","deferred_history_row":true,"_index":42}"#),
    ]
    let candidates = items(messages)
    #expect(candidates.map(\.id) == ["plain_text-42"])
    let compact = try #require(candidates.first)
    let full = try TranscriptDetails.validate(compact: compact.message, full: TXF.assistant("a", "**Full**"))
    let shown = try #require(WatchMessages.resolved(full, for: compact))
    #expect(shown.id == compact.id && shown.index == 2 && shown.content == "**Full**")
    #expect(WatchMessages.resolved(messages[2], for: compact) == nil)
    #expect(WatchMessages.resolved(TXF.assistant("b", "", [TXCalls().call("shell")]), for: compact) == nil)
    #expect(WatchMessages.resolved(TXF.json(#"{"role":"system","content":"prompt"}"#), for: compact) == nil)
  }

  @Test func citationsAreUniqueWebLinksNotInstructionsOrCredentials() throws {
    let citations = TXF.json(#"[{"url":"https://example.org/a","title":"Site"},{"url":"https://example.org/a"},{"url":"https://user:pass@example.org/"},{"url":"file:///tmp"},{"url":"refact://chat/id"},{"url":"mailto:test@example.org"}]"#)
    let message = TXF.assistant("c", "", [], ["citations": citations])
    let row = try #require(items([message]).first)
    #expect(WatchMessages.citations(row).map(\.title) == ["Site"])
    #expect(items([TXF.assistant("bad", "", [], ["citations": .array(Array(citations.array.dropFirst(2)))])]).isEmpty)
  }

  @Test func invisibleUserMarkdownFallsBackToItsSource() {
    for source in ["[ref]: https://example.org", "# [](https://example.org)", "[](https://example.org)\n\n[](https://example.org)"] {
      #expect(!WatchMessages.hasVisibleContent(RichMarkdown.parse(source)))
    }
    #expect(WatchMessages.hasVisibleContent(RichMarkdown.parse("### Heading\n\n**Body**")))
    #expect(WatchMessages.hasVisibleContent(RichMarkdown.parse("```html\n<p>test</p>\n```")))
  }

  @Test func multimodalUserContentIsLocalOnlyAndNamesAreReadable() throws {
    let media = TXF.json(#"[{"m_type":"text","m_content":"**Read**"},{"m_type":"image/png","m_content":"AA=="},{"type":"image_url","image_url":{"url":"data:image/png;base64,AA=="}},{"type":"image_url","image_url":{"url":"https://example.org/tracker"}},{"m_type":"attachment","m_content":"{\"name\":\"report\\u202e.md\",\"token\":\"secret\"}"},{"m_type":"attachment","m_content":"bad"}]"#)
    let row = try #require(items([TXF.user("u", "", ["content": media])]).first)
    #expect(row.messageSource == "**Read**")
    let image = WatchMessages.Attachment.image(.raster(mime: "image/png", payload: "AA=="))
    #expect(media.array.compactMap(WatchMessages.Attachment.init) == [
      image, image, .image(.unsupported), .file("report⟨U+202E⟩.md"), .file("Attachment"),
    ])
  }

  @Test func answeredQuestionHistoryIsReadOnlyAndDistinguishesSkippedFromNo() throws {
    let questions = TXF.json(#"[{"id":"q","text":"Publish?"},{"id":"s","text":"When?"}]"#)
    let ask = TXCalls().call("ask_questions", ["questions": questions])
    let messages = [TXF.assistant("ask", "", [ask])] + TXF.results([ask])
    #expect(items(messages).isEmpty)
    let reply = TXF.user("r", #"{"type":"ask_questions_answer","tool_call_id":"call-1","answers":[{"id":"q","answer":false,"disposition":"answered","explanation":"  Not now  "},{"id":"s","disposition":"skipped"}],"overall_comments":"Thanks"}"#)
    let history = items(messages + [reply])
    #expect(history.map(\.id) == ["ask"])
    let entries = WatchMessages.answers(try #require(history.first))
    #expect(entries.map(\.answer) == ["No", "Skipped", "Thanks"])
    #expect(entries.first?.explanation == "  Not now  ")
  }
}
