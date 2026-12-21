import Foundation

/// A server address the user typed or pasted, reduced to what `APIClient` accepts.
///
/// `baseURL` is always the output of `APIClient.validatedURL`: a server root or a project root
/// (`/p/{id}/`) with no query, fragment or credentials. The web GUI's chat links
/// (`#/chat/{id}` content routes and the `?chat={id}` deep link) are split off into `chatID`.
/// Credentials are never taken from an address: the daemon bootstrap link printed by
/// `refact --background` (`?daemon_token=`) is rejected so tokens only arrive via the secure field.
struct ConnectRequest: Hashable, Sendable {
  let baseURL: URL
  let chatID: String?

  /// The daemon project id when `baseURL` is a project root, `nil` for a server root.
  var projectID: String? {
    let parts = baseURL.pathComponents
    return parts.count == 3 && parts[1] == "p" ? parts[2] : nil
  }
  var isProject: Bool { projectID != nil }
}

enum ConnectIssue: LocalizedError, Equatable {
  case empty
  case malformed
  case credentials
  case path
  case query(String)
  case link
  case chatID
  case tokenInLink
  case conflictingChat

  var errorDescription: String? {
    switch self {
    case .empty: "Enter a server address or paste a chat link."
    case .malformed: "That doesn’t look like a web address."
    case .credentials:
      "Remove the user name and password from the address. Enter an access token below instead."
    case .path: "Use the server address or a project link such as https://host/p/<id>/."
    case .query(let name): "Remove “?\(name)=…” from the address."
    case .link: "Invitation, password-reset and shared links open in a web browser."
    case .chatID: "The chat link contains an invalid chat id."
    case .tokenInLink:
      "Remove the access token from the link and enter it in the Access token field instead."
    case .conflictingChat: "The link names two different chats."
    }
  }
}

enum ConnectAddress {
  static let loopbackHosts: Set<String> = ["localhost", "127.0.0.1", "::1", "[::1]"]
  private static let maxTokenLength = 4096

  static func isLoopbackHost(_ host: String) -> Bool {
    loopbackHosts.contains(host.lowercased())
  }

  static func requiresHTTPConfirmation(_ url: URL) -> Bool {
    url.scheme?.lowercased() == "http" && !isLoopbackHost(url.host ?? "")
  }

  /// Parses a typed or pasted address. Scheme-less input gets `http://` for loopback hosts and
  /// `https://` for everything else; every other rule is enforced, never repaired. Any credential
  /// in the address (user info or `daemon_token`) is an error, never extracted.
  static func parse(_ text: String) throws -> ConnectRequest {
    let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
    guard !trimmed.isEmpty else { throw ConnectIssue.empty }
    guard
      !trimmed.contains("\\"),
      trimmed.unicodeScalars.allSatisfy({
        !CharacterSet.whitespacesAndNewlines.contains($0)
          && !CharacterSet.controlCharacters.contains($0)
      })
    else { throw ConnectIssue.malformed }
    let full: String
    if trimmed.contains("://") {
      full = trimmed
    } else {
      full = (isLoopbackHost(schemelessHost(trimmed)) ? "http://" : "https://") + trimmed
    }
    guard var c = URLComponents(string: full, encodingInvalidCharacters: false),
      let scheme = c.scheme?.lowercased(), scheme == "https" || scheme == "http"
    else { throw ConnectIssue.malformed }
    guard c.percentEncodedUser == nil, c.percentEncodedPassword == nil else {
      throw ConnectIssue.credentials
    }
    guard let host = c.host, !host.isEmpty else { throw ConnectIssue.malformed }
    let path = c.percentEncodedPath
    guard path.isEmpty || path.wholeMatch(of: #/\/(?:p\/[A-Za-z0-9_-]+\/?)?/#) != nil else {
      throw ConnectIssue.path
    }
    var chat = try chatID(fromFragment: c.percentEncodedFragment)
    for (name, value) in try formPairs(c.percentEncodedQuery) {
      switch name {
      case "chat":
        let id = value.trimmingCharacters(in: .whitespaces)
        guard isChatID(id) else { throw ConnectIssue.chatID }
        if let chat, chat != id { throw ConnectIssue.conflictingChat }
        chat = id
      case _ where isCredentialName(name):
        throw ConnectIssue.tokenInLink
      default:
        throw ConnectIssue.query(String(name.prefix(40)))
      }
    }
    c.percentEncodedQuery = nil
    c.percentEncodedFragment = nil
    guard let clean = c.string else { throw ConnectIssue.malformed }
    return ConnectRequest(baseURL: try APIClient.validatedURL(clean), chatID: chat)
  }

