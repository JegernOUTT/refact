import Foundation
import Testing

@testable import RefactKit

@Suite struct CollaborationTests {
  private static let data = Data(#"""
    {
      "chat_id":"chat", "revision":8, "me":{"id":"me","name":"Me","kind":"user"},
      "threads":[
        {"id":"anchored","message_id":"m","following":false,"unread":0,"replies":[],
         "anchor":{"kind":"code","resource":"demo.swift","revision":"a1","selection":"3:4"}},
        {"id":"plain","message_id":"m","following":true,"unread":1,"anchor":null,
         "replies":[{"id":"r","author":{"id":"bot","name":"Bot","kind":"agent"},
                     "created_at_ms":123456,"body":"Reply"}]}
      ],
      "reactions":[
        {"message_id":"m","emoji":"👍","actor":{"id":"other","name":"Sam","kind":"user"}},
        {"message_id":"m","emoji":"❤️","actor":{"id":"other","name":"Sam","kind":"user"}},
        {"message_id":"m","emoji":"👍","actor":{"id":"me","name":"Me","kind":"user"}},
        {"message_id":"m","emoji":"👍","actor":{"id":"me","name":"Me","kind":"user"}},
        {"message_id":"r","emoji":"❤️","actor":{"id":"me","name":"Me","kind":"user"}}
      ]
    }
    """#.utf8)

  private func snapshot() throws -> CollaborationSnapshot {
    try CollaborationSnapshot(data: Self.data, chatID: "chat", actorID: "me")
  }

  @Test func verifiedCallerIdentifiesLocalAndAccountOwners() {
    var whoami = JSON.object([
      "mode": .string("off"), "caller": .object(["kind": .string("owner")]),
    ])
    #expect(CollaborationService.actorID(whoami) == "local-owner")
    whoami["mode"] = .string("on")
    #expect(CollaborationService.actorID(whoami) == nil)
    whoami["caller"]["account"] = .object(["id": .string("host"), "role": .string("admin")])
    #expect(CollaborationService.actorID(whoami) == "host")
    whoami["caller"]["kind"] = .string("account")
    whoami["caller"]["account"] = .object(["id": .string("member"), "role": .string("user")])
    #expect(CollaborationService.actorID(whoami) == "member")
    #expect(CollaborationService.actorID(.null) == nil)
  }

  @MainActor @Test func resetFencesBothPendingReadsAndWrites() async throws {
    let value = try snapshot()
    let model = CollaborationModel()
    model.activate { body in
      if body != nil || model.ready {
        let (stream, events) = AsyncThrowingStream<BusEvent, Error>.makeStream()
        events.yield(BusEvent(type: "reset", payload: .null))
        events.finish()
        await model.watch(stream)
      }
      return value
    }
    await model.read()
    #expect(model.ready)
    await model.read()
    #expect(model.snapshot == nil)
    await model.read()
    await #expect(throws: CancellationError.self) { try await model.send(.markRead("plain")) }
    #expect(model.snapshot == nil && !model.sending)
    model.stop()
  }

  @Test func plainAndAnchoredThreadsStaySeparate() throws {
    let value = try snapshot()
    let plain = try #require(value.thread(DiscussionTarget(messageID: "m")))
    #expect(plain.id == "plain")
    #expect(plain.following && plain.unread == 1)
    #expect(plain.replies.first?.createdAtMs == 123456)
    #expect(value.threads["m"]?.map(\.id) == ["plain", "anchored"])
    let target = try #require(value.threads["m"]?.last?.target)
    #expect(value.thread(target)?.id == "anchored")
    let body = CollaborationCommand.reply(target, text: "  OK\n", revision: "rev").json(requestID: "req")
    #expect(body["anchor"]["selection"] == .string("3:4"))
    #expect(body["message_id"] == .string("m"))
    #expect(body["body"] == .string("OK"))
    #expect(body["history_revision"] == .string("rev"))
    #expect(body["request_id"] == .string("req"))
    #expect(body.object["author"] == nil)
    let reply = CollaborationCommand.reply(plain.target, text: "ok", revision: nil).json(requestID: "req2")
    #expect(reply.object["anchor"] == nil && reply.object["history_revision"] == nil)
  }

  @Test func reactionsArePerTargetAndCountDistinctActorsInOrder() throws {
    let value = try snapshot()
    let reactions = try #require(value.reactions["m"])
    #expect(reactions.map(\.emoji) == ["👍", "❤️"])
    #expect(reactions.map(\.mine) == [true, false])
    #expect(reactions.first?.names == ["Sam", "Me"])
    #expect(value.reactions["r"]?.first?.mine == true)
    let remove = CollaborationCommand.react("r", emoji: "❤️", add: false).json(requestID: "1")
    #expect(remove == .object([
      "type": .string("react"), "message_id": .string("r"), "request_id": .string("1"),
      "emoji": .string("❤️"), "add": .bool(false),
    ]))
    #expect(CollaborationCommand.follow("t", following: true).json(requestID: "2")["following"] == .bool(true))
    let seen = CollaborationCommand.markRead("t").json(requestID: "3")
    #expect(seen["type"] == .string("seen"))
    #expect(seen["thread_id"] == .string("t") && seen["all"] == .bool(true))
    #expect(seen.object["through_reply_id"] == nil)
  }

  @Test func rejectMismatchedChatAccountOrMalformedSnapshot() {
    #expect(throws: ClientIssue.identity) {
      try CollaborationSnapshot(data: Self.data, chatID: "wrong", actorID: "me")
    }
    #expect(throws: ClientIssue.identity) {
      try CollaborationSnapshot(data: Self.data, chatID: "chat", actorID: "wrong")
    }
    #expect(throws: DecodingError.self) {
      try CollaborationSnapshot(data: Data("{}".utf8), chatID: "chat", actorID: "me")
    }
  }

  @MainActor @Test func changedSourceRequiresExplicitReview() async throws {
    let model = CollaborationModel()
    let value = try snapshot()
    var posts: [JSON] = []
    model.activate { body in
      if let body { posts.append(body) }
      return value
    }
    await model.read()
    let target = DiscussionTarget(messageID: "m")
    model.edit("draft", at: target, source: "old", revision: "a")
    model.edit("draft!", at: target, source: "new", revision: "b")
    await #expect(throws: ChatIssue.changed) { try await model.reply(to: target, revision: "b", source: "new") }
    #expect(posts.isEmpty && model.drafts[target]?.revision == "a")
    model.review(target, source: "new", revision: "b")
    try await model.reply(to: target, revision: "c", source: "new")
    #expect(posts.count == 1 && posts.first?["history_revision"].string == "b")
  }

  @MainActor @Test func missingReactionDoesNotEraseDrafts() async throws {
    let model = CollaborationModel()
    let value = try snapshot()
    model.activate { body in
      if body != nil { throw HTTPFailure(status: 404) }
      return value
    }
    await model.read()
    let target = DiscussionTarget(messageID: "m")
    model.edit("unsent", at: target)
    await #expect(throws: BusFailure.self) { try await model.send(.react("gone", emoji: "👍", add: true)) }
    #expect(!model.revoked && model.drafts[target]?.text == "unsent")
    model.stop()
  }

  @MainActor @Test func retryReusesRequestIDAndKeepsOtherDrafts() async throws {
    let value = try snapshot()
    let model = CollaborationModel()
    var posts: [JSON] = []
    model.activate { body in
      if let body {
        posts.append(body)
        if posts.count == 1 { throw HTTPFailure(status: 503, body: Data(#"{"error":"Busy"}"#.utf8)) }
      }
      return value
    }
    await model.read()
    let source = DiscussionTarget(messageID: "m")
    let other = DiscussionTarget(messageID: "other")
    model.edit("keep", at: other)
    model.edit("  ", at: source)
    await #expect(throws: ChatIssue.emptyMessage) { try await model.reply(to: source, revision: nil) }
    #expect(posts.isEmpty)
    model.edit("answer", at: source)
    await #expect(throws: BusFailure(message: "Busy")) { try await model.reply(to: source, revision: "h") }
    #expect(model.drafts[source]?.text == "answer")
    try await model.reply(to: source, revision: "h")
    #expect(posts.count == 2)
    #expect(posts.first == posts.last)
    #expect(model.drafts[source] == nil)
    #expect(model.drafts[other]?.text == "keep")
  }

  @MainActor @Test func revocationClearsStateAndFencesInFlightRead() async throws {
    let value = try snapshot()
    let model = CollaborationModel()
    var reads = 0
    model.activate { body in
      if body != nil { throw HTTPFailure(status: 403) }
      reads += 1
      if reads == 2 {
        await #expect(throws: BusFailure.self) { try await model.send(.markRead("plain")) }
      }
      return value
    }
    await model.read()
    model.edit("draft", at: DiscussionTarget(messageID: "m"))
    await model.read()
    #expect(model.revoked)
    #expect(!model.ready && !model.sending)
    #expect(model.snapshot == nil && model.drafts.isEmpty)
    await model.read()
    #expect(reads == 2)
    await #expect(throws: ChatIssue.changed) { try await model.send(.markRead("plain")) }
    model.stop()
  }

  @MainActor @Test func lateOlderReadCannotRollBackSuccessfulCommand() async throws {
    let latest = try snapshot()
    let older = try CollaborationSnapshot(
      data: Data(String(decoding: Self.data, as: UTF8.self).replacingOccurrences(
        of: "\"revision\":8", with: "\"revision\":7").utf8), chatID: "chat", actorID: "me")
    let model = CollaborationModel()
    model.activate { body in
      if body != nil { return latest }
      if model.ready { try await model.send(.follow("plain", following: false)) }
      return older
    }
    await model.read()
    #expect(model.snapshot?.revision == 7)
    await model.read()
    #expect(model.snapshot?.revision == 8)
    model.stop()
  }
}
