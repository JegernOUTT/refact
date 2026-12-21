import Foundation

// Wire models and validators for the project Apps feature. They mirror
// gui/src/services/refact/apps.ts and features/Apps/appViewsBus.ts and are
// intentionally strict: malformed server data is rejected, never repaired.

extension JSON {
  var appsIsObject: Bool {
    if case .object = self { return true }
    return false
  }
  var appsIsArray: Bool {
    if case .array = self { return true }
    return false
  }
  func appsHas(_ key: String) -> Bool { object[key] != nil }
  /// `Number.isSafeInteger(value) && value >= 0`.
  var appsSafeCount: Int? {
    guard case .number(let n) = self, n.isFinite, n >= 0, n == n.rounded(.towardZero),
      n <= 9_007_199_254_740_991
    else { return nil }
    return Int(exactly: n)
  }
  /// Compact JSON text (never throws for finite values).
  var appsText: String {
    guard let data = try? JSONEncoder().encode(self) else { return "null" }
    return String(decoding: data, as: UTF8.self)
  }
  static func appsParse(_ text: String) -> JSON? {
    try? JSONDecoder().decode(JSON.self, from: Data(text.utf8))
  }
}

enum AppsText {
  /// JavaScript `String.length` (UTF-16 code units), used for web-identical limits.
  static func jsLength(_ s: String) -> Int { s.utf16.count }
  /// `s.slice(0, n)` in UTF-16 code units without splitting a surrogate pair.
  static func jsPrefix(_ s: String, _ n: Int) -> String {
    guard s.utf16.count > n else { return s }
    var out = ""
    var used = 0
    for scalar in s.unicodeScalars {
      let width = scalar.utf16.count
      if used + width > n { break }
      used += width
      out.unicodeScalars.append(scalar)
    }
    return out
  }
  static func isUUID(_ s: String) -> Bool {
    let bytes = Array(s.utf8)
    guard bytes.count == 36 else { return false }
    for (i, b) in bytes.enumerated() {
      if [8, 13, 18, 23].contains(i) {
        if b != UInt8(ascii: "-") { return false }
      } else if !isHex(b) {
        return false
      }
    }
    return true
  }
  /// Canonical lowercase UUID, as serde and uuidv4 serialize it.
  static func isCanonicalUUID(_ s: String) -> Bool { isUUID(s) && s == s.lowercased() }
  static func newUUID() -> String { UUID().uuidString.lowercased() }
  static func isHex(_ b: UInt8) -> Bool {
    (48...57).contains(b) || (65...70).contains(b) || (97...102).contains(b)
  }
}

struct AppManifestSummary: Equatable, Hashable, Sendable {
  let appID: String
  let name: String
  let description: String
  let icon: String?
  let entrypoint: String

  /// `isAppManifest` from apps.ts.
  static func parse(_ value: JSON) -> AppManifestSummary? {
    guard value.appsIsObject, value["schema_version"] == .number(1),
      let appID = value["app_id"].string, !appID.isEmpty,
      let name = value["name"].string,
      let description = value["description"].string,
      let entrypoint = value["entrypoint"].string,
      value["sources"].appsIsArray, value["actions"].appsIsArray,
      value["permissions"].appsIsArray
    else { return nil }
    let icon: String?
    switch value["icon"] {
    case .null: icon = nil
    case .string(let s): icon = s
    default: return nil
    }
    return AppManifestSummary(
      appID: appID, name: name, description: description, icon: icon, entrypoint: entrypoint)
  }
}

struct CatalogApp: Identifiable, Equatable, Hashable, Sendable {
  let slug: String
  let manifest: AppManifestSummary
  let revision: String
  let activeRevision: String?
  let artwork: AppIconArtwork?
  var id: String { manifest.appID }
  var name: String { manifest.name }
  var isPublished: Bool { activeRevision != nil }
}

struct AppCatalog: Equatable, Sendable {
  let apps: [CatalogApp]
  let diagnostics: [JSON]

  /// `isAppCatalog`: one malformed entry invalidates the whole projection.
  static func parse(_ value: JSON) -> AppCatalog? {
    guard value.appsIsObject, value["diagnostics"].appsIsArray, value["apps"].appsIsArray
    else { return nil }
    var apps: [CatalogApp] = []
    for entry in value["apps"].array {
      guard entry.appsIsObject, let slug = entry["slug"].string,
        let manifest = AppManifestSummary.parse(entry["manifest"]),
        let revision = entry["revision"].string, entry.appsHas("active_revision")
      else { return nil }
      let active: String?
      switch entry["active_revision"] {
      case .null: active = nil
      case .string(let s): active = s
      default: return nil
      }
      apps.append(
        CatalogApp(
          slug: slug, manifest: manifest, revision: revision, activeRevision: active,
          artwork: AppIconArtwork.parse(entry["icon_artwork"])))
    }
    return AppCatalog(apps: apps, diagnostics: value["diagnostics"].array)
  }
}

struct AppStateRecord: Equatable, Sendable {
  var revision: Int
  var value: JSON
}

struct AppDocument: Equatable, Sendable {
  let appID: String
  let revision: String
  let html: String
  let state: AppStateRecord

