import Foundation
import SwiftUI

// MARK: - Contract (web services/refact/worktrees.ts, features/Worktrees)

typealias WorktreeTransport = @Sendable (
  _ method: String, _ path: String, _ query: [String: String], _ body: JSON?
) async throws -> JSON

enum WorktreeMergeStrategy: String, CaseIterable, Identifiable, Sendable {
  case squash, merge
  var id: String { rawValue }
  var title: String { self == .squash ? "Squash merge" : "Regular merge" }
  var hint: String { self == .squash ? "Combine all commits into one" : "Keep the commit history" }
}

struct WorktreeMergeOptions: Equatable, Sendable {
  var strategy: WorktreeMergeStrategy = .squash
  var targetBranch: String
  var deleteAfterMerge = true
  var includeUncommitted = true
  var acknowledgeDirtyBaseline = false
}

enum WorktreeAPI {
  static func collection() -> String { "v1/worktrees" }
  static func item(_ id: String) -> String { "v1/worktrees/\(APIClient.segment(id))" }
  static func merge(_ id: String) -> String { item(id) + "/merge" }

  static func scope(_ sourceRoot: String) -> [String: String] {
    sourceRoot.isEmpty ? [:] : ["source_workspace_root": sourceRoot]
  }

  /// Web `handleCreate`: a chat-kind checkout; blank fields are omitted so the engine picks defaults.
  static func createBody(branch: String, baseBranch: String) -> JSON {
    var body: [String: JSON] = ["kind": .string("chat")]
    let branch = branch.trimmingCharacters(in: .whitespacesAndNewlines)
    let base = baseBranch.trimmingCharacters(in: .whitespacesAndNewlines)
    if !branch.isEmpty { body["branch"] = .string(branch) }
    if !base.isEmpty { body["base_branch"] = .string(base) }
    return .object(body)
  }

  static func mergeBody(_ options: WorktreeMergeOptions) -> JSON {
    var body: [String: JSON] = [
      "strategy": .string(options.strategy.rawValue),
      "delete_after_merge": .bool(options.deleteAfterMerge),
      "include_uncommitted": .bool(options.includeUncommitted),
      "acknowledge_dirty_baseline": .bool(options.acknowledgeDirtyBaseline),
      "generate_commit_message": .bool(true),
    ]
    let target = options.targetBranch.trimmingCharacters(in: .whitespacesAndNewlines)
    if !target.isEmpty { body["target_branch"] = .string(target) }
    return .object(body)
  }

  static func deleteQuery(sourceRoot: String, deleteBranch: Bool, forceReferenced: Bool) -> [String: String] {
    var query = scope(sourceRoot)
    query["delete_branch"] = deleteBranch ? "true" : "false"
    if forceReferenced { query["force_referenced"] = "true" }
    return query
  }

  /// `workspace.worktrees` diff selector (web `useGetWorktreeDiffQuery`).
  static func diffVariant(_ worktree: WorkspaceWorktree, maxPatchBytes: Int = 200_000) -> String? {
    EventBus.variant(
      "diff",
      [
        "id": .string(worktree.id),
        "source_workspace_root": worktree.sourceRoot.isEmpty ? nil : JSON.string(worktree.sourceRoot),
        "max_patch_bytes": .number(Double(maxPatchBytes)),
      ])
  }

  /// Web `defaultBranchName`.
  static func defaultBranch(chatID: String) -> String {
    let mapped = chatID.map { char -> Character in
      char.isASCII && (char.isLetter || char.isNumber || char == "_" || char == "-") ? char : "-"
    }
    var component = String(mapped).trimmingCharacters(in: CharacterSet(charactersIn: "-"))
    if component.isEmpty { component = "chat" }
    let seed = String(component.prefix(12))
    return "refact/chat/\(seed.isEmpty ? "chat" : seed)"
  }
}

// MARK: - Responses

struct WorktreeCreated: Equatable, Sendable {
  let worktree: WorkspaceWorktree
  let unreferenced: Bool
  let branchWasCreated: Bool
  let warnings: [String]

