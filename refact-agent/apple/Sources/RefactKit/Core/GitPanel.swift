import SwiftUI

struct GitChange: Identifiable, Hashable, Sendable {
  enum Kind: String, Sendable { case change, untracked, conflict }
  let kind: Kind
  let path: String
  let oldPath: String?
  let status: String
  let staged: Bool
  let unstaged: Bool
  var id: String { kind.rawValue + ":" + path }
  var name: String { path.split(separator: "/").last.map(String.init) ?? path }
  var directory: String {
    guard let slash = path.lastIndex(of: "/") else { return "" }
    return String(path[..<slash])
  }
  var letter: String {
    switch kind {
    case .untracked: return "U"
    case .conflict: return "C"
    case .change:
      switch status {
      case "ADDED": return "A"
      case "DELETED": return "D"
      case "RENAMED": return "R"
      case "TYPECHANGE": return "T"
      default: return "M"
      }
    }
  }
  var statusLabel: String {
    switch kind {
    case .untracked: return "Untracked"
    case .conflict: return "Conflicted"
    case .change: return status == "TYPECHANGE" ? "Type changed" : status.capitalized
    }
  }
  var canStage: Bool { kind == .untracked || (kind == .change && unstaged) }
  var canUnstage: Bool { kind == .change && staged }

  static let statuses: Set<String> = ["ADDED", "MODIFIED", "DELETED", "RENAMED", "TYPECHANGE"]

  static func relative(_ value: JSON) -> String? {
    guard let text = value.string, !text.isEmpty, !text.hasPrefix("/"), !text.contains("\0"),
      text.split(separator: "/", omittingEmptySubsequences: false).allSatisfy({
        !$0.isEmpty && $0 != "." && $0 != ".."
      })
    else { return nil }
    return text
  }

  init(kind: Kind, path: String, oldPath: String? = nil, status: String, staged: Bool, unstaged: Bool) {
    self.kind = kind
    self.path = path
    self.oldPath = oldPath
    self.status = status
    self.staged = staged
    self.unstaged = unstaged
  }

  init?(change row: JSON) {
    guard let path = Self.relative(row["relative_path"]), let status = row["status"].string,
      Self.statuses.contains(status), let staged = row["staged"].bool,
      let unstaged = row["unstaged"].bool
    else { return nil }
    var old: String?
    if row["old_path"] != .null {
      guard let value = Self.relative(row["old_path"]) else { return nil }
      old = value
    }
    self.init(kind: .change, path: path, oldPath: old, status: status, staged: staged, unstaged: unstaged)
  }
}

struct GitRepoStatus: Identifiable, Hashable, Sendable {
  let root: String
  let branch: String?
  let headDetached: Bool
  let headOID: String?
  let upstream: String?
  let ahead: Int?
  let behind: Int?
  let repoState: String
  let truncated: Bool
  let changes: [GitChange]
  let untracked: [GitChange]
  let conflicted: [GitChange]
  var id: String { root }
  var name: String { root.split(separator: "/").last.map(String.init) ?? root }
  let headKnown: Bool
  var amendAvailable: Bool { repoState == "clean" && (!headKnown || headOID != nil) }
  var isEmpty: Bool { changes.isEmpty && untracked.isEmpty && conflicted.isEmpty }
  var branchLabel: String {
    if let branch, !headDetached { return branch }
    if let headOID { return "Detached at \(headOID.prefix(8))" }
    return "Detached HEAD"
  }

  init?(_ value: JSON) {
    guard let root = value["root"].string, !root.isEmpty,
      value["branch"] == .null || value["branch"].string != nil
    else { return nil }
    self.root = root
    branch = value["branch"].string
    headDetached = value["head_detached"].bool ?? false
    headOID = value["head_oid"].string
    headKnown = value.object["head_oid"] != nil
    upstream = value["upstream"].string
    ahead = value["ahead"].int
    behind = value["behind"].int
    repoState = value["repo_state"].string ?? "clean"
    truncated = value["truncated"].bool ?? false
    if case .array(let rows) = value["changes"] {
      let parsed = rows.compactMap(GitChange.init(change:))
      guard parsed.count == rows.count else { return nil }
      changes = parsed
    } else {
      var order = [String]()
      var merged = [String: GitChange]()
      for (key, isStaged) in [("staged", true), ("unstaged", false)] {
        for row in value[key].array {
          guard let path = GitChange.relative(row["relative_path"]), let status = row["status"].string,
            GitChange.statuses.contains(status)
          else { return nil }
          let known = merged[path]
          if known == nil { order.append(path) }
          merged[path] = GitChange(
            kind: .change, path: path, status: known?.status ?? status,
            staged: (known?.staged ?? false) || isStaged,
            unstaged: (known?.unstaged ?? false) || !isStaged)
        }
      }
      changes = order.compactMap { merged[$0] }
    }
    var untracked = [GitChange]()
    for row in value["untracked"].array {
      guard let path = GitChange.relative(row["relative_path"]) else { return nil }
      untracked.append(GitChange(kind: .untracked, path: path, status: "UNTRACKED", staged: false, unstaged: true))
    }
    self.untracked = untracked
    var conflicted = [GitChange]()
    for row in value["conflicted"].array {
      guard let path = GitChange.relative(row["relative_path"]) else { return nil }
      conflicted.append(GitChange(kind: .conflict, path: path, status: "CONFLICTED", staged: false, unstaged: true))
    }
    self.conflicted = conflicted
  }

