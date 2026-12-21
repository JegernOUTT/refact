import Foundation

/// Path helpers ported from web `filesPanelSlice.ts`, `fileTreeModel.ts` and `FileViewer.tsx`.
enum FilesPaths {
  static let maxManualPathLength = 4096

  static func normalize(_ path: String) -> String {
    let normalized = path.replacingOccurrences(of: "\\", with: "/")
    if !normalized.isEmpty, normalized.allSatisfy({ $0 == "/" }) { return "/" }
    if isDriveRootWithSlashes(normalized) { return String(normalized.prefix(2)) + "/" }
    var result = normalized
    while result.hasSuffix("/") { result.removeLast() }
    return result
  }

  static func isPathWithinRoots(_ path: String, _ roots: [String]) -> Bool {
    let normalizedPath = normalize(path)
    return roots.contains { raw in
      let root = normalize(raw)
      if root.isEmpty { return false }
      if normalizedPath == root { return true }
      if root == "/" { return normalizedPath.hasPrefix("/") }
      if root.hasSuffix("/") { return normalizedPath.hasPrefix(root) }
      return normalizedPath.hasPrefix(root + "/")
    }
  }

  enum Validation: Equatable {
    case ok(String)
    case invalid(String)
  }

  static func validateAbsolute(_ input: String, allowDirectory: Bool = false) -> Validation {
    let path = input.trimmingCharacters(in: .whitespacesAndNewlines)
    if path.isEmpty { return .invalid("Enter an absolute file path.") }
    if path.utf16.count > maxManualPathLength { return .invalid("This path is too long.") }
    if path.unicodeScalars.contains(where: { $0.value < 0x20 }) {
      return .invalid("The path contains control characters.")
    }
    let absolute =
      path.hasPrefix("/") || path.prefixMatch(of: #/[A-Za-z]:[\\\/]/#) != nil
      || path.prefixMatch(of: #/\\\\[^\\]+\\[^\\]+/#) != nil
    if !absolute { return .invalid("Use an absolute path, such as /home/user/file.txt.") }
    if !allowDirectory && (path.hasSuffix("/") || path.hasSuffix("\\")) {
      return .invalid("Enter a file path, not a directory.")
    }
    return .ok(path)
  }

  /// Web `parentDirectoryPath`.
  static func parent(of path: String) -> String? {
    var normalized = path.replacingOccurrences(of: "\\", with: "/")
    while normalized.hasSuffix("/") { normalized.removeLast() }
    if normalized.isEmpty || isDrive(normalized)
      || normalized.wholeMatch(of: #/\/\/[^\/]+\/[^\/]+/#) != nil
    {
      return nil
    }
    guard let index = normalized.lastIndex(of: "/") else { return nil }
    if index == normalized.startIndex { return "/" }
    let parent = String(normalized[..<index])
    return isDrive(parent) ? parent + "/" : parent
  }

  static func basename(_ path: String) -> String {
    var normalized = path.replacingOccurrences(of: "\\", with: "/")
    if normalized.hasSuffix("/") { normalized.removeLast() }
    guard let index = normalized.lastIndex(of: "/") else { return normalized }
    let name = String(normalized[normalized.index(after: index)...])
    return name.isEmpty ? normalized : name
  }

  /// Web `parentDirectories`: every ancestor directory of a file, outermost first.
  static func ancestors(of path: String) -> [String] {
    let normalized = normalize(path)
    guard let separator = normalized.lastIndex(of: "/") else { return [] }
    let parent = separator == normalized.startIndex ? "/" : String(normalized[..<separator])
    if parent == "/" { return ["/"] }
    let rootPrefix = parent.hasPrefix("//") ? "//" : parent.hasPrefix("/") ? "/" : ""
    let segments = parent.split(separator: "/").map(String.init)
    return segments.indices.map { index in
      let directory = rootPrefix + segments[0...index].joined(separator: "/")
      if index == 0 && isDrive(directory) { return directory + "/" }
      return directory
    }
  }

  /// Ancestors that the project tree can expand: those inside one of `roots`.
  static func expandableAncestors(of path: String, roots: [String]) -> [String] {
    ancestors(of: path).filter { isPathWithinRoots($0, roots) }
  }

  struct Breadcrumb: Equatable, Hashable, Sendable {
    var label: String
    var path: String
  }

  static func breadcrumbs(for path: String, roots: [String]) -> [Breadcrumb] {
    let normalizedPath = normalize(path)
    let root = roots.map(normalize)
      .filter { !$0.isEmpty && isPathWithinRoots(normalizedPath, [$0]) }
      .max { $0.count < $1.count }
    guard let root else {
      return [Breadcrumb(label: basename(normalizedPath), path: normalizedPath)]
    }
    var relative = String(normalizedPath.dropFirst(root.count))
    while relative.hasPrefix("/") { relative.removeFirst() }
    let segments = relative.split(separator: "/").map(String.init)
    let rootLabel = basename(root).isEmpty ? root : basename(root)
    var crumbs = [Breadcrumb(label: rootLabel, path: root)]
    for index in segments.indices {
      let suffix = segments[0...index].joined(separator: "/")
      crumbs.append(
        Breadcrumb(label: segments[index], path: root.hasSuffix("/") ? root + suffix : root + "/" + suffix))
    }
    return crumbs
  }

  /// True when any separator-delimited segment is `.` or `..`.
  static func hasDotSegments(_ path: String) -> Bool {
    path.replacingOccurrences(of: "\\", with: "/").split(separator: "/").contains {
      $0 == "." || $0 == ".."
    }
  }

  static func fileExtension(_ name: String) -> String {
    guard let dot = name.lastIndex(of: "."), dot != name.startIndex else { return "" }
    return String(name[name.index(after: dot)...])
  }

  private static func isDrive(_ text: String) -> Bool {
    text.wholeMatch(of: #/[A-Za-z]:/#) != nil
  }

  private static func isDriveRootWithSlashes(_ text: String) -> Bool {
    text.wholeMatch(of: #/[A-Za-z]:\/+/#) != nil
  }
}
