import Foundation
import Observation

struct CollaborationService: Sendable {
  let api: APIClient
  let chatID: String

  static func actorID(_ account: JSON) -> String? {
    switch account["mode"].string {
    case "off" where account["caller"]["kind"].string == "owner": return "local-owner"
    case "on": return BusAccount(whoami: account)?.id
    default: return nil
    }
  }

  func request(_ command: JSON?) async throws -> CollaborationSnapshot {
    guard let actor = Self.actorID(api.account) else { throw ClientIssue.identity }
    let data = try await api.response(
      "v1/chats/\(APIClient.segment(chatID))/collaboration",
      method: command == nil ? "GET" : "POST", body: command
    ).0
    return try CollaborationSnapshot(data: data, chatID: chatID, actorID: actor)
  }
}

@MainActor @Observable final class CollaborationModel {
  typealias Request = @MainActor (JSON?) async throws -> CollaborationSnapshot

  struct Draft {
    let text: String
    let source: String
    let revision: String?
    var needsReview = false
    let requestID = UUID().uuidString
  }

  private(set) var retryID = UUID()
  private(set) var snapshot: CollaborationSnapshot?
  private(set) var readError: String?
  private(set) var liveError: String?
  private(set) var sending = false
  private(set) var revoked = false
  private(set) var drafts: [DiscussionTarget: Draft] = [:]
  private var request: Request?
  private var generation = 0
  private var epoch = 0
  private var reading: Task<Void, Never>?
  private var pending = false

  var ready: Bool { snapshot != nil && !revoked && request != nil }

  func retry() { retryID = UUID() }

  func activate(_ request: @escaping Request) {
    stop()
    self.request = request
    revoked = false
    readError = nil
    liveError = nil
  }

  func stop() {
    generation += 1
    request = nil
    snapshot = nil
    sending = false
    reading?.cancel()
    reading = nil
    pending = false
  }

  private func revoke(_ message: String) {
    stop()
    revoked = true
    drafts.removeAll()
    readError = message
  }

  func watch(_ events: AsyncThrowingStream<BusEvent, Error>) async {
    let token = generation
    do {
      for try await event in events {
        guard token == generation, !Task.isCancelled else { return }
        switch event.type {
        case "snapshot", "delta":
          liveError = nil
          // Presence alone never changes a message, reaction or thread.
          if event.type == "delta", let revision = event.payload["revision"].txSafeInt,
            revision >= 0, let snapshot, UInt64(revision) <= snapshot.revision, readError == nil
          { continue }
          refresh()
        case "reset", "refreshing":
          epoch += 1
          snapshot = nil
          reading?.cancel()
          reading = nil
          pending = false
        case "unavailable":
          let message = event.payload["message"].txNonBlank ?? "Live updates unavailable."
          if [401, 403, 404].contains(event.payload["status"].int ?? 0) {
            revoke(message)
            return
          }
          liveError = message
          refresh()
        default: break
        }
      }
    } catch {
      guard token == generation, !Task.isCancelled else { return }
      if error is BusDenied || (error as? BusFailure)?.isAccessLost == true {
        revoke(error.localizedDescription)
      } else {
        liveError = error.localizedDescription
        refresh()
      }
    }
  }

  // One active read and at most one follow-up if more signals arrived during that read.
  func refresh() {
    guard request != nil else { return }
    guard reading == nil else {
      pending = true
      return
    }
    let token = generation
    reading = Task { [weak self] in
      guard let self else { return }
      repeat {
        if self.snapshot != nil {
          do { try await Task.sleep(for: .milliseconds(250)) } catch { return }
        }
        guard !Task.isCancelled, token == self.generation else { return }
        self.pending = false
        await self.read()
        guard !Task.isCancelled, token == self.generation else { return }
      } while self.pending
      self.reading = nil
    }
  }

  func read() async {
    guard let request else { return }
    let token = generation
    let issued = epoch
    do {
      let value = try await request(nil)
      guard token == generation, issued == epoch, !Task.isCancelled else { return }
      accept(value)
    } catch {
      guard token == generation, issued == epoch, !Task.isCancelled else { return }
      readError = describe(error)
    }
  }

  private func accept(_ value: CollaborationSnapshot) {
    guard value.revision >= (snapshot?.revision ?? 0) else { return }
    if snapshot != value { snapshot = value }
    readError = nil
  }

  private func describe(_ error: Error) -> String {
    if let failure = error as? HTTPFailure {
      let message = (try? JSONDecoder().decode(JSON.self, from: failure.body))?["error"].txNonBlank
        ?? failure.localizedDescription
      if [401, 403, 404].contains(failure.status) { revoke(message) }
      return message
    }
    if case ClientIssue.identity = error { revoke(error.localizedDescription) }
    return error.localizedDescription
  }

  func edit(_ text: String, at target: DiscussionTarget, source: String = "", revision: String? = nil) {
    let original = drafts[target]
    guard !revoked, original?.text != text else { return }
    drafts[target] = text.isEmpty ? nil : Draft(text: text, source: original?.source ?? source,
      revision: original == nil ? revision : original?.revision, needsReview: original?.needsReview ?? false)
  }

  func review(_ target: DiscussionTarget, source: String, revision: String?) {
    guard let draft = drafts[target], ready, !sending else { return }
    drafts[target] = Draft(text: draft.text, source: source, revision: revision)
  }

  func reply(to target: DiscussionTarget, revision: String?, source: String = "") async throws {
    guard let draft = drafts[target], let text = JSON.string(draft.text).txNonBlank,
      text.utf8.count <= CollaborationCommand.replyLimit
    else { throw ChatIssue.emptyMessage }
    guard !draft.needsReview, source == draft.source else { throw ChatIssue.changed }
    try await send(.reply(target, text: text, revision: draft.revision ?? revision), requestID: draft.requestID)
    if drafts[target]?.requestID == draft.requestID { drafts[target] = nil }
  }

  func send(_ command: CollaborationCommand, requestID: String = UUID().uuidString) async throws {
    guard ready, !sending, let request else { throw ChatIssue.changed }
    let token = generation
    let issued = epoch
    sending = true
    defer { if token == generation { sending = false } }
    do {
      let value = try await request(command.json(requestID: requestID))
      guard token == generation, issued == epoch else { throw CancellationError() }
      accept(value)
    } catch {
      guard token == generation, issued == epoch else { throw CancellationError() }
      if let failure = error as? HTTPFailure {
        if failure.status == 404 {
          refresh()
          throw BusFailure(message: "That message or thread is no longer available.")
        }
        if failure.status == 409, case .reply(let target, _, _) = command,
          drafts[target]?.requestID == requestID {
          drafts[target]?.needsReview = true
        }
      }
      throw BusFailure(message: describe(error))
    }
  }
}