  static func parse(_ json: JSON) -> WorktreeCreated? {
    let record = json["worktree"]
    guard let worktree = WorkspaceWorktree.parse(record["meta"]) else { return nil }
    var warnings = json["warnings"].array.compactMap(\.string)
    if json["dirty_source_warning"].bool == true {
      warnings.insert("The source checkout has uncommitted changes that are not in the worktree.", at: 0)
    }
    let unreferenced =
      (record["reference_count"].int ?? 0) == 0 && record["references"].array.isEmpty
      && record["referencing_chat_ids"].array.isEmpty
    return WorktreeCreated(
      worktree: worktree, unreferenced: unreferenced, branchWasCreated: json["branch_was_created"].bool ?? false,
      warnings: warnings)
  }

  /// Web rollback guard: only a fresh, unreferenced chat checkout is removed after a refused attach.
  var rollbackEligible: Bool { worktree.kind == "chat" && unreferenced }
}

struct WorktreeDiffFile: Equatable, Identifiable, Sendable {
  let path: String
  let oldPath: String?
  let status: String
  let source: String
  let additions: Int?
  let deletions: Int?
  var id: String { source + ":" + path }
}

struct WorktreeDiff: Equatable, Sendable {
  let id: String
  let branch: String?
  let baseBranch: String?
  let ahead: Int?
  let behind: Int?
  let dirty: Bool
  let files: [WorktreeDiffFile]
  let filesChanged: Int
  let additions: Int
  let deletions: Int
  let patch: String
  let patchTruncated: Bool

  static func parse(_ json: JSON) -> WorktreeDiff? {
    guard let id = json["id"].string, case .array(let files) = json["files"], case .object = json["stats"] else {
      return nil
    }
    let stats = json["stats"]
    return WorktreeDiff(
      id: id, branch: json["branch"].string, baseBranch: json["base_branch"].string, ahead: json["ahead"].int,
      behind: json["behind"].int, dirty: json["status"]["dirty"].bool ?? false,
      files: files.compactMap { file in
        guard let path = file["path"].string else { return nil }
        return WorktreeDiffFile(
          path: path, oldPath: file["old_path"].string, status: file["status"].string ?? "",
          source: file["source"].string ?? "", additions: file["additions"].int, deletions: file["deletions"].int)
      },
      filesChanged: stats["files_changed"].int ?? files.count, additions: stats["additions"].int ?? 0,
      deletions: stats["deletions"].int ?? 0, patch: json["patch"].string ?? "",
      patchTruncated: json["patch_truncated"].bool ?? false)
  }

  var summary: String {
    var parts = ["\(filesChanged) file\(filesChanged == 1 ? "" : "s")", "+\(additions) −\(deletions)"]
    if let ahead, ahead > 0 { parts.append("\(ahead) ahead") }
    if let behind, behind > 0 { parts.append("\(behind) behind") }
    if dirty { parts.append("uncommitted") }
    return parts.joined(separator: " · ")
  }
}

struct WorktreeMergeOutcome: Equatable, Sendable {
  let merged: Bool
  let conflicted: Bool
  let nothingToMerge: Bool
  let cleanedUp: Bool
  let conflictFiles: [String]
  let warnings: [String]
  let message: String?
  let refused: Bool

  static func parse(_ json: JSON) -> WorktreeMergeOutcome? {
    guard case .object = json else { return nil }
    let conflict = json["conflict"]
    var hasConflict = false
    if case .object = conflict { hasConflict = true }
    let conflicted =
      hasConflict || json["has_conflicts"].bool == true || json["conflicted"].bool == true
      || json["status"].string == "conflict"
    let cleanup = json["cleanup"]
    let files = conflict["files"].array.compactMap(\.string)
    return WorktreeMergeOutcome(
      merged: json["merged"].bool == true && !conflicted, conflicted: conflicted,
      nothingToMerge: json["status"].string == "nothing_to_merge",
      cleanedUp: cleanup["worktree_deleted"].bool == true || cleanup["registry_deleted"].bool == true
        || json["deleted"].bool == true,
      conflictFiles: files.isEmpty ? json["conflict_files"].array.compactMap(\.string) : files,
      warnings: json["warnings"].array.compactMap(\.string) + cleanup["warnings"].array.compactMap(\.string),
      message: json["message"].string ?? json["status"].string, refused: json["success"].bool == false)
  }

  var completed: Bool { !conflicted && !refused && (merged || nothingToMerge) }

