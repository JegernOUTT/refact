import Foundation
import SwiftUI

#if os(macOS)
  import AppKit
#elseif os(iOS)
  import UIKit
#endif

// MARK: - Worktree scope (web features/Worktrees/WorktreeControl.tsx)

/// One checkout from the `workspace.worktrees` list projection or the chat's `thread.worktree`.
struct WorkspaceWorktree: Equatable, Identifiable, Sendable {
  let id: String
  let kind: String
  let root: String
  let sourceRoot: String
  let branch: String?
  let baseBranch: String?
  let stale: Bool
  let deleted: Bool

  /// Parses a `WorktreeMeta` object; `nil` when the identity fields are missing.
  static func parse(_ meta: JSON) -> WorkspaceWorktree? {
    guard let id = meta["id"].string, !id.isEmpty, let root = meta["root"].string, !root.isEmpty else {
      return nil
    }
    let branch = meta["branch"].string?.trimmingCharacters(in: .whitespacesAndNewlines)
    return WorkspaceWorktree(
      id: id, kind: meta["kind"].string ?? "", root: root,
      sourceRoot: meta["source_workspace_root"].string ?? "",
      branch: branch?.isEmpty == false ? branch : nil,
      baseBranch: meta["base_branch"].string,
      stale: meta["stale"].bool ?? false, deleted: meta["deleted"].bool ?? false)
  }

  var taskManaged: Bool { kind == "task_agent" }
  /// Web `worktreeLabel`: the branch (last three components) or the last two path components.
  var label: String {
    if let branch { return WorkspaceScope.tail(branch, keep: 3) }
    return WorkspaceScope.tail(root, keep: 2)
  }
  var attachable: Bool { !taskManaged && !deleted && !stale }
  var detail: String {
    var parts: [String] = []
    if let baseBranch, !baseBranch.isEmpty { parts.append("from \(baseBranch)") }
    if stale { parts.append("stale") }
    if deleted { parts.append("deleted") }
    if parts.isEmpty { parts.append(WorkspaceScope.tail(root, keep: 2)) }
    return parts.joined(separator: " · ")
  }
}

/// `WorktreeListResponse` carried as `list` in the `workspace.worktrees` snapshot.
struct WorkspaceWorktreeList: Equatable, Sendable {
  let sourceRoot: String
  let sourceBranch: String?
  let worktrees: [WorkspaceWorktree]

  static func parse(snapshot payload: JSON) -> WorkspaceWorktreeList? {
    let list = payload["list"]
    guard case .object(_) = list, let root = list["source_workspace_root"].string, case .array(_) = list["worktrees"]
    else { return nil }
    let branch = list["source_current_branch"].string?.trimmingCharacters(in: .whitespacesAndNewlines)
    return WorkspaceWorktreeList(
      sourceRoot: root, sourceBranch: branch?.isEmpty == false ? branch : nil,
      worktrees: list["worktrees"].array.compactMap { WorkspaceWorktree.parse($0["meta"]) })
  }

  /// Checkouts a chat may choose: task-lifecycle checkouts are never offered.
  var selectable: [WorkspaceWorktree] { worktrees.filter { !$0.taskManaged && !$0.deleted } }
}

/// What the user asked the chat's checkout scope to become.
enum WorkspaceScopeChoice: Equatable, Identifiable, Sendable {
  case main
  case worktree(WorkspaceWorktree)

  var id: String { targetID ?? "" }
  var targetID: String? {
    if case .worktree(let worktree) = self { return worktree.id }
    return nil
  }
  var actionTitle: String {
    if case .worktree(let worktree) = self { return "Attach \(worktree.label)" }
    return "Use Main Workspace"
  }
  var message: String {
    switch self {
    case .main:
      return "The chat's next tool calls will run in the main workspace instead of the attached worktree. Files are not changed."
    case .worktree(let worktree):
      return "The chat's next tool calls will run in \(worktree.root). Files are not changed."
    }
  }
}

enum WorkspaceScope {
  static func tail(_ value: String, keep: Int) -> String {
    let trimmed = value.replacingOccurrences(of: "[\\\\/]+$", with: "", options: .regularExpression)
    let parts = trimmed.split(whereSeparator: { $0 == "/" || $0 == "\\" })
    guard parts.count > keep else { return trimmed.isEmpty ? value : trimmed }
    return parts.suffix(keep).joined(separator: "/")
  }

  static func attached(_ thread: JSON) -> WorkspaceWorktree? { WorkspaceWorktree.parse(thread["worktree"]) }

  /// Task agents' checkouts belong to the task lifecycle (web `managedScope`).
  static func managed(_ thread: JSON) -> Bool {
    let role = thread["task_meta"]["role"].string
    return role == "agent" || role == "agents" || attached(thread)?.taskManaged == true
  }

  static func blockedReason(thread: JSON, busy: Bool) -> String? {
    if managed(thread) { return "Checkout managed by the task lifecycle." }
    if busy { return "Checkout scope cannot change while this chat is running." }
    return nil
  }

  static func title(attached: WorkspaceWorktree?, list: WorkspaceWorktreeList?) -> String {
    if let attached { return attached.label }
    if let branch = list?.sourceBranch { return tail(branch, keep: 3) }
    return "Main"
  }

  /// Web `attachWorktree`: `set_params` with `worktree_id`, or `worktree: null` for the main workspace.
  static func command(_ choice: WorkspaceScopeChoice, requestID: String) -> JSON {
    let patch: JSON
    switch choice {
    case .main: patch = .object(["worktree": .null])
    case .worktree(let worktree): patch = .object(["worktree_id": .string(worktree.id)])
    }
    return .object([
      "type": .string("set_params"), "patch": patch, "client_request_id": .string(requestID),
    ])
  }
}

// MARK: - Provider quota (web UsageCounter/ProviderUsageIndicator.tsx, utils/providerQuota.ts)

