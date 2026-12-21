import Foundation
import Testing

@testable import RefactKit

@Suite struct ChatWireTests {
  private func ops(_ text: String) -> [JSON] { chatJSON(text).array }

  @Test func deltaOpsMatchWebSemantics() {
    let base = chatJSON(#"{"role":"assistant","content":"Hi","reasoning_content":"r"}"#)
    var m = ChatWire.applyDeltaOps(base, ops(#"[{"op":"append_content","text":" there"},{"op":"append_reasoning","text":"1"}]"#))
    #expect(m["content"].string == "Hi there" && m["reasoning_content"].string == "r1")
    m = ChatWire.applyDeltaOps(chatJSON(#"{"role":"assistant","content":null}"#), ops(#"[{"op":"append_content","text":"x"}]"#))
    #expect(m["content"].string == "x")
    m = ChatWire.applyDeltaOps(base, ops(#"[{"op":"append_reasoning","text":"a"},{"op":"set_reasoning","text":"S"},{"op":"append_reasoning","text":"b"}]"#))
    #expect(m["reasoning_content"].string == "Sb")
    m = ChatWire.applyDeltaOps(
      base,
      ops(#"[{"op":"set_tool_calls","tool_calls":[1]},{"op":"set_tool_calls","tool_calls":[2]},{"op":"add_citation","citation":{"u":1}},{"op":"set_usage","usage":{"total_tokens":3}},{"op":"merge_extra","extra":{"a":1}},{"op":"merge_extra","extra":{"b":2}},{"op":"set_thinking_blocks","blocks":[]}]"#))
    #expect(m["tool_calls"] == chatJSON("[2]") && m["citations"].array.count == 1)
    #expect(m["usage"]["total_tokens"].int == 3 && m["extra"] == chatJSON(#"{"a":1,"b":2}"#))
    #expect(m["thinking_blocks"] == .array([]))
    #expect(ChatWire.applyDeltaOps(base, []) == base)
  }

  @Test func normalizeMessageLiftsFlattenedExtras() {
    let tool = ChatWire.normalizeMessage(
      chatJSON(#"{"role":"tool","tool_call_id":"c","content":"x","python":{"run_id":"r"},"delivery":{"d":1},"extra":{"delivery":{"d":2}}}"#))
    #expect(tool["python"] == .null && tool["extra"]["python"]["run_id"].string == "r")
    #expect(tool["extra"]["delivery"]["d"].int == 2)  // existing extra wins
    let stray = ChatWire.normalizeMessage(chatJSON(#"{"role":"user","content":"x","python":{"run_id":"r"},"review":{"v":1}}"#))
    #expect(stray["python"] == .null && stray["extra"]["python"] == .null)
    #expect(stray["extra"]["review"]["v"].int == 1 && stray["review"] == .null)
    let diff = ChatWire.normalizeMessage(chatJSON(#"{"role":"diff","content":"[{\"file_name\":\"a\"}]"}"#))
    #expect(diff["content"].array.first?["file_name"].string == "a")
    let job = ChatWire.normalizeMessage(chatJSON(#"{"role":"assistant","content":"","tool_job":{"job_id":"j"}}"#))
    #expect(job["tool_job"] == .null && job["extra"]["tool_job"] == .null)
  }

  @Test func envelopeDecodingValidatesIdentitySeqAndSchemas() {
    let id = ChatFixture.chatID
    func decode(_ text: String, snapshot: Bool = false) -> ChatEnvelope? {
      ChatWire.decode(chatJSON(text), chatID: id, snapshot: snapshot)
    }
    #expect(decode(#"{"chat_id":"\#(id)","seq":" 12 ","type":"pause_cleared"}"#)?.seq == 12)
    #expect(decode(#"{"chat_id":"\#(id)","seq":7,"type":"pause_cleared"}"#)?.seq == 7)
    #expect(decode(#"{"chat_id":"\#(id)","seq":"-1","type":"pause_cleared"}"#) == nil)
    #expect(decode(#"{"chat_id":"\#(id)","seq":1.5,"type":"pause_cleared"}"#) == nil)
    #expect(decode(#"{"chat_id":"other","seq":"1","type":"pause_cleared"}"#) == nil)
    #expect(decode(#"{"chat_id":"\#(id)","seq":"1","type":"snapshot"}"#) == nil)  // snapshot in a delta frame
    #expect(decode(#"{"chat_id":"\#(id)","seq":"1","type":"turn_progress_updated","turn_progress":{"version":1,"turn_id":3,"stage":"provider"}}"#) != nil)
    #expect(decode(#"{"chat_id":"\#(id)","seq":"1","type":"turn_progress_updated","turn_progress":{"version":1,"turn_id":3,"stage":"provider"},"x":1}"#) == nil)
    #expect(decode(#"{"chat_id":"\#(id)","seq":"1","type":"python_run_update","tool_call_id":"c","run_id":"r","update":{"kind":"stdout"}}"#) == nil)
    #expect(decode(#"{"chat_id":"\#(id)","seq":"1","type":"recovery_updated","recovery":{"bad":true}}"#) == nil)
    #expect(decode(#"{"chat_id":"\#(id)","seq":"1","type":"recovery_updated","recovery":null}"#) != nil)
    let spawn = decode(#"{"chat_id":"\#(id)","seq":"1","type":"exec_process_spawned","process":{"processId":"p","commandPreview":"ls","mode":"background","tty":false,"status":"running","startedAt":4}}"#)
    #expect(spawn?["process"]["process_id"].string == "p")
    #expect(decode(#"{"chat_id":"\#(id)","seq":"1","type":"exec_process_spawned","process":{"process_id":" ","command_preview":"ls","mode":"x","tty":false,"status":"running","started_at":4}}"#) == nil)

    var snapshot = ChatFixture.snapshot(seq: 1).payload
    snapshot["engine_instance_id"] = .string("not-a-uuid")
    snapshot["turn_progress"] = chatJSON(#"{"version":2}"#)
    snapshot["runtime"]["python_runs"] = chatJSON(#"[{"tool_call_id":"c","run_id":"r","status":"running","started_at_ms":1,"calls":[],"stdout_tail":""},{"run_id":"bad"}]"#)
    let decoded = ChatWire.decode(snapshot, chatID: id, snapshot: true)
    #expect(decoded?.has("engine_instance_id") == false && decoded?.has("turn_progress") == false)
    #expect(decoded?["runtime"]["python_runs"].array.count == 1)
    snapshot["snapshot_chunked"] = .bool(true)
    #expect(ChatWire.decode(snapshot, chatID: id, snapshot: true) == nil)
    var badAgents = ChatFixture.snapshot(seq: 1).payload
    badAgents["background_agents"] = chatJSON(#"[{"kind":"x"}]"#)
    let roster = ChatWire.decode(badAgents, chatID: id, snapshot: true)
    #expect(roster?.rosterValid == false && roster?["background_agents"] == .array([]))
  }

  @Test func approvalRequestsForEngineToolsAreNeverOrdinary() {
    let request = ChatWire.normalizePythonApprovalRequest(
      chatJSON(#"{"request_id":"q","tool_call_id":"c","run_id":"r","call_id":"k","tool_name":"engine.set_model","args_preview":"","command":null,"rule":"ask","editing_tool":false,"created_at_ms":1}"#))
    #expect(request?["engine"]["class"].string == "risky")
    #expect(request?["engine"]["warning"].string == ChatWire.unreadableEngineWarning)
    #expect(ChatWire.normalizePythonApprovalRequest(chatJSON(#"{"request_id":"q"}"#)) == nil)
  }

  @Test func requestBodiesAndReceipts() {
    #expect(ChatWire.messageContent("hi", images: []) == .string("hi"))
    let mixed = ChatWire.messageContent("look", images: ["data:image/png;base64,AA"])
    #expect(mixed.array.map { $0["type"].string } == ["text", "image_url"])
    #expect(mixed.array[1]["image_url"]["url"].string == "data:image/png;base64,AA")
    #expect(ChatWire.messageContent("  ", images: ["u"]).array.count == 1)
    #expect(ChatWire.isEmptyContent(ChatWire.messageContent(" \n", images: [])))

    let page = chatJSON(#"{"start":2,"revision":"r","messages":[{},{}]}"#)
    #expect(ChatWire.page(page, before: 4, revision: "r")?.start == 2)
    #expect(ChatWire.page(page, before: 5, revision: "r") == nil)
    #expect(ChatWire.page(page, before: 4, revision: "other") == nil)

    let incarnation = String(repeating: "a", count: 32)
    let open = chatJSON(#"{"status":"existing","client_request_id":"x","settings_revision":"\#(incarnation).0001","incarnation":"\#(incarnation)"}"#)
    #expect(ChatWire.isOpenReceipt(open, requestID: "x"))
    #expect(!ChatWire.isOpenReceipt(open, requestID: "y"))
    #expect(ChatWire.isQueuedReceipt(chatJSON(#"{"status":"queued","client_request_id":"x"}"#), requestID: "x"))
    #expect(!ChatWire.isQueuedReceipt(chatJSON(#"{"status":"rejected","client_request_id":"x"}"#), requestID: "x"))
  }

  @Test func detailCacheIsBoundedLRU() {
    var cache = ChatDetailCache()
    func key(_ i: Int) -> ChatDetailKey { ChatDetailKey(epoch: 1, start: 0, target: .id("m\(i)"), row: .null) }
    for i in 0..<70 { cache.insert(.string("v\(i)"), for: key(i)) }
    #expect(cache.count == ChatDetailCache.maxEntries)
    #expect(cache.value(for: key(0)) == nil && cache.value(for: key(69)) == .string("v69"))
    let huge = JSON.string(String(repeating: "x", count: ChatDetailCache.maxBytes + 1))
    cache.insert(huge, for: key(100))
    #expect(cache.value(for: key(100)) == nil)
  }
}
