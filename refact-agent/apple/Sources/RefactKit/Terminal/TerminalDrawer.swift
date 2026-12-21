import SwiftUI

/// Fits a terminal grid into a measured area using monospaced cell metrics. An estimate:
/// SF Mono cells are ~0.6 em wide; lines use the drawer's 1.25 line height.
enum TerminalGrid {
  static let fontSize: CGFloat = 12
  static let cellWidth: CGFloat = fontSize * 0.6
  static let lineHeight: CGFloat = fontSize * 1.25

  static func fit(width: CGFloat, height: CGFloat) -> (rows: Int, cols: Int)? {
    guard width.isFinite, height.isFinite, width > cellWidth * 4, height > lineHeight * 2 else {
      return nil
    }
    let cols = Int((width / cellWidth).rounded(.down))
    let rows = Int((height / lineHeight).rounded(.down))
    return (min(rows, TerminalAPI.maxDimension), min(cols, TerminalAPI.maxDimension))
  }
}

/// Chat terminal drawer, mounted by `ConversationView` right above the composer.
///
/// Chat options opens the active session inline on Mac or in a sheet on iPhone.
/// Hidden for member accounts: exec routes and `exec.*` topics are admin-only on the engine.
/// On watchOS it renders nothing.
struct TerminalDrawer: View {
  let api: APIClient
  let bus: EventBus
  let chatID: String

  @Binding var open: Bool
  init(api: APIClient, bus: EventBus, chatID: String, open: Binding<Bool>) {
    _open = open
    self.api = api
    self.bus = bus
    self.chatID = chatID
  }

  /// Members cannot spawn or watch processes, so the drawer stays out of their way.
  static func isAvailable(for api: APIClient) -> Bool { !api.isMember }

  var body: some View {
    #if os(watchOS)
      EmptyView()
    #else
      if Self.isAvailable(for: api) {
        TerminalDrawerBody(api: api, bus: bus, chatID: chatID, open: $open).id(chatID)
      }
    #endif
  }
}

