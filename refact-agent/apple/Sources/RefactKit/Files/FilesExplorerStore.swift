import Foundation

struct FileTarget: Hashable, Sendable, Identifiable {
  var path: String
  /// Opened outside the live project tree: read through `v1/files/open`, edit only if allowed.
  var manual: Bool
  var line: Int?

  init(path: String, manual: Bool = false, line: Int? = nil) {
    self.path = path
    self.manual = manual
    self.line = line
  }

  // Two paths on the worker can differ only in Unicode normalization.
  var id: String { (manual ? "manual:" : "project:") + Data(path.utf8).base64EncodedString() }
}

/// State behind `FilesView`: the explorer tree, search, browse context and open documents.
/// Mirrors web `FilesPanel`, `FileTree` and `filesPanelSlice`.
@MainActor
final class FilesExplorerStore: ObservableObject {
  enum Context: Equatable, Sendable {
    case project
    /// `project == true`: a folder reached from project search, still live over the bus.
    /// Otherwise an explicit absolute folder read through `v1/files/browse`.
    case browse(path: String, project: Bool)

    var browsePath: String? {
      if case .browse(let path, _) = self { return path }
      return nil
    }

    var isLive: Bool {
      if case .browse(_, let project) = self { return project }
      return true
    }
  }

  struct Listing: Equatable {
    var entries: [FilesEntry] = []
    var loaded = false
    var truncated = false
    var refreshing = false
    var failure: FilesFailure?
    /// Previous entries still shown after a refresh failure or a stopped feed.
    var stale = false
  }

  nonisolated static let searchLimit = 200
  nonisolated static let searchDebounce: Duration = .milliseconds(250)
  nonisolated static let documentCacheLimit = 8

  let service: FilesService
  let live: FilesLiveSource
  private let defaults: UserDefaults?
  private let defaultsKey: String
  private let debounce: Duration

  @Published private(set) var projectListing = Listing()
  @Published private(set) var browseListing = Listing()
  @Published private(set) var context: Context = .project
  @Published private(set) var children: [String: [FilesEntry]] = [:]
  @Published private(set) var statuses: [String: FilesDirectoryStatus] = [:]
  @Published private(set) var expanded: Set<String> = []
  @Published private(set) var rows: [FilesTreeRow] = []
  @Published var selectedPath: String?
  @Published private(set) var openTarget: FileTarget?
  /// Why a link passed to `openLink` was not opened.
  @Published private(set) var linkNotice: String?

  @Published var showIgnored: Bool {
    didSet {
      guard showIgnored != oldValue else { return }
      defaults?.set(showIgnored, forKey: defaultsKey)
      rebuildRows()
      restartSearchIfActive()
    }
  }
  @Published var sort: FilesSort = .name {
    didSet {
      guard sort != oldValue else { return }
      rebuildRows()
      restartSearchIfActive()
    }
  }
  @Published var direction: FilesDirection = .asc {
    didSet {
      guard direction != oldValue else { return }
      rebuildRows()
      restartSearchIfActive()
    }
  }

  // Search
  @Published var searchText = "" {
    didSet { if searchText != oldValue { scheduleSearch() } }
  }
  /// `nil` searches all project roots.
  @Published var searchRoot: String? {
    didSet { if searchRoot != oldValue { restartSearchIfActive() } }
  }
  @Published private(set) var searchResults: FilesSearchResults?
  @Published private(set) var searchFailure: FilesFailure?
  @Published private(set) var searchPending = false
  @Published private(set) var activeSearch: FilesSearchQuery?

  private var subscriptions: [String: Task<Void, Never>] = [:]
  private var directoryKeys: [String: String] = [:]
  private var browseKey: String?
  private var searchKey: String?
  private var searchVariant: String?
  private var searchDebounceTask: Task<Void, Never>?
  private var manualLoads: [String: Task<Void, Never>] = [:]
  private var generation = 0
  private var autoExpandedSingleRoot = false
  private var started = false
  private var pendingLink: String?
  private var pendingResult: ((Bool) -> Void)?
  private var documents: [String: FileDocumentModel] = [:]
  private var documentOrder: [String] = []

