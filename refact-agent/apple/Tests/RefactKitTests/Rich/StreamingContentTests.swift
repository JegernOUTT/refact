import Foundation
import SwiftUI
import Testing

@testable import RefactKit

private let prose = String(
  repeating: "Streaming prose keeps its shape while new tokens keep arriving. ", count: 7)

/// Every construct that a boundary could break, with prose between them so
/// chunks reach the minimum size.
private let mixedDocument =
  [
    "# Release notes",
    prose, prose,
    "- one\n- two\n  continued\n- three",
    prose,
    "1. first\n2. second\n\n3. third, loose",
    prose,
    "```swift\nlet a = 1\n\n\nlet b = 2\n```",
    prose,
    "$$\na + b\n\n= c\n$$",
    prose,
    "> quoted\n> lines",
    "> second quote",
    "| a | b |\n|---|---|\n| 1 | 2 |",
    prose,
    "Setext heading\n---",
    prose,
    "    indented code\n\n    still code",
    prose,
    "- item\n  ```\n  code\n\ntext\n```\n\nmore inside the fence\n```",
    prose,
  ].joined(separator: "\n\n") + "\n"

private func parsed(_ text: String) -> [RichBlock] { RichMarkdown.parse(text).blocks }

private func streamed(_ text: String, step: Int) -> [(prefix: String, split: RichStreamSplit)] {
  var split = RichStreamSplit()
  var out: [(String, RichStreamSplit)] = []
  var count = 0
  while count < text.count {
    count = min(text.count, count + step)
    let prefix = String(text.prefix(count))
    split.advance(prefix)
    out.append((prefix, split))
  }
  return out
}

@Suite struct RichStreamSplitTests {
  @Test func everyPrefixRendersExactlyLikeAFullParse() {
    for step in [1, 7, 53] {
      for (prefix, split) in streamed(mixedDocument, step: step) {
        #expect(split.blocks() == parsed(prefix), "step \(step), prefix length \(prefix.count)")
      }
    }
  }

  @Test func committedChunksOnlyGrowAndMatchAFreshSplit() {
    var previous: [RichStreamSplit.Chunk] = []
    var final = RichStreamSplit()
    for (_, split) in streamed(mixedDocument, step: 11) {
      #expect(Array(split.chunks.prefix(previous.count)) == previous)
      previous = split.chunks
      final = split
    }
    var fresh = RichStreamSplit()
    fresh.advance(mixedDocument)
    #expect(fresh.chunks == final.chunks)
    #expect(!final.chunks.isEmpty)
    #expect(final.chunks.map(\.text).joined() + final.tail == mixedDocument)
  }

  @Test func longRepliesParseOnlyASmallTail() {
    let reply = (1...60).map { "Paragraph \($0). " + prose }.joined(separator: "\n\n") + "\n\nLast"
    var split = RichStreamSplit()
    split.advance(reply)
    #expect(split.chunks.count > 10)
    #expect(split.tail.utf8.count < 3 * RichStreamSplit.minChunkBytes)
    #expect(split.chunks.allSatisfy { $0.text.utf8.count >= RichStreamSplit.minChunkBytes })
    #expect(split.blocks() == parsed(reply))
  }

  @Test func neverCommitsInsideOpenFencesOrMath() {
    let body = (1...40).map { "line \($0)\n" }.joined(separator: "\n")
    let text = prose + "\n\n```text\n" + body + "```\n\n$$\nx\n\n" + body + "$$\n\n" + prose + "\n\n" + prose
    for (prefix, split) in streamed(text, step: 97) {
      for chunk in split.chunks {
        if case .code(_, _, false)? = parsed(chunk.text).last {
          Issue.record("chunk ends inside an open fence")
        }
        let mathLines = chunk.text.split(separator: "\n").filter { $0.hasPrefix("$$") }.count
        #expect(mathLines % 2 == 0)
      }
      #expect(split.blocks() == parsed(prefix))
    }
  }

