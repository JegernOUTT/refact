import SwiftUI

enum Destination: String, CaseIterable, Identifiable, Hashable {
  case chats = "Chats"
  case active = "Active chats"
  case layouts = "Workspaces"
  case files = "Files"
  case git = "Git"
  case agents = "Agents"
  case scripts = "Python workspace"
  case apps = "Apps"
  case browser = "Browser"
  var id: Self { self }
  var symbol: String {
    switch self {
    case .chats: return "bubble.left.and.bubble.right"
    case .active: return "waveform.path.ecg"
    case .layouts: return "rectangle.split.2x1"
    case .git: return "arrow.triangle.branch"
    case .agents: return "person.2"
    case .scripts: return "chevron.left.forwardslash.chevron.right"
    case .files: return "folder"
    case .apps: return "square.grid.2x2"
    case .browser: return "globe"
    }
  }
}

struct Workspace: View {
  @ObservedObject var model: WorkspaceModel
  @ObservedObject var bus: EventBus
  let disconnect: () -> Void
  @State private var destination: Destination = .chats
  @State private var path = [String]()
  @State private var query = ""
  @State private var linkedFile: String?
  @State private var linkedApp: String?
  @State private var historyKey = 0
  @State private var activityKey = 0
  @State private var confirmDisconnect = false
  @State private var showingAlerts = false
  @State private var initialNavigation = false
  #if os(macOS)
    @State private var panelWidths: [Destination: CGFloat] = [:]
    @State private var resizeOrigin: CGFloat?
  #endif
  private var destinations: [Destination] {
    Destination.allCases.filter {
      (!model.api.isMember || $0 != .browser)
        && (model.api.workspaceCaller != nil || $0 != .layouts)
    }
  }
  var body: some View {
    Group {
      #if os(macOS)
        macWorkspace
      #else
        NavigationStack(path: $path) {
          Group {
            #if os(watchOS)
              directory
            #else
              if destination == .chats || destination == .active {
                directory
              } else {
                surface(destination)
              }
            #endif
          }.navigationTitle(destination.rawValue)
          .toolbar {
            ToolbarItem(placement: .cancellationAction) {
              #if os(watchOS)
                alertButton
              #else
                Menu {
                  ForEach(destinations) { d in
                    Button {
                      destination = d
                      query = ""
                    } label: {
                      Label(d.rawValue, systemImage: d.symbol)
                    }
                  }
                  Divider()
                  alertButton
                  Button("Disconnect", role: .destructive) { confirmDisconnect = true }
                } label: {
                  Label("Explore", systemImage: "sidebar.left")
                }
              #endif
            }
            #if os(watchOS)
              ToolbarItem(placement: .primaryAction) {
                Button("Disconnect", systemImage: "power") { confirmDisconnect = true }.labelStyle(.iconOnly)
              }
            #else
              if destination == .chats || destination == .active {
                ToolbarItem(placement: .primaryAction) {
                  HStack { alertButton; createButton }.labelStyle(.iconOnly)
                }
              }
            #endif
          }
          .navigationDestination(for: String.self) { id in
            conversation(id)
              #if os(iOS)
                .navigationBarTitleDisplayMode(.inline)
                .toolbar {
                  ToolbarItem(placement: .primaryAction) {
                    Menu {
                      alertButton
                      Divider()
                      ForEach(destinations) { d in
                        Button {
                          path = []
                          destination = d
                          query = ""
                        } label: {
                          Label(d.rawValue, systemImage: d.symbol)
                        }
                      }
                    } label: {
                      Label("Explore", systemImage: "sidebar.left")
                    }
                  }
                }
              #endif
          }
        }
        .onAppear {
          if !initialNavigation {
            initialNavigation = true
            if let id = model.selected { path = [id] }
          }
        }
        .onChange(of: model.tabs) { _, tabs in path.removeAll { !tabs.contains($0) } }
      #endif
    }
    .safeAreaInset(edge: .top, spacing: 0) {
      if bus.status != "connected" && bus.status != "idle" {
        HStack {
          Label(
            bus.error ?? (bus.status == "failed" ? "Connection failed" : "Connecting…"),
            systemImage: "wifi.exclamationmark")
          Spacer()
          if bus.status == "failed" { Button("Disconnect") { confirmDisconnect = true } }
        }
        .font(.caption).padding(6).background(.regularMaterial)
      }
    }
    .alert("Disconnect and clear local drafts?", isPresented: $confirmDisconnect) {
      Button("Disconnect", role: .destructive, action: disconnect)
      Button("Cancel", role: .cancel) { confirmDisconnect = false }
    }
    .sheet(isPresented: $showingAlerts) { AlertInbox(model: model, bus: bus, open: openAlert) }
    .onChange(of: model.alerts.pendingOpen, initial: true) { _, _ in revealAlert() }
    .onChange(of: bus.status) { _, _ in revealAlert() }
    .onChange(of: model.hasSnapshot, initial: true) { _, _ in revealAlert() }
    .task(id: model.alerts.retry) { await model.alerts.watch(bus) }
    .task(id: historyKey) { await model.watchHistory() }
    .task(id: activityKey) { await model.watchActivity() }
  }

