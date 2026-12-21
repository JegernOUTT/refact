import Foundation
import Testing

@testable import RefactKit

struct FilesSyntaxTests {
  private func kinds(_ tokens: [FilesSyntaxToken]) -> [String] {
    tokens.map { "\($0.kind.map { "\($0)" } ?? "plain"):\($0.text)" }
  }

  @Test func highlightsRustKeywordsStringsAndComments() {
    let lines = FilesSyntax.highlight("fn main() { let s = \"hi\"; } // done", language: "rust")
    #expect(kinds(lines[0]) == ["keyword:fn", "plain: main() { ", "keyword:let", "plain: s = ", "string:\"hi\"", "plain:; } ", "comment:// done"])
  }

  @Test func carriesBlockCommentsAndTripleQuotesAcrossLines() {
    let swift = FilesSyntax.highlight("/* a\nb */ let x = 1", language: "swift")
    #expect(kinds(swift[0]) == ["comment:/* a"])
    #expect(kinds(swift[1]) == ["comment:b */", "plain: ", "keyword:let", "plain: x = ", "number:1"])
    let quotes = FilesSyntax.tripleSingle
    let python = FilesSyntax.highlight("x = \(quotes)doc\nstill\(quotes)\nreturn", language: "python")
    #expect(python[1].first?.kind == .string)
    #expect(python[2].first == FilesSyntaxToken(text: "return", kind: .keyword))
  }

  @Test func preservesTextAndLineCount() {
    let text = "a\r\nb\n\nc\n"
    #expect(FilesSyntax.highlight(text, language: "plaintext").count == 5)
    #expect(FilesSyntax.lines(text) == ["a", "b", "", "c", ""])
    let source = "struct Ünï { var x = \"é\" }"
    #expect(FilesSyntax.highlight(source, language: "swift")[0].map(\.text).joined() == source)
  }

  @Test func skipsHighlightingLargeOrUnknownFiles() {
    #expect(!FilesSyntax.shouldHighlight("x", language: nil))
    #expect(!FilesSyntax.shouldHighlight(String(repeating: "a\n", count: 20_001), language: "rust"))
    #expect(FilesSyntax.shouldHighlight("let x", language: "typescriptreact"))
  }
}

struct FilesDelimitedTests {
  @Test func parsesQuotedFields() {
    let rows = FilesDelimited.parse("a,\"b,c\",\"say \"\"hi\"\"\"\n1,\"multi\nline\",3\n", delimiter: ",")
    #expect(rows == [["a", "b,c", "say \"hi\""], ["1", "multi\nline", "3"]])
    #expect(FilesDelimited.parse("x\ty\n1\t2", delimiter: "\t") == [["x", "y"], ["1", "2"]])
    #expect(FilesDelimited.parse("a,b\r\nc,d\r\n", delimiter: ",") == [["a", "b"], ["c", "d"]])
  }

  @Test func columnNamesAndFiltering() {
    #expect([0, 25, 26, 27, 701].map(FilesDelimited.columnName) == ["A", "Z", "AA", "AB", "ZZ"])
    let rows = [["name", "n"], ["b", "10"], ["a", "9"], ["c", "x"]]
    #expect(FilesDelimited.visibleRows(rows, header: true, filter: "", column: nil, sort: .init(column: 1, ascending: true)) == [2, 1, 3])
    #expect(FilesDelimited.visibleRows(rows, header: false, filter: "A", column: 0, sort: nil) == [0, 2])
  }
}

struct FilesMarkdownTests {
  @Test func buildsBlocksAndDropsUnsafeLinks() {
    let blocks = FilesMarkdown.blocks("# Title\n\nSome *text* [ok](https://example.com) [bad](file:///etc/passwd)\n\n- one\n- two\n\n```swift\nlet x = 1\n```\n")
    let kinds = blocks.map(\.kind)
    #expect(kinds.first == .heading(1))
    #expect(kinds.contains(.listItem(marker: "•", depth: 0)))
    #expect(kinds.contains(.code(language: "swift")))
    let paragraph = blocks.first { $0.kind == .paragraph }
    let links = paragraph?.content.runs.compactMap(\.link) ?? []
    #expect(links == [URL(string: "https://example.com")!])
    let code = blocks.first {
      if case .code = $0.kind { return true }
      return false
    }
    #expect(code.map { String($0.content.characters) } == "let x = 1")
  }

  @Test func orderedListsAndTables() {
    let blocks = FilesMarkdown.blocks("1. first\n2. second\n\n| a | b |\n|---|---|\n| 1 | 2 |\n")
    #expect(blocks.contains { $0.kind == .listItem(marker: "2.", depth: 0) })
    let table = blocks.compactMap { block -> [[String]]? in
      if case .table(let rows, _) = block.kind { return rows.map { $0.map { String($0.characters) } } }
      return nil
    }.first
    #expect(table == [["a", "b"], ["1", "2"]])
  }
}
