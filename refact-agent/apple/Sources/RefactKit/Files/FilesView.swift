import SwiftUI

#if canImport(UIKit)
  import UIKit
#elseif canImport(AppKit)
  import AppKit
#endif

/// Workspace files: project roots, lazy folder listings over the `workspace.files` bus topic,
/// search, explicit folder browsing and a file viewer/editor. Mirrors web `FilesPanel`.
struct FilesView: View {
  /// Absolute path of a project file to open, e.g. from a rich file link. It opens only once
  /// project roots are known and only when it lies inside them; otherwise a notice explains why.
  let initialPath: String?
  @StateObject private var store: FilesExplorerStore

  init(api: APIClient, bus: EventBus, initialPath: String? = nil) {
    self.initialPath = initialPath
    _store = StateObject(wrappedValue: FilesExplorerStore(api: api, bus: bus))
  }

  /// Uses a store owned by the caller, so explorer state and unsaved drafts survive while the
  /// view is off screen. The view starts it on appear and stops (suspends) it on disappear.
  init(store: FilesExplorerStore, initialPath: String? = nil) {
    self.initialPath = initialPath
    _store = StateObject(wrappedValue: store)
  }

  var body: some View {
    VStack(spacing: 0) {
      if let notice = store.linkNotice {
        FilesInlineNotice(
          systemImage: "link.badge.plus", text: notice, actionTitle: "Dismiss",
          action: { store.dismissLinkNotice() }
        )
        .padding(.horizontal, 12)
      }
      FilesWorkspace(store: store)
    }
      .onAppear {
        store.start()
        store.openLink(initialPath)
      }
      .onChange(of: initialPath) { _, path in store.openLink(path) }
      .onDisappear { store.stop() }
  }
}

/// Chooses a split layout for wide panes and a single-column stack for compact ones.
struct FilesWorkspace: View {
  @ObservedObject var store: FilesExplorerStore
  @Environment(\.accessibilityReduceMotion) private var reduceMotion

  var body: some View {
    #if os(watchOS)
      compact
    #else
      GeometryReader { proxy in
        if proxy.size.width < 640 {
          compact
        } else {
          split
        }
      }
    #endif
  }

  private var compact: some View {
    ZStack {
      if let target = store.openTarget {
        FileViewerView(
          model: store.document(for: target), roots: store.projectRoots,
          onBack: { store.closeFile() },
          onRevealDirectory: { path in
            store.closeFile()
            store.expand(path)
            store.selectedPath = path
          }
        )
        .id(target.id)
        .transition(reduceMotion ? .opacity : .move(edge: .trailing))
      } else {
        FilesExplorerPane(store: store, compact: true)
          .transition(reduceMotion ? .opacity : .move(edge: .leading))
      }
    }
    .animation(reduceMotion ? nil : .snappy(duration: 0.25), value: store.openTarget)
  }

  #if !os(watchOS)
    @ViewBuilder private var split: some View {
      #if os(macOS)
        HSplitView {
          FilesExplorerPane(store: store, compact: false)
            .frame(minWidth: 220, idealWidth: 280, maxWidth: 440)
          detail.frame(minWidth: 320, maxWidth: .infinity)
        }
      #else
        HStack(spacing: 0) {
          FilesExplorerPane(store: store, compact: false)
            .frame(width: 300)
          Divider()
          detail.frame(maxWidth: .infinity)
        }
      #endif
    }

    @ViewBuilder private var detail: some View {
      if let target = store.openTarget {
        FileViewerView(
          model: store.document(for: target), roots: store.projectRoots, onBack: nil,
          onRevealDirectory: { path in
            store.expand(path)
            store.selectedPath = path
          }
        )
        .id(target.id)
      } else {
        ContentUnavailableView(
          "No file selected", systemImage: "doc.text.magnifyingglass",
          description: Text("Choose a file in the explorer to read it here."))
      }
    }
  #endif
}

// MARK: - Explorer

struct FilesExplorerPane: View {
  @ObservedObject var store: FilesExplorerStore
  let compact: Bool
  #if !os(watchOS)
    @State private var pathDialog: FilesPathDialog.Mode?
  #endif

