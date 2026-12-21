import Foundation
import Testing

@testable import RefactKit

@Suite struct TerminalReplayTests {
  @Test func appendsIncrementallyFromCursor() {
    var replay = TerminalReplay()
    #expect(replay.since(nil) == .reset(""))
    replay.append("a")
    replay.append("")
    replay.append("\u{1b}[31mb")
    let first = replay.since(nil)
    #expect(first == .reset("a\u{1b}[31mb"))
    let cursor = replay.end
    #expect(replay.since(cursor) == nil)
    replay.append("c")
    #expect(replay.since(cursor) == .append("c"))
  }

  @Test func trimsWholePiecesAndMarksTheReset() {
    var replay = TerminalReplay(limit: 1_024)
    let old = replay.end
    replay.append(String(repeating: "x", count: 1_000))
    replay.append(String(repeating: "y", count: 100))
    #expect(replay.start == 1)
    #expect(replay.bytes == 100)
    #expect(replay.since(old) == .reset(TerminalReplay.trimmedNotice + String(repeating: "y", count: 100)))
  }

  @Test func clearStartsANewEpoch() {
    var replay = TerminalReplay()
    replay.append("old")
    let cursor = replay.end
    replay.clear()
    replay.append("new")
    #expect(replay.since(cursor) == .reset("new"))
  }
}

@Suite struct TerminalFitTests {
  @Test func fitsLikeAddonFit() {
    let grid = TerminalFit.grid(width: 600, height: 300, cellWidth: 7.2, cellHeight: 14.4)
    #expect(grid?.cols == 81)
    #expect(grid?.rows == 20)
    #expect(TerminalFit.grid(width: 600, height: 300, cellWidth: 6, cellHeight: 15, scrollbar: 0)?.cols == 100)
  }

  @Test func rejectsUnmeasuredOrTinyAreas() {
    #expect(TerminalFit.grid(width: 600, height: 300, cellWidth: 0, cellHeight: 14) == nil)
    #expect(TerminalFit.grid(width: .nan, height: 300, cellWidth: 7, cellHeight: 14) == nil)
    #expect(TerminalFit.grid(width: 20, height: 300, cellWidth: 7, cellHeight: 14) == nil)
    #expect(TerminalFit.grid(width: 600, height: 5, cellWidth: 7, cellHeight: 14) == nil)
  }

  @Test func clampsToTheEngineLimit() {
    let grid = TerminalFit.grid(width: 1e7, height: 1e7, cellWidth: 1, cellHeight: 1)
    #expect(grid?.rows == TerminalAPI.maxDimension)
    #expect(grid?.cols == TerminalAPI.maxDimension)
  }
}

@Suite struct TerminalBridgeMessageTests {
  @Test func parsesKnownMessages() {
    #expect(TerminalBridgeMessage.parse(["type": "ready"]) == .ready)
    #expect(TerminalBridgeMessage.parse(["type": "find"]) == .find)
    #expect(TerminalBridgeMessage.parse(["type": "data", "data": "ls\r"]) == .data("ls\r"))
    #expect(
      TerminalBridgeMessage.parse(["type": "metrics", "width": 600, "height": 300.5, "cellWidth": 7.2, "cellHeight": 14])
        == .metrics(width: 600, height: 300.5, cellWidth: 7.2, cellHeight: 14))
    #expect(TerminalBridgeMessage.parse(["type": "results", "index": -1, "count": 0]) == .results(index: -1, count: 0))
    #expect(TerminalBridgeMessage.parse(["type": "error", "message": "boom"]) == .failed("boom"))
  }

  @Test func rejectsMalformedOrOversizedMessages() {
    #expect(TerminalBridgeMessage.parse("ready") == nil)
    #expect(TerminalBridgeMessage.parse(["type": "navigate", "url": "https://example.com"]) == nil)
    #expect(TerminalBridgeMessage.parse(["type": "data", "data": ""]) == nil)
    #expect(TerminalBridgeMessage.parse(["type": "data", "data": 42]) == nil)
    let huge = String(repeating: "a", count: TerminalBridgeMessage.maxDataLength + 1)
    #expect(TerminalBridgeMessage.parse(["type": "data", "data": huge]) == nil)
    #expect(TerminalBridgeMessage.parse(["type": "metrics", "width": true, "height": 1, "cellWidth": 1, "cellHeight": 1]) == nil)
    #expect(TerminalBridgeMessage.parse(["type": "metrics", "width": -1, "height": 1, "cellWidth": 1, "cellHeight": 1]) == nil)
    #expect(TerminalBridgeMessage.parse(["type": "results", "index": 1.5, "count": 2]) == nil)
  }
}