  var summary: String {
    if refused { return message ?? "Merge was not applied." }
    if conflicted {
      let files = conflictFiles.isEmpty ? "" : " " + conflictFiles.prefix(5).joined(separator: ", ")
      return "Merge conflicts detected.\(files) Resolve them in the worktree before retrying."
    }
    var text = merged ? "Merge completed." : nothingToMerge ? "Nothing to merge." : (message ?? "Merge finished.")
    if cleanedUp { text += " Worktree removed." }
    if !warnings.isEmpty { text += " " + warnings.joined(separator: " ") }
    return text
  }
}

struct WorktreeDeleteOutcome: Equatable, Sendable {
  let deleted: Bool
  let branchDeleted: Bool
  let affectedChats: Int
  let warnings: [String]

  static func parse(_ json: JSON) -> WorktreeDeleteOutcome? {
    guard let deleted = json["deleted"].bool else { return nil }
    return WorktreeDeleteOutcome(
      deleted: deleted, branchDeleted: json["branch_deleted"].bool ?? false,
      affectedChats: json["affected_reference_count"].int ?? 0, warnings: json["warnings"].array.compactMap(\.string))
  }

  var summary: String {
    guard deleted else { return "Delete not confirmed; worktree retained. Inspect it before retrying." }
    var text = branchDeleted ? "Worktree and branch deleted." : "Worktree deleted."
    if !warnings.isEmpty { text += " " + warnings.joined(separator: " ") }
    return text
  }
}

/// What happened to the `set_params` attach that follows a create.
enum WorktreeAttachOutcome: Equatable, Sendable {
  case attached
  case pending
  case rejected(String)
  case uncertain(String)
}

// MARK: - Model

/// Registered worktree lifecycle for one chat. Every mutation runs only after the view's
/// explicit confirmation; reads use the live `workspace.worktrees` diff projection.
@MainActor final class WorktreeManagerModel: ObservableObject {
  @Published private(set) var phase: ComposerPhase = .idle
  @Published private(set) var notice: String?
  @Published private(set) var diff: WorktreeDiff?
  @Published private(set) var diffIssue: String?
  @Published private(set) var lastMerge: WorktreeMergeOutcome?

  let chatID: String
  private let transport: WorktreeTransport

  init(chatID: String, transport: @escaping WorktreeTransport) {
    self.chatID = chatID
    self.transport = transport
  }

  convenience init(api: APIClient, chatID: String) {
    self.init(
      chatID: chatID,
      transport: { method, path, query, body in try await api.json(path, method: method, query: query, body: body) })
  }

  // MARK: Diff (read-only)

  func watchDiff(_ worktree: WorkspaceWorktree, bus: EventBus) async {
    diff = nil
    diffIssue = nil
    guard let variant = WorktreeAPI.diffVariant(worktree) else {
      diffIssue = "The worktree selector is too long."
      return
    }
    do {
      for try await event in bus.events("workspace.worktrees", variant: variant) {
        if apply(diff: event, id: worktree.id) { bus.refresh("workspace.worktrees", variant: variant) }
      }
    } catch is CancellationError {
    } catch {
      diffIssue = error.localizedDescription
    }
  }

  @discardableResult func apply(diff event: BusEvent, id: String) -> Bool {
    switch event.type {
    case "snapshot":
      let parsed = WorktreeDiff.parse(event.payload)
      diff = parsed?.id == id ? parsed : nil
      diffIssue = diff == nil ? "The worktree diff is unreadable." : nil
    case "delta": return true
    case "reset": diff = nil
    case "unavailable":
      diff = nil
      diffIssue = event.payload["message"].string ?? "Worktree diff unavailable."
    default: break
    }
    return false
  }

  // MARK: Create

