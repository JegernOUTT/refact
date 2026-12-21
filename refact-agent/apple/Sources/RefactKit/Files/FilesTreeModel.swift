import Foundation

/// Explorer ordering and flattening, ported from web `fileTreeModel.ts`.
enum FilesTreeModel {
  static func sorted(_ entries: [FilesEntry], sort: FilesSort, direction: FilesDirection)
    -> [FilesEntry]
  {
    entries.sorted { a, b in
      if a.kind != b.kind { return a.kind == .dir }
      if sort == .size, a.size == nil || b.size == nil, a.size != b.size {
        return b.size == nil
      }
      let primary: Int
      switch sort {
      case .size:
        let left = a.size ?? 0
        let right = b.size ?? 0
        primary = left == right ? 0 : (left < right ? -1 : 1)
      case .type:
        primary = compareFolded(FilesPaths.fileExtension(a.name), FilesPaths.fileExtension(b.name))
      case .name:
        primary = compareFolded(a.name, b.name)
      }
      let directed = direction == .asc ? primary : -primary
      if directed != 0 { return directed < 0 }
      return a.path < b.path
    }
  }

  static func visibleEntries(
    roots: [FilesEntry], expanded: Set<String>, children: [String: [FilesEntry]],
    showIgnored: Bool = false, sort: FilesSort = .name, direction: FilesDirection = .asc
  ) -> [FilesVisibleEntry] {
    rows(
      roots: roots, expanded: expanded, children: children, statuses: [:],
      showIgnored: showIgnored, sort: sort, direction: direction
    ).compactMap { row in
      if case .entry(let entry) = row { return entry }
      return nil
    }
  }

  /// Visible rows with inline status rows under expanded folders that are loading, failed,
  /// empty or truncated.
  static func rows(
    roots: [FilesEntry], expanded: Set<String>, children: [String: [FilesEntry]],
    statuses: [String: FilesDirectoryStatus], showIgnored: Bool, sort: FilesSort,
    direction: FilesDirection
  ) -> [FilesTreeRow] {
    var rows: [FilesTreeRow] = []
    var visiting: Set<String> = []
    func visit(_ entries: [FilesEntry], depth: Int) {
      for entry in sorted(entries, sort: sort, direction: direction) {
        if entry.ignored && !showIgnored { continue }
        rows.append(.entry(FilesVisibleEntry(entry: entry, depth: depth)))
        guard entry.isDirectory, expanded.contains(entry.path), !visiting.contains(entry.path)
        else { continue }
        let status = statuses[entry.path] ?? FilesDirectoryStatus()
        if let kids = children[entry.path] {
          visiting.insert(entry.path)
          let before = rows.count
          if status.stale, let message = status.error {
            rows.append(.status(parent: entry.path, depth: depth + 1, .stale(message)))
          }
          visit(kids, depth: depth + 1)
          visiting.remove(entry.path)
          if rows.count == before && !status.truncated {
            rows.append(.status(parent: entry.path, depth: depth + 1, .empty))
          }
          if status.truncated {
            rows.append(.status(parent: entry.path, depth: depth + 1, .truncated))
          }
        } else if let message = status.error {
          rows.append(.status(parent: entry.path, depth: depth + 1, .failed(message)))
        } else if status.waiting {
          rows.append(.status(parent: entry.path, depth: depth + 1, .waiting))
        } else {
          rows.append(.status(parent: entry.path, depth: depth + 1, .loading))
        }
      }
    }
    visit(roots, depth: 0)
    return rows
  }

  /// Rough equivalent of the JS `toLowerCase()` comparison used by the web explorer.
  private static func compareFolded(_ a: String, _ b: String) -> Int {
    let left = a.lowercased()
    let right = b.lowercased()
    return left == right ? 0 : (left < right ? -1 : 1)
  }
}

struct FilesVisibleEntry: Identifiable, Equatable, Hashable, Sendable {
  var entry: FilesEntry
  var depth: Int
  var id: String { entry.path }
}

struct FilesDirectoryStatus: Equatable, Sendable {
  var loading = false
  /// The bus reported the listing unavailable before any snapshot; the subscription stays open.
  var waiting = false
  /// User-facing failure text; with `stale` the previous listing is still shown.
  var error: String?
  var truncated = false
  var stale = false
}

enum FilesDirectoryNotice: Equatable, Hashable, Sendable {
  case loading
  case waiting
  case failed(String)
  case stale(String)
  case empty
  case truncated
}

enum FilesTreeRow: Identifiable, Equatable, Hashable, Sendable {
  case entry(FilesVisibleEntry)
  case status(parent: String, depth: Int, FilesDirectoryNotice)

  var id: String {
    switch self {
    case .entry(let entry): return entry.id
    case .status(let parent, _, let notice):
      switch notice {
      case .stale: return "\u{0}stale:" + parent
      case .truncated: return "\u{0}truncated:" + parent
      default: return "\u{0}status:" + parent
      }
    }
  }

  var visibleEntry: FilesVisibleEntry? {
    if case .entry(let entry) = self { return entry }
    return nil
  }
}
