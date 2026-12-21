import ImageIO
import SwiftUI

#if canImport(UIKit)
  import UIKit
#elseif canImport(AppKit)
  import AppKit
#endif

/// Reader and editor for one file. Mirrors web `FileViewer`: breadcrumbs, read-only state,
/// image/Markdown/table previews, binary handling, reload and revision-guarded saving.
struct FileViewerView: View {
  @ObservedObject var model: FileDocumentModel
  let roots: [String]
  /// Present in compact layouts, where the viewer replaces the explorer.
  let onBack: (() -> Void)?
  let onRevealDirectory: (String) -> Void

  @AppStorage("refact.files.wrapLines") private var wrapLines = false
  @State private var showInfo = false
  #if !os(watchOS)
    @State private var editorActions = FileEditorActions()
  #endif

  var body: some View {
    VStack(spacing: 0) {
      #if os(watchOS)
        HStack(spacing: 2) {
          if let onBack {
            Button(action: onBack) {
              Image(systemName: "chevron.left").frame(width: 32, height: 32).contentShape(Rectangle())
            }.buttonStyle(.plain).accessibilityLabel("Back to files")
          }
          Button { showInfo = true } label: {
            Text(model.name).font(.caption.weight(.medium)).lineLimit(1).minimumScaleFactor(0.8)
              .frame(maxWidth: .infinity, minHeight: 32).contentShape(Rectangle())
          }
          .buttonStyle(.plain).accessibilityHint("File information")
          .sheet(isPresented: $showInfo) {
            ScrollView {
              VStack(alignment: .leading) {
                Text(model.target.path).font(.caption)
                if let file = model.file {
                  Text(file.imageMime ?? FilesViewerText.languageName(file.language))
                  Text(FilesFormat.byteCount(file.size))
                  if !file.binary { Text("\(FilesSyntax.lineCount(file.content)) lines") }
                }
              }
            }.navigationTitle("File info")
          }
          controls
        }
      #else
        header
      #endif
      Divider()
      banners
      #if !os(watchOS)
        if model.isEditing {
          HStack(spacing: 12) {
            Button("Undo", systemImage: "arrow.uturn.backward") { editorActions.undo() }
            Button("Redo", systemImage: "arrow.uturn.forward") { editorActions.redo() }
            Divider().frame(height: 16)
            Button("Find in file", systemImage: "magnifyingglass") { editorActions.find() }
            Spacer()
            if model.isDirty {
              Button("Copy Draft", systemImage: "doc.on.doc") {
                if let draft = model.draft { FilesPlatform.copy(draft) }
              }
              .help("Copy Draft")
              .accessibilityLabel("Copy Draft")
            }
            #if os(iOS)
              Button("Hide keyboard", systemImage: "keyboard.chevron.compact.down") { editorActions.view?.resignFirstResponder() }
            #endif
          }
          .buttonStyle(.borderless).labelStyle(.iconOnly).disabled(model.busy)
          .padding(.horizontal, 12).frame(minHeight: 36)
          Divider()
        }
      #endif
      content
        .frame(maxWidth: .infinity, maxHeight: .infinity)
      #if !os(watchOS)
        footer
      #endif
    }
    .onAppear { model.loadIfNeeded() }
    .confirmationDialog(
      "Discard changes?", isPresented: discardBinding, titleVisibility: .visible
    ) {
      Button("Discard", role: .destructive) { model.confirmDiscard() }
      Button("Keep Editing", role: .cancel) { model.keepEditing() }
    } message: {
      Text(
        model.discardIntent == .reload
          ? "Reloading replaces your unsaved edits with the file on disk."
          : "Your unsaved edits to \(model.name) will be lost.")
    }
  }

  private var discardBinding: Binding<Bool> {
    Binding(
      get: { model.discardIntent != nil },
      set: { presented in if !presented { model.keepEditing() } })
  }

  private var breadcrumbs: [FilesPaths.Breadcrumb] {
    FilesPaths.breadcrumbs(for: model.target.path, roots: roots)
  }

  private var wraps: Bool {
    #if os(watchOS)
      return true
    #else
      return onBack != nil || wrapLines
    #endif
  }

  // MARK: Header

  private var header: some View {
    HStack(spacing: 8) {
      if let onBack {
        Button(action: onBack) {
          Label("Files", systemImage: "chevron.left")
            #if os(watchOS)
              .labelStyle(.iconOnly)
              .frame(width: 32, height: 32).contentShape(Rectangle())
            #endif
        }
        .buttonStyle(.borderless)
        .accessibilityLabel("Back to files")
      }
      if onBack == nil {
        breadcrumbBar
      } else {
        VStack(alignment: .leading, spacing: 0) {
          Text(model.name).font(.headline).lineLimit(1).truncationMode(.middle)
          #if !os(watchOS)
            if breadcrumbs.count > 1 {
              Text(breadcrumbs.dropLast().map(\.label).joined(separator: " / "))
                .font(.caption2)
                .foregroundStyle(.secondary)
                .lineLimit(1)
                .truncationMode(.head)
            }
          #endif
        }
        .accessibilityElement(children: .combine)
      }
      Spacer(minLength: 4)
      #if os(macOS)
        if !model.target.manual {
          RailPinButton(target: .file(model.target.path), title: model.name)
        }
      #endif
      if model.refreshing || model.isSaving {
        ProgressView().controlSize(.small)
          .accessibilityLabel(model.isSaving ? "Saving" : "Reloading")
      }
      controls
      #if os(macOS)
        if onBack != nil { MacPanelClose() }
      #endif
    }
    .padding(.horizontal, 12)
    .padding(.vertical, 4)
  }