  @Test func listItemsSeparatedByBlankLinesStayOneList() {
    let items = (1...30).map { "\($0). " + prose }.joined(separator: "\n\n")
    var split = RichStreamSplit()
    split.advance(items + "\n\nAfter the list.\n\n" + prose + "\n\nTail")
    #expect(split.blocks() == parsed(split.source))
    guard case .list(let list)? = split.blocks().first else {
      Issue.record("expected one list")
      return
    }
    #expect(list.items.count == 30)
    #expect(!list.tight)
  }

  @Test func appendTracksBytesAcrossGraphemesAndSplitReferenceMarkers() {
    var split = RichStreamSplit()
    let base = "[target][ref]\n\n" + mixedDocument
    split.advance(base)
    let committed = split.chunks
    #expect(!committed.isEmpty)
    var text = base
    for delta in ["e", "\u{301}", " 👩", "\u{200D}", "💻", "\n\n[ref]"] {
      text += delta
      split.advance(text)
      #expect(split.blocks() == parsed(text))
      #expect(Array(split.chunks.prefix(committed.count)) == committed)
      #expect((split.chunks.map(\.text).joined() + split.tail).utf8.elementsEqual(text.utf8))
    }
    text += ": https://example.com\n"
    split.advance(text)
    #expect(split.disabled)
    #expect(split.chunks.isEmpty)
    #expect(split.blocks() == parsed(text))
    split.advance(base + "new ending")
    #expect(!split.disabled)
    #expect(split.blocks() == parsed(base + "new ending"))
  }

  @Test func referenceDefinitionsCarriageReturnsAndEditsFallBack() {
    var split = RichStreamSplit()
    split.advance(mixedDocument)
    #expect(!split.chunks.isEmpty)

    let defined = mixedDocument + "\n[ref]: https://example.com\n"
    split.advance(defined)
    #expect(split.disabled)
    #expect(split.chunks.isEmpty)
    #expect(split.blocks() == parsed(defined))

    split.advance("Different text")
    #expect(!split.disabled)
    #expect(split.blocks() == parsed("Different text"))

    split.advance(mixedDocument)
    split.advance("Edited " + mixedDocument)
    #expect(split.blocks() == parsed("Edited " + mixedDocument))

    split.advance("a\r\n\r\nb")
    #expect(split.disabled)
    #expect(split.blocks() == parsed("a\r\n\r\nb"))
  }
}

@MainActor
private func settle(_ model: RichStreamModel) async {
  let clock = ContinuousClock()
  let deadline = clock.now + .seconds(5)
  while model.isRendering, clock.now < deadline {
    try? await Task.sleep(for: .milliseconds(5))
  }
}

@MainActor
@Suite struct RichStreamModelTests {
  @Test func firstVisibleTextPaintsImmediately() {
    let model = RichStreamModel(text: "Hello **world**", streaming: true)
    #expect(model.blocks == parsed("Hello **world**"))
    #expect(model.renders == 1)
    #expect(!model.isRendering)

    let blank = RichStreamModel(text: " \n", streaming: true)
    #expect(blank.blocks.isEmpty)
    blank.update(" \nHi", streaming: true)
    #expect(blank.blocks == parsed(" \nHi"))
  }

  @Test func burstsOfTokensCoalesceIntoOneOffMainRender() async {
    let model = RichStreamModel(text: "Start", streaming: true, interval: .milliseconds(20))
    var text = "Start"
    for index in 1...200 {
      text += " word\(index)"
      model.update(text, streaming: true)
    }
    #expect(model.shownText == "Start")
    #expect(model.renders == 1)
    await settle(model)
    #expect(model.shownText == text)
    #expect(model.blocks == parsed(text))
    #expect(model.renders == 2)
  }

