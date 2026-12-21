import Foundation

/// The subset of `APIClient` the files feature needs; tests substitute a scripted transport.
protocol FilesTransport: Sendable {
  func json(_ path: String, method: String, query: [String: String], body: JSON?) async throws
    -> JSON
}

extension APIClient: FilesTransport {}

/// A classified failure from the files routes or the `workspace.files` bus topic.
struct FilesFailure: LocalizedError, Equatable, Sendable {
  static let privacyBlockedPrefix = "Blocked by privacy rules:"

  enum Kind: Equatable, Sendable {
    /// HTTP status from the engine.
    case http(Int)
    /// The manual browse request did not settle in time.
    case timeout
    /// The bus refused the topic: `unauthorized`, `revoked` or `forbidden`.
    case denied(String)
    /// The bus reported the projection unavailable with this code.
    case unavailable(String)
    case invalidResponse
    case transport
  }

  var kind: Kind
  /// Engine `detail` text, when the server sent one.
  var detail: String?
  /// Description of the underlying error for transport failures.
  var underlying: String?

  init(kind: Kind, detail: String? = nil, underlying: String? = nil) {
    self.kind = kind
    self.detail = detail
    self.underlying = underlying
  }

  static let timeout = FilesFailure(kind: .timeout)

  static func from(_ error: Error) -> FilesFailure {
    if let failure = error as? FilesFailure { return failure }
    if let http = error as? HTTPFailure {
      let detail = http.detail.flatMap { $0.isEmpty ? nil : $0 }
      return FilesFailure(kind: .http(http.status), detail: detail)
    }
    if error is FilesDecodingError || error is DecodingError || error as? ClientIssue == .payload {
      return FilesFailure(kind: .invalidResponse, underlying: error.localizedDescription)
    }
    return FilesFailure(kind: .transport, underlying: error.localizedDescription)
  }

  var status: Int? {
    switch kind {
    case .http(let status): return status
    case .denied: return 403
    case .unavailable(let code): return code == "not_found" ? 404 : nil
    default: return nil
    }
  }

  var isAccessDenied: Bool { status == 403 }
  var isPrivacyBlocked: Bool {
    isAccessDenied && (detail?.hasPrefix(Self.privacyBlockedPrefix) ?? false)
  }
  var isConflict: Bool { status == 409 }

  /// Supplementary text worth showing under a generic message.
  var supplement: String? {
    switch kind {
    case .timeout:
      return "The request timed out after \(Int(FilesService.browseTimeoutSeconds)) seconds."
    case .transport, .invalidResponse: return underlying
    case .http(let status):
      return detail ?? "HTTP \(status) · \(HTTPURLResponse.localizedString(forStatusCode: status))"
    case .unavailable(let code): return code == "unavailable" ? nil : "Bus code: \(code)"
    case .denied: return detail
    }
  }

  var errorDescription: String? {
    detail ?? supplement ?? "The workspace worker could not complete the request."
  }

  // MARK: Messages mirroring the web explorer and viewer

  var directoryMessage: String {
    if isPrivacyBlocked { return "Directory blocked by privacy rules" }
    if isAccessDenied { return "Directory is outside readable project directories" }
    if kind == .timeout { return "Directory request timed out" }
    return "Directory could not be loaded"
  }

  var treeTitle: String { isPrivacyBlocked ? "Files blocked" : "Files unavailable" }

  var treeDescription: String {
    if isPrivacyBlocked { return "This directory is blocked by privacy rules." }
    if isAccessDenied {
      return detail
        ?? "This directory is outside the directories the workspace worker may read."
    }
    if kind == .timeout {
      return "Workspace files request timed out after \(Int(FilesService.browseTimeoutSeconds)) seconds."
    }
    return "The workspace worker could not load files."
  }

  func fileTitle() -> String { isPrivacyBlocked ? "File blocked" : "File unavailable" }

