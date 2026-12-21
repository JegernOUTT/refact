import Foundation

/// Visible, honest chat failures. Messages mirror the web client where it has one.
enum ChatIssue: LocalizedError, Equatable {
  case invalidSnapshot
  case openFailed(String)
  case unconfirmedOpen
  case detailUnavailable
  case detailStatus(Int)
  case detailConflict
  case detailInvalid
  case detailWrongTool
  case detailWrong
  case changed
  case historyInvalid
  case history(String)
  case emptyMessage
  case unconfirmedSend
  case command(status: Int, code: String?, detail: String?)
  case invalidDecision
  case streamEnded

  var message: String {
    switch self {
    case .invalidSnapshot: return "The engine sent an invalid chat snapshot."
    case .openFailed(let detail): return "Could not open this chat. \(detail)"
    case .unconfirmedOpen: return "The engine did not confirm the open chat revision."
    case .detailUnavailable: return "Message details are unavailable."
    case .detailStatus(let status): return "Could not load message details (\(status))."
    case .detailConflict: return "The chat changed while loading message details. Try again."
    case .detailInvalid: return "The engine returned invalid message details."
    case .detailWrongTool: return "The engine returned the wrong tool output."
    case .detailWrong: return "The engine returned the wrong message details."
    case .changed: return "The chat changed while loading. Try again."
    case .historyInvalid: return "The engine returned an invalid history page."
    case .history(let detail): return "Could not load earlier messages. \(detail)"
    case .emptyMessage: return "Write a message or attach an image first."
    case .unconfirmedSend: return "The engine did not confirm that the message was queued."
    case .command(let status, let code, let detail):
      if status == 409, code == "settings_conflict" {
        return "Chat settings changed. Review the current settings before editing again."
      }
      if status == 409, code == "outcome_unknown" {
        return "The engine could not confirm whether the command was applied. Check the chat before retrying."
      }
      let base = "The engine rejected the command (HTTP \(status))."
      guard let detail, !detail.isEmpty else { return base }
      return "\(base) \(detail)"
    case .invalidDecision: return "Unknown approval decision."
    case .streamEnded: return "The chat stream ended."
    }
  }

  var errorDescription: String? { message }

  /// A command failure carrying the engine's `code`/`status` and readable detail.
  static func fromCommand(_ failure: HTTPFailure) -> ChatIssue {
    let body = try? JSONDecoder().decode(JSON.self, from: failure.body)
    let code = body?["code"].string ?? body?["status"].string
    var detail = failure.detail ?? body?["error"].string ?? body?["message"].string
    if detail == nil, body == nil, !failure.body.isEmpty {
      detail = String(decoding: failure.body.prefix(300), as: UTF8.self)
        .trimmingCharacters(in: .whitespacesAndNewlines)
    }
    return .command(status: failure.status, code: code, detail: detail)
  }

  /// Readable text for any error surfaced in the chat.
  static func describe(_ error: Error) -> String {
    if let failure = error as? HTTPFailure {
      return failure.detail ?? failure.errorDescription ?? "HTTP \(failure.status)"
    }
    if let issue = error as? LocalizedError, let text = issue.errorDescription, !text.isEmpty {
      return text
    }
    return error.localizedDescription
  }
}
