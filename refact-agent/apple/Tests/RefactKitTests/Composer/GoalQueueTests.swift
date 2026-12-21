import Foundation
import Testing

@testable import RefactKit

/// Synthetic queue and goal wire data only; no real chats or servers.
@MainActor
@Suite struct GoalQueueTests {
  typealias F = ChatFixture
  typealias Reply = ChatStubProtocol.Reply

  static let items = """
    [{"client_request_id":"q1","priority":false,"command_type":"user_message","preview":"","content":"Fix the bug"},
     {"client_request_id":"q2","priority":true,"command_type":"user_message","preview":"Ship it",
      "author":{"id":"u2","name":"Ana","at_ms":1}},
     {"client_request_id":"d1","priority":false,"command_type":"delivery","preview":"","push":"when_idle"},
     {"client_request_id":"d2","priority":false,"command_type":"delivery","preview":"Build done",
      "event":{"subkind":"process_completed","source":"process"}},
     {"client_request_id":"","priority":false,"command_type":"user_message","preview":"orphan"}]
    """

  static let goalWire = """
    {"content":"## Ship the panel\\n- with tests\\n\\nand docs","status":"active","active":true,"version":3,
     "tasks":[{"id":"t1","content":"Model","status":"completed"},{"id":"t2","content":"View","status":"in_progress"}],
     "budget":{"supervised":true,"max_turns":20,"max_tokens":null,"cooldown_ms":0,"no_progress_token_threshold":0},
     "progress":{"turns_used":4,"tokens_used":12345,"started_at_ms":0,"no_progress_turns":0,"last_nudge_at_ms":0},
     "work_progress":{"position":{"stage":{"label":"Implement"},"activity":"Writing tests",
       "next_decision":{"description":"Review","owner":{"kind":"user"}},
       "blocker":{"description":"Waiting on CI","state":"waiting"}}},
     "plan":{"content":"1. Model\\n2. View","mode":"plan","version":2,"created_at_ms":0,"delta_count":1,
       "checkpoint":{"revision":1,"folded_deltas":2,"approved_message_id":"m","approved_version":1,
         "approved_by":"user","approved_at_ms":0}},
     "attempts":[{"at_ms":1,"trigger":"goal_complete","verdict":"gaps_found","gaps":["No tests"],
       "verifier_reply":"Add tests"}],
     "events":[{"at_ms":2,"kind":"goal_set","text":"Goal set"}]}
    """