  init(
    service: FilesService, live: FilesLiveSource, defaults: UserDefaults? = .standard,
    scope: String = "", debounce: Duration = FilesExplorerStore.searchDebounce
  ) {
    self.service = service
    self.live = live
    self.defaults = defaults
    self.defaultsKey = "refact.files.showIgnored." + scope
    self.debounce = debounce
    self.showIgnored = defaults?.bool(forKey: "refact.files.showIgnored." + scope) ?? false
  }

  convenience init(api: APIClient, bus: EventBus) {
    self.init(
      service: FilesService(transport: api), live: FilesBusSource(bus: bus),
      scope: api.baseURL.absoluteString)
  }

  deinit {
    for task in subscriptions.values { task.cancel() }
    for task in manualLoads.values { task.cancel() }
    searchDebounceTask?.cancel()
  }

  // MARK: Lifecycle

  /// Starts or resumes live updates. After `stop()` this re-subscribes the project roots, the
  /// browsed folder, every expanded folder and the active search, keeping the data already shown.
  func start() {
    guard !started else { return }
    started = true
    if projectListing.loaded { projectListing.refreshing = true }
    subscribeProjectRoots()
    switch context {
    case .project:
      break
    case .browse(let path, let project):
      if project {
        subscribeBrowseRoot(path, reset: false)
      } else if !browseListing.loaded || browseListing.refreshing {
        loadManualRoot(path)
      }
    }
    for path in expanded.sorted() {
      if context.isLive {
        startDirectory(path, force: true)
      } else if children[path] == nil || statuses[path]?.loading == true {
        loadManualDirectory(path)
      }
    }
    if let variant = searchVariant {
      subscribeSearch(variant: variant)
    } else if isSearching {
      scheduleSearch()
    }
    rebuildRows()
  }

  /// Suspends live updates and in-flight loads without discarding state.
  func stop() {
    guard started else { return }
    started = false
    cancelPendingLink()
    for task in subscriptions.values { task.cancel() }
    subscriptions.removeAll()
    directoryKeys.removeAll()
    browseKey = nil
    searchKey = nil
    for task in manualLoads.values { task.cancel() }
    manualLoads.removeAll()
    searchDebounceTask?.cancel()
    searchDebounceTask = nil
    if browseListing.refreshing { browseListing.refreshing = false }
  }

  var isStarted: Bool { started }

  // MARK: Derived state

  var projectRoots: [String] { projectListing.entries.map(\.path) }

  /// Listing at the top of the visible tree.
  var rootListing: Listing {
    context == .project ? projectListing : browseListing
  }

  var isSearching: Bool { !searchText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty }

  var browseParent: String? {
    guard let path = context.browsePath, let parent = FilesPaths.parent(of: path),
      parent != path
    else { return nil }
    return parent
  }

  var searchStatus: String {
    guard let results = searchResults else {
      if searchFailure != nil { return "Search unavailable. Try again." }
      return "Searching project…"
    }
    var text = results.entries.count == 1 ? "1 result" : "\(results.entries.count) results"
    if results.mayBeIncomplete { text += " · Index \(results.indexState); results may be incomplete" }
    if searchFailure != nil { text += " · Refresh failed; showing previous results" }
    if results.truncated { text += " · Results truncated; refine your search" }
    if !results.truncated && !results.mayBeIncomplete && results.entries.isEmpty { text += " · No matches" }
    return text
  }

  var canRefreshSearch: Bool {
    activeSearch != nil
      && (searchFailure != nil || (searchResults?.mayBeIncomplete ?? false))
  }

  // MARK: Tree interaction

  func activate(_ entry: FilesEntry) {
    selectedPath = entry.path
    if entry.isDirectory {
      toggle(entry.path)
    } else {
      open(path: entry.path, manual: context.isLive ? nil : true)
    }
  }

  func toggle(_ path: String) {
    selectedPath = path
    if expanded.contains(path) { collapse(path) } else { expand(path) }
  }

  func expand(_ path: String) {
    guard !expanded.contains(path) else { return }
    expanded.insert(path)
    startDirectory(path)
    rebuildRows()
  }

  func collapse(_ path: String) {
    guard expanded.contains(path) else { return }
    expanded.remove(path)
    stopDirectory(path)
    rebuildRows()
  }

