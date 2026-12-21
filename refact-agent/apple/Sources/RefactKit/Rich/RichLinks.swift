import Foundation

/// URL policy for Markdown links and images, mirroring `transformMarkdownUrl`,
/// `MarkdownLink` and `parseArtifactLink` in the web GUI. Only `http`, `https`
/// and `mailto` leave the app; `refact://` and `#/…` content routes go to the
/// host app; every other scheme (javascript:, file:, data: links, custom
/// schemes, relative paths) renders as plain text.
enum RichURLPolicy {
  static let artifactPrefix = "refact://artifact/"
  static let maxArtifactPathLength = 1024

  static func link(_ destination: String) -> RichLink? {
    let href = destination.trimmingCharacters(in: .whitespacesAndNewlines)
    guard !href.isEmpty, !href.unicodeScalars.contains(where: isControl) else { return nil }
    if href.hasPrefix(artifactPrefix) {
      return artifact(href).map(RichLink.artifact)
    }
    if href.hasPrefix("refact://") {
      return URL(string: href, encodingInvalidCharacters: false).map(RichLink.app)
    }
    if href.hasPrefix("#/") {
      guard isContentRoute(href) else { return nil }
      return URL(string: href, encodingInvalidCharacters: true).map(RichLink.app)
    }
    let lower = href.lowercased()
    if lower.hasPrefix("http://") || lower.hasPrefix("https://") {
      guard let url = URL(string: href, encodingInvalidCharacters: true),
        let scheme = url.scheme?.lowercased(), scheme == "http" || scheme == "https",
        let host = url.host(percentEncoded: false), !host.isEmpty
      else { return nil }
      return .external(url)
    }
    if lower.hasPrefix("mailto:") {
      guard let url = URL(string: href, encodingInvalidCharacters: true), href.count > 7 else {
        return nil
      }
      return .external(url)
    }
    return nil
  }

  /// Port of `parseArtifactLink` (`gui/src/utils/artifactLinks.ts`).
  static func artifact(_ href: String) -> RichArtifactLink? {
    guard href.hasPrefix(artifactPrefix) else { return nil }
    let rest = href.dropFirst(artifactPrefix.count)
    guard !rest.contains("?"), !rest.contains("#"), let slash = rest.firstIndex(of: "/"),
      slash > rest.startIndex
    else { return nil }
    let chatID = String(rest[..<slash])
    guard isTargetID(chatID) else { return nil }
    var segments: [String] = []
    for raw in rest[rest.index(after: slash)...].split(separator: "/", omittingEmptySubsequences: false) {
      guard !raw.isEmpty, let decoded = raw.removingPercentEncoding, !decoded.isEmpty,
        decoded != ".", decoded != "..",
        !decoded.unicodeScalars.contains(where: { isControl($0) || $0 == "/" || $0 == "\\" })
      else { return nil }
      segments.append(decoded)
    }
    let relPath = segments.joined(separator: "/")
    guard !segments.isEmpty, relPath.utf16.count <= maxArtifactPathLength else { return nil }
    return RichArtifactLink(chatID: chatID, relPath: relPath)
  }

  /// `parseContentRoute` (`gui/src/utils/contentRoutes.ts`).
  static func isContentRoute(_ hash: String) -> Bool {
    guard hash.hasPrefix("#/") else { return false }
    let path = String(hash.dropFirst(2))
    if contentPages.contains(path) { return true }
    let parts = path.split(separator: "/", omittingEmptySubsequences: false).map(String.init)
    if parts.first == "file", parts.count == 2 {
      guard let file = parts[1].removingPercentEncoding else { return false }
      return !file.isEmpty && file.utf16.count <= 8192 && !file.unicodeScalars.contains(where: isControl)
    }
    guard parts.count >= 2, let id = parts[1].removingPercentEncoding, isTargetID(id) else {
      return false
    }
    if parts.count == 2, ["chat", "app", "workspace", "task"].contains(parts[0]) { return true }
    if parts[0] == "task", parts.count == 4, parts[2] == "card",
      let card = parts[3].removingPercentEncoding, isTargetID(card)
    {
      return true
    }
    return false
  }

