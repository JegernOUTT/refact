import Foundation
import Testing

@testable import RefactKit

@MainActor
struct FilesExplorerStoreTests {
  let root = FilesVariant.tree(path: nil)!

  private func makeStore(
    transport: FilesScriptedTransport = FilesScriptedTransport { _ in .null }
  ) -> (FilesExplorerStore, FilesScriptedLive) {
    let live = FilesScriptedLive()
    let store = FilesExplorerStore(
      service: FilesService(transport: transport, browseTimeout: .seconds(2)), live: live,
      defaults: nil, debounce: .zero)
    return (store, live)
  }

  private func dirs(_ paths: [String]) -> JSON {
    FilesFixtures.listing("", paths.map { FilesFixtures.entry($0, kind: "dir", size: nil) })
  }

  private func loadRoots(_ store: FilesExplorerStore, _ live: FilesScriptedLive, _ roots: [String]) async {
    store.start()
    live.send(root, .snapshot(dirs(roots)))
    await filesEventually { store.projectListing.loaded }
  }

  @Test func transientUnavailableKeepsTheSubscriptionUntilASnapshot() async {
    let (store, live) = makeStore()
    store.start()
    #expect(live.subscribed == [root])
    live.send(root, .unavailable(code: "unavailable", message: nil))
    await filesEventually { store.projectListing.failure != nil }
    #expect(!store.projectListing.loaded)
    live.send(root, .snapshot(dirs(["/w/a", "/w/b"])))
    await filesEventually { store.projectListing.loaded }
    #expect(store.projectListing.failure == nil && !store.projectListing.stale)
    #expect(store.projectRoots == ["/w/a", "/w/b"])
    #expect(live.subscribed == [root])
  }

  @Test func singleRootAutoExpandsAndLoadsLazily() async {
    let (store, live) = makeStore()
    await loadRoots(store, live, ["/w/project"])
    let variant = FilesVariant.tree(path: "/w/project")
    #expect(store.expanded == ["/w/project"])
    #expect(live.subscribed.last == variant)
    #expect(store.rows.map(\.id).contains("\u{0}status:/w/project"))
    live.send(variant, .snapshot(FilesFixtures.listing("/w/project", [
      FilesFixtures.entry("/w/project/src", kind: "dir", size: nil), FilesFixtures.entry("/w/project/b.txt"),
      FilesFixtures.entry("/w/project/a.log", ignored: true),
    ])))
    await filesEventually { store.children["/w/project"] != nil }
    #expect(store.rows.compactMap(\.visibleEntry).map(\.entry.name) == ["project", "src", "b.txt"])
    store.showIgnored = true
    #expect(store.rows.compactMap(\.visibleEntry).map(\.entry.name) == ["project", "src", "a.log", "b.txt"])
  }

  @Test func collapseCancelsAndExpandResubscribes() async {
    let (store, live) = makeStore()
    await loadRoots(store, live, ["/w/a", "/w/b"])
    #expect(store.expanded.isEmpty)
    store.toggle("/w/a")
    let variant = FilesVariant.tree(path: "/w/a")!
    #expect(live.subscribed.last == variant)
    store.toggle("/w/a")
    await filesEventually { live.terminated.contains(variant) }
    store.toggle("/w/a")
    #expect(live.subscribed.filter { $0 == variant }.count == 2)
  }

  @Test func deniedDirectoryDropsDataAndExplainsAccess() async {
    let (store, live) = makeStore()
    await loadRoots(store, live, ["/w/a", "/w/b"])
    store.expand("/w/a")
    let variant = FilesVariant.tree(path: "/w/a")
    live.send(variant, .snapshot(FilesFixtures.listing("/w/a", [FilesFixtures.entry("/w/a/x")])))
    await filesEventually { store.children["/w/a"] != nil }
    live.fail(variant, FilesFailure(kind: .denied("revoked")))
    await filesEventually { store.children["/w/a"] == nil }
    #expect(store.statuses["/w/a"]?.error == "Directory is outside readable project directories")
    store.retryDirectory("/w/a")
    #expect(live.subscribed.filter { $0 == variant }.count == 2)
  }

