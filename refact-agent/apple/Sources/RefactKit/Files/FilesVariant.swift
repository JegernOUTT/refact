import Foundation

/// Bus selectors for `workspace.files`, byte-compatible with web `encodeVariant` and the engine's
/// `keyed::decode_variant`, which re-encodes the decoded query with serde and rejects any variant
/// whose bytes differ. Field order therefore follows the Rust structs (`files::TreeQuery`,
/// `files_search::SearchQuery`), absent optionals are omitted, and strings are escaped exactly as
/// serde_json does.
enum FilesVariant {
  static let topic = "workspace.files"
  static let maxBytes = 512

  enum Value: Equatable {
    case string(String)
    case int(Int)
    case bool(Bool)
  }

  /// `tree-…` selector. `nil` or empty path lists the project roots (`tree-e30`).
  static func tree(path: String?) -> String? {
    var fields: [(String, Value)] = []
    if let path, !path.isEmpty { fields.append(("path", .string(path))) }
    return encode(kind: "tree", fields: fields)
  }

  static func search(_ query: FilesSearchQuery) -> String? {
    var fields: [(String, Value)] = [("q", .string(query.q))]
    if let root = query.root { fields.append(("root", .string(root))) }
    fields.append(("limit", .int(query.limit)))
    fields.append(("sort", .string(query.sort.rawValue)))
    fields.append(("direction", .string(query.direction.rawValue)))
    fields.append(("show_ignored", .bool(query.showIgnored)))
    return encode(kind: "search", fields: fields)
  }

  static func encode(kind: String, fields: [(String, Value)]) -> String? {
    var json = "{"
    for (index, field) in fields.enumerated() {
      if index > 0 { json += "," }
      json += quoted(field.0) + ":"
      switch field.1 {
      case .string(let text): json += quoted(text)
      case .int(let number): json += String(number)
      case .bool(let flag): json += flag ? "true" : "false"
      }
    }
    json += "}"
    let variant = kind + "-" + base64URL(Data(json.utf8))
    return variant.utf8.count <= maxBytes ? variant : nil
  }

  static func quoted(_ text: String) -> String {
    var out = "\""
    for scalar in text.unicodeScalars {
      switch scalar {
      case "\"": out += "\\\""
      case "\\": out += "\\\\"
      case "\u{08}": out += "\\b"
      case "\u{0C}": out += "\\f"
      case "\n": out += "\\n"
      case "\r": out += "\\r"
      case "\t": out += "\\t"
      default:
        if scalar.value < 0x20 {
          let hex = String(scalar.value, radix: 16)
          out += "\\u" + String(repeating: "0", count: 4 - hex.count) + hex
        } else {
          out.unicodeScalars.append(scalar)
        }
      }
    }
    return out + "\""
  }

  static func base64URL(_ data: Data) -> String {
    var text = data.base64EncodedString()
    text = text.replacingOccurrences(of: "+", with: "-").replacingOccurrences(of: "/", with: "_")
    while text.hasSuffix("=") { text.removeLast() }
    return text
  }
}
