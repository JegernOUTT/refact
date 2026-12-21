#if os(iOS) || os(macOS)
  import Foundation

  enum VoiceFailure: Error, Equatable {
    case host, secure, chat, attention, invalid, ended, disconnected, timeout, microphone, media, playback
    case engine(String)

    var message: String {
      switch self {
      case .host: return "Voice requires a connection as the engine’s host owner."
      case .secure: return "Connect over HTTPS or localhost to use voice."
      case .chat: return "Voice needs an open, up-to-date regular chat without another call."
      case .attention: return "This chat needs your attention. Return to chat before calling again."
      case .invalid: return "Unexpected voice response. Check the engine version."
      case .ended: return "Voice call ended."
      case .disconnected: return "Voice disconnected. Check your connection."
      case .timeout: return "Voice connection timed out."
      case .microphone: return "No microphone access. Check your input device and microphone permissions."
      case .media: return "Could not establish a WebRTC audio connection."
      case .playback: return "Could not play voice audio. Check your audio output."
      case .engine(let text): return text
      }
    }

    static func describe(_ error: Error) -> String {
      if let issue = error as? VoiceFailure { return issue.message }
      if let http = error as? HTTPFailure {
        switch http.status {
        case 401: return "Sign in to the engine again."
        case 403: return host.message
        case 409: return chat.message
        case 404: return "This engine does not support voice calls."
        default: return "Voice request failed (HTTP \(http.status))."
        }
      }
      return disconnected.message
    }
  }

  struct VoiceTarget: Equatable {
    let chatID: String
    let revision: String
    let engineID: String?

    static func checkAccess(_ api: APIClient) throws {
      guard !ConnectAddress.requiresHTTPConfirmation(api.baseURL) else { throw VoiceFailure.secure }
      guard api.account["caller"]["kind"].string == "owner" else { throw VoiceFailure.host }
      // Mode off can label a remote guest “owner”. Only a single-root project supplies
      // workspace identity; the voice endpoint is authoritative for standalone servers.
      if api.account["mode"].string == "off", api.account["projectId"].string != nil,
        api.account["workspaceSyncAllowed"].bool != true
      { throw VoiceFailure.host }
    }

    init(state: ChatState, account: JSON) throws {
      let thread = state.thread
      guard state.hasSnapshot, !state.awaitingSnapshot, !state.stale, state.connectionError == nil,
        let revision = state.settingsRevision,
        revision.wholeMatch(of: #/[a-f0-9]{32}\.[a-f0-9]{16}/#) != nil,
        thread["id"].string == state.chatID, thread["task_meta"] == .null,
        thread["is_task_chat"].bool != true, thread["parent_id"] == .null,
        thread["link_type"] == .null, thread["buddy_meta"] == .null,
        thread["root_chat_id"] == .null || thread["root_chat_id"].string == state.chatID,
        thread["created_by"] == .null || thread["created_by"] == account["caller"]["account"]["id"]
      else { throw VoiceFailure.chat }
      guard !state.paused, !["paused", "waiting_ide", "waiting_user_input"].contains(state.sessionState),
        state.pythonApprovals.isEmpty, state.details["interruption"] == JSON.null,
        !state.pendingQuestions.contains(where: { $0["status"].string == "pending" })
      else { throw VoiceFailure.attention }
      chatID = state.chatID
      self.revision = revision
      engineID = state.details["engine_instance_id"]?.string
    }

    func subscribe(api: APIClient, sdp: String) throws -> URLRequest {
      try Self.checkAccess(api)
      guard VoiceStream.audioSDP(sdp, limit: 65536) else { throw VoiceFailure.media }
      var request = try api.request(
        "v1/voice/call/subscribe", method: "POST",
        body: .object([
          "chat_id": .string(chatID), "settings_revision": .string(revision), "sdp": .string(sdp),
        ]))
      request.setValue("application/x-ndjson", forHTTPHeaderField: "Accept")
      request.setValue("no-store", forHTTPHeaderField: "Cache-Control")
      request.timeoutInterval = 20
      return request
    }
  }

  struct VoiceRequest: Equatable {
    let session: String
    let id: String
    let text: String

    enum Decision: String { case declined, keepPrivate = "private" }

    func reply(_ decision: Decision) -> JSON {
      .object(["session": .string(session), "id": .string(id), "text": .string(decision.rawValue)])
    }
  }

  struct VoiceStream {
    enum Event: Equatable {
      case answer(String), transcript(String, String), review(VoiceRequest)
    }

    private var line = Data()
    private var session: String?
    private var ids = Set<String>()
    private var partial: [String: String] = [:]

    static func audioSDP(_ text: String, limit: Int) -> Bool {
      guard text.utf8.count <= limit, text.hasPrefix("v=0") else { return false }
      let lines = text.split(whereSeparator: \.isNewline)
      return lines.contains { $0.hasPrefix("m=audio ") } && !lines.contains { $0.hasPrefix("m=video ") }
    }

    mutating func read(_ byte: UInt8) throws -> Event? {
      if byte != 10 {
        guard line.count < 1_048_576 else { throw VoiceFailure.invalid }
        line.append(byte)
        return nil
      }
      defer { line.removeAll(keepingCapacity: true) }
      if line.allSatisfy({ $0 == 13 || $0 == 32 || $0 == 9 }) { return nil }
      guard let value = try? JSONDecoder().decode(JSON.self, from: line) else { throw VoiceFailure.invalid }
      switch value["type"].string {
      case "ping": return nil
      case "closed": throw VoiceFailure.ended
      case "error":
        guard let message = value["message"].string, !message.isEmpty else { throw VoiceFailure.invalid }
        throw VoiceFailure.engine(String(message.unicodeScalars.prefix(240)))
      case "answer":
        guard session == nil, let token = value["session"].string, UUID(uuidString: token) != nil,
          let sdp = value["sdp"].string, Self.audioSDP(sdp, limit: 131072)
        else { throw VoiceFailure.invalid }
        session = token
        return .answer(sdp)
      case "transcript":
        guard session != nil, let role = value["role"].string, ["user", "assistant"].contains(role),
          let text = value["text"].string, text.utf8.count <= 65536, let done = value["done"].bool
        else { throw VoiceFailure.invalid }
        let caption = String((done ? text : (partial[role] ?? "") + text).unicodeScalars.suffix(400))
        partial[role] = done ? nil : caption
        return .transcript(role, caption)
      case "task":
        guard let session, let id = value["id"].string, UUID(uuidString: id) != nil,
          let text = value["text"].string, !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
          text.unicodeScalars.count <= 4000, ids.count < 512, ids.insert(id).inserted
        else { throw VoiceFailure.invalid }
        return .review(VoiceRequest(session: session, id: id, text: text))
      default: throw VoiceFailure.invalid
      }
    }

    static func run(
      api: APIClient, request: URLRequest, receive: @MainActor (Event) async throws -> Void
    ) async throws {
      try Task.checkCancellation()
      let (bytes, raw) = try await api.session.bytes(for: request)
      defer { bytes.task.cancel() }
      guard let http = raw as? HTTPURLResponse else { throw VoiceFailure.invalid }
      guard http.statusCode == 200 else { throw HTTPFailure(status: http.statusCode) }
      guard http.mimeType == "application/x-ndjson" else { throw VoiceFailure.invalid }
      try await withTaskCancellationHandler {
        var stream = VoiceStream()
        for try await byte in bytes {
          if let event = try stream.read(byte) {
            try Task.checkCancellation()
            try await receive(event)
          }
        }
        throw VoiceFailure.disconnected
      } onCancel: {
        bytes.task.cancel()
      }
    }
  }
#endif