  @Test func largeFirstPaintIsParsedOffTheMainThread() async {
    let text = (1...40).map { "Section \($0). " + prose }.joined(separator: "\n\n")
    #expect(text.utf8.count > RichStreamModel.firstPaintBytes)
    let model = RichStreamModel(text: text, streaming: true, interval: .milliseconds(20))
    #expect(model.blocks.isEmpty)
    #expect(model.isRendering)
    await settle(model)
    #expect(model.blocks == parsed(text))
  }

  @Test func stoppingCancelsPendingRenders() async {
    let model = RichStreamModel(text: "Start", streaming: true, interval: .milliseconds(20))
    model.update("Start and more", streaming: true)
    #expect(model.isRendering)
    model.update("Start and more, final", streaming: false)
    #expect(!model.isRendering)
    try? await Task.sleep(for: .milliseconds(80))
    #expect(model.renders == 1)
    #expect(model.shownText == "Start")
  }

  @Test func historyRowsDoNoStreamingWork() {
    let model = RichStreamModel(text: "Finished reply", streaming: false)
    #expect(model.renders == 0)
    #expect(!model.isRendering)
  }
}

@Suite struct RichPreparationTests {
  @MainActor @Test func coldLongDocumentDefersAndKeepsReferenceSemantics() async throws {
    let source = String(repeating: "[report][r] and `status`\n\n", count: 1_025)
      + "[r]: https://example.com/report"
    let worker = RichRenderWorker<String, Bool> { _ in Thread.isMainThread }
    #expect(await worker.render(source) == false)
    let cache = RichDocumentCache()
    #expect(cache.immediate(source) == nil)
    #expect(cache.immediate("short")?.blocks == parsed("short"))
    let document = try #require(await RichDocumentCache.worker.render(source))
    #expect(document.blocks.count == 1_025)
    #expect(document.blocks == parsed(source))
    #expect(RichDocumentCache.shared.immediate(source) == document)
  }

  @Test func equalRequestsShareOnePreparationAndCancelledConsumersSkipWork() async {
    final class Rendered: Sendable {}
    let cache = RichRenderCache<Rendered>(count: 8, bytes: 4096)
    let worker = RichRenderWorker<String, Rendered> { source in
      cache.value(Data(source.utf8)) { Rendered() }
    }
    async let first = worker.render("same")
    async let second = worker.render("same")
    let (a, b) = await (first, second)
    #expect(a != nil && a === b)
    let cancelled = await Task {
      withUnsafeCurrentTask { $0?.cancel() }
      return await worker.render("cancelled")
    }.value
    #expect(cancelled == nil)
    #expect(cache.cached(Data("cancelled".utf8)) == nil)
  }

  @MainActor @Test func finalPaintOnlyReusesTheExactLivePrefix() {
    let start = "**café**"
    let model = RichStreamModel(text: start, streaming: true)
    let final = start + String(repeating: "\n\nmore", count: 400)
    model.update(final, streaming: false)
    #expect(model.liveDocument(for: final)?.blocks == model.blocks)
    #expect(model.liveDocument(for: "**cafe\u{301}** and more") == nil)
    #expect(model.liveDocument(for: "Other message") == nil)
    #expect(model.liveDocument(for: "**caf") == nil)
  }

  @Test func highlightKeysIncludeExactCodeLanguageAndAppearance() async throws {
    let source = "let café = 42"
    let dark = RichHighlightRequest(code: source, language: "swift", dark: true)
    let light = RichHighlightRequest(code: source, language: "swift", dark: false)
    let literal = RichHighlightRequest(code: source, language: "text", dark: true)
    let decomposed = RichHighlightRequest(code: "let cafe\u{301} = 42", language: "swift", dark: true)
    #expect(dark != decomposed)
    let highlighted = try #require(await RichHighlightRequest.worker.render(dark))
    #expect(highlighted != (await RichHighlightRequest.worker.render(light)))
    #expect(highlighted != (await RichHighlightRequest.worker.render(literal)))
    let exact = try #require(await RichHighlightRequest.worker.render(decomposed))
    #expect(String(exact.characters).utf8.elementsEqual(decomposed.source.text.utf8))
  }