  private var breadcrumbBar: some View {
    ScrollView(.horizontal, showsIndicators: false) {
      HStack(spacing: 2) {
        ForEach(Array(breadcrumbs.enumerated()), id: \.element.path) { index, crumb in
          if index > 0 {
            Image(systemName: "chevron.compact.right")
              .font(.caption2)
              .foregroundStyle(.tertiary)
              .accessibilityHidden(true)
          }
          let last = index == breadcrumbs.count - 1
          Button(crumb.label) { onRevealDirectory(crumb.path) }
            .buttonStyle(.borderless)
            .font(last ? .callout.weight(.semibold) : .callout)
            .foregroundStyle(last ? .primary : .secondary)
            .disabled(last || !FilesPaths.isPathWithinRoots(crumb.path, roots))
            .lineLimit(1)
            .accessibilityHint(last ? "" : "Shows this folder in the explorer")
        }
      }
    }
    .accessibilityElement(children: .contain)
    .accessibilityLabel("File path")
  }

  @ViewBuilder private var controls: some View {
    #if os(watchOS)
      Button {
        model.requestReload()
      } label: {
        Label("Reload", systemImage: "arrow.clockwise").labelStyle(.iconOnly)
          .frame(width: 32, height: 32).contentShape(Rectangle())
      }
      .buttonStyle(.borderless)
    #else
      if model.isEditing {
        Button("Cancel") { model.requestCancel() }
          .keyboardShortcut(.cancelAction)
          .disabled(model.busy)
        Button(model.isSaving ? "Saving…" : "Save") {
          Task { await model.save() }
        }
        .buttonStyle(.borderedProminent)
        .keyboardShortcut("s", modifiers: .command)
        .disabled(!model.canSave)
        .fixedSize()
        .accessibilityHint(model.saveBlock ?? "")
      } else {
        if let format = model.previewFormat, model.file?.binary == false,
          model.file?.isPartial == false
        {
          Button {
            model.showSource.toggle()
          } label: {
            Label(
              model.showSource
                ? "Show rendered \(format.rawValue)" : "Show \(format.rawValue) source",
              systemImage: model.showSource ? "eye" : "chevron.left.forwardslash.chevron.right"
            )
            .labelStyle(.iconOnly).actionTarget()
          }
          .buttonStyle(.borderless)
          .help(
            model.showSource ? "Show rendered \(format.rawValue)" : "Show \(format.rawValue) source"
          )
        }
        if onBack == nil && !model.showsPreview && model.file?.binary == false {
          Button {
            wrapLines.toggle()
          } label: {
            Label(wrapLines ? "Don't wrap lines" : "Wrap lines", systemImage: "text.word.spacing")
              .labelStyle(.iconOnly).actionTarget()
          }
          .buttonStyle(.borderless)
          .help(wrapLines ? "Don't wrap lines" : "Wrap lines")
        }
        Button {
          model.requestEdit()
        } label: {
          Label("Edit", systemImage: "pencil").labelStyle(.iconOnly).actionTarget()
        }
        .buttonStyle(.borderless)
        .disabled(!model.isEditable)
        .help(model.editUnavailableReason)
        .accessibilityLabel("Edit this file")
        .accessibilityHint(model.isEditable ? "" : model.editUnavailableReason)
        if model.file != nil && !model.canEdit {
          Image(systemName: "lock.fill")
            .foregroundStyle(.secondary)
            .help("Read-only")
            .accessibilityLabel("Read-only")
        }
      }
      Button {
        showInfo = true
      } label: {
        Label("File information", systemImage: "info.circle").labelStyle(.iconOnly).actionTarget()
      }
      .buttonStyle(.borderless)
      .help("File information")
      .popover(isPresented: $showInfo) {
        FilesInfoPanel(model: model, breadcrumbs: breadcrumbs, roots: roots) { path in
          showInfo = false
          onRevealDirectory(path)
        }
        #if os(iOS)
          .presentationCompactAdaptation(.popover)
        #endif
      }
    #endif
  }

  // MARK: Banners

  @ViewBuilder private var banners: some View {
    VStack(spacing: 0) {
      if !model.busy {
        if let failure = model.reloadFailure {
          bannerRow(
            model.isDirty ? "Reload failed. Your draft is still here."
              : "Reload failed. Showing the last available content.",
            detail: failure.isAccessDenied ? nil : failure.supplement, action: "Retry Reload"
          ) { model.requestReload() }
        }
        if let block = model.saveBlock {
          if model.reloadFailure != nil || model.saveFailure?.status == 413
            || (model.draft?.utf8.count ?? 0) > FilesService.maxEditBytes {
            bannerRow(block)
          } else {
            bannerRow("Save blocked. " + block, action: "Reload") { model.requestReload() }
          }
        } else if let failure = model.saveFailure {
          bannerRow("Save failed. Your draft is still here.", detail: failure.saveMessage,
                    action: model.canSave ? "Retry Save" : nil) {
            Task { await model.save() }
          }
        } else if model.reloadFailure == nil && (model.staleness != nil || model.needsRevision) {
          bannerRow(model.editUnavailableReason, action: "Reload") { model.requestReload() }
        }
      }
      if let file = model.file, !model.isEditing {
        if let format = model.previewFormat, format.isDrawing || format == .html, !model.showSource,
          !file.isPartial, !model.showsPreview
        {
          bannerRow("This file is too large to preview. Showing source.", tone: .secondary)
        } else if model.previewFormat == .markdown, !model.showSource,
          file.content.utf8.count > FilesMarkdown.maxPreviewBytes
        {
          bannerRow(
            "Markdown preview is off for files over 1 MB; showing source.", tone: .secondary)
        } else if model.previewFormat == .csv || model.previewFormat == .tsv, !model.showSource,
          file.content.utf8.count > FilesDelimited.maxPreviewBytes
        {
          bannerRow("Table preview is off for files over 5 MB; showing source.", tone: .secondary)
        }
        if file.isPartial {
          bannerRow(partialText(file), tone: .secondary)
        }
      }
    }
  }

