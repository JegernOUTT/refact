import Foundation

struct HTTPFailure: LocalizedError {
  let status: Int
  let body: Data
  init(status: Int, body: Data = Data()) {
    self.status = status
    self.body = body
  }
  var detail: String? { (try? JSONDecoder().decode(JSON.self, from: body))?["detail"].string }
  var errorDescription: String? {
    "Server returned HTTP \(status) · \(HTTPURLResponse.localizedString(forStatusCode: status))"
  }
}

enum ClientIssue: String, LocalizedError {
  case address = "Use an HTTP or HTTPS server or project URL."
  case path = "Invalid project request."
  case identity = "The server did not confirm your identity for this project."
  case login = "Sign in to continue."
  case ownerLogin = "This server requires its owner password."
  case denied = "This account cannot open this project. Ask the owner for access."
  case payload = "Invalid response from Refact."
  case large = "Response exceeds the download limit."
  var errorDescription: String? { rawValue }
}

private final class SameServer: NSObject, URLSessionTaskDelegate {
  func urlSession(
    _ session: URLSession, task: URLSessionTask,
    willPerformHTTPRedirection response: HTTPURLResponse, newRequest request: URLRequest,
    completionHandler: @escaping @Sendable (URLRequest?) -> Void
  ) {
    completionHandler(nil)
  }
}

private final class RequestGate: @unchecked Sendable {
  let session: URLSession
  private let lock = NSLock()
  private var held = false
  private var closed = false

  init(_ session: URLSession) { self.session = session }

  func hold(_ value: Bool) { lock.withLock { held = value } }
  func permits(verification: Bool) -> Bool { lock.withLock { !closed && (!held || verification) } }

  func close() {
    lock.withLock { closed = true }
    session.getAllTasks { tasks in tasks.forEach { $0.cancel() } }
  }

  deinit {
    if closed { session.invalidateAndCancel() }
  }
}

struct APIClient: Sendable {
  private let gate: RequestGate
  var session: URLSession { gate.session }
  func holdRequests(_ value: Bool) { gate.hold(value) }
  func close() { gate.close() }

  private(set) var baseURL: URL
  private(set) var account: JSON
  private var token: String?
  private var basic: String?
  var projectID: String { baseURL.pathComponents.count == 3 ? baseURL.lastPathComponent : "" }
  var workspaceCaller: String? {
    guard account["workspaceSyncAllowed"].bool == true else { return nil }
    if account["mode"].string == "off" { return "off:owner" }
    let caller = account["caller"]
    guard let id = caller["account"]["id"].string, let role = caller["account"]["role"].string,
      !id.contains(where: { $0.isNewline })
    else { return nil }
    return "on:\(caller["kind"].string == "owner" ? "owner":role):\(id)"
  }
  var isMember: Bool { account["caller"]["account"]["role"].string == "user" }

  init(baseURL: URL, token: String? = nil, account: JSON = .null, session: URLSession? = nil) {
    self.baseURL = baseURL
    self.token = token
    self.account = account
    let config = URLSessionConfiguration.ephemeral
    config.tlsMinimumSupportedProtocolVersion = .TLSv12
    config.urlCache = nil
    config.urlCredentialStorage = nil
    config.requestCachePolicy = .reloadIgnoringLocalCacheData
    config.timeoutIntervalForRequest = 45
    config.httpMaximumConnectionsPerHost = 8
    gate = RequestGate(session ?? URLSession(configuration: config, delegate: SameServer(), delegateQueue: nil))
  }

