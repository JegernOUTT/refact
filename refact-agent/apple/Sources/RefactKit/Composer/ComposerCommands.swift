import Foundation

/// A failed command: `definite` when the engine refused it (4xx other than 408),
/// otherwise the outcome is unknown and it may already have applied.
struct ComposerFailure: LocalizedError, Equatable {
  let message: String
  let definite: Bool
  var errorDescription: String? { message }
}

typealias ComposerPost = @Sendable (JSON) async throws -> (status: Int, body: JSON)

/// Wire contract of `POST v1/chats/{id}/commands` as used by the web composer
/// (gui/src/services/refact/chatCommands.ts) and checked by the engine (refact-chat-api send.rs).
enum ComposerCommands {
  static let settingsChanged = "Chat settings changed. Review the current settings before editing again."

  static func path(_ chatID: String) -> String { "v1/chats/\(APIClient.segment(chatID))/commands" }

  static func newID() -> String { UUID().uuidString.lowercased() }

  static func transport(api: APIClient, chatID: String) -> ComposerPost {
    { body in
      let (data, http) = try await api.response(path(chatID), method: "POST", body: body)
      guard !data.isEmpty, let receipt = try? JSONDecoder().decode(JSON.self, from: data) else {
        throw ComposerFailure(message: "The engine did not confirm the command outcome.", definite: false)
      }
      return (http.statusCode, receipt)
    }
  }

  /// `set_params_versioned` accepts only `client_request_id` and `mutation` (deny_unknown_fields).
  static func settings(expected: String, mutationID: String, patch: JSON, requestID: String) -> JSON {
    .object([
      "type": .string("set_params_versioned"),
      "client_request_id": .string(requestID),
      "mutation": .object([
        "expected_revision": .string(expected), "mutation_id": .string(mutationID), "patch": patch,
      ]),
    ])
  }

  /// Validated settings (web `applyValidatedChatSettings`): approval preferences only.
  static func validatedSettings(_ change: ComposerPermissions.Change, requestID: String) -> JSON {
    .object([
      "type": .string("set_params"),
      "client_request_id": .string(requestID),
      "patch": change.patch,
    ])
  }

  /// The web accepts only `status == "applied"` with a settings revision; anything else is unknown.
  static func validatedRevision(_ receipt: JSON) throws -> String {
    guard receipt["status"].string == "applied", let revision = receipt["settings_revision"].string,
      !revision.trimmingCharacters(in: .whitespaces).isEmpty
    else {
      throw ComposerFailure(message: "The engine did not confirm the settings change.", definite: false)
    }
    return revision
  }

  static func toolDecisions(_ pauses: [ComposerToolPause], accepted: Bool, requestID: String) -> JSON {
    let eligible = ComposerToolPause.eligibleIDs(pauses)
    var seen = Set<String>()
    let ids = pauses.map(\.toolCallID).filter { seen.insert($0).inserted }
    return .object([
      "type": .string("tool_decisions"),
      "client_request_id": .string(requestID),
      "decisions": .array(
        ids.map { .object(["tool_call_id": .string($0), "accepted": .bool(accepted && eligible.contains($0))]) }),
    ])
  }

  static func pythonDecision(_ requestID: String, decision: PythonDecision, clientRequestID: String) -> JSON {
    .object([
      "type": .string("python_approval_decision"),
      "client_request_id": .string(clientRequestID),
      "request_id": .string(requestID),
      "decision": .string(decision.rawValue),
    ])
  }

  static func answers(_ set: ComposerQuestionSet, answers: [JSON], requestID: String) -> JSON {
    .object([
      "type": .string("answer_questions"),
      "client_request_id": .string(requestID),
      "priority": .bool(true),
      "tool_call_id": .string(set.toolCallID),
      "answers": .array(answers),
      "asked_at_ms": .number(set.askedAtMs),
    ])
  }

  /// Web `updateVersionedChatSettings` + the `result_revision === current_revision` check in
  /// `flushChatSettings`: returns the applied revision or throws.
  static func appliedRevision(_ receipt: JSON, mutationID: String) throws -> String {
    let settings = receipt["settings"]
    guard settings["mutation_id"].string?.lowercased() == mutationID.lowercased(),
      let status = settings["status"].string, status == "applied" || status == "replayed",
      receipt["status"].string == status,
      let result = settings["result_revision"].string, !result.trimmingCharacters(in: .whitespaces).isEmpty,
      let current = settings["current_revision"].string, !current.trimmingCharacters(in: .whitespaces).isEmpty
    else {
      throw ComposerFailure(
        message: "The engine did not confirm the settings mutation outcome.", definite: false)
    }
    guard result == current else { throw ComposerFailure(message: settingsChanged, definite: true) }
    return result
  }

  static func failure(_ error: Error) -> ComposerFailure {
    if let failure = error as? ComposerFailure { return failure }
    if case let ChatIssue.command(status, code, _) = error {
      return ComposerFailure(message: error.localizedDescription,
        definite: (400..<500).contains(status) && status != 408 && code != "outcome_unknown")
    }
    if let http = error as? HTTPFailure {
      let body = (try? JSONDecoder().decode(JSON.self, from: http.body)) ?? .null
      let definite = (400..<500).contains(http.status) && http.status != 408
        && body["code"].string != "outcome_unknown" && body["status"].string != "outcome_unknown"
      if http.status == 409,
        body["status"].string == "settings_conflict" || body["code"].string == "settings_conflict"
      {
        return ComposerFailure(message: settingsChanged, definite: true)
      }
      let detail = (body["error"].string ?? body["detail"].string)?
        .replacingOccurrences(of: "\\s+", with: " ", options: .regularExpression)
        .trimmingCharacters(in: .whitespaces)
      let message = detail.map { String($0.prefix(300)) }.flatMap { $0.isEmpty ? nil : $0 }
      return ComposerFailure(message: message ?? http.localizedDescription, definite: definite)
    }
    if error is CancellationError {
      return ComposerFailure(message: "The request was cancelled.", definite: false)
    }
    return ComposerFailure(message: error.localizedDescription, definite: false)
  }

  /// The web deep link (`?chat=`, gui/src/hooks/useChatDeepLink.ts) for decisions handed off to the browser.
  static func webURL(_ base: URL, chatID: String) -> URL? {
    guard var components = URLComponents(url: base, resolvingAgainstBaseURL: false) else { return nil }
    components.queryItems = [URLQueryItem(name: "chat", value: chatID)]
    components.fragment = nil
    return components.url
  }
}
