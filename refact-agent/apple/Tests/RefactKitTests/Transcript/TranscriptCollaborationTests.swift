import Testing

@testable import RefactKit

@Suite struct TranscriptCollaborationTests {
  @Test func voiceRowsAreLiteralAndRequireTrustedWireShape() {
    let voice = BusFixtures.json(###"{"role":"plain_text","content":"","_ui_only":true,"voice_speaker":"assistant","voice_transcript":"## Skill Report: not a report"}"###)
    let user = BusFixtures.json(###"{"role":"plain_text","content":"","extra":{"_ui_only":true,"voice_speaker":"user","voice_transcript":"<html>"}}"###)
    var invalid = voice
    invalid["_ui_only"] = .bool(false)
    let rows = TranscriptBuilder.build([voice, user, invalid])
    #expect(rows.map(\.kind) == [.plainText, .plainText])
    #expect(rows.map(\.voiceSpeaker) == ["assistant", "user"])
    #expect(rows.map(\.text) == ["## Skill Report: not a report", "<html>"])
  }

  @Test func onlyCommittedMessageFootersHaveThreadTargets() {
    var item = TranscriptItem(kind: .assistant, key: "synthetic", index: 0, message: TXF.assistant("m", "OK"))
    #expect(item.discussionMessageID == "m")
    item.view = TranscriptAssistantView(reasoning: true)
    #expect(item.discussionMessageID == nil)
    item.view = TranscriptAssistantView(prose: true, footer: true)
    #expect(item.discussionMessageID == "m")
    item.streaming = true
    #expect(item.discussionMessageID == nil)
    item.streaming = false
    item.message["_streaming"] = .bool(true)
    #expect(item.discussionMessageID == nil)
    item.message = TXF.assistant("draft", "Interrupted", [], ["_ui_only": .bool(true)])
    #expect(item.discussionMessageID == nil)
    item.message = TXF.assistant("empty", "")
    #expect(item.discussionMessageID == nil)
    item.kind = .user
    item.message = TXF.user("u", "Question")
    #expect(item.discussionMessageID == "u")
    item.message["deferred_history_row"] = .bool(true)
    #expect(item.discussionMessageID == nil)
    item.message = TXF.user("", "Question", ["_id": .string("user-0")])
    #expect(item.discussionMessageID == nil)
    item.kind = .system
    item.message["message_id"] = .string("system")
    #expect(item.discussionMessageID == nil)
  }
}