  func change(id: String) -> GitChange? {
    changes.first { $0.id == id } ?? untracked.first { $0.id == id } ?? conflicted.first { $0.id == id }
  }
}

struct GitInclusion: Equatable, Sendable {
  var excluded: Set<String> = []
  var includedUntracked: Set<String> = []

  func includes(_ change: GitChange) -> Bool {
    switch change.kind {
    case .change: return !excluded.contains(change.path)
    case .untracked: return includedUntracked.contains(change.path)
    case .conflict: return false
    }
  }
  mutating func set(_ changes: [GitChange], included: Bool) {
    for change in changes {
      switch change.kind {
      case .change:
        if included { excluded.remove(change.path) } else { excluded.insert(change.path) }
      case .untracked:
        if included { includedUntracked.insert(change.path) } else { includedUntracked.remove(change.path) }
      case .conflict: break
      }
    }
  }
  func pruned(to repo: GitRepoStatus) -> GitInclusion {
    let tracked = Set(repo.changes.map(\.path))
    let loose = Set(repo.untracked.map(\.path))
    return GitInclusion(excluded: excluded.intersection(tracked), includedUntracked: includedUntracked.intersection(loose))
  }
  func included(in repo: GitRepoStatus) -> [GitChange] {
    (repo.changes + repo.untracked).filter(includes)
  }
  static func paths(_ changes: [GitChange]) -> [String] {
    var seen = Set<String>()
    var out = [String]()
    for change in changes {
      var candidates = [change.path]
      if change.status == "RENAMED", let old = change.oldPath { candidates.append(old) }
      for path in candidates {
        if seen.insert(path).inserted { out.append(path) }
      }
    }
    return out
  }
}

enum GitVariant {
  static let topic = "workspace.git"
  static let maxBytes = 512
  static let maxDiffPaths = 32
  static let maxRoots = 16

  static func status(roots: [String]) -> String? {
    guard !roots.isEmpty, roots.count <= maxRoots else { return nil }
    return encode("status", "{\"roots\":[" + roots.map(quoted).joined(separator: ",") + "]}")
  }

  static func diff(root: String?, paths: [String], staged: Bool, againstHead: Bool) -> String? {
    guard paths.count <= maxDiffPaths, !(staged && againstHead) else { return nil }
    var json = "{"
    if let root { json += "\"root\":" + quoted(root) + "," }
    json += "\"paths\":[" + paths.map(quoted).joined(separator: ",") + "],"
    json += "\"staged\":\(staged),\"against_head\":\(againstHead)}"
    return encode("diff", json)
  }

  static func encode(_ kind: String, _ json: String) -> String? {
    var text = Data(json.utf8).base64EncodedString()
    text = text.replacingOccurrences(of: "+", with: "-").replacingOccurrences(of: "/", with: "_")
    while text.hasSuffix("=") { text.removeLast() }
    let variant = kind + "-" + text
    return variant.utf8.count <= maxBytes ? variant : nil
  }

  static func quoted(_ text: String) -> String {
    var out = "\""
    for scalar in text.unicodeScalars {
      switch scalar {
      case "\"": out += "\\\""
      case "\\": out += "\\\\"
      case "\u{08}": out += "\\b"
      case "\u{0C}": out += "\\f"
      case "\n": out += "\\n"
      case "\r": out += "\\r"
      case "\t": out += "\\t"
      default:
        if scalar.value < 0x20 {
          let hex = String(scalar.value, radix: 16)
          out += "\\u" + String(repeating: "0", count: 4 - hex.count) + hex
        } else {
          out.unicodeScalars.append(scalar)
        }
      }
    }
    return out + "\""
  }
}

enum GitPanelIssue: String, LocalizedError {
  case emptySelection = "Select at least one file."
  case emptyMessage = "Enter a commit message."
  case selector = "The selected paths are too long to request a diff."
  case forbidden = "Only project admins can commit. You can still review and stage changes."
  case unavailable = "This diff is unavailable."
  var errorDescription: String? { rawValue }
}

enum GitRequests {
  static func paths(root: String, paths: [String]) throws -> JSON {
    guard !root.isEmpty, !paths.isEmpty else { throw GitPanelIssue.emptySelection }
    return .object(["root": .string(root), "paths": .array(paths.map { .string($0) })])
  }