  @Test func watchUserMarkupIsInertAndUnrepresentableMathRemainsReadable() throws {
    let user = RichWatchPresentation(inert: true)
    let assistant = RichWatchPresentation(inert: false)
    let artifact = try #require(RichURLPolicy.artifact("refact://artifact/chat-1/plot.svg"))
    let inlines = RichInlineParser.parse("[web](https://example.com) [file](refact://artifact/chat-1/plot.svg)")
    #expect(user.inlines(inlines).runs.allSatisfy { $0.link == nil })
    #expect(assistant.inlines(inlines).runs.contains { $0.link != nil })
    #expect(user.graphic(artifact) == nil)
    #expect(user.graphic("https://example.com/image") == nil)
    #expect(assistant.graphic(artifact) == .artifact(artifact))
    for language in ["svg", "html", "mermaid"] {
      #expect(user.fence(language: language, closed: true) == .code)
      #expect(assistant.fence(language: language, closed: true) != .code)
      #expect(assistant.fence(language: language, closed: false) == .code)
    }
    #expect(RichTeXUnicode.watchText("x^2") == "x²")
    #expect(RichTeXUnicode.watchText(#"\frac{1}{2}"#) == #"\frac{1}{2}"#)
  }
}

@Suite struct RichStreamingCaretTests {
  @Test func caretFollowsTrailingParagraphsAndHeadingsOnly() throws {
    let url = try #require(URL(string: "https://example.com"))
    let block = RichBlock.paragraph([
      .text("Hi "), .code("x"), .strike([.text("old")]), .link(.external(url), [.text("link")]),
    ])
    let ghost = try #require(RichCaretGhost(block: block))
    let sizing = String(ghost.sizing.characters)
    #expect(String(ghost.caret.characters) == sizing + RichCaretGhost.caret)
    for run in ghost.sizing.runs {
      #expect(run.foregroundColor == .clear)
      #expect(run.backgroundColor == nil)
      #expect(run.link == nil)
      #expect(run.strikethroughStyle == nil)
    }
    #expect(ghost.caret.runs.reversed().first?.foregroundColor == .accentColor)
    #expect(ghost.font == nil)

    let heading = try #require(RichCaretGhost(block: .heading(level: 2, content: [.text("T")])))
    #expect(heading.font == RichAttributed.headingFont(2))

    #expect(RichCaretGhost(block: .code(language: "swift", code: "x", closed: false)) == nil)
    #expect(RichCaretGhost(block: .rule) == nil)
    #expect(
      RichCaretGhost(
        block: .list(RichList(ordered: false, start: 1, tight: true, items: []))) == nil)
  }

  @Test func everyLiveTailHasFeedback() {
    #expect(RichStreamIndicator(nil) == .edge)
    for source in ["```swift\nlet x", "```html\n<p>ok</p>\n```", "- pending", "> quote",
                   "| a | b |\n|---|---|", "---", "$$ x $$", "![pic](https://example.com)"] {
      #expect(RichStreamIndicator(parsed(source).last) == .edge, "\(source)")
    }
    if case .inline = RichStreamIndicator(parsed("**Next**").last) {
      return
    }
    Issue.record("Prose should return to the inline caret")
  }

  @Test func caretBlinksLikeTheWebAndHoldsStillWithReduceMotion() {
    let on = Date(timeIntervalSinceReferenceDate: 0.1)
    let off = Date(timeIntervalSinceReferenceDate: 0.7)
    let again = Date(timeIntervalSinceReferenceDate: 1.3)
    #expect(RichStreamingCaretStyle.opacity(at: on, reduceMotion: false) == 1)
    #expect(RichStreamingCaretStyle.opacity(at: off, reduceMotion: false) == 0.26)
    #expect(RichStreamingCaretStyle.opacity(at: again, reduceMotion: false) == 1)
    #expect(RichStreamingCaretStyle.opacity(at: off, reduceMotion: true) == 1)
  }
}
