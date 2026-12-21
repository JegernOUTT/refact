import Foundation
import Testing

@testable import RefactKit

@MainActor
struct FileDocumentModelTests {
  @Test func loadsAndEditsWithRevisionGuards() async {
    let transport = FilesScriptedTransport { call in
      if call.path == "v1/files/write" {
        return .object(["path": .string("/w/a.swift"), "size": .number(4), "mtime_ms": .number(2)])
      }
      return FilesFixtures.file("/w/a.swift")
    }
    let model = FileDocumentModel(
      target: FileTarget(path: "/w/a.swift"), service: FilesService(transport: transport))
    model.loadIfNeeded()
    await model.settle()
    #expect(model.phase == .loaded)
    #expect(model.isEditable)
    model.requestEdit()
    #expect(model.isEditing && !model.isDirty)
    model.updateDraft("new\n")
    #expect(model.isDirty)
    await model.save()
    #expect(!model.isEditing)
    let write = transport.calls.first { $0.path == "v1/files/write" }
    #expect(write?.body?["expected_mtime_ms"] == .number(1_700_000_000_123))
    #expect(write?.body?["expected_digest"] == .string("0123456789abcdef0123456789abcdef"))
    #expect(write?.body?["content"] == .string("new\n"))
    #expect(transport.calls.filter { $0.path == "v1/files/read" }.count == 2)
  }

  @Test func conflictKeepsDraftAndReloadAsksToDiscard() async {
    let transport = FilesScriptedTransport { call in
      if call.path == "v1/files/write" {
        throw FilesFixtures.httpFailure(409, detail: "File content changed since it was loaded")
      }
      return FilesFixtures.file("/w/a.swift")
    }
    let model = FileDocumentModel(
      target: FileTarget(path: "/w/a.swift"), service: FilesService(transport: transport))
    model.load()
    await model.settle()
    model.requestEdit()
    model.updateDraft("mine")
    await model.save()
    #expect(model.conflicted && !model.canSave)
    await model.save()
    #expect(transport.calls.count == 2)
    #expect(model.draft == "mine")
    model.requestReload()
    #expect(model.discardIntent == .reload)
    model.keepEditing()
    #expect(model.draft == "mine")
    model.requestReload()
    model.confirmDiscard()
    #expect(model.isEditing && model.refreshing && !model.canSave)
    await model.settle()
    #expect(!model.isEditing)
    #expect(model.file?.content == "let x = 1\n")
  }

  @Test func manualOpensAreReadOnlyUnlessServerAllows() async {
    let transport = FilesScriptedTransport { _ in FilesFixtures.file("/tmp/x.txt", canEdit: nil) }
    let model = FileDocumentModel(
      target: FileTarget(path: "/tmp/x.txt", manual: true),
      service: FilesService(transport: transport))
    model.load()
    await model.settle()
    #expect(transport.calls.first?.path == "v1/files/open")
    #expect(!model.canEdit && !model.isEditable)
    model.requestEdit()
    #expect(!model.isEditing)
  }

  @Test func binaryFilesAreNotEditable() async {
    let transport = FilesScriptedTransport { _ in
      .object([
        "path": .string("/w/a.bin"), "content": .string(""), "size": .number(9),
        "binary": .bool(true), "can_edit": .bool(true), "mtime_ms": .number(1),
      ])
    }
    let model = FileDocumentModel(
      target: FileTarget(path: "/w/a.bin"), service: FilesService(transport: transport))
    model.load()
    await model.settle()
    #expect(model.file?.binary == true)
    #expect(!model.isEditable)
    #expect(model.editUnavailableReason == "Binary files cannot be edited here")
  }

  @Test func loadFailureThenReloadFailureKeepsContent() async {
    let failing = FilesScriptedTransport { _ in
      throw FilesFixtures.httpFailure(403, detail: "Blocked by privacy rules: x")
    }
    let blocked = FileDocumentModel(
      target: FileTarget(path: "/w/.env"), service: FilesService(transport: failing))
    blocked.load()
    await blocked.settle()
    #expect(blocked.loadFailure?.isPrivacyBlocked == true)

    let counter = FilesCallCounter()
    let flaky = FilesScriptedTransport { _ in
      if counter.next() > 1 { throw URLError(.notConnectedToInternet) }
      return FilesFixtures.file("/w/a.swift")
    }
    let model = FileDocumentModel(
      target: FileTarget(path: "/w/a.swift"), service: FilesService(transport: flaky))
    model.load()
    await model.settle()
    model.load()
    await model.settle()
    #expect(model.file != nil)
    #expect(model.reloadFailure?.kind == .transport)
    #expect(model.phase == .loaded)
  }