  var body: some View {
    VStack(spacing: 0) {
      #if !os(watchOS)
        header
        if !store.backgroundDrafts.isEmpty {
          Menu {
            ForEach(store.backgroundDrafts) { target in
              Button(target.path + (target.manual ? " (by path)" : "")) {
                store.open(path: target.path, manual: target.manual, line: target.line)
              }
            }
          } label: {
            Label("Unsaved drafts (\(store.backgroundDrafts.count))", systemImage: "pencil.line")
          }
          .padding(.horizontal, 10)
          .padding(.bottom, 6)
        }
        Divider()
      #endif
      searchBar
      if let path = store.context.browsePath {
        browseBanner(path)
      }
      content
    }
    #if !os(watchOS)
      .sheet(item: $pathDialog) { mode in
        FilesPathDialog(mode: mode) { input in
          switch mode {
          case .open: return store.open(input: input)
          case .browse: return store.browse(input: input)
          }
        }
      }
    #endif
  }

  #if !os(watchOS)
    private var header: some View {
      HStack(spacing: 8) {
        Text("Explorer")
          .font(.headline)
          .accessibilityAddTraits(.isHeader)
        if store.rootListing.refreshing {
          ProgressView().controlSize(.small)
            .accessibilityLabel("Refreshing files")
        }
        Spacer(minLength: 0)
        Button {
          store.refresh()
        } label: {
          Label("Refresh", systemImage: "arrow.clockwise")
            .labelStyle(.iconOnly).actionTarget()
        }
        .buttonStyle(.borderless)
        .help("Refresh files")
        optionsMenu
        #if os(macOS)
          MacPanelClose()
        #endif
      }
      .padding(.horizontal, 12)
      #if os(macOS)
        .frame(height: 36)
      #else
        .padding(.vertical, 8)
      #endif
    }

    private var optionsMenu: some View {
      Menu {
        Button("Open File by Path…") { pathDialog = .open }
        Button("Browse Folder…") { pathDialog = .browse }
        Divider()
        Picker("Sort By", selection: $store.sort) {
          ForEach(FilesSort.allCases) { sort in
            Text(sort.label).tag(sort)
          }
        }
        Button {
          store.direction = store.direction.toggled
        } label: {
          Label(
            store.direction == .asc ? "Ascending" : "Descending",
            systemImage: store.direction == .asc ? "arrow.up" : "arrow.down")
        }
        Divider()
        Toggle("Show Ignored Files", isOn: $store.showIgnored)
      } label: {
        Label("More options", systemImage: "ellipsis.circle")
          .labelStyle(.iconOnly).actionTarget()
      }
      .menuStyle(.button)
      .buttonStyle(.borderless)
      .menuIndicator(.hidden)
      .fixedSize()
      .help("More options")
    }
  #endif

  private var searchBar: some View {
    VStack(alignment: .leading, spacing: 6) {
      HStack(spacing: 6) {
        Image(systemName: "magnifyingglass")
          .foregroundStyle(.secondary)
          .accessibilityHidden(true)
        TextField("Search files and folders", text: $store.searchText)
          .autocorrectionDisabled()
          #if os(iOS)
            .textInputAutocapitalization(.never)
          #endif
          .onSubmit {
            if let first = store.searchResults?.entries.first {
              store.activateSearchResult(first)
            }
          }
          .accessibilityLabel("Search project files and folders")
        if !store.searchText.isEmpty {
          Button {
            store.clearSearch()
          } label: {
            Image(systemName: "xmark.circle.fill")
              .foregroundStyle(.secondary).actionTarget()
          }
          .buttonStyle(.plain)
          .accessibilityLabel("Clear search")
          #if !os(watchOS)
            .keyboardShortcut(.cancelAction)
          #endif
        }
      }
      #if !os(watchOS)
        .padding(.horizontal, 8)
        .frame(minHeight: NativeLayout.target)
        .background(.quaternary.opacity(0.6), in: RoundedRectangle(cornerRadius: 8))
      #endif
      if store.projectRoots.count > 1 && store.isSearching {
        Picker("Search scope", selection: $store.searchRoot) {
          Text("All project roots").tag(String?.none)
          ForEach(store.projectRoots, id: \.self) { root in
            Text(FilesPaths.basename(root)).tag(String?.some(root))
          }
        }
        #if !os(watchOS)
          .pickerStyle(.menu)
        #endif
        .font(.caption)
      }
    }
    .padding(.horizontal, compact ? 12 : 10)
    .padding(.vertical, 8)
  }

