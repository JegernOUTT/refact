import Foundation

/// What the address bar may open, mirroring `browserAddress.ts` and the engine's
/// `validate_navigate_url`: http(s) without credentials, `view-source:` of one, or `about:blank`.
/// A bare host gets https (http for loopback and private hosts). Anything else is kept out of navigation;
/// the app never requests these addresses itself, it asks the project browser to navigate.
enum BrowserAddress {
  static func normalize(_ raw: String) -> String? {
    let value = raw.trimmingCharacters(in: .whitespacesAndNewlines)
    if value == "about:blank" { return value }
    guard !value.isEmpty, value.count <= 8192,
      !value.unicodeScalars.contains(where: {
        $0 == "\\" || CharacterSet.whitespacesAndNewlines.contains($0)
          || $0.properties.generalCategory == .control
      })
    else { return nil }
    let lower = value.lowercased()
    if lower.hasPrefix("view-source:") {
      return httpAddress(String(value.dropFirst("view-source:".count))).map { "view-source:\($0)" }
    }
    if lower.hasPrefix("http://") || lower.hasPrefix("https://") { return httpAddress(value) }
    let authority = String(value.prefix { !"/?#".contains($0) })
    guard let match = authority.wholeMatch(of: #/(\[[0-9A-Fa-f:.]+\]|[^:@%]+)(?::\d+)?/#) else {
      return nil
    }
    let host = String(match.1).lowercased()
    guard let url = httpAddress("\(isLocalHost(host) ? "http" : "https")://\(value)") else { return nil }
    if !host.hasPrefix("[") {
      guard let hostname = hostOf(url) else { return nil }
      let labels = (hostname.hasSuffix(".") ? String(hostname.dropLast()) : hostname)
        .split(separator: ".", omittingEmptySubsequences: false)
      guard labels.allSatisfy(isDNSLabel) else { return nil }
      if labels.count < 2 && hostname != "localhost" { return nil }
    }
    return url
  }

  /// Loopback and private-network hosts the web opens over http.
  static func isLocalHost(_ host: String) -> Bool {
    if host == "localhost" || host.hasSuffix(".localhost") || host == "[::1]" { return true }
    if host.wholeMatch(of: #/\[(?:f[cd][0-9a-f]{2}|fe[89ab][0-9a-f]):.*/#.ignoresCase()) != nil {
      return true
    }
    guard host.wholeMatch(of: #/\d{1,3}(?:\.\d{1,3}){3}/#) != nil else { return false }
    return host.wholeMatch(of: #/(?:127\.|10\.|192\.168\.|172\.(?:1[6-9]|2\d|3[01])\.).*/#) != nil
  }

  private static func isDNSLabel(_ label: Substring) -> Bool {
    label.wholeMatch(of: #/[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?/#.ignoresCase()) != nil
  }

  private static func hostOf(_ url: String) -> String? {
    guard let start = url.range(of: "://") else { return nil }
    let rest = url[start.upperBound...]
    let authority = rest.prefix { !"/?#".contains($0) }
    if authority.hasPrefix("[") { return authority.split(separator: "]").first.map { "\($0)]" } }
    return authority.split(separator: ":", maxSplits: 1, omittingEmptySubsequences: false).first.map(String.init)
  }

  /// An absolute http(s) address as the WHATWG parser would serialize it, or nil: no userinfo, a valid
  /// port, an ASCII (IDNA) host and a canonical IPv4 address when the host ends in a number.
  static func httpAddress(_ value: String) -> String? {
    guard let schemeEnd = value.range(of: "://") else { return nil }
    let scheme = value[..<schemeEnd.lowerBound].lowercased()
    guard scheme == "http" || scheme == "https" else { return nil }
    let rest = value[schemeEnd.upperBound...]
    let authority = String(rest.prefix { !"/?#".contains($0) })
    let remainder = String(rest.dropFirst(authority.count))
    guard !authority.isEmpty, !authority.contains("@"), !authority.contains("%") else { return nil }
    var host: String
    var portText = ""
    if authority.hasPrefix("[") {
      guard let close = authority.firstIndex(of: "]") else { return nil }
      host = authority[...close].lowercased()
      let after = authority[authority.index(after: close)...]
      guard host.dropFirst().dropLast().allSatisfy({ $0.isHexDigit || $0 == ":" || $0 == "." }),
        host.count > 2
      else { return nil }
      if !after.isEmpty {
        guard after.hasPrefix(":") else { return nil }
        portText = String(after.dropFirst())
      }
    } else {
      let parts = authority.split(separator: ":", maxSplits: 1, omittingEmptySubsequences: false)
      host = parts[0].lowercased()
      if parts.count > 1 { portText = String(parts[1]) }
      guard let ascii = asciiHost(host) else { return nil }
      host = ascii
    }
    var port = ""
    if !portText.isEmpty {
      guard portText.allSatisfy(\.isASCII), portText.allSatisfy(\.isNumber),
        let number = Int(portText.prefix(6)), portText.count <= 5, number <= 65535
      else { return nil }
      if !((scheme == "http" && number == 80) || (scheme == "https" && number == 443)) {
        port = ":\(number)"
      }
    }
    let path = remainder.isEmpty || remainder.hasPrefix("?") || remainder.hasPrefix("#")
      ? "/" + remainder : remainder
    guard let components = URLComponents(string: "\(scheme)://\(host)\(port)\(path)"),
      components.user == nil, components.password == nil
    else { return nil }
    var serialized = "\(scheme)://\(host)\(port)\(components.percentEncodedPath)"
    if let query = components.percentEncodedQuery { serialized += "?\(query)" }
    if let fragment = components.percentEncodedFragment { serialized += "#\(fragment)" }
    return serialized
  }

  /// The ASCII form of a domain: lowercased, IDNA-encoded, only letters, digits, `-`, `_` and dots, no
  /// empty label except a trailing dot; a host ending in a number must be a canonical dotted quad.
  static func asciiHost(_ host: String) -> String? {
    guard !host.isEmpty else { return nil }
    var ascii = host
    if !host.allSatisfy(\.isASCII) {
      guard let encoded = URL(string: "https://\(host)/")?.absoluteString,
        let parsed = hostOf(encoded), parsed.allSatisfy(\.isASCII)
      else { return nil }
      ascii = parsed.lowercased()
    }
    guard ascii.allSatisfy({ $0.isASCII && ($0.isLetter || $0.isNumber || "-_.".contains($0)) })
    else { return nil }
    var labels = ascii.split(separator: ".", omittingEmptySubsequences: false)
    if labels.count > 1, labels.last == "" { labels.removeLast() }
    guard !labels.contains("") else { return nil }
    if let last = labels.last,
      last.allSatisfy(\.isNumber) || last.wholeMatch(of: #/0x[0-9a-f]*/#) != nil
    {
      guard labels.count == 4, ascii == labels.joined(separator: "."),
        labels.allSatisfy({ part in
          guard let n = Int(part), n <= 255, String(n) == part else { return false }
          return true
        })
      else { return nil }
    }
    return ascii
  }
}