  static func runtime(_ items: String? = nil) -> JSON {
    chatJSON(#"{"state":"generating","queued_items":"# + (items ?? Self.items) + "}")
  }

  static func goalState(status: String, active: Bool, version: Int = 3) -> JSON {
    chatJSON(
      #"{"content":"Ship the panel","status":""# + status + #"","active":"# + String(active)
        + #","version":"# + String(version) + "}")
  }

  static let okReply: ChatStubProtocol.Handler = { request in
    let status = request.method == "DELETE" ? "cancelled" : "accepted"
    return Reply(status: 200, body: .object(["status": .string(status)]))
  }

  private func entry(_ id: String) -> QueueEntry {
    GoalQueueState.entries(Self.runtime()).first { $0.id == id }!
  }

  @Test func compactProgressUsesTaskCountThenReportedStageThenStatus() throws {
    var value = chatJSON(Self.goalWire)
    let tasks = try #require(GoalQueueState.goal(value))
    #expect(tasks.compactProgress == "1/2")
    value["tasks"] = .array([])
    let stage = try #require(GoalQueueState.goal(value))
    #expect(stage.compactProgress == "Implement")
    value["work_progress"] = .null
    let status = try #require(GoalQueueState.goal(value))
    #expect(status.compactProgress == "Active")
  }

  // MARK: Queue presentation

  @Test func queuedItemsMatchWebPresentation() {
    let entries = GoalQueueState.entries(Self.runtime())
    #expect(entries.map(\.id) == ["q1", "q2", "d1", "d2"])
    #expect(entries.map(\.position) == [1, 2, 3, 4])

    let q1 = entries[0]
    #expect(q1.title == "Your message" && q1.preview == "Fix the bug" && q1.timing == .append)
    #expect(q1.isUserMessage && !q1.isDelivery && !q1.editable, "Remote rows may hide attachments or app context")
    #expect(q1.options.map(\.label) == ["Send next", "In order"])
    #expect(q1.removeTitle == "Remove from queue" && q1.removeLabel == "Cancel queued message")

    let q2 = entries[1]
    #expect(q2.title == "Message from Ana" && q2.author == "Ana" && q2.timing == .preempt)
    #expect(q2.preview == "Ship it" && q2.option.label == "Send next")

    let d1 = entries[2]
    #expect(d1.title == "Agent continuation" && d1.preview == "Agent continuation")
    #expect(d1.isDelivery && !d1.editable && d1.timing == .whenIdle)
    #expect(d1.options.map(\.timing) == [.preempt, .append, .whenIdle])
    #expect(d1.options.map(\.destructive) == [true, false, false])
    #expect(d1.removeTitle == "Cancel delivery")
    #expect(d1.timingLabel == "Delivery timing for Agent continuation")

    let d2 = entries[3]
    #expect(d2.title == "Process completed" && d2.source == "Process" && d2.timing == .append)
    #expect(d2.preview == "Build done")
  }

  @Test func priorityIsIgnoredForDeliveryPushAndUnknownPushFallsBack() {
    let entries = GoalQueueState.entries(
      Self.runtime(
        """
        [{"client_request_id":"a","priority":true,"command_type":"delivery","preview":"x"},
         {"client_request_id":"b","priority":false,"command_type":"delivery","preview":"x","push":"later"},
         {"client_request_id":"c","priority":false,"command_type":"user_message","preview":"x","push":"when_idle"},
         {"client_request_id":"e","priority":false,"command_type":"agent_command","preview":"","source":"agents.spawn",
          "event":{"subkind":"system_notice"}}]
        """))
    #expect(entries.map(\.timing) == [.preempt, .append, .append, .append])
    #expect(entries[3].title == "Agent update")
  }

  @Test func hiddenCountReportsUndescribedItems() {
    #expect(GoalQueueState.hiddenCount(Self.runtime(), shown: 4) == 1)
    let sizeOnly = chatJSON(#"{"queued_items":[],"queue_size":3}"#)
    #expect(GoalQueueState.entries(sizeOnly).isEmpty)
    #expect(GoalQueueState.hiddenCount(sizeOnly, shown: 0) == 3)
    #expect(GoalQueueState.hiddenCount(chatJSON(#"{"queued_items":[]}"#), shown: 0) == 0)
  }

  @Test func statusTextMatchesWebQueueStatus() {
    let entries = GoalQueueState.entries(Self.runtime())
    #expect(
      GoalQueueState.statusText(entries, busy: true, waitingInterruptible: false)
        == "1 after step · 1 when idle · 1 send next · 1 in order")
    #expect(
      GoalQueueState.statusText(entries, busy: false, waitingInterruptible: false)
        == "1 ready to deliver · 1 when idle · 1 send next · 1 in order")
    #expect(
      GoalQueueState.statusText(entries, busy: true, waitingInterruptible: true)
        == "2 delivering now · 1 send next · 1 in order")
    #expect(GoalQueueState.statusText([], busy: true, waitingInterruptible: false).isEmpty)
  }

  // MARK: Goal presentation

