import Foundation
import Testing

@testable import RefactKit

/// Records posted bodies and answers with scripted replies. No network.
actor WorkspaceScript {
  private(set) var calls: [(path: String, body: JSON)] = []
  private var replies: [Result<JSON, Error>]
  init(_ replies: [Result<JSON, Error>] = []) { self.replies = replies }
  func handle(_ path: String, _ body: JSON) throws -> JSON {
    calls.append((path, body))
    guard !replies.isEmpty else { return .object(["status": .string("accepted")]) }
    return try replies.removeFirst().get()
  }
  var count: Int { calls.count }
  var last: (path: String, body: JSON)? { calls.last }
}

private func json(_ text: String) -> JSON { try! JSONDecoder().decode(JSON.self, from: Data(text.utf8)) }

private let worktreeSnapshot = json(
  """
  {"list":{"project_hash":"p","source_workspace_root":"/repo","source_current_branch":"main",
    "worktrees":[
      {"meta":{"id":"w1","kind":"chat","root":"/wt/a/b/w1","source_workspace_root":"/repo","repo_root":"/repo",
               "branch":"refact/chat/feature/deep","base_branch":"main","enforce":true},
       "created_at":"","updated_at":"","references":[],"reference_count":0,"status":"clean"},
      {"meta":{"id":"t1","kind":"task_agent","root":"/wt/t1","source_workspace_root":"/repo","repo_root":"/repo","enforce":true},
       "created_at":"","updated_at":"","references":[],"reference_count":1,"status":"clean"},
      {"meta":{"id":"s1","kind":"chat","root":"/wt/x/y/s1","source_workspace_root":"/repo","repo_root":"/repo",
               "stale":true,"enforce":true},
       "created_at":"","updated_at":"","references":[],"reference_count":0,"status":"clean"}
    ]},
   "summary":{}}
  """)

@MainActor @Suite struct WorkspaceActionsTests {
  func make(post: [Result<JSON, Error>] = [], call: [Result<JSON, Error>] = []) -> (
    WorkspaceActionsModel, WorkspaceScript, WorkspaceScript
  ) {
    let posts = WorkspaceScript(post)
    let calls = WorkspaceScript(call)
    let model = WorkspaceActionsModel(
      chatID: "chat 1",
      post: { body in
        let reply = try await posts.handle("commands", body)
        return (202, reply)
      },
      call: { path, body in try await calls.handle(path, body) })
    return (model, posts, calls)
  }

  func http(_ status: Int, _ body: String = "{}") -> HTTPFailure { HTTPFailure(status: status, body: Data(body.utf8)) }

  // MARK: Worktrees

  @Test func parsesWorktreeListAndHidesTaskCheckouts() throws {
    let list = try #require(WorkspaceWorktreeList.parse(snapshot: worktreeSnapshot))
    #expect(list.sourceRoot == "/repo" && list.sourceBranch == "main")
    #expect(list.worktrees.map(\.id) == ["w1", "t1", "s1"])
    #expect(list.selectable.map(\.id) == ["w1", "s1"])
    let first = list.worktrees[0]
    #expect(first.label == "chat/feature/deep")
    #expect(first.attachable && first.detail == "from main")
    #expect(list.worktrees[2].label == "y/s1" && !list.worktrees[2].attachable)
    #expect(WorkspaceWorktreeList.parse(snapshot: json(#"{"summary":{}}"#)) == nil)
  }