#if canImport(WebKit) && !os(watchOS)
  @Suite struct TerminalXtermDocumentTests {
    @Test func pageIsStaticAndLockedDown() {
      let html = TerminalXtermDocument.html(css: ".xterm{color:red}</style><script>alert(1)</script>")
      #expect(html.contains(TerminalXtermDocument.contentSecurityPolicy))
      #expect(TerminalXtermDocument.contentSecurityPolicy.contains("default-src 'none'"))
      #expect(!TerminalXtermDocument.contentSecurityPolicy.contains("script-src"))
      #expect(!html.contains("</style><script>"))
      #expect(html.contains(#"<div id="terminal"></div>"#))
    }

    @Test func bootstrapMirrorsTheWebSessionWithoutPrivileges() {
      let options = TerminalXtermDocument.options(readOnly: false, dark: true, mac: true, fontSize: 12)
      let script = TerminalXtermDocument.bootstrap(options: options)
      #expect(script.contains("scrollback: 5000"))
      #expect(script.contains("lineHeight: 1.2"))
      #expect(script.contains("disableStdin: true"))
      #expect(script.contains("linkHandler: { activate: function () {}"))
      #expect(script.contains("activeVersion = '11'"))
      for forbidden in ["ClipboardAddon", "WebLinksAddon", "WebglAddon", "FitAddon", "navigator.clipboard", "window.open", "innerHTML"] {
        #expect(!script.contains(forbidden), "\(forbidden)")
      }
      let object = try? JSONSerialization.jsonObject(with: Data(options.utf8)) as? [String: Any]
      #expect(object?["readOnly"] as? Bool == false)
      let theme = object?["theme"] as? [String: String]
      #expect(theme?["background"] == TerminalXtermDocument.Theme.dark.background)
      #expect(theme?["blue"] == TerminalXtermDocument.Theme.dark.accent)
    }

    @Test func loadsFlatBundleResources() throws {
      let dir = FileManager.default.temporaryDirectory.appendingPathComponent("xterm-\(UUID().uuidString)")
      try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
      defer { try? FileManager.default.removeItem(at: dir) }
      let missing = dir.appendingPathComponent("empty.bundle")
      try FileManager.default.createDirectory(at: missing, withIntermediateDirectories: true)
      let bundle = try #require(Bundle(url: missing))
      #expect(TerminalXtermResources.load(from: bundle) == nil)
      try "var Terminal;".write(to: dir.appendingPathComponent("xterm.js"), atomically: true, encoding: .utf8)
      try ".xterm{}".write(to: dir.appendingPathComponent("xterm.css"), atomically: true, encoding: .utf8)
      try "var SearchAddon;".write(to: dir.appendingPathComponent("addon-search.js"), atomically: true, encoding: .utf8)
      let populated = try #require(Bundle(url: dir))
      let loaded = try #require(TerminalXtermResources.load(from: populated))
      #expect(loaded.xterm == "var Terminal;")
      #expect(loaded.search == "var SearchAddon;")
      #expect(loaded.unicode11 == nil)
    }
  }
#endif

@MainActor private final class ReplayFeed: TerminalFeed {
  private var continuations: [String: AsyncThrowingStream<BusEvent, Error>.Continuation] = [:]

  private func open(_ key: String) -> AsyncThrowingStream<BusEvent, Error> {
    let (stream, continuation) = AsyncThrowingStream<BusEvent, Error>.makeStream()
    continuations[key] = continuation
    return stream
  }