  private func browseBanner(_ path: String) -> some View {
    HStack(spacing: 8) {
      Image(systemName: store.context.isLive ? "folder" : "folder.badge.questionmark")
        .foregroundStyle(.secondary)
        .accessibilityHidden(true)
      Text(path)
        .font(.caption)
        .lineLimit(1)
        .truncationMode(.head)
        .help(path)
        .accessibilityLabel("Browsing \(path)")
      Spacer(minLength: 0)
      Button {
        store.browseUp()
      } label: {
        Label("Parent folder", systemImage: "arrow.up")
          .labelStyle(.iconOnly)
      }
      .disabled(store.browseParent == nil)
      .help("Parent folder")
      Button {
        store.exitBrowse()
      } label: {
        Label("Back to project", systemImage: "arrow.uturn.backward")
          .labelStyle(.iconOnly)
      }
      .help("Back to project files")
    }
    .buttonStyle(.borderless)
    .padding(.horizontal, 12)
    .padding(.vertical, 6)
    .background(.quaternary.opacity(0.35))
  }

  @ViewBuilder private var content: some View {
    if store.isSearching {
      FilesSearchList(store: store)
    } else {
      FilesTreeList(store: store, compact: compact)
    }
  }
}

// MARK: - Tree

struct FilesTreeList: View {
  @ObservedObject var store: FilesExplorerStore
  let compact: Bool

  var body: some View {
    let listing = store.rootListing
    Group {
      if !listing.loaded, let failure = listing.failure, case .unavailable = failure.kind {
        VStack(spacing: 10) {
          ProgressView()
          Text("Waiting for the workspace worker…").font(.callout).foregroundStyle(.secondary)
          if let detail = failure.supplement ?? failure.detail {
            Text(detail).font(.caption).foregroundStyle(.tertiary)
          }
          Button("Retry") { store.refresh() }
            .buttonStyle(.borderless)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .accessibilityElement(children: .contain)
      } else if !listing.loaded, let failure = listing.failure {
        FilesErrorState(
          title: failure.treeTitle, message: failure.treeDescription,
          detail: failure.isAccessDenied ? nil : failure.supplement,
          systemImage: failure.isPrivacyBlocked ? "lock.shield" : "exclamationmark.triangle",
          retry: { store.refresh() })
      } else if !listing.loaded {
        FilesLoadingState(label: "Loading workspace files")
      } else if store.rows.isEmpty && !listing.truncated && !listing.stale {
        ContentUnavailableView {
          Label(store.context == .project ? "No project files" : "Empty folder", systemImage: "folder")
        } description: {
          Text(
            store.context == .project
              ? "The workspace has no readable project roots."
              : (store.showIgnored ? "This folder has no entries." : "No visible entries. Ignored files are hidden."))
        }
      } else {
        list(listing)
      }
    }
  }

  private func list(_ listing: FilesExplorerStore.Listing) -> some View {
    ScrollViewReader { proxy in
      List {
        if listing.stale, let failure = listing.failure {
          FilesInlineNotice(
            systemImage: "exclamationmark.arrow.triangle.2.circlepath",
            text: "Couldn't refresh · showing the last listing",
            detail: failure.detail ?? failure.supplement, actionTitle: "Retry",
            action: { store.refresh() })
        }
        if listing.truncated {
          FilesInlineNotice(systemImage: "ellipsis", text: "Directory list truncated. Open missing files by path.",
                            actionTitle: "Refresh", action: { store.refresh() })
        }
        ForEach(store.rows) { row in
          switch row {
          case .entry(let visible):
            FilesTreeRowView(
              store: store, visible: visible,
              expanded: store.expanded.contains(visible.entry.path),
              selected: store.selectedPath == visible.entry.path
            )
            .id(visible.entry.path)
            .listRowInsets(EdgeInsets(top: 0, leading: 6, bottom: 0, trailing: 6))
            #if !os(watchOS)
              .listRowSeparator(.hidden)
            #endif
          case .status(let parent, let depth, let notice):
            FilesDirectoryStatusRow(
              notice: notice, depth: depth, retry: { store.retryDirectory(parent) }
            )
            .listRowInsets(EdgeInsets(top: 0, leading: 6, bottom: 0, trailing: 6))
            #if !os(watchOS)
              .listRowSeparator(.hidden)
            #endif
          }
        }
        #if os(watchOS)
          FilesWatchOptions(store: store)
        #endif
      }
      .listStyle(.plain)
      #if os(macOS)
        .environment(\.defaultMinListRowHeight, 22)
      #endif
      #if !os(watchOS)
        .focusable()
        .focusEffectDisabled()
        .onKeyPress(.upArrow) { key(.up, proxy) }
        .onKeyPress(.downArrow) { key(.down, proxy) }
        .onKeyPress(.leftArrow) { key(.left, proxy) }
        .onKeyPress(.rightArrow) { key(.right, proxy) }
        .onKeyPress(.return) {
          guard let path = store.selectedPath,
            let entry = store.rows.compactMap(\.visibleEntry).first(where: { $0.entry.path == path })
          else { return .ignored }
          store.activate(entry.entry)
          return .handled
        }
        .accessibilityLabel("Workspace files")
      #endif
    }
  }

  #if !os(watchOS)
    private func key(_ move: FilesExplorerStore.Move, _ proxy: ScrollViewProxy) -> KeyPress.Result {
      store.handle(move)
      if let path = store.selectedPath { proxy.scrollTo(path) }
      return .handled
    }
  #endif
}

struct FilesTreeRowView: View {
  @ObservedObject var store: FilesExplorerStore
  let visible: FilesVisibleEntry
  let expanded: Bool
  let selected: Bool
  @ScaledMetric(relativeTo: .body) private var indent: CGFloat = 14