  func retryDirectory(_ path: String) {
    if context.isLive, let key = directoryKeys[path] {
      subscriptions[key]?.cancel()
      subscriptions[key] = nil
      directoryKeys[path] = nil
    }
    startDirectory(path, force: true)
    rebuildRows()
  }

  /// Reload the top-level listing: re-subscribe or refetch it and its expanded folders.
  func refresh() {
    switch context {
    case .project:
      if let variant = FilesVariant.tree(path: nil) {
        if subscriptions[variant] == nil { subscribeProjectRoots() } else { live.refresh(variant: variant) }
      }
      refreshExpanded()
    case .browse(let path, let project):
      if project, let key = browseKey, subscriptions[key] != nil {
        live.refresh(variant: key)
      } else if project {
        subscribeBrowseRoot(path)
      } else {
        loadManualRoot(path)
      }
      refreshExpanded()
    }
  }

  /// Keyboard navigation over visible rows, matching the web tree's arrow-key handling.
  enum Move { case up, down, left, right }

  func handle(_ move: Move) {
    let visible = rows.compactMap(\.visibleEntry)
    guard !visible.isEmpty else { return }
    guard let currentIndex = visible.firstIndex(where: { $0.entry.path == selectedPath }) else {
      selectedPath = visible[0].entry.path
      return
    }
    let index = currentIndex
    let current = visible[index].entry
    var next = index
    switch move {
    case .down: next = min(index + 1, visible.count - 1)
    case .up: next = max(index - 1, 0)
    case .right:
      if current.isDirectory && !expanded.contains(current.path) {
        expand(current.path)
      } else if current.isDirectory {
        next = min(index + 1, visible.count - 1)
      }
    case .left:
      if current.isDirectory && expanded.contains(current.path) {
        collapse(current.path)
      } else if let parent = FilesPaths.parent(of: current.path),
        let parentIndex = visible.firstIndex(where: { $0.entry.path == parent })
      {
        next = parentIndex
      }
    }
    if next != index { selectedPath = visible[next].entry.path }
  }

  // MARK: Browse

  func browse(path: String, project: Bool) {
    let next = Context.browse(path: path, project: project)
    guard next != context else { return }
    switchContext(to: next)
    searchText = ""
    if project { subscribeBrowseRoot(path) } else { loadManualRoot(path) }
  }

  /// Validates an absolute folder path typed by the user; returns an error message on failure.
  @discardableResult
  func browse(input: String) -> String? {
    switch FilesPaths.validateAbsolute(input, allowDirectory: true) {
    case .invalid(let message): return message
    case .ok(let path):
      browse(path: path, project: false)
      return nil
    }
  }

  func browseUp() {
    guard case .browse(_, let project) = context, let parent = browseParent else { return }
    browse(path: parent, project: project)
  }

  func exitBrowse() {
    guard context != .project else { return }
    switchContext(to: .project)
    for path in expanded.sorted() { startDirectory(path) }
    rebuildRows()
  }

  // MARK: Files

  func open(path: String, manual: Bool? = nil, line: Int? = nil) {
    let roots = projectRoots
    let isManual =
      manual ?? (!roots.isEmpty && !FilesPaths.isPathWithinRoots(path, roots))
    cancelPendingLink()
    selectedPath = path
    openTarget = FileTarget(path: path, manual: isManual, line: line)
    if context == .project {
      for directory in FilesPaths.expandableAncestors(of: path, roots: roots) {
        if !expanded.contains(directory) {
          expanded.insert(directory)
          startDirectory(directory)
        }
      }
      rebuildRows()
    }
  }

  func cancelPendingLink() {
    pendingLink = nil
    pendingResult = nil
  }

  func openLink(_ path: String?, result: ((Bool) -> Void)? = nil) {
    guard let path, !path.isEmpty else { return }
    cancelPendingLink()
    switch FilesPaths.validateAbsolute(path) {
    case .invalid(let message):
      linkNotice = "Couldn't open the link: \(message)"
      result?(false)
    case .ok(let valid):
      pendingLink = valid
      pendingResult = result
      resolvePendingLink()
    }
  }

  func dismissLinkNotice() {
    linkNotice = nil
  }

