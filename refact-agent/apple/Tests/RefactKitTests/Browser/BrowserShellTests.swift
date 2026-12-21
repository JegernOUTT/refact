import Foundation
import Testing
import UniformTypeIdentifiers

@testable import RefactKit

private func json(_ text: String) throws -> JSON {
  try JSONDecoder().decode(JSON.self, from: Data(text.utf8))
}

private let security = #"{"level":"secure","cert_checks":"on","mixed_content":false,"source":"visible_state"}"#
private let owner = #"{"name":null,"opened_by_chat":"c1","last_chat":null}"#

private func tabJSON(_ id: String, agent: String = "null", dialog: String = "null", chooser: String = "null") -> String {
  """
  {"tab_id":"\(id)","url":"https://example.com/","title":"Example","favicon_rev":null,"loading":false,
  "progress":1,"can_go_back":false,"can_go_forward":false,"security":\(security),"crashed":false,
  "opener_tab_id":null,"initiator":"user","owner":\(owner),"agent_access":"shared","zoom":1,
  "agent":\(agent),"dialog":\(dialog),"chooser":\(chooser),"auth":null}
  """
}

private func envelope(_ type: String, seq: Int, runtime: String? = "r1", epoch: Int = 1, _ body: String = "") throws
  -> ShellEnvelope
{
  let runtimeJSON = runtime.map { "\"\($0)\"" } ?? "null"
  let extra = body.isEmpty ? "" : ",\(body)"
  let raw = try json(#"{"v":1,"runtime_id":\#(runtimeJSON),"epoch":\#(epoch),"seq":\#(seq),"type":"\#(type)"\#(extra)}"#)
  return try #require(ShellEnvelope(json: raw), "envelope \(type) should parse")
}

private func snapshot(seq: Int = 10, tabs: [String] = ["t1"], epoch: Int = 1) throws -> ShellEnvelope {
  try envelope("snapshot", seq: seq, epoch: epoch, #""tabs":[\#(tabs.map { tabJSON($0) }.joined(separator: ","))],"downloads":[]"#)
}

private let dialogJSON =
  #"{"dialog_id":"d1","kind":"prompt","message":"Name?","default_prompt":"Ann","frame_origin":"https://example.com","during_agent":false,"opened_ms":5}"#

@Suite("Browser shell envelopes")
struct BrowserShellEnvelopeTests {
  @Test func parsesSnapshotTabsWithPendingPrompts() throws {
    let event = try envelope(
      "snapshot", seq: 3, #""tabs":[\#(tabJSON("t1", dialog: dialogJSON))],"downloads":[]"#)
    guard case .snapshot(let tabs, let downloads) = event.event else {
      Issue.record("expected a snapshot")
      return
    }
    #expect(downloads.isEmpty)
    #expect(tabs.first?.dialog?.kind == .prompt)
    #expect(tabs.first?.dialog?.defaultPrompt == "Ann")
    #expect(tabs.first?.security.level == .secure)
    #expect(tabs.first?.owner.openedByChat == "c1")
  }

  @Test func rejectsWhatTheWebRejects() throws {
    let missingField = tabJSON("t1").replacingOccurrences(of: #""crashed":false,"#, with: "")
    #expect(ShellEnvelope(json: try json(#"{"v":1,"runtime_id":"r1","epoch":1,"seq":1,"type":"snapshot","tabs":[\#(missingField)],"downloads":[]}"#)) == nil)
    #expect(ShellEnvelope(json: try json(#"{"v":2,"runtime_id":"r1","epoch":1,"seq":1,"type":"resync"}"#)) == nil)
    #expect(ShellEnvelope(json: try json(#"{"v":1,"runtime_id":"","epoch":1,"seq":1,"type":"resync"}"#)) == nil)
    #expect(ShellEnvelope(json: try json(#"{"v":1,"runtime_id":"r1","epoch":-1,"seq":1,"type":"resync"}"#)) == nil)
    #expect(ShellEnvelope(json: try json(#"{"v":1,"runtime_id":"r1","epoch":1,"seq":1,"type":"tab_closed","tab_id":"t1","reason":"bored"}"#)) == nil)
    #expect(ShellEnvelope(json: try json(#"{"v":1,"runtime_id":"r1","epoch":1,"seq":1,"type":"tab_updated","tab_id":"t1","patch":{"progress":2}}"#)) == nil)
    #expect(ShellEnvelope(json: try json(#"{"v":1,"runtime_id":"r1","epoch":1,"seq":1,"type":"agent_activity","tab_id":"t1","chat_id":"c","root_chat_id":null,"batch_id":"b","phase":"step","step":null}"#)) == nil)
  }

  @Test func unknownTypesAreKeptAsUnknown() throws {
    let event = try envelope("brand_new", seq: 1)
    #expect(event.event == .unknown("brand_new"))
  }

  @Test func patchKeepsOnlyKnownValidFields() throws {
    let event = try envelope("tab_updated", seq: 1, #""tab_id":"t1","patch":{"title":"New","loading":true,"extra":5}"#)
    guard case .tabUpdated(_, let patch) = event.event else {
      Issue.record("expected a patch")
      return
    }
    #expect(Set(patch.fields.keys) == ["title", "loading"])
    #expect(!patch.touchesAgent)
  }

  @Test func resumeBodyCarriesThePosition() {
    #expect(ShellPosition(runtimeID: nil, epoch: 1, seq: 2).resumeBody == .object([:]))
    let body = ShellPosition(runtimeID: "r1", epoch: 3, seq: 9).resumeBody
    #expect(body["resume"]["runtime_id"].string == "r1")
    #expect(body["resume"]["epoch"].int == 3 && body["resume"]["seq"].int == 9)
  }
}

@Suite("Browser shell state")
struct BrowserShellStateTests {
  @Test func appliesContiguousEventsAfterASnapshot() throws {
    var state = BrowserShellState()
    state.awaitingSnapshot = true
    state.apply([try snapshot()])
    #expect(!state.awaitingSnapshot && state.resume == ShellPosition(runtimeID: "r1", epoch: 1, seq: 10))
    let applied = state.apply([
      try envelope("dialog_opened", seq: 11, #""tab_id":"t1","dialog":\#(dialogJSON)"#),
      try envelope("tab_updated", seq: 12, #""tab_id":"t1","patch":{"title":"Changed"}"#),
      try envelope("tab_updated", seq: 12, #""tab_id":"t1","patch":{"title":"Duplicate"}"#),
    ])
    #expect(applied.count == 2, "a repeated seq is ignored")
    #expect(state.tab(runtimeID: "r1", tabID: "t1")?.title == "Changed")
    #expect(state.tab(runtimeID: "r1", tabID: "t1")?.dialog?.id == "d1")
    #expect(state.tab(runtimeID: "r2", tabID: "t1") == nil, "another runtime never sees this tab")
    state.apply([try envelope("dialog_closed", seq: 13, #""tab_id":"t1","dialog_id":"other","by":"page""#)])
    #expect(state.tab(runtimeID: "r1", tabID: "t1")?.dialog != nil, "only the matching dialog closes")
    state.apply([try envelope("dialog_closed", seq: 14, #""tab_id":"t1","dialog_id":"d1","by":"user""#)])
    #expect(state.tab(runtimeID: "r1", tabID: "t1")?.dialog == nil)
  }

  @Test func aGapForeignEpochOrTerminalEventRequiresASnapshot() throws {
    var gap = BrowserShellState()
    gap.apply([try snapshot()])
    gap.apply([try envelope("tab_closed", seq: 12, #""tab_id":"t1","reason":"user""#)])
    #expect(gap.resync && gap.resume == nil)
    #expect(gap.tab(runtimeID: "r1", tabID: "t1") != nil, "nothing past a gap is applied")

    var epoch = BrowserShellState()
    epoch.apply([try snapshot()])
    epoch.apply([try envelope("tab_closed", seq: 11, epoch: 2, #""tab_id":"t1","reason":"user""#)])
    #expect(epoch.resync)

    var changed = BrowserShellState()
    changed.apply([try snapshot()])
    changed.apply([try envelope("runtime_changed", seq: 11, #""new_runtime_id":"r2""#)])
    #expect(changed.resync && changed.resume == nil)
    changed.apply([try snapshot(seq: 1, tabs: ["t9"])])
    #expect(!changed.resync && changed.tab(runtimeID: "r1", tabID: "t9") != nil)
  }

  @Test func snapshotsKeepTabOrderAndFindOnlyWithinOneHistory() throws {
    var state = BrowserShellState()
    state.apply([try snapshot(tabs: ["a", "b"])])
    state.apply([
      try envelope("find_updated", seq: 11, #""tab_id":"b","find_seq":4,"matches":3,"active":1,"capped":false"#),
      try envelope("find_updated", seq: 12, #""tab_id":"b","find_seq":2,"matches":9,"active":9,"capped":false"#),
    ])
    #expect(state.find(runtimeID: "r1", tabID: "b")?.matches == 3, "an older find result never wins")
    state.apply([try snapshot(seq: 20, tabs: ["c", "b"])])
    #expect(state.runtime?.tabIDs == ["b", "c"])
    #expect(state.find(runtimeID: "r1", tabID: "b")?.findSeq == 4)
    state.apply([try snapshot(seq: 1, tabs: ["b"], epoch: 2)])
    #expect(state.find(runtimeID: "r1", tabID: "b") == nil)
  }

  @Test func agentActivityTracksTheWorkingBatch() throws {
    var state = BrowserShellState()
    state.apply([try snapshot(tabs: ["a", "b"])])
    state.apply([
      try envelope("agent_activity", seq: 11, #""tab_id":"a","chat_id":"c1","root_chat_id":null,"batch_id":"b1","phase":"start""#),
      try envelope("agent_activity", seq: 12, #""tab_id":"b","chat_id":"c1","root_chat_id":null,"batch_id":"b1","phase":"step","step":{"index":1,"action":"click","summary":"Clicked"}"#),
    ])
    #expect(state.runtime?.agentTargets.map(\.tabID) == ["b"])
    state.apply([try envelope("agent_activity", seq: 13, #""tab_id":"b","chat_id":"c1","root_chat_id":null,"batch_id":"b1","phase":"end","ok":true"#)])
    #expect(state.runtime?.agentTargets.isEmpty == true)
  }
}

@Suite("Browser shell follow agent")
struct BrowserShellFollowTests {
  private let start = #""chat_id":"c1","root_chat_id":"root","batch_id":"b1","phase":"start""#

  @Test func followsAnAgentToItsTabOnlyWhileEnabledAndNotPaused() throws {
    var state = BrowserShellState()
    state.apply([try snapshot(tabs: ["a", "b"])])
    var follower = ShellAgentFollower(enabled: true)
    let now = Date()
    _ = follower.move(after: [try snapshot(tabs: ["a", "b"])], state: state, now: now)
    let event = try envelope("agent_activity", seq: 11, #""tab_id":"b",\#(start)"#)
    #expect(follower.move(after: state.apply([event]), state: state, now: now) == "b")

    follower.pause(at: now)
    let later = try envelope("agent_activity", seq: 12, #""tab_id":"a","chat_id":"c1","root_chat_id":null,"batch_id":"b2","phase":"tab""#)
    #expect(follower.move(after: state.apply([later]), state: state, now: now.addingTimeInterval(1)) == nil)

    var off = ShellAgentFollower(enabled: false)
    #expect(off.move(after: [event], state: state, now: now) == nil)
  }

  @Test func waitsForATabAnnouncedBeforeItExists() throws {
    var state = BrowserShellState()
    state.apply([try snapshot(tabs: ["a"])])
    var follower = ShellAgentFollower(enabled: true)
    let now = Date()
    let early = try envelope("agent_activity", seq: 11, #""tab_id":"new",\#(start)"#)
    #expect(follower.move(after: state.apply([early]), state: state, now: now) == nil)
    let created = try envelope(
      "tab_created", seq: 12, #""tab":\#(tabJSON("new")),"opener_tab_id":null,"disposition":"background","initiator":"agent""#)
    #expect(follower.move(after: state.apply([created]), state: state, now: now) == "new")
  }

  @Test func chatScopedFollowingIgnoresOtherChats() throws {
    var state = BrowserShellState()
    state.apply([try snapshot(tabs: ["a"])])
    var mine = ShellAgentFollower(enabled: true, chatID: "root")
    var other = ShellAgentFollower(enabled: true, chatID: "someone-else")
    let event = try envelope("agent_activity", seq: 11, #""tab_id":"a",\#(start)"#)
    let applied = state.apply([event])
    #expect(mine.move(after: applied, state: state, now: Date()) == "a")
    #expect(other.move(after: applied, state: state, now: Date()) == nil)
  }
}

@Suite("Browser shell transport and helpers")
struct BrowserShellTransportTests {
  @Test func sseParserJoinsDataAndSkipsComments() throws {
    var parser = ShellSSEParser()
    let records = try parser.push(Array(": keepalive\r\ndata: {\"a\":\r\ndata: 1}\r\n\r\nevent: x\ndata:2\n\n".utf8))
    #expect(records == ["{\"a\":\n1}", "2"])
  }

  @Test func subscriptionRefusalsAreClassified() {
    let refused = BrowserShellController.refusal(
      status: 403, body: Data(#"{"detail":"Only admins","code":"untrusted_caller"}"#.utf8))
    #expect(refused.permanent && refused.message == "Only admins")
    let busy = BrowserShellController.refusal(status: 503, body: Data())
    #expect(!busy.permanent && busy.message == "Browser event subscription failed (503)")
    #expect(BrowserShellWire.backoff(failures: 0) == 0.25)
    #expect(BrowserShellWire.backoff(failures: 10) == 5)
  }

  @Test func shellFailuresMatchTheWebMessages() {
    let stale = BrowserShellFailure(HTTPFailure(status: 409, body: Data(#"{"code":"stale_prompt","detail":"x"}"#.utf8)))
    #expect(stale.isPromptGone && stale.message == "This prompt was already answered or closed")
    let busy = BrowserShellFailure(HTTPFailure(status: 409, body: Data(#"{"code":"tab_busy","holder":"agent"}"#.utf8)))
    #expect(!busy.isPromptGone && busy.message == "The agent is using this tab — retry")
    let offset = BrowserShellFailure(HTTPFailure(status: 409, body: Data(#"{"code":"bad_offset","expected_offset":1024}"#.utf8)))
    #expect(offset.expectedOffset == 1024)
    #expect(BrowserShellFailure(HTTPFailure(status: 410)).isTabGone)
  }

  @Test func uploadsRequireAnExplicitMatchingSelection() throws {
    let single = try #require(ShellChooser(json: try json(#"{"chooser_id":"c","mode":"single","accept":[".png","image/*"],"directory":false,"frame_origin":"","opened_ms":0}"#)))
    #expect(BrowserShellUpload.refusal(for: single, count: 0) != nil)
    #expect(BrowserShellUpload.refusal(for: single, count: 2) != nil)
    #expect(BrowserShellUpload.refusal(for: single, count: 1) == nil)
    let folder = try #require(ShellChooser(json: try json(#"{"chooser_id":"c","mode":"multiple","accept":[],"directory":true,"frame_origin":"","opened_ms":0}"#)))
    #expect(BrowserShellUpload.refusal(for: folder, count: 1) != nil)
    let types = BrowserShellUpload.contentTypes(accept: single.accept)
    #expect(types.contains(.png) && types.contains(.image))
    #expect(BrowserShellUpload.contentTypes(accept: ["application/x-unknown-thing"]) == [.item])
  }

  @Test func downloadNamesCannotEscapeTheChosenFolder() throws {
    let raw = try json(
      #"{"download_id":"d","tab_id":null,"url":"https://e.com/f","origin":"https://e.com","filename":"../../etc/passwd","mime":null,"total_bytes":10,"received_bytes":5,"state":"in_progress","actor":"agent","started_ms":1,"finished_ms":null,"error":null,"available":false}"#)
    let download = try #require(ShellDownload(json: raw))
    #expect(!download.safeFilename.contains("/"))
    #expect(download.progress == 0.5)
  }
}

@Suite("Browser shell controller scoping")
@MainActor
struct BrowserShellControllerTests {
  private func controller() throws -> BrowserShellController {
    let api = APIClient(baseURL: try #require(URL(string: "https://example.test/p/demo/")))
    return BrowserShellController(api: api, permitted: true)
  }

  @Test func promptsAreScopedToRuntimeTabAndGeneration() async throws {
    let shell = try controller()
    #expect(shell.receive([try snapshot(tabs: ["t1"])]))
    shell.receive([try envelope("dialog_opened", seq: 11, #""tab_id":"t1","dialog":\#(dialogJSON)"#)])
    let fence = BrowserFence(runtimeID: "r1", tabID: "t1")
    let dialog = try #require(shell.dialog(fence))
    #expect(shell.dialog(BrowserFence(runtimeID: "r2", tabID: "t1")) == nil)
    #expect(shell.dialog(BrowserFence(runtimeID: "r1", tabID: "t2")) == nil)
    #expect(!shell.receive([try envelope("tab_closed", seq: 13, #""tab_id":"t1","reason":"user""#)]), "a gap asks for a snapshot")
    #expect(shell.health == .down, "not connected: the channel never started")
    #expect(!shell.receive([try snapshot(seq: 1, tabs: ["x"])], token: shell.generation + 1), "stale batches are dropped")
    shell.stop()
    #expect(shell.dialog(fence) == nil && shell.state.position == nil)
    #expect(await shell.respond(to: dialog, on: fence, accept: true) == false, "no answer without that dialog on screen")
    #expect(shell.pending.isEmpty && shell.actionError == nil)
  }

  @Test func followingSelectsTheAgentTabThroughTheCallback() throws {
    let shell = try controller()
    var shown: [String] = []
    shell.onFollow = { shown.append($0) }
    shell.receive([try snapshot(tabs: ["a", "b"])])
    shell.receive([try envelope("agent_activity", seq: 11, #""tab_id":"b","chat_id":"c","root_chat_id":null,"batch_id":"x","phase":"start""#)])
    #expect(shown.isEmpty, "following is off by default")
    shell.setFollow(true)
    #expect(shown == ["b"], "turning follow on jumps to the working tab")
    shell.userSelectedTab()
    shell.receive([try envelope("agent_activity", seq: 12, #""tab_id":"a","chat_id":"c","root_chat_id":null,"batch_id":"x","phase":"tab""#)])
    #expect(shown == ["b"], "a manual tab choice pauses following")
  }

  @Test func membersNeverOpenTheChannel() throws {
    let api = APIClient(baseURL: try #require(URL(string: "https://example.test/p/demo/")))
    let shell = BrowserShellController(api: api, permitted: false)
    shell.start()
    #expect(!shell.running && shell.health == .down)
  }
}