  static func commit(root: String, message: String, paths: [String], amend: Bool) throws -> JSON {
    let text = message.trimmingCharacters(in: .whitespacesAndNewlines)
    guard !text.isEmpty else { throw GitPanelIssue.emptyMessage }
    guard !root.isEmpty, !paths.isEmpty || amend else { throw GitPanelIssue.emptySelection }
    var body: [String: JSON] = [
      "root": .string(root), "message": .string(text), "paths": .array(paths.map { .string($0) }),
    ]
    if amend { body["amend"] = .bool(true) }
    return .object(body)
  }

  static func stageSummary(_ value: JSON) throws -> String {
    guard let staged = value["staged"].int, let skipped = value["skipped"].int else {
      throw ClientIssue.payload
    }
    let base = "Staged \(staged) \(staged == 1 ? "file" : "files")"
    return skipped > 0 ? base + " · \(skipped) skipped" : base
  }

  static func unstageSummary(_ value: JSON) throws -> String {
    guard let count = value["unstaged"].int else { throw ClientIssue.payload }
    return "Unstaged \(count) \(count == 1 ? "file" : "files")"
  }

  static func commitSummary(_ value: JSON) throws -> String {
    guard let short = value["short_oid"].string, !short.isEmpty, value["oid"].string?.isEmpty == false
    else { throw ClientIssue.payload }
    var text = "Committed \(short)"
    if let summary = value["summary"].string, !summary.isEmpty { text += ": " + summary }
    let skipped = value["skipped"].array.compactMap { $0["path"].string }
    if !skipped.isEmpty { text += " · skipped \(skipped.joined(separator: ", "))" }
    return text
  }
}

struct GitErrorView: Equatable, Sendable {
  let code: String?
  let message: String
  let output: String?

  static let friendly: [String: String] = [
    "bad_request": "The request was rejected by the engine.",
    "not_found": "The repository or file could not be found.",
    "git_error": "Git reported an error.",
    "conflict": "Resolve the merge conflicts before continuing.",
    "nothing_to_commit": "There is nothing to commit.",
    "git_unavailable": "Git is not available for this workspace.",
    "timeout": "The Git operation timed out.",
  ]
  static let rawOutput: [String: String] = [
    "hook_failed": "A Git hook rejected the commit."
  ]

  static func make(_ error: Error) -> GitErrorView {
    if let issue = error as? GitPanelIssue {
      return GitErrorView(code: nil, message: issue.rawValue, output: nil)
    }
    guard let failure = error as? HTTPFailure else {
      return GitErrorView(code: nil, message: error.localizedDescription, output: nil)
    }
    let body = try? JSONDecoder().decode(JSON.self, from: failure.body)
    if let code = body?["code"].string {
      let detail = body?["error"].string ?? ""
      if let raw = rawOutput[code] {
        return GitErrorView(code: code, message: raw, output: detail.isEmpty ? nil : detail)
      }
      let message: String
      if let friendly = friendly[code] {
        message = !detail.isEmpty && detail != friendly ? friendly + " " + detail : friendly
      } else {
        message = detail.isEmpty ? failure.localizedDescription : detail
      }
      return GitErrorView(code: code, message: message, output: nil)
    }
    if failure.status == 401 || failure.status == 403 {
      return GitErrorView(
        code: "forbidden", message: failure.detail ?? "You don't have permission to change this repository.",
        output: nil)
    }
    return GitErrorView(code: nil, message: failure.detail ?? failure.localizedDescription, output: nil)
  }
}

struct GitDiffLine: Identifiable, Equatable, Sendable {
  enum Kind: Sendable { case file, meta, hunk, added, removed, context }
  let id: Int
  let kind: Kind
  let text: String
  let old: Int?
  let new: Int?

  static func parse(_ patch: String, limit: Int = 20_000) -> (lines: [GitDiffLine], clipped: Bool) {
    var raw = patch.split(separator: "\n", omittingEmptySubsequences: false)
    if raw.last?.isEmpty == true { raw.removeLast() }
    var out = [GitDiffLine]()
    var inHunk = false
    var old = 0
    var new = 0
    for line in raw {
      guard out.count < limit else { return (out, true) }
      let text = String(line.hasSuffix("\r") ? line.dropLast() : line)
      let id = out.count
      if text.hasPrefix("diff --git ") {
        inHunk = false
        out.append(GitDiffLine(id: id, kind: .file, text: text, old: nil, new: nil))
      } else if text.hasPrefix("@@") {
        if let match = text.firstMatch(of: #/^@@ -(\d+)(?:,\d+)? \+(\d+)(?:,\d+)? @@/#) {
          old = Int(match.1) ?? 0
          new = Int(match.2) ?? 0
          inHunk = true
        }
        out.append(GitDiffLine(id: id, kind: .hunk, text: text, old: nil, new: nil))
      } else if inHunk, text.hasPrefix("+") {
        out.append(GitDiffLine(id: id, kind: .added, text: String(text.dropFirst()), old: nil, new: new))
        new += 1
      } else if inHunk, text.hasPrefix("-") {
        out.append(GitDiffLine(id: id, kind: .removed, text: String(text.dropFirst()), old: old, new: nil))
        old += 1
      } else if inHunk, text.hasPrefix(" ") {
        out.append(GitDiffLine(id: id, kind: .context, text: String(text.dropFirst()), old: old, new: new))
        old += 1
        new += 1
      } else {
        out.append(GitDiffLine(id: id, kind: .meta, text: text, old: nil, new: nil))
      }
    }
    return (out, false)
  }
}