  private enum BannerTone { case warning, secondary }

  private func bannerRow(
    _ text: String, detail: String? = nil, tone: BannerTone = .warning, action: String? = nil,
    perform: (() -> Void)? = nil
  ) -> some View {
    VStack(spacing: 0) {
      FilesInlineNotice(
        systemImage: tone == .warning ? "exclamationmark.triangle.fill" : "info.circle",
        text: text, detail: detail, actionTitle: action, action: perform
      )
      .padding(.horizontal, 12)
      .background(tone == .warning ? Color.orange.opacity(0.1) : Color.clear)
      Divider()
    }
  }

  private func partialText(_ file: FileContent) -> String {
    if let start = file.lineStart, let end = file.lineEnd {
      return "Showing lines \(start)–\(end)."
    }
    if let start = file.lineStart { return "Showing from line \(start)." }
    return "Only part of this file was loaded."
  }

  // MARK: Content

  @ViewBuilder private var content: some View {
    if let file = model.file {
      fileContent(file)
    } else if let failure = model.loadFailure {
      FilesErrorState(
        title: failure.fileTitle(), message: failure.fileDescription(manual: model.target.manual),
        detail: failure.isAccessDenied ? nil : failure.supplement,
        systemImage: failure.isPrivacyBlocked ? "lock.shield" : "doc.questionmark",
        retry: { model.load() })
    } else {
      FilesLoadingState(label: "Loading \(model.name)")
    }
  }

  @ViewBuilder private func fileContent(_ file: FileContent) -> some View {
    if let image = file.previewImage {
      FilesImagePreview(payload: image, name: model.name)
    } else if let workbook = file.workbookData {
      FilesWorkbookPreview(data: workbook)
    } else if file.hasWorkbookData {
      ContentUnavailableView(
        "Workbook", systemImage: "tablecells",
        description: Text(
          "\(model.name) is an Excel workbook (\(FilesFormat.exactBytes(file.size))). Workbook previews are not available here."
        ))
    } else if file.unsupportedImage || file.binary {
      ContentUnavailableView(
        "Binary file", systemImage: "doc.questionmark",
        description: Text(
          file.unsupportedImage
            ? "\(model.name) uses an image format that cannot be previewed safely (\(FilesFormat.exactBytes(file.size)))."
            : "\(model.name) is binary and cannot be previewed (\(FilesFormat.exactBytes(file.size)))."
        ))
    } else if model.isEditing {
      #if os(watchOS)
        FilesCodeView(
          text: model.draft ?? file.content, language: file.language, lineStart: 1, targetLine: nil,
          wrap: true)
      #else
        FilesCodeEditor(
          text: Binding(get: { model.draft ?? "" }, set: { model.updateDraft($0) }),
          editable: !model.busy, actions: editorActions
        )
        .accessibilityLabel("Edit \(model.name)")
      #endif
    } else if model.showsPreview, let format = model.previewFormat,
      format.isDrawing || format == .html
    {
      ScrollView {
        RichFenceView(language: format.rawValue.lowercased(), code: file.content).padding(8)
      }
    } else if model.showsPreview, model.previewFormat == .markdown,
      file.content.utf8.count <= FilesMarkdown.maxPreviewBytes
    {
      FilesMarkdownPreview(text: file.content)
    } else if model.showsPreview, model.previewFormat == .csv || model.previewFormat == .tsv,
      file.content.utf8.count <= FilesDelimited.maxPreviewBytes
    {
      FilesTablePreview(
        text: file.content, delimiter: model.previewFormat == .tsv ? "\t" : ",",
        label: "\(model.name) table")
    } else {
      FilesCodeView(
        text: file.content, language: file.language, lineStart: file.lineStart ?? 1,
        targetLine: model.target.line, wrap: wraps)
    }
  }

  // MARK: Footer

  @ViewBuilder private var footer: some View {
    if let file = model.file {
      Divider()
      HStack(spacing: 8) {
        Text(file.imageMime ?? FilesViewerText.languageName(file.language))
        Text(FilesFormat.byteCount(file.size))
        if !file.binary && file.imageMime == nil {
          let lines = FilesSyntax.lineCount(model.draft ?? file.content)
          Text(lines == 1 ? "1 line" : "\(lines.formatted()) lines")
        }
        if !model.canEdit { Text("Read-only") }
        if model.isDirty { Text("Edited").foregroundStyle(.orange) }
        if model.savedAt != nil, !model.isEditing { Text("Saved") }
        Spacer(minLength: 0)
      }
      .font(.caption2)
      .foregroundStyle(.secondary)
      .lineLimit(1)
      .padding(.horizontal, 12)
      .padding(.vertical, 4)
      .accessibilityElement(children: .combine)
    }
  }
}

