import Foundation

/// One open file: load, reload, stale detection and revision-guarded editing.
/// Mirrors web `FileViewer` (read/open, `can_edit`, draft, discard confirmation, 409 conflicts).
@MainActor
final class FileDocumentModel: ObservableObject, Identifiable {
  enum Phase: Equatable {
    case idle
    case loading
    case loaded
    case failed(FilesFailure)
  }

  enum Staleness: Equatable {
    /// A newer listing reports a different size than the loaded content.
    case changedOnDisk
    /// The file no longer appears in its folder listing.
    case removedFromListing
  }

  enum DiscardIntent: Equatable {
    case cancel
    case reload
  }

  enum SaveState: Equatable {
    case idle
    case saving
    case failed(FilesFailure)
  }

  enum PreviewFormat: String, Equatable {
    case markdown = "Markdown"
    case html = "HTML"
    case svg = "SVG"
    case mermaid = "Mermaid"

    var isDrawing: Bool { self == .svg || self == .mermaid }
    case csv = "CSV"
    case tsv = "TSV"
  }

  struct EditBase: Equatable {
    let mtimeMs: Int64
    let digest: String

    init?(_ file: FileContent) {
      guard let mtime = file.mtimeMs, mtime >= 0, let digest = file.digest,
        !digest.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return nil }
      self.mtimeMs = mtime
      self.digest = digest
    }
  }

  static let markdownLanguages: Set<String> = ["markdown", "md", "mdx"]

  let target: FileTarget
  private let service: FilesService
  private var loadTask: Task<Void, Never>?
  private var loadGeneration = 0

  @Published private(set) var phase: Phase = .idle
  @Published private(set) var file: FileContent?
  /// A reload is in flight while previous content stays visible.
  @Published private(set) var refreshing = false
  /// The last reload failed; `file` still shows the previous content.
  @Published private(set) var reloadFailure: FilesFailure?
  @Published private(set) var staleness: Staleness?
  var onDirtyChange: (() -> Void)?
  @Published private(set) var draft: String? {
    didSet {
      let dirty = draft.map { !$0.utf8.elementsEqual((file?.content ?? "").utf8) } ?? false
      if dirty != isDirty {
        isDirty = dirty
        onDirtyChange?()
      }
    }
  }
  private(set) var isDirty = false
  @Published private(set) var editBase: EditBase?
  @Published private(set) var saveState: SaveState = .idle
  @Published private(set) var discardIntent: DiscardIntent?
  @Published var showSource = false
  @Published private(set) var savedAt: Date?

  nonisolated var id: String { target.id }

  init(target: FileTarget, service: FilesService) {
    self.target = target
    self.service = service
    showSource = previewFormat == .html
  }

  deinit {
    loadTask?.cancel()
  }

  // MARK: Derived

  var name: String { FilesPaths.basename(target.path) }

  var canEdit: Bool { file?.canEdit == true }
  var needsRevision: Bool {
    guard let file, canEdit, !file.binary, !file.hasWorkbookData, !file.isPartial else { return false }
    return EditBase(file) == nil
  }
  var isEditable: Bool { editBlock == nil }
  var isEditing: Bool { draft != nil }
  var isSaving: Bool { saveState == .saving }
  var busy: Bool { refreshing || isSaving }

  var canSave: Bool {
    isEditing && isDirty && !busy && discardIntent == nil && saveBlock == nil
  }

  var saveBlock: String? {
    guard let draft else { return nil }
    if conflicted { return "Save conflict. Check for changes on disk or in another editor." }
    if let failure = saveFailure, failure.isAccessDenied || failure.status == 401 {
      return failure.isPrivacyBlocked ? failure.saveMessage : "You no longer have write access."
    }
    if saveFailure?.status == 413 { return "The server rejected the draft size. Shorten it before saving." }
    if draft.utf8.count > FilesService.maxEditBytes {
      return "Too large to save. Reduce the draft to 1 MiB or less."
    }
    if let editBlock { return editBlock }
    if editBase == nil { return "The original file version is unavailable." }
    return nil
  }

  var saveFailure: FilesFailure? {
    if case .failed(let failure) = saveState { return failure }
    return nil
  }

  var conflicted: Bool { saveFailure?.isConflict == true }

  var loadFailure: FilesFailure? {
    if case .failed(let failure) = phase { return failure }
    return nil
  }

  var previewFormat: PreviewFormat? {
    let language = (file?.language ?? "").lowercased()
    let lower = target.path.lowercased()
    if lower.hasSuffix(".html") || lower.hasSuffix(".htm") || language == "html" { return .html }
    if lower.hasSuffix(".svg") { return .svg }
    if lower.hasSuffix(".mmd") || lower.hasSuffix(".mermaid") { return .mermaid }
    if Self.markdownLanguages.contains(language) || lower.hasSuffix(".md") { return .markdown }
    if lower.hasSuffix(".csv") { return .csv }
    if lower.hasSuffix(".tsv") { return .tsv }
    return nil
  }

  /// Rendered preview is the default for Markdown and tables while not editing.
  var showsPreview: Bool {
    guard let format = previewFormat, !isEditing, !showSource else { return false }
    if format.isDrawing || format == .html {
      guard let file, !file.isPartial, !file.binary else { return false }
      return file.content.utf8.count <= RichSandboxDocument.maxInteractiveBytes
    }
    return true
  }

  var editUnavailableReason: String { editBlock ?? "Edit this file" }

  var editBlock: String? {
    guard let file, !refreshing else { return "Loading…" }
    if !canEdit { return "This file is read-only" }
    if file.binary || file.imageMime != nil || file.hasWorkbookData {
      return "Binary files cannot be edited here"
    }
    if file.isPartial || file.size != file.content.utf8.count { return "Only part of this file was loaded" }
    if needsRevision { return "File version unavailable. Reload before editing." }
    if staleness == .removedFromListing { return "This file is no longer in its folder listing." }
    if staleness == .changedOnDisk { return "This file changed on disk. Reload before editing." }
    return nil
  }

  // MARK: Loading

  func loadIfNeeded() {
    guard phase == .idle else { return }
    load()
  }

  func load(completion: ((FilesFailure?) -> Void)? = nil) {
    guard !isEditing && !busy else { return }
    startLoad(completion: completion)
  }

  private func startLoad(completion: ((FilesFailure?) -> Void)? = nil) {
    loadTask?.cancel()
    loadGeneration += 1
    let generation = loadGeneration
    if file == nil {
      phase = .loading
    } else {
      refreshing = true
    }
    let service = self.service
    let target = self.target
    loadTask = Task { @MainActor [weak self] in
      do {
        let content = try await service.load(target.path, manual: target.manual)
        guard let self, self.loadGeneration == generation, !Task.isCancelled else { return }
        self.refreshing = false
        self.cancelEdit()
        if self.file?.content.utf8.elementsEqual(content.content.utf8) != true { self.savedAt = nil }
        self.file = content
        self.phase = .loaded
        self.reloadFailure = nil
        self.staleness = nil
        completion?(nil)
      } catch {
        guard let self, self.loadGeneration == generation, !Task.isCancelled else { return }
        let failure = FilesFailure.from(error)
        self.refreshing = false
        if self.file == nil {
          self.phase = .failed(failure)
        } else {
          self.reloadFailure = failure
          self.observeFailure(failure)
        }
        completion?(failure)
      }
    }
  }

  /// Waits for the in-flight load; used by tests and after saving.
  func settle() async {
    await loadTask?.value
  }

  /// Forget cached content so the next appearance refetches (web invalidates the File tag).
  func invalidate() {
    guard !isDirty, !busy else { return }
    cancelEdit()
    loadTask?.cancel()
    file = nil
    phase = .idle
    refreshing = false
    reloadFailure = nil
    staleness = nil
  }

  private func observeFailure(_ failure: FilesFailure) {
    if failure.isConflict { staleness = .changedOnDisk }
    if failure.status == 404 { staleness = .removedFromListing }
    if failure.isAccessDenied || failure.status == 401 { file?.canEdit = false }
  }

  func observeListing(size: Int64) {
    guard let file, phase == .loaded, !refreshing, !isSaving else { return }
    if staleness == .removedFromListing { staleness = .changedOnDisk }
    if size != file.size, !file.isPartial { staleness = .changedOnDisk }
  }

  func observeRemovedFromListing() {
    guard file != nil, !busy else { return }
    staleness = .removedFromListing
  }

  // MARK: Editing

  func requestEdit() {
    guard isEditable, !isEditing, let file else { return }
    draft = file.content
    editBase = EditBase(file)
    saveState = .idle
    discardIntent = nil
  }

  func updateDraft(_ text: String) {
    guard let current = draft, !busy, !current.utf8.elementsEqual(text.utf8) else { return }
    draft = text
    if saveFailure?.status == 413 { saveState = .idle }
  }

  func requestCancel() {
    guard !busy else { return }
    if isDirty {
      discardIntent = .cancel
      return
    }
    cancelEdit()
  }

  func requestReload() {
    guard !busy else { return }
    if isDirty {
      discardIntent = .reload
      return
    }
    startLoad()
  }

  func confirmDiscard() {
    guard !busy, let intent = discardIntent else { return }
    discardIntent = nil
    if intent == .reload {
      // A failed reload must not destroy the user's only copy.
      startLoad()
    } else {
      cancelEdit()
    }
  }

  func keepEditing() {
    discardIntent = nil
  }

  func cancelEdit() {
    guard !busy else { return }
    draft = nil
    editBase = nil
    saveState = .idle
    discardIntent = nil
  }

  func save() async {
    guard canSave, let draft, let editBase, var saved = file else { return }
    saveState = .saving
    do {
      let result = try await service.write(
        path: target.path, content: draft, expectedMtimeMs: editBase.mtimeMs,
        expectedDigest: editBase.digest)
      guard result.path.utf8.elementsEqual(saved.path.utf8), result.size == draft.utf8.count,
        result.mtimeMs >= 0 else { throw FilesDecodingError.invalid("save") }
      // The write response has no digest. Show the committed text even if read-back fails,
      // but don't allow another edit against the old revision.
      saved.content = draft
      saved.size = result.size
      saved.mtimeMs = result.mtimeMs
      saved.digest = nil
      file = saved
      saveState = .idle
      cancelEdit()
      savedAt = Date()
      load()
      await settle()
    } catch {
      let failure = FilesFailure.from(error)
      saveState = .failed(failure)
      observeFailure(failure)
    }
  }
}