  @Test func scopeTitleAndBlocking() {
    let thread = json(#"{"worktree":{"id":"w1","kind":"chat","root":"/wt/w1","branch":"feat"}}"#)
    #expect(WorkspaceScope.attached(thread)?.id == "w1")
    #expect(WorkspaceScope.title(attached: WorkspaceScope.attached(thread), list: nil) == "feat")
    #expect(WorkspaceScope.title(attached: nil, list: WorkspaceWorktreeList.parse(snapshot: worktreeSnapshot)) == "main")
    #expect(WorkspaceScope.title(attached: nil, list: nil) == "Main")
    #expect(WorkspaceScope.blockedReason(thread: thread, busy: false) == nil)
    #expect(WorkspaceScope.blockedReason(thread: thread, busy: true) != nil)
    #expect(WorkspaceScope.managed(json(#"{"task_meta":{"role":"agent"}}"#)))
    #expect(WorkspaceScope.managed(json(#"{"worktree":{"id":"t","kind":"task_agent","root":"/t"}}"#)))
    #expect(!WorkspaceScope.managed(json(#"{"task_meta":{"role":"planner"}}"#)))
  }

  @Test func scopeCommandMatchesWebContract() throws {
    let worktree = try #require(WorkspaceWorktreeList.parse(snapshot: worktreeSnapshot)?.worktrees.first)
    #expect(
      WorkspaceScope.command(.worktree(worktree), requestID: "r1")
        == json(#"{"type":"set_params","patch":{"worktree_id":"w1"},"client_request_id":"r1"}"#))
    #expect(
      WorkspaceScope.command(.main, requestID: "r2")
        == json(#"{"type":"set_params","patch":{"worktree":null},"client_request_id":"r2"}"#))
  }

  @Test func attachWaitsForTheChatToConfirm() async throws {
    let (model, posts, _) = make()
    let worktree = try #require(WorkspaceWorktreeList.parse(snapshot: worktreeSnapshot)?.worktrees.first)
    model.observe(attached: nil)
    await model.attach(.worktree(worktree), thread: .object([:]), busy: false)
    #expect(await posts.count == 1)
    guard case .uncertain = model.scope else { Issue.record("expected uncertain, got \(model.scope)"); return }
    // A second request is blocked until the observed attachment changes.
    await model.attach(.main, thread: .object([:]), busy: false)
    #expect(await posts.count == 1)
    model.observe(attached: "w1")
    #expect(model.scope == .idle)
  }

  @Test func attachNeverPostsWhenBlocked() async throws {
    let (model, posts, _) = make()
    let list = try #require(WorkspaceWorktreeList.parse(snapshot: worktreeSnapshot))
    await model.attach(.worktree(list.worktrees[0]), thread: .object([:]), busy: true)
    guard case .failed = model.scope else { Issue.record("busy must fail"); return }
    model.dismissScopeNote()
    await model.attach(.worktree(list.worktrees[2]), thread: .object([:]), busy: false)
    guard case .failed = model.scope else { Issue.record("stale must fail"); return }
    model.dismissScopeNote()
    await model.attach(.main, thread: json(#"{"task_meta":{"role":"agents"}}"#), busy: false)
    guard case .failed = model.scope else { Issue.record("managed must fail"); return }
    model.dismissScopeNote()
    await model.attach(.main, thread: .object([:]), busy: false)
    #expect(model.scope == .idle)
    #expect(await posts.count == 0)
  }

  @Test func attachFailuresAreDefiniteOrUncertain() async throws {
    let worktree = try #require(WorkspaceWorktreeList.parse(snapshot: worktreeSnapshot)?.worktrees.first)
    let (rejected, _, _) = make(post: [.failure(http(422, #"{"detail":"unknown worktree"}"#))])
    await rejected.attach(.worktree(worktree), thread: .object([:]), busy: false)
    #expect(rejected.scope == .failed("Worktree update failed: unknown worktree"))
    let (lost, _, _) = make(post: [.failure(http(503))])
    await lost.attach(.worktree(worktree), thread: .object([:]), busy: false)
    guard case .uncertain(let note) = lost.scope else { Issue.record("expected uncertain"); return }
    #expect(note.hasPrefix("Worktree update unconfirmed"))
  }

  @Test func worktreeEventsReplaceStateAndAskForSnapshotsOnDelta() {
    let (model, _, _) = make()
    #expect(model.apply(worktrees: BusEvent(type: "snapshot", payload: worktreeSnapshot)) == false)
    #expect(model.worktrees?.worktrees.count == 3 && model.worktreeIssue == nil)
    #expect(model.apply(worktrees: BusEvent(type: "delta", payload: .object([:]))) == true)
    #expect(model.worktrees?.worktrees.count == 3)
    model.apply(worktrees: BusEvent(type: "unavailable", payload: json(#"{"code":"x","message":"Nope"}"#)))
    #expect(model.worktrees == nil && model.worktreeIssue == "Nope")
    model.apply(worktrees: BusEvent(type: "snapshot", payload: json(#"{"list":"bad"}"#)))
    #expect(model.worktrees == nil && model.worktreeIssue == "Worktree list is unreadable.")
  }

  // MARK: Quota

  static let quotaPayload = json(
    """
    {"quotas":[
      {"provider_name":"openai","base_provider":"openai","source":"headers","available":true,"stale":false,
       "fetched_at":"2025-01-01T00:00:00Z","observed_at":"2025-01-01T00:00:00.500Z",
       "stale_after":"2025-01-01T01:00:00Z",
       "windows":[
         {"id":"rpm","label":"requests","used_percent":42.4,"status":null},
         {"id":"old","label":"old","used_percent":99,"status":"inactive"},
         {"id":"empty","label":"empty","used_percent":null}
       ],
       "facts":[{"id":"plan","label":"plan","value":"pro"},{"id":"none","label":"none","value":null},
                {"id":"credit","label":"credit","value":12.5,"unit":"USD"}]},
      {"provider_name":"anthropic","base_provider":"anthropic","source":"none","available":false,"stale":false,
       "fetched_at":"2025-01-01T00:00:00Z","reason":"unsupported","windows":[],"facts":[]}
    ]}
    """)

  @Test func parsesQuotaSnapshotsLikeTheWeb() throws {
    let quotas = try #require(WorkspaceQuota.parse(Self.quotaPayload))
    #expect(quotas.map(\.providerName) == ["openai", "anthropic"])
    let openai = quotas[0]
    #expect(openai.windows.map(\.id) == ["rpm", "old"])
    #expect(openai.percent == 42.4)
    #expect(openai.facts.map(\.value) == ["pro", "12.5 USD"])
    #expect(openai.observedAt != nil)
    let before = try #require(WorkspaceQuota.date("2025-01-01T00:30:00Z"))
    let after = try #require(WorkspaceQuota.date("2025-01-01T02:00:00Z"))
    #expect(openai.state(now: before) == "42%")
    #expect(openai.state(now: after) == "Stale quota · 42%")
    #expect(quotas[1].state(now: before) == "Quota not tracked")
    #expect(WorkspaceQuota.parse(json(#"{"quotas":[{"provider_name":"x"}]}"#)) == nil)
    #expect(WorkspaceQuota.parse(json(#"{"items":[]}"#)) == nil)
  }

  @Test func resolvesProviderFromModelPrefix() {
    #expect(WorkspaceQuota.provider(model: "openai/gpt-5") == "openai")
    #expect(WorkspaceQuota.provider(model: "gpt-5") == nil)
    #expect(WorkspaceQuota.provider(model: "/gpt") == nil)
    #expect(WorkspaceQuota.amount(12.5) == "12.5" && WorkspaceQuota.amount(3) == "3" && WorkspaceQuota.amount(0.126) == "0.13")
  }

  @Test func quotaEventsAreLive() {
    let (model, _, _) = make()
    model.apply(quota: BusEvent(type: "snapshot", payload: Self.quotaPayload))
    #expect(model.quota(model: "openai/gpt-5")?.percent == 42.4)
    #expect(model.quota(model: "mistral/large") == nil)
    #expect(model.apply(quota: BusEvent(type: "delta", payload: .object([:]))) == true)
    #expect(model.quotaRefreshing)
    model.apply(quota: BusEvent(type: "snapshot", payload: json(#"{"quotas":[]}"#)))
    #expect(!model.quotaRefreshing && model.quota(model: "openai/gpt-5") == nil && model.quotaIssue == nil)
    model.apply(quota: BusEvent(type: "unavailable", payload: .object([:])))
    #expect(model.quotas == nil && model.quotaIssue == "Provider quota is unavailable.")
  }

  // MARK: Compression

  @Test func compressionContract() {
    #expect(WorkspaceCompression.previewPath("chat 1") == "v1/chats/chat%201/trajectory/llm-compress/preview")
    #expect(WorkspaceCompression.applyPath("c") == "v1/chats/c/trajectory/llm-compress/apply")
    #expect(WorkspaceCompression.previewBody() == json(#"{"options":{}}"#))
    #expect(WorkspaceCompression.applyBody(version: 7) == json(#"{"options":{"expected_trajectory_version":7}}"#))
  }

  @Test func previewOnlyProposesAndApplyUsesItsVersion() async throws {
    let preview = json(
      #"{"eligible":true,"trajectory_version":7,"resolved_model":"m","source_messages":12,"approximate_source_tokens":5000}"#)
    let applied = json(
      #"{"applied":true,"source_messages":12,"approximate_source_tokens":5000,"stats":{"before_message_count":12,"after_message_count":2,"before_approx_tokens":5000,"after_approx_tokens":800,"context_messages_modified":0,"tool_messages_modified":0}}"#)
    let (model, posts, calls) = make(call: [.success(preview), .success(applied)])
    await model.prepareCompression(busy: false)
    let proposal = try #require(model.proposal)
    #expect(proposal.version == 7 && proposal.sourceMessages == 12)
    #expect(await calls.count == 1)
    #expect(await calls.last?.path == "v1/chats/chat%201/trajectory/llm-compress/preview")
    await model.compress(proposal, busy: false)
    #expect(await calls.count == 2)
    #expect(await calls.last?.body == json(#"{"options":{"expected_trajectory_version":7}}"#))
    #expect(model.proposal == nil && model.compression == .idle)
    #expect(model.compressed?.afterTokens == 800)
    #expect(await posts.count == 0)
  }

  @Test func ineligibleOrBusyCompressionNeverApplies() async {
    let (model, _, calls) = make(call: [
      .success(json(#"{"eligible":false,"source_messages":1,"approximate_source_tokens":10,"reason":"Too short"}"#))
    ])
    await model.prepareCompression(busy: true)
    #expect(await calls.count == 0 && model.proposal == nil)
    model.dismissCompressionNote()
    await model.prepareCompression(busy: false)
    #expect(model.proposal == nil && model.compression == .failed("Too short"))
    #expect(await calls.count == 1)
  }

  @Test func lostApplyBlocksRetry() async throws {
    let preview = try #require(
      WorkspaceCompressPreview.parse(
        json(#"{"eligible":true,"trajectory_version":3,"source_messages":4,"approximate_source_tokens":900}"#)))
    let (model, _, calls) = make(call: [.failure(http(502))])
    await model.compress(preview, busy: false)
    guard case .uncertain = model.compression else { Issue.record("expected uncertain"); return }
    await model.compress(preview, busy: false)
    await model.prepareCompression(busy: false)
    #expect(await calls.count == 1)
    let (rejected, _, _) = make(call: [.failure(http(409, #"{"detail":"trajectory changed"}"#))])
    await rejected.compress(preview, busy: false)
    #expect(rejected.compression == .failed("Compression failed: trajectory changed"))
  }

  // MARK: Trim, tool refresh and created attach

  @Test func trimContractMatchesWeb() {
    var options = WorkspaceTrimOptions()
    #expect(!options.any)
    options.dropMemories = true
    #expect(
      WorkspaceCompression.trimBody(options)
        == json(
          #"{"options":{"drop_all_context":false,"drop_all_memories":true,"drop_project_information":false,"strip_metering":false}}"#
        ))
    #expect(WorkspaceCompression.trimPreviewPath("chat 1").hasSuffix("/trajectory/transform/preview"))
    #expect(WorkspaceCompression.trimApplyPath("chat 1").hasSuffix("/trajectory/transform/apply"))
    let preview = WorkspaceTrimPreview.parse(
      json(
        #"{"stats":{"before_message_count":10,"after_message_count":8,"before_approx_tokens":1000,"after_approx_tokens":667,"context_messages_modified":2,"tool_messages_modified":0},"actions":["Dropped 2 memories"]}"#
      ))
    #expect(preview?.reduction == 33 && preview?.actions == ["Dropped 2 memories"])
    #expect(WorkspaceTrimPreview.parse(json(#"{"stats":{}}"#)) == nil)
  }

  @Test func trimNeedsAMatchingPreviewBeforeApplying() async throws {
    let stats = #"{"stats":{"before_message_count":4,"after_message_count":4,"before_approx_tokens":2000,"after_approx_tokens":1000}}"#
    let (model, _, calls) = make(call: [.success(json(stats + "")), .success(json(stats))])
    var options = WorkspaceTrimOptions()
    options.dropContext = true
    #expect(await model.trim(options, busy: false) == false)
    await model.previewTrim(options, busy: false)
    #expect(model.trimPreview?.reduction == 50)
    var other = options
    other.stripMetering = true
    #expect(await model.trim(other, busy: false) == false)
    #expect(await calls.count == 1)
    #expect(await model.trim(options, busy: false))
    #expect(await calls.last?.path == WorkspaceCompression.trimApplyPath("chat 1"))
    #expect(model.compressed?.summary.hasPrefix("Context trimmed") == true && model.trimPreview == nil)
  }

  @Test func trimRefusesEmptySelectionAndBusyChat() async {
    let (model, _, calls) = make()
    await model.previewTrim(WorkspaceTrimOptions(), busy: false)
    guard case .failed = model.compression else { Issue.record("expected failed"); return }
    var options = WorkspaceTrimOptions()
    options.dropProjectInformation = true
    await model.previewTrim(options, busy: true)
    #expect(await calls.count == 0)
  }

  @Test func toolRefreshRequiresAMatchingAcknowledgement() async {
    let (model, _, calls) = make(call: [
      .success(json(#"{"chat_id":"chat 1","refreshed":true,"effective_next_turn":true}"#)),
      .success(json(#"{"chat_id":"other","refreshed":true,"effective_next_turn":true}"#)),
    ])
    await model.refreshTools(busy: false)
    #expect(model.toolsRefreshed && model.tools == .idle)
    #expect(await calls.last?.path == "v1/trajectory/refresh-tools")
    #expect(await calls.last?.body == json(#"{"chat_id":"chat 1"}"#))
    await model.refreshTools(busy: false)
    guard case .uncertain = model.tools else { Issue.record("expected uncertain"); return }
    #expect(!model.toolsRefreshed)
    await model.refreshTools(busy: false)
    #expect(await calls.count == 2)
  }

  @Test func attachCreatedReportsTheOutcome() async throws {
    let worktree = try #require(WorkspaceWorktreeList.parse(snapshot: worktreeSnapshot)?.worktrees.first)
    let (pending, _, _) = make()
    pending.observe(attached: nil)
    #expect(await pending.attachCreated(worktree, thread: .object([:]), busy: false) == .pending)
    let (rejected, _, _) = make(post: [.failure(http(422, #"{"detail":"unknown worktree"}"#))])
    #expect(await rejected.attachCreated(worktree, thread: .object([:]), busy: false) == .rejected("unknown worktree"))
    let (lost, _, _) = make(post: [.failure(http(503))])
    guard case .uncertain = await lost.attachCreated(worktree, thread: .object([:]), busy: false) else {
      Issue.record("expected uncertain"); return
    }
    let (busy, posts, _) = make()
    guard case .rejected = await busy.attachCreated(worktree, thread: .object([:]), busy: true) else {
      Issue.record("expected rejected"); return
    }
    #expect(await posts.count == 0)
  }
}
