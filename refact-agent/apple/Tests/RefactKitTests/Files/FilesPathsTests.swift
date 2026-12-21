import Foundation
import Testing

@testable import RefactKit

/// Ported from web `filesPanelSlice.test.ts`, `fileTreeModel.ts` and `FileViewer.tsx` helpers.
struct FilesPathsTests {
  @Test func validatesAbsoluteFilePaths() {
    #expect(FilesPaths.validateAbsolute("  /tmp/a.txt ") == .ok("/tmp/a.txt"))
    #expect(FilesPaths.validateAbsolute("C:\\Users\\a.txt") == .ok("C:\\Users\\a.txt"))
    #expect(FilesPaths.validateAbsolute("\\\\server\\share\\a.txt") == .ok("\\\\server\\share\\a.txt"))
    #expect(FilesPaths.validateAbsolute("") == .invalid("Enter an absolute file path."))
    #expect(FilesPaths.validateAbsolute("src/a.ts") != .ok("src/a.ts"))
    #expect(FilesPaths.validateAbsolute("~/a.ts") != .ok("~/a.ts"))
    #expect(FilesPaths.validateAbsolute("/tmp/dir/") == .invalid("Enter a file path, not a directory."))
    #expect(FilesPaths.validateAbsolute("/tmp/dir/", allowDirectory: true) == .ok("/tmp/dir/"))
    #expect(FilesPaths.validateAbsolute("/tmp/a\u{1}b") == .invalid("The path contains control characters."))
    #expect(FilesPaths.validateAbsolute("/" + String(repeating: "a", count: 5000)) == .invalid("This path is too long."))
  }

  @Test func pathWithinRoots() {
    #expect(FilesPaths.isPathWithinRoots("/w/project/src/a.rs", ["/w/project"]))
    #expect(FilesPaths.isPathWithinRoots("/w/project", ["/w/project/"]))
    #expect(!FilesPaths.isPathWithinRoots("/w/project-other/a", ["/w/project"]))
    #expect(FilesPaths.isPathWithinRoots("/anything", ["/"]))
    #expect(!FilesPaths.isPathWithinRoots("/w/a", [""]))
    #expect(FilesPaths.isPathWithinRoots("C:\\w\\a.txt", ["C:/"]))
  }

  @Test func parentsAndBasenames() {
    #expect(FilesPaths.parent(of: "/w/a/b.txt") == "/w/a")
    #expect(FilesPaths.parent(of: "/w") == "/")
    #expect(FilesPaths.parent(of: "/") == nil)
    #expect(FilesPaths.parent(of: "C:/") == nil)
    #expect(FilesPaths.parent(of: "C:/x") == "C:/")
    #expect(FilesPaths.parent(of: "//server/share") == nil)
    #expect(FilesPaths.basename("/w/a/b.txt") == "b.txt")
    #expect(FilesPaths.basename("/w/a/") == "a")
  }

  @Test func expandsOnlyAncestorsInsideTheContainingRoot() {
    #expect(
      FilesPaths.expandableAncestors(of: "/w/a/b/engine/src/x.rs", roots: ["/w/a/b/engine"])
        == ["/w/a/b/engine", "/w/a/b/engine/src"])
    #expect(
      FilesPaths.expandableAncestors(of: "/w/other/deep/src/x.rs", roots: ["/w/first", "/w/other/deep"])
        == ["/w/other/deep", "/w/other/deep/src"])
    #expect(FilesPaths.expandableAncestors(of: "/outside/src/x.rs", roots: ["/w/project"]).isEmpty)
  }

  @Test func breadcrumbsStartAtTheLongestRoot() {
    let crumbs = FilesPaths.breadcrumbs(for: "/w/project/src/a.rs", roots: ["/w", "/w/project"])
    #expect(crumbs.map(\.label) == ["project", "src", "a.rs"])
    #expect(crumbs.map(\.path) == ["/w/project", "/w/project/src", "/w/project/src/a.rs"])
    #expect(FilesPaths.breadcrumbs(for: "/tmp/x.txt", roots: ["/w"]).map(\.label) == ["x.txt"])
  }

  @Test func detectsDotSegments() {
    #expect(FilesPaths.hasDotSegments("/w/project/../etc/passwd"))
    #expect(FilesPaths.hasDotSegments("/w/./a"))
    #expect(!FilesPaths.hasDotSegments("/w/.env"))
    #expect(!FilesPaths.hasDotSegments("/w/a..b"))
  }
}
