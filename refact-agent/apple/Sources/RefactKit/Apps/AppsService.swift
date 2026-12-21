import Foundation

enum AppsFailure: LocalizedError, Equatable {
  case invalidResponse(String)
  case message(String)

  var errorDescription: String? {
    switch self {
    case .invalidResponse(let what): return "Invalid \(what) response from Refact."
    case .message(let text): return text
    }
  }
}

/// HTTP surface of the Apps feature (services/refact/apps.ts plus the chat
/// app-workspace endpoint used for pins).
struct AppsService: Sendable {
  let api: APIClient

  private static func optional(_ value: String?) -> String? {
    guard let value, !value.isEmpty else { return nil }
    return value
  }

  /// POST v1/apps/commands; `hostChatID` scopes the caller like the web `chat_id` query.
  func command(_ fields: [String: JSON], hostChatID: String?) async throws -> JSON {
    var query: [String: String] = [:]
    if let chat = Self.optional(hostChatID) { query["chat_id"] = chat }
    return try await api.json(
      "v1/apps/commands", method: "POST", query: query, body: .object(fields))
  }

  func document(appID: String, revision: String, chatID: String?, bindingID: String?) async throws
    -> AppDocument
  {
    var query = ["revision": revision]
    if let chat = Self.optional(chatID) { query["chat_id"] = chat }
    if let binding = Self.optional(bindingID) { query["binding_id"] = binding }
    let value = try await api.json("v1/apps/\(APIClient.segment(appID))/document", query: query)
    guard let document = AppDocument.parse(value, appID: appID, revision: revision) else {
      throw AppsFailure.invalidResponse("app document")
    }
    return document
  }

  func published(appID: String, revision: String) async throws -> String {
    let value = try await api.json(
      "v1/apps/\(APIClient.segment(appID))/published", query: ["revision": revision])
    guard let html = AppDocument.parsePublished(value, appID: appID, revision: revision) else {
      throw AppsFailure.invalidResponse("published app")
    }
    return html
  }

  /// Current chat workspace from the trajectory (the web retry path). A chat that
  /// was never saved or has no workspace starts from an empty revision 0.
  func workspace(chatID: String) async throws -> JSON {
    let value: JSON
    do {
      value = try await api.json("v1/trajectories/\(APIClient.segment(chatID))")
    } catch let failure as HTTPFailure where failure.status == 404 {
      return AppWorkspaceModel.empty()
    }
    guard value["id"].string == chatID else { throw AppsFailure.invalidResponse("chat workspace") }
    let raw = value["app_workspace"]
    if raw == .null { return AppWorkspaceModel.empty() }
    guard AppWorkspaceModel.isValid(raw) else {
      throw AppsFailure.message("This app workspace version is read-only.")
    }
    return raw
  }

  func saveWorkspace(chatID: String, workspace: JSON, expectedRevision: Int) async throws -> JSON {
    var sent = workspace
    sent["revision"] = .number(Double(expectedRevision))
    let result = try await api.json(
      "v1/chats/\(APIClient.segment(chatID))/app-workspace", method: "POST",
      body: .object([
        "type": .string("set_app_workspace"),
        "expected_revision": .number(Double(expectedRevision)),
        "workspace": sent,
        "client_request_id": .string(AppsText.newUUID()),
      ]))
    let stored = result["app_workspace"]
    guard AppWorkspaceModel.isValid(stored) else {
      throw AppsFailure.invalidResponse("workspace save")
    }
    return stored
  }

  /// Pins `appID` to the chat, reusing an existing binding. Retries once on a
  /// revision conflict with a freshly read workspace.
  func pin(appID: String, chatID: String) async throws -> (binding: String, revision: Int) {
    var lastError: Error?
    for _ in 0..<2 {
      let current = try await workspace(chatID: chatID)
      guard let pinned = AppWorkspaceModel.pin(current, appID: appID) else {
        throw AppsFailure.message(
          "This chat cannot pin another app (limit \(AppWorkspaceModel.maxBindings) apps).")
      }
      if !pinned.created { return (pinned.bindingID, AppWorkspaceModel.revision(current)) }
      do {
        let stored = try await saveWorkspace(
          chatID: chatID, workspace: pinned.workspace,
          expectedRevision: AppWorkspaceModel.revision(current))
        guard
          AppWorkspaceModel.bindings(stored).contains(where: { $0.bindingID == pinned.bindingID })
        else { throw AppsFailure.invalidResponse("workspace save") }
        return (pinned.bindingID, AppWorkspaceModel.revision(stored))
      } catch let failure as HTTPFailure where failure.status == 409 {
        lastError = failure
      }
    }
    throw lastError ?? AppsFailure.message("App layout could not be saved.")
  }

  /// Human-readable error preserving the server's own explanation when present.
  static func describe(_ error: Error) -> String {
    if let failure = error as? HTTPFailure {
      if let body = try? JSONDecoder().decode(JSON.self, from: failure.body) {
        for key in ["error", "detail", "message"] {
          if let text = body[key].string, !text.isEmpty { return text }
        }
      }
      return failure.localizedDescription
    }
    if error is CancellationError { return "Cancelled." }
    return error.localizedDescription
  }
}

enum AppCapturePolicy {
  static let unavailable = "Native app capture is unavailable: the runtime that enforces redaction is not bundled."

  static func decline(request: String, credentials: [String: JSON]) -> [String: JSON] {
    failure(request: request, credentials: credentials, message: unavailable)
  }

  static func failure(request: String, credentials: [String: JSON], message: String) -> [String: JSON] {
    var fields = credentials
    fields["action"] = .string("capture_response")
    fields["request_id"] = .string(request)
    fields["data_url"] = .null
    fields["error"] = .string(AppsText.jsPrefix(message, 200))
    return fields
  }

  /// `capture_response` for a validated capture: only an `ok` result carries an image.
  static func response(request: String, credentials: [String: JSON], capture: AppCaptureResult)
    -> [String: JSON]
  {
    var fields = credentials
    fields["action"] = .string("capture_response")
    fields["request_id"] = .string(request)
    fields["data_url"] = capture.status == .ok ? capture.dataURL.map(JSON.string) ?? .null : .null
    fields["metadata"] = capture.metadata
    return fields
  }
}