  var body: some View {
    let entry = visible.entry
    Button {
      store.activate(entry)
    } label: {
      HStack(spacing: 4) {
        Color.clear.frame(width: CGFloat(visible.depth) * indent, height: 1)
        Image(systemName: expanded ? "chevron.down" : "chevron.right")
          .font(.caption2.weight(.semibold))
          .foregroundStyle(.secondary)
          .frame(width: 12)
          .opacity(entry.isDirectory ? 1 : 0)
        Image(systemName: FilesIcons.symbol(for: entry, expanded: expanded))
          .foregroundStyle(entry.isDirectory ? Color.accentColor : Color.secondary)
          .frame(width: 18)
        Text(entry.name)
          .lineLimit(1)
          .truncationMode(.middle)
          .foregroundStyle(entry.ignored ? .secondary : .primary)
          .italic(entry.ignored)
        Spacer(minLength: 4)
        if let zone = entry.privacyZone, zone.name != "normal" {
          Circle()
            .fill(FilesIcons.zoneColor(zone))
            .frame(width: 7, height: 7)
            #if !os(watchOS)
              .help("Zone: \(zone.name). Allowed destinations: \(zone.destinationsSummary).")
            #endif
            .accessibilityHidden(true)
        }
      }
      .padding(.vertical, 3)
      .padding(.horizontal, 4)
      .contentShape(Rectangle())
      .background(
        RoundedRectangle(cornerRadius: 5)
          .fill(selected ? Color.accentColor.opacity(0.18) : Color.clear))
    }
    .buttonStyle(.plain)
    .accessibilityLabel(entry.name)
    .accessibilityValue(accessibilityValue(entry))
    .accessibilityHint(entry.isDirectory ? (expanded ? "Collapses the folder" : "Expands the folder") : "Opens the file")
    .accessibilityAddTraits(selected ? [.isButton, .isSelected] : .isButton)
    .accessibilityAction(named: entry.isDirectory ? (expanded ? "Collapse" : "Expand") : "Open") {
      store.activate(entry)
    }
    #if !os(watchOS)
      .contextMenu {
        if entry.isDirectory {
          Button(expanded ? "Collapse" : "Expand") { store.toggle(entry.path) }
          if store.context.isLive {
            Button("Browse This Folder") { store.browse(path: entry.path, project: true) }
          } else {
            Button("Browse This Folder") { store.browse(path: entry.path, project: false) }
          }
        } else {
          Button("Open") { store.activate(entry) }
        }
        Button("Copy Path") { FilesPlatform.copy(entry.path) }
      }
    #endif
  }