  /// The project root for a daemon project row, validated like a typed address.
  static func projectURL(root: URL, projectID: String) throws -> URL {
    guard projectID.wholeMatch(of: #/[A-Za-z0-9_-]+/#) != nil,
      try APIClient.validatedURL(root.absoluteString) == root, root.path == "/"
    else { throw ConnectIssue.path }
    return try APIClient.validatedURL(root.absoluteString + "p/" + projectID + "/")
  }

  /// `host[:port]` for display, with IPv6 literals bracketed.
  static func displayHost(_ url: URL) -> String {
    guard let host = url.host(percentEncoded: false) else { return url.absoluteString }
    let shown = host.contains(":") && !host.hasPrefix("[") ? "[\(host)]" : host
    return url.port.map { "\(shown):\($0)" } ?? shown
  }

  /// Query names that carry a credential, starting with the daemon's own `daemon_token`.
  static func isCredentialName(_ name: String) -> Bool {
    let lower = name.lowercased()
    return ["token", "password", "passwd", "secret", "auth", "key", "session", "cookie"].contains {
      lower.contains($0)
    }
  }

  /// Web `validId` from `contentRoutes.ts`.
  static func isChatID(_ id: String) -> Bool {
    id.wholeMatch(of: #/[A-Za-z0-9_-]{1,128}/#) != nil
  }

  /// A bearer the daemon can match: no whitespace or control characters (APIClient rejects them).
  static func isToken(_ token: String) -> Bool {
    !token.isEmpty && token.count <= maxTokenLength
      && token.unicodeScalars.allSatisfy {
        $0.isASCII && !CharacterSet.whitespacesAndNewlines.contains($0)
          && !CharacterSet.controlCharacters.contains($0)
      }
  }

  /// Interprets a web hash route. Chat routes yield their id; sign-in, invitation, reset and share
  /// routes follow `authRoute.ts`/`isReservedContentHash`; other in-app routes carry no server
  /// state and are dropped.
  static func chatID(fromFragment raw: String?) throws -> String? {
    guard let raw, raw.hasPrefix("/") else { return nil }
    let route = raw.dropFirst()
    let name = String(route.prefix(while: { $0.isASCII && ($0.isLetter || $0.isNumber || $0 == "_" || $0 == "-") }))
    if name == "invite" || name == "reset" || name.lowercased() == "share" {
      throw ConnectIssue.link
    }
    let parts = route.split(separator: "/", omittingEmptySubsequences: false)
    guard parts.first == "chat" else { return nil }
    guard parts.count == 2, let id = String(parts[1]).removingPercentEncoding, isChatID(id) else {
      throw ConnectIssue.chatID
    }
    return id
  }

  /// `application/x-www-form-urlencoded` pairs, the encoding browsers use for `?chat=`.
  static func formPairs(_ query: String?) throws -> [(String, String)] {
    guard let query, !query.isEmpty else { return [] }
    return try query.split(separator: "&").map { pair in
      let parts = pair.split(separator: "=", maxSplits: 1, omittingEmptySubsequences: false)
      func decode(_ part: Substring) throws -> String {
        guard let value = part.replacingOccurrences(of: "+", with: " ").removingPercentEncoding
        else { throw ConnectIssue.malformed }
        return value
      }
      return (try decode(parts[0]), parts.count > 1 ? try decode(parts[1]) : "")
    }
  }

  private static func schemelessHost(_ text: String) -> String {
    let end = text.firstIndex(where: { "/?#".contains($0) }) ?? text.endIndex
    var authority = text[..<end]
    if let at = authority.lastIndex(of: "@") { authority = authority[authority.index(after: at)...] }
    if authority.hasPrefix("["), let close = authority.firstIndex(of: "]") {
      return String(authority[...close])
    }
    return String(authority.prefix(while: { $0 != ":" }))
  }
}
