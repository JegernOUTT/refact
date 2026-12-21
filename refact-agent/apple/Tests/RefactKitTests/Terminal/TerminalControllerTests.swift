import Foundation
import Testing

@testable import RefactKit

/// Synthetic exec projections: no bus connection, no engine, no real process.
@MainActor private final class FakeTerminalFeed: TerminalFeed {
  private(set) var subscriptions: [String] = []
  private(set) var cancelled: [String] = []
  private(set) var refreshes: [String] = []
  private var continuations: [String: AsyncThrowingStream<BusEvent, Error>.Continuation] = [:]

  private func open(_ key: String) -> AsyncThrowingStream<BusEvent, Error> {
    subscriptions.append(key)
    let (stream, continuation) = AsyncThrowingStream<BusEvent, Error>.makeStream()
    continuation.onTermination = { [weak self] _ in
      Task { @MainActor in self?.cancelled.append(key) }
    }
    continuations[key] = continuation
    return stream
  }

  func list(chatID: String) -> AsyncThrowingStream<BusEvent, Error> { open("list:\(chatID)") }

  func process(chatID: String, processID: String, mode: TerminalOutputMode)
    -> AsyncThrowingStream<BusEvent, Error>
  {
    open("process:\(chatID):\(processID):\(mode.rawValue)")
  }

  func refreshList(chatID: String) { refreshes.append("list:\(chatID)") }

  func refreshProcess(chatID: String, processID: String, mode: TerminalOutputMode) {
    refreshes.append("process:\(chatID):\(processID):\(mode.rawValue)")
  }

  func send(_ key: String, _ type: String, _ payload: JSON) {
    continuations[key]?.yield(BusEvent(type: type, payload: payload))
  }

  func fail(_ key: String, _ error: Error) { continuations[key]?.finish(throwing: error) }
}

/// Records exec commands instead of sending them.
private actor FakeTerminalCommands: TerminalCommands {
  private(set) var calls: [String] = []
  private(set) var stdin: [String] = []
  var spawnError: Error?
  var writeError: Error?
  var nextID = "p1"

  func set(spawnError: Error? = nil, writeError: Error? = nil, nextID: String = "p1") {
    self.spawnError = spawnError
    self.writeError = writeError
    self.nextID = nextID
  }

  func spawn(chatID: String, rows: Int, cols: Int) async throws -> TerminalSpawned {
    calls.append("spawn \(chatID) \(rows)x\(cols)")
    if let spawnError { throw spawnError }
    return TerminalSpawned(id: nextID, status: .running, commandPreview: "zsh -l")
  }

  func kill(processID: String, chatID: String) async throws {
    calls.append("kill \(processID) \(chatID)")
  }

  func resize(processID: String, chatID: String, rows: Int, cols: Int) async throws {
    calls.append("resize \(processID) \(chatID) \(rows)x\(cols)")
  }

  func write(processID: String, chatID: String, chars: String) async throws {
    calls.append("stdin \(processID) \(chatID)")
    stdin.append(chars)
    if let writeError { throw writeError }
  }
}

private func json(_ text: String) -> JSON {
  try! JSONDecoder().decode(JSON.self, from: Data(text.utf8))
}

private func processRow(_ id: String, _ status: String = "running", exit: String = "null") -> String {
  #"{"process_id":"\#(id)","status":"\#(status)","command_preview":"zsh -l","created_at_ms":5,"tty":true,"service_name":null,"exit_code":\#(exit)}"#
}

