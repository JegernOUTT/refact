import Foundation
import Testing

@testable import RefactKit

private func json(_ text: String) -> JSON {
  try! JSONDecoder().decode(JSON.self, from: Data(text.utf8))
}

private func row(_ id: String, _ status: String = "running", tty: Bool = true, preview: String = "zsh")
  -> String
{
  #"{"process_id":"\#(id)","status":"\#(status)","command_preview":"\#(preview)","created_at_ms":1,"tty":\#(tty),"service_name":null}"#
}

private func tab(_ id: String, _ status: TerminalStatus = .running) -> TerminalTab {
  TerminalTab(id: id, commandPreview: "zsh", status: status, tty: true)
}

@Suite struct TerminalModelsTests {
  @Test func listParsesRowsAndRejectsMalformedSnapshotsWholesale() throws {
    let list = try #require(
      TerminalWire.list(json(#"{"processes":[\#(row("a")),\#(row("b", "exited", tty: false))]}"#)))
    #expect(list.map(\.id) == ["a", "b"])
    #expect(list[1].status == .exited && !list[1].tty)
    #expect(TerminalWire.list(json(#"{"processes":[\#(row("a")),{"process_id":"b"}]}"#)) == nil)
    #expect(TerminalWire.list(json(#"{"processes":[\#(row("a", "paused"))]}"#)) == nil)
    #expect(TerminalWire.list(json(#"{"processes":{}}"#)) == nil)
    let negative = row("a").replacingOccurrences(of: #""created_at_ms":1"#, with: #""created_at_ms":-1"#)
    #expect(TerminalWire.list(json(#"{"processes":[\#(negative)]}"#)) == nil)
    let fractional = row("a").replacingOccurrences(of: #""service_name":null"#, with: #""service_name":null,"exit_code":1.5"#)
    #expect(TerminalWire.list(json(#"{"processes":[\#(fractional)]}"#)) == nil)
  }

  @Test func tabLabelsFallBackToShellAndTitleUsesShortID() {
    let blank = TerminalTab(id: "0123456789abcdef", commandPreview: "  ", status: .running, tty: true)
    #expect(blank.label == "shell")
    #expect(blank.title == "shell · 01234567")
  }

  @Test func applyContinuesRawOutputFromTheCursor() throws {
    let chunks = [
      TerminalChunk(seq: 0, stream: "combined", text: "hello ", offset: 6),
      TerminalChunk(seq: 6, stream: "combined", text: "wörld", offset: 12),
    ]
    #expect(TerminalWire.apply(.raw, cursor: 0, chunks, next: 12)?.map(\.text) == ["hello ", "wörld"])
    #expect(TerminalWire.apply(.raw, cursor: 6, chunks, next: 12)?.map(\.text) == ["wörld"])
    // Overlap trimmed on a UTF-8 boundary: "wö" is 3 bytes, leaving "rld".
    let trimmed = try #require(TerminalWire.apply(.raw, cursor: 9, chunks, next: 12))
    #expect(trimmed.map(\.text) == ["rld"])
    #expect(trimmed.first?.seq == 9)
    // Cursor inside "ö" (bytes 7..<9) cannot be cut safely.
    #expect(TerminalWire.apply(.raw, cursor: 8, chunks, next: 12) == nil)
    // A gap before the first chunk or short of `next` asks for a snapshot.
    #expect(TerminalWire.apply(.raw, cursor: 0, Array(chunks.dropFirst()), next: 12) == nil)
    #expect(TerminalWire.apply(.raw, cursor: 0, chunks, next: 20) == nil)
    // Raw chunks must carry offsets.
    #expect(TerminalWire.apply(.raw, cursor: 0, [TerminalChunk(seq: 0, stream: "stdout", text: "x", offset: nil)], next: 1) == nil)
    // Transcript mode counts chunks.
    let lines = [TerminalChunk(seq: 3, stream: "stdout", text: "a", offset: nil), TerminalChunk(seq: 4, stream: "stderr", text: "b", offset: nil)]
    #expect(TerminalWire.apply(.transcript, cursor: 4, lines, next: 5)?.map(\.text) == ["b"])
  }

  @Test func outputAndChunkValidation() {
    #expect(TerminalWire.output(json(#"{"mode":"raw","start":0,"next":1,"truncated":false,"chunks":[{"seq":0,"stream":"combined","text":"x","offset":1}]}"#)) != nil)
    #expect(TerminalWire.output(json(#"{"mode":"raw","start":2,"next":1,"truncated":false,"chunks":[]}"#)) == nil)
    #expect(TerminalWire.output(json(#"{"mode":"pty","start":0,"next":0,"truncated":false,"chunks":[]}"#)) == nil)
    #expect(TerminalWire.chunks(json(#"[{"seq":1,"stream":"combined","text":"x","offset":1}]"#)) == nil)
    #expect(TerminalWire.chunks(json(#"[{"seq":1,"stream":"tty","text":"x"}]"#)) == nil)
  }

  @Test func commandHeaderEscapesControlsAndExitNoticesMatchWeb() {
    #expect(TerminalWire.commandHeader("echo \u{1b}[31mhi\nls") == "$ echo \\x1b[31mhi\r\nls\r\n")
    #expect(TerminalWire.commandHeader("a\u{9b}b") == "$ a\\x9bb\r\n")
    #expect(TerminalWire.exitNotice(.exited, exitCode: 2) == "process exited with code 2")
    #expect(TerminalWire.exitNotice(.exited, exitCode: nil) == "process exited")
    #expect(TerminalWire.exitNotice(.killed, exitCode: 0) == "process killed")
    #expect(TerminalWire.exitNotice(.sandboxLauncherFailed, exitCode: nil) == "process failed")
    #expect(TerminalWire.exitNotice(.timedOut, exitCode: nil) == "process timed out")
  }

  @Test func addedSessionBecomesActiveAndFinishedOrClosedOnesStayClosed() {
    var tabs = TerminalTabs()
    tabs.added(tab("a"))
    tabs.added(tab("b"))
    #expect(tabs.activeID == "b")
    tabs.removed("b")
    #expect(tabs.tabs.map(\.id) == ["a"] && tabs.activeID == "a")
    tabs.added(tab("b"))
    #expect(tabs.tabs.map(\.id) == ["a"], "a recently closed process never comes back")
    tabs.added(tab("c", .exited))
    #expect(tabs.tabs.map(\.id) == ["a"] && tabs.recentlyClosed.contains("c"))
  }

  @Test func reattachKeepsActiveLocalSpawnsAndDropsVanishedListedSessions() {
    var tabs = TerminalTabs()
    tabs.reattached([tab("a"), tab("b")])
    #expect(tabs.activeID == "a")
    tabs.activate("b")
    tabs.activate("missing")
    #expect(tabs.activeID == "b")
    tabs.added(tab("local"))
    tabs.reattached([tab("a"), tab("b"), tab("z", .exited)])
    #expect(tabs.tabs.map(\.id) == ["a", "b", "local"], "spawned but not yet listed stays")
    #expect(tabs.activeID == "local")
    tabs.reattached([tab("a"), tab("local")])
    #expect(tabs.tabs.map(\.id) == ["a", "local"], "b vanished from the list")
    tabs.reattached([tab("a")])
    #expect(tabs.tabs.map(\.id) == ["a"] && tabs.activeID == "a")
    #expect(tabs.runningCount == 1)
  }

  @Test func closingTheActiveTabSelectsItsNeighbourAndRecentlyClosedIsBounded() {
    var tabs = TerminalTabs()
    for id in ["a", "b", "c"] { tabs.added(tab(id)) }
    tabs.activate("b")
    tabs.statusChanged("b", .killed)
    #expect(tabs.tabs.map(\.id) == ["a", "c"] && tabs.activeID == "c")
    tabs.statusChanged("c", .starting)
    #expect(tabs.tabs.last?.status == .starting)
    tabs.removed("c")
    #expect(tabs.activeID == "a")
    for i in 0..<(TerminalTabs.maxRecentlyClosed + 10) { tabs.removed("x\(i)") }
    #expect(tabs.recentlyClosed.count == TerminalTabs.maxRecentlyClosed)
  }
}

@Suite struct TerminalScreenTests {
  @Test func dropsColorsTitlesAndSequencesSplitAcrossWrites() {
    var screen = TerminalScreen()
    screen.write("\u{1b}]0;user@host\u{07}\u{1b}[1;32mok\u{1b}[0m done\u{1b}[?2004h\r\n")
    screen.write("a\u{1b}[")
    screen.write("31mb\u{1b}]8;;https://x\u{1b}\\link\u{1b}]8;;\u{1b}\\\u{1b}(Bc")
    #expect(screen.allLines == ["ok done", "ablinkc"])
  }

  @Test func carriageReturnBackspaceAndEraseRewriteTheLine() {
    var screen = TerminalScreen()
    screen.write("progress 10%\rprogress 99%\r\n")
    screen.write("abc\u{08}\u{08}X\n")
    screen.write("hello world\r\u{1b}[6C\u{1b}[K!\n")
    screen.write("tab\tx\u{1b}[2K\rnew\u{1b}[1Gz")
    #expect(screen.allLines == ["progress 99%", "aXc", "hello !", "zew"])
  }

  @Test func clearScreenAndNoticesAreLiteral() {
    var screen = TerminalScreen()
    screen.write("old\r\nline\r\n\u{1b}[H\u{1b}[2J$ ")
    #expect(screen.allLines == ["$ "])
    #expect(screen.droppedLines == 2)
    screen.notice("[process exited \u{1b}[31m]")
    #expect(screen.allLines == ["$ ", "[process exited [31m]", ""])
  }

  @Test func outputIsBoundedByLinesAndColumns() {
    var screen = TerminalScreen(maxLines: 3, maxColumns: 8)
    for i in 0..<10 { screen.write("line \(i)\n") }
    #expect(screen.allLines == ["line 8", "line 9", ""])
    #expect(screen.droppedLines == 8)
    var wide = TerminalScreen(maxLines: 10, maxColumns: 8)
    wide.write(String(repeating: "x", count: 20))
    #expect(wide.allLines == ["xxxxxxxx", "xxxxxxxx", "xxxx"])
    var junk = TerminalScreen()
    junk.write("\u{1b}[" + String(repeating: "9", count: 500) + "after")
    #expect(!junk.text.contains("999"), "overlong sequences are abandoned without echoing them")
  }

  @Test func gridFitUsesMonospacedCells() throws {
    let grid = try #require(TerminalGrid.fit(width: 720, height: 300))
    #expect(grid.cols == 100 && grid.rows == 20)
    #expect(TerminalGrid.fit(width: 10, height: 300) == nil)
    #expect(TerminalGrid.fit(width: .infinity, height: 300) == nil)
  }
}