struct GitDiffResult: Equatable, Sendable {
  let patch: String
  let truncated: Bool
  init(_ payload: JSON) throws {
    guard case .array(let roots) = payload["roots"] else { throw ClientIssue.payload }
    var patches = [String]()
    var truncated = false
    for root in roots {
      guard let patch = root["patch"].string else { throw ClientIssue.payload }
      if !patch.isEmpty { patches.append(patch) }
      truncated = truncated || root["truncated"].bool == true
    }
    self.patch = patches.joined(separator: "\n")
    self.truncated = truncated
  }
}

enum GitDiffMode: String, CaseIterable, Identifiable, Hashable, Sendable {
  case head = "All"
  case staged = "Staged"
  case unstaged = "Unstaged"
  var id: String { rawValue }
}

struct GitDiffTarget: Identifiable, Hashable, Sendable {
  let root: String
  let change: GitChange
  var id: String { root + "\n" + change.id }
  var paths: [String] { GitInclusion.paths([change]) }
  func modes(_ live: GitChange?) -> [GitDiffMode] {
    let current = live ?? change
    var modes: [GitDiffMode] = [.head]
    if current.canUnstage { modes.append(.staged) }
    if current.kind == .change && current.unstaged || current.kind == .untracked { modes.append(.unstaged) }
    return modes
  }
}

@MainActor final class GitChangesStore: ObservableObject {
  let api: APIClient
  let bus: EventBus
  @Published private(set) var repos: [GitRepoStatus] = []
  @Published private(set) var loaded = false
  @Published private(set) var problem: String?
  @Published private(set) var working: String?
  @Published var inclusion: [String: GitInclusion] = [:]
  @Published var messages: [String: String] = [:]
  @Published var failure: GitErrorView?
  @Published var notice: String?

  init(api: APIClient, bus: EventBus) {
    self.api = api
    self.bus = bus
  }

  var canCommit: Bool { !api.isMember }

  func watch() async {
    problem = nil
    do {
      for try await event in bus.events(GitVariant.topic) {
        if Task.isCancelled { return }
        switch event.type {
        case "snapshot", "delta": try accept(event.payload)
        case "reset":
          repos = []
          loaded = false
        case "unavailable":
          repos = []
          loaded = true
          problem = "Git status is unavailable."
        default: break
        }
      }
    } catch {
      if !Task.isCancelled {
        loaded = true
        problem = GitErrorView.make(error).message
      }
    }
  }

  func accept(_ payload: JSON) throws {
    guard case .array(let rows) = payload["roots"] else { throw ClientIssue.payload }
    let parsed = rows.compactMap(GitRepoStatus.init)
    guard parsed.count == rows.count else { throw ClientIssue.payload }
    var next = [String: GitInclusion]()
    for repo in parsed { next[repo.root] = (inclusion[repo.root] ?? GitInclusion()).pruned(to: repo) }
    repos = parsed
    inclusion = next
    loaded = true
    problem = nil
  }

  func refresh() {
    bus.resume()
    bus.refresh(GitVariant.topic)
  }

  func repo(_ root: String) -> GitRepoStatus? { repos.first { $0.root == root } }

  func isIncluded(_ change: GitChange, in root: String) -> Bool {
    (inclusion[root] ?? GitInclusion()).includes(change)
  }

  func setIncluded(_ changes: [GitChange], in root: String, included: Bool) {
    var state = inclusion[root] ?? GitInclusion()
    state.set(changes, included: included)
    inclusion[root] = state
  }

  func included(in repo: GitRepoStatus) -> [GitChange] {
    (inclusion[repo.root] ?? GitInclusion()).included(in: repo)
  }

  @discardableResult
  func stage(_ changes: [GitChange], in root: String) async -> Bool {
    let paths = GitInclusion.paths(changes.filter(\.canStage))
    return await perform("Staging…") { [api] in
      let body = try GitRequests.paths(root: root, paths: paths)
      return try GitRequests.stageSummary(try await api.json("v1/git/stage", method: "POST", body: body))
    }
  }