enum FilesViewerText {
  static func languageName(_ language: String?) -> String {
    guard let language, !language.isEmpty else { return "Plain text" }
    switch language {
    case "javascriptreact": return "JavaScript React"
    case "typescriptreact": return "TypeScript React"
    case "shellscript": return "Shell"
    case "csharp": return "C#"
    case "cpp": return "C++"
    case "javascript": return "JavaScript"
    case "typescript": return "TypeScript"
    case "json", "html", "css", "scss", "sql", "xml", "yaml", "toml", "php":
      return language.uppercased()
    case "plaintext": return "Plain text"
    default: return language.prefix(1).uppercased() + language.dropFirst()
    }
  }
}

// MARK: - Info

#if !os(watchOS)
  struct FilesInfoPanel: View {
    @ObservedObject var model: FileDocumentModel
    let breadcrumbs: [FilesPaths.Breadcrumb]
    let roots: [String]
    let reveal: (String) -> Void

    var body: some View {
      VStack(alignment: .leading, spacing: 10) {
        Text(model.target.path)
          .font(.system(.caption, design: .monospaced))
          .textSelection(.enabled)
          .fixedSize(horizontal: false, vertical: true)
        if breadcrumbs.count > 1 {
          ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 2) {
              ForEach(Array(breadcrumbs.enumerated()), id: \.element.path) { index, crumb in
                if index > 0 { Text("/").foregroundStyle(.tertiary) }
                Button(crumb.label) { reveal(crumb.path) }
                  .buttonStyle(.borderless)
                  .disabled(
                    index == breadcrumbs.count - 1
                      || !FilesPaths.isPathWithinRoots(crumb.path, roots))
              }
            }
            .font(.caption)
          }
        }
        if let file = model.file {
          Grid(alignment: .leading, horizontalSpacing: 10, verticalSpacing: 4) {
            GridRow {
              Text("Type").foregroundStyle(.secondary)
              Text(file.imageMime ?? FilesViewerText.languageName(file.language))
            }
            GridRow {
              Text("Size").foregroundStyle(.secondary)
              Text(FilesFormat.exactBytes(file.size))
            }
            if let mtime = file.mtimeMs, mtime > 0 {
              GridRow {
                Text("Modified").foregroundStyle(.secondary)
                Text(Date(timeIntervalSince1970: Double(mtime) / 1000), format: .dateTime)
              }
            }
            GridRow {
              Text("Access").foregroundStyle(.secondary)
              Text(model.canEdit ? "Editable" : "Read-only")
            }
            if model.target.manual {
              GridRow {
                Text("Source").foregroundStyle(.secondary)
                Text("Opened by path")
              }
            }
          }
          .font(.caption)
        }
        HStack {
          Button {
            FilesPlatform.copy(model.target.path)
          } label: {
            Label("Copy Path", systemImage: "doc.on.doc")
          }
          if let file = model.file, !file.binary, file.imageMime == nil {
            Button {
              FilesPlatform.copy(model.draft ?? file.content)
            } label: {
              Label("Copy Contents", systemImage: "doc.on.clipboard")
            }
          }
          Spacer(minLength: 0)
          Button {
            model.requestReload()
          } label: {
            Label("Reload", systemImage: "arrow.clockwise")
          }
          .keyboardShortcut("r", modifiers: .command)
          .disabled(model.busy)
        }
        .buttonStyle(.borderless)
        .font(.callout)
      }
      .padding(14)
      .frame(minWidth: 280, idealWidth: 340, maxWidth: 420)
    }
  }
#endif

// MARK: - Code

/// Line-numbered, lazily rendered text with lexical highlighting for files within
/// `FilesSyntax` limits.
struct FilesCodeView: View {
  nonisolated static let maxDisplayedLineLength = 4_000

  let text: String
  let language: String?
  let lineStart: Int
  let targetLine: Int?
  let wrap: Bool

  @State private var prepared: Prepared?
  #if os(watchOS)
    @ScaledMetric(relativeTo: .body) private var fontSize: CGFloat = 11
  #else
    @ScaledMetric(relativeTo: .body) private var fontSize: CGFloat = 12.5
  #endif

  struct Prepared: Equatable {
    var source: String
    var lines: [String]
    var tokens: [[FilesSyntaxToken]]?
    var longestLine: Int
  }

  var body: some View {
    Group {
      if let prepared, prepared.source == text {
        lines(prepared)
      } else {
        FilesLoadingState(label: "Preparing text")
      }
    }
    .task(id: text) {
      let source = text
      let language = self.language
      let result = await Task.detached(priority: .userInitiated) {
        FilesCodeView.prepare(source, language: language)
      }.value
      if !Task.isCancelled { prepared = result }
    }
  }

  nonisolated static func prepare(_ source: String, language: String?) -> Prepared {
    let lines = FilesSyntax.lines(source)
    let tokens =
      FilesSyntax.shouldHighlight(source, language: language)
      ? FilesSyntax.highlight(source, language: language) : nil
    let longest = lines.reduce(0) { max($0, min($1.utf16.count, maxDisplayedLineLength)) }
    return Prepared(source: source, lines: lines, tokens: tokens, longestLine: longest)
  }

  private var font: Font { .system(size: fontSize, design: .monospaced) }

  private func lines(_ prepared: Prepared) -> some View {
    let digits = String(lineStart + prepared.lines.count).count
    let charWidth = fontSize * 0.61
    let gutter = CGFloat(max(digits, 2)) * charWidth + 6
    let contentWidth = CGFloat(prepared.longestLine + 2) * charWidth + gutter + 24
    let target = targetLine.map { $0 - lineStart }
    return ScrollViewReader { proxy in
      ScrollView(wrap ? .vertical : [.vertical, .horizontal]) {
        LazyVStack(alignment: .leading, spacing: 0) {
          ForEach(0..<prepared.lines.count, id: \.self) { index in
            row(index, prepared: prepared, gutter: gutter, highlighted: index == target)
              .id(index)
          }
        }
        .frame(minWidth: wrap ? nil : contentWidth, alignment: .leading)
        .padding(.vertical, 6)
      }
      .onAppear {
        if let target, target >= 0, target < prepared.lines.count {
          proxy.scrollTo(target, anchor: .center)
        }
      }
    }
    .accessibilityLabel("File contents, \(prepared.lines.count) lines")
  }