  private func accessibilityValue(_ entry: FilesEntry) -> String {
    var parts: [String] = []
    if entry.isDirectory {
      parts.append(expanded ? "Folder, expanded" : "Folder, collapsed")
    } else {
      parts.append("File")
      if let size = entry.size { parts.append(FilesFormat.byteCount(size)) }
    }
    if entry.ignored { parts.append("Ignored") }
    if let zone = entry.privacyZone, zone.name != "normal" { parts.append("Privacy zone \(zone.name)") }
    return parts.joined(separator: ", ")
  }
}

struct FilesDirectoryStatusRow: View {
  let notice: FilesDirectoryNotice
  let depth: Int
  let retry: () -> Void
  @ScaledMetric(relativeTo: .body) private var indent: CGFloat = 14

  var body: some View {
    HStack(spacing: 6) {
      Color.clear.frame(width: CGFloat(depth) * indent + 16, height: 1)
      switch notice {
      case .loading:
        ProgressView().controlSize(.small)
        Text("Loading…").foregroundStyle(.secondary)
      case .waiting:
        ProgressView().controlSize(.small)
        Text("Waiting for the workspace worker…").foregroundStyle(.secondary).lineLimit(2)
        Button("Retry", action: retry).buttonStyle(.borderless)
      case .empty:
        Text("Empty folder").foregroundStyle(.tertiary)
      case .truncated:
        Image(systemName: "ellipsis").foregroundStyle(.secondary)
        Text("Directory list truncated. Open missing files by path.").foregroundStyle(.secondary)
        Button("Refresh", action: retry).buttonStyle(.borderless)
      case .failed(let message):
        Image(systemName: "exclamationmark.triangle.fill").foregroundStyle(.orange)
        Text(message).foregroundStyle(.secondary).lineLimit(2)
        Button("Retry", action: retry).buttonStyle(.borderless)
      case .stale(let message):
        Image(systemName: "clock.arrow.circlepath").foregroundStyle(.orange)
        Text("\(message) · showing last listing").foregroundStyle(.secondary).lineLimit(2)
        Button("Retry", action: retry).buttonStyle(.borderless)
      }
      Spacer(minLength: 0)
    }
    .font(.caption)
    .padding(.vertical, 2)
    .accessibilityElement(children: .contain)
  }
}

// MARK: - Search

struct FilesSearchList: View {
  @ObservedObject var store: FilesExplorerStore

  var body: some View {
    List {
      Section {
        HStack(spacing: 6) {
          if store.searchPending && store.searchResults == nil && store.searchFailure == nil {
            ProgressView().controlSize(.small)
          }
          Text(store.searchStatus)
            .font(.caption)
            .foregroundStyle(store.searchFailure != nil ? .orange : .secondary)
          Spacer(minLength: 0)
          if store.canRefreshSearch {
            Button(store.searchFailure != nil ? "Retry" : "Refresh") { store.refreshSearch() }
              .buttonStyle(.borderless)
              .font(.caption)
          }
        }
        .accessibilityElement(children: .contain)
        .accessibilityAddTraits(.updatesFrequently)
      }
      ForEach(store.searchResults?.entries ?? []) { entry in
        Button {
          store.activateSearchResult(entry)
        } label: {
          HStack(alignment: .top, spacing: 8) {
            Image(systemName: FilesIcons.symbol(for: entry, expanded: false))
              .foregroundStyle(entry.isDirectory ? Color.accentColor : Color.secondary)
              .frame(width: 18)
            VStack(alignment: .leading, spacing: 2) {
              Text(entry.name).lineLimit(1)
              if let relative = entry.relativePath {
                Text(relative)
                  .font(.caption)
                  .foregroundStyle(.secondary)
                  .lineLimit(1)
                  .truncationMode(.middle)
              }
              Text(detail(entry))
                .font(.caption2)
                .foregroundStyle(.tertiary)
                .lineLimit(1)
                .truncationMode(.middle)
            }
            Spacer(minLength: 0)
          }
          .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        #if !os(watchOS)
          .help(entry.path)
        #endif
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(entry.name)
        .accessibilityValue(detail(entry))
        .accessibilityHint(entry.isDirectory ? "Browses the folder" : "Opens the file")
      }
    }
    .listStyle(.plain)
  }

  private func detail(_ entry: FilesEntry) -> String {
    var parts: [String] = []
    if let root = entry.root { parts.append(FilesPaths.basename(root)) }
    parts.append(entry.isDirectory ? "Folder" : "File")
    if let size = entry.size { parts.append(FilesFormat.byteCount(size)) }
    if entry.ignored { parts.append("Ignored") }
    if let zone = entry.privacyZone { parts.append(zone.name) }
    return parts.joined(separator: " · ")
  }
}

#if os(watchOS)
  struct FilesWatchOptions: View {
    @ObservedObject var store: FilesExplorerStore