  private func resolvePendingLink() {
    guard let path = pendingLink, projectListing.loaded, !projectListing.stale,
      !projectListing.refreshing else { return }
    let result = pendingResult
    cancelPendingLink()
    guard !FilesPaths.hasDotSegments(path), FilesPaths.isPathWithinRoots(path, projectRoots) else {
      linkNotice = projectListing.truncated
        ? "Project roots are truncated. Couldn’t verify this link. Refresh or open by path."
        : "\(FilesPaths.basename(path)) is outside the project and was not opened."
      result?(false)
      return
    }
    linkNotice = nil
    if context != .project { exitBrowse() }
    clearSearch()
    open(path: path, manual: false)
    guard let result, let target = openTarget else { return }
    let document = document(for: target)
    guard !document.isDirty, !document.busy else { result(true); return }
    document.cancelEdit()
    document.invalidate()
    document.load { failure in result(failure?.status != 404) }
  }

  /// Validates an absolute file path typed by the user; returns an error message on failure.
  @discardableResult
  func open(input: String) -> String? {
    switch FilesPaths.validateAbsolute(input) {
    case .invalid(let message): return message
    case .ok(let path):
      let cached = documents[FileTarget(path: path, manual: true).id]
      cached?.invalidate()
      open(path: path, manual: true)
      cached?.loadIfNeeded()
      return nil
    }
  }

  func closeFile() {
    cancelPendingLink()
    openTarget = nil
  }

  func document(for target: FileTarget) -> FileDocumentModel {
    if let existing = documents[target.id] {
      documentOrder.removeAll { $0 == target.id }
      documentOrder.append(target.id)
      return existing
    }
    let model = FileDocumentModel(target: target, service: service)
    model.onDirtyChange = { [weak self] in self?.objectWillChange.send() }
    documents[target.id] = model
    documentOrder.append(target.id)
    evictDocuments()
    return model
  }

  var openDocumentCount: Int { documents.count }

  var backgroundDrafts: [FileTarget] {
    documentOrder.reversed().compactMap { id in
      guard id != openTarget?.id, let document = documents[id], document.isDirty else { return nil }
      return document.target
    }
  }

  // MARK: Search

  func activateSearchResult(_ entry: FilesEntry) {
    selectedPath = entry.path
    if entry.isDirectory {
      browse(path: entry.path, project: true)
    } else {
      open(path: entry.path)
    }
  }

  func clearSearch() {
    searchText = ""
  }

  func refreshSearch() {
    guard let variant = searchVariant else {
      restartSearchIfActive()
      return
    }
    if subscriptions[variant] == nil {
      subscribeSearch(variant: variant)
    } else {
      live.refresh(variant: variant)
    }
  }

  private func scheduleSearch() {
    searchDebounceTask?.cancel()
    let trimmed = searchText.trimmingCharacters(in: .whitespacesAndNewlines)
    guard !trimmed.isEmpty else {
      endSearch()
      return
    }
    if activeSearch?.q != trimmed { searchPending = true }
    let delay = debounce
    searchDebounceTask = Task { @MainActor [weak self] in
      if delay > .zero {
        try? await Task.sleep(for: delay)
      }
      guard !Task.isCancelled, let self else { return }
      self.beginSearch(trimmed)
    }
  }

  private func restartSearchIfActive() {
    guard let query = activeSearch else { return }
    beginSearch(query.q)
  }

  private func beginSearch(_ text: String) {
    let roots = projectRoots
    let root = searchRoot.flatMap { projectListing.truncated || roots.contains($0) ? $0 : nil }
    let query = FilesSearchQuery(
      q: text, root: root, limit: Self.searchLimit, sort: sort, direction: direction,
      showIgnored: showIgnored)
    guard query != activeSearch || searchVariant == nil else {
      searchPending = searchResults == nil && searchFailure == nil
      return
    }
    cancelSearchSubscription()
    activeSearch = query
    searchResults = nil
    searchFailure = nil
    guard let variant = FilesVariant.search(query) else {
      searchPending = false
      searchFailure = FilesFailure(
        kind: .unavailable("invalid_scope"), detail: "The search is too long.")
      return
    }
    searchPending = true
    searchVariant = variant
    subscribeSearch(variant: variant)
  }