struct WorkspaceQuotaWindow: Equatable, Identifiable, Sendable {
  let id: String
  let label: String
  let usedPercent: Double?
  let used: Double?
  let limit: Double?
  let remaining: Double?
  let unit: String?
  let status: String?
  let resetAt: Date?
  let resetAfterSeconds: Double?
  let windowSeconds: Double?

  var inactive: Bool { status?.lowercased() == "inactive" }
  var blocked: Bool {
    ["blocked", "limit reached", "rate-limited", "exhausted", "over budget", "over_budget"]
      .contains(status?.lowercased() ?? "")
  }
  var reported: Bool {
    usedPercent != nil || used != nil || remaining != nil || limit != nil
      || !(status ?? "").isEmpty || resetAt != nil || resetAfterSeconds != nil
  }
  var value: String {
    let suffix = unit.map { " \($0)" } ?? ""
    if let usedPercent { return WorkspaceQuota.percent(usedPercent) + " used" }
    if let used, let limit { return "\(WorkspaceQuota.amount(used)) of \(WorkspaceQuota.amount(limit))\(suffix)" }
    if let remaining { return "\(WorkspaceQuota.amount(remaining))\(suffix) left" }
    if let limit { return "Limit \(WorkspaceQuota.amount(limit))\(suffix)" }
    return status ?? "Not reported"
  }
}

struct WorkspaceQuotaFact: Equatable, Identifiable, Sendable {
  let id: String
  let label: String
  let value: String
}

struct WorkspaceQuotaSnapshot: Equatable, Identifiable, Sendable {
  let providerName: String
  let source: String
  let available: Bool
  let stale: Bool
  let reason: String?
  let error: String?
  let observedAt: Date?
  let staleAfter: Date?
  let windows: [WorkspaceQuotaWindow]
  let facts: [WorkspaceQuotaFact]

  var id: String { providerName }

  /// Highest used percentage across active windows; `nil` when nothing is reported.
  var percent: Double? {
    guard available else { return nil }
    return windows.filter { !$0.inactive }.compactMap(\.usedPercent).max()
  }

  var failed: Bool { error != nil || reason == "refresh_failed" }

  func expired(now: Date) -> Bool { stale || (staleAfter.map { $0 <= now } ?? false) }

  /// Web `stateLabel`.
  func state(now: Date) -> String {
    let usage = percent.map(WorkspaceQuota.percent)
    if available && (expired(now: now) || failed) {
      return ["Stale quota", usage].compactMap { $0 }.joined(separator: " · ")
    }
    if reason == "unsupported" { return "Quota not tracked" }
    if failed { return "Quota error" }
    if available { return usage ?? "Usage unknown" }
    return "Quota unavailable"
  }

  /// Web `quotaUnavailableText` (without the provider-specific xAI hint).
  var unavailableText: String {
    switch reason {
    case "refresh_failed":
      return available ? "Refresh failed. Showing the last reported quota." : "Could not refresh quota."
    case "unsupported": return "Refact does not currently read quotas for this provider."
    case "not_observed": return "No quota data yet."
    default: return "The provider did not report quota data for this configuration."
    }
  }
}

enum WorkspaceQuota {
  /// Web `resolveSelectedProvider`: the provider is the model id prefix before `/`.
  static func provider(model: String) -> String? {
    guard let slash = model.firstIndex(of: "/"), slash > model.startIndex else { return nil }
    return String(model[..<slash])
  }

  /// `ProviderQuotaListResponse`; `nil` when the payload does not match the contract.
  static func parse(_ payload: JSON) -> [WorkspaceQuotaSnapshot]? {
    guard case .array(let items) = payload["quotas"] else { return nil }
    var out: [WorkspaceQuotaSnapshot] = []
    for item in items {
      guard let snapshot = snapshot(item) else { return nil }
      out.append(snapshot)
    }
    return out
  }

  static func snapshot(_ item: JSON) -> WorkspaceQuotaSnapshot? {
    guard let name = item["provider_name"].string, let available = item["available"].bool,
      let stale = item["stale"].bool, case .array(let windows) = item["windows"],
      case .array(let facts) = item["facts"]
    else { return nil }
    return WorkspaceQuotaSnapshot(
      providerName: name, source: item["source"].string ?? "", available: available, stale: stale,
      reason: item["reason"].string, error: item["error"].string.flatMap { $0.isEmpty ? nil : $0 },
      observedAt: date(item["observed_at"].string) ?? date(item["fetched_at"].string),
      staleAfter: date(item["stale_after"].string),
      windows: windows.compactMap(window).filter(\.reported),
      facts: facts.compactMap(fact))
  }

  static func window(_ json: JSON) -> WorkspaceQuotaWindow? {
    guard let id = json["id"].string, let label = json["label"].string else { return nil }
    return WorkspaceQuotaWindow(
      id: id, label: label, usedPercent: json["used_percent"].double, used: json["used"].double,
      limit: json["limit"].double, remaining: json["remaining"].double, unit: json["unit"].string,
      status: json["status"].string.flatMap { $0.isEmpty ? nil : $0 }, resetAt: date(json["reset_at"].string),
      resetAfterSeconds: json["reset_after_seconds"].double, windowSeconds: json["window_seconds"].double)
  }

  static func fact(_ json: JSON) -> WorkspaceQuotaFact? {
    guard let id = json["id"].string, let label = json["label"].string else { return nil }
    let unit = json["unit"].string.map { " \($0)" } ?? ""
    let value: String
    switch json["value"] {
    case .bool(let flag): value = flag ? "Yes" : "No"
    case .number(let number): value = amount(number) + unit
    case .string(let text) where !text.trimmingCharacters(in: .whitespaces).isEmpty: value = text + unit
    default: return nil
    }
    return WorkspaceQuotaFact(id: id, label: label, value: value)
  }