    var body: some View {
      Section("Options") {
        Picker("Sort", selection: $store.sort) {
          ForEach(FilesSort.allCases) { sort in Text(sort.label).tag(sort) }
        }
        Toggle("Descending", isOn: Binding(
          get: { store.direction == .desc },
          set: { store.direction = $0 ? .desc : .asc }))
        Toggle("Show ignored", isOn: $store.showIgnored)
        Button("Refresh") { store.refresh() }
      }
    }
  }
#endif

// MARK: - Path dialog

#if !os(watchOS)
  struct FilesPathDialog: View {
    enum Mode: String, Identifiable {
      case open, browse
      var id: String { rawValue }
    }

    let mode: Mode
    /// Returns an error message to show, or nil when the path was accepted.
    let submit: (String) -> String?
    @Environment(\.dismiss) private var dismiss
    @State private var path = ""
    @State private var error: String?
    @FocusState private var focused: Bool

    var body: some View {
      #if os(macOS)
        fields.frame(minWidth: 360, idealWidth: 460)
      #else
        NavigationStack {
          ScrollView { fields }
            .scrollBounceBehavior(.basedOnSize)
            .navigationTitle(mode == .browse ? "Browse Folder" : "Open File by Path")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
              ToolbarItem(placement: .cancellationAction) { Button("Cancel", role: .cancel) { dismiss() } }
              ToolbarItem(placement: .confirmationAction) {
                Button(mode == .browse ? "Browse" : "Open", action: accept)
              }
            }
        }
        .presentationDetents([.medium, .large])
        .presentationDragIndicator(.visible)
      #endif
    }

    private var fields: some View {
      VStack(alignment: .leading, spacing: 12) {
        #if os(macOS)
          Text(mode == .browse ? "Browse Folder" : "Open File by Path").font(.headline)
        #endif
        Text("Enter an absolute path. This does not change project search roots.")
          .font(.callout)
          .foregroundStyle(.secondary)
        TextField("Absolute path", text: $path)
          .textFieldStyle(.roundedBorder)
          .font(.system(.body, design: .monospaced))
          .autocorrectionDisabled()
          #if os(iOS)
            .textInputAutocapitalization(.never)
            .keyboardType(.URL)
          #endif
          .focused($focused)
          .onSubmit(accept)
          .onChange(of: path) { _, _ in error = nil }
          .accessibilityLabel("Absolute path")
        if let error {
          Label(error, systemImage: "exclamationmark.circle")
            .font(.callout)
            .foregroundStyle(.red)
            .accessibilityAddTraits(.isStaticText)
        }
        #if os(macOS)
        HStack {
          Spacer()
          Button("Cancel", role: .cancel) { dismiss() }
            .keyboardShortcut(.cancelAction)
          Button(mode == .browse ? "Browse" : "Open", action: accept)
            .keyboardShortcut(.defaultAction)
            .buttonStyle(.borderedProminent)
        }
        #endif
      }
      .padding(20)
      .onAppear { focused = true }
    }

    private func accept() {
      if let message = submit(path) {
        error = message
      } else {
        dismiss()
      }
    }
  }
#endif

// MARK: - Shared pieces

struct FilesLoadingState: View {
  let label: String

