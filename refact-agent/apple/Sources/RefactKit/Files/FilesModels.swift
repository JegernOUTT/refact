import Foundation

/// Wire models for the engine `v1/files/*` routes and the `workspace.files` bus topic.
/// Shapes follow `refact-server/src/http/routers/v1/files.rs` and `files_search.rs`, and the
/// web types in `gui/src/services/refact/files.ts`.

struct FilesPrivacyZone: Equatable, Hashable, Sendable {
  var name: String
  var sendTo: [String]

  init(name: String, sendTo: [String]) {
    self.name = name
    self.sendTo = sendTo
  }

  init?(_ json: JSON) {
    guard let name = json["name"].string else { return nil }
    self.name = name
    self.sendTo = json["send_to"].array.compactMap(\.string)
  }

  /// Destinations summary as the web tooltip shows it.
  var destinationsSummary: String {
    if sendTo.contains("*") { return "All destinations" }
    if sendTo.isEmpty { return "None" }
    return sendTo.joined(separator: ", ")
  }
}

enum FilesEntryKind: String, Equatable, Hashable, Sendable {
  case dir
  case file
}

struct FilesEntry: Identifiable, Equatable, Hashable, Sendable {
  var name: String
  var path: String
  var kind: FilesEntryKind
  var size: Int64?
  var ignored: Bool
  var privacyZone: FilesPrivacyZone?
  /// Search results only.
  var root: String?
  var relativePath: String?

  var id: String { path }
  var isDirectory: Bool { kind == .dir }

  init(
    name: String, path: String, kind: FilesEntryKind, size: Int64? = nil, ignored: Bool = false,
    privacyZone: FilesPrivacyZone? = nil, root: String? = nil, relativePath: String? = nil
  ) {
    self.name = name
    self.path = path
    self.kind = kind
    self.size = size
    self.ignored = ignored
    self.privacyZone = privacyZone
    self.root = root
    self.relativePath = relativePath
  }

  init?(_ json: JSON) {
    guard let name = json["name"].string, let path = json["path"].string, !path.isEmpty,
      let rawKind = json["kind"].string, let kind = FilesEntryKind(rawValue: rawKind)
    else { return nil }
    self.name = name
    self.path = path
    self.kind = kind
    self.size = json["size"].double.flatMap { Int64(exactly: $0) }
    self.ignored = json["ignored"].bool ?? false
    self.privacyZone = FilesPrivacyZone(json["privacy_zone"])
    self.root = json["root"].string
    self.relativePath = json["relative_path"].string
  }
}

enum FilesDecodingError: LocalizedError, Equatable {
  case invalid(String)

  var errorDescription: String? {
    switch self {
    case .invalid(let what): return "The workspace worker sent an invalid \(what) response."
    }
  }
}

struct FilesTreeListing: Equatable, Sendable {
  var path: String
  var entries: [FilesEntry]
  var truncated: Bool

  init(path: String, entries: [FilesEntry], truncated: Bool) {
    self.path = path
    self.entries = entries
    self.truncated = truncated
  }

  init(_ json: JSON) throws {
    guard case .object = json, case .array(let raw) = json["entries"],
      let truncated = json["truncated"].bool else {
      throw FilesDecodingError.invalid("folder listing")
    }
    path = json["path"].string ?? ""
    entries = raw.compactMap(FilesEntry.init)
    guard entries.count == raw.count else { throw FilesDecodingError.invalid("folder listing") }
    self.truncated = truncated
  }
}

enum FilesSort: String, CaseIterable, Identifiable, Sendable {
  case name, type, size
  var id: String { rawValue }
  var label: String {
    switch self {
    case .name: return "Name"
    case .type: return "Type"
    case .size: return "Size"
    }
  }
}

enum FilesDirection: String, CaseIterable, Sendable {
  case asc, desc
  var toggled: FilesDirection { self == .asc ? .desc : .asc }
}

struct FilesSearchQuery: Equatable, Hashable, Sendable {
  var q: String
  var root: String?
  var limit: Int
  var sort: FilesSort
  var direction: FilesDirection
  var showIgnored: Bool
}

struct FilesSearchResults: Equatable, Sendable {
  var entries: [FilesEntry]
  var truncated: Bool
  /// `cold`, `building`, `ready` or `degraded`.
  var indexState: String
  var complete: Bool

  init(entries: [FilesEntry], truncated: Bool, indexState: String, complete: Bool) {
    self.entries = entries
    self.truncated = truncated
    self.indexState = indexState
    self.complete = complete
  }

  init(_ json: JSON) throws {
    guard case .array(let raw) = json["entries"] else {
      throw FilesDecodingError.invalid("search")
    }
    entries = raw.compactMap(FilesEntry.init)
    guard entries.count == raw.count else { throw FilesDecodingError.invalid("search") }
    truncated = json["truncated"].bool ?? false
    indexState = json["index_state"].string ?? "cold"
    complete = json["complete"].bool ?? false
  }

