import Foundation
import Testing

@testable import RefactKit

/// Records lifecycle requests and answers with scripted replies. No network.
actor WorktreeScript {
  struct Call: Sendable {
    let method: String
    let path: String
    let query: [String: String]
    let body: JSON?
  }
  private(set) var calls: [Call] = []
  private var replies: [Result<JSON, Error>]
  init(_ replies: [Result<JSON, Error>]) { self.replies = replies }
  func handle(_ method: String, _ path: String, _ query: [String: String], _ body: JSON?) throws -> JSON {
    calls.append(Call(method: method, path: path, query: query, body: body))
    guard !replies.isEmpty else { return .object([:]) }
    return try replies.removeFirst().get()
  }
}

private func json(_ text: String) -> JSON { try! JSONDecoder().decode(JSON.self, from: Data(text.utf8)) }

private let createdReply = json(
  """
  {"worktree":{"meta":{"id":"w9","kind":"chat","root":"/wt/w9","source_workspace_root":"/repo","repo_root":"/repo",
    "branch":"refact/chat/abc","base_branch":"main","enforce":true},
    "created_at":"","updated_at":"","references":[],"reference_count":0,"status":{"dirty":false}},
   "branch_was_created":true,"dirty_source_warning":true,"warnings":["slow disk"]}
  """)

private let worktree = WorkspaceWorktree(
  id: "w 1", kind: "chat", root: "/wt/w1", sourceRoot: "/repo", branch: "feat", baseBranch: "main", stale: false,
  deleted: false)

@MainActor @Suite struct WorktreeManagerTests {
  func make(_ replies: [Result<JSON, Error>] = []) -> (WorktreeManagerModel, WorktreeScript) {
    let script = WorktreeScript(replies)
    let model = WorktreeManagerModel(
      chatID: "chat/1", transport: { method, path, query, body in try await script.handle(method, path, query, body) })
    return (model, script)
  }

  func http(_ status: Int, _ body: String = "{}") -> HTTPFailure { HTTPFailure(status: status, body: Data(body.utf8)) }

