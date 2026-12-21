import SwiftUI

/// The project browser: tabs, address bar and the selected tab's live page, controlled with mouse,
/// touch and keyboard. Mirrors the web GUI's project browser tab surface; on Apple Watch it shows status.
struct BrowserView: View {
  let api: APIClient
  let bus: EventBus
  @StateObject private var session: BrowserSession
  @StateObject private var shell: BrowserShellController

  init(api: APIClient, bus: EventBus) {
    self.api = api
    self.bus = bus
    let session = BrowserSession(api: api, bus: bus)
    _session = StateObject(wrappedValue: session)
    _shell = StateObject(wrappedValue: BrowserShellController(api: api, permitted: session.permitted))
  }

  var body: some View {
    #if os(watchOS)
      BrowserWatchStatus(session: session, projectURL: api.baseURL)
        .onAppear { session.setVisible(true) }
        .onDisappear { session.setVisible(false) }
    #else
      BrowserWorkspace(session: session, shell: shell)
    #endif
  }
}

#if !os(watchOS)
  private struct BrowserWorkspace: View {
    @ObservedObject var session: BrowserSession
    @ObservedObject var shell: BrowserShellController
    @Environment(\.scenePhase) private var scenePhase
    @State private var draft = ""
    #if os(macOS)
      @Environment(\.macNavigation) private var navigation
    #endif
    @State private var finding = false
    @State private var keyboard = false
    @FocusState private var addressFocused: Bool

    private var canNavigate: Bool {
      session.selectedTab != nil && session.status?.connected == true && !session.selectedClosed
    }

    var body: some View {
      VStack(spacing: 0) {
        toolbar
        if !keyboard, let status = session.status, status.running, !status.tabs.isEmpty {
          tabStrip(status.tabs)
        }
        if !keyboard, session.permitted, session.status?.running == true {
          BrowserShellStrip(shell: shell, fence: session.shellFence, finding: $finding)
          if finding, let fence = session.shellFence {
            BrowserFindBar(shell: shell, fence: fence) { finding = false }
          }
        }
        Divider()
        stage.frame(maxWidth: .infinity, maxHeight: .infinity)
          .overlay(alignment: .top) {
            if let fence = session.shellFence { BrowserShellPrompt(shell: shell, fence: fence) }
          }
        if let error = shell.actionError {
          HStack(spacing: 8) {
            Label(error, systemImage: "exclamationmark.triangle").font(.caption).foregroundStyle(.orange)
              .lineLimit(3)
            Spacer(minLength: 4)
            Button("Dismiss") { shell.dismissError() }
              .buttonStyle(.borderless)
              .fixedSize()
          }
          .padding(.horizontal, 10)
          .padding(.vertical, 6)
          .background(.bar)
        }
        banner
      }
      .onAppear {
        session.setSceneActive(scenePhase != .background)
        session.setVisible(true)
        draft = session.selectedTab?.url ?? ""
        let target = session
        shell.onFollow = { [weak target] tab in target?.selectTab(tab) }
        shell.start()
      }
      .onDisappear {
        session.setVisible(false)
        shell.stop()
      }
      #if os(macOS)
        .onChange(of: navigation?.request, initial: true) { _, request in
          guard case .browser(let target) = request, let navigation else {
            session.cancelPinRequest()
            return
          }
          addressFocused = false
          shell.userSelectedTab()
          session.reveal(target) { [weak navigation] ok in
            navigation?.resolve(.browser(target), available: ok)
          }
        }
      #endif
      .onChange(of: scenePhase) { _, phase in session.setSceneActive(phase != .background) }
      .onChange(of: session.selectedTab?.url) { _, url in
        if !addressFocused { draft = url ?? "" }
      }
      .onChange(of: session.selectedTabID) { _, _ in
        if !addressFocused { draft = session.selectedTab?.url ?? "" }
      }
      .onChange(of: session.focusAddressRequest) { _, _ in addressFocused = true }
    }

    // MARK: Toolbar

    private var actionSize: CGFloat {
      #if os(iOS)
        44
      #else
        28
      #endif
    }

    private var toolbar: some View {
      HStack(spacing: 6) {
        if !keyboard {
          toolButton("Back", "chevron.backward") { await session.history("back") }
          toolButton("Forward", "chevron.forward") { await session.history("forward") }
          if session.navigating {
            toolButton("Stop Loading", "xmark") { await session.history("stop") }
          } else {
            toolButton("Reload", "arrow.clockwise") { await session.history("reload") }
          }
        }
        addressField
        #if os(macOS)
          if let fence = session.shellFence, let tab = session.selectedTab,
            session.statusFresh, canNavigate {
            RailPinButton(target: .browser(fence), title: tab.title.isEmpty ? "Browser tab" : tab.title)
          }
        #endif
        if session.status?.busy == true {
          ProgressView()
            .controlSize(.small)
            .help("The browser is busy")
            .accessibilityLabel("The browser is busy")
        }
        optionsMenu
      }
      .padding(.horizontal, 10)
      .padding(.vertical, 6)
    }

    private func toolButton(_ title: String, _ symbol: String, action: @escaping () async -> Void)
      -> some View
    {
      Button {
        Task { await action() }
      } label: {
        Image(systemName: symbol)
          .frame(minWidth: actionSize, minHeight: actionSize)
          .contentShape(Rectangle())
      }
      .buttonStyle(.borderless)
      .disabled(!canNavigate)
      .help(title)
      .accessibilityLabel(title)
    }

    private var secure: Bool {
      session.selectedTab?.url.lowercased().hasPrefix("https://") == true
    }

    private var addressField: some View {
      HStack(spacing: 4) {
        if secure && !addressFocused {
          Image(systemName: "lock.fill")
            .imageScale(.small)
            .foregroundStyle(.secondary)
            .accessibilityLabel("Secure connection")
        }
        TextField("Search or enter address", text: $draft)
          .textFieldStyle(.plain)
          .focused($addressFocused)
          .lineLimit(1)
          .onSubmit {
            Task {
              if await session.navigate(draft) { addressFocused = false }
            }
          }
          #if os(iOS)
            .keyboardType(.URL)
            .textInputAutocapitalization(.never)
            .autocorrectionDisabled()
            .submitLabel(.go)
          #endif
          .accessibilityLabel("Address")
      }
      .padding(.horizontal, 8)
      .padding(.vertical, 5)
      .frame(minHeight: actionSize)
      .background(.quaternary.opacity(0.6), in: RoundedRectangle(cornerRadius: 7))
      .disabled(session.status?.running != true)
    }

    private var optionsMenu: some View {
      Menu {
        Button("New Tab", systemImage: "plus") { Task { await session.newTab() } }
          .keyboardShortcut("t", modifiers: .command)
        if let tab = session.selectedTabID {
          Button("Close Tab", systemImage: "xmark.square") { Task { await session.closeTab(tab) } }
        }
        Button("Reload Ignoring Cache", systemImage: "arrow.clockwise.circle") {
          Task { await session.history("reload", ignoreCache: true) }
        }
        .disabled(!canNavigate)
        Divider()
        Section("Zoom \(Int((session.zoomLevel * 100).rounded()))%") {
          Button("Zoom In", systemImage: "plus.magnifyingglass") { session.setZoom(.zoomIn) }
          Button("Zoom Out", systemImage: "minus.magnifyingglass") { session.setZoom(.zoomOut) }
          Button("Actual Size", systemImage: "1.magnifyingglass") { session.setZoom(.reset) }
        }
        .disabled(!canNavigate)
        Divider()
        Button("Copy from Page", systemImage: "doc.on.doc") { session.copy() }
          .disabled(session.inputBlocked)
        Button("Paste into Page", systemImage: "doc.on.clipboard") { session.paste() }
          .disabled(session.inputBlocked)
        #if os(iOS)
          Button(keyboard ? "Hide Keyboard" : "Show Keyboard", systemImage: "keyboard") {
            keyboard.toggle()
          }
          .disabled(session.shownFrame == nil)
        #endif
      } label: {
        Image(systemName: "ellipsis.circle")
          .frame(minWidth: actionSize, minHeight: actionSize)
          .contentShape(Rectangle())
      }
      .menuStyle(.borderlessButton)
      .fixedSize()
      .disabled(session.status?.running != true)
      .help("Browser options")
      .accessibilityLabel("Browser options")
    }

    // MARK: Tabs

    private func tabStrip(_ tabs: [BrowserTab]) -> some View {
      ScrollViewReader { reader in
        ScrollView(.horizontal, showsIndicators: false) {
          HStack(spacing: 4) {
            ForEach(tabs) { tab in
              BrowserTabChip(
                tab: tab, selected: tab.id == session.selectedTabID,
                select: {
                  shell.userSelectedTab()
                  #if os(macOS)
                    if case .browser = navigation?.request {
                      navigation?.show(.browser)
                      session.cancelPinRequest()
                    }
                  #endif
                  session.selectTab(tab.id)
                },
                close: { Task { await session.closeTab(tab.id) } }
              )
              .id(tab.id)
            }
            Button {
              Task { await session.newTab() }
            } label: {
              Image(systemName: "plus")
                .frame(minWidth: actionSize, minHeight: actionSize)
                .contentShape(Rectangle())
            }
            .buttonStyle(.borderless)
            .help("New Tab")
            .accessibilityLabel("New tab")
          }
          .padding(.horizontal, 8)
          .padding(.bottom, 6)
        }
        .onChange(of: session.selectedTabID) { _, id in
          if let id { reader.scrollTo(id) }
        }
      }
    }

    // MARK: Stage

    @ViewBuilder private var stage: some View {
      if !session.permitted {
        ContentUnavailableView(
          "Browser Unavailable", systemImage: "lock",
          description: Text("The project browser is available to project admins."))
      } else if let status = session.status {
        if !status.running {
          ContentUnavailableView {
            Label("Browser Not Running", systemImage: "globe")
          } description: {
            Text("Start the project browser to watch and control the pages agents open.")
          } actions: {
            Button {
              Task { await session.start() }
            } label: {
              if session.starting {
                ProgressView().controlSize(.small)
              } else {
                Text("Start Browser")
              }
            }
            .buttonStyle(.borderedProminent)
            .disabled(session.starting)
            .accessibilityLabel(session.starting ? "Starting browser" : "Start browser")
          }
        } else if status.tabs.isEmpty && session.selectedTab == nil {
          ContentUnavailableView {
            Label("No Open Tabs", systemImage: "rectangle.on.rectangle")
          } description: {
            Text(status.connected ? "Open a tab to browse here." : BrowserNotice.connecting)
          } actions: {
            Button("New Tab") { Task { await session.newTab() } }
              .disabled(!status.connected)
          }
        } else if session.selectedClosed {
          ContentUnavailableView(
            "Tab Closed", systemImage: "xmark.rectangle",
            description: Text("This browser tab is no longer open."))
        } else {
          #if os(iOS)
            BrowserCanvas(session: session, keyboard: $keyboard)
          #else
            BrowserCanvas(session: session)
          #endif
        }
      } else if let error = session.statusError {
        ContentUnavailableView {
          Label("Browser Unavailable", systemImage: "exclamationmark.triangle")
        } description: {
          Text(error)
        } actions: {
          Button("Try Again") { session.retryStatus() }
        }
      } else {
        VStack(spacing: 8) {
          ProgressView()
          Text(BrowserNotice.checking).foregroundStyle(.secondary)
        }
        .accessibilityElement(children: .combine)
      }
    }

    // MARK: Banner

    @ViewBuilder private var banner: some View {
      if let error = session.actionError ?? session.visibleError {
        HStack(alignment: .firstTextBaseline, spacing: 8) {
          Image(systemName: "exclamationmark.triangle.fill")
            .foregroundStyle(.orange)
            .accessibilityHidden(true)
          Text(error)
            .font(.callout)
            .lineLimit(3)
            .textSelection(.enabled)
          Spacer(minLength: 4)
          if session.resizeError != nil && session.actionError == nil {
            Button("Retry") { session.retryResize() }
              .fixedSize()
          }
          Button("Dismiss") { session.dismissErrors() }
            .buttonStyle(.borderless)
            .fixedSize()
        }
        .padding(.horizontal, 10)
        .padding(.vertical, 6)
        .background(.bar)
        .accessibilityElement(children: .contain)
        .accessibilityLabel("Browser error: \(error)")
      } else if let hint = session.hint ?? session.toolViewportNotice {
        Text(hint)
          .font(.callout)
          .foregroundStyle(.secondary)
          .frame(maxWidth: .infinity, alignment: .leading)
          .padding(.horizontal, 10)
          .padding(.vertical, 6)
          .background(.bar)
      }
    }
  }

  private struct BrowserTabChip: View {
    let tab: BrowserTab
    let selected: Bool
    let select: () -> Void
    let close: () -> Void

    private var target: CGFloat {
      #if os(iOS)
        NativeLayout.target
      #else
        22
      #endif
    }

    private var inset: CGFloat {
      #if os(iOS)
        0
      #else
        4
      #endif
    }

    var body: some View {
      HStack(spacing: 4) {
        Button(action: select) {
          HStack(spacing: 4) {
            if tab.openedByChat != nil {
              Image(systemName: "sparkles")
                .imageScale(.small)
                .foregroundStyle(.secondary)
                .accessibilityLabel("Opened by an agent")
            }
            Text(tab.displayTitle)
              .lineLimit(1)
              .truncationMode(.tail)
              .frame(maxWidth: 160, alignment: .leading)
          }
          .frame(minHeight: target)
          .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityAddTraits(selected ? .isSelected : [])
        .help(tab.url)
        Button(action: close) {
          Image(systemName: "xmark")
            .imageScale(.small)
            .frame(minWidth: target, minHeight: target)
            .contentShape(Rectangle())
        }
        .buttonStyle(.borderless)
        .help("Close Tab")
        .accessibilityLabel("Close \(tab.displayTitle)")
      }
      .font(.callout)
      .padding(.leading, 10)
      .padding(.trailing, 4)
      .padding(.vertical, inset)
      .background(
        selected ? AnyShapeStyle(.tint.opacity(0.18)) : AnyShapeStyle(.quaternary.opacity(0.5)),
        in: Capsule())
      .overlay(Capsule().strokeBorder(selected ? AnyShapeStyle(.tint.opacity(0.5)) : AnyShapeStyle(.clear)))
    }
  }

  /// The live page: frames drawn aspect-fit, the platform input layer over them, notices on top.
  private struct BrowserCanvas: View {
    @ObservedObject var session: BrowserSession
    #if os(iOS)
      @Binding var keyboard: Bool
    #endif
    @Environment(\.displayScale) private var displayScale

    var body: some View {
      GeometryReader { proxy in
        ZStack {
          Rectangle().fill(.background.secondary)
          if let shown = session.shownFrame {
            Image(shown.image, scale: 1, label: Text(pageLabel(shown)))
              .resizable()
              .interpolation(.high)
              .aspectRatio(contentMode: .fit)
              .frame(width: proxy.size.width, height: proxy.size.height)
          } else {
            VStack(spacing: 8) {
              ProgressView()
              Text(session.emptyNotice)
                .font(.callout)
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.center)
            }
            .padding()
            .accessibilityElement(children: .combine)
          }
          if session.streamKey != nil {
            #if os(iOS)
              BrowserInputSurface(session: session, keyboard: $keyboard)
            #else
              BrowserInputSurface(session: session)
            #endif
          }
          VStack(spacing: 6) {
            if session.shownFrame != nil, let notice = session.notice {
              noticeCapsule(notice, progress: true)
            }
            if let display = session.displayNotice(touch: touch) {
              noticeCapsule(display, progress: false)
            }
            Spacer()
          }
          .padding(8)
          .allowsHitTesting(false)
        }
        .clipped()
        .onAppear { session.updatePane(size: proxy.size, scale: Double(displayScale)) }
        .onChange(of: proxy.size) { _, size in session.updatePane(size: size, scale: Double(displayScale)) }
        .onChange(of: displayScale) { _, scale in session.updatePane(size: proxy.size, scale: Double(scale)) }
      }
    }

    private var touch: Bool {
      #if os(iOS)
        true
      #else
        false
      #endif
    }

    private func pageLabel(_ shown: BrowserDisplayedFrame) -> String {
      let title = shown.meta.title.trimmingCharacters(in: .whitespacesAndNewlines)
      return title.isEmpty ? "Live browser page" : "Live browser page: \(title)"
    }

    private func noticeCapsule(_ text: String, progress: Bool) -> some View {
      HStack(spacing: 6) {
        if progress { ProgressView().controlSize(.mini) }
        Text(text).font(.caption).lineLimit(2)
      }
      .padding(.horizontal, 10)
      .padding(.vertical, 5)
      .background(.regularMaterial, in: Capsule())
      .accessibilityElement(children: .combine)
    }
  }
