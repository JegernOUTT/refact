import Foundation

/// A previously used address. Only the sanitized base URL and a display name are stored: never
/// tokens, query strings, fragments or chat ids.
struct SavedServer: Codable, Hashable, Identifiable, Sendable {
  let url: URL
  let name: String?
  var id: URL { url }

  var isProject: Bool { url.pathComponents.count == 3 && url.pathComponents[1] == "p" }
  var title: String { name ?? ConnectAddress.displayHost(url) }
  var subtitle: String {
    let host = ConnectAddress.displayHost(url)
    if ConnectAddress.requiresHTTPConfirmation(url) {
      return "HTTP · " + (name != nil ? host : isProject ? "Project \(url.lastPathComponent.prefix(8))…" : "Server")
    }
    if name != nil { return isProject ? "Project · \(host)" : host }
    return isProject ? "Project \(url.lastPathComponent.prefix(8))…" : "Server"
  }
}

/// Recent addresses in `UserDefaults`, newest first.
struct ConnectHistory {
  static let key = "refact.connect.recent.v1"
  static let limit = 8
  private static let maxName = 80
  let defaults: UserDefaults

  init(defaults: UserDefaults = .standard) {
    self.defaults = defaults
  }

  func load() -> [SavedServer] {
    guard let data = defaults.data(forKey: Self.key),
      let stored = try? JSONDecoder().decode([SavedServer].self, from: data)
    else { return [] }
    var seen = Set<URL>()
    return stored.compactMap(Self.sanitized).filter { seen.insert($0.url).inserted }
      .prefix(Self.limit).map { $0 }
  }

  @discardableResult
  func remember(_ url: URL, name: String? = nil) -> [SavedServer] {
    guard let entry = Self.sanitized(SavedServer(url: url, name: name)) else { return load() }
    let kept = load().filter { $0.url != entry.url }
    return save([entry] + kept)
  }

  @discardableResult
  func forget(_ url: URL) -> [SavedServer] {
    save(load().filter { $0.url != url })
  }

  private func save(_ servers: [SavedServer]) -> [SavedServer] {
    let capped = Array(servers.prefix(Self.limit))
    if capped.isEmpty {
      defaults.removeObject(forKey: Self.key)
    } else if let data = try? JSONEncoder().encode(capped) {
      defaults.set(data, forKey: Self.key)
    }
    #if os(iOS)
      if defaults === UserDefaults.standard {
        Task { @MainActor in CompanionSync.shared.historyChanged() }
      }
    #endif
    return capped
  }

  /// Re-validates on every read and write so a tampered or legacy entry can never smuggle a query,
  /// fragment or credentials into a connection.
  static func sanitized(_ server: SavedServer) -> SavedServer? {
    guard let url = try? APIClient.validatedURL(server.url.absoluteString), url == server.url
    else { return nil }
    let name = server.name.map {
      String(
        $0.unicodeScalars.filter { !CharacterSet.controlCharacters.contains($0) }
          .map(Character.init).prefix(maxName)
      ).trimmingCharacters(in: .whitespacesAndNewlines)
    }
    return SavedServer(url: url, name: name?.isEmpty == false ? name : nil)
  }
}
