import Foundation

struct DiscussionTarget: Hashable, Identifiable {
  struct Anchor: Decodable, Hashable {
    let kind, resource, revision, selection: String

    var json: JSON {
      .object([
        "kind": .string(kind), "resource": .string(resource), "revision": .string(revision),
        "selection": .string(selection),
      ])
    }
  }

  let messageID: String
  var anchor: Anchor?
  var id: Self { self }
}

struct CollaborationSnapshot: Equatable {
  struct Actor: Decodable, Equatable {
    let id, name, kind: String
  }

  struct Reply: Decodable, Identifiable, Equatable {
    let id, body: String
    let author: Actor
    let createdAtMs: UInt64
  }

  struct Thread: Decodable, Identifiable, Equatable {
    let id, messageId: String
    let anchor: DiscussionTarget.Anchor?
    let following: Bool
    let unread: UInt
    let replies: [Reply]
    var target: DiscussionTarget { DiscussionTarget(messageID: messageId, anchor: anchor) }
  }

  struct Reaction: Identifiable, Equatable {
    let emoji: String
    var names: [String] = []
    var mine = false
    var id: String { emoji }
  }

  private struct Wire: Decodable {
    struct Membership: Decodable {
      let messageId, emoji: String
      let actor: Actor
    }
    let chatId: String
    let revision: UInt64
    let me: Actor
    let threads: [Thread]
    let reactions: [Membership]
  }

  let revision: UInt64
  let threads: [String: [Thread]]
  let reactions: [String: [Reaction]]

  init(data: Data, chatID: String, actorID: String) throws {
    let decoder = JSONDecoder()
    decoder.keyDecodingStrategy = .convertFromSnakeCase
    let wire = try decoder.decode(Wire.self, from: data)
    guard !chatID.isEmpty, wire.chatId == chatID, !actorID.isEmpty, wire.me.id == actorID,
      wire.me.kind == "user"
    else { throw ClientIssue.identity }
    revision = wire.revision
    var targets = Set<DiscussionTarget>()
    var ids = Set<String>()
    for thread in wire.threads {
      guard !thread.id.isEmpty, !thread.messageId.isEmpty, ids.insert(thread.id).inserted,
        targets.insert(thread.target).inserted,
        thread.replies.allSatisfy({ !$0.id.isEmpty && !$0.author.id.isEmpty && ids.insert($0.id).inserted })
      else { throw ClientIssue.payload }
    }
    threads = Dictionary(grouping: wire.threads, by: \.messageId).mapValues { group in
      group.filter { $0.anchor == nil } + group.filter { $0.anchor != nil }
    }
    var groups: [String: [Reaction]] = [:]
    var seen = Set<[String]>()
    for member in wire.reactions {
      let key = member.messageId
      let actor = member.actor
      let emoji = member.emoji
      guard !key.isEmpty, !actor.id.isEmpty, !emoji.isEmpty else { throw ClientIssue.payload }
      guard seen.insert([key, emoji, actor.id]).inserted else { continue }
      let index = groups[key]?.firstIndex { $0.emoji == emoji }
      if index == nil { groups[key, default: []].append(Reaction(emoji: emoji)) }
      let i = index ?? (groups[key, default: []].count - 1)
      groups[key, default: []][i].names.append(actor.name.isEmpty ? actor.id : actor.name)
      if actor.id == actorID { groups[key, default: []][i].mine = true }
    }
    reactions = groups
  }

  func thread(_ target: DiscussionTarget) -> Thread? {
    threads[target.messageID]?.first { $0.anchor == target.anchor }
  }
}

enum CollaborationCommand: Equatable {
  case reply(DiscussionTarget, text: String, revision: String?)
  case react(String, emoji: String, add: Bool)
  case follow(String, following: Bool)
  case markRead(String)

  static let replyLimit = 64 * 1024
  static let emoji = [
    "👍", "❤️", "👀", "✅", "🎉", "🚀", "🤔", "👎", "⚠️", "😂", "🙏", "💡", "❓", "🧪", "🔍", "📌", "🛑", "😄", "❌",
  ]

  func json(requestID: String) -> JSON {
    var fields: [String: JSON] = ["request_id": .string(requestID)]
    switch self {
    case .reply(let target, let text, let revision):
      fields["type"] = .string("reply")
      fields["message_id"] = .string(target.messageID)
      fields["body"] = .string(text.trimmingCharacters(in: .whitespacesAndNewlines))
      fields["anchor"] = target.anchor?.json
      if let revision, !revision.isEmpty { fields["history_revision"] = .string(revision) }
    case .react(let id, let emoji, let add):
      fields["type"] = .string("react")
      fields["message_id"] = .string(id)
      fields["emoji"] = .string(emoji)
      fields["add"] = .bool(add)
    case .follow(let id, let following):
      fields["type"] = .string("follow")
      fields["thread_id"] = .string(id)
      fields["following"] = .bool(following)
    case .markRead(let id):
      fields["type"] = .string("seen")
      fields["thread_id"] = .string(id)
      fields["all"] = .bool(true)
    }
    return .object(fields)
  }
}
