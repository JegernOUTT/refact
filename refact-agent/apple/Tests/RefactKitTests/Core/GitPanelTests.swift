import Foundation
import Testing

@testable import RefactKit

struct GitPanelTests {
  private func status(_ extra: [String: JSON] = [:]) -> JSON {
    var fields: [String: JSON] = [
      "root": .string("/repo"), "branch": .string("main"), "head_detached": .bool(false),
      "ahead": .number(2), "behind": .number(0), "head_oid": .string("abcdef1234567890"),
      "repo_state": .string("clean"), "staged": .array([]), "unstaged": .array([]),
      "untracked_included": .bool(true),
      "changes": .array([
        .object([
          "relative_path": .string("src/a.swift"), "absolute_path": .string("/repo/src/a.swift"),
          "status": .string("MODIFIED"), "old_path": .null, "staged": .bool(true), "unstaged": .bool(true),
        ]),
        .object([
          "relative_path": .string("new.swift"), "absolute_path": .string("/repo/new.swift"),
          "status": .string("RENAMED"), "old_path": .string("old.swift"), "staged": .bool(true),
          "unstaged": .bool(false),
        ]),
      ]),
      "untracked": .array([.object(["relative_path": .string("notes.md"), "absolute_path": .string("/repo/notes.md")])]),
      "conflicted": .array([]),
    ]
    for (key, value) in extra { fields[key] = value }
    return .object(fields)
  }

  @Test func parsesExtendedStatus() throws {
    let repo = try #require(GitRepoStatus(status()))
    #expect(repo.root == "/repo" && repo.branchLabel == "main" && repo.ahead == 2)
    #expect(repo.changes.map(\.path) == ["src/a.swift", "new.swift"])
    #expect(repo.changes[0].staged && repo.changes[0].unstaged && repo.changes[0].directory == "src")
    #expect(repo.changes[1].oldPath == "old.swift" && repo.changes[1].letter == "R")
    #expect(repo.untracked.map(\.path) == ["notes.md"] && repo.untracked[0].canStage)
    #expect(repo.amendAvailable)
    #expect(repo.change(id: "untracked:notes.md")?.name == "notes.md")
  }

  @Test func mergesLegacyStagedAndUnstagedLists() throws {
    let row: (String, String) -> JSON = { path, state in
      .object(["relative_path": .string(path), "absolute_path": .string("/r/" + path), "status": .string(state)])
    }
    let legacy: JSON = .object([
      "root": .string("/r"), "branch": .null, "head_detached": .bool(true), "ahead": .null, "behind": .null,
      "staged": .array([row("a", "ADDED")]), "unstaged": .array([row("a", "MODIFIED"), row("b", "DELETED")]),
      "untracked_included": .bool(false),
    ])
    let repo = try #require(GitRepoStatus(legacy))
    #expect(repo.changes.map(\.path) == ["a", "b"])
    #expect(repo.changes[0].status == "ADDED" && repo.changes[0].staged && repo.changes[0].unstaged)
    #expect(!repo.changes[1].staged && repo.changes[1].unstaged)
    #expect(repo.branchLabel == "Detached HEAD" && repo.amendAvailable)
  }

  @Test(arguments: ["../escape", "/abs", "a//b", "", "a/./b"])
  func rejectsUnsafePaths(_ path: String) {
    let row: JSON = .object([
      "relative_path": .string(path), "status": .string("MODIFIED"), "old_path": .null,
      "staged": .bool(false), "unstaged": .bool(true),
    ])
    #expect(GitRepoStatus(status(["changes": .array([row])])) == nil)
  }

  @Test func rejectsUnknownStatusAndBlocksAmendDuringMerge() {
    let row: JSON = .object([
      "relative_path": .string("x"), "status": .string("WEIRD"), "old_path": .null,
      "staged": .bool(false), "unstaged": .bool(true),
    ])
    #expect(GitRepoStatus(status(["changes": .array([row])])) == nil)
    #expect(GitRepoStatus(status(["repo_state": .string("merge")]))?.amendAvailable == false)
    #expect(GitRepoStatus(status(["head_oid": .null]))?.amendAvailable == false)
  }

  @Test func inclusionMatchesWebDefaultsAndCommitPaths() throws {
    let repo = try #require(GitRepoStatus(status()))
    var inclusion = GitInclusion()
    #expect(inclusion.included(in: repo).map(\.path) == ["src/a.swift", "new.swift"])
    #expect(GitInclusion.paths(inclusion.included(in: repo)) == ["src/a.swift", "new.swift", "old.swift"])
    inclusion.set(repo.untracked, included: true)
    inclusion.set([repo.changes[0]], included: false)
    #expect(inclusion.included(in: repo).map(\.path) == ["new.swift", "notes.md"])
    let shrunk = try #require(GitRepoStatus(status(["changes": .array([]), "untracked": .array([])])))
    #expect(inclusion.pruned(to: shrunk) == GitInclusion())
  }