  @Test func unavailableAfterDataKeepsStaleEntries() async {
    let (store, live) = makeStore()
    await loadRoots(store, live, ["/w/a", "/w/b"])
    store.expand("/w/a")
    let variant = FilesVariant.tree(path: "/w/a")
    live.send(variant, .unavailable(code: "unavailable", message: nil))
    await filesEventually { store.statuses["/w/a"]?.waiting == true }
    live.send(variant, .snapshot(FilesFixtures.listing("/w/a", [FilesFixtures.entry("/w/a/x")])))
    await filesEventually { store.children["/w/a"] != nil }
    live.send(variant, .unavailable(code: "unavailable", message: nil))
    await filesEventually { store.statuses["/w/a"]?.stale == true }
    #expect(store.children["/w/a"]?.count == 1)
    live.send(variant, .snapshot(FilesFixtures.listing("/w/a", [FilesFixtures.entry("/w/a/x"), FilesFixtures.entry("/w/a/y")])))
    await filesEventually { store.children["/w/a"]?.count == 2 }
    #expect(store.statuses["/w/a"] == FilesDirectoryStatus())
  }

  @Test func searchSubscribesDebouncedVariantAndActivatesResults() async {
    let (store, live) = makeStore()
    await loadRoots(store, live, ["/w"])
    store.searchText = " main "
    let query = FilesSearchQuery(q: "main", root: nil, limit: 200, sort: .name, direction: .asc, showIgnored: false)
    let variant = FilesVariant.search(query)!
    await filesEventually { live.subscribed.contains(variant) }
    #expect(store.searchStatus == "Searching project…")
    live.send(variant, .snapshot(.object([
      "entries": .array([FilesFixtures.entry("/w/src", kind: "dir", size: nil), FilesFixtures.entry("/w/main.rs")]),
      "truncated": .bool(false), "index_state": .string("ready"), "complete": .bool(true),
    ])))
    await filesEventually { store.searchResults != nil }
    #expect(store.searchStatus == "2 results")
    live.send(variant, .unavailable(code: "unavailable", message: nil))
    await filesEventually { store.searchFailure != nil }
    #expect(store.searchResults?.entries.count == 2)
    #expect(store.searchStatus.contains("Refresh failed; showing previous results"))
    store.activateSearchResult(store.searchResults!.entries[1])
    #expect(store.openTarget == FileTarget(path: "/w/main.rs", manual: false))
    store.activateSearchResult(store.searchResults!.entries[0])
    #expect(store.context == .browse(path: "/w/src", project: true))
    #expect(store.searchText.isEmpty)
    #expect(live.subscribed.last == FilesVariant.tree(path: "/w/src"))
  }

  @Test func manualBrowseUsesHttpAndOpensFilesManually() async {
    let transport = FilesScriptedTransport { call in
      let path = call.body?["path"].string ?? ""
      return FilesFixtures.listing(path, [FilesFixtures.entry(path + "/sub", kind: "dir", size: nil), FilesFixtures.entry(path + "/notes.txt")])
    }
    let (store, live) = makeStore(transport: transport)
    await loadRoots(store, live, ["/w/a", "/w/b"])
    #expect(store.browse(input: "relative") != nil)
    #expect(store.browse(input: "/tmp/ext") == nil)
    await filesEventually { store.browseListing.loaded }
    #expect(store.rows.compactMap(\.visibleEntry).map(\.entry.name) == ["sub", "notes.txt"])
    store.toggle("/tmp/ext/sub")
    await filesEventually { store.children["/tmp/ext/sub"] != nil }
    #expect(transport.calls.map { $0.body?["path"].string } == ["/tmp/ext", "/tmp/ext/sub"])
    store.activate(FilesEntry(name: "notes.txt", path: "/tmp/ext/notes.txt", kind: .file))
    #expect(store.openTarget == FileTarget(path: "/tmp/ext/notes.txt", manual: true))
    #expect(store.browseParent == "/tmp")
    store.exitBrowse()
    #expect(store.context == .project)
  }

  @Test func openingAProjectFileExpandsItsAncestors() async {
    let (store, live) = makeStore()
    await loadRoots(store, live, ["/w/a", "/w/b"])
    store.open(path: "/w/b/src/x.rs")
    #expect(store.expanded == ["/w/b", "/w/b/src"])
    #expect(store.openTarget?.manual == false)
    store.open(path: "/elsewhere/y.rs")
    #expect(store.openTarget?.manual == true)
  }