  /// Creates a chat checkout, then asks `attach` to scope this chat to it. A refused attach
  /// removes the fresh unreferenced checkout; an unconfirmed one keeps it for inspection.
  func create(
    branch: String, baseBranch: String, blocked: String?,
    attach: (WorkspaceWorktree) async -> WorktreeAttachOutcome
  ) async {
    guard !phase.blocked else { return }
    notice = nil
    if let blocked {
      phase = .failed(blocked)
      return
    }
    guard !baseBranch.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
      phase = .failed("Choose a base branch.")
      return
    }
    phase = .working("Creating worktree…")
    let created: WorktreeCreated
    do {
      let reply = try await transport(
        "POST", WorktreeAPI.collection(), [:], WorktreeAPI.createBody(branch: branch, baseBranch: baseBranch))
      guard let parsed = WorktreeCreated.parse(reply) else {
        phase = .uncertain("Create outcome not confirmed. Check the worktree list before retrying.")
        return
      }
      created = parsed
    } catch {
      let failure = ComposerCommands.failure(error)
      phase = failure.definite
        ? .failed("Create failed: \(failure.message)")
        : .uncertain("Create outcome unknown: \(failure.message) Check the worktree list before retrying.")
      return
    }
    let label = created.worktree.label
    switch await attach(created.worktree) {
    case .attached:
      phase = .idle
      notice = (["Created \(label) and attached it to this chat."] + created.warnings).joined(separator: " ")
    case .pending:
      phase = .idle
      notice = (["Created \(label); waiting for the chat to confirm the attachment."] + created.warnings)
        .joined(separator: " ")
    case .uncertain(let reason):
      phase = .uncertain(
        "Attachment not confirmed; created worktree retained (\(created.worktree.id) at \(created.worktree.root)). \(reason)")
    case .rejected(let reason):
      guard created.rollbackEligible else {
        phase = .failed("Attach failed: \(reason) Created worktree retained at \(created.worktree.root).")
        return
      }
      await rollback(created.worktree, reason: reason)
    }
  }

  private func rollback(_ worktree: WorkspaceWorktree, reason: String) async {
    do {
      let reply = try await transport(
        "DELETE", WorktreeAPI.item(worktree.id),
        WorktreeAPI.deleteQuery(sourceRoot: worktree.sourceRoot, deleteBranch: true, forceReferenced: false), nil)
      if WorktreeDeleteOutcome.parse(reply)?.deleted == true {
        phase = .failed("Attach failed: \(reason) The created worktree was deleted.")
      } else {
        phase = .uncertain("Cleanup not confirmed for \(worktree.id) at \(worktree.root). Inspect it before another action.")
      }
    } catch {
      phase = .uncertain(
        "Cleanup not confirmed for \(worktree.id): \(ComposerCommands.failure(error).message) Inspect it before another action.")
    }
  }

  // MARK: Merge / delete

  static func refusal(_ worktree: WorkspaceWorktree, busy: Bool) -> String? {
    if worktree.taskManaged { return "Checkout managed by the task lifecycle." }
    if worktree.deleted { return "This worktree was already deleted." }
    if busy { return "Wait for the chat to finish before changing worktrees." }
    return nil
  }

  /// Call only after the user confirmed `options`.
  func merge(_ worktree: WorkspaceWorktree, options: WorktreeMergeOptions, busy: Bool) async -> WorktreeMergeOutcome? {
    guard !phase.blocked else { return nil }
    notice = nil
    lastMerge = nil
    if let reason = Self.refusal(worktree, busy: busy) {
      phase = .failed(reason)
      return nil
    }
    guard !worktree.stale else {
      phase = .failed("This checkout is stale. Refresh Worktrees before merging.")
      return nil
    }
    phase = .working("Merging \(worktree.label)…")
    do {
      let reply = try await transport(
        "POST", WorktreeAPI.merge(worktree.id), WorktreeAPI.scope(worktree.sourceRoot), WorktreeAPI.mergeBody(options))
      guard let outcome = WorktreeMergeOutcome.parse(reply) else {
        phase = .uncertain("Merge outcome not confirmed. Inspect the target branch before retrying.")
        return nil
      }
      lastMerge = outcome
      if outcome.completed {
        phase = .idle
        notice = outcome.summary
      } else {
        phase = .failed(outcome.summary)
      }
      return outcome
    } catch {
      let failure = ComposerCommands.failure(error)
      phase = failure.definite
        ? .failed("Merge failed: \(failure.message)")
        : .uncertain("Merge outcome unknown: \(failure.message) Inspect the target branch before retrying.")
      return nil
    }
  }

  /// Call only after the user confirmed the deletion. Referenced checkouts need `forceReferenced`.
  func delete(_ worktree: WorkspaceWorktree, deleteBranch: Bool, forceReferenced: Bool, busy: Bool) async
    -> WorktreeDeleteOutcome?
  {
    guard !phase.blocked else { return nil }
    notice = nil
    if let reason = Self.refusal(worktree, busy: busy) {
      phase = .failed(reason)
      return nil
    }
    phase = .working("Deleting \(worktree.label)…")
    do {
      let reply = try await transport(
        "DELETE", WorktreeAPI.item(worktree.id),
        WorktreeAPI.deleteQuery(sourceRoot: worktree.sourceRoot, deleteBranch: deleteBranch, forceReferenced: forceReferenced),
        nil)
      guard let outcome = WorktreeDeleteOutcome.parse(reply) else {
        phase = .uncertain("Delete outcome not confirmed. Check the worktree list before retrying.")
        return nil
      }
      if outcome.deleted {
        phase = .idle
        notice = outcome.summary
      } else {
        phase = .uncertain(outcome.summary)
      }
      return outcome
    } catch {
      let failure = ComposerCommands.failure(error)
      phase = failure.definite
        ? .failed("Delete failed: \(failure.message)")
        : .uncertain("Delete outcome unknown: \(failure.message) Check the worktree list before retrying.")
      return nil
    }
  }

  func dismiss() {
    guard !phase.working else { return }
    phase = .idle
    notice = nil
  }
}