  var body: some View {
    VStack(spacing: 10) {
      ProgressView()
      Text(label).font(.callout).foregroundStyle(.secondary)
    }
    .frame(maxWidth: .infinity, maxHeight: .infinity)
    .accessibilityElement(children: .combine)
  }
}

struct FilesErrorState: View {
  let title: String
  let message: String
  var detail: String?
  var systemImage = "exclamationmark.triangle"
  var retry: (() -> Void)?

  var body: some View {
    ContentUnavailableView {
      Label(title, systemImage: systemImage)
    } description: {
      VStack(spacing: 6) {
        Text(message)
        if let detail, detail != message {
          Text(detail)
            .font(.caption)
            .foregroundStyle(.secondary)
            #if !os(watchOS)
              .textSelection(.enabled)
            #endif
        }
      }
    } actions: {
      if let retry {
        Button(action: retry) {
          Label("Retry", systemImage: "arrow.clockwise")
        }
      }
    }
  }
}

struct FilesInlineNotice: View {
  let systemImage: String
  let text: String
  var detail: String?
  var actionTitle: String?
  var action: (() -> Void)?

  var body: some View {
    HStack(alignment: .firstTextBaseline, spacing: 6) {
      Image(systemName: systemImage)
        .foregroundStyle(.orange)
        .accessibilityHidden(true)
      VStack(alignment: .leading, spacing: 2) {
        Text(text)
        if let detail {
          Text(detail).foregroundStyle(.secondary).lineLimit(3)
        }
      }
      Spacer(minLength: 0)
      if let actionTitle, let action {
        Button(action: action) {
          Text(actionTitle).fixedSize().actionTarget()
        }.buttonStyle(.borderless)
      }
    }
    .font(.caption)
    .padding(.vertical, 4)
    .accessibilityElement(children: .contain)
  }
}

enum FilesIcons {
  static func symbol(for entry: FilesEntry, expanded: Bool) -> String {
    if entry.isDirectory { return expanded ? "folder.fill" : "folder" }
    return fileSymbol(entry.name)
  }

  /// Web `fileTypeIcon` categories mapped to SF Symbols.
  static func fileSymbol(_ name: String) -> String {
    let lower = name.lowercased()
    if lower == "dockerfile" || lower == "makefile" { return "gearshape" }
    let ext = lower.contains(".") ? String(lower.split(separator: ".").last ?? "") : ""
    if ext.isEmpty { return "doc" }
    switch ext {
    case "c", "cc", "cpp", "cs", "css", "cxx", "go", "h", "hpp", "htm", "html", "java", "js",
      "jsx", "kt", "kts", "lua", "php", "py", "rb", "rs", "scss", "sh", "sql", "swift", "ts",
      "tsx", "vue":
      return "chevron.left.forwardslash.chevron.right"
    case "json", "jsonl": return "curlybraces"
    case "log", "md", "mdx", "pdf", "rst", "txt": return "doc.text"
    case "csv", "ods", "tsv", "xls", "xlsx": return "tablecells"
    case "conf", "config", "env", "ini", "properties", "toml", "xml", "yaml", "yml":
      return "gearshape"
    case "avif", "bmp", "gif", "ico", "jpeg", "jpg", "png", "svg", "webp": return "photo"
    case "7z", "bz2", "gz", "rar", "tar", "tgz", "zip": return "doc.zipper"
    case "db", "sqlite", "sqlite3": return "cylinder"
    default: return "doc"
    }
  }

  static func zoneColor(_ zone: FilesPrivacyZone) -> Color {
    switch zone.name {
    case "blocked": return .red
    case "secrets": return .orange
    case "normal": return .gray
    default: return .blue
    }
  }
}

enum FilesPlatform {
  static var canCopy: Bool {
    #if os(watchOS)
      return false
    #else
      return true
    #endif
  }

  static func copy(_ text: String) {
    #if os(iOS)
      UIPasteboard.general.string = text
    #elseif os(macOS)
      NSPasteboard.general.clearContents()
      NSPasteboard.general.setString(text, forType: .string)
    #endif
  }
}
