import Foundation
import Testing

@testable import RefactKit

private func blocks(_ markdown: String) -> [RichBlock] { RichMarkdown.parse(markdown).blocks }
private func inlines(_ markdown: String) -> [RichInline] {
  guard case .paragraph(let content)? = blocks(markdown).first else { return [] }
  return content
}

@Suite struct RichMarkdownBlockTests {
  @Test func headingsParagraphsAndRules() {
    #expect(
      blocks("# Title **bold** #\n\nText\n\n---\n\nSub\n===") == [
        .heading(level: 1, content: [.text("Title "), .strong([.text("bold")])]),
        .paragraph([.text("Text")]),
        .rule,
        .heading(level: 1, content: [.text("Sub")]),
      ])
    #expect(blocks("#5 not a heading") == [.paragraph([.text("#5 not a heading")])])
    #expect(blocks("Setext two\n---") == [.heading(level: 2, content: [.text("Setext two")])])
    #expect(blocks("* * *") == [.rule])
  }

  @Test func everyNewlineIsALineBreakLikeRemarkBreaks() {
    #expect(inlines("one  \ntwo\\\nthree\nfour") == [
      .text("one"), .lineBreak, .text("two"), .lineBreak, .text("three"), .lineBreak, .text("four"),
    ])
  }

  @Test func fencedCodeKeepsContentAndLanguage() {
    #expect(blocks("```Swift title=x\nlet a = 1\n\n  b\n```") == [.code(language: "swift", code: "let a = 1\n\n  b", closed: true)])
    #expect(blocks("~~~\n```\n~~~") == [.code(language: "", code: "```", closed: true)])
    #expect(blocks("  ```py\n  print(1)\n    x\n  ```") == [.code(language: "py", code: "print(1)\n  x", closed: true)])
    #expect(blocks("````md\n```\ninner\n```\n````") == [.code(language: "md", code: "```\ninner\n```", closed: true)])
    #expect(blocks("    indented code\n    more") == [.code(language: "", code: "indented code\nmore", closed: true)])
  }

  @Test func specialFencesRenderOnlyWhenClosed() {
    // Parity with maskIncompleteSpecialCodeFences (renderUtils.test.ts).
    let cases: [(String, RichFence)] = [
      ("```mermaid\nflowchart LR\nA --> B", .code),
      ("```html\n<div>", .code),
      ("```svg\n<svg>", .code),
      ("```MERMAID\nflowchart", .code),
      ("~~~html\n<div>", .code),
      ("```mermaid\nflowchart LR\nA --> B\n```", .mermaid),
      ("```python\nprint('hi')", .code),
      ("```html\n<div></div>\n```\nplain text after", .html),
      ("```svg\n<svg/>\n```", .svg),
      ("```HTML\n<p>x</p>\n```", .html),
    ]
    for (markdown, expected) in cases {
      guard case .code(let language, _, let closed)? = blocks(markdown).first else {
        Issue.record("no code block for \(markdown)")
        continue
      }
      #expect(RichFence.kind(language: language, closed: closed) == expected, "\(markdown)")
    }
    #expect(blocks("```html\n<div></div>\n```\nplain text after").last == .paragraph([.text("plain text after")]))
  }

  @Test func listsNestTasksAndLooseness() {
    let parsed = blocks("- one\n- two\n  - nested *a*\n- [x] done\n- [ ] open\n\n3. three\n4. four")
    #expect(parsed.count == 2)
    guard case .list(let bullets) = parsed[0], case .list(let ordered) = parsed[1] else {
      Issue.record("expected two lists")
      return
    }
    #expect(!bullets.ordered && bullets.tight)
    #expect(bullets.items.map(\.task) == [nil, nil, true, false])
    #expect(bullets.items[2].blocks == [.paragraph([.text("done")])])
    #expect(bullets.items[1].blocks.last == .list(RichList(ordered: false, start: 1, tight: true, items: [
      RichListItem(task: nil, blocks: [.paragraph([.text("nested "), .emphasis([.text("a")])])]),
    ])))
    #expect(ordered.ordered && ordered.start == 3 && ordered.items.count == 2)
    guard case .list(let loose)? = blocks("- a\n\n- b").first else {
      Issue.record("expected loose list")
      return
    }
    #expect(!loose.tight && loose.items.count == 2)
  }

  @Test func listItemsKeepFencesAndLazyLines() {
    guard case .list(let list)? = blocks("1. Run:\n   ```sh\n   make\n   ```\n2. Then\ncontinue").first else {
      Issue.record("expected list")
      return
    }
    #expect(list.items.count == 2)
    #expect(list.items[0].blocks == [.paragraph([.text("Run:")]), .code(language: "sh", code: "make", closed: true)])
    #expect(list.items[1].blocks == [.paragraph([.text("Then"), .lineBreak, .text("continue")])])
    #expect(blocks("- a\n* b").count == 2, "a different bullet starts a new list")
  }

  @Test func tablesAlignEscapeAndFitColumns() {
    let parsed = blocks("| A | B | C |\n|:--|:-:|--:|\n| a \\| b | **x** |\n| 1 | 2 | 3 | 4 |\n\nafter")
    guard case .table(let table)? = parsed.first else {
      Issue.record("expected table")
      return
    }
    #expect(table.alignments == [.left, .center, .right])
    #expect(table.header == [[.text("A")], [.text("B")], [.text("C")]])
    #expect(table.rows == [
      [[.text("a | b")], [.strong([.text("x")])], []],
      [[.text("1")], [.text("2")], [.text("3")]],
    ])
    #expect(parsed.last == .paragraph([.text("after")]))
    #expect(blocks("a | b\n--|--\n1 | 2").count == 1)
    #expect(blocks("| a | b |\n| -- |").first == .paragraph([.text("| a | b |"), .lineBreak, .text("| -- |")]))
  }

  @Test func watchTablesInsideListAndQuotePreserveOrder() {
    let parsed = blocks("- Results\n\n  | Job | Result |\n  | --- | --- |\n  | Watch | Loaded |\n\n> | A | B |\n> | --- | --- |\n> | 1 | 2 |")
    guard case .list = parsed.first else {
      Issue.record("expected list")
      return
    }
    #expect(RichSummary.tables(in: parsed).compactMap { $0.watchField(at: 1)?.value } == ["Loaded", "2"])
  }

  @Test func watchTableFieldsKeepFullValuesAndHeadersPastPreview() throws {
    let long = String(repeating: "long value ", count: 20) + "end"
    let parsed = blocks("| **Key** | |\n| -- | -- |\n| A | 1 |\n| B | 2 |\n| C | |\n| `D` | \(long) |")
    guard case .table(var table)? = parsed.first else {
      Issue.record("expected table")
      return
    }
    #expect(table.watchFieldCount == 8)
    #expect(table.watchField(at: 5)?.value == "")
    let key = try #require(table.watchField(at: 6))
    #expect(key.row == 3 && key.column == 0)
    #expect(key.name == "Key" && key.value == "D")
    let last = try #require(table.watchField(at: 7))
    #expect(last.name == "Column 2" && last.value == long)

    table.rows[3].removeLast()
    #expect(table.watchField(at: 7)?.value == "")
    table.rows.removeAll()
    #expect(table.watchField(at: 7) == nil)
    #expect(table.watchFieldCount == 2)
    let header = try #require(table.watchField(at: 0))
    #expect(header.name == "Key" && header.row == nil && header.value == nil)
    let empty = RichTable(alignments: [], header: [], rows: [])
    #expect(empty.watchField(at: 0) == nil)
  }

  @Test func quotesNestAndContinueLazily() {
    #expect(blocks("> quote\nlazy\n> > nested") == [
      .quote([.paragraph([.text("quote"), .lineBreak, .text("lazy")]), .quote([.paragraph([.text("nested")])])]),
    ])
  }

  @Test func displayMath() {
    #expect(blocks("$$\n\\int_0^1 x\\,dx\n$$") == [.math("\\int_0^1 x\\,dx")])
    #expect(blocks("$$E=mc^2$$") == [.math("E=mc^2")])
    #expect(blocks("\\[\na^2\n\\]") == [.math("a^2")])
  }

  @Test func artifactLinesBecomeCardsAndImagesBecomeBlocks() {
    let parsed = blocks("""
      Chart:
      ![plot](refact://artifact/chat-1/plots/a%20b.png)

      [Report](refact://artifact/chat-1/report.html)
      See [data](refact://artifact/chat-1/x.csv) here.

      - [Item](refact://artifact/chat-1/item.md)
      """)
    let artifact = { (path: String) in RichArtifactLink(chatID: "chat-1", relPath: path) }
    #expect(parsed[0] == .paragraph([.text("Chart:")]))
    #expect(parsed[1] == .image(alt: "plot", source: "refact://artifact/chat-1/plots/a%20b.png", link: nil))
    #expect(parsed[2] == .artifact(artifact("report.html"), title: "Report"))
    #expect(parsed[3] == .paragraph([.text("See "), .link(.artifact(artifact("x.csv")), [.text("data")]), .text(" here.")]))
    #expect(parsed[4] == .list(RichList(ordered: false, start: 1, tight: true, items: [
      RichListItem(task: nil, blocks: [.artifact(artifact("item.md"), title: "Item")]),
    ])))
  }

  @Test func linkedImageKeepsItsTarget() {
    #expect(blocks("[![alt](https://e.com/i.png)](https://e.com)") == [
      .image(alt: "alt", source: "https://e.com/i.png", link: .external(URL(string: "https://e.com")!)),
    ])
  }

  @Test func referenceDefinitionsAreConsumed() {
    #expect(blocks("[ref link][r] and [R]\n\n[r]: <https://ref.example> \"Title\"") == [
      .paragraph([
        .link(.external(URL(string: "https://ref.example")!), [.text("ref link")]), .text(" and "),
        .link(.external(URL(string: "https://ref.example")!), [.text("R")]),
      ]),
    ])
  }

  @Test func oversizedInputIsCutVisibly() {
    let huge = String(repeating: "a", count: RichMarkdown.maxCharacters + 10)
    let parsed = blocks(huge)
    #expect(parsed.last == .paragraph([.emphasis([.text("Message truncated for display.")])]))
  }

  @Test func pathologicalInputStaysBounded() {
    let clock = ContinuousClock()
    let elapsed = clock.measure {
      _ = RichMarkdown.parse(String(repeating: "*a ", count: 20_000) + String(repeating: "[", count: 5_000))
      _ = RichMarkdown.parse(String(repeating: "> ", count: 200) + "deep")
      _ = RichMarkdown.parse(String(repeating: "`", count: 3_000))
      _ = RichMarkdown.parse(String(repeating: "[x ", count: 60_000))
      _ = RichMarkdown.parse((1...3_000).map { String(repeating: "`", count: $0 % 7 + 1) + "a" }.joined())
      _ = RichMarkdown.parse(String(repeating: "a*b_", count: 40_000))
      _ = RichMarkdown.parse(String(repeating: "a", count: 100_000) + String(repeating: "@b", count: 5_000))
    }
    #expect(elapsed < .seconds(15), "took \(elapsed)")
  }

  @Test func nestedLinkTextIsDepthCapped() {
    let deep = String(repeating: "![", count: 40) + "x" + String(repeating: "](https://e.com/i.png)", count: 40)
    let parsed = RichInlineParser.parse(deep)
    #expect(!parsed.isEmpty)
    func depth(_ inlines: [RichInline]) -> Int {
      inlines.map { inline -> Int in
        switch inline {
        case .link(_, let c), .emphasis(let c), .strong(let c), .strike(let c): return 1 + depth(c)
        default: return 0
        }
      }.max() ?? 0
    }
    #expect(depth(RichInlineParser.parse(String(repeating: "[", count: 30) + "x" + String(repeating: "](https://e.com)", count: 30))) <= 1)
  }

  @Test func unmatchedBracketsAndBackticksStayLiteral() {
    #expect(RichInlineParser.parse("[ [a](https://b.c) ] [") == [
      .text("[ "), .link(.external(URL(string: "https://b.c")!), [.text("a")]), .text(" ] ["),
    ])
    #expect(RichInlineParser.parse("``a`b`") == [.text("``a"), .code("b")])
    // Backslashes are literal inside code spans, so a Windows path may end with one.
    #expect(RichInlineParser.parse("`C:\\Users\\` ok") == [.code("C:\\Users\\"), .text(" ok")])
    // An escaped backtick can't open a span.
    #expect(RichInlineParser.parse("\\`not code`") == [.text("`not code`")])
  }

  @Test func streamingParseCostIsLinear() {
    var chunk = "## Section\nSome **bold** text with `code`, a [link](https://e.com) and $x$.\n\n"
    chunk += "- item one\n- item two\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n```swift\nlet x = 1\n```\n\n"
    let message = String(repeating: chunk, count: 300)
    let clock = ContinuousClock()
    let elapsed = clock.measure { _ = RichMarkdown.parse(message) }
    #expect(message.utf8.count > 40_000)
    #expect(elapsed < .seconds(2), "\(message.utf8.count) bytes took \(elapsed)")
  }
}