  func list(chatID: String) -> AsyncThrowingStream<BusEvent, Error> { open("list") }
  func process(chatID: String, processID: String, mode: TerminalOutputMode) -> AsyncThrowingStream<BusEvent, Error> {
    open(processID)
  }
  func refreshList(chatID: String) {}
  func refreshProcess(chatID: String, processID: String, mode: TerminalOutputMode) {}
  func send(_ key: String, _ type: String, _ payload: JSON) {
    continuations[key]?.yield(BusEvent(type: type, payload: payload))
  }
}

private actor ReplayCommands: TerminalCommands {
  private(set) var calls: [String] = []
  func spawn(chatID: String, rows: Int, cols: Int) async throws -> TerminalSpawned {
    TerminalSpawned(id: "p1", status: .running, commandPreview: "zsh -l")
  }
  func kill(processID: String, chatID: String) async throws {}
  func resize(processID: String, chatID: String, rows: Int, cols: Int) async throws {
    calls.append("resize \(rows)x\(cols)")
  }
  func write(processID: String, chatID: String, chars: String) async throws { calls.append("stdin \(chars)") }
}

@MainActor @Suite struct TerminalControllerReplayTests {
  private func json(_ text: String) -> JSON { try! JSONDecoder().decode(JSON.self, from: Data(text.utf8)) }

  private func row(_ status: String = "running") -> String {
    #"{"process_id":"p1","status":"\#(status)","command_preview":"zsh -l","created_at_ms":5,"tty":true,"service_name":null,"exit_code":null}"#
  }

  private func chunk(_ seq: Int, _ text: String) -> String {
    let value = JSON.object([
      "seq": .number(Double(seq)), "stream": .string("combined"), "text": .string(text),
      "offset": .number(Double(seq + text.utf8.count)),
    ])
    return String(decoding: try! JSONEncoder().encode(value), as: UTF8.self)
  }

  private func settle(_ condition: @MainActor () async -> Bool) async -> Bool {
    for _ in 0..<2_000 {
      if await condition() { return true }
      await Task.yield()
    }
    return false
  }

  @Test func rawOutputIsRetainedForTheEmulatorAndKeystrokesFlowBack() async {
    let feed = ReplayFeed()
    let commands = ReplayCommands()
    let controller = TerminalController(chatID: "c1", commands: commands, feed: feed)
    controller.start()
    feed.send("list", "snapshot", json(#"{"processes":[\#(row())]}"#))
    controller.setExpanded(true)
    #expect(await settle { controller.attachedID == "p1" })
    let first = "\u{1b}[1;32mok\u{1b}[0m\r\n"
    feed.send(
      "p1", "snapshot",
      json(
        #"{"process":{"process_id":"p1","status":"running","command_preview":"zsh -l","created_at_ms":5,"tty":true,"service_name":null,"command":"zsh\u001b]0;x\u0007"},"output":{"mode":"raw","start":0,"next":\#(first.utf8.count),"truncated":false,"chunks":[\#(chunk(0, first))]}}"#
      ))
    #expect(await settle { controller.writable })
    let header = "\u{1b}[2m$ zsh\\x1b]0;x\\x07\u{1b}[22m\r\n"
    #expect(controller.activeReplay?.text == header + first)
    let cursor = controller.activeReplay?.end
    let next = "\u{1b}[2J\u{1b}[H$ "
    feed.send(
      "p1", "delta",
      json(#"{"type":"output","next":\#(first.utf8.count + next.utf8.count),"chunks":[\#(chunk(first.utf8.count, next))]}"#))
    #expect(await settle { controller.activeReplay?.since(cursor) == .append(next) })

    #expect(controller.send("l"))
    controller.resize(rows: 30, cols: 100)
    #expect(await settle {
      let calls = await commands.calls
      return calls.contains("stdin l") && calls.contains("resize 30x100")
    })
    controller.emulatorAttached()
    #expect(await settle { await commands.calls.filter { $0 == "resize 30x100" }.count == 2 })

    feed.send("p1", "delta", json(#"{"type":"status","process":\#(row("exited"))}"#))
    #expect(await settle { controller.replay("p1") == nil })
    controller.stop()
  }
}