  private var alertButton: some View {
    Button { showingAlerts = true } label: {
      Label("Alerts", systemImage: model.alerts.unread > 0 ? "bell.badge.fill" : "bell")
    }.accessibilityValue("\(model.alerts.unread) unread")
  }

  private func openAlert(_ id: String) {
    model.alerts.requestOpen(id)
    revealAlert()
  }

  private func revealAlert() {
    guard let chat = model.resolveAlert() else { return }
    showingAlerts = false
    destination = .chats
    query = ""
    #if os(macOS)
      model.navigation.show(nil)
    #endif
    select(chat)
  }

  private var identity: String {
    let api = model.api
    let project = api.account["projectId"].txNonBlank ?? api.projectID
    let who = api.account["caller"]["account"]["username"].txNonBlank ?? (api.isMember ? "Member" : "Owner")
    return [project, ConnectAddress.displayHost(api.baseURL), who].filter { !$0.isEmpty }.joined(separator: " · ")
  }

  #if !os(watchOS)
  @ViewBuilder private func surface(_ d: Destination) -> some View {
    switch d {
    case .layouts:
      WorkspaceLayoutsView(sync: model.workspaceSync, title: model.title, current: nil) { layout in
        #if os(macOS)
          model.requestedLayout = layout
          model.navigation.show(nil)
        #else
          if let id = layout.focusedChat ?? layout.chats.first { select(id) }
        #endif
      }
    case .git:
      GitPanel(model: model)
    case .agents, .scripts:
      ProjectPanel(model: model, section: d) { id in
        destination = .chats
        #if os(macOS)
          model.navigation.show(nil)
        #endif
        query = ""
        select(id)
      }.id(d)
    case .files:
      FilesView(store: model.files, initialPath: linkedFile)
        .onAppear { linkedFile = nil }
        .onChange(of: linkedFile) { _, value in if value != nil { linkedFile = nil } }
    case .apps:
      AppsView(api: model.api, bus: bus, chatID: model.selected, linkedApp: linkedApp)
        #if os(macOS)
          .environment(\.macAppSession, model.selected.map { model.session(for: $0).apps })
        #endif
        .id(model.selected)
        .onAppear { linkedApp = nil }
        .onChange(of: linkedApp) { _, value in if value != nil { linkedApp = nil } }
    case .browser: BrowserView(api: model.api, bus: bus)
    default: EmptyView()
    }
  }
  #endif
  private func conversation(_ id: String) -> some View {
    @Bindable var editor = model.drafts.editor(for: id)
    let composer = model.controller(for: id)
    return ConversationView(api: model.api, bus: bus, id: id, draft: $editor.text, composer: composer)
    .id(id)
    .richInternalLinkHandler { url in
      guard let link = WorkspaceLink(url) else { return false }
      switch link {
      case .chat(let chat):
        destination = .chats
        select(chat)
      #if os(watchOS)
      case .file, .app: return false
      #else
      case .file(let file):
        linkedFile = file
        path = []
        #if os(macOS)
          model.navigation.show(.files)
        #else
          destination = .files
        #endif
      case .app(let app):
        linkedApp = app
        path = []
        #if os(macOS)
          model.navigation.show(.apps)
        #else
          destination = .apps
        #endif
      #endif
      }
      return true
    }
  }
  private func select(_ id: String) {
    model.open(id)
    #if !os(macOS)
      path = [id]
    #endif
  }
  private func createChat() {
    guard bus.status == "connected", !model.creating else { return }
    Task {
      model.commandError = nil
      do {
        let id = try await model.create()
        select(id)
      } catch { model.commandError = error.localizedDescription }
    }
  }
  private var createButton: some View {
    Button(action: createChat) {
      Label("New chat", systemImage: "square.and.pencil")
    }
    .disabled(model.creating || bus.status != "connected")
    #if os(macOS)
      .keyboardShortcut("n", modifiers: [.command, .shift])
    #endif
  }
  private var directory: some View {
    let active = destination == .active
    let activeIDs = Set(model.active.map(\.id))
    let source = active ? model.active : model.history.entries
    let rows = query.isEmpty ? source : source.filter { $0.title.localizedCaseInsensitiveContains(query) }
    return List {
      #if os(iOS)
        Label(identity, systemImage: "server.rack").font(.caption).foregroundStyle(.secondary).lineLimit(2)
      #endif
      if let error = model.commandError { Text(error).foregroundStyle(.red) }
      if let error = active ? model.activityError : model.historyError {
        Text(error)
        Button("Retry") {
          bus.resume()
          if active { activityKey += 1 } else { historyKey += 1 }
        }
      } else if !active && !model.hasSnapshot {
        ProgressView("Loading chats…")
      } else if rows.isEmpty {
        Text(query.isEmpty ? (active ? "No active chats" : "No chats yet") : "No matching chats")
          .foregroundStyle(.secondary)
      }
      ForEach(rows) { row in
        Button {
          select(row.id)
        } label: {
          VStack(alignment: .leading, spacing: 3) {
            Text(row.title).fontWeight(.medium).lineLimit(2).multilineTextAlignment(.leading)
            HStack(spacing: 4) {
              if row.requiresAttention {
                HStack(spacing: 4) {
                  Image(systemName: "exclamationmark.circle").foregroundStyle(.orange).accessibilityHidden(true)
                  Text("Needs attention")
                }.layoutPriority(1)
              } else if activeIDs.contains(row.id) {
                HStack(spacing: 4) {
                  Image(systemName: "waveform.path.ecg").foregroundStyle(.tint).accessibilityHidden(true)
                  Text("Active")
                }.layoutPriority(1)
              }
              #if !os(watchOS)
                if !row.subtitle.isEmpty {
                  Text(row.subtitle).foregroundStyle(.secondary).truncationMode(.middle)
                }
              #endif
            }
            .font(.caption).lineLimit(1)
          }
          .frame(maxWidth: .infinity, minHeight: NativeLayout.target, alignment: .leading)
          .contentShape(Rectangle())
        }.buttonStyle(.plain)
          #if os(watchOS)
            .accessibilityValue(row.subtitle)
          #elseif os(macOS)
            .listRowBackground(
              row.id == model.selected ? Color.accentColor.opacity(0.12) : Color.clear)
          #endif
      }
      if !active, let cursor = model.history.next {
        if let error = model.pageError {
          Text(error)
          Button("Retry loading chats") {
            bus.resume()
            model.more()
          }
        } else {
          ProgressView().frame(maxWidth: .infinity).id(cursor).onAppear { model.more() }
        }
      }
    }
    #if os(macOS)
      .listStyle(.sidebar)
    #endif
    #if os(iOS)
      .searchable(text: $query, placement: .navigationBarDrawer(displayMode: .always), prompt: "Search chats")
    #elseif os(watchOS)
      .searchable(text: $query, prompt: "Search chats")
    #endif
  }
  #if os(macOS)
    private struct DockEntrance: ViewModifier {
      @Environment(\.accessibilityReduceMotion) private var reduce
      @State private var visible = false