  /// `isAppDocument` plus the identity checks done by `getAppDocument`.
  static func parse(_ value: JSON, appID: String, revision: String) -> AppDocument? {
    guard value.appsIsObject, value["app_id"].string == appID,
      value["revision"].string == revision, let html = value["html"].string,
      value["sources"].appsIsArray
    else { return nil }
    if value.appsHas("files") {
      guard value["files"].appsIsObject,
        value["files"].object.values.allSatisfy({ $0.string != nil })
      else { return nil }
    }
    if value.appsHas("manifest"), AppManifestSummary.parse(value["manifest"]) == nil { return nil }
    let state = value["state"]
    guard state.appsIsObject, let stateRevision = state["revision"].appsSafeCount,
      state.appsHas("value")
    else { return nil }
    return AppDocument(
      appID: appID, revision: revision, html: html,
      state: AppStateRecord(revision: stateRevision, value: state["value"]))
  }

  /// `getPublishedApp` response (read-only members).
  static func parsePublished(_ value: JSON, appID: String, revision: String) -> String? {
    guard value.appsIsObject, value["app_id"].string == appID,
      value["revision"].string == revision
    else { return nil }
    return value["html"].string
  }
}

struct AppViewIdentity: Equatable, Sendable {
  let viewID: String
  let viewToken: String
  let generation: String
  let revision: String

  static func parse(_ value: JSON) -> AppViewIdentity? {
    guard value.appsIsObject, let id = value["view_id"].string,
      let token = value["view_token"].string, let generation = value["generation"].string,
      let revision = value["revision"].string
    else { return nil }
    return AppViewIdentity(viewID: id, viewToken: token, generation: generation, revision: revision)
  }
}

struct AppViewEvent: Equatable, Sendable {
  let generation: String
  let seq: Int
  let kind: String
  let data: JSON

  static func parse(_ value: JSON) -> AppViewEvent? {
    guard value.appsIsObject, let generation = value["generation"].string,
      let kind = value["kind"].string, let seq = value["seq"].appsSafeCount
    else { return nil }
    return AppViewEvent(generation: generation, seq: seq, kind: kind, data: value["data"])
  }
}

struct AppViewRow: Equatable, Sendable {
  let viewID: String
  let appID: String
  let generation: String
  let revision: String
}

struct AppViewsProjection: Equatable, Sendable {
  let views: [AppViewRow]
  let events: [AppViewEvent]
  let sources: [JSON]

  static func parse(_ payload: JSON) -> AppViewsProjection? {
    guard payload.appsIsObject, payload["views"].appsIsArray, payload["events"].appsIsArray,
      payload["sources"].appsIsArray
    else { return nil }
    let rows = payload["views"].array.compactMap { row -> AppViewRow? in
      guard row.appsIsObject, let id = row["view_id"].string, let app = row["app_id"].string,
        let generation = row["generation"].string, let revision = row["revision"].string
      else { return nil }
      return AppViewRow(viewID: id, appID: app, generation: generation, revision: revision)
    }
    return AppViewsProjection(
      views: rows, events: payload["events"].array.compactMap(AppViewEvent.parse),
      sources: payload["sources"].array)
  }
}

/// Per-generation high-water marks so replayed journal events run once.
struct AppEventCursor {
  private var order: [String] = []
  private var marks: [String: Int] = [:]

  mutating func take(_ events: [AppViewEvent]) -> [AppViewEvent] {
    events.filter { event in
      if event.seq <= (marks[event.generation] ?? -1) { return false }
      if marks[event.generation] == nil { order.append(event.generation) }
      marks[event.generation] = event.seq
      if order.count > 16 {
        marks[order.removeFirst()] = nil
      }
      return true
    }
  }
}

/// Topic variant identical to the engine's `encode_variant("view", ViewSelector)`.
enum AppsVariant {
  static let maxBytes = 512

  static func view(viewID: String, appID: String, bindingID: String?) -> String? {
    guard AppsText.isCanonicalUUID(viewID), AppsText.isCanonicalUUID(appID),
      bindingID.map(AppsText.isCanonicalUUID) ?? true
    else { return nil }
    var json = "{\"view_id\":\"\(viewID)\",\"app_id\":\"\(appID)\""
    if let bindingID { json += ",\"binding_id\":\"\(bindingID)\"" }
    json += "}"
    return encode(kind: "view", json: json)
  }

  static func encode(kind: String, json: String) -> String? {
    let encoded = Data(json.utf8).base64EncodedString()
      .replacingOccurrences(of: "+", with: "-")
      .replacingOccurrences(of: "/", with: "_")
      .replacingOccurrences(of: "=", with: "")
    let variant = "\(kind)-\(encoded)"
    return variant.utf8.count <= maxBytes ? variant : nil
  }
}

/// What one app surface shows: a published revision, optionally bound to a chat.
struct AppSurfaceTarget: Equatable, Hashable, Sendable {
  let appID: String
  let name: String
  let revision: String
  let bindingID: String?
  let chatID: String?
  /// Live views (registered with the engine) need apps.views access; otherwise
  /// the published document runs read-only with view-local state.
  let live: Bool
}

/// Mirrors `canSubscribe` in eventBus/account.ts for the Apps topics.
enum AppsAccess {
  /// No account (auth off) or an admin may manage apps and run live views.
  static func canManage(_ account: JSON) -> Bool {
    guard let role = account["caller"]["account"]["role"].string else { return true }
    return role == "admin"
  }
}