  static func date(_ text: String?) -> Date? {
    guard let text, !text.isEmpty else { return nil }
    let formatter = ISO8601DateFormatter()
    formatter.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
    if let date = formatter.date(from: text) { return date }
    formatter.formatOptions = [.withInternetDateTime]
    return formatter.date(from: text)
  }

  static func sentence(_ label: String) -> String { label.prefix(1).uppercased() + String(label.dropFirst()) }

  static func percent(_ value: Double) -> String { "\(Int(min(max(value, 0), 100).rounded()))%" }

  /// Up to two fraction digits without trailing zeros, independent of the user's locale.
  static func amount(_ value: Double) -> String {
    if let whole = Int(exactly: value) { return String(whole) }
    var text = String(format: "%.2f", value)
    while text.hasSuffix("0") { text.removeLast() }
    if text.hasSuffix(".") { text.removeLast() }
    return text
  }
}

// MARK: - LLM compression (web services/refact/trajectory.ts, Trajectory/TrajectoryButton)

struct WorkspaceCompressPreview: Equatable, Sendable {
  let eligible: Bool
  let version: Int?
  let model: String?
  let contextWindow: Int?
  let sourceMessages: Int
  let sourceTokens: Int
  let reason: String?

  static func parse(_ json: JSON) -> WorkspaceCompressPreview? {
    guard let eligible = json["eligible"].bool, let messages = json["source_messages"].int,
      let tokens = json["approximate_source_tokens"].int
    else { return nil }
    return WorkspaceCompressPreview(
      eligible: eligible, version: json["trajectory_version"].int, model: json["resolved_model"].string,
      contextWindow: json["context_window"].int, sourceMessages: messages, sourceTokens: tokens,
      reason: json["reason"].string.flatMap { $0.isEmpty ? nil : $0 })
  }

  var summary: String {
    var text = "Summarize \(sourceMessages) messages (about \(ComposerFormat.tokens(sourceTokens)) tokens)"
    if let model { text += " with \(model)" }
    return text + ". The original history is replaced by the summary."
  }
}

struct WorkspaceCompressResult: Equatable, Sendable {
  let applied: Bool
  let beforeTokens: Int?
  let afterTokens: Int?
  let reason: String?
  var verb = "compressed"

  static func parse(_ json: JSON) -> WorkspaceCompressResult? {
    guard let applied = json["applied"].bool else { return nil }
    return WorkspaceCompressResult(
      applied: applied, beforeTokens: json["stats"]["before_approx_tokens"].int,
      afterTokens: json["stats"]["after_approx_tokens"].int,
      reason: json["reason"].string.flatMap { $0.isEmpty ? nil : $0 })
  }

  var summary: String {
    guard let beforeTokens, let afterTokens else { return "Context \(verb)." }
    return "Context \(verb): \(ComposerFormat.tokens(beforeTokens)) → \(ComposerFormat.tokens(afterTokens)) tokens."
  }
}

enum WorkspaceCompression {
  static func previewPath(_ chatID: String) -> String {
    "v1/chats/\(APIClient.segment(chatID))/trajectory/llm-compress/preview"
  }
  static func applyPath(_ chatID: String) -> String {
    "v1/chats/\(APIClient.segment(chatID))/trajectory/llm-compress/apply"
  }
  static func previewBody() -> JSON { .object(["options": .object([:])]) }
  /// The preview's trajectory version guards the apply against a history that moved meanwhile.
  static func applyBody(version: Int) -> JSON {
    .object(["options": .object(["expected_trajectory_version": .number(Double(version))])])
  }
}

// MARK: - Trim and tool refresh (web TrajectoryPopover "Trim context", RefreshTools.tsx)

struct WorkspaceTrimOptions: Equatable, Sendable {
  var dropContext = false
  var dropMemories = false
  var dropProjectInformation = false
  var stripMetering = false

  var any: Bool { dropContext || dropMemories || dropProjectInformation || stripMetering }
  var json: JSON {
    .object([
      "drop_all_context": .bool(dropContext), "drop_all_memories": .bool(dropMemories),
      "drop_project_information": .bool(dropProjectInformation), "strip_metering": .bool(stripMetering),
    ])
  }
}

struct WorkspaceTrimPreview: Equatable, Sendable {
  let beforeMessages: Int
  let afterMessages: Int
  let beforeTokens: Int
  let afterTokens: Int
  let actions: [String]

  static func parse(_ json: JSON) -> WorkspaceTrimPreview? {
    let stats = json["stats"]
    guard let beforeMessages = stats["before_message_count"].int, let afterMessages = stats["after_message_count"].int,
      let before = stats["before_approx_tokens"].int, let after = stats["after_approx_tokens"].int
    else { return nil }
    return WorkspaceTrimPreview(
      beforeMessages: beforeMessages, afterMessages: afterMessages, beforeTokens: before, afterTokens: after,
      actions: json["actions"].array.compactMap(\.string))
  }

  /// Web `reduction`: rounded percent of approximate tokens removed.
  var reduction: Int {
    guard beforeTokens > 0 else { return 0 }
    return Int((Double(beforeTokens - afterTokens) / Double(beforeTokens) * 100).rounded())
  }

  var summary: String {
    "About \(reduction)% fewer tokens (\(ComposerFormat.tokens(beforeTokens)) → \(ComposerFormat.tokens(afterTokens))). "
      + "Trims this chat in place; it can't be undone."
  }
}

extension WorkspaceCompression {
  static func trimPreviewPath(_ chatID: String) -> String {
    "v1/chats/\(APIClient.segment(chatID))/trajectory/transform/preview"
  }
  static func trimApplyPath(_ chatID: String) -> String {
    "v1/chats/\(APIClient.segment(chatID))/trajectory/transform/apply"
  }
  static func trimBody(_ options: WorkspaceTrimOptions) -> JSON { .object(["options": options.json]) }