  static func isTargetID(_ id: String) -> Bool {
    !id.isEmpty && id.utf8.count <= 128
      && id.utf8.allSatisfy { ($0 >= 48 && $0 <= 57) || ($0 >= 65 && $0 <= 90) || ($0 >= 97 && $0 <= 122) || $0 == 45 || $0 == 95 }
  }

  static func isControl(_ scalar: Unicode.Scalar) -> Bool {
    scalar.value < 0x20 || scalar.value == 0x7f
  }

  private static let contentPages: Set<String> = [
    "dashboard", "tasks", "knowledge", "code-intel", "statistics", "performance", "daemon",
    "bug-report", "settings/general", "settings/privacy", "settings/shell", "settings/indexing",
    "settings/web-search", "settings/browser", "settings/limits", "settings/providers",
    "settings/models", "settings/integrations", "settings/customization", "extensions",
    "marketplace", "scheduler", "buddy",
  ]
}

/// Where an image comes from. Nothing is fetched while classifying.
enum RichImageSource: Hashable, Sendable {
  /// `data:image/png|jpeg|gif|webp;base64,…`, decoded locally.
  case raster(mime: String, payload: String)
  /// `data:image/svg+xml,…`, sanitized and drawn without scripts.
  case svg(String)
  /// A chat artifact, loaded lazily through the authorized API.
  case artifact(RichArtifactLink)
  /// A remote `http(s)` image: shown only after the user asks to load it,
  /// through a credential- and cookie-free session.
  case remote(URL)
  case unsupported

  static let rasterTypes: Set<String> = ["image/png", "image/jpeg", "image/gif", "image/webp"]
  static let maxInlineBytes = 10 * 1024 * 1024

  init(_ source: String) {
    let src = source.trimmingCharacters(in: .whitespacesAndNewlines)
    let lower = src.lowercased()
    if lower.hasPrefix("data:image/") {
      self = Self.dataURL(src)
    } else if let artifact = RichURLPolicy.artifact(src) {
      self = .artifact(artifact)
    } else if case .external(let url)? = RichURLPolicy.link(src), url.scheme?.lowercased() != "mailto" {
      self = .remote(url)
    } else {
      self = .unsupported
    }
  }

  private static func dataURL(_ src: String) -> RichImageSource {
    guard let comma = src.firstIndex(of: ",") else { return .unsupported }
    let header = src[src.index(src.startIndex, offsetBy: 5)..<comma].lowercased()
    let payload = String(src[src.index(after: comma)...])
    let parts = header.split(separator: ";").map { $0.trimmingCharacters(in: .whitespaces) }
    guard let mime = parts.first else { return .unsupported }
    let base64 = parts.dropFirst().contains("base64")
    guard payload.utf8.count <= maxInlineBytes * 4 / 3 + 8 else { return .unsupported }
    if mime == "image/svg+xml" {
      if base64 {
        guard let data = Data(base64Encoded: payload, options: .ignoreUnknownCharacters),
          let text = String(data: data, encoding: .utf8)
        else { return .unsupported }
        return .svg(text)
      }
      return payload.removingPercentEncoding.map(RichImageSource.svg) ?? .unsupported
    }
    guard rasterTypes.contains(mime), base64 else { return .unsupported }
    return .raster(mime: mime, payload: payload)
  }

  /// Decoded bytes of an inline raster image, or nil when malformed or too large.
  static func decode(payload: String) -> Data? {
    let compact = payload.filter { !$0.isWhitespace }
    guard let data = Data(base64Encoded: compact), !data.isEmpty, data.count <= maxInlineBytes else {
      return nil
    }
    return data
  }
}