  private func subscribeSearch(variant: String) {
    searchKey = variant
    let generation = self.generation
    subscribe(variant) { [weak self] event in
      guard let self, self.searchVariant == variant, self.generation == generation else { return }
      self.applySearch(event)
    }
  }

  private func applySearch(_ outcome: FeedOutcome) {
    switch outcome {
    case .event(.snapshot(let json)):
      do {
        searchResults = try FilesSearchResults(json)
        searchFailure = nil
      } catch {
        searchFailure = FilesFailure.from(error)
      }
      searchPending = false
    case .event(.refreshing):
      searchPending = searchResults == nil
    case .event(.reset):
      searchResults = nil
      searchFailure = nil
      searchPending = true
    case .event(.unavailable(let code, let message)):
      searchFailure = FilesFailure(kind: .unavailable(code), detail: message)
      searchPending = false
    case .failed(let failure):
      searchResults = nil
      searchFailure = failure
      searchPending = false
      if let variant = searchVariant { subscriptions[variant] = nil }
    case .finished:
      if searchResults == nil {
        searchFailure = FilesFailure(kind: .unavailable("stopped"), detail: "Live updates stopped.")
      }
      searchPending = false
      if let variant = searchVariant { subscriptions[variant] = nil }
    }
  }

  private func endSearch() {
    cancelSearchSubscription()
    activeSearch = nil
    searchResults = nil
    searchFailure = nil
    searchPending = false
  }

  private func cancelSearchSubscription() {
    if let variant = searchVariant {
      subscriptions[variant]?.cancel()
      subscriptions[variant] = nil
    }
    searchVariant = nil
    searchKey = nil
  }

  // MARK: Subscriptions

  enum FeedOutcome: Equatable {
    case event(FilesFeedEvent)
    case failed(FilesFailure)
    case finished
  }

  private func subscribe(_ variant: String, apply: @escaping @MainActor (FeedOutcome) -> Void) {
    subscriptions[variant]?.cancel()
    let stream = live.events(variant: variant)
    subscriptions[variant] = Task { @MainActor in
      do {
        for try await event in stream {
          if Task.isCancelled { return }
          apply(.event(event))
        }
        if !Task.isCancelled { apply(.finished) }
      } catch {
        if Task.isCancelled || error is CancellationError { return }
        apply(.failed(FilesFailure.from(error)))
      }
    }
  }

  private func subscribeProjectRoots() {
    guard let variant = FilesVariant.tree(path: nil) else { return }
    if !projectListing.loaded { projectListing.failure = nil }
    subscribe(variant) { [weak self] outcome in
      guard let self else { return }
      var listing = self.projectListing
      let snapshot = Self.apply(outcome, to: &listing)
      self.projectListing = listing
      if case .failed = outcome { self.subscriptions[variant] = nil }
      if case .finished = outcome { self.subscriptions[variant] = nil }
      if snapshot != nil { self.projectRootsChanged() }
      if self.context == .project { self.rebuildRows() }
      self.resolvePendingLink()
    }
  }

  private func projectRootsChanged() {
    if !autoExpandedSingleRoot, !projectListing.truncated, context == .project, expanded.isEmpty,
      projectListing.entries.count == 1, let root = projectListing.entries.first
    {
      autoExpandedSingleRoot = true
      expand(root.path)
    }
    if !projectListing.truncated, let root = searchRoot, !projectRoots.contains(root) { searchRoot = nil }
  }

  private func subscribeBrowseRoot(_ path: String, reset: Bool = true) {
    if reset { browseListing = Listing() }
    guard let variant = FilesVariant.tree(path: path) else {
      browseListing.failure = FilesFailure(
        kind: .unavailable("invalid_scope"), detail: "The file selector is too long.")
      rebuildRows()
      return
    }
    browseKey = variant
    let generation = self.generation
    subscribe(variant) { [weak self] outcome in
      guard let self, self.generation == generation else { return }
      var listing = self.browseListing
      let snapshot = Self.apply(outcome, to: &listing)
      self.browseListing = listing
      if case .failed = outcome { self.subscriptions[variant] = nil }
      if case .finished = outcome { self.subscriptions[variant] = nil }
      if let snapshot { self.observe(snapshot) }
      self.rebuildRows()
    }
    rebuildRows()
  }