  @Test func cancelledAndRejectedLinksNeverResolveAsOpen() async {
    let (store, live) = makeStore()
    store.start()
    var results: [Bool] = []
    store.openLink("/w/project/src/a.rs") { results.append($0) }
    store.cancelPendingLink()
    store.openLink("/outside/b.rs") { results.append($0) }
    #expect(results.isEmpty)
    live.send(root, .snapshot(dirs(["/w/project"])))
    await filesEventually { !results.isEmpty }
    #expect(results == [false] && store.openTarget == nil)
    store.openLink("/w/project/src/a.rs") { results.append($0) }
    await filesEventually { results.count == 2 }
    #expect(results == [false, true] && store.openTarget?.path == "/w/project/src/a.rs")
  }

  @Test func pinRechecksTheDocumentWithoutOverwritingDrafts() async {
    actor Reads {
      var count = 0
      func next() throws -> JSON {
        count += 1
        if count == 3 { throw HTTPFailure(status: 503) }
        if count > 3 { throw HTTPFailure(status: 404) }
        return FilesFixtures.file("/w/item.txt", content: count == 1 ? "before" : "edited")
      }
    }
    let reads = Reads()
    let transport = FilesScriptedTransport { _ in try await reads.next() }
    let (store, live) = makeStore(transport: transport)
    await loadRoots(store, live, ["/w"])
    let doc = store.document(for: FileTarget(path: "/w/item.txt"))
    var keep = [Bool]()
    func reveal() async {
      store.openLink("/w/item.txt") { keep.append($0) }
      await doc.settle()
    }
    await reveal()
    #expect(doc.file?.content == "before")
    doc.requestEdit()
    doc.updateDraft("unsaved")
    await reveal()
    #expect(doc.draft == "unsaved" && transport.calls.count == 1)
    doc.cancelEdit()
    await reveal()
    #expect(doc.file?.content == "edited")
    await reveal()
    #expect(doc.loadFailure?.status == 503 && doc.file == nil)
    await reveal()
    #expect(doc.loadFailure?.status == 404 && keep == [true, true, true, true, false])
  }

  @Test func linksOpenOnlyInsideProjectRoots() async {
    let (store, live) = makeStore()
    store.start()
    store.openLink("/w/project/src/a.rs")
    #expect(store.openTarget == nil)
    live.send(root, .snapshot(dirs(["/w/project", "/w/other"])))
    await filesEventually { store.openTarget != nil }
    #expect(store.openTarget == FileTarget(path: "/w/project/src/a.rs", manual: false))
    store.closeFile()
    store.openLink("/w/project/../secret.txt")
    #expect(store.openTarget == nil)
    #expect(store.linkNotice != nil)
    store.openLink("/etc/hosts")
    #expect(store.openTarget == nil)
  }

  @Test func stopThenStartRestoresSubscriptionsAndState() async {
    let (store, live) = makeStore()
    await loadRoots(store, live, ["/w/a", "/w/b"])
    store.expand("/w/a")
    let dir = FilesVariant.tree(path: "/w/a")!
    live.send(dir, .snapshot(FilesFixtures.listing("/w/a", [FilesFixtures.entry("/w/a/x")])))
    await filesEventually { store.children["/w/a"] != nil }
    store.searchText = "x"
    let search = FilesVariant.search(FilesSearchQuery(q: "x", root: nil, limit: 200, sort: .name, direction: .asc, showIgnored: false))!
    await filesEventually { live.subscribed.contains(search) }
    store.stop()
    #expect(!store.isStarted)
    let before = live.subscribed.count
    store.start()
    let resumed = Array(live.subscribed.dropFirst(before))
    #expect(Set(resumed) == Set([root, dir, search]))
    #expect(store.children["/w/a"]?.count == 1)
    #expect(store.searchText == "x")
  }

  @Test(arguments: [true, false])
  func liveTruncationIsNotDeletion(browseRoot: Bool) async {
    let transport = FilesScriptedTransport { _ in FilesFixtures.file("/w/item") }
    let (store, live) = makeStore(transport: transport)
    await loadRoots(store, live, ["/w"])
    if browseRoot { store.browse(path: "/w", project: true) }
    let document = store.document(for: FileTarget(path: "/w/item"))
    document.load()
    await document.settle()
    document.requestEdit()
    document.updateDraft("draft")
    let variant = FilesVariant.tree(path: "/w")
    live.send(variant, .snapshot(FilesFixtures.listing("/w", [], truncated: true)))
    await filesEventually {
      browseRoot ? store.browseListing.truncated : store.statuses["/w"]?.truncated == true
    }
    #expect(document.staleness == nil && document.canSave)
    live.send(variant, .snapshot(FilesFixtures.listing("/w", [])))
    await filesEventually { document.staleness == .removedFromListing }
    await document.save()
    #expect(!document.canSave && document.draft == "draft" && transport.calls.count == 1)
    live.send(variant, .snapshot(FilesFixtures.listing("/w", [
      FilesFixtures.entry("/w/item", size: 99),
    ], truncated: true)))
    await filesEventually { document.staleness == .changedOnDisk }
    #expect(!document.canSave && document.saveBlock != nil)
    store.stop()
  }

