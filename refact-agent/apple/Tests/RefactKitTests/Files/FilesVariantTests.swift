import Foundation
import Testing

@testable import RefactKit

/// Expected strings are what web `encodeVariant` (JSON.stringify + base64url) produces, which the
/// engine's `keyed::decode_variant` re-encodes with serde and must match byte for byte.
struct FilesVariantTests {
  @Test func rootTreeMatchesWebEncoding() {
    #expect(FilesVariant.tree(path: nil) == "tree-e30")
    #expect(FilesVariant.tree(path: "") == "tree-e30")
  }

  @Test func directoryTreeMatchesWebEncoding() {
    #expect(FilesVariant.tree(path: "/w/project/src") == "tree-eyJwYXRoIjoiL3cvcHJvamVjdC9zcmMifQ")
  }

  @Test func searchFollowsSerdeFieldOrderAndOmitsAbsentRoot() {
    let query = FilesSearchQuery(
      q: "main", root: nil, limit: 200, sort: .name, direction: .asc, showIgnored: false)
    #expect(
      FilesVariant.search(query)
        == "search-eyJxIjoibWFpbiIsImxpbWl0IjoyMDAsInNvcnQiOiJuYW1lIiwiZGlyZWN0aW9uIjoiYXNjIiwic2hvd19pZ25vcmVkIjpmYWxzZX0"
    )
  }

  @Test func searchKeepsUnicodeRawAndEscapesQuotes() {
    let query = FilesSearchQuery(
      q: "Ünï \"x\"", root: "/w/a", limit: 200, sort: .size, direction: .desc, showIgnored: true)
    #expect(
      FilesVariant.search(query)
        == "search-eyJxIjoiw5xuw68gXCJ4XCIiLCJyb290IjoiL3cvYSIsImxpbWl0IjoyMDAsInNvcnQiOiJzaXplIiwiZGlyZWN0aW9uIjoiZGVzYyIsInNob3dfaWdub3JlZCI6dHJ1ZX0"
    )
  }

  @Test func escapesLikeSerdeJSON() {
    #expect(FilesVariant.quoted("a\\b\n\t\u{1}/") == "\"a\\\\b\\n\\t\\u0001/\"")
  }

  @Test func rejectsSelectorsOverTheBusLimit() {
    #expect(FilesVariant.tree(path: "/" + String(repeating: "a", count: 600)) == nil)
    let long = "/" + String(repeating: "a", count: 300)
    #expect(FilesVariant.tree(path: long)!.utf8.count <= FilesVariant.maxBytes)
  }
}