  static let refreshToolsPath = "v1/trajectory/refresh-tools"
  static func refreshToolsBody(_ chatID: String) -> JSON { .object(["chat_id": .string(chatID)]) }
  /// The acknowledgement must name this chat and confirm the next-turn effect.
  static func refreshConfirmed(_ reply: JSON, chatID: String) -> Bool {
    reply["chat_id"].string == chatID && reply["refreshed"].bool == true && reply["effective_next_turn"].bool == true
  }
}

typealias WorkspaceCall = @Sendable (_ path: String, _ body: JSON) async throws -> JSON

// MARK: - Model

/// Live worktree and quota projections plus the two guarded workspace mutations. Nothing here
/// mutates on its own: every POST follows an explicit user confirmation in the view.
@MainActor final class WorkspaceActionsModel: ObservableObject {
  @Published private(set) var worktrees: WorkspaceWorktreeList?
  @Published private(set) var worktreeIssue: String?
  @Published private(set) var quotas: [WorkspaceQuotaSnapshot]?
  @Published private(set) var quotaIssue: String?
  @Published private(set) var quotaRefreshing = false
  @Published private(set) var scope: ComposerPhase = .idle
  @Published private(set) var compression: ComposerPhase = .idle
  @Published private(set) var proposal: WorkspaceCompressPreview?
  @Published private(set) var compressed: WorkspaceCompressResult?
  @Published private(set) var trimPreview: WorkspaceTrimPreview?
  @Published private(set) var tools: ComposerPhase = .idle
  @Published private(set) var toolsRefreshed = false

  let chatID: String
  private let post: ComposerPost
  private let call: WorkspaceCall
  private var attachedID: String?
  private var awaitedScope: String?
  private var trimPreviewOptions: WorkspaceTrimOptions?

  init(chatID: String, post: @escaping ComposerPost, call: @escaping WorkspaceCall) {
    self.chatID = chatID
    self.post = post
    self.call = call
  }

  convenience init(api: APIClient, chatID: String) {
    self.init(
      chatID: chatID, post: ComposerCommands.transport(api: api, chatID: chatID),
      call: { path, body in try await api.json(path, method: "POST", body: body) })
  }

  // MARK: Live projections

  func watch(_ bus: EventBus) async {
    await withTaskGroup(of: Void.self) { group in
      group.addTask { await self.watchWorktrees(bus) }
      group.addTask { await self.watchQuota(bus) }
    }
  }

  private func watchWorktrees(_ bus: EventBus) async {
    do {
      for try await event in bus.events("workspace.worktrees") {
        if apply(worktrees: event) { bus.refresh("workspace.worktrees") }
      }
    } catch is CancellationError {
    } catch {
      apply(worktrees: BusEvent(type: "unavailable", payload: .object(["message": .string(error.localizedDescription)])))
    }
  }

  private func watchQuota(_ bus: EventBus) async {
    do {
      for try await event in bus.events("provider.quota") {
        if apply(quota: event) { bus.refresh("provider.quota") }
      }
    } catch is CancellationError {
    } catch {
      apply(quota: BusEvent(type: "unavailable", payload: .object(["message": .string(error.localizedDescription)])))
    }
  }

  /// Applies one event; returns `true` when a fresh snapshot is needed (deltas are not merged
  /// locally, so the snapshot stays the only source of truth).
  @discardableResult func apply(worktrees event: BusEvent) -> Bool {
    switch event.type {
    case "snapshot":
      worktrees = WorkspaceWorktreeList.parse(snapshot: event.payload)
      worktreeIssue = worktrees == nil ? "Worktree list is unreadable." : nil
    case "delta": return true
    case "reset": worktrees = nil
    case "unavailable":
      worktrees = nil
      worktreeIssue = event.payload["message"].string ?? "Worktree list unavailable."
    default: break
    }
    return false
  }

  @discardableResult func apply(quota event: BusEvent) -> Bool {
    switch event.type {
    case "snapshot":
      quotas = WorkspaceQuota.parse(event.payload)
      quotaIssue = quotas == nil ? "Provider quota data is unreadable." : nil
      quotaRefreshing = false
    case "delta":
      quotaRefreshing = true
      return true
    case "refreshing": quotaRefreshing = true
    case "reset":
      quotas = nil
      quotaRefreshing = true
    case "unavailable":
      quotas = nil
      quotaRefreshing = false
      quotaIssue = event.payload["message"].string ?? "Provider quota is unavailable."
    default: break
    }
    return false
  }

  func quota(model: String) -> WorkspaceQuotaSnapshot? {
    guard let provider = WorkspaceQuota.provider(model: model) else { return nil }
    return quotas?.first { $0.providerName == provider }
  }

  func reloadQuota(_ bus: EventBus) {
    quotaRefreshing = true
    bus.refresh("provider.quota")
  }

  // MARK: Checkout scope (`set_params`)

  func observe(attached id: String?) {
    let changed = id != attachedID
    attachedID = id
    if let awaited = awaitedScope, awaited == (id ?? "") {
      awaitedScope = nil
      scope = .idle
    } else if changed, case .uncertain = scope {
      awaitedScope = nil
      scope = .idle
    }
  }

  /// Call only after the user confirmed `choice`.
  func attach(_ choice: WorkspaceScopeChoice, thread: JSON, busy: Bool) async {
    await request(choice, thread: thread, busy: busy)
  }

  /// Attaches a checkout the user just created (web `handleCreate` → `attachWorktree`).
  func attachCreated(_ worktree: WorkspaceWorktree, thread: JSON, busy: Bool) async -> WorktreeAttachOutcome {
    await request(.worktree(worktree), thread: thread, busy: busy)
  }