      func body(content: Content) -> some View {
        content
          .opacity(visible || reduce ? 1 : 0)
          .offset(x: visible || reduce ? 0 : -12)
          .onAppear {
            withAnimation(reduce ? nil : .easeOut(duration: 0.16)) { visible = true }
          }
      }
    }

    private var macWorkspace: some View {
      let nav = model.navigation
      return GeometryReader { geometry in
        let dock = MacDockLayout(width: geometry.size.width, panel: nav.panel,
          requested: nav.panel.flatMap { panelWidths[$0] }, showList: nav.showsChats)
        HStack(spacing: 0) {
          MacRail(model: model, connected: bus.status == "connected", listVisible: dock.listWidth > 0, toggleList: {
            if dock.listWidth == 0 && nav.panel != nil { nav.show(nil) }
            nav.showsChats = dock.listWidth == 0
          }, create: createChat, disconnect: { confirmDisconnect = true },
            alerts: { showingAlerts = true }, unread: model.alerts.unread)
          Divider()
          if let panel = nav.panel {
            VStack(spacing: 0) {
              if panel != .git && panel != .files {
                HStack(spacing: 6) {
                  Label(panel.rawValue, systemImage: panel.symbol).font(.headline)
                  Spacer()
                  MacPanelClose()
                }.padding(.horizontal, 12).frame(height: 36)
                Divider()
              }
              if let notice = nav.notice {
                HStack {
                  Text(notice).font(.callout)
                  Spacer()
                  Button("Dismiss") { nav.notice = nil }
                }.padding(10)
              }
              surface(panel).frame(maxWidth: .infinity, maxHeight: .infinity)
            }
            .frame(width: dock.panelWidth).clipped()
            .modifier(DockEntrance())
            Divider().overlay {
              panelResize(panel, width: dock.panelWidth)
            }.zIndex(2)
          }
          if dock.listWidth > 0 {
            chatList.frame(width: dock.listWidth).clipped()
              .modifier(DockEntrance())
            Divider()
          }
          MacPanes(model: model, conversation: { id in
            AnyView(MacChatWorkspace(api: model.api, bus: bus, chatID: id, session: model.session(for: id).apps) {
              conversation(id)
            })
          }, newChat: createChat)
          .frame(minWidth: 340, maxWidth: .infinity, maxHeight: .infinity)
        }
        .onChange(of: nav.panel) { resizeOrigin = nil }
        .environment(\.macNavigation, nav)
      }
      .frame(minWidth: 720, minHeight: 490)
      .navigationTitle(model.selected.map(model.title) ?? "Refact")
      .navigationSubtitle(identity)
      .onChange(of: nav.request) { previous, target in
        if case .file = previous { model.files.cancelPendingLink() }
        if case .file(let path) = target {
          let files = model.files
          files.openLink(path) { [weak files] accepted in
            if !accepted { files?.dismissLinkNotice() }
            nav.resolve(.file(path), available: accepted)
          }
        }
      }
      .onChange(of: model.commandError) { _, error in
        if error != nil { nav.showsChats = true; nav.show(nil) }
      }
    }

