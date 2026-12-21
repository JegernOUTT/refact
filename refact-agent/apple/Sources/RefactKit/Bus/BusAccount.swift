import Foundation

/// The verified caller that scopes bus topics (`account.ts`). `nil` means a legacy
/// single-user engine where every topic may be requested.
struct BusAccount: Equatable, Sendable {
  let id: String
  let role: String

  init(id: String, role: String) {
    self.id = id
    self.role = role
  }

  /// Reads `caller.account` from a verified `v1/auth/whoami` response.
  init?(whoami: JSON) {
    let account = whoami["caller"]["account"]
    guard let id = account["id"].string, !id.isEmpty, let role = account["role"].string,
      role == "admin" || role == "user"
    else { return nil }
    self.init(id: id, role: role)
  }

  /// Mirrors refact-runtime-api `topic_access`: members get an allowlist, admins everything
  /// except host-only topics.
  func canSubscribe(_ topic: String) -> Bool {
    role == "admin" ? !BusTopics.host.contains(topic) : BusTopics.member.contains(topic)
  }

  /// Members only ever see their own account-scoped projections.
  var ownResourceID: String? { role == "user" ? id : nil }
}