  private func loadManualRoot(_ path: String) {
    if browseListing.loaded {
      browseListing.refreshing = true
    } else {
      browseListing = Listing(refreshing: true)
    }
    rebuildRows()
    let generation = self.generation
    let service = self.service
    manualLoads[""]?.cancel()
    manualLoads[""] = Task { @MainActor [weak self] in
      do {
        let listing = try await service.browse(path)
        guard let self, self.generation == generation, !Task.isCancelled else { return }
        self.browseListing = Listing(
          entries: listing.entries, loaded: true, truncated: listing.truncated)
        self.observe(listing)
      } catch {
        guard let self, self.generation == generation, !Task.isCancelled else { return }
        var failed = self.browseListing
        failed.refreshing = false
        failed.failure = FilesFailure.from(error)
        failed.stale = failed.loaded
        self.browseListing = failed
      }
      self?.rebuildRows()
    }
  }

  private func startDirectory(_ path: String, force: Bool = false) {
    if context.isLive {
      guard directoryKeys[path] == nil || force else { return }
      guard let variant = FilesVariant.tree(path: path) else {
        statuses[path] = FilesDirectoryStatus(error: "The file selector is too long.")
        return
      }
      directoryKeys[path] = variant
      var status = statuses[path] ?? FilesDirectoryStatus()
      status.loading = children[path] == nil
      if children[path] == nil { status.error = nil }
      statuses[path] = status
      let generation = self.generation
      subscribe(variant) { [weak self] outcome in
        guard let self, self.generation == generation, self.directoryKeys[path] == variant else {
          return
        }
        self.applyDirectory(path, outcome)
      }
    } else {
      guard force || children[path] == nil || statuses[path]?.stale == true else { return }
      loadManualDirectory(path)
    }
  }

  private func applyDirectory(_ path: String, _ outcome: FeedOutcome) {
    var status = statuses[path] ?? FilesDirectoryStatus()
    switch outcome {
    case .event(.snapshot(let json)):
      do {
        let listing = try FilesTreeListing(json)
        children[path] = listing.entries
        status = FilesDirectoryStatus(truncated: listing.truncated)
        observe(listing)
      } catch {
        status.loading = false
        status.error = FilesFailure.from(error).directoryMessage
        status.stale = children[path] != nil
      }
    case .event(.refreshing):
      status.loading = children[path] == nil
    case .event(.reset):
      children[path] = nil
      status = FilesDirectoryStatus(loading: true)
    case .event(.unavailable(let code, let message)):
      if children[path] == nil {
        // Transient before the first snapshot; the stream stays open and recovers.
        status = FilesDirectoryStatus(waiting: true)
      } else {
        let failure = FilesFailure(kind: .unavailable(code), detail: message)
        status.loading = false
        status.error = failure.directoryMessage
        status.stale = true
      }
    case .failed(let failure):
      children[path] = nil
      status = FilesDirectoryStatus(error: failure.directoryMessage)
      if let key = directoryKeys[path] { subscriptions[key] = nil }
      directoryKeys[path] = nil
    case .finished:
      status.loading = false
      status.error = "Live updates stopped"
      status.stale = children[path] != nil
      if let key = directoryKeys[path] { subscriptions[key] = nil }
      directoryKeys[path] = nil
    }
    statuses[path] = status
    rebuildRows()
  }

  private func stopDirectory(_ path: String) {
    if let key = directoryKeys.removeValue(forKey: path) {
      subscriptions[key]?.cancel()
      subscriptions[key] = nil
    }
    manualLoads[path]?.cancel()
    manualLoads[path] = nil
    if var status = statuses[path], status.loading {
      status.loading = false
      statuses[path] = status
    }
  }