  private func row(_ index: Int, prepared: Prepared, gutter: CGFloat, highlighted: Bool)
    -> some View
  {
    HStack(alignment: .firstTextBaseline, spacing: 0) {
      Text(String(lineStart + index))
        .font(font)
        .monospacedDigit()
        .foregroundStyle(.tertiary)
        .frame(width: gutter, alignment: .trailing)
        .padding(.trailing, 10)
        .accessibilityHidden(true)
      lineText(index, prepared: prepared)
        .font(font)
        .fixedSize(horizontal: !wrap, vertical: true)
        .frame(maxWidth: wrap ? .infinity : nil, alignment: .leading)
        #if !os(watchOS)
          .textSelection(.enabled)
        #endif
    }
    .padding(.trailing, 12)
    .background(highlighted ? Color.accentColor.opacity(0.15) : Color.clear)
    .accessibilityElement(children: .combine)
    .accessibilityLabel("Line \(lineStart + index): \(prepared.lines[index])")
  }

  private func lineText(_ index: Int, prepared: Prepared) -> Text {
    let line = prepared.lines[index]
    let length = line.count
    if length > Self.maxDisplayedLineLength {
      let shown = String(line.prefix(Self.maxDisplayedLineLength))
        .replacingOccurrences(of: "\t", with: "    ")
      let remaining = length - Self.maxDisplayedLineLength
      var attributed = AttributedString(shown)
      var suffix = AttributedString("  … \(remaining.formatted()) more characters")
      suffix.foregroundColor = .secondary
      suffix.inlinePresentationIntent = .emphasized
      attributed.append(suffix)
      return Text(attributed)
    }
    guard let tokens = prepared.tokens, index < tokens.count else {
      return Text(line.isEmpty ? " " : line.replacingOccurrences(of: "\t", with: "    "))
    }
    var attributed = AttributedString()
    for token in tokens[index] {
      var piece = AttributedString(token.text.replacingOccurrences(of: "\t", with: "    "))
      if let kind = token.kind {
        piece.foregroundColor = FilesSyntaxPalette.color(kind)
        if kind == .comment { piece.inlinePresentationIntent = .emphasized }
      }
      attributed.append(piece)
    }
    if attributed.characters.isEmpty { attributed = AttributedString(" ") }
    return Text(attributed)
  }
}

enum FilesSyntaxPalette {
  static func color(_ kind: FilesSyntaxKind) -> Color {
    switch kind {
    case .keyword: return .pink
    case .string: return .red
    case .comment: return .secondary
    case .number: return .blue
    case .type: return .teal
    case .attribute: return .purple
    }
  }
}

// MARK: - Editor

#if !os(watchOS)
  @MainActor private final class FileEditorActions {
    #if os(macOS)
      weak var view: NSTextView?
      func find() {
        guard let view else { return }
        view.window?.makeFirstResponder(view)
        let item = NSMenuItem()
        item.tag = NSTextFinder.Action.showFindInterface.rawValue
        view.performTextFinderAction(item)
      }
    #else
      weak var view: UITextView?
      func find() { view?.findInteraction?.presentFindNavigator(showingReplace: false) }
    #endif
    func undo() { view?.undoManager?.undo() }
    func redo() { view?.undoManager?.redo() }
  }
#endif

#if os(macOS)
  /// Plain-text code editor with smart quotes, dashes and spelling substitutions disabled.
  private struct FilesCodeEditor: NSViewRepresentable {
    @Binding var text: String
    var editable: Bool
    let actions: FileEditorActions

    func makeCoordinator() -> Coordinator { Coordinator(text: $text) }

    func makeNSView(context: Context) -> NSScrollView {
      let scroll = NSTextView.scrollableTextView()
      guard let textView = scroll.documentView as? NSTextView else { return scroll }
      actions.view = textView
      textView.delegate = context.coordinator
      textView.isRichText = false
      textView.importsGraphics = false
      textView.allowsUndo = true
      textView.isAutomaticQuoteSubstitutionEnabled = false
      textView.isAutomaticDashSubstitutionEnabled = false
      textView.isAutomaticTextReplacementEnabled = false
      textView.isAutomaticSpellingCorrectionEnabled = false
      textView.isContinuousSpellCheckingEnabled = false
      textView.isGrammarCheckingEnabled = false
      textView.isAutomaticLinkDetectionEnabled = false
      textView.smartInsertDeleteEnabled = false
      textView.usesFindBar = true
      textView.isIncrementalSearchingEnabled = true
      textView.font = .monospacedSystemFont(ofSize: NSFont.systemFontSize, weight: .regular)
      textView.textContainerInset = NSSize(width: 6, height: 8)
      textView.drawsBackground = false
      scroll.drawsBackground = false
      textView.string = text
      textView.isEditable = editable
      DispatchQueue.main.async { textView.window?.makeFirstResponder(textView) }
      return scroll
    }

    func updateNSView(_ scroll: NSScrollView, context: Context) {
      guard let textView = scroll.documentView as? NSTextView else { return }
      context.coordinator.text = $text
      if !textView.hasMarkedText(), !textView.string.utf8.elementsEqual(text.utf8) {
        textView.string = text
      }
      textView.isEditable = editable
    }

    final class Coordinator: NSObject, NSTextViewDelegate {
      private let draftUndo = UndoManager()
      func undoManager(for view: NSTextView) -> UndoManager? { draftUndo }
      var text: Binding<String>
      init(text: Binding<String>) { self.text = text }
      func textDidChange(_ notification: Notification) {
        guard let textView = notification.object as? NSTextView else { return }
        text.wrappedValue = textView.string
      }
    }
  }