@Suite struct RichMarkdownInlineTests {
  @Test func emphasisFollowsFlankingRules() {
    #expect(inlines("*a* **b** ***c*** _d_ __e__ ~~f~~ ~g~") == [
      .emphasis([.text("a")]), .text(" "), .strong([.text("b")]), .text(" "),
      .emphasis([.strong([.text("c")])]), .text(" "), .emphasis([.text("d")]), .text(" "),
      .strong([.text("e")]), .text(" "), .strike([.text("f")]), .text(" "), .strike([.text("g")]),
    ])
    #expect(inlines("snake_case_name and 2 * 3 and **open") == [.text("snake_case_name and 2 * 3 and **open")])
    #expect(inlines("x ~~~not strike~~~") == [.text("x ~~~not strike~~~")])
    // At the start of a line `~~~` opens a code fence (tilde info may hold tildes).
    #expect(blocks("~~~not strike~~~") == [.code(language: "not", code: "", closed: false)])
    #expect(inlines("**bold *nested* text**") == [.strong([.text("bold "), .emphasis([.text("nested")]), .text(" text")])])
  }

  @Test func codeSpansAreLiteral() {
    #expect(inlines("`a *b*` `` c`d `` `open") == [.code("a *b*"), .text(" "), .code("c`d"), .text(" `open")])
  }

  @Test func escapesAndEntities() {
    #expect(inlines("\\*no\\* &amp; &copy; &#x1F600; &#0; &bogus;") == [.text("*no* & © 😀 \u{FFFD} &bogus;")])
  }

  @Test func rawHTMLStaysLiteralExceptBreaks() {
    #expect(inlines("a<br>b<br/>c <div>raw</div> Vec<String>") == [
      .text("a"), .lineBreak, .text("b"), .lineBreak, .text("c <div>raw</div> Vec<String>"),
    ])
  }

  @Test func mathKeepsPricesAsText() {
    #expect(inlines("Prices $5 and $10, $x^2$, \\(a+b\\), $$E$$") == [
      .text("Prices $5 and $10, "), .math("x^2"), .text(", "), .math("a+b"), .text(", "), .math("E"),
    ])
  }

  @Test func autolinkLiteralsTrimTrailingPunctuation() {
    #expect(inlines("Visit https://example.com/a_(b)?q=1. Or www.test.org, mail me@host.dev!") == [
      .text("Visit "),
      .link(.external(URL(string: "https://example.com/a_(b)?q=1")!), [.text("https://example.com/a_(b)?q=1")]),
      .text(". Or "),
      .link(.external(URL(string: "http://www.test.org")!), [.text("www.test.org")]),
      .text(", mail "),
      .link(.external(URL(string: "mailto:me@host.dev")!), [.text("me@host.dev")]),
      .text("!"),
    ])
    #expect(inlines("(see https://e.com)") == [
      .text("(see "), .link(.external(URL(string: "https://e.com")!), [.text("https://e.com")]), .text(")"),
    ])
    #expect(inlines("nothttps://e.com") == [.text("nothttps://e.com")])
  }

  @Test func angleAutolinks() {
    #expect(inlines("<https://auto.link/x> <a@b.co> <javascript:alert(1)>") == [
      .link(.external(URL(string: "https://auto.link/x")!), [.text("https://auto.link/x")]), .text(" "),
      .link(.external(URL(string: "mailto:a@b.co")!), [.text("a@b.co")]), .text(" "),
      .link(nil, [.text("javascript:alert(1)")]),
    ])
  }

  @Test func inlineLinksAndImages() {
    #expect(RichInlineParser.parse("[a *b*](https://x.y/p \"t\") ![i](<data:image/png;base64,AAAA>)") == [
      .link(.external(URL(string: "https://x.y/p")!), [.text("a "), .emphasis([.text("b")])]), .text(" "),
      .image(alt: "i", source: "data:image/png;base64,AAAA"),
    ])
    // Paragraph images become their own blocks.
    #expect(blocks("[a](https://x.y) ![i](<data:image/png;base64,AAAA>)") == [
      .paragraph([.link(.external(URL(string: "https://x.y")!), [.text("a")])]),
      .image(alt: "i", source: "data:image/png;base64,AAAA", link: nil),
    ])
    #expect(inlines("[outer [inner](https://a.b)](https://c.d)") == [
      .link(.external(URL(string: "https://c.d")!), [.text("outer [inner](https://a.b)")]),
    ])
    #expect(inlines("[not a link] and [^1]") == [.text("[not a link] and [^1]")])
  }

  @Test func unsafeLinkTargetsKeepOnlyText() {
    for href in ["javascript:alert(1)", "JaVaScRiPt:alert(1)", "file:///etc/passwd", "data:text/html,x", "vbscript:x", "foo.md", "/abs", "#anchor", "custom:thing", "refact://artifact/../x"] {
      #expect(inlines("[t](\(href))") == [.link(nil, [.text("t")])], "\(href)")
    }
  }
}