  @discardableResult private func request(_ choice: WorkspaceScopeChoice, thread: JSON, busy: Bool) async
    -> WorktreeAttachOutcome
  {
    guard !scope.blocked else { return .rejected("Another checkout change is still pending.") }
    if let reason = WorkspaceScope.blockedReason(thread: thread, busy: busy) {
      scope = .failed(reason)
      return .rejected(reason)
    }
    if case .worktree(let worktree) = choice, !worktree.attachable {
      scope = .failed("This worktree can't be attached.")
      return .rejected("This worktree can't be attached.")
    }
    let target = choice.targetID
    guard WorkspaceScope.attached(thread)?.id != target else {
      scope = .idle
      return .attached
    }
    scope = .working(target == nil ? "Switching to the main workspace…" : "Attaching worktree…")
    do {
      _ = try await post(WorkspaceScope.command(choice, requestID: ComposerCommands.newID()))
      if attachedID == target {
        scope = .idle
        return .attached
      }
      awaitedScope = target ?? ""
      scope = .uncertain("Requested. Waiting for the chat to confirm the checkout; check status before retrying.")
      return .pending
    } catch {
      let failure = ComposerCommands.failure(error)
      if failure.definite {
        scope = .failed("Worktree update failed: \(failure.message)")
        return .rejected(failure.message)
      }
      scope = .uncertain("Worktree update unconfirmed: \(failure.message) Inspect the chat attachment before retrying.")
      return .uncertain(failure.message)
    }
  }

  func dismissScopeNote() {
    guard !scope.working else { return }
    awaitedScope = nil
    scope = .idle
  }

  // MARK: Compression (`trajectory/llm-compress`)

  /// Read-only preview; an eligible preview becomes a proposal the user must confirm.
  func prepareCompression(busy: Bool) async {
    guard !compression.blocked else { return }
    proposal = nil
    compressed = nil
    if busy {
      compression = .failed("Compression is available when the response finishes.")
      return
    }
    compression = .working("Checking compression…")
    do {
      let reply = try await call(WorkspaceCompression.previewPath(chatID), WorkspaceCompression.previewBody())
      guard let preview = WorkspaceCompressPreview.parse(reply) else {
        compression = .failed("The engine returned an unreadable compression preview.")
        return
      }
      if preview.eligible, preview.version != nil {
        proposal = preview
        compression = .idle
      } else {
        compression = .failed(preview.reason ?? "This chat can't be compressed right now.")
      }
    } catch {
      compression = .failed("Could not preview compression. \(ComposerCommands.failure(error).message)")
    }
  }

  func cancelProposal() { proposal = nil }

  /// Call only after the user confirmed `preview`.
  func compress(_ preview: WorkspaceCompressPreview, busy: Bool) async {
    guard !compression.blocked, preview.eligible, let version = preview.version else { return }
    proposal = nil
    if busy {
      compression = .failed("Compression is available when the response finishes.")
      return
    }
    compression = .working("Compressing context…")
    do {
      let reply = try await call(WorkspaceCompression.applyPath(chatID), WorkspaceCompression.applyBody(version: version))
      guard let result = WorkspaceCompressResult.parse(reply) else {
        compression = .uncertain("Compression outcome not confirmed. Check the transcript before retrying.")
        return
      }
      if result.applied {
        compressed = result
        compression = .idle
      } else {
        compression = .failed(result.reason ?? "Compression was not applied.")
      }
    } catch {
      let failure = ComposerCommands.failure(error)
      compression = failure.definite
        ? .failed("Compression failed: \(failure.message)")
        : .uncertain("Compression outcome unknown: \(failure.message) Check the transcript before retrying.")
    }
  }

  func dismissCompressionNote() {
    guard !compression.working else { return }
    compression = .idle
    compressed = nil
  }

  // MARK: Trim (`trajectory/transform`)

  /// Read-only preview of the selected trims.
  func previewTrim(_ options: WorkspaceTrimOptions, busy: Bool) async {
    guard !compression.blocked else { return }
    trimPreview = nil
    trimPreviewOptions = nil
    compressed = nil
    guard options.any else {
      compression = .failed("Choose at least one thing to trim.")
      return
    }
    if busy {
      compression = .failed("Trimming is available when the response finishes.")
      return
    }
    compression = .working("Previewing trim…")
    do {
      let reply = try await call(WorkspaceCompression.trimPreviewPath(chatID), WorkspaceCompression.trimBody(options))
      guard let preview = WorkspaceTrimPreview.parse(reply) else {
        compression = .failed("The engine returned an unreadable trim preview.")
        return
      }
      trimPreview = preview
      trimPreviewOptions = options
      compression = .idle
    } catch {
      compression = .failed("Could not preview the trim. \(ComposerCommands.failure(error).message)")
    }
  }

  /// Call only after the user confirmed the previewed `options`; returns `true` when applied.
  @discardableResult func trim(_ options: WorkspaceTrimOptions, busy: Bool) async -> Bool {
    guard !compression.blocked, trimPreview != nil, trimPreviewOptions == options else { return false }
    if busy {
      compression = .failed("Trimming is available when the response finishes.")
      return false
    }
    trimPreview = nil
    trimPreviewOptions = nil
    compression = .working("Trimming context…")
    do {
      let reply = try await call(WorkspaceCompression.trimApplyPath(chatID), WorkspaceCompression.trimBody(options))
      guard let stats = WorkspaceTrimPreview.parse(reply) else {
        compression = .uncertain("Trim outcome not confirmed. Check the transcript before retrying.")
        return false
      }
      compressed = WorkspaceCompressResult(
        applied: true, beforeTokens: stats.beforeTokens, afterTokens: stats.afterTokens, reason: nil, verb: "trimmed")
      compression = .idle
      return true
    } catch {
      let failure = ComposerCommands.failure(error)
      compression = failure.definite
        ? .failed("Trim failed: \(failure.message)")
        : .uncertain("Trim outcome unknown: \(failure.message) Check the transcript before retrying.")
      return false
    }
  }