// MARK: - View

#if !os(watchOS)
  /// Web `WorktreeMenu` + `CreateWorktreeModal` + `MergeWorktreeModal` + `WorktreeDiffPanel`:
  /// create-and-attach, review changes, merge and delete. Mutations always ask first.
  struct WorktreeLifecycleSheet: View {
    @ObservedObject var manager: WorktreeManagerModel
    let bus: EventBus
    let chatID: String
    let list: WorkspaceWorktreeList?
    let attached: WorkspaceWorktree?
    let busy: Bool
    let blocked: String?
    let attach: (WorkspaceWorktree) async -> WorktreeAttachOutcome
    let detach: () async -> Void

    @State private var branch = ""
    @State private var baseBranch = ""
    @State private var reviewing: WorkspaceWorktree?
    @State private var merging: WorkspaceWorktree?
    @State private var deleting: WorkspaceWorktree?
    @Environment(\.dismiss) private var dismiss

    private var worktrees: [WorkspaceWorktree] { list?.selectable ?? [] }

    var body: some View {
      NavigationStack {
        Form {
          if let message = manager.phase.message {
            Section {
              Text(message).foregroundStyle(manager.phase.working ? Color.secondary : Color.orange)
              if !manager.phase.working { Button("Dismiss") { manager.dismiss() } }
            }
          } else if let notice = manager.notice {
            Section { Text(notice) }
          }
          Section {
            TextField("Branch name", text: $branch, prompt: Text(WorktreeAPI.defaultBranch(chatID: chatID)))
              .autocorrectionDisabled()
            TextField("Base branch", text: $baseBranch, prompt: Text(list?.sourceBranch ?? "Current branch unavailable"))
              .autocorrectionDisabled()
            Button("Create and Attach") { create() }
              .disabled(blocked != nil || manager.phase.blocked || effectiveBase.isEmpty)
          } header: {
            Text("New worktree")
          } footer: {
            Text(blocked ?? "Creates a git worktree from the base branch and attaches it to this chat.")
          }
          Section("Worktrees") {
            if list == nil { Text("Loading worktrees…").foregroundStyle(.secondary) }
            if list != nil && worktrees.isEmpty { Text("No worktrees yet.").foregroundStyle(.secondary) }
            ForEach(worktrees) { worktree in row(worktree) }
          }
        }
        .formStyle(.grouped)
        .navigationTitle("Worktrees").compactDialogTitle()
        .toolbar { ToolbarItem(placement: .cancellationAction) { Button("Done") { dismiss() } } }
        .sheet(item: $reviewing) { worktree in
          WorktreeDiffSheet(manager: manager, bus: bus, worktree: worktree)
        }
        .sheet(item: $merging) { worktree in
          if list?.worktrees.contains(worktree) == true && worktree.attachable {
            WorktreeMergeSheet(manager: manager, worktree: worktree, busy: busy)
          } else {
            VStack {
              Text("This checkout has changed. Review it again before merging.")
              Button("Close") { merging = nil }
            }.padding()
          }
        }
        .confirmationDialog(
          "Delete worktree?", isPresented: Binding(get: { deleting != nil }, set: { if !$0 { deleting = nil } }),
          titleVisibility: .visible, presenting: deleting
        ) { worktree in
          Button("Delete Worktree", role: .destructive) { remove(worktree, branch: false) }
          if worktree.branch != nil {
            Button("Delete Worktree and Branch", role: .destructive) { remove(worktree, branch: true) }
          }
          Button("Cancel", role: .cancel) { deleting = nil }
        } message: { worktree in
          Text(
            "Removes \(worktree.root) and any uncommitted changes in it. Chats using this checkout lose it. Stop its terminals first; they may keep running without being accessible. This can't be undone."
          )
        }
        .onAppear { if baseBranch.isEmpty { baseBranch = list?.sourceBranch ?? "" } }
      }
      .worktreeSheetFrame(minWidth: 340, idealWidth: 460, minHeight: 380)
    }

    private var effectiveBase: String { baseBranch.trimmingCharacters(in: .whitespacesAndNewlines) }

    private func row(_ worktree: WorkspaceWorktree) -> some View {
      let refusal = WorktreeManagerModel.refusal(worktree, busy: busy)
      return VStack(alignment: .leading, spacing: 4) {
        HStack {
          Text(worktree.label).font(.body.weight(.medium)).lineLimit(1)
          if worktree.id == attached?.id { Text("Attached").font(.caption).foregroundStyle(.tint) }
          Spacer(minLength: 0)
        }
        Text(worktree.detail).font(.caption).foregroundStyle(.secondary).lineLimit(1)
        HStack(spacing: 12) {
          Button("Changes") { reviewing = worktree }
          Button("Merge…") { merging = worktree }
            .disabled(refusal != nil || manager.phase.blocked || worktree.stale)
          Button("Delete…", role: .destructive) { deleting = worktree }
            .disabled(refusal != nil || manager.phase.blocked)
        }
        .buttonStyle(.borderless)
        .font(.callout)
      }
      .padding(.vertical, 2)
      .accessibilityElement(children: .contain)
    }

    private func create() {
      let branch = self.branch.trimmingCharacters(in: .whitespacesAndNewlines)
      let name = branch.isEmpty ? WorktreeAPI.defaultBranch(chatID: chatID) : branch
      Task {
        await manager.create(branch: name, baseBranch: effectiveBase, blocked: blocked, attach: attach)
        if manager.phase == .idle { self.branch = "" }
      }
    }

    private func remove(_ worktree: WorkspaceWorktree, branch: Bool) {
      deleting = nil
      let wasAttached = worktree.id == attached?.id
      Task {
        let outcome = await manager.delete(worktree, deleteBranch: branch, forceReferenced: true, busy: busy)
        if outcome?.deleted == true && wasAttached { await detach() }
      }
    }
  }

  struct WorktreeDiffSheet: View {
    @ObservedObject var manager: WorktreeManagerModel
    let bus: EventBus
    let worktree: WorkspaceWorktree
    @Environment(\.dismiss) private var dismiss

    var body: some View {
      NavigationStack {
        List {
          if let diff = manager.diff {
            Section {
              Text(diff.summary)
              if let base = diff.baseBranch { LabeledContent("Base", value: base) }
            }
            Section("Files") {
              if diff.files.isEmpty { Text("No changes.").foregroundStyle(.secondary) }
              ForEach(diff.files) { file in
                HStack(alignment: .firstTextBaseline) {
                  Text(file.status.prefix(1).uppercased()).font(.caption.monospaced()).foregroundStyle(.secondary)
                  VStack(alignment: .leading, spacing: 2) {
                    Text(file.path).font(.callout.monospaced()).lineLimit(2).truncationMode(.middle)
                    if let old = file.oldPath { Text("from \(old)").font(.caption).foregroundStyle(.secondary) }
                  }
                  Spacer(minLength: 4)
                  Text("+\(file.additions ?? 0) −\(file.deletions ?? 0)").font(.caption.monospaced())
                    .foregroundStyle(.secondary)
                }
              }
            }
            if !diff.patch.isEmpty {
              Section(diff.patchTruncated ? "Patch (truncated)" : "Patch") {
                ScrollView(.horizontal) {
                  Text(diff.patch).font(.caption.monospaced()).textSelection(.enabled)
                    .fixedSize(horizontal: true, vertical: false)
                }
              }
            }
          } else if let issue = manager.diffIssue {
            Text(issue).foregroundStyle(.orange)
          } else {
            ProgressView("Loading changes…")
          }
        }
        .navigationTitle(worktree.label)
        .toolbar { ToolbarItem(placement: .cancellationAction) { Button("Done") { dismiss() } } }
      }
      .task(id: worktree.id) { await manager.watchDiff(worktree, bus: bus) }
      .worktreeSheetFrame(minWidth: 380, idealWidth: 620, minHeight: 420)
    }
  }

  struct WorktreeMergeSheet: View {
    @ObservedObject var manager: WorktreeManagerModel
    let worktree: WorkspaceWorktree
    let busy: Bool
    @State private var options: WorktreeMergeOptions
    @State private var confirming = false
    @Environment(\.dismiss) private var dismiss

    init(manager: WorktreeManagerModel, worktree: WorkspaceWorktree, busy: Bool) {
      self._manager = ObservedObject(wrappedValue: manager)
      self.worktree = worktree
      self.busy = busy
      self._options = State(initialValue: WorktreeMergeOptions(targetBranch: worktree.baseBranch ?? "main"))
    }

    var body: some View {
      NavigationStack {
        Form {
          Section {
            Picker("Strategy", selection: $options.strategy) {
              ForEach(WorktreeMergeStrategy.allCases) { strategy in Text(strategy.title).tag(strategy) }
            }
            TextField("Target branch", text: $options.targetBranch).autocorrectionDisabled()
          } footer: {
            Text(options.strategy.hint)
          }
          Section {
            Toggle("Commit uncommitted worktree changes first", isOn: $options.includeUncommitted)
            Toggle("Delete worktree after merge", isOn: $options.deleteAfterMerge)
            Toggle("Merge even if the target checkout has uncommitted changes", isOn: $options.acknowledgeDirtyBaseline)
          }
          if let outcome = manager.lastMerge, !outcome.completed {
            Section("Result") {
              Text(outcome.summary).foregroundStyle(.orange)
              ForEach(outcome.conflictFiles, id: \.self) { Text($0).font(.caption.monospaced()) }
            }
          } else if let message = manager.phase.message {
            Section { Text(message).foregroundStyle(manager.phase.working ? Color.secondary : Color.orange) }
          }
        }
        .formStyle(.grouped)
        .navigationTitle("Merge \(worktree.label)").compactDialogTitle()
        .toolbar {
          ToolbarItem(placement: .cancellationAction) { Button("Close") { dismiss() } }
          ToolbarItem(placement: .confirmationAction) {
            Button(manager.phase.working ? "Merging…" : "Merge…") { confirming = true }
              .disabled(
                busy || manager.phase.blocked || options.targetBranch.trimmingCharacters(in: .whitespaces).isEmpty)
          }
        }
        .confirmationDialog("Merge worktree?", isPresented: $confirming, titleVisibility: .visible) {
          Button(options.strategy == .squash ? "Squash Merge" : "Merge", role: .destructive) {
            Task {
              let outcome = await manager.merge(worktree, options: options, busy: busy)
              if outcome?.completed == true && outcome?.warnings.isEmpty == true { dismiss() }
            }
          }
          Button("Cancel", role: .cancel) {}
        } message: {
          Text(mergeMessage)
        }
      }
      .worktreeSheetFrame(minWidth: 340, idealWidth: 440, minHeight: 360)
    }

    private var mergeMessage: String {
      var text = "Writes \(worktree.branch ?? worktree.label) into \(options.targetBranch) in the main checkout."
      if options.includeUncommitted { text += " Uncommitted worktree changes are committed first." }
      if options.acknowledgeDirtyBaseline { text += " Uncommitted changes in the target checkout are stashed and restored around the merge." }
      if options.deleteAfterMerge { text += " The worktree and its branch are removed afterwards. Stop its terminals first." }
      return text
    }
  }

  extension View {
    /// Sheet sizing for macOS windows; iOS sheets size themselves.
    @ViewBuilder func worktreeSheetFrame(minWidth: CGFloat, idealWidth: CGFloat, minHeight: CGFloat) -> some View {
      #if os(macOS)
        frame(minWidth: minWidth, idealWidth: idealWidth, minHeight: minHeight)
      #else
        self
      #endif
    }
  }
#endif