  @Test func listingObservationsMarkStaleness() async {
    let transport = FilesScriptedTransport { _ in FilesFixtures.file("/w/a.swift") }
    let model = FileDocumentModel(
      target: FileTarget(path: "/w/a.swift"), service: FilesService(transport: transport))
    model.load()
    await model.settle()
    model.observeListing(size: 10)
    #expect(model.staleness == nil)
    model.observeListing(size: 11)
    #expect(model.staleness == .changedOnDisk)
    model.observeRemovedFromListing()
    #expect(model.staleness == .removedFromListing)
    #expect(!model.isEditable)
  }

  private func editing(_ transport: FilesScriptedTransport) async -> FileDocumentModel {
    let model = FileDocumentModel(
      target: FileTarget(path: "/w/item"), service: FilesService(transport: transport))
    model.load()
    await model.settle()
    model.requestEdit()
    return model
  }

  @Test func reappearingSameSizeIsNotARevisionCheck() async {
    let transport = FilesScriptedTransport { _ in FilesFixtures.file("/w/item") }
    let model = await editing(transport)
    model.updateDraft("unsaved")
    model.observeRemovedFromListing()
    model.observeListing(size: 10)
    #expect(model.staleness == .changedOnDisk && !model.canSave)
    await model.save()
    #expect(model.draft == "unsaved" && transport.calls.count == 1)
  }

  @Test func exactBytesAndGuardedRetry() async throws {
    let counter = FilesCallCounter()
    let text = "e\u{301}\r\n"
    let transport = FilesScriptedTransport { call in
      if call.path == "v1/files/write" {
        if counter.next() == 2 { throw HTTPFailure(status: 503) }
        return .object(["path": .string("/w/item"), "size": .number(5), "mtime_ms": .number(2)])
      }
      if counter.next() > 1 { throw URLError(.notConnectedToInternet) }
      return FilesFixtures.file("/w/item", content: "é\r\n", mtime: 1)
    }
    let model = await editing(transport)
    await model.save()
    #expect(transport.calls.count == 1)
    model.updateDraft(text)
    #expect(model.canSave && model.isDirty)
    await model.save()
    #expect(model.saveFailure?.status == 503 && model.canSave)
    await model.save()
    let writes = transport.calls.filter { $0.path == "v1/files/write" }
    try #require(writes.count == 2)
    #expect(writes[0] == writes[1])
    #expect(writes[1].body?["content"].string?.utf8.elementsEqual(text.utf8) == true)
    #expect(model.reloadFailure != nil && !model.isEditable)
    #expect(model.file?.content.utf8.elementsEqual(text.utf8) == true)
    #expect(model.file?.mtimeMs == 2 && model.file?.digest == nil)
  }

  @Test func failedReloadCannotDiscardOrRebaseADirtyDraft() async {
    let counter = FilesCallCounter()
    let transport = FilesScriptedTransport { _ in
      if counter.next() == 1 { return FilesFixtures.file("/w/item") }
      throw HTTPFailure(status: 404)
    }
    let model = await editing(transport)
    let base = model.editBase
    model.updateDraft("mine")
    model.observeRemovedFromListing()
    model.requestEdit()
    model.invalidate()
    model.load()
    await model.save()
    #expect(transport.calls.count == 1 && model.saveBlock != nil && !model.canSave)
    model.requestReload()
    model.confirmDiscard()
    model.updateDraft("unexpected")
    await model.settle()
    #expect(model.draft == "mine" && model.editBase == base && model.isDirty)
    #expect(model.reloadFailure?.status == 404 && !model.canSave)
    model.requestReload()
    #expect(model.discardIntent == .reload)
    model.keepEditing()
    #expect(transport.calls.count == 2)
  }