  func clearTrimPreview() {
    trimPreview = nil
    trimPreviewOptions = nil
  }

  // MARK: Tool refresh (`trajectory/refresh-tools`)

  /// Call only after the user confirmed; keeps messages and settings and sends nothing.
  func refreshTools(busy: Bool) async {
    guard !tools.blocked else { return }
    toolsRefreshed = false
    if busy {
      tools = .failed("Tools can be refreshed when the response finishes.")
      return
    }
    tools = .working("Refreshing tools…")
    do {
      let reply = try await call(WorkspaceCompression.refreshToolsPath, WorkspaceCompression.refreshToolsBody(chatID))
      if WorkspaceCompression.refreshConfirmed(reply, chatID: chatID) {
        toolsRefreshed = true
        tools = .idle
      } else {
        tools = .uncertain("Tool refresh acknowledgement is stale or invalid. Check the chat before retrying.")
      }
    } catch {
      let failure = ComposerCommands.failure(error)
      tools = failure.definite
        ? .failed("Unable to refresh tools: \(failure.message)")
        : .uncertain("Tool refresh unconfirmed: \(failure.message)")
    }
  }

  func dismissToolsNote() {
    guard !tools.working else { return }
    tools = .idle
    toolsRefreshed = false
  }
}

// MARK: - View