  @Test func goalDetailsCarryProgressPlanAndHistory() throws {
    let goal = try #require(GoalQueueState.goal(chatJSON(Self.goalWire)))
    #expect(goal.headline == "Ship the panel" && goal.summary == "with tests and docs")
    #expect(goal.status == "active" && goal.statusLabel == "Active" && goal.version == 3)
    #expect(goal.done == 1 && goal.tasks.map(\.status) == ["completed", "in_progress"])
    #expect(goal.usage == "4/20 turns · 12.3k tokens · 1 limit")
    #expect(goal.position.map(\.label) == ["Stage", "Current activity", "Next decision", "Waiting"])
    #expect(goal.position[2].value == "Review · User" && goal.stage == "Implement")
    let plan = try #require(goal.plan)
    #expect(plan.version == 2 && plan.deltaCount == 1)
    #expect(plan.checkpoint == "Checkpoint 1 · 2 folded updates" && plan.history.isEmpty)
    #expect(goal.attempts.first?.trigger == "Goal complete")
    #expect(goal.attempts.first?.verdict == "Gaps found" && goal.attempts.first?.gaps == ["No tests"])
    #expect(goal.events.first?.kind == "Goal set" && goal.events.first?.text == "Goal set")
    #expect(
      goal.controls
        == [GoalControl(action: .pause, enabled: true), GoalControl(action: .stop, enabled: true)])
  }

  @Test func goalIsOmittedWithoutText() {
    #expect(GoalQueueState.goal(.null) == nil)
    #expect(GoalQueueState.goal(chatJSON(#"{"content":"  \n# \n","status":"active"}"#)) == nil)
    #expect(GoalQueueState.goal(chatJSON(#"{"content":"Do it"}"#)) == nil)
    let unreported = GoalQueueState.goal(chatJSON(#"{"content":"Do it","status":"paused"}"#))
    #expect(unreported?.stage == nil && unreported?.position.first?.value == "Stage not reported")
  }

  @Test func usageCountsLimitsOnlyWhenSupervised() {
    let unsupervised = chatJSON(
      #"{"budget":{"supervised":false,"max_turns":5},"progress":{"turns_used":2,"tokens_used":1500000}}"#)
    #expect(GoalQueueState.usage(unsupervised) == "2 turns · 1.5M tokens · No limits")
    let limited = chatJSON(
      #"{"budget":{"supervised":true,"max_turns":5,"max_minutes":10,"max_tokens":2000},"progress":{"turns_used":5,"tokens_used":999}}"#)
    #expect(GoalQueueState.usage(limited) == "5/5 turns · 999/2k tokens · 3 limits")
    #expect(GoalQueueState.count(1_000) == "1k" && GoalQueueState.count(2_000_000) == "2M")
  }

  @Test func controlsFollowWebGoalStates() {
    func actions(_ status: String, _ active: Bool) -> [String] {
      GoalQueueState.controls(status: status, active: active).map {
        "\($0.action.rawValue)\($0.enabled ? "" : "-off")"
      }
    }
    #expect(actions("active", true) == ["pause", "stop"])
    #expect(actions("active", false) == ["stop"])
    #expect(actions("verifying", true) == ["pause-off", "stop"])
    #expect(actions("paused", false) == ["resume", "stop"])
    #expect(actions("stopped", false) == ["resume", "stop-off"])
    #expect(actions("budget_exhausted", false) == ["stop"])
    #expect(actions("completed", false).isEmpty && actions("transferred", false).isEmpty)
  }

  @Test func planHistoryFallsBackToNewestGoalPlanEvents() throws {
    let messages = chatJSON(
      """
      [{"role":"goal","message_id":"g1","content":"x","extra":{"goal":{"version":1}}},
       {"role":"goal","message_id":"g2","content":"y","extra":{"goal":{"version":2}}},
       {"role":"event","content":"Added step 3",
        "extra":{"event":{"subkind":"goal_delta","payload":{"target":"plan","goal_id":"g2","seq":4}}}},
       {"role":"event","content":"old",
        "extra":{"event":{"subkind":"goal_delta","payload":{"target":"plan","goal_id":"g1","seq":1}}}},
       {"role":"event","content":"replaced",
        "extra":{"event":{"subkind":"goal_delta","payload":{"target":"plan","plan":{"content":"x"}}}}},
       {"role":"event","content":[{"type":"text","text":"Top level"}],
        "subkind":"goal_delta","payload":{"target":"plan"}}]
      """
    ).array
    let goal = try #require(GoalQueueState.goal(chatJSON(Self.goalWire), messages: messages))
    #expect(
      goal.plan?.history
        == [GoalRevision(seq: 4, content: "Added step 3"), GoalRevision(seq: 2, content: "Top level")])
    #expect(GoalQueueState.planHistory([]).isEmpty)
  }

  // MARK: Queue actions

  @Test func removingQueuedMessageUsesQueueEndpointAndWaitsForEngine() async {
    let h = ChatHarness(Self.okReply)
    let model = GoalQueueModel(store: h.store)
    #expect(await model.remove(entry("q1")))
    #expect(h.requests.map(\.method) == ["DELETE"])
    #expect(h.requests.first?.path == "/v1/chats/chat-1/queue/q1")
    #expect(model.settling == ["q1"] && model.working.isEmpty && model.isBusy("q1"))
    #expect(!(await model.remove(entry("q1"))))
    #expect(h.requests.count == 1)
    model.prune(["q2"])
    #expect(model.settling.isEmpty)
  }

  @Test func cancellingDeliveryPostsUpdatePendingDelivery() async {
    let h = ChatHarness(Self.okReply)
    let model = GoalQueueModel(store: h.store)
    #expect(await model.remove(entry("d1")))
    let seen = h.requests.first
    #expect(seen?.method == "POST" && seen?.path == "/v1/chats/chat-1/commands")
    #expect(seen?.body?["type"].string == "update_pending_delivery")
    #expect(seen?.body?["delivery_id"].string == "d1" && seen?.body?["cancel"].bool == true)
    #expect(seen?.body?["client_request_id"].string?.isEmpty == false)
  }

  @Test func failedRemovalKeepsRowAndReports() async {
    let h = ChatHarness { _ in Reply(status: 500, body: chatJSON(#"{"error":"boom"}"#)) }
    let model = GoalQueueModel(store: h.store)
    #expect(!(await model.remove(entry("q1"))))
    #expect(model.errors["q1"]?.hasPrefix(GoalQueueState.updateError) == true)
    #expect(model.settling.isEmpty && model.working.isEmpty && !model.isBusy("q1"))
    model.dismissError("q1")
    #expect(model.errors.isEmpty)
  }

  @Test func timingUsesPriorityLaneOrDeliveryPush() async {
    let h = ChatHarness(Self.okReply)
    let model = GoalQueueModel(store: h.store)
    #expect(await model.setTiming(entry("q1"), .preempt))
    #expect(await model.setTiming(entry("d1"), .append))
    #expect(!(await model.setTiming(entry("q1"), .append)))  // unchanged
    #expect(!(await model.setTiming(entry("q1"), .whenIdle)))  // not offered for commands
    let seen = h.requests
    #expect(seen.count == 2)
    #expect(seen.first?.method == "PATCH" && seen.first?.path == "/v1/chats/chat-1/queue/q1")
    #expect(seen.first?.body == chatJSON(#"{"priority":true}"#))
    #expect(seen.last?.body?["type"].string == "update_pending_delivery")
    #expect(seen.last?.body?["delivery_id"].string == "d1" && seen.last?.body?["push"].string == "append")
    #expect(model.settling.isEmpty)
  }

  @Test func failedTimingReports() async {
    let h = ChatHarness { _ in Reply(status: 409, body: chatJSON(#"{"error":"gone"}"#)) }
    let model = GoalQueueModel(store: h.store)
    #expect(!(await model.setTiming(entry("d1"), .preempt)))
    #expect(model.errors["d1"]?.hasPrefix(GoalQueueState.timingError) == true)
  }

  @Test func onlyPlainLocalMessagesAreEditable() throws {
    let text = "  text\n"
    var row = chatJSON(#"{"command_type":"user_message","client_request_id":"mine","priority":false}"#)
    row["content"] = .string(text)
    row["preview"] = .string(text)
    func editable(_ item: JSON, original: String = text) -> Bool {
      let runtime = JSON.object(["queued_items": .array([item])])
      return GoalQueueState.entries(runtime, plainMessages: ["mine": original]).first?.editable == true
    }
    #expect(editable(row))
    for field in ["attachments", "images", "context_files", "app_context_ids", "author", "event", "truncated"] {
      var item = row
      item[field] = .bool(true)
      #expect(!editable(item))
    }
    for prefix in ["[+1 ctx] ", "[Image attachment] ", "[1 attachment] "] {
      var item = row
      item["preview"] = .string(prefix + text)
      #expect(!editable(item))
    }
    let capped = String(repeating: "a", count: 8192)
    row["preview"] = .string(String(capped.prefix(120)) + "…")
    row["content"] = .string(capped)
    #expect(!editable(row, original: capped))
    row["content"] = .string(capped + "…")
    #expect(!editable(row, original: capped + "…"))
  }

  @Test(arguments: [200, 202, 403, 408, 500])
  func editHandsBackExactTextOnlyAfterRemoval(_ status: Int) async throws {
    let gate = DispatchGroup()
    gate.enter()
    let h = ChatHarness { request in
      if request.method == "DELETE" {
        let receipt = status == 200 ? chatJSON(#"{"status":"cancelled"}"#) : JSON.object([:])
        return Reply(status: status, body: receipt, gate: gate)
      }
      return Reply(status: 202, body: .object([
        "status": .string("queued"), "client_request_id": request.body?["client_request_id"] ?? .null,
      ]))
    }
    let (controller, _) = ComposerControllerTests().make()
    controller.editor = ChatDraft()
    let text = "  Fix the cafe\u{301} bug  "
    controller.editor?.text = text
    h.store.composer = controller
    h.store.handle(F.snapshot(seq: 1))
    let sent = await controller.send(text, contexts: [], store: h.store) { _ in }
    #expect(sent)
    let id = try #require(h.requests.first?.body?["client_request_id"].string)
    let runtime = #"{"state":"generating","queued_items":[{"command_type":"user_message","client_request_id":"\#(id)","preview":"\#(text)","content":"\#(text)"}]}"#
    h.store.handle(F.snapshot(seq: 2, runtime: runtime))
    let local = try #require(GoalQueueState.entries(h.store.runtime, plainMessages: controller.plainMessages).first)
    let model = GoalQueueModel(store: h.store)
    var handed = [String]()
    let delivery = await model.edit(entry("d1"), handOff: { handed.append($0) })
    #expect(!delivery && h.requests.count == 1)
    let task = Task { await model.edit(local, handOff: { handed.append($0) }) }
    let started = await h.until { h.requests.count == 2 }
    let remount = GoalQueueModel(store: h.store)
    #expect(started && remount.isBusy(id) && h.store.goalCommand.hasQueueEdit)
    #expect(remount.queueEdit?.text.utf8.elementsEqual(text.utf8) == true)
    if let pending = remount.queueEdit {
      remount.resolveEdit(pending.id) { handed.append($0) }
    }
    #expect(handed.isEmpty)
    if status != 403 {
      h.store.handle(F.snapshot(seq: 3)) // Row disappears before the response, even on failure.
      remount.prune([])
    }
    gate.leave()
    let edited = await task.value
    #expect(edited == (status == 200))
    #expect(handed == (status == 200 ? [text] : []))
    switch status {
    case 200:
      #expect(!h.store.goalCommand.hasQueueEdit)
    case 403:
      #expect(!h.store.goalCommand.hasQueueEdit && model.errors[id] != nil)
    default:
      remount.prune([])
      let recovery = GoalQueueModel(store: h.store)
      let pending = try #require(recovery.queueEdit)
      #expect(pending.uncertain && h.store.goalCommand.hasQueueEdit)
      #expect(handed.isEmpty)
      if status == 408 {
        recovery.resolveEdit(pending.id, handOff: nil)
      } else {
        recovery.resolveEdit(pending.id) { handed.append($0) }
        #expect(handed.first?.utf8.elementsEqual(text.utf8) == true)
      }
      model.resolveEdit(pending.id) { handed.append($0) }
      #expect(handed.count == (status == 408 ? 0 : 1))
      #expect(!h.store.goalCommand.hasQueueEdit)
    }
    #expect(h.requests.map(\.method) == ["POST", "DELETE"])
  }

  // MARK: Goal controls

  private func harnessWithGoal(_ handler: @escaping ChatStubProtocol.Handler) async -> ChatHarness {
    let h = ChatHarness(handler)
    h.start()
    await h.send(F.snapshot(seq: 1, extra: #","goal":"# + Self.goalWire))
    _ = await h.until { h.store.goal["status"].string == "active" }
    return h
  }

  @Test func inlineSummaryTracksTaskProgressWithoutAVersionChange() throws {
    let h = ChatHarness(Self.okReply)
    let model = GoalQueueModel(store: h.store)
    var snapshot = chatJSON(Self.goalWire)
    #expect(model.summary(for: snapshot)?.done == 1)
    var tasks = snapshot["tasks"].array
    tasks[1]["status"] = .string("completed")
    snapshot["tasks"] = .array(tasks)
    snapshot["status"] = .string("completed")
    let finished = try #require(model.summary(for: snapshot))
    #expect(finished.done == 2 && finished.controls.isEmpty)
    #expect(model.summary(for: .null) == nil)
    #expect(h.requests.isEmpty)
  }

  @Test func goalControlWaitsForEngineConfirmation() async throws {
    let h = await harnessWithGoal(Self.okReply)
    let model = GoalQueueModel(store: h.store)
    let goal = try #require(GoalQueueState.goal(h.store.goal))
    #expect(await model.control(.pause, on: goal))
    let seen = h.requests.last
    #expect(seen?.path == "/v1/chats/chat-1/commands")
    #expect(seen?.body?["type"].string == "goal_control" && seen?.body?["action"].string == "pause")
    #expect(model.awaiting == GoalQueueModel.Awaiting(action: .pause, version: 3) && model.goalBlocked)
    #expect(!(await model.control(.stop, on: goal)))  // one control at a time
    model.observe(goal: Self.goalState(status: "active", active: true))
    #expect(model.awaiting != nil)
    model.observe(goal: Self.goalState(status: "paused", active: false))
    #expect(model.awaiting == nil && model.goalError == nil && !model.goalBlocked)
    await h.stop()
  }

  @Test func remountCannotSendAnotherCommandBeforeGoalConfirmation() async throws {
    let h = await harnessWithGoal(Self.okReply)
    let original = GoalQueueModel(store: h.store)
    let goal = try #require(original.summary(for: h.store.goal))
    #expect(await original.control(.pause, on: goal))
    let api = APIClient(baseURL: try #require(URL(string: "https://fixture.test/")), account: .null)
    let next = ChatStore(api: api, bus: EventBus(api: api), chatID: F.chatID, goalCommand: h.store.goalCommand)
    let remount = GoalQueueModel(store: next)
    #expect(remount.goalBlocked && remount.awaiting?.action == .pause)
    #expect(!(await remount.control(.stop, on: goal)))
    remount.observe(goal: Self.goalState(status: "paused", active: true))
    #expect(!original.goalBlocked && !remount.goalBlocked)
    await h.stop()
  }

  @Test func replacingTheGoalInvalidatesAPendingConfirmation() async throws {
    let h = await harnessWithGoal(Self.okReply)
    let model = GoalQueueModel(store: h.store)
    let reviewed = try #require(model.summary(for: h.store.goal))
    var replacement = F.snapshot(seq: 2, extra: #","goal":"# + Self.goalWire).payload
    replacement["goal"]["version"] = .number(4)
    await h.send(ChatFrame(type: "snapshot", payload: replacement))
    #expect(await h.until { h.store.goal["version"].int == 4 })
    let before = h.requests.count
    #expect(!(await model.control(.stop, on: reviewed)))
    #expect(h.requests.count == before && model.goalError != nil)
    await h.stop()
  }

  @Test func replacedGoalEndsWaitWithoutClaimingSuccess() async throws {
    let h = await harnessWithGoal(Self.okReply)
    let model = GoalQueueModel(store: h.store)
    let goal = try #require(GoalQueueState.goal(h.store.goal))
    #expect(await model.control(.stop, on: goal))
    model.observe(goal: Self.goalState(status: "active", active: true, version: 4))
    #expect(model.awaiting == nil && model.goalError == nil)
    await h.stop()
  }

  @Test func unconfirmedGoalControlTimesOutWithNote() async throws {
    let h = await harnessWithGoal(Self.okReply)
    let model = GoalQueueModel(store: h.store)
    model.confirmationTimeout = .milliseconds(20)
    let goal = try #require(GoalQueueState.goal(h.store.goal))
    #expect(await model.control(.pause, on: goal))
    #expect(await h.until { model.goalError != nil })
    #expect(model.awaiting == nil && model.goalError?.contains("hasn't changed yet") == true)
    model.dismissGoalError()
    #expect(model.goalError == nil)
    await h.stop()
  }

  @Test func rejectedOrUnavailableGoalControlSendsNothingOrReports() async throws {
    let h = await harnessWithGoal { _ in Reply(status: 409, body: chatJSON(#"{"error":"busy"}"#)) }
    let model = GoalQueueModel(store: h.store)
    let goal = try #require(GoalQueueState.goal(h.store.goal))
    let before = h.requests.count
    #expect(!(await model.control(.resume, on: goal)))  // not offered while active
    #expect(h.requests.count == before)
    #expect(!(await model.control(.pause, on: goal)))
    #expect(model.goalError?.hasPrefix("Could not pause the goal.") == true)
    #expect(model.awaiting == nil && model.goalWorking == nil)
    await h.stop()
  }
}