  var mayBeIncomplete: Bool { !complete || indexState != "ready" }
}

/// `v1/files/read` and `v1/files/open` response.
struct FileContent: Equatable, Sendable {
  var path: String
  var content: String
  var language: String?
  var size: Int64
  var truncated: Bool
  var lineStart: Int?
  var lineEnd: Int?
  var mtimeMs: Int64?
  var binary: Bool
  var digest: String?
  /// `nil` when the server did not say; manual opens report it explicitly.
  var canEdit: Bool?
  var imageMime: String?
  var imageData: String?
  var hasWorkbookData: Bool
  /// Base64 XLSX bytes from the engine `workbook_data` field.
  var workbookData: String?

  init(
    path: String, content: String, language: String? = nil, size: Int64, truncated: Bool = false,
    lineStart: Int? = nil, lineEnd: Int? = nil, mtimeMs: Int64? = nil, binary: Bool = false,
    digest: String? = nil, canEdit: Bool? = nil, imageMime: String? = nil,
    imageData: String? = nil, hasWorkbookData: Bool = false, workbookData: String? = nil
  ) {
    self.path = path
    self.content = content
    self.language = language
    self.size = size
    self.truncated = truncated
    self.lineStart = lineStart
    self.lineEnd = lineEnd
    self.mtimeMs = mtimeMs
    self.binary = binary
    self.digest = digest
    self.canEdit = canEdit
    self.imageMime = imageMime
    self.imageData = imageData
    self.workbookData = workbookData?.isEmpty == false ? workbookData : nil
    self.hasWorkbookData = hasWorkbookData || self.workbookData != nil
  }

  init(_ json: JSON) throws {
    guard let path = json["path"].string, let size = json["size"].double.flatMap({ Int64(exactly: $0) })
    else { throw FilesDecodingError.invalid("file") }
    self.path = path
    self.size = size
    let text = json["content"].string
    content = text ?? ""
    language = json["language"].string
    truncated = json["truncated"].bool ?? false
    lineStart = json["line_start"].int
    lineEnd = json["line_end"].int
    mtimeMs = json["mtime_ms"].double.flatMap { Int64(exactly: $0) }
    binary = json["binary"].bool ?? false
    digest = json["digest"].string
    canEdit = text == nil ? false : json["can_edit"].bool
    imageMime = json["image_mime"].string
    imageData = json["image_data"].string
    workbookData = json["workbook_data"].string.flatMap { $0.isEmpty ? nil : $0 }
    hasWorkbookData = workbookData != nil
  }

  var isPartial: Bool { truncated || lineStart != nil || lineEnd != nil }

  /// Decoded image bytes when the server attached a browser-safe raster preview.
  var previewImage: FilesImagePayload? { FilesImagePayload(mime: imageMime, base64: imageData) }

  /// The server sent an image MIME that the client refuses to render.
  var unsupportedImage: Bool { imageMime != nil && previewImage == nil }
}

struct FileWriteResult: Equatable, Sendable {
  var path: String
  var size: Int64
  var mtimeMs: Int64

  init(_ json: JSON) throws {
    guard let path = json["path"].string,
      let size = json["size"].double.flatMap({ Int64(exactly: $0) }),
      let mtime = json["mtime_ms"].double.flatMap({ Int64(exactly: $0) })
    else { throw FilesDecodingError.invalid("save") }
    self.path = path
    self.size = size
    self.mtimeMs = mtime
  }
}

/// Mirrors web `imageDataUrl`: only PNG, JPEG, GIF and WebP with strictly valid base64.
struct FilesImagePayload: Equatable, Sendable {
  static let previewMimeTypes: Set<String> = ["image/png", "image/jpeg", "image/gif", "image/webp"]

  let mime: String
  let data: Data

  init?(mime: String?, base64: String?) {
    guard let mime, let base64, !base64.isEmpty else { return nil }
    let normalized = mime.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
    guard Self.previewMimeTypes.contains(normalized), Self.isStrictBase64(base64),
      let data = Data(base64Encoded: base64), !data.isEmpty
    else { return nil }
    self.mime = normalized
    self.data = data
  }

  static func isStrictBase64(_ text: String) -> Bool {
    guard text.utf8.count % 4 == 0 else { return false }
    var padding = 0
    for byte in text.utf8 {
      switch byte {
      case UInt8(ascii: "="):
        padding += 1
        if padding > 2 { return false }
      case UInt8(ascii: "A")...UInt8(ascii: "Z"), UInt8(ascii: "a")...UInt8(ascii: "z"),
        UInt8(ascii: "0")...UInt8(ascii: "9"), UInt8(ascii: "+"), UInt8(ascii: "/"):
        if padding > 0 { return false }
      default:
        return false
      }
    }
    return true
  }
}

enum FilesFormat {
  static func byteCount(_ size: Int64) -> String {
    ByteCountFormatter.string(fromByteCount: size, countStyle: .file)
  }

  static func exactBytes(_ size: Int64) -> String {
    "\(size.formatted()) bytes"
  }
}