  func fileDescription(manual: Bool) -> String {
    if isPrivacyBlocked { return "This file is blocked by privacy rules." }
    if manual { return detail ?? "This file could not be opened." }
    if isAccessDenied {
      return detail ?? "This file is outside the directories the workspace worker may read."
    }
    return "The workspace worker could not read this file."
  }

  var saveMessage: String {
    if isConflict { return "This file changed on disk since it was loaded." }
    if isPrivacyBlocked { return "Saving is blocked by privacy rules." }
    if status == 413 { return detail ?? "The file is larger than the 1 MiB editing limit." }
    return detail ?? underlying ?? "The file could not be saved."
  }
}

/// HTTP side of the files feature: explicit folder browse, file read/open and guarded writes.
struct FilesService: Sendable {
  static let browseTimeoutSeconds: Double = 15
  /// Engine `MAX_EDIT_BYTES`.
  static let maxEditBytes = 1024 * 1024

  let transport: any FilesTransport
  var browseTimeout: Duration = .seconds(FilesService.browseTimeoutSeconds)

  init(transport: any FilesTransport, browseTimeout: Duration = .seconds(FilesService.browseTimeoutSeconds)) {
    self.transport = transport
    self.browseTimeout = browseTimeout
  }

  /// `POST v1/files/browse` for folders outside the live project tree (read-only browse).
  func browse(_ path: String) async throws -> FilesTreeListing {
    let transport = self.transport
    do {
      let json = try await Self.withTimeout(browseTimeout) {
        try await transport.json(
          "v1/files/browse", method: "POST", query: [:], body: .object(["path": .string(path)]))
      }
      return try FilesTreeListing(json)
    } catch {
      throw FilesFailure.from(error)
    }
  }

  /// `GET v1/files/read` for project files.
  func read(_ path: String, lineStart: Int? = nil, lineEnd: Int? = nil) async throws -> FileContent {
    var query = ["path": path]
    if let lineStart { query["line_start"] = String(lineStart) }
    if let lineEnd { query["line_end"] = String(lineEnd) }
    do {
      return try FileContent(
        try await transport.json("v1/files/read", method: "GET", query: query, body: nil))
    } catch {
      throw FilesFailure.from(error)
    }
  }

  /// `POST v1/files/open` for explicitly chosen paths; the server decides `can_edit`.
  func open(_ path: String) async throws -> FileContent {
    do {
      return try FileContent(
        try await transport.json(
          "v1/files/open", method: "POST", query: [:], body: .object(["path": .string(path)])))
    } catch {
      throw FilesFailure.from(error)
    }
  }

  func load(_ path: String, manual: Bool) async throws -> FileContent {
    manual ? try await open(path) : try await read(path)
  }

  /// `POST v1/files/write`, guarded by the revision the draft was based on. The engine answers
  /// 409 when the file's mtime or digest changed, or when an editor buffer differs from disk.
  func write(path: String, content: String, expectedMtimeMs: Int64?, expectedDigest: String?)
    async throws -> FileWriteResult
  {
    var body: [String: JSON] = ["path": .string(path), "content": .string(content)]
    if let expectedMtimeMs { body["expected_mtime_ms"] = .number(Double(expectedMtimeMs)) }
    if let expectedDigest { body["expected_digest"] = .string(expectedDigest) }
    do {
      return try FileWriteResult(
        try await transport.json("v1/files/write", method: "POST", query: [:], body: .object(body)))
    } catch {
      throw FilesFailure.from(error)
    }
  }

  static func withTimeout<T: Sendable>(
    _ duration: Duration, _ operation: @escaping @Sendable () async throws -> T
  ) async throws -> T {
    try await withThrowingTaskGroup(of: T.self) { group in
      group.addTask { try await operation() }
      group.addTask {
        try await Task.sleep(for: duration)
        throw FilesFailure.timeout
      }
      defer { group.cancelAll() }
      guard let first = try await group.next() else { throw CancellationError() }
      return first
    }
  }
}