  @discardableResult
  func unstage(_ changes: [GitChange], in root: String) async -> Bool {
    let paths = GitInclusion.paths(changes.filter(\.canUnstage))
    return await perform("Unstaging…") { [api] in
      let body = try GitRequests.paths(root: root, paths: paths)
      return try GitRequests.unstageSummary(try await api.json("v1/git/unstage", method: "POST", body: body))
    }
  }

  @discardableResult
  func commit(_ repo: GitRepoStatus, amend: Bool) async -> Bool {
    guard canCommit else {
      failure = GitErrorView.make(GitPanelIssue.forbidden)
      return false
    }
    let paths = GitInclusion.paths(included(in: repo))
    let message = messages[repo.root] ?? ""
    let root = repo.root
    let done = await perform(amend ? "Amending…" : "Committing…") { [api] in
      let body = try GitRequests.commit(root: root, message: message, paths: paths, amend: amend)
      return try GitRequests.commitSummary(try await api.json("v1/git/commit", method: "POST", body: body))
    }
    if done { messages[root] = "" }
    return done
  }

  func headMessage(root: String) async -> String? {
    do {
      let log = try await api.json("v1/git/log", query: ["root": root, "limit": "1", "skip": "0"])
      guard var text = log["roots"].array.first?["commits"].array.first?["message"].string else {
        return nil
      }
      while let last = text.last, last.isWhitespace { text.removeLast() }
      return text
    } catch {
      if !Task.isCancelled { failure = GitErrorView.make(error) }
      return nil
    }
  }

  private func perform(_ label: String, _ operation: () async throws -> String) async -> Bool {
    guard working == nil else { return false }
    working = label
    failure = nil
    notice = nil
    defer { working = nil }
    do {
      notice = try await operation()
      bus.refresh(GitVariant.topic)
      return true
    } catch {
      if !(error is CancellationError) { failure = GitErrorView.make(error) }
      return false
    }
  }
}