    private func panelResize(_ panel: Destination, width: CGFloat) -> some View {
      Color.clear.frame(width: 8).contentShape(Rectangle())
        .pointerStyle(.columnResize)
        .gesture(DragGesture(minimumDistance: 1, coordinateSpace: .global)
          .onChanged { drag in
            let start = resizeOrigin ?? width
            resizeOrigin = start
            panelWidths[panel] = start + drag.translation.width
          }
          .onEnded { _ in resizeOrigin = nil })
        .onTapGesture(count: 2) { panelWidths[panel] = nil }
        .accessibilityElement()
        .accessibilityLabel("Resize \(panel.rawValue)")
        .accessibilityValue("\(Int(width)) points")
        .accessibilityAdjustableAction { direction in
          panelWidths[panel] = width + (direction == .increment ? 32 : -32)
        }
    }

    private var chatList: some View {
      VStack(spacing: 0) {
        HStack {
          Text("Chats").font(.headline)
          Spacer()
          let active = destination == .active
          Button { destination = active ? .chats : .active } label: {
            Label("Active", systemImage: "waveform.path.ecg").padding(.horizontal, 8).frame(height: 28)
              .background(Color.secondary.opacity(active ? 0.14 : 0), in: Capsule())
              .contentShape(Rectangle())
          }.buttonStyle(.plain).foregroundStyle(active ? Color.primary : Color.secondary)
            .help(active ? "Show all chats" : "Show active chats").accessibilityAddTraits(active ? .isSelected : [])
        }.padding(.horizontal, 12).frame(height: 36)
        HStack(spacing: 6) {
          Image(systemName: "magnifyingglass").foregroundStyle(.secondary)
          TextField("Search chats", text: $query).textFieldStyle(.plain)
          if !query.isEmpty {
            Button { query = "" } label: { Image(systemName: "xmark.circle.fill").actionTarget() }
              .buttonStyle(.plain).foregroundStyle(.secondary).accessibilityLabel("Clear search")
          }
        }.padding(.horizontal, 8).frame(height: 30)
          .background(.quaternary, in: RoundedRectangle(cornerRadius: 8))
          .padding(.horizontal, 12).padding(.bottom, 6)
        directory.scrollContentBackground(.hidden)
        Label(identity, systemImage: "server.rack")
          .font(.caption).foregroundStyle(.secondary).lineLimit(1).truncationMode(.middle)
          .help(identity).padding(.horizontal, 10).padding(.vertical, 6)
      }.background(.background.secondary)
    }
  #endif
}