#elseif os(iOS) || os(visionOS)
  /// Plain-text code editor with smart punctuation, autocorrection and capitalization disabled.
  private struct FilesCodeEditor: UIViewRepresentable {
    @Binding var text: String
    var editable: Bool
    let actions: FileEditorActions

    func makeCoordinator() -> Coordinator { Coordinator(text: $text) }

    func makeUIView(context: Context) -> UITextView {
      let view = UITextView()
      actions.view = view
      view.isFindInteractionEnabled = true
      view.delegate = context.coordinator
      view.smartQuotesType = .no
      view.smartDashesType = .no
      view.smartInsertDeleteType = .no
      view.autocorrectionType = .no
      view.autocapitalizationType = .none
      view.spellCheckingType = .no
      view.dataDetectorTypes = []
      view.font = UIFontMetrics(forTextStyle: .body).scaledFont(
        for: .monospacedSystemFont(ofSize: 14, weight: .regular))
      view.adjustsFontForContentSizeCategory = true
      view.backgroundColor = .clear
      view.keyboardDismissMode = .interactive
      view.textContainerInset = UIEdgeInsets(top: 8, left: 6, bottom: 8, right: 6)
      view.text = text
      view.isEditable = editable
      return view
    }

    func updateUIView(_ view: UITextView, context: Context) {
      context.coordinator.text = $text
      if view.markedTextRange == nil, !view.text.utf8.elementsEqual(text.utf8) { view.text = text }
      view.isEditable = editable
    }

    final class Coordinator: NSObject, UITextViewDelegate {
      var text: Binding<String>
      init(text: Binding<String>) { self.text = text }
      func textViewDidChange(_ textView: UITextView) {
        text.wrappedValue = textView.text
      }
    }
  }
#endif

// MARK: - Image

struct FilesDecodedImage {
  let image: CGImage
  var size: CGSize { CGSize(width: image.width, height: image.height) }

  static func decode(_ data: Data) -> FilesDecodedImage? {
    let options = [kCGImageSourceShouldCache: true] as CFDictionary
    guard let source = CGImageSourceCreateWithData(data as CFData, options),
      CGImageSourceGetCount(source) > 0,
      let image = CGImageSourceCreateImageAtIndex(source, 0, options),
      image.width > 0, image.height > 0
    else { return nil }
    return FilesDecodedImage(image: image)
  }
}

/// Zoomable, rotatable preview for PNG, JPEG, GIF (first frame) and WebP.
struct FilesImagePreview: View {
  static let maxZoom: CGFloat = 8
  static let zoomStep: CGFloat = 1.25

  let payload: FilesImagePayload
  let name: String

  @State private var decoded: FilesDecodedImage?
  @State private var failed = false
  /// `nil` fits the viewport.
  @State private var zoom: CGFloat?
  @State private var rotation = 0
  @State private var gestureStart: CGFloat?

  var body: some View {
    Group {
      if let decoded {
        viewer(decoded)
      } else if failed {
        FilesErrorState(
          title: "Image unavailable", message: "\(name) could not be decoded as an image.",
          systemImage: "photo.badge.exclamationmark")
      } else {
        FilesLoadingState(label: "Decoding \(name)")
      }
    }
    .task(id: payload.data) {
      let data = payload.data
      let result = await Task.detached(priority: .userInitiated) {
        FilesDecodedImage.decode(data)
      }.value
      guard !Task.isCancelled else { return }
      decoded = result
      failed = result == nil
    }
  }

  private func viewer(_ decoded: FilesDecodedImage) -> some View {
    GeometryReader { proxy in
      let natural = decoded.size
      let rotated =
        rotation % 180 == 0 ? natural : CGSize(width: natural.height, height: natural.width)
      let fit = min(proxy.size.width / rotated.width, proxy.size.height / rotated.height, 1)
      let scale = zoom ?? fit
      let minZoom = min(0.01, fit, scale)
      VStack(spacing: 0) {
        ScrollView([.horizontal, .vertical]) {
          Image(decorative: decoded.image, scale: 1)
            .resizable()
            .interpolation(scale > 2 ? .none : .high)
            .frame(width: natural.width * scale, height: natural.height * scale)
            .rotationEffect(.degrees(Double(rotation)))
            .frame(width: rotated.width * scale, height: rotated.height * scale)
            .frame(minWidth: proxy.size.width, minHeight: max(proxy.size.height - 44, 0))
        }
        #if !os(watchOS)
          .gesture(
            MagnifyGesture()
              .onChanged { value in
                let start = gestureStart ?? scale
                gestureStart = start
                zoom = min(max(start * value.magnification, minZoom), Self.maxZoom)
              }
              .onEnded { _ in gestureStart = nil }
          )
        #endif
        .accessibilityElement()
        .accessibilityLabel("Image preview of \(name)")
        .accessibilityValue(
          "\(Int(natural.width)) by \(Int(natural.height)) pixels, \(Int((scale * 100).rounded())) percent"
        )
        #if !os(watchOS)
          toolbar(scale: scale, fit: fit, minZoom: minZoom, natural: natural)
        #endif
      }
    }
  }