  static func validatedURL(_ text: String) throws -> URL {
    guard !text.contains("\\"),
      var c = URLComponents(string: text, encodingInvalidCharacters: false),
      let scheme = c.scheme?.lowercased(), let host = c.host?.lowercased(), !host.isEmpty,
      c.user == nil, c.password == nil, c.fragment == nil, c.query == nil,
      (1...65535).contains(c.port ?? 443),
      scheme == "https" || scheme == "http",
      c.percentEncodedHost?.contains("%") == false,
      c.percentEncodedPath.isEmpty
        || c.percentEncodedPath.wholeMatch(of: #/\/(?:p\/[A-Za-z0-9_-]+\/?)?/#) != nil
    else { throw ClientIssue.address }
    if !c.path.hasSuffix("/") { c.path += "/" }
    guard let url = c.url else { throw ClientIssue.address }
    return url
  }

  static func segment(_ s: String) -> String {
    s.addingPercentEncoding(
      withAllowedCharacters: CharacterSet(
        charactersIn: "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-._~")) ?? ""
  }

  func request(
    _ path: String, method: String = "GET", query: [String: String] = [:], body: JSON? = nil
  ) throws -> URLRequest {
    guard gate.permits(verification: path == "v1/auth/whoami" && method == "GET") else {
      throw ClientIssue.identity
    }
    guard try Self.validatedURL(baseURL.absoluteString) == baseURL,
      path.hasPrefix("v1/") || (projectID.isEmpty && path.hasPrefix("daemon/v1/")),
      !path.contains(where: { "?#\\".contains($0) }),
      path.components(separatedBy: "/").allSatisfy({ part in
        guard let s = part.removingPercentEncoding else { return false }
        return !s.isEmpty && s != "." && s != ".." && !s.contains("\\") && !s.contains("/")
          && !s.contains("\0")
      }), var c = URLComponents(url: baseURL, resolvingAgainstBaseURL: false)
    else { throw ClientIssue.path }
    let origin = String(baseURL.absoluteString.dropLast(c.percentEncodedPath.count))
    guard
      let full = URLComponents(
        string: baseURL.absoluteString + path, encodingInvalidCharacters: false)
    else { throw ClientIssue.path }
    c.percentEncodedPath = full.percentEncodedPath
    if !query.isEmpty {
      c.queryItems = query.keys.sorted().map { URLQueryItem(name: $0, value: query[$0]) }
      c.percentEncodedQuery = c.percentEncodedQuery?.replacingOccurrences(of: "+", with: "%2B")
    }
    guard let url = c.url else { throw ClientIssue.path }
    var req = URLRequest(url: url)
    req.httpMethod = method
    req.setValue("application/json", forHTTPHeaderField: "Accept")
    if method != "GET" && method != "HEAD" { req.setValue(origin, forHTTPHeaderField: "Origin") }
    if let basic {
      req.setValue("Basic " + basic, forHTTPHeaderField: "Authorization")
    } else if let token, !token.isEmpty {
      guard !token.contains(where: { $0.isWhitespace || $0.isNewline }) else {
        throw ClientIssue.identity
      }
      req.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
    }
    if path == "v1/workspaces" || path.hasPrefix("v1/workspaces/") {
      guard path.wholeMatch(of: #/v1\/workspaces(?:\/[A-Za-z0-9_-]{1,128})?/#) != nil else {
        throw ClientIssue.path
      }
      guard let caller = workspaceCaller else { throw ClientIssue.identity }
      req.setValue(caller, forHTTPHeaderField: "x-refact-workspace-caller")
    }
    if let body {
      req.setValue("application/json", forHTTPHeaderField: "Content-Type")
      req.httpBody = try JSONEncoder().encode(body)
    }
    return req
  }

  func response(
    _ path: String, method: String = "GET", query: [String: String] = [:], body: JSON? = nil,
    responseLimit: Int = 64 * 1024 * 1024
  ) async throws -> (Data, HTTPURLResponse) {
    let req = try request(path, method: method, query: query, body: body)
    let (bytes, raw) = try await session.bytes(for: req)
    guard let http = raw as? HTTPURLResponse else { throw ClientIssue.payload }
    defer { bytes.task.cancel() }
    if path == "v1/auth/whoami", http.statusCode == 401,
      http.value(forHTTPHeaderField: "WWW-Authenticate")?.lowercased().hasPrefix("basic ") == true {
      throw ClientIssue.ownerLogin
    }
    guard (200..<300).contains(http.statusCode) else {
      var errorBody = Data()
      for try await byte in bytes.prefix(16384) { errorBody.append(byte) }
      throw HTTPFailure(status: http.statusCode, body: errorBody)
    }
    let limit = min(responseLimit, 64 * 1024 * 1024)
    guard http.expectedContentLength <= limit else { throw ClientIssue.large }
    var buffer = Data(capacity: max(0, Int(http.expectedContentLength)))
    for try await byte in bytes {
      guard buffer.count < limit else { throw ClientIssue.large }
      buffer.append(byte)
    }
    try Task.checkCancellation()
    return (buffer, http)
  }

  func data(_ path: String, query: [String: String] = [:]) async throws -> Data {
    try await response(path, query: query).0
  }

  func json(
    _ path: String, method: String = "GET", query: [String: String] = [:], body: JSON? = nil
  ) async throws -> JSON {
    try await json(path, method: method, query: query, body: body, responseLimit: 64 * 1024 * 1024)
  }

  func json(
    _ path: String, method: String = "GET", query: [String: String] = [:], body: JSON? = nil,
    responseLimit: Int
  ) async throws -> JSON {
    let data = try await response(path, method: method, query: query, body: body, responseLimit: responseLimit).0
    return data.isEmpty ? .null : try JSONDecoder().decode(JSON.self, from: data)
  }

  func verified() async throws -> APIClient {
    let value = try await json("v1/auth/whoami")
    try validateIdentity(value)
    var verified = self
    verified.account = value
    return verified
  }

  func project(_ id: String) throws -> APIClient {
    let url = try ConnectAddress.projectURL(root: baseURL, projectID: id)
    var client = self
    client.baseURL = url
    client.account = .null
    return client
  }

  func isDaemonRoot() async throws -> Bool {
    guard projectID.isEmpty else { return false }
    if let project = account["projectId"].string, !project.isEmpty { return false }
    do {
      let root = try await json("daemon/v1/auth/whoami")
      try validateIdentity(root)
      guard root["caller"] == account["caller"], root["mode"] == account["mode"] else {
        throw ClientIssue.identity
      }
      return true
    } catch let failure as HTTPFailure where failure.status == 404 {
      return false
    }
  }

  func ownerSignIn(username: String, password: String) async throws -> APIClient {
    guard !username.isEmpty, !username.contains(":"), !password.isEmpty,
      !(username + password).unicodeScalars.contains(where: CharacterSet.controlCharacters.contains)
    else { throw ClientIssue.ownerLogin }
    var owner = self
    owner.token = nil
    owner.account = .null
    owner.basic = Data("\(username):\(password)".utf8).base64EncodedString()
    let verified = try await owner.verified()
    guard verified.account["caller"]["kind"].string == "owner" else { throw ClientIssue.ownerLogin }
    return verified
  }

  func validateIdentity(_ value: JSON) throws {
    if let project = value["projectId"].string, !projectID.isEmpty, project != projectID {
      throw ClientIssue.identity
    }
    let caller = value["caller"]
    let user = caller["account"]
    let kind = caller["kind"].string
    if value["mode"].string == "off", kind == "owner", caller.object["account"] == .null { return }
    guard value["mode"].string == "on" else { throw ClientIssue.identity }
    if kind == "unauthenticated" { throw ClientIssue.login }
    guard let role = user["role"].string, ["admin", "user"].contains(role),
      user["id"].string?.isEmpty == false, user["username"].string?.isEmpty == false,
      kind == "account" || (kind == "owner" && role == "admin")
    else { throw ClientIssue.identity }
  }

  func signIn(username: String, password: String) async throws -> APIClient {
    var req = try request("v1/auth/login", method: "POST")
    req.setValue("application/x-www-form-urlencoded", forHTTPHeaderField: "Content-Type")
    req.httpBody = Data(
      "username=\(Self.segment(username))&password=\(Self.segment(password))".utf8)
    let (bytes, response) = try await session.bytes(for: req)
    defer { bytes.task.cancel() }
    guard let http = response as? HTTPURLResponse else { throw ClientIssue.payload }
    guard http.statusCode == 303 else { throw HTTPFailure(status: http.statusCode) }
    guard let location = http.value(forHTTPHeaderField: "Location"),
      location == baseURL.path(percentEncoded: true) else { throw ClientIssue.login }
    let client = try await verified()
    guard client.account["mode"].string == "on", client.account["caller"]["kind"].string == "account"
    else { throw ClientIssue.identity }
    return client
  }
}