#if !os(watchOS)
  private enum TerminalMetrics {
    #if os(iOS)
      static let target = CGSize(width: 44, height: 44)
      static let barInset: CGFloat = 0
    #else
      static let target = CGSize(width: 22, height: 22)
      static let barInset: CGFloat = 3
    #endif
  }

  extension EnvironmentValues {
    @Entry var terminalHeightLimit: CGFloat = .infinity
  }

  private struct TerminalDrawerBody: View {
    @Environment(\.terminalHeightLimit) private var heightLimit
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    private var visibleHeight: CGFloat { min(controller.height, heightLimit) }
    @StateObject private var controller: TerminalController
    @State private var confirmClose: TerminalTab?
    @State private var dragStart: Double?

    @Binding var open: Bool
    init(api: APIClient, bus: EventBus, chatID: String, open: Binding<Bool>) {
      _open = open
      _controller = StateObject(wrappedValue: TerminalController(api: api, bus: bus, chatID: chatID))
    }

    private var usesSheet: Bool {
      #if os(iOS)
        return true
      #else
        return false
      #endif
    }

    private var sheetShown: Binding<Bool> {
      Binding(
        get: { usesSheet && controller.expanded },
        set: { if !$0 { controller.setExpanded(false) } })
    }

    var body: some View {
      VStack(spacing: 0) {
        if !usesSheet {
          if controller.expanded { resizeHandle }
          TerminalStrip(controller: controller, confirmClose: $confirmClose)
            .padding(.horizontal, 6)
            .frame(maxWidth: controller.expanded ? .infinity : 920)
          if controller.expanded {
            TerminalPane(controller: controller, confirmClose: $confirmClose)
              .frame(height: visibleHeight)
              .transition(.move(edge: .bottom).combined(with: .opacity))
          }
        }
      }
      .clipped()
      .animation(reduceMotion ? nil : .easeOut(duration: 0.16), value: controller.expanded)
      .accessibilityElement(children: .contain)
      .accessibilityIdentifier("terminal-drawer")
      .onAppear { controller.start() }
      .onChange(of: open, initial: true) { _, value in
        if controller.expanded != value { controller.setExpanded(value) }
      }
      .onChange(of: controller.expanded) { _, value in
        open = value
        if !value { confirmClose = nil }
      }
      .onChange(of: controller.tabs.tabs) { _, tabs in
        if let tab = confirmClose, !tabs.contains(where: { $0.id == tab.id && !$0.status.isFinished }) {
          confirmClose = nil
        }
      }
      .onDisappear { controller.stop() }
      .sheet(isPresented: sheetShown) {
        NavigationStack {
          VStack(spacing: 0) {
            if !controller.tabs.tabs.isEmpty {
              Menu {
                ForEach(controller.tabs.tabs) { tab in
                  Button(tab.title) { if tab.id != controller.tabs.activeID { controller.select(tab.id) } }
                }
                if let tab = controller.active {
                  Button("Close Session", role: .destructive) {
                    if tab.status.isFinished { Task { await controller.close(tab.id) } }
                    else { confirmClose = tab }
                  }
                }
              } label: {
                Label("Sessions", systemImage: "rectangle.stack").actionTarget()
              }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(.horizontal, 16)
            }
            TerminalPane(controller: controller, confirmClose: $confirmClose)
          }
          .navigationTitle(controller.active?.label ?? "Terminal")
          #if os(iOS)
            .navigationBarTitleDisplayMode(.inline)
          #endif
          .toolbar {
            ToolbarItem(placement: .cancellationAction) {
              Button("Hide") { controller.setExpanded(false) }
            }
            ToolbarItem(placement: .primaryAction) {
              Button {
                Task { await controller.newSession() }
              } label: {
                Label("New terminal", systemImage: "plus")
              }
              .disabled(controller.spawning || controller.disabledReason != nil)
            }
          }
        }
        .presentationDetents([.medium, .large])
        .presentationDragIndicator(.visible)
      }
    }

    private var resizeHandle: some View {
      Capsule()
        .fill(.secondary.opacity(0.5))
        .frame(width: 36, height: 4)
        .frame(maxWidth: .infinity, minHeight: 10)
        .contentShape(Rectangle())
        .gesture(
          DragGesture(minimumDistance: 1, coordinateSpace: .global)
            .onChanged { value in
              let start = dragStart ?? visibleHeight
              dragStart = start
              controller.setHeight(start - value.translation.height)
            }
            .onEnded { _ in dragStart = nil }
        )
        .accessibilityElement()
        .accessibilityLabel("Resize terminal")
        .accessibilityValue("\(Int(visibleHeight)) points")
        .accessibilityAdjustableAction { direction in
          switch direction {
          case .increment: controller.setHeight(visibleHeight + 32)
          case .decrement: controller.setHeight(visibleHeight - 32)
          @unknown default: break
          }
        }
        #if os(macOS)
          .pointerStyle(.rowResize)
        #endif
    }
  }

  private struct TerminalStrip: View {
    @ObservedObject var controller: TerminalController
    @Binding var confirmClose: TerminalTab?

    var body: some View {
      HStack(spacing: 6) {
        Button { controller.toggle() } label: {
          HStack(spacing: 4) {
            Image(systemName: "chevron.right")
              .rotationEffect(.degrees(controller.expanded ? 90 : 0))
              .font(.caption2.weight(.semibold))
            Image(systemName: "apple.terminal")
            Text("Terminal").fontWeight(.medium)
            if controller.disabledReason != nil {
              Image(systemName: "exclamationmark.triangle").foregroundStyle(.orange)
            }
            if controller.tabs.runningCount > 0 {
              Circle().fill(.green).frame(width: 6, height: 6)
              Text("\(controller.tabs.runningCount)").monospacedDigit()
            }
          }
          .font(.caption)
          .foregroundStyle(.secondary)
          .frame(minHeight: 22)
          .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .help(controller.disabledReason ?? (controller.expanded ? "Hide terminal (⌃`)" : "Show terminal (⌃`)"))
        .accessibilityLabel("Terminal")
        .accessibilityValue(
          "\(controller.tabs.runningCount) running, \(controller.expanded ? "expanded" : "collapsed")"
        )
        .accessibilityIdentifier("terminal-toggle")
        #if os(macOS)
          .keyboardShortcut("`", modifiers: .control)
        #endif

        ScrollView(.horizontal, showsIndicators: false) {
          HStack(spacing: 4) {
            ForEach(controller.tabs.tabs) { tab in tabView(tab) }
          }
        }

        if controller.spawning {
          ProgressView().controlSize(.small)
        }
        Button {
          Task { await controller.newSession() }
        } label: {
          Image(systemName: "plus")
            .frame(minWidth: 22, minHeight: 22)
            .contentShape(Rectangle())
        }
        .buttonStyle(.borderless)
        .disabled(controller.spawning || controller.disabledReason != nil)
        .help("New terminal")
        .accessibilityLabel("New terminal")
        .accessibilityIdentifier("terminal-new")
      }
      .padding(.horizontal, 10)
      .frame(height: 32)
    }

    private func tabView(_ tab: TerminalTab) -> some View {
      let active = tab.id == controller.tabs.activeID
      return HStack(spacing: 2) {
        Button { controller.select(tab.id) } label: {
          HStack(spacing: 4) {
            Circle()
              .fill(tab.status == .running ? Color.green : Color.orange)
              .frame(width: 6, height: 6)
            Text(tab.label).lineLimit(1).truncationMode(.middle).frame(maxWidth: 140)
          }
          .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .help(tab.title)
        .accessibilityLabel("\(tab.title), \(tab.status.label)")
        .accessibilityAddTraits(active ? .isSelected : [])
        if controller.expanded {
          Button {
            if tab.status.isFinished {
              Task { await controller.close(tab.id) }
            } else {
              confirmClose = tab
            }
          } label: {
            Image(systemName: "xmark").font(.caption2)
              .frame(minWidth: 22, minHeight: 22)
              .contentShape(Rectangle())
          }
          .buttonStyle(.plain)
          .accessibilityLabel("Close \(tab.title)")
        }
      }
      .font(.caption)
      .padding(.horizontal, 6)
      .padding(.vertical, 3)
      .background(
        RoundedRectangle(cornerRadius: 5)
          .fill(active ? Color.accentColor.opacity(0.18) : Color.secondary.opacity(0.08)))
    }
  }

  private struct TerminalPane: View {
    @ObservedObject var controller: TerminalController
    @Binding var confirmClose: TerminalTab?
    @State private var line = ""
    @State private var searching = false
    @State private var preferLines = false
    @FocusState private var focused: Bool
    @Environment(\.accessibilityVoiceOverEnabled) private var voiceOver

    private var resources: TerminalXtermResources? { TerminalXtermResources.main }

    /// The emulator is used whenever the bundled xterm.js is present, unless VoiceOver is on or
    /// the user picked the line view.
    private var display: TerminalDisplay {
      resources != nil && !voiceOver && !preferLines ? .emulator : .lines
    }

    var body: some View {
      VStack(spacing: 0) {
        banners
        content
      }
      .background(.background.secondary)
      .alert(
        "Stop and close this terminal?",
        isPresented: Binding(get: { confirmClose != nil }, set: { if !$0 { confirmClose = nil } }),
        presenting: confirmClose
      ) { tab in
        Button("Stop and close", role: .destructive) {
          Task { await controller.close(tab.id) }
        }
        Button("Cancel", role: .cancel) {}
      } message: { tab in
        Text("\(tab.title) is still running. Closing it will stop its process.")
      }
    }

    @ViewBuilder private var banners: some View {
      if let message = controller.error {
        banner(message, tone: .red) { controller.error = nil }
      }
      if let message = controller.notice {
        banner(message, tone: .secondary) { controller.notice = nil }
      }
    }

    @ViewBuilder private var content: some View {
      if let reason = controller.disabledReason {
        state("Terminal unavailable", reason, action: "Try again") { controller.retry() }
      } else if case .failed(let message) = controller.listState, controller.tabs.tabs.isEmpty {
        state("Terminal sessions unavailable", message, action: "Try again") { controller.retry() }
      } else if controller.tabs.tabs.isEmpty {
        if controller.listState == .loading {
          Spacer()
          ProgressView("Finding terminal sessions…").font(.caption)
          Spacer()
        } else {
          state(
            "No terminal sessions", "Start an interactive shell in this chat's workspace.",
            action: "New terminal"
          ) { Task { await controller.newSession() } }
        }
      } else {
        if display == .emulator, let resources {
          emulator(resources)
        } else {
          output
        }
        Divider()
        inputBar
      }
    }

    private var output: some View {
      let screen = controller.activeScreen
      let lines = screen?.allLines ?? []
      let dropped = screen?.droppedLines ?? 0
      return ScrollView([.vertical]) {
        LazyVStack(alignment: .leading, spacing: 0) {
          if dropped > 0 {
            Text("[\(dropped) earlier lines trimmed]").foregroundStyle(.secondary)
          }
          ForEach(Array(lines.enumerated()), id: \.offset) { item in
            Text(item.element.isEmpty ? " " : item.element)
              .lineLimit(1)
              .fixedSize(horizontal: true, vertical: false)
              .id(dropped + item.offset)
          }
        }
        .font(.system(size: TerminalGrid.fontSize, design: .monospaced))
        .textSelection(.enabled)
        .padding(6)
        .frame(maxWidth: .infinity, alignment: .leading)
      }
      .defaultScrollAnchor(.bottom)
      .defaultScrollAnchor(.bottom, for: .sizeChanges)
      .overlay(alignment: .topTrailing) { statusOverlay }
      .onGeometryChange(for: CGSize.self) { $0.size } action: { size in
        if let grid = TerminalGrid.fit(width: size.width - 12, height: size.height - 12) {
          controller.resize(rows: grid.rows, cols: grid.cols)
        }
      }
      .onTapGesture { focused = true }
      .accessibilityIdentifier("terminal-output")
    }

    private func emulator(_ resources: TerminalXtermResources) -> some View {
      let lines = controller.activeScreen?.allLines.suffix(40).joined(separator: "\n") ?? ""
      return TerminalEmulatorView(controller: controller, resources: resources, searching: $searching)
        .id("\(controller.tabs.activeID ?? "")-\(controller.active?.tty ?? true)")
        .overlay(alignment: .bottomTrailing) { statusOverlay }
        .accessibilityElement(children: .contain)
        .accessibilityLabel("Terminal output")
        .accessibilityValue(lines)
        .accessibilityIdentifier("terminal-output")
    }

    @ViewBuilder private var statusOverlay: some View {
      VStack(alignment: .trailing, spacing: 4) {
        if let error = controller.sessionError {
          Label(error, systemImage: "exclamationmark.triangle")
            .foregroundStyle(.red)
            .accessibilityAddTraits(.isStaticText)
        } else if controller.connecting {
          Text("Connecting terminal…").foregroundStyle(.secondary)
        }
        if controller.active?.tty == false {
          Text("Read-only").foregroundStyle(.secondary)
        }
      }
      .font(.caption2)
      .padding(6)
    }

    private var inputBar: some View {
      HStack(spacing: 2) {
        Text("$").font(.system(size: TerminalGrid.fontSize, design: .monospaced)).foregroundStyle(.secondary)
        TextField(controller.writable ? "Type a command, Return to send" : "Terminal is not accepting input", text: $line)
          .textFieldStyle(.plain)
          .font(.system(size: TerminalGrid.fontSize, design: .monospaced))
          .autocorrectionDisabled()
          #if os(iOS)
            .textInputAutocapitalization(.never)
          #endif
          .focused($focused)
          .onSubmit(submit)
          .onKeyPress(phases: .down, action: key)
          .disabled(!controller.writable)
          .accessibilityIdentifier("terminal-input")
        if resources != nil {
          if display == .emulator {
            Button {
              searching.toggle()
            } label: {
              barIcon("magnifyingglass")
            }
            .buttonStyle(.borderless)
            .help("Find in terminal")
            .accessibilityLabel("Find in terminal")
            .accessibilityIdentifier("terminal-search")
          }
          Button {
            preferLines.toggle()
            searching = false
          } label: {
            barIcon(display == .emulator ? "text.alignleft" : "apple.terminal")
          }
          .buttonStyle(.borderless)
          .disabled(voiceOver)
          .help(display == .emulator ? "Show as lines" : "Show terminal")
          .accessibilityLabel(display == .emulator ? "Show as lines" : "Show terminal")
          .accessibilityIdentifier("terminal-display")
        }
        Menu {
          Button("Tab") { sendKey("\t", flushLine: true) }
          Button("Up") { sendKey("\u{1b}[A") }
          Button("Down") { sendKey("\u{1b}[B") }
          Button("Escape") { sendKey("\u{1b}") }
          Button("Ctrl-D (end of input)") { sendKey("\u{04}") }
        } label: {
          barIcon("keyboard")
        }
        .menuStyle(.button)
        .buttonStyle(.borderless)
        .menuIndicator(.hidden)
        .fixedSize()
        .disabled(!controller.writable)
        .accessibilityLabel("Special keys")
        Button {
          controller.interrupt()
        } label: {
          barIcon("stop.circle")
        }
        .buttonStyle(.borderless)
        .disabled(!controller.writable)
        .help("Interrupt (Ctrl-C)")
        .accessibilityLabel("Interrupt")
        .accessibilityIdentifier("terminal-interrupt")
        Button(action: submit) {
          barIcon("return")
        }
        .buttonStyle(.borderless)
        .disabled(!controller.writable)
        .help("Send")
        .accessibilityLabel("Send to terminal")
      }
      .padding(.horizontal, 8)
      .padding(.vertical, TerminalMetrics.barInset)
      .onAppear { if controller.writable && display == .lines { focused = true } }
    }

    private func barIcon(_ symbol: String) -> some View {
      Image(systemName: symbol)
        .frame(minWidth: TerminalMetrics.target.width, minHeight: TerminalMetrics.target.height)
        .contentShape(Rectangle())
    }

    private func submit() {
      if controller.submit(line) { line = "" }
      focused = true
    }

    private func sendKey(_ chars: String, flushLine: Bool = false) {
      if controller.send(flushLine ? line + chars : chars), flushLine { line = "" }
      focused = true
    }

    /// Ctrl-C/Ctrl-D, Tab and history arrows go to the shell; everything else edits the line.
    private func key(_ press: KeyPress) -> KeyPress.Result {
      if press.modifiers.contains(.control) {
        let name = press.characters.lowercased()
        if name == "c" || press.characters == "\u{03}" {
          return controller.interrupt() ? .handled : .ignored
        }
        if (name == "d" || press.characters == "\u{04}") && line.isEmpty {
          return controller.send("\u{04}") ? .handled : .ignored
        }
        return .ignored
      }
      switch press.key {
      case .tab:
        let sent = controller.send(line + "\t")
        if sent { line = "" }
        return sent ? .handled : .ignored
      case .upArrow where line.isEmpty:
        return controller.send("\u{1b}[A") ? .handled : .ignored
      case .downArrow where line.isEmpty:
        return controller.send("\u{1b}[B") ? .handled : .ignored
      default:
        return .ignored
      }
    }

    private func banner(_ text: String, tone: Color, dismiss: @escaping () -> Void) -> some View {
      HStack(alignment: .top) {
        Text(text).font(.caption).foregroundStyle(tone).lineLimit(3).textSelection(.enabled)
        Spacer(minLength: 4)
        Button(action: dismiss) {
          Image(systemName: "xmark").font(.caption2)
            .frame(minWidth: TerminalMetrics.target.width, minHeight: TerminalMetrics.target.width)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel("Dismiss")
      }
      .padding(.horizontal, 10)
      .padding(.vertical, 4)
    }

    private func state(_ title: String, _ detail: String, action: String, perform: @escaping () -> Void)
      -> some View
    {
      VStack(spacing: 6) {
        Spacer(minLength: 0)
        Image(systemName: "apple.terminal").foregroundStyle(.secondary)
        Text(title).font(.callout.weight(.semibold))
        Text(detail).font(.caption).foregroundStyle(.secondary).multilineTextAlignment(.center)
        Button(action, action: perform)
          .buttonStyle(.bordered)
          #if os(macOS)
            .controlSize(.small)
          #endif
        Spacer(minLength: 0)
      }
      .padding(12)
      .frame(maxWidth: .infinity)
    }
  }
#endif