  #if !os(watchOS)
    private func toolbar(scale: CGFloat, fit: CGFloat, minZoom: CGFloat, natural: CGSize)
      -> some View
    {
      HStack(spacing: 12) {
        Button {
          zoom = max(scale / Self.zoomStep, minZoom)
        } label: {
          Label("Zoom out", systemImage: "minus.magnifyingglass")
        }
        .disabled(scale <= minZoom)
        .keyboardShortcut("-", modifiers: .command)
        Text("\(max(1, Int((scale * 100).rounded())))%")
          .font(.caption.monospacedDigit())
          .frame(minWidth: 44)
          .accessibilityLabel("Zoom level \(max(1, Int((scale * 100).rounded()))) percent")
        Button {
          zoom = min(scale * Self.zoomStep, Self.maxZoom)
        } label: {
          Label("Zoom in", systemImage: "plus.magnifyingglass")
        }
        .disabled(scale >= Self.maxZoom)
        .keyboardShortcut("=", modifiers: .command)
        Button {
          zoom = nil
        } label: {
          Label("Fit to view", systemImage: "arrow.down.right.and.arrow.up.left")
        }
        .disabled(zoom == nil)
        Button {
          zoom = 1
        } label: {
          Label("Actual size", systemImage: "1.magnifyingglass")
        }
        .disabled(zoom == 1)
        Button {
          rotation = (rotation + 90) % 360
        } label: {
          Label("Rotate", systemImage: "rotate.right")
        }
        Spacer(minLength: 0)
        Text("\(Int(natural.width)) × \(Int(natural.height))")
          .font(.caption)
          .foregroundStyle(.secondary)
      }
      .labelStyle(.iconOnly)
      .buttonStyle(.borderless)
      .padding(.horizontal, 12)
      .frame(height: 44)
      .background(.bar)
    }
  #endif
}

// MARK: - Markdown

struct FilesMarkdownPreview: View {
  let text: String
  @State private var blocks: [FilesMarkdownBlock]?
  @State private var source: String?

  var body: some View {
    Group {
      if let blocks, source == text {
        ScrollView {
          LazyVStack(alignment: .leading, spacing: 12) {
            ForEach(blocks) { block in
              FilesMarkdownBlockView(block: block)
            }
          }
          .frame(maxWidth: 760, alignment: .leading)
          #if os(watchOS)
            .padding(4)
          #else
            .padding(16)
          #endif
          .frame(maxWidth: .infinity, alignment: .leading)
          #if !os(watchOS)
            .textSelection(.enabled)
          #endif
        }
        .accessibilityLabel("Markdown preview")
      } else {
        FilesLoadingState(label: "Rendering Markdown")
      }
    }
    .task(id: text) {
      let input = text
      let parsed = await Task.detached(priority: .userInitiated) { FilesMarkdown.blocks(input) }
        .value
      guard !Task.isCancelled else { return }
      blocks = parsed
      source = input
    }
  }
}

struct FilesMarkdownBlockView: View {
  let block: FilesMarkdownBlock
  @ScaledMetric(relativeTo: .body) private var listIndent: CGFloat = 16

  var body: some View {
    switch block.kind {
    case .heading(let level):
      Text(block.content)
        #if os(watchOS)
          .font(.headline)
        #else
        .font(
          level == 1
            ? .title.bold() : level == 2 ? .title2.bold() : level == 3 ? .title3.bold() : .headline
        )
        .padding(.top, level <= 2 ? 6 : 2)
        #endif
        .accessibilityAddTraits(.isHeader)
    case .paragraph:
      Text(block.content)
        .fixedSize(horizontal: false, vertical: true)
    case .code:
      ScrollView(.horizontal, showsIndicators: false) {
        Text(block.content)
          .font(.system(.callout, design: .monospaced))
          .fixedSize(horizontal: true, vertical: true)
          .padding(10)
      }
      .background(.quaternary.opacity(0.5), in: RoundedRectangle(cornerRadius: 8))
    case .listItem(let marker, let depth):
      HStack(alignment: .firstTextBaseline, spacing: 6) {
        Text(marker).monospacedDigit().foregroundStyle(.secondary)
        Text(block.content).fixedSize(horizontal: false, vertical: true)
      }
      .padding(.leading, CGFloat(depth) * listIndent)
    case .quote:
      HStack(spacing: 10) {
        RoundedRectangle(cornerRadius: 1.5).fill(.tertiary).frame(width: 3)
        Text(block.content).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
      }
    case .rule:
      Divider()
    case .table(let rows, let header):
      ScrollView(.horizontal, showsIndicators: false) {
        Grid(alignment: .leading, horizontalSpacing: 14, verticalSpacing: 6) {
          ForEach(rows.indices, id: \.self) { row in
            GridRow {
              ForEach(rows[row].indices, id: \.self) { column in
                Text(rows[row][column])
                  .fontWeight(header && row == 0 ? .semibold : .regular)
              }
            }
            if header && row == 0 {
              Divider()
            }
          }
        }
        .padding(8)
      }
      .background(.quaternary.opacity(0.3), in: RoundedRectangle(cornerRadius: 6))
    }
  }
}

// MARK: - Tables

struct FilesTablePreview: View {
  let text: String
  let delimiter: Character
  let label: String

  @State private var rows: [[String]]?
  @State private var source: String?

