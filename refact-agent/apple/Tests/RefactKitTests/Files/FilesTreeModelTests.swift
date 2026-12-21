import Foundation
import Testing

@testable import RefactKit

/// Ported from web `fileTreeModel.test.ts`, plus inline status rows.
struct FilesTreeModelTests {
  private func entry(_ name: String, _ size: Int64?, _ kind: FilesEntryKind = .file) -> FilesEntry {
    FilesEntry(name: name, path: "/root/\(name)", kind: kind, size: size)
  }

  @Test func foldersFirstAndUnknownSizesLastInBothDirections() {
    let entries = [entry("unknown", nil), entry("small", 1), entry("folder", nil, .dir), entry("large", 10)]
    #expect(FilesTreeModel.sorted(entries, sort: .size, direction: .asc).map(\.name) == ["folder", "small", "large", "unknown"])
    #expect(FilesTreeModel.sorted(entries, sort: .size, direction: .desc).map(\.name) == ["folder", "large", "small", "unknown"])
    #expect(entries[0].name == "unknown")
  }

  @Test func sortsSiblingGroupsAndHidesIgnored() {
    let folder = entry("folder", nil, .dir)
    var ignored = entry("ignored", 0)
    ignored.ignored = true
    let visible = FilesTreeModel.visibleEntries(
      roots: [entry("z.ts", 1), folder], expanded: [folder.path],
      children: [folder.path: [entry("b.ts", 1), entry("a.ts", 2), ignored]])
    #expect(visible.map { "\($0.entry.name):\($0.depth)" } == ["folder:0", "a.ts:1", "b.ts:1", "z.ts:0"])
    let withIgnored = FilesTreeModel.visibleEntries(
      roots: [folder], expanded: [folder.path], children: [folder.path: [ignored]], showIgnored: true)
    #expect(withIgnored.map(\.entry.name) == ["folder", "ignored"])
  }

  @Test func ordersTypesByExtensionWithPathTies() {
    let sorted = FilesTreeModel.sorted([entry("z.ts", 1), entry("a.rs", 1), entry("b.rs", 1)], sort: .type, direction: .desc)
    #expect(sorted.map(\.name) == ["z.ts", "a.rs", "b.rs"])
  }

  @Test func addsStatusRowsForExpandedFolders() {
    let loading = entry("loading", nil, .dir)
    let failed = entry("failed", nil, .dir)
    let empty = entry("empty", nil, .dir)
    let partial = entry("partial", nil, .dir)
    let waiting = entry("waiting", nil, .dir)
    let rows = FilesTreeModel.rows(
      roots: [loading, failed, empty, partial, waiting],
      expanded: [loading.path, failed.path, empty.path, partial.path, waiting.path],
      children: [empty.path: [], partial.path: []],
      statuses: [
        failed.path: FilesDirectoryStatus(error: "Directory could not be loaded"),
        partial.path: FilesDirectoryStatus(truncated: true),
        waiting.path: FilesDirectoryStatus(waiting: true),
      ],
      showIgnored: false, sort: .name, direction: .asc)
    let notices: [FilesDirectoryNotice] = rows.compactMap {
      if case .status(_, _, let notice) = $0 { return notice }
      return nil
    }
    #expect(notices == [.empty, .failed("Directory could not be loaded"), .loading, .truncated, .waiting])
    #expect(Set(rows.map(\.id)).count == rows.count)
  }
}
