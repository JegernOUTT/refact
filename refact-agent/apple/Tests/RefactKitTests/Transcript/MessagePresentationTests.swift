import SwiftUI
import Testing

@testable import RefactKit

@Suite struct MessagePresentationTests {
  #if !os(watchOS)
    @MainActor @Test func userMarkdownHasNoPreviewContextOrLiveLinks() throws {
      let source = """
        ## Heading

        **bold** `code` [site](https://example.com) [app](refact://chat/x) &#x202e;

        > - [file](refact://artifact/chat-1/plot.svg)

        ![alt](https://example.com/image)

        ```html
        <script>1</script>
        ```
        """
      let view = try #require(TranscriptUserMarkdown.nativeBlocks(source))
      #expect(view.context == nil)
      #expect(view.blocks.first == .heading(level: 2, content: [.text("Heading")]))
      #expect(view.blocks.last == .code(language: "html", code: "<script>1</script>", closed: true))
      guard case .paragraph(let content) = view.blocks[1] else {
        Issue.record("Missing user paragraph")
        return
      }
      let text = RichAttributed.make(content, links: view.context?.inert == false)
      #expect(String(text.characters) == "bold code site app ⟨U+202E⟩")
      #expect(text.runs.allSatisfy { $0.link == nil })
      #expect(text.runs.contains { $0.inlinePresentationIntent == .stronglyEmphasized })
      #expect(RichAttributed.make(content).runs.contains { $0.link != nil })
      #expect(TranscriptUserMarkdown.nativeBlocks("[ref]: https://example.com") == nil)
      #expect(TranscriptUserMarkdown.nativeBlocks(String(repeating: "a", count: 32_769)) == nil)
    }
  #endif

  @MainActor @Test(arguments: ["[](https://example.com)", "# [](https://example.com)",
    "[](https://example.com)\n\n[](https://example.org)"])
  func emptyLinkLabelDoesNotHideUserSource(_ source: String) {
    #expect(String(TranscriptUserView.watchText(source).characters) == source)
    #if !os(watchOS)
      #expect(TranscriptUserMarkdown.nativeBlocks(source) == nil)
    #endif
  }

  @MainActor @Test func compactUserTextIsInertAndKeepsUnsupportedBlocksLiteral() {
    let text = TranscriptUserView.watchText("**Read** `notes` [file](refact://chat/x) &#x202e;")
    #expect(String(text.characters) == "Read notes file ⟨U+202E⟩")
    #expect(text.runs.allSatisfy { $0.link == nil })
    #expect(text.runs.contains { $0.inlinePresentationIntent == .stronglyEmphasized })
    for source in ["```html\n<script>1</script>\n```", "first\n\nsecond", "**bold**" + String(repeating: "z", count: 8193)] {
      #expect(String(TranscriptUserView.watchText(source).characters) == source)
    }
  }

  @Test func directAndContextCommandsKeepSourceAndRespectEligibility() throws {
    let exact = "**cafe\u{301}**\u{202E}" + String(repeating: "x", count: 4096)
    var item = TranscriptItem(kind: .assistant, key: "row", index: 1, message: TXF.assistant("m", exact))
    let offline = try #require(MessageCommands(item, ready: false))
    #expect(offline.messageID == "m" && offline.canCopy && !offline.canDiscuss)
    #expect(offline.source.utf8.elementsEqual(exact.utf8))
    #expect(MessageCommands(item, ready: true)?.canDiscuss == true)
    item.streaming = true
    #expect(MessageCommands(item, ready: true) == nil)
    item.streaming = false
    item.view = TranscriptAssistantView(reasoning: true)
    #expect(MessageCommands(item, ready: true) == nil)
    item.view = nil
    item.kind = .user
    item.message = TXF.user("u", "")
    let attachment = try #require(MessageCommands(item, ready: true))
    #expect(!attachment.canCopy && attachment.canDiscuss)
    #expect(!MessageCommands.fitsDirectActions(width: 340))
    #expect(MessageCommands.fitsDirectActions(width: 640))
  }

  @Test func dockOnlyTargetsTheCommittedFinalAssistantFooter() {
    var item = TranscriptItem(kind: .assistant, key: "reply", index: 1, message: TXF.assistant("m", "ok"))
    #expect(TranscriptRow.item(item).dockItem?.discussionMessageID == "m")
    item.streaming = true
    #expect(TranscriptRow.item(item).dockItem == nil)
    item.streaming = false
    item.view = TranscriptAssistantView(reasoning: true)
    #expect(TranscriptRow.item(item).dockItem == nil)
    item.kind = .user
    item.message = TXF.user("u", "hello")
    item.view = nil
    #expect(TranscriptRow.item(item).dockItem == nil)
  }

  @Test func nestedBracketsStayLiteralWithOrWithoutReferenceDefinitions() {
    let text = String(repeating: "[", count: 16000) + String(repeating: "]", count: 16000)
    for prefix in ["", "[other]: https://example.com\n\n"] {
      #expect(RichMarkdown.parse(prefix + text).blocks == [.paragraph([.text(text)])])
    }
  }

  @Test func messageSourceIsNeitherClippedNorRewrittenForDisplay() throws {
    let source = "**quoted**\u{202E}" + String(repeating: "x", count: 4_100)
    let content: JSON = .array([
      .object(["type": .string("text"), "text": .string(source)]),
      .object(["m_type": .string("attachment"), "m_content": .string("not text")]),
      .object(["m_type": .string("text"), "m_content": .string("`tail`")]),
    ])
    let item = try #require(TranscriptBuilder.build([TXF.user("u", "", ["content": content])]).first)
    #expect(item.messageSource == source + "\n\n`tail`")
    #expect(TranscriptWire.visible(item.messageSource).contains("⟨U+202E⟩"))
  }

  @Test func groupedWorkLeadsWithActionsAndRetainsCallCounts() {
    let f = TXCalls()
    var summary = TXF.summary([f.call("cat"), f.call("shell")])
    summary.count = "2 calls"
    summary.tools = "cat · shell"
    #expect(summary.headline == "Ran 1 command · Read 1 file")
    #expect(summary.spoken.contains("2 calls · cat · shell"))
    #expect(summary.spoken.contains(summary.headline))
    summary.parts = TXF.summary([f.call("python")]).parts
    #expect(summary.headline == "cat · shell")
    #expect(TranscriptRunSummary(count: "2 entries").headline == "2 entries")
  }

  @Test func untrustedFormattingStaysBounded() throws {
    let markers = String(repeating: "*", count: 128)
    let inlines = RichInlineParser.parse(markers + "safe" + markers)
    let literal = String(markers.dropFirst(2 * RichInlineParser.maxEmphasisDepth))
    #expect(RichInline.plainText(inlines) == literal + "safe" + literal)

    let header = String(repeating: "|x", count: 128) + "|\n"
    let divider = String(repeating: "|---", count: 128) + "|\n"
    let blocks = RichMarkdown.parse(header + divider + String(repeating: "x\n", count: 80) + "end").blocks
    guard case .table(let table)? = blocks.first, case .paragraph(let tail)? = blocks.last else {
      Issue.record("Sparse table should leave overflow readable")
      return
    }
    #expect((table.rows.count + 1) * table.alignments.count <= RichMarkdown.maxTableCells)
    #expect(RichInline.plainText(tail).hasSuffix("end"))
  }
}