  var body: some View {
    Group {
      if let rows, source == text {
        FilesGridTable(rows: rows, label: label)
      } else {
        FilesLoadingState(label: "Reading table")
      }
    }
    .task(id: text) {
      let input = text
      let delimiter = self.delimiter
      let parsed = await Task.detached(priority: .userInitiated) {
        FilesDelimited.parse(input, delimiter: delimiter)
      }.value
      guard !Task.isCancelled else { return }
      rows = parsed
      source = input
    }
  }
}

/// Read-only grid shared by CSV/TSV and workbook previews (web `TablePreview`).
struct FilesGridTable: View {
  static let maxColumns = 100

  let rows: [[String]]
  let label: String

  @State private var header = false
  @State private var filter = ""
  @State private var filterColumn: Int?
  @State private var sort: FilesDelimited.Sort?
  @State private var page = 0

  var body: some View { table(rows) }

  @ViewBuilder private func table(_ rows: [[String]]) -> some View {
    let columnCount = rows.reduce(0) { max($0, $1.count) }
    if rows.isEmpty || columnCount == 0 {
      ContentUnavailableView("No table data", systemImage: "tablecells")
    } else {
      let shownColumns = min(columnCount, Self.maxColumns)
      let visible = FilesDelimited.visibleRows(
        rows, header: header, filter: filter, column: filterColumn, sort: sort)
      let pageSize = FilesDelimited.rowsPerPage
      let lastPage = max(0, (visible.count + pageSize - 1) / pageSize - 1)
      let current = min(page, lastPage)
      let slice =
        visible.isEmpty
        ? [] : Array(visible[(current * pageSize)..<min(visible.count, (current + 1) * pageSize)])
      VStack(spacing: 0) {
        toolbar(
          rows: rows, columns: shownColumns, visible: visible.count, current: current,
          lastPage: lastPage)
        Divider()
        ScrollView([.horizontal, .vertical]) {
          Grid(alignment: .leading, horizontalSpacing: 0, verticalSpacing: 0) {
            GridRow {
              Text("Row").font(.caption.weight(.semibold)).foregroundStyle(.secondary).padding(6)
              ForEach(0..<shownColumns, id: \.self) { column in
                Button {
                  sort = FilesDelimited.Sort(
                    column: column,
                    ascending: sort?.column == column ? !(sort?.ascending ?? true) : true)
                  page = 0
                } label: {
                  HStack(spacing: 2) {
                    Text(columnTitle(rows, column)).lineLimit(1)
                    if sort?.column == column {
                      Image(systemName: sort?.ascending == true ? "arrow.up" : "arrow.down")
                    }
                  }
                  .font(.caption.weight(.semibold))
                  .padding(6)
                  .frame(maxWidth: 220, alignment: .leading)
                }
                .buttonStyle(.plain)
                .accessibilityLabel("Sort by column \(columnTitle(rows, column))")
              }
            }
            .background(.quaternary.opacity(0.5))
            ForEach(slice, id: \.self) { index in
              GridRow {
                Text(String(index + 1))
                  .font(.caption.monospacedDigit())
                  .foregroundStyle(.secondary)
                  .padding(6)
                ForEach(0..<shownColumns, id: \.self) { column in
                  Text(column < rows[index].count ? rows[index][column] : "")
                    .font(.callout)
                    .lineLimit(3)
                    .frame(maxWidth: 220, alignment: .leading)
                    .padding(6)
                }
              }
              Divider()
            }
          }
          #if !os(watchOS)
            .textSelection(.enabled)
          #endif
        }
        .accessibilityLabel(label)
      }
    }
  }

  private func columnTitle(_ rows: [[String]], _ column: Int) -> String {
    if header, let first = rows.first, column < first.count, !first[column].isEmpty {
      return first[column]
    }
    return FilesDelimited.columnName(column)
  }

  private func toolbar(rows: [[String]], columns: Int, visible: Int, current: Int, lastPage: Int)
    -> some View
  {
    VStack(alignment: .leading, spacing: 6) {
      HStack(spacing: 8) {
        TextField("Filter rows", text: $filter)
          #if !os(watchOS)
            .textFieldStyle(.roundedBorder)
          #endif
          .onChange(of: filter) { _, _ in page = 0 }
          .frame(maxWidth: 240)
        #if !os(watchOS)
          Picker("Column", selection: $filterColumn) {
            Text("Any column").tag(Int?.none)
            ForEach(0..<columns, id: \.self) { column in
              Text(columnTitle(rows, column)).tag(Int?.some(column))
            }
          }
          .pickerStyle(.menu)
          .fixedSize()
        #endif
        Toggle("First row is a header", isOn: $header)
          #if os(macOS)
            .toggleStyle(.checkbox)
          #endif
          .onChange(of: header) { _, _ in page = 0 }
      }
      HStack(spacing: 8) {
        Text(visible == 1 ? "1 row" : "\(visible.formatted()) rows")
        if columns < rows.reduce(0, { max($0, $1.count) }) {
          Text("· first \(columns) columns shown")
        }
        Spacer(minLength: 0)
        Button {
          page = max(current - 1, 0)
        } label: {
          Label("Previous page", systemImage: "chevron.left").labelStyle(.iconOnly)
        }
        .disabled(current == 0)
        Text("Page \(current + 1) of \(lastPage + 1)").monospacedDigit()
        Button {
          page = min(current + 1, lastPage)
        } label: {
          Label("Next page", systemImage: "chevron.right").labelStyle(.iconOnly)
        }
        .disabled(current >= lastPage)
      }
      .buttonStyle(.borderless)
      .font(.caption)
      .foregroundStyle(.secondary)
    }
    .padding(.horizontal, 12)
    .padding(.vertical, 8)
  }
}