  @Test func resetIsNotACompleteEmptyFolder() async {
    let (store, live) = makeStore(transport: FilesScriptedTransport { _ in FilesFixtures.file("/w/a") })
    store.browse(path: "/w", project: true)
    let document = store.document(for: FileTarget(path: "/w/a"))
    document.load()
    await document.settle()
    let variant = FilesVariant.tree(path: "/w")
    live.send(variant, .snapshot(FilesFixtures.listing("/w", [FilesFixtures.entry("/w/a")])))
    await filesEventually { store.browseListing.loaded }
    live.send(variant, .reset)
    await filesEventually { !store.browseListing.loaded }
    #expect(document.staleness == nil)
  }

  @Test(arguments: [true, false])
  func manualTruncationIsNotDeletion(browseRoot: Bool) async {
    let counter = FilesCallCounter()
    let transport = FilesScriptedTransport { call in
      if call.path == "v1/files/open" { return FilesFixtures.file("/w/sub/item") }
      if call.body?["path"].string == "/w" {
        return FilesFixtures.listing("/w", [FilesFixtures.entry("/w/sub", kind: "dir", size: nil)])
      }
      return FilesFixtures.listing("/w/sub", [], truncated: counter.next() == 1)
    }
    let (store, _) = makeStore(transport: transport)
    let document = store.document(for: FileTarget(path: "/w/sub/item", manual: true))
    document.load()
    await document.settle()
    document.requestEdit()
    document.updateDraft("draft")
    store.browse(path: browseRoot ? "/w/sub" : "/w", project: false)
    if !browseRoot { store.expand("/w/sub") }
    await filesEventually {
      browseRoot ? store.browseListing.truncated : store.statuses["/w/sub"]?.truncated == true
    }
    #expect(document.canSave && document.staleness == nil)
    store.refresh()
    await filesEventually { document.staleness == .removedFromListing }
    #expect(!document.canSave && document.draft == "draft")
  }

  @Test func dirtyDraftRemainsReachableAfterBackAndEvictionPressure() async {
    let target = FileTarget(path: "/w/é", manual: true)
    let (store, _) = makeStore(transport: FilesScriptedTransport { _ in FilesFixtures.file(target.path) })
    store.open(path: target.path, manual: true)
    let doc = store.document(for: target)
    doc.load()
    await doc.settle()
    doc.requestEdit()
    doc.updateDraft("draft")
    doc.observeRemovedFromListing()
    store.closeFile()
    for i in 0...FilesExplorerStore.documentCacheLimit {
      _ = store.document(for: FileTarget(path: "/w/other-\(i)"))
    }
    #expect(store.backgroundDrafts == [target])
    #expect(store.document(for: FileTarget(path: "/w/e\u{301}", manual: true)) !== doc)
    #expect(store.document(for: FileTarget(path: target.path)) !== doc)
    #expect(store.open(input: target.path) == nil)
    #expect(store.document(for: target) === doc && doc.draft == "draft")
    #expect(store.backgroundDrafts.isEmpty)
  }

  @Test func keyboardNavigationMatchesWebTree() async {
    let (store, live) = makeStore()
    await loadRoots(store, live, ["/w/a", "/w/b"])
    store.handle(.down)
    #expect(store.selectedPath == "/w/a")
    store.handle(.right)
    #expect(store.expanded.contains("/w/a"))
    live.send(FilesVariant.tree(path: "/w/a"), .snapshot(FilesFixtures.listing("/w/a", [FilesFixtures.entry("/w/a/x")])))
    await filesEventually { store.children["/w/a"] != nil }
    store.handle(.right)
    #expect(store.selectedPath == "/w/a/x")
    store.handle(.left)
    #expect(store.selectedPath == "/w/a")
    store.handle(.left)
    #expect(!store.expanded.contains("/w/a"))
  }
}