  @Test func requestShapesMatchWebContract() {
    #expect(WorktreeAPI.createBody(branch: " feat ", baseBranch: "main") == json(#"{"kind":"chat","branch":"feat","base_branch":"main"}"#))
    #expect(WorktreeAPI.createBody(branch: "", baseBranch: "") == json(#"{"kind":"chat"}"#))
    #expect(WorktreeAPI.item("w 1") == "v1/worktrees/" + APIClient.segment("w 1"))
    #expect(WorktreeAPI.merge("w1") == "v1/worktrees/w1/merge")
    #expect(
      WorktreeAPI.mergeBody(WorktreeMergeOptions(targetBranch: " main "))
        == json(
          #"{"strategy":"squash","target_branch":"main","delete_after_merge":true,"include_uncommitted":true,"acknowledge_dirty_baseline":false,"generate_commit_message":true}"#
        ))
    #expect(
      WorktreeAPI.deleteQuery(sourceRoot: "/repo", deleteBranch: false, forceReferenced: true)
        == ["source_workspace_root": "/repo", "delete_branch": "false", "force_referenced": "true"])
    #expect(WorktreeAPI.deleteQuery(sourceRoot: "", deleteBranch: true, forceReferenced: false) == ["delete_branch": "true"])
    #expect(WorktreeAPI.defaultBranch(chatID: "ab/c d_e-fghijklmnop") == "refact/chat/ab-c-d_e-fgh")
    #expect(WorktreeAPI.defaultBranch(chatID: "///") == "refact/chat/chat")
    #expect(WorktreeAPI.diffVariant(worktree) != nil)
  }

  @Test func parsesCreateDiffMergeAndDelete() throws {
    let created = try #require(WorktreeCreated.parse(createdReply))
    #expect(created.worktree.id == "w9" && created.rollbackEligible && created.branchWasCreated)
    #expect(created.warnings.count == 2 && created.warnings.last == "slow disk")
    #expect(WorktreeCreated.parse(json(#"{"worktree":{}}"#)) == nil)

    let diff = try #require(
      WorktreeDiff.parse(
        json(
          #"{"id":"w1","ahead":2,"behind":0,"status":{"dirty":true},"files":[{"path":"a.swift","status":"modified","source":"committed","additions":3,"deletions":1},{"path":"b","old_path":"c","status":"renamed","source":"staged"}],"stats":{"files_changed":2,"additions":3,"deletions":1},"patch":"diff --git","patch_truncated":true}"#
        )))
    #expect(diff.files.map(\.path) == ["a.swift", "b"] && diff.files[1].oldPath == "c")
    #expect(diff.summary == "2 files · +3 −1 · 2 ahead · uncommitted" && diff.patchTruncated)
    #expect(WorktreeDiff.parse(json(#"{"id":"w1"}"#)) == nil)

    let conflict = try #require(
      WorktreeMergeOutcome.parse(json(#"{"status":"conflict","merged":false,"conflict":{"files":["x.rs"],"aborted":true,"merge_in_progress":false,"instructions":""}}"#)))
    #expect(conflict.conflicted && !conflict.completed && conflict.conflictFiles == ["x.rs"])
    let merged = try #require(
      WorktreeMergeOutcome.parse(json(#"{"merged":true,"cleanup":{"worktree_deleted":true,"warnings":["w"]}}"#)))
    #expect(merged.completed && merged.cleanedUp && merged.summary == "Merge completed. Worktree removed. w")
    let noop = try #require(WorktreeMergeOutcome.parse(json(#"{"status":"nothing_to_merge"}"#)))
    #expect(noop.completed)
    #expect(WorktreeMergeOutcome.parse(json(#"{"success":false,"merged":true}"#))?.completed == false)

    #expect(WorktreeDeleteOutcome.parse(json(#"{"deleted":true,"branch_deleted":true,"warnings":[]}"#))?.summary == "Worktree and branch deleted.")
    #expect(WorktreeDeleteOutcome.parse(json(#"{}"#)) == nil)
  }

  @Test func createAttachesTheNewCheckout() async {
    let (model, script) = make([.success(createdReply)])
    var attached: [String] = []
    await model.create(branch: "refact/chat/abc", baseBranch: "main", blocked: nil) { worktree in
      attached.append(worktree.id)
      return .attached
    }
    let calls = await script.calls
    #expect(calls.count == 1 && calls[0].method == "POST" && calls[0].path == "v1/worktrees")
    #expect(attached == ["w9"] && model.phase == .idle)
    #expect(model.notice?.hasPrefix("Created refact/chat/abc and attached it") == true)
  }

  @Test func refusedAttachRollsBackOnlyTheFreshCheckout() async {
    let (model, script) = make([.success(createdReply), .success(json(#"{"deleted":true,"branch_deleted":true}"#))])
    await model.create(branch: "x", baseBranch: "main", blocked: nil) { _ in .rejected("busy") }
    let calls = await script.calls
    #expect(calls.count == 2 && calls[1].method == "DELETE" && calls[1].path == "v1/worktrees/w9")
    #expect(calls[1].query == ["source_workspace_root": "/repo", "delete_branch": "true"])
    guard case .failed(let text) = model.phase else { Issue.record("expected failed: \(model.phase)"); return }
    #expect(text.contains("was deleted"))
  }

  @Test func unconfirmedAttachKeepsTheCheckout() async {
    let (model, script) = make([.success(createdReply)])
    await model.create(branch: "x", baseBranch: "main", blocked: nil) { _ in .uncertain("timeout") }
    #expect(await script.calls.count == 1)
    guard case .uncertain(let text) = model.phase else { Issue.record("expected uncertain"); return }
    #expect(text.contains("retained (w9"))
    // Blocked until dismissed.
    await model.create(branch: "y", baseBranch: "main", blocked: nil) { _ in .attached }
    #expect(await script.calls.count == 1)
  }

  @Test func createNeverPostsWhenBlockedOrBaseMissing() async {
    let (model, script) = make()
    await model.create(branch: "x", baseBranch: "main", blocked: "Checkout managed by the task lifecycle.") { _ in .attached }
    await model.create(branch: "x", baseBranch: "  ", blocked: nil) { _ in .attached }
    #expect(await script.calls.isEmpty)
    #expect(model.phase == .failed("Choose a base branch."))
  }

  @Test func mergeSendsScopedRequestAndReportsConflicts() async throws {
    let (model, script) = make([
      .success(json(#"{"status":"conflict","conflict_files":["a","b"]}"#)),
      .success(json(#"{"merged":true}"#)),
    ])
    var options = WorktreeMergeOptions(targetBranch: "main")
    options.strategy = .merge
    let first = await model.merge(worktree, options: options, busy: false)
    #expect(first?.conflictFiles == ["a", "b"])
    guard case .failed = model.phase else { Issue.record("expected failed"); return }
    let calls = await script.calls
    #expect(calls[0].path == WorktreeAPI.merge("w 1") && calls[0].query == ["source_workspace_root": "/repo"])
    #expect(calls[0].body?["strategy"].string == "merge")
    let second = await model.merge(worktree, options: options, busy: false)
    #expect(second?.completed == true && model.phase == .idle && model.notice == "Merge completed.")
  }

  @Test func staleCheckoutCannotBeMerged() async {
    let (model, script) = make()
    let stale = WorkspaceWorktree(id: "w", kind: "chat", root: "/w", sourceRoot: "/repo", branch: "feat",
      baseBranch: "main", stale: true, deleted: false)
    let result = await model.merge(stale, options: WorktreeMergeOptions(targetBranch: "main"), busy: false)
    #expect(result == nil)
    #expect(model.phase.message?.contains("stale") == true)
    #expect(await script.calls.isEmpty)
  }

  @Test func mergeAndDeleteRefuseTaskOrBusyCheckouts() async {
    let (model, script) = make()
    let task = WorkspaceWorktree(
      id: "t", kind: "task_agent", root: "/t", sourceRoot: "/repo", branch: nil, baseBranch: nil, stale: false,
      deleted: false)
    _ = await model.merge(task, options: WorktreeMergeOptions(targetBranch: "main"), busy: false)
    _ = await model.delete(worktree, deleteBranch: true, forceReferenced: true, busy: true)
    #expect(await script.calls.isEmpty)
  }

  @Test func deleteOutcomesAreNeverAssumed() async {
    let (model, script) = make([
      .success(json(#"{"deleted":false,"branch_deleted":false,"warnings":[]}"#)),
      .failure(URLError(.timedOut)),
    ])
    let first = await model.delete(worktree, deleteBranch: false, forceReferenced: true, busy: false)
    #expect(first?.deleted == false)
    guard case .uncertain = model.phase else { Issue.record("expected uncertain"); return }
    model.dismiss()
    _ = await model.delete(worktree, deleteBranch: false, forceReferenced: true, busy: false)
    guard case .uncertain(let text) = model.phase else { Issue.record("expected uncertain"); return }
    #expect(text.contains("Delete outcome unknown"))
    let calls = await script.calls
    #expect(calls.count == 2 && calls[0].query["force_referenced"] == "true" && calls[0].body == nil)
  }

  @Test func definiteFailuresAreReported() async {
    let (model, _) = make([.failure(http(409, #"{"detail":"branch exists"}"#))])
    await model.create(branch: "x", baseBranch: "main", blocked: nil) { _ in .attached }
    guard case .failed(let text) = model.phase else { Issue.record("expected failed: \(model.phase)"); return }
    #expect(text.hasPrefix("Create failed"))
  }

  @Test func diffEventsAreScopedToTheWorktree() {
    let (model, _) = make()
    let snapshot = json(#"{"id":"w 1","files":[],"stats":{"files_changed":0},"patch":""}"#)
    model.apply(diff: BusEvent(type: "snapshot", payload: snapshot), id: "w 1")
    #expect(model.diff?.filesChanged == 0 && model.diffIssue == nil)
    model.apply(diff: BusEvent(type: "snapshot", payload: snapshot), id: "other")
    #expect(model.diff == nil && model.diffIssue != nil)
    #expect(model.apply(diff: BusEvent(type: "delta", payload: .object([:])), id: "w 1"))
  }
}