#if !os(watchOS)
  struct GitPanel: View {
    @ObservedObject var model: WorkspaceModel
    @StateObject private var store: GitChangesStore
    @State private var preview: GitDiffTarget?
    @State private var attempt = 0

    init(model: WorkspaceModel) {
      self.model = model
      _store = StateObject(wrappedValue: GitChangesStore(api: model.api, bus: model.bus))
    }

    var body: some View {
      VStack(alignment: .leading, spacing: 0) {
        #if os(macOS)
          HStack(spacing: 6) {
            Label("Git", systemImage: Destination.git.symbol).font(.headline)
            Spacer()
            refreshButton.labelStyle(.iconOnly).buttonStyle(.borderless)
            MacPanelClose()
          }.padding(.horizontal, 12).frame(height: 36)
          Divider()
        #endif
        List {
          if let problem = store.problem {
            Section {
              Label(problem, systemImage: "exclamationmark.triangle")
              Button("Retry") {
                model.bus.resume()
                attempt += 1
              }
            }
          } else if !store.loaded {
            ProgressView("Loading Git status…")
          } else if store.repos.isEmpty {
            Text("No repositories in this project").foregroundStyle(.secondary)
          }
          GitFeedback(store: store)
          ForEach(store.repos) { repo in
            GitRepoSections(store: store, repo: repo) { preview = GitDiffTarget(root: repo.root, change: $0) }
          }
        }
      }
      .task(id: attempt) { await store.watch() }
      #if os(macOS)
        .sheet(item: $preview) { target in
          GitDiffView(store: store, target: target).frame(minWidth: 640, idealWidth: 860, minHeight: 480)
        }
      #else
        .toolbar { ToolbarItem(placement: .primaryAction) { refreshButton } }
        .navigationDestination(item: $preview) { target in GitDiffView(store: store, target: target) }
      #endif
    }

    private var refreshButton: some View {
      Button {
        store.refresh()
      } label: {
        Label("Refresh", systemImage: "arrow.clockwise")
      }
      .help("Refresh Git status")
    }
  }

  private struct GitFeedback: View {
    @ObservedObject var store: GitChangesStore
    var body: some View {
      if let working = store.working {
        Label {
          Text(working)
        } icon: {
          ProgressView().controlSize(.small)
        }
      }
      if let failure = store.failure {
        VStack(alignment: .leading, spacing: 6) {
          HStack(alignment: .top) {
            Label(failure.message, systemImage: "xmark.octagon").foregroundStyle(.red)
            Spacer()
            Button("Dismiss") { store.failure = nil }.buttonStyle(.borderless)
          }
          if let output = failure.output {
            ScrollView(.horizontal) {
              Text(output).font(.caption.monospaced()).textSelection(.enabled)
            }.frame(maxHeight: 160)
          }
        }.accessibilityElement(children: .contain)
      }
      if let notice = store.notice {
        HStack {
          Label(notice, systemImage: "checkmark.circle").foregroundStyle(.green)
          Spacer()
          Button("Dismiss") { store.notice = nil }.buttonStyle(.borderless)
        }
      }
    }
  }

  private struct GitRepoSections: View {
    @ObservedObject var store: GitChangesStore
    let repo: GitRepoStatus
    let open: (GitChange) -> Void
    @State private var amend = false
    @State private var confirming = false
    @State private var draftBeforeAmend: String?

    private var busy: Bool { store.working != nil }
    private var included: [GitChange] { store.included(in: repo) }
    private var message: Binding<String> {
      Binding(get: { store.messages[repo.root] ?? "" }, set: { store.messages[repo.root] = $0 })
    }
    private var canSubmit: Bool {
      !busy && !message.wrappedValue.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        && (!included.isEmpty || amend)
    }

    var body: some View {
      Section {
        if repo.repoState != "clean" {
          Label("Operation in progress: \(repo.repoState.replacingOccurrences(of: "_", with: " "))", systemImage: "exclamationmark.triangle")
            .foregroundStyle(.orange)
        }
        if repo.truncated {
          Text("The change list was truncated by the engine.").font(.caption).foregroundStyle(.secondary)
        }
        if repo.isEmpty { Text("No local changes").foregroundStyle(.secondary) }
      } header: {
        HStack {
          Label(repo.branchLabel, systemImage: "arrow.triangle.branch")
          if let ahead = repo.ahead, ahead > 0 { Text("↑\(ahead)") }
          if let behind = repo.behind, behind > 0 { Text("↓\(behind)") }
          Spacer()
          Text(repo.name).foregroundStyle(.secondary).lineLimit(1).truncationMode(.middle)
        }.help(repo.root)
      }
      if !repo.conflicted.isEmpty {
        Section("Conflicts (\(repo.conflicted.count))") {
          ForEach(repo.conflicted) { row($0) }
        }
      }
      if !repo.changes.isEmpty {
        Section {
          ForEach(repo.changes) { row($0) }
        } header: {
          groupHeader("Changes", repo.changes)
        }
      }
      if !repo.untracked.isEmpty {
        Section {
          ForEach(repo.untracked) { row($0) }
        } header: {
          groupHeader("Untracked", repo.untracked)
        }
      }
      if !repo.isEmpty || amend { commitSection }
    }

    private func groupHeader(_ title: String, _ rows: [GitChange]) -> some View {
      let selected = rows.filter { store.isIncluded($0, in: repo.root) }
      return HStack {
        Text("\(title) (\(rows.count))")
        Spacer()
        Menu {
          Button(selected.count == rows.count ? "Exclude All" : "Include All") {
            store.setIncluded(rows, in: repo.root, included: selected.count != rows.count)
          }
          Button("Stage Included") { Task { await store.stage(selected, in: repo.root) } }
            .disabled(busy || !selected.contains(where: \.canStage))
          Button("Stage All") { Task { await store.stage(rows, in: repo.root) } }
            .disabled(busy || !rows.contains(where: \.canStage))
          Button("Unstage All") { Task { await store.unstage(rows, in: repo.root) } }
            .disabled(busy || !rows.contains(where: \.canUnstage))
        } label: {
          Label("Actions", systemImage: "ellipsis.circle").labelStyle(.iconOnly)
        }
        .menuStyle(.button)
        .buttonStyle(.borderless)
        .fixedSize()
        .accessibilityLabel("\(title) actions")
      }
    }

    private func row(_ change: GitChange) -> some View {
      let included = store.isIncluded(change, in: repo.root)
      return HStack(spacing: 8) {
        if change.kind != .conflict {
          Button {
            store.setIncluded([change], in: repo.root, included: !included)
          } label: {
            Image(systemName: included ? "checkmark.square.fill" : "square")
              #if os(iOS)
                .frame(minWidth: NativeLayout.target, minHeight: NativeLayout.target)
                .contentShape(Rectangle())
              #endif
          }
          .buttonStyle(.borderless)
          .accessibilityLabel(included ? "Exclude \(change.path) from commit" : "Include \(change.path) in commit")
        }
        Button {
          open(change)
        } label: {
          HStack(spacing: 6) {
            VStack(alignment: .leading, spacing: 2) {
              Text(change.name).lineLimit(1)
              if !change.directory.isEmpty || change.oldPath != nil {
                Text(change.oldPath.map { "from \($0)" } ?? change.directory)
                  .font(.caption).foregroundStyle(.secondary).lineLimit(1).truncationMode(.head)
              }
            }
            Spacer(minLength: 4)
            if change.staged && change.unstaged {
              Image(systemName: "circle.lefthalf.filled").foregroundStyle(.secondary).help("Partially staged")
            } else if change.staged {
              Image(systemName: "tray.full").foregroundStyle(.secondary).help("Staged")
            }
            Text(change.letter).font(.caption.monospaced().bold()).foregroundStyle(color(change))
          }.contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel("\(change.path), \(change.statusLabel)\(change.staged ? ", staged" : "")")
        .accessibilityHint("Shows the diff")
      }
      .contextMenu { actions(change) }
      #if os(iOS)
        .swipeActions(edge: .trailing) {
          if change.canStage {
            Button("Stage") { Task { await store.stage([change], in: repo.root) } }.tint(.green).disabled(busy)
          }
          if change.canUnstage {
            Button("Unstage") { Task { await store.unstage([change], in: repo.root) } }.tint(.orange).disabled(busy)
          }
        }
      #endif
    }

    @ViewBuilder private func actions(_ change: GitChange) -> some View {
      Button("Show Diff") { open(change) }
      if change.canStage {
        Button("Stage") { Task { await store.stage([change], in: repo.root) } }.disabled(busy)
      }
      if change.canUnstage {
        Button("Unstage") { Task { await store.unstage([change], in: repo.root) } }.disabled(busy)
      }
    }

    private func color(_ change: GitChange) -> Color {
      switch change.letter {
      case "A", "U": return .green
      case "D", "C": return .red
      case "R": return .blue
      default: return .orange
      }
    }

    @ViewBuilder private var commitSection: some View {
      Section("Commit") {
        if store.canCommit {
          TextField("Commit message", text: message, axis: .vertical)
            .lineLimit(2...8)
            .disabled(busy)
          Toggle("Amend last commit", isOn: $amend)
            .disabled(busy || !repo.amendAvailable)
            .onChange(of: amend) { _, on in toggleAmend(on) }
          Text("\(included.count) of \(repo.changes.count + repo.untracked.count) files included")
            .font(.caption).foregroundStyle(.secondary)
          Button(amend ? "Amend Commit…" : "Commit…") { confirming = true }
            .disabled(!canSubmit)
            .keyboardShortcut(.return, modifiers: .command)
        } else {
          Label(GitPanelIssue.forbidden.rawValue, systemImage: "lock").foregroundStyle(.secondary)
        }
      }
      .onChange(of: repo.amendAvailable) { _, available in if !available { amend = false } }
      .confirmationDialog(
        amend ? "Amend the last commit on \(repo.branchLabel)?" : "Commit \(included.count) \(included.count == 1 ? "file" : "files") to \(repo.branchLabel)?",
        isPresented: $confirming, titleVisibility: .visible
      ) {
        Button(amend ? "Amend Commit" : "Commit") {
          let amending = amend
          Task {
            if await store.commit(repo, amend: amending) {
              amend = false
              draftBeforeAmend = nil
            }
          }
        }
        Button("Cancel", role: .cancel) {}
      } message: {
        Text(confirmationText)
      }
    }

    private var confirmationText: String {
      let names = included.prefix(5).map(\.path).joined(separator: "\n")
      let more = included.count > 5 ? "\n…and \(included.count - 5) more" : ""
      let warning = amend ? "This rewrites the latest commit. " : ""
      return warning + "Git hooks may run.\n" + names + more
    }

    private func toggleAmend(_ on: Bool) {
      store.failure = nil
      if !on {
        if let draft = draftBeforeAmend { store.messages[repo.root] = draft }
        draftBeforeAmend = nil
        return
      }
      guard message.wrappedValue.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return }
      draftBeforeAmend = message.wrappedValue
      let root = repo.root
      Task {
        if let head = await store.headMessage(root: root), amend,
          (store.messages[root] ?? "").trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        {
          store.messages[root] = head
        }
      }
    }
  }

  struct GitDiffView: View {
    @ObservedObject var store: GitChangesStore
    let target: GitDiffTarget
    @State private var mode = GitDiffMode.head
    @State private var lines: [GitDiffLine] = []
    @State private var clipped = false
    @State private var truncated = false
    @State private var loading = true
    @State private var problem: String?
    @Environment(\.dismiss) private var dismiss

    private var live: GitChange? { store.repo(target.root)?.change(id: target.change.id) }
    private var current: GitChange { live ?? target.change }

    var body: some View {
      VStack(alignment: .leading, spacing: 0) {
        header.padding(12)
        Divider()
        content
      }
      .navigationTitle(target.change.name)
      .task(id: mode) { await watch() }
      .onChange(of: target.modes(live)) { _, modes in if !modes.contains(mode) { mode = .head } }
    }

    private var header: some View {
      VStack(alignment: .leading, spacing: 8) {
        HStack(alignment: .firstTextBaseline) {
          VStack(alignment: .leading, spacing: 2) {
            Text(target.change.path).font(.headline).lineLimit(2).truncationMode(.middle).textSelection(.enabled)
            Text(live == nil ? "No longer changed" : current.statusLabel + (current.staged ? (current.unstaged ? " · partially staged" : " · staged") : ""))
              .font(.caption).foregroundStyle(.secondary)
          }
          Spacer()
          #if os(macOS)
            Button("Done") { dismiss() }.keyboardShortcut(.cancelAction)
          #endif
        }
        ViewThatFits(in: .horizontal) {
          HStack {
            modePicker
            Spacer()
            stageButtons
          }
          VStack(alignment: .leading, spacing: 8) {
            modePicker
            HStack { stageButtons }
          }
        }
        if let failure = store.failure {
          Text(failure.message).font(.caption).foregroundStyle(.red)
        } else if let notice = store.notice {
          Text(notice).font(.caption).foregroundStyle(.green)
        }
      }
    }

    private var modePicker: some View {
      Picker("Diff", selection: $mode) {
        ForEach(target.modes(live)) { Text($0.rawValue).tag($0) }
      }
      .pickerStyle(.segmented)
      .fixedSize()
    }

    @ViewBuilder private var stageButtons: some View {
      if let live, live.canStage {
        Button("Stage") { Task { await store.stage([live], in: target.root) } }.disabled(store.working != nil)
      }
      if let live, live.canUnstage {
        Button("Unstage") { Task { await store.unstage([live], in: target.root) } }.disabled(store.working != nil)
      }
    }

    @ViewBuilder private var content: some View {
      if let problem {
        ContentUnavailableView("Diff unavailable", systemImage: "exclamationmark.triangle", description: Text(problem))
      } else if loading {
        ProgressView("Loading diff…").frame(maxWidth: .infinity, maxHeight: .infinity)
      } else if lines.isEmpty {
        ContentUnavailableView("No textual changes", systemImage: "doc.text", description: Text("The file may be binary or unchanged in this view."))
      } else {
        ScrollView([.vertical, .horizontal]) {
          LazyVStack(alignment: .leading, spacing: 0) {
            if truncated || clipped {
              Text(truncated ? "The diff was truncated by the engine." : "Showing the first \(lines.count) lines.")
                .font(.caption).foregroundStyle(.secondary).padding(6)
            }
            ForEach(lines) { GitDiffLineRow(line: $0) }
          }
          .padding(.vertical, 4)
          .textSelection(.enabled)
        }
      }
    }

    private func watch() async {
      loading = true
      problem = nil
      lines = []
      guard let variant = GitVariant.diff(
        root: target.root, paths: target.paths, staged: mode == .staged, againstHead: mode == .head)
      else {
        problem = GitPanelIssue.selector.rawValue
        loading = false
        return
      }
      do {
        for try await event in store.bus.events(GitVariant.topic, variant: variant) {
          if Task.isCancelled { return }
          switch event.type {
          case "snapshot", "delta":
            let result = try GitDiffResult(event.payload)
            let parsed = GitDiffLine.parse(result.patch)
            lines = parsed.lines
            clipped = parsed.clipped
            truncated = result.truncated
            loading = false
            problem = nil
          case "reset": loading = true
          case "unavailable":
            problem = GitPanelIssue.unavailable.rawValue
            loading = false
          default: break
          }
        }
      } catch {
        if !Task.isCancelled {
          problem = GitErrorView.make(error).message
          loading = false
        }
      }
    }
  }

  private struct GitDiffLineRow: View {
    let line: GitDiffLine
    @ScaledMetric(relativeTo: .caption2) private var gutter: CGFloat = 44
    var body: some View {
      HStack(alignment: .top, spacing: 0) {
        number(line.old)
        number(line.new)
        Text(marker + line.text)
          .font(.system(.caption, design: .monospaced).weight(line.kind == .file || line.kind == .hunk ? .semibold : .regular))
          .foregroundStyle(foreground)
          .fixedSize(horizontal: true, vertical: false)
          .padding(.horizontal, 6)
      }
      .frame(maxWidth: .infinity, alignment: .leading)
      .background(background)
      .accessibilityElement(children: .ignore)
      .accessibilityLabel(accessibility)
    }

    private var marker: String {
      switch line.kind {
      case .added: return "+"
      case .removed: return "-"
      case .context: return " "
      default: return ""
      }
    }
    private var foreground: Color {
      switch line.kind {
      case .file, .hunk, .meta: return .secondary
      default: return .primary
      }
    }
    private var background: Color {
      switch line.kind {
      case .added: return .green.opacity(0.15)
      case .removed: return .red.opacity(0.15)
      case .hunk: return .blue.opacity(0.08)
      default: return .clear
      }
    }
    private var accessibility: String {
      switch line.kind {
      case .added: return "Added line \(line.new ?? 0): \(line.text)"
      case .removed: return "Removed line \(line.old ?? 0): \(line.text)"
      case .context: return "Line \(line.new ?? 0): \(line.text)"
      default: return line.text
      }
    }
    private func number(_ value: Int?) -> some View {
      Text(value.map(String.init) ?? "")
        .font(.system(.caption2, design: .monospaced))
        .foregroundStyle(.tertiary)
        .frame(width: gutter, alignment: .trailing)
    }
  }
#endif
