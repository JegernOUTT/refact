import Foundation
import Testing

@testable import RefactKit

/// Wire shapes follow engine `files.rs` (`ReadResponse`, `TreeResponse`, `WriteResponse`) and the
/// requests web `services/refact/files.ts` sends.
struct FilesServiceTests {
  @Test func readUsesGetWithPathQuery() async throws {
    let transport = FilesScriptedTransport { _ in FilesFixtures.file("/w/a.swift") }
    let file = try await FilesService(transport: transport).read("/w/a.swift")
    #expect(transport.calls == [.init(path: "v1/files/read", method: "GET", query: ["path": "/w/a.swift"], body: nil)])
    #expect(file.content == "let x = 1\n")
    #expect(file.mtimeMs == 1_700_000_000_123)
    #expect(file.canEdit == true)
  }

  @Test func manualOpenPostsBodyWithoutQuery() async throws {
    let transport = FilesScriptedTransport { _ in FilesFixtures.file("/tmp/x.txt", canEdit: false) }
    let file = try await FilesService(transport: transport).load("/tmp/x.txt", manual: true)
    #expect(transport.calls == [.init(path: "v1/files/open", method: "POST", query: [:], body: .object(["path": .string("/tmp/x.txt")]))])
    #expect(file.canEdit == false)
  }

  @Test func browsePostsPathAndParsesEntries() async throws {
    let transport = FilesScriptedTransport { _ in
      FilesFixtures.listing("/tmp", [FilesFixtures.entry("/tmp/d", kind: "dir", size: nil), FilesFixtures.entry("/tmp/a.txt")], truncated: true)
    }
    let listing = try await FilesService(transport: transport).browse("/tmp")
    #expect(transport.calls.first?.path == "v1/files/browse")
    #expect(transport.calls.first?.body == .object(["path": .string("/tmp")]))
    #expect(listing.entries.map(\.kind) == [.dir, .file])
    #expect(listing.entries[0].size == nil)
    #expect(listing.truncated)
  }

  @Test func browseTimesOut() async {
    let transport = FilesScriptedTransport { _ in
      try await Task.sleep(for: .seconds(30))
      return .null
    }
    let service = FilesService(transport: transport, browseTimeout: .milliseconds(20))
    await #expect(throws: FilesFailure.timeout) { try await service.browse("/slow") }
  }

  @Test func writeSendsRevisionGuards() async throws {
    let transport = FilesScriptedTransport { _ in
      .object(["path": .string("/w/a.swift"), "size": .number(3), "mtime_ms": .number(1_700_000_000_999)])
    }
    let result = try await FilesService(transport: transport).write(
      path: "/w/a.swift", content: "abc", expectedMtimeMs: 1_700_000_000_123, expectedDigest: "d1")
    #expect(transport.calls.first?.path == "v1/files/write")
    #expect(
      transport.calls.first?.body
        == .object([
          "path": .string("/w/a.swift"), "content": .string("abc"),
          "expected_mtime_ms": .number(1_700_000_000_123), "expected_digest": .string("d1"),
        ]))
    #expect(result.mtimeMs == 1_700_000_000_999)
  }

  @Test func classifiesEngineErrors() async {
    let privacy = FilesFixtures.httpFailure(403, detail: "Blocked by privacy rules: secrets")
    let transport = FilesScriptedTransport { _ in throw privacy }
    do {
      _ = try await FilesService(transport: transport).read("/w/.env")
      Issue.record("expected failure")
    } catch let failure as FilesFailure {
      #expect(failure.isPrivacyBlocked)
      #expect(failure.fileTitle() == "File blocked")
      #expect(failure.fileDescription(manual: false) == "This file is blocked by privacy rules.")
    } catch {
      Issue.record("unexpected \(error)")
    }
    let outside = FilesFailure.from(FilesFixtures.httpFailure(403, detail: "Path is outside the current workspace"))
    #expect(outside.isAccessDenied && !outside.isPrivacyBlocked)
    #expect(outside.directoryMessage == "Directory is outside readable project directories")
    #expect(outside.treeDescription == "Path is outside the current workspace")
    let conflict = FilesFailure.from(FilesFixtures.httpFailure(409, detail: "File content changed since it was loaded"))
    #expect(conflict.isConflict)
    #expect(conflict.saveMessage == "This file changed on disk since it was loaded.")
    #expect(FilesFailure(kind: .denied("revoked")).isAccessDenied)
  }

  @Test func rejectsMalformedResponses() async {
    let transport = FilesScriptedTransport { _ in .object(["entries": .array([.object(["name": .string("x")])])]) }
    do {
      _ = try await FilesService(transport: transport).browse("/w")
      Issue.record("expected failure")
    } catch let failure as FilesFailure {
      #expect(failure.kind == .invalidResponse)
    } catch {
      Issue.record("unexpected \(error)")
    }
  }
}

struct FilesModelsTests {
  @Test func parsesBinaryAndImageReads() throws {
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg=="
    let image = try FileContent(
      .object([
        "path": .string("/w/a.png"), "content": .string(""), "language": .null, "size": .number(70),
        "truncated": .bool(false), "line_start": .null, "line_end": .null, "mtime_ms": .number(1),
        "digest": .string("d"), "binary": .bool(true), "can_edit": .bool(true),
        "image_mime": .string("image/png"), "image_data": .string(png),
      ]))
    #expect(image.binary)
    #expect(image.previewImage?.mime == "image/png")
    #expect(!image.unsupportedImage)
    var bad = image
    bad.imageMime = "image/svg+xml"
    #expect(bad.previewImage == nil && bad.unsupportedImage)
  }

  @Test func imagePayloadRequiresStrictBase64() {
    #expect(FilesImagePayload(mime: " IMAGE/PNG ", base64: "AAAA")?.mime == "image/png")
    #expect(FilesImagePayload(mime: "image/png", base64: "AAA") == nil)
    #expect(FilesImagePayload(mime: "image/png", base64: "AA=A") == nil)
    #expect(FilesImagePayload(mime: "image/png", base64: "AA\nA") == nil)
    #expect(FilesImagePayload(mime: "image/bmp", base64: "AAAA") == nil)
  }

  @Test func parsesSearchWithNullPrivacyZone() throws {
    let results = try FilesSearchResults(
      .object([
        "entries": .array([
          .object([
            "name": .string("a.rs"), "path": .string("/w/src/a.rs"), "relative_path": .string("src/a.rs"),
            "root": .string("/w"), "kind": .string("file"), "size": .number(5), "ignored": .bool(false),
            "privacy_zone": .null,
          ])
        ]),
        "truncated": .bool(false), "index_state": .string("building"), "complete": .bool(false),
      ]))
    #expect(results.entries.first?.relativePath == "src/a.rs")
    #expect(results.entries.first?.privacyZone == nil)
    #expect(results.mayBeIncomplete)
  }

  @Test func busEventMapping() {
    #expect(FilesBusSource.map(type: "snapshot", payload: .object([:])) == .snapshot(.object([:])))
    #expect(FilesBusSource.map(type: "refreshing", payload: .null) == .refreshing)
    #expect(FilesBusSource.map(type: "reset", payload: .null) == .reset)
    #expect(
      FilesBusSource.map(type: "unavailable", payload: .object(["code": .string("unavailable")]))
        == .unavailable(code: "unavailable", message: nil))
    #expect(FilesBusSource.map(type: "delta", payload: .null) == nil)
    let denied = FilesBusSource.failure(BusDenied(topic: "workspace.files", code: "revoked"))
    #expect(denied.kind == .denied("revoked") && denied.isAccessDenied)
  }
}