private func listPayload(_ ids: String...) -> JSON {
  json(#"{"processes":[\#(ids.map { processRow($0) }.joined(separator: ","))]}"#)
}

private func snapshot(_ id: String, start: Int = 0, next: Int, chunks: String) -> JSON {
  json(
    #"{"process":{"process_id":"\#(id)","status":"running","command_preview":"zsh -l","created_at_ms":5,"tty":true,"service_name":null,"command":"zsh -l"},"output":{"mode":"raw","start":\#(start),"next":\#(next),"truncated":false,"chunks":[\#(chunks)]}}"#
  )
}

/// A raw chunk whose offset counts the UTF-8 bytes of the real text.
private func chunk(_ seq: Int, _ text: String) -> String {
  let value = JSON.object([
    "seq": .number(Double(seq)), "stream": .string("combined"), "text": .string(text),
    "offset": .number(Double(seq + text.utf8.count)),
  ])
  return String(decoding: try! JSONEncoder().encode(value), as: UTF8.self)
}

@MainActor private func eventually(_ condition: @MainActor () async -> Bool) async -> Bool {
  for _ in 0..<2_000 {
    if await condition() { return true }
    await Task.yield()
  }
  return await condition()
}

@MainActor @Suite struct TerminalControllerTests {
  let chat = "chat-1"
  private let feed = FakeTerminalFeed()
  private let commands = FakeTerminalCommands()
  var listKey: String { "list:\(chat)" }
  func processKey(_ id: String) -> String { "process:\(chat):\(id):raw" }

  func controller() -> TerminalController {
    TerminalController(chatID: chat, commands: commands, feed: feed)
  }

  /// Spawned, attached and admitted session `p1` with a prompt on screen.
  func running() async -> TerminalController {
    let c = controller()
    c.start()
    feed.send(listKey, "snapshot", listPayload())
    _ = await eventually { c.listState == .ready }
    await c.newSession()
    feed.send(processKey("p1"), "snapshot", snapshot("p1", next: 2, chunks: chunk(0, "$ ")))
    _ = await eventually { c.writable }
    return c
  }

  @Test func listSubscriptionTargetsTheChatAndNeverSpawnsByItself() async {
    let c = controller()
    c.start()
    #expect(feed.subscriptions == [listKey])
    #expect(c.listState == .loading)
    feed.send(listKey, "snapshot", listPayload("a", "b"))
    #expect(await eventually { c.tabs.tabs.map(\.id) == ["a", "b"] })
    #expect(c.tabs.activeID == "a" && c.tabs.runningCount == 2)
    #expect(!c.expanded)
    #expect(feed.subscriptions == [listKey], "collapsed drawer does not stream output")
    #expect(await commands.calls.isEmpty, "no command runs without an explicit New terminal")
  }

  @Test func invalidListSnapshotIsVisibleAndDeniedAccessDisablesTheDrawer() async {
    let c = controller()
    c.start()
    feed.send(listKey, "snapshot", json(#"{"processes":[{"process_id":1}]}"#))
    #expect(await eventually { c.listState == .failed("Invalid terminal sessions snapshot") })
    feed.fail(listKey, BusDenied(topic: "exec.list", code: "forbidden"))
    #expect(await eventually { c.disabledReason == "Your account cannot access this live view." })
    await c.newSession()
    #expect(await commands.calls.isEmpty)
  }

  @Test func newSessionSpawnsInTheChatAttachesAndStreamsOutput() async {
    let c = controller()
    c.start()
    await c.newSession()
    #expect(await commands.calls == ["spawn chat-1 24x80"])
    #expect(c.expanded && c.tabs.activeID == "p1" && c.active?.label == "zsh -l")
    #expect(feed.subscriptions.last == processKey("p1"))
    #expect(!c.writable && c.connecting, "input waits for the output snapshot")
    feed.send(processKey("p1"), "snapshot", snapshot("p1", next: 2, chunks: chunk(0, "$ ")))
    #expect(await eventually { c.writable })
    #expect(c.activeScreen?.allLines == ["$ zsh -l", "$ "])
    feed.send(processKey("p1"), "delta", json(#"{"type":"output","next":6,"chunks":[\#(chunk(2, "ls\r\n"))]}"#))
    #expect(await eventually { c.activeScreen?.allLines == ["$ zsh -l", "$ ls", ""] })
  }

  @Test func keyboardInputIsSentInOrderAndStopInterrupts() async {
    let c = await running()
    #expect(c.submit("ls -la"))
    #expect(c.send("\t"))
    #expect(c.interrupt())
    // Keystrokes may be coalesced like the web client, but never reordered or lost.
    #expect(await eventually { await commands.stdin.joined() == "ls -la\r\t\u{03}" })
    #expect(await commands.calls.dropFirst().allSatisfy { $0 == "stdin p1 chat-1" })
  }

  @Test func hidingKeepsTheSessionAndResumesFromTheCursor() async {
    let c = await running()
    c.setExpanded(false)
    #expect(await eventually { feed.cancelled.contains(processKey("p1")) })
    #expect(c.tabs.tabs.map(\.id) == ["p1"] && !c.writable)
    #expect(!(await commands.calls.contains { $0.hasPrefix("kill") }))
    c.setExpanded(true)
    #expect(feed.subscriptions.filter { $0 == processKey("p1") }.count == 2)
    // The server replays retained output; only bytes after the cursor are appended.
    feed.send(processKey("p1"), "snapshot", snapshot("p1", next: 6, chunks: [chunk(0, "$ "), chunk(2, "pwd\n")].joined(separator: ",")))
    #expect(await eventually { c.writable })
    #expect(c.activeScreen?.allLines == ["$ zsh -l", "$ pwd", ""])
  }

  @Test func outputGapsRequestASnapshotAndTrimmedHistoryIsMarked() async {
    let c = await running()
    feed.send(processKey("p1"), "delta", json(#"{"type":"output","next":12,"chunks":[\#(chunk(9, "abc"))]}"#))
    #expect(await eventually { feed.refreshes == [processKey("p1")] })
    feed.send(processKey("p1"), "snapshot", snapshot("p1", start: 9, next: 12, chunks: chunk(9, "abc")))
    #expect(await eventually { c.activeScreen?.allLines.last == "abc" })
    #expect(c.activeScreen?.allLines.contains("[earlier output was trimmed by the server]") == true)
    feed.send(processKey("p1"), "unavailable", json(#"{"code":"not_found","message":"gone"}"#))
    #expect(await eventually { c.sessionError == "Process output unavailable (not_found)" })
    #expect(!c.writable)
  }

  @Test func finishedSessionClosesItsTabWithANotice() async {
    let c = await running()
    feed.send(processKey("p1"), "delta", json(#"{"type":"status","process":\#(processRow("p1", "exited", exit: "3"))}"#))
    #expect(await eventually { c.tabs.tabs.isEmpty })
    #expect(c.notice == "zsh -l · p1: process exited with code 3")
    #expect(c.activeScreen == nil && !c.writable)
  }

  @Test func refusedSpawnShowsPolicyAndOtherFailuresStayVisible() async {
    let c = controller()
    await commands.set(spawnError: TerminalFailure(message: "boom", status: 500))
    await c.newSession()
    #expect(c.error == "boom" && c.disabledReason == nil && c.tabs.tabs.isEmpty)
    await commands.set(spawnError: TerminalFailure(message: "Forbidden", status: 403))
    await c.newSession()
    #expect(c.disabledReason == TerminalController.policyMessage)
    await c.newSession()
    #expect(await commands.calls.count == 2, "a disabled drawer does not retry by itself")
  }

  @Test func unavailableCheckoutDoesNotDisableExistingTerminal() async {
    let c = await running()
    await commands.set(spawnError: TerminalFailure(message: "chat worktree is unavailable", status: 403))
    await c.newSession()
    #expect(c.error?.contains("worktree is unavailable") == true)
    #expect(c.disabledReason == nil)
    #expect(c.writable)
    #expect(c.listState == .ready)
    #expect(c.tabs.activeID == "p1")
  }

  @Test func refusedStdinStopsInputForThatSession() async {
    let c = await running()
    await commands.set(writeError: TerminalFailure(message: "process not found", status: 404))
    #expect(c.send("x"))
    #expect(await eventually { c.error == "process not found" })
    #expect(!c.writable)
    #expect(!c.send("y"))
  }

  @Test func resizeFollowsTheVisibleGridOnceAndOnlyForWritableSessions() async {
    let c = controller()
    c.resize(rows: 30, cols: 100)
    #expect(c.lastFitted == [30, 100])
    await c.newSession()
    #expect(await commands.calls == ["spawn chat-1 30x100"], "spawn uses the fitted grid")
    feed.send(processKey("p1"), "snapshot", snapshot("p1", next: 0, chunks: ""))
    #expect(await eventually { await commands.calls.contains("resize p1 chat-1 30x100") })
    c.resize(rows: 30, cols: 100)
    c.resize(rows: 31, cols: 100)
    #expect(await eventually { await commands.calls.contains("resize p1 chat-1 31x100") })
    for _ in 0..<50 { await Task.yield() }
    #expect(await commands.calls.filter { $0.hasPrefix("resize") }.count == 2)
  }

  @Test func closingARunningSessionKillsItInTheChat() async {
    let c = await running()
    await c.close("p1")
    #expect(await commands.calls.contains("kill p1 chat-1"))
    #expect(c.tabs.tabs.isEmpty && c.tabs.recentlyClosed == ["p1"])
    feed.send(listKey, "snapshot", listPayload("p1"))
    for _ in 0..<50 { await Task.yield() }
    #expect(c.tabs.tabs.isEmpty, "a closed session is not resurrected by a stale list")
  }

  @Test func selectingTheActiveTabCollapsesAndOtherTabsOpen() async {
    let c = controller()
    c.start()
    feed.send(listKey, "snapshot", listPayload("a", "b"))
    _ = await eventually { c.tabs.tabs.count == 2 }
    c.select("b")
    #expect(c.expanded && c.tabs.activeID == "b")
    #expect(feed.subscriptions.last == processKey("b"))
    c.select("b")
    #expect(!c.expanded)
    c.setHeight(10_000)
    #expect(c.height == TerminalController.maxHeight)
  }
}

@Suite struct TerminalServiceTests {
  let api = APIClient(baseURL: URL(string: "https://refact.invalid/p/proj/")!, token: "t")

  @Test func spawnBodyIsAnInteractivePTYWithIntegerDimensions() throws {
    let body = TerminalAPI.spawnBody(chatID: "c", rows: 24, cols: 5_000)
    let text = String(decoding: try JSONEncoder().encode(body), as: UTF8.self)
    #expect(text.contains(#""rows":24"#) && text.contains(#""cols":1000"#))
    #expect(body["pty"] == .bool(true) && body["chat_id"] == .string("c"))
    #expect(body["env"]["TERM"] == .string("xterm-256color"))
    #expect(body["command"] == .null, "never sends a command; the engine starts the user's shell")
  }

  @Test func processRequestsEncodeTheIDAndCarryTheChat() throws {
    let request = try api.request(
      TerminalAPI.processPath("a b", "kill"), method: "POST", query: ["chat_id": "chat 1"])
    #expect(request.url?.absoluteString == "https://refact.invalid/p/proj/v1/exec/a%20b/kill?chat_id=chat%201")
    #expect(throws: ClientIssue.path) {
      try api.request(TerminalAPI.processPath("../x", "kill"), method: "POST")
    }
    #expect(request.value(forHTTPHeaderField: "Authorization") == "Bearer t")
  }

  @Test func failuresPreferTheServerDetail() {
    let detail = TerminalFailure.from(HTTPFailure(status: 403, body: Data(#"{"detail":"exec disabled"}"#.utf8)))
    #expect(detail == TerminalFailure(message: "exec disabled", status: 403))
    #expect(detail.closesSession)
    let plain = TerminalFailure.from(HTTPFailure(status: 500, body: Data("broken".utf8)))
    #expect(plain.message == "broken" && !plain.closesSession)
    #expect(TerminalFailure.from(HTTPFailure(status: 502)).message == "Terminal request failed (HTTP 502)")
  }

  @Test func spawnResponseIsValidated() throws {
    let ok = try TerminalAPI.parseSpawned(json(#"{"process_id":"p","status":"running","command_preview":"zsh"}"#))
    #expect(ok == TerminalSpawned(id: "p", status: .running, commandPreview: "zsh"))
    #expect(throws: TerminalFailure.self) { try TerminalAPI.parseSpawned(json(#"{"process_id":"","status":"running"}"#)) }
    #expect(throws: TerminalFailure.self) { try TerminalAPI.parseSpawned(json(#"{"process_id":"p","status":"zombie"}"#)) }
  }

  @Test func membersDoNotGetTheDrawer() {
    let member = APIClient(
      baseURL: URL(string: "https://refact.invalid/p/proj/")!,
      account: json(#"{"mode":"on","caller":{"kind":"account","account":{"id":"u","username":"u","role":"user"}}}"#))
    let admin = APIClient(
      baseURL: URL(string: "https://refact.invalid/p/proj/")!,
      account: json(#"{"mode":"on","caller":{"kind":"account","account":{"id":"a","username":"a","role":"admin"}}}"#))
    #expect(!TerminalDrawer.isAvailable(for: member))
    #expect(TerminalDrawer.isAvailable(for: admin))
  }
}