  private func loadManualDirectory(_ path: String) {
    var status = statuses[path] ?? FilesDirectoryStatus()
    status.loading = children[path] == nil
    statuses[path] = status
    let generation = self.generation
    let service = self.service
    manualLoads[path]?.cancel()
    manualLoads[path] = Task { @MainActor [weak self] in
      do {
        let listing = try await service.browse(path)
        guard let self, self.generation == generation, !Task.isCancelled else { return }
        self.children[path] = listing.entries
        self.statuses[path] = FilesDirectoryStatus(truncated: listing.truncated)
        self.observe(listing)
      } catch {
        guard let self, self.generation == generation, !Task.isCancelled else { return }
        let failure = FilesFailure.from(error)
        self.statuses[path] = FilesDirectoryStatus(
          error: failure.directoryMessage, truncated: status.truncated, stale: self.children[path] != nil)
      }
      self?.manualLoads[path] = nil
      self?.rebuildRows()
    }
  }

  private func refreshExpanded() {
    for path in expanded {
      if context.isLive, let key = directoryKeys[path], subscriptions[key] != nil {
        live.refresh(variant: key)
      } else {
        startDirectory(path, force: true)
      }
    }
    rebuildRows()
  }

  private func switchContext(to next: Context) {
    generation += 1
    for (path, key) in directoryKeys {
      subscriptions[key]?.cancel()
      subscriptions[key] = nil
      _ = path
    }
    directoryKeys.removeAll()
    if let key = browseKey {
      subscriptions[key]?.cancel()
      subscriptions[key] = nil
      browseKey = nil
    }
    for task in manualLoads.values { task.cancel() }
    manualLoads.removeAll()
    if searchVariant != nil {
      cancelSearchSubscription()
      activeSearch = nil
    }
    context = next
    browseListing = Listing()
    children.removeAll()
    statuses.removeAll()
    expanded.removeAll()
    selectedPath = nil
    rebuildRows()
  }

  /// Only fresh snapshots provide evidence about documents. Reset, denial and failure don't.
  static func apply(_ outcome: FeedOutcome, to listing: inout Listing) -> FilesTreeListing? {
    switch outcome {
    case .event(.snapshot(let json)):
      do {
        let parsed = try FilesTreeListing(json)
        listing = Listing(entries: parsed.entries, loaded: true, truncated: parsed.truncated)
        return parsed
      } catch {
        listing.refreshing = false
        listing.failure = FilesFailure.from(error)
        listing.stale = listing.loaded
      }
    case .event(.refreshing):
      listing.refreshing = true
    case .event(.reset):
      listing = Listing()
    case .event(.unavailable(let code, let message)):
      listing.refreshing = false
      listing.failure = FilesFailure(kind: .unavailable(code), detail: message)
      listing.stale = listing.loaded
    case .failed(let failure):
      listing = Listing(failure: failure)
    case .finished:
      listing.refreshing = false
      if listing.loaded {
        listing.stale = true
        listing.failure = FilesFailure(kind: .unavailable("stopped"), detail: "Live updates stopped.")
      } else {
        listing.failure = FilesFailure(kind: .unavailable("stopped"), detail: "Live updates stopped.")
      }
    }
    return nil
  }

  // MARK: Rows and documents

  func rebuildRows() {
    let roots = rootListing.entries
    rows = FilesTreeModel.rows(
      roots: roots, expanded: expanded, children: children, statuses: statuses,
      showIgnored: showIgnored, sort: sort, direction: direction)
  }

  private func observe(_ listing: FilesTreeListing) {
    guard !documents.isEmpty, !listing.path.isEmpty else { return }
    let directory = FilesPaths.normalize(listing.path)
    let byPath = Dictionary(listing.entries.map { (Data($0.path.utf8), $0) },
                            uniquingKeysWith: { first, _ in first })
    for document in documents.values {
      guard let path = document.file?.path, let parent = FilesPaths.parent(of: path),
        parent.utf8.elementsEqual(directory.utf8) else { continue }
      if let entry = byPath[Data(path.utf8)] {
        if entry.isDirectory { document.observeRemovedFromListing() }
        else if let size = entry.size { document.observeListing(size: size) }
      } else if !listing.truncated {
        document.observeRemovedFromListing()
      }
    }
  }

  private func evictDocuments() {
    while documents.count > Self.documentCacheLimit {
      guard
        let victim = documentOrder.first(where: { id in
          id != openTarget?.id && documents[id]?.isDirty != true
        })
      else { return }
      documentOrder.removeAll { $0 == victim }
      documents[victim] = nil
    }
  }
}