#if !os(watchOS)
  struct WorkspaceQuotaControl: View {
    let bus: EventBus
    @ObservedObject var model: WorkspaceActionsModel
    let currentModel: String
    var inline = false
    var showsValue = true
    @State private var showingQuota = false
    #if os(iOS)
      @Environment(\.horizontalSizeClass) private var sizeClass
    #endif

    private var compact: Bool {
      #if os(iOS)
        return sizeClass == .compact
      #else
        return false
      #endif
    }
    private var provider: String? { WorkspaceQuota.provider(model: currentModel) }

    @ViewBuilder var body: some View {
      if provider != nil {
        TimelineView(.periodic(from: .now, by: 30)) { context in
          let snapshot = model.quota(model: currentModel)
          let label = quotaLabel(snapshot, now: context.date)
          let current = snapshot.flatMap { $0.failed || $0.expired(now: context.date) ? nil : $0 }
          let icon = snapshot != nil && current == nil ? "clock.badge.exclamationmark" : quotaIcon(current)
          Button {
            showingQuota.toggle()
          } label: {
            if inline {
              HStack(spacing: 4) {
                Image(systemName: icon)
                if showsValue, let percent = current?.percent {
                  Text(WorkspaceQuota.percent(percent)).font(.caption.monospacedDigit())
                }
              }
              .actionTarget()
            } else {
              ComposerSettingLabel(title: "Provider usage", value: label, symbol: icon)
            }
          }
          .composerRow()
          .foregroundStyle(quotaTint(current))
          .help("Provider usage: \(label)")
          .accessibilityLabel("Provider usage")
          .accessibilityValue(label)
        }
        .popover(isPresented: $showingQuota) { quotaPanel }
      }
    }

    private func quotaLabel(_ snapshot: WorkspaceQuotaSnapshot?, now: Date) -> String {
      if let snapshot { return snapshot.state(now: now) }
      if model.quotaIssue != nil { return "Quota error" }
      return model.quotas == nil ? "Loading quota" : "Quota unavailable"
    }

    private func quotaIcon(_ snapshot: WorkspaceQuotaSnapshot?) -> String {
      guard let percent = snapshot?.percent else { return "gauge.with.dots.needle.0percent" }
      return percent >= 70 ? "gauge.with.dots.needle.100percent" : "gauge.with.dots.needle.50percent"
    }

    private func quotaTint(_ snapshot: WorkspaceQuotaSnapshot?) -> Color {
      guard let percent = snapshot?.percent else { return .secondary }
      if snapshot?.windows.contains(where: \.blocked) == true || percent >= 90 { return .red }
      return percent >= 70 ? .orange : .secondary
    }

    private var quotaPanel: some View {
      TimelineView(.periodic(from: .now, by: 30)) { context in
        let snapshot = model.quota(model: currentModel)
        ScrollView {
          VStack(alignment: .leading, spacing: 8) {
            HStack {
              Text(provider ?? "Provider").font(.headline)
              Spacer()
              if let percent = snapshot?.percent { Text(WorkspaceQuota.percent(percent)).bold() }
              if compact { Button("Done") { showingQuota = false } }
            }
            if let snapshot {
              quotaRows(snapshot, now: context.date)
            } else if let issue = model.quotaIssue {
              Text(issue).foregroundStyle(.red)
            } else {
              Text(model.quotas == nil ? "Loading quota…" : "No quota snapshot for this provider yet.")
                .foregroundStyle(.secondary)
            }
            Divider()
            Button(model.quotaRefreshing ? "Reloading…" : "Reload Snapshot") { model.reloadQuota(bus) }
              .disabled(model.quotaRefreshing)
          }
          .font(.callout)
          .padding(12)
        }
        #if os(macOS)
          .frame(minWidth: 260, idealWidth: 320, maxWidth: 380, maxHeight: 420)
        #else
          .presentationDetents([.medium, .large])
          .presentationDragIndicator(.visible)
          .dialogControls()
        #endif
      }
      .presentationCompactAdaptation(.sheet)
    }

    @ViewBuilder private func quotaRows(_ snapshot: WorkspaceQuotaSnapshot, now: Date) -> some View {
      if snapshot.available && (snapshot.expired(now: now) || snapshot.failed) {
        Label("Stale", systemImage: "clock.badge.exclamationmark").foregroundStyle(.orange)
      }
      if let error = snapshot.error { Text(error).foregroundStyle(.red) }
      if !snapshot.available {
        Text("Unavailable").bold()
        if snapshot.error == nil { Text(snapshot.unavailableText).foregroundStyle(.secondary) }
      }
      ForEach(snapshot.windows) { window in
        VStack(alignment: .leading, spacing: 3) {
          LabeledContent(WorkspaceQuota.sentence(window.label), value: window.value)
          if let used = window.usedPercent {
            ProgressView(value: min(max(used, 0), 100), total: 100)
              .tint(window.blocked || used >= 90 ? .red : used >= 70 ? .orange : .accentColor)
          }
          if let reset = window.resetAt {
            Text("Resets \(reset.formatted(date: .abbreviated, time: .shortened))").font(.caption).foregroundStyle(.secondary)
          }
        }
      }
      ForEach(snapshot.facts) { fact in
        LabeledContent(WorkspaceQuota.sentence(fact.label), value: fact.value)
      }
      if snapshot.available && snapshot.windows.isEmpty && snapshot.facts.isEmpty {
        Text("No quota details reported").foregroundStyle(.secondary)
      }
      LabeledContent(
        "Recorded", value: snapshot.observedAt?.formatted(date: .abbreviated, time: .shortened) ?? "Unknown")
      LabeledContent("Source", value: snapshot.source)
    }
  }

  /// Worktree scope, provider quota and context compression for the composer: one menu on
  /// compact iPhone layouts, separate chips elsewhere. Mutations always ask first.
  struct WorkspaceActions: View {
    let api: APIClient
    let bus: EventBus
    @ObservedObject var store: ChatStore
    @ObservedObject var controller: ComposerController

    @ObservedObject var model: WorkspaceActionsModel
    @ObservedObject var manager: WorktreeManagerModel
    @State private var pendingScope: WorkspaceScopeChoice?
    @State private var showingWorktrees = false
    @State private var showingTrim = false
    @State private var confirmingTools = false
    private var attached: WorkspaceWorktree? { WorkspaceScope.attached(store.thread) }
    private var scopeBlocked: String? { WorkspaceScope.blockedReason(thread: store.thread, busy: store.busy) }
    private var currentModel: String {
      ComposerSettings(thread: store.thread, caps: controller.caps, started: false).model
    }

    var body: some View {
      Group {
        worktreeMenu
        WorkspaceQuotaControl(bus: bus, model: model, currentModel: currentModel)
        compressButton
        notes
      }
      .confirmationDialog(
        "Change checkout scope?",
        isPresented: Binding(get: { pendingScope != nil }, set: { if !$0 { pendingScope = nil } }),
        titleVisibility: .visible, presenting: pendingScope
      ) { choice in
        Button(choice.actionTitle) {
          pendingScope = nil
          Task { await model.attach(choice, thread: store.thread, busy: store.busy) }
        }
        Button("Cancel", role: .cancel) { pendingScope = nil }
      } message: { choice in
        Text(choice.message + (attached == nil ? "" : " Stop terminals in the previous checkout first. They may keep running after you lose access to them."))
      }
      .confirmationDialog(
        "Compress context?",
        isPresented: Binding(get: { model.proposal != nil }, set: { if !$0 { model.cancelProposal() } }),
        titleVisibility: .visible, presenting: model.proposal
      ) { preview in
        Button("Compress", role: .destructive) {
          Task { await model.compress(preview, busy: store.busy) }
        }
        Button("Cancel", role: .cancel) { model.cancelProposal() }
      } message: { preview in
        Text(preview.summary)
      }
      .confirmationDialog("Refresh tools for the next turn?", isPresented: $confirmingTools, titleVisibility: .visible) {
        Button("Refresh Tools") { Task { await model.refreshTools(busy: store.busy) } }
        Button("Cancel", role: .cancel) {}
      } message: {
        Text("Reloads the currently permitted tools. Keeps all messages and settings; sends nothing and changes no permissions.")
      }
      .sheet(isPresented: $showingWorktrees) {
        WorktreeLifecycleSheet(
          manager: manager, bus: bus, chatID: store.chatID, list: model.worktrees, attached: attached,
          busy: store.busy, blocked: scopeBlocked ?? (model.scope.blocked ? "A checkout change is still pending." : nil),
          attach: { worktree in await model.attachCreated(worktree, thread: store.thread, busy: store.busy) },
          detach: { await model.attach(.main, thread: store.thread, busy: store.busy) })
      }
      .sheet(isPresented: $showingTrim) {
        WorkspaceTrimSheet(model: model, busy: store.busy)
      }
    }

    // MARK: Worktree

    private var worktreeMenu: some View {
      let title = WorkspaceScope.title(attached: attached, list: model.worktrees)
      return Menu {
        worktreeItems
      } label: {
        HStack(spacing: 4) {
          ComposerSettingLabel(title: "Worktree", value: title, symbol: "arrow.triangle.branch")
          if model.scope.working { ProgressView().controlSize(.mini) }
        }
      }
      .composerRow()
      .help(attached.map { "Worktree: \($0.branch ?? $0.root)" } ?? "Main workspace")
      .accessibilityLabel("Worktree scope")
      .accessibilityValue(title)
    }

    @ViewBuilder private var worktreeItems: some View {
      let current = attached
      let disabled = scopeBlocked != nil || model.scope.blocked
      if let reason = scopeBlocked { Section { Text(reason) } }
      Section("Checkout") {
        Button {
          pendingScope = .main
        } label: {
          let title = model.worktrees?.sourceBranch.map { "Main · \($0)" } ?? "Main workspace"
          if current == nil { Label(title, systemImage: "checkmark") } else { Text(title) }
        }
        .disabled(current == nil || disabled)
        ForEach(model.worktrees?.selectable ?? []) { worktree in
          Button {
            pendingScope = .worktree(worktree)
          } label: {
            if worktree.id == current?.id { Label(worktree.label, systemImage: "checkmark") } else { Text(worktree.label) }
            Text(worktree.detail)
          }
          .disabled(worktree.id == current?.id || !worktree.attachable || disabled)
        }
      }
      if let issue = model.worktreeIssue {
        Section { Text(issue) }
      } else if model.worktrees == nil {
        Section { Text("Loading worktrees…") }
      } else if current != nil, !(model.worktrees?.worktrees.contains(where: { $0.id == current?.id }) ?? false) {
        Section { Text("The attached checkout is not in the list; it may be stale.") }
      }
      Section {
        Button("Manage Worktrees…", systemImage: "square.stack.3d.up") { showingWorktrees = true }
        if let path = current?.root ?? model.worktrees?.sourceRoot {
          Button("Copy Path", systemImage: "doc.on.doc") { copy(path) }
        }
      }
    }

    private func copy(_ text: String) {
      #if os(macOS)
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(text, forType: .string)
      #elseif os(iOS)
        UIPasteboard.general.string = text
      #endif
    }

    // MARK: Compression

    private var compressDisabled: Bool { store.busy || !store.ready || model.compression.blocked }

    private var compressButton: some View {
      Menu {
        compressItem
      } label: {
        HStack(spacing: 4) {
          ComposerSettingLabel(title: "Context actions", value: "", symbol: "rectangle.compress.vertical")
          if model.compression.working || model.tools.working { ProgressView().controlSize(.mini) }
        }
      }
      .composerRow()
      .disabled(compressDisabled)
      .help(store.busy ? "Compression is available when the response finishes." : "Compression")
      .accessibilityLabel("Compression")
    }

    @ViewBuilder private var compressItem: some View {
      Section("Compression") {
        Button("Trim Context…", systemImage: "scissors") {
          model.clearTrimPreview()
          showingTrim = true
        }
        .disabled(compressDisabled)
        Button("Rebuild with LLM Summary…", systemImage: "rectangle.compress.vertical") {
          Task { await model.prepareCompression(busy: store.busy) }
        }
        .disabled(compressDisabled)
        Button("Refresh Tools for Next Turn…", systemImage: "arrow.clockwise") { confirmingTools = true }
          .disabled(store.busy || !store.ready || model.tools.blocked)
      }
    }

    // MARK: Notes

    @ViewBuilder private var notes: some View {
      if let message = model.scope.message, !model.scope.working {
        ComposerNote(
          text: message, tone: .warning,
          action: ("Check status", { bus.refresh("chat.thread", chatID: store.chatID) }),
          dismiss: model.dismissScopeNote)
      }
      if let message = model.compression.message, !model.compression.working {
        ComposerNote(text: message, tone: .warning, dismiss: model.dismissCompressionNote)
      } else if let result = model.compressed {
        ComposerNote(text: result.summary, tone: .info, dismiss: model.dismissCompressionNote)
      }
      if let message = model.tools.message, !model.tools.working {
        ComposerNote(text: message, tone: .warning, dismiss: model.dismissToolsNote)
      } else if model.toolsRefreshed {
        ComposerNote(text: "Tools refreshed for the next turn. No message was sent.", tone: .info, dismiss: model.dismissToolsNote)
      }
    }
  }

  /// Web "Trim context": choose what to drop, preview the reduction, then confirm the in-place trim.
  struct WorkspaceTrimSheet: View {
    @ObservedObject var model: WorkspaceActionsModel
    let busy: Bool
    @State private var options = WorkspaceTrimOptions()
    @State private var confirming = false
    @Environment(\.dismiss) private var dismiss

    var body: some View {
      NavigationStack {
        Form {
          Section {
            Toggle("Drop all context files", isOn: $options.dropContext)
            Toggle("Drop all memories", isOn: $options.dropMemories)
            Toggle("Drop project information", isOn: $options.dropProjectInformation)
            Toggle("Remove usage and metering details", isOn: $options.stripMetering)
          } footer: {
            Text("Trims the context in this chat without creating a new chat.")
          }
          if let preview = model.trimPreview {
            Section("Preview") {
              LabeledContent("Estimated reduction", value: "~\(preview.reduction)%")
              LabeledContent("Messages", value: "\(preview.beforeMessages) → \(preview.afterMessages)")
              ForEach(Array(preview.actions.enumerated()), id: \.offset) { _, action in
                Text(action).font(.callout).foregroundStyle(.secondary)
              }
            }
          }
          if let message = model.compression.message {
            Section { Text(message).foregroundStyle(model.compression.working ? Color.secondary : Color.orange) }
          }
        }
        .formStyle(.grouped)
        .onChange(of: options) { _, _ in model.clearTrimPreview() }
        .navigationTitle("Trim Context")
        .toolbar {
          ToolbarItem(placement: .cancellationAction) { Button("Close") { dismiss() } }
          ToolbarItem(placement: .primaryAction) {
            if model.trimPreview == nil {
              Button(model.compression.working ? "Previewing…" : "Preview") {
                Task { await model.previewTrim(options, busy: busy) }
              }
              .disabled(!options.any || busy || model.compression.blocked)
            } else {
              Button("Apply…") { confirming = true }
                .disabled(busy || model.compression.blocked)
            }
          }
        }
        .confirmationDialog(
          "Trim this chat?", isPresented: $confirming, titleVisibility: .visible, presenting: model.trimPreview
        ) { _ in
          Button("Trim", role: .destructive) {
            Task { if await model.trim(options, busy: busy) { dismiss() } }
          }
          Button("Cancel", role: .cancel) {}
        } message: { preview in
          Text(preview.summary)
        }
      }
      .worktreeSheetFrame(minWidth: 320, idealWidth: 420, minHeight: 320)
    }
  }
#endif