  @Test func variantsAreByteCompatibleWithWebEncoder() {
    #expect(
      GitVariant.diff(root: "/repo", paths: ["src/a b.swift"], staged: false, againstHead: true)
        == "diff-eyJyb290IjoiL3JlcG8iLCJwYXRocyI6WyJzcmMvYSBiLnN3aWZ0Il0sInN0YWdlZCI6ZmFsc2UsImFnYWluc3RfaGVhZCI6dHJ1ZX0")
    #expect(
      GitVariant.diff(root: nil, paths: [], staged: true, againstHead: false)
        == "diff-eyJwYXRocyI6W10sInN0YWdlZCI6dHJ1ZSwiYWdhaW5zdF9oZWFkIjpmYWxzZX0")
    #expect(GitVariant.status(roots: ["/repo", "/other"]) == "status-eyJyb290cyI6WyIvcmVwbyIsIi9vdGhlciJdfQ")
    #expect(
      GitVariant.diff(root: "/r\u{01}\n", paths: ["ü\"q"], staged: false, againstHead: false)
        == "diff-eyJyb290IjoiL3JcdTAwMDFcbiIsInBhdGhzIjpbIsO8XCJxIl0sInN0YWdlZCI6ZmFsc2UsImFnYWluc3RfaGVhZCI6ZmFsc2V9")
  }

  @Test func variantsRejectInvalidSelectors() {
    #expect(GitVariant.diff(root: "/r", paths: ["a"], staged: true, againstHead: true) == nil)
    #expect(GitVariant.diff(root: "/r", paths: (0..<33).map { "f\($0)" }, staged: false, againstHead: false) == nil)
    #expect(GitVariant.diff(root: "/r", paths: [String(repeating: "x", count: 600)], staged: false, againstHead: false) == nil)
    #expect(GitVariant.status(roots: []) == nil)
  }

  @Test func requestBodiesFollowEngineContract() throws {
    #expect(
      try GitRequests.paths(root: "/r", paths: ["a", "b"])
        == .object(["root": .string("/r"), "paths": .array([.string("a"), .string("b")])]))
    #expect(throws: GitPanelIssue.emptySelection) { try GitRequests.paths(root: "/r", paths: []) }
    let commit = try GitRequests.commit(root: "/r", message: "  Fix bug \n", paths: ["a"], amend: false)
    #expect(commit["message"] == .string("Fix bug") && commit.object["amend"] == nil)
    #expect(throws: GitPanelIssue.emptyMessage) { try GitRequests.commit(root: "/r", message: " \n", paths: ["a"], amend: false) }
    #expect(throws: GitPanelIssue.emptySelection) { try GitRequests.commit(root: "/r", message: "m", paths: [], amend: false) }
    #expect(try GitRequests.commit(root: "/r", message: "m", paths: [], amend: true)["amend"] == .bool(true))
  }

  @Test func receiptsAreValidated() throws {
    #expect(try GitRequests.stageSummary(.object(["staged": .number(2), "skipped": .number(1)])) == "Staged 2 files · 1 skipped")
    #expect(try GitRequests.unstageSummary(.object(["unstaged": .number(1)])) == "Unstaged 1 file")
    let receipt: JSON = .object([
      "oid": .string("abcdef0123"), "short_oid": .string("abcdef0"), "summary": .string("Fix"),
      "used_git_cli": .bool(false), "hooks_ran": .bool(false),
      "skipped": .array([.object(["path": .string("big.bin"), "reason": .string("binary")])]),
    ])
    #expect(try GitRequests.commitSummary(receipt) == "Committed abcdef0: Fix · skipped big.bin")
    #expect(throws: ClientIssue.payload) { try GitRequests.stageSummary(.object(["ok": .bool(true)])) }
    #expect(throws: ClientIssue.payload) { try GitRequests.commitSummary(.object(["summary": .string("x")])) }
  }

  @Test func mapsEngineErrorsLikeWeb() {
    let hook = HTTPFailure(status: 409, body: Data(#"{"code":"hook_failed","error":"pre-commit: lint failed"}"#.utf8))
    #expect(GitErrorView.make(hook) == GitErrorView(code: "hook_failed", message: "A Git hook rejected the commit.", output: "pre-commit: lint failed"))
    let nothing = HTTPFailure(status: 409, body: Data(#"{"code":"nothing_to_commit","error":"Nothing staged"}"#.utf8))
    #expect(GitErrorView.make(nothing).message == "There is nothing to commit. Nothing staged")
    let denied = GitErrorView.make(HTTPFailure(status: 403))
    #expect(denied.code == "forbidden" && denied.message.contains("permission"))
    #expect(GitErrorView.make(GitPanelIssue.emptyMessage).message == "Enter a commit message.")
  }

  @Test func parsesUnifiedDiffWithLineNumbers() {
    let patch = """
      diff --git a/x b/x
      index 1..2 100644
      --- a/x
      +++ b/x
      @@ -10,3 +10,3 @@ func
       keep
      --- removed dashes
      +added
      \\ No newline at end of file

      """
    let (lines, clipped) = GitDiffLine.parse(patch)
    #expect(!clipped)
    #expect(lines.map(\.kind) == [.file, .meta, .meta, .meta, .hunk, .context, .removed, .added, .meta])
    #expect(lines[5].old == 10 && lines[5].new == 10 && lines[5].text == "keep")
    #expect(lines[6].old == 11 && lines[6].text == "-- removed dashes")
    #expect(lines[7].new == 11 && lines[7].text == "added")
    #expect(GitDiffLine.parse(patch, limit: 3).clipped)
  }

  @Test func diffResultMergesRoots() throws {
    let result = try GitDiffResult(.object(["roots": .array([
      .object(["root": .string("/a"), "patch": .string("p1"), "truncated": .bool(false)]),
      .object(["root": .string("/b"), "patch": .string("p2"), "truncated": .bool(true)]),
    ])]))
    #expect(result.patch == "p1\np2" && result.truncated)
    #expect(throws: ClientIssue.payload) { try GitDiffResult(.object(["roots": .array([.object(["root": .string("/a")])])])) }
  }

  @Test func diffModesFollowChangeState() throws {
    let repo = try #require(GitRepoStatus(status()))
    #expect(GitDiffTarget(root: "/repo", change: repo.changes[0]).modes(nil) == [.head, .staged, .unstaged])
    #expect(GitDiffTarget(root: "/repo", change: repo.changes[1]).modes(nil) == [.head, .staged])
    #expect(GitDiffTarget(root: "/repo", change: repo.untracked[0]).modes(nil) == [.head, .unstaged])
    #expect(GitDiffTarget(root: "/repo", change: repo.changes[1]).paths == ["new.swift", "old.swift"])
  }

  @MainActor @Test func storeAcceptsSnapshotsAndScopesCommitToAdmins() throws {
    let base = try APIClient.validatedURL("https://dev.invalid/p/test-project")
    let member = APIClient(baseURL: base, account: .object([
      "mode": .string("on"),
      "caller": .object(["kind": .string("account"), "account": .object(["id": .string("u1"), "role": .string("user")])]),
    ]))
    let admin = APIClient(baseURL: base)
    defer {
      member.session.invalidateAndCancel()
      admin.session.invalidateAndCancel()
    }
    let store = GitChangesStore(api: member, bus: EventBus(api: member))
    #expect(!store.canCommit)
    #expect(GitChangesStore(api: admin, bus: EventBus(api: admin)).canCommit)
    try store.accept(.object(["roots": .array([status()])]))
    let repo = try #require(store.repo("/repo"))
    store.setIncluded(repo.untracked, in: "/repo", included: true)
    store.setIncluded([repo.changes[0]], in: "/repo", included: false)
    #expect(store.included(in: repo).map(\.path) == ["new.swift", "notes.md"])
    try store.accept(.object(["roots": .array([status(["untracked": .array([])])])]))
    #expect(store.inclusion["/repo"] == GitInclusion(excluded: ["src/a.swift"], includedUntracked: []))
    #expect(throws: ClientIssue.payload) { try store.accept(.object(["roots": .array([.object(["branch": .string("x")])])])) }
    #expect(store.repos.count == 1 && store.loaded)
  }

  @MainActor @Test func memberCommitIsRefusedWithoutRequest() async throws {
    let base = try APIClient.validatedURL("https://dev.invalid/p/test-project")
    let member = APIClient(baseURL: base, account: .object([
      "caller": .object(["account": .object(["id": .string("u1"), "role": .string("user")])])
    ]))
    defer { member.session.invalidateAndCancel() }
    let store = GitChangesStore(api: member, bus: EventBus(api: member))
    try store.accept(.object(["roots": .array([status()])]))
    store.messages["/repo"] = "msg"
    let repo = try #require(store.repo("/repo"))
    #expect(await store.commit(repo, amend: false) == false)
    #expect(store.failure?.message == GitPanelIssue.forbidden.rawValue)
    #expect(store.working == nil && store.messages["/repo"] == "msg")
  }
}