  @Test func missingRevisionOrPermissionCannotWrite() async {
    for field in ["digest", "mtime_ms", "can_edit", "content"] {
      let transport = FilesScriptedTransport { _ in
        guard case .object(var json) = FilesFixtures.file("/w/item", content: "") else { return .null }
        json[field] = nil
        return .object(json)
      }
      let model = await editing(transport)
      #expect(!model.isEditing && !model.canSave)
      model.updateDraft("unsafe")
      await model.save()
      #expect(transport.calls.count == 1)
    }
  }

  @Test func byteLimitAndPrivacyDenialKeepDraft() async {
    let transport = FilesScriptedTransport { call in
      if call.path == "v1/files/write" {
        throw FilesFixtures.httpFailure(403, detail: "Blocked by privacy rules: sensitive")
      }
      return FilesFixtures.file("/w/item")
    }
    let model = await editing(transport)
    let max = String(repeating: "é", count: FilesService.maxEditBytes / 2)
    model.updateDraft(max + "!")
    #expect(!model.canSave && model.saveBlock?.contains("1 MiB") == true)
    await model.save()
    #expect(transport.calls.count == 1)
    model.updateDraft(max)
    #expect(model.canSave)
    await model.save()
    #expect(model.saveBlock == "Saving is blocked by privacy rules.")
    #expect(!model.canSave && model.draft == max)
    await model.save()
    #expect(transport.calls.count == 2)
  }

  @Test func pendingWriteIsSingleFlightAndCannotBeDiscarded() async {
    let gate = AsyncStream<Void>.makeStream()
    let writes = FilesCallCounter()
    let transport = FilesScriptedTransport { call in
      if call.path == "v1/files/write" {
        if writes.next() == 1 { for await _ in gate.stream { break } }
        throw HTTPFailure(status: 500)
      }
      return FilesFixtures.file("/w/item")
    }
    let model = await editing(transport)
    model.updateDraft("mine")
    let save = Task { await model.save() }
    await filesEventually { model.isSaving && transport.calls.count == 2 }
    model.requestReload()
    model.requestCancel()
    model.cancelEdit()
    model.invalidate()
    model.updateDraft("lost")
    model.requestEdit()
    #expect(model.discardIntent == nil && !model.canSave && model.draft == "mine")
    await model.save()
    gate.continuation.finish()
    await save.value
    #expect(transport.calls.count == 2 && model.draft == "mine" && model.canSave)
  }

  @Test func changedFileAndBadWriteAcknowledgmentNeverLoseText() async {
    let transport = FilesScriptedTransport { call in
      if call.path == "v1/files/write" {
        return .object(["path": .string("/w/other"), "size": .number(4), "mtime_ms": .number(5)])
      }
      return FilesFixtures.file("/w/item")
    }
    let model = await editing(transport)
    model.updateDraft("mine")
    await model.save()
    #expect(model.saveFailure?.kind == .invalidResponse && model.draft == "mine")
    model.observeListing(size: 42)
    #expect(!model.canSave && !model.isEditable && model.saveBlock != nil)
    await model.save()
    #expect(transport.calls.count == 2 && model.draft == "mine")
  }

  @Test func previewFormats() {
    let service = FilesService(transport: FilesScriptedTransport { _ in .null })
    #expect(
      FileDocumentModel(target: FileTarget(path: "/w/a.csv"), service: service).previewFormat
        == .csv)
    #expect(
      FileDocumentModel(target: FileTarget(path: "/w/a.TSV"), service: service).previewFormat
        == .tsv)
    let html = FileDocumentModel(target: FileTarget(path: "/w/a.htm"), service: service)
    #expect(html.previewFormat == .html)
    #expect(html.showSource)
    #expect(
      FileDocumentModel(target: FileTarget(path: "/w/Diagram.SVG"), service: service).previewFormat
        == .svg)
    #expect(
      FileDocumentModel(target: FileTarget(path: "/w/sequence.mmd"), service: service).previewFormat
        == .mermaid)
  }
}

final class FilesCallCounter: @unchecked Sendable {
  private let lock = NSLock()
  private var count = 0
  func next() -> Int {
    lock.withLock {
      count += 1
      return count
    }
  }
}