#endif

#if os(watchOS)
  /// Read-only project browser status for Apple Watch, with an explicit link to the project.
  private struct BrowserWatchStatus: View {
    @ObservedObject var session: BrowserSession
    let projectURL: URL

    var body: some View {
      List {
        Section {
          if !session.permitted {
            Text("The project browser is available to project admins.")
          } else if let status = session.status {
            LabeledContent("Browser", value: state(status))
            if status.busy { Label("Busy", systemImage: "hourglass") }
          } else if let error = session.statusError {
            Text(error).foregroundStyle(.red)
          } else {
            HStack {
              ProgressView()
              Text(BrowserNotice.checking)
            }
          }
        }
        if let tabs = session.status?.tabs, !tabs.isEmpty {
          Section("Tabs") {
            ForEach(tabs) { tab in
              VStack(alignment: .leading, spacing: 2) {
                Text(tab.displayTitle).lineLimit(2)
                if tab.id == session.status?.activeTab {
                  Text("Active").font(.footnote).foregroundStyle(.secondary)
                }
              }
              .accessibilityElement(children: .combine)
            }
          }
        }
        if session.status?.running == false {
          Button(session.starting ? "Starting…" : "Start Browser") { Task { await session.start() } }
            .disabled(session.starting)
        }
        if let error = session.actionError {
          Text(error).font(.footnote).foregroundStyle(.red)
        }
        if projectURL.scheme?.lowercased() == "https" {
          Link("Open Project", destination: projectURL)
        }
      }
      .navigationTitle("Browser")
    }

    private func state(_ status: BrowserStatus) -> String {
      guard status.running else { return "Stopped" }
      return status.connected ? "Running" : "Connecting"
    }
  }
#endif
