#if os(macOS)
  import SwiftUI

  enum RailTarget: Hashable {
    case browser(BrowserFence)
    case app(String)
    case file(String)

    var destination: Destination {
      switch self {
      case .browser: .browser
      case .app: .apps
      case .file: .files
      }
    }
  }

  enum RailGroup: String, CaseIterable, Identifiable {
    case project = "Project"
    case tools = "Tools"

    var id: Self { self }

    func includes(_ item: Destination) -> Bool {
      switch item {
      case .layouts, .files, .git: self == .project
      case .agents, .scripts, .apps, .browser: self == .tools
      case .active, .chats: false
      }
    }
  }

  private extension Destination {
    var railSymbol: String { self == .layouts ? "rectangle.3.group" : symbol }
  }

  struct RailPin: Identifiable, Equatable {
    let id: RailTarget
    let title: String
  }

  @MainActor @Observable final class MacNavigation {
    let destinations: [Destination]
    var groups: [RailGroup] { RailGroup.allCases.filter { destinations.contains(where: $0.includes) } }

    var showsChats = true
    private(set) var panel: Destination?
    private(set) var pins: [RailPin] = []
    private(set) var request: RailTarget?
    var notice: String?

    init(api: APIClient) {
      destinations = Destination.allCases.filter {
        $0 != .chats && $0 != .active && ($0 != .browser || !api.isMember)
          && ($0 != .layouts || api.workspaceCaller != nil)
      }
    }

    func togglePanel(_ destination: Destination) {
      show(panel == destination ? nil : destination)
    }

    func show(_ destination: Destination?) {
      guard destination == nil || destinations.contains(where: { $0 == destination }) else { return }
      request = nil
      notice = nil
      panel = destination
    }

    func contains(_ target: RailTarget) -> Bool { pins.contains { $0.id == target } }

    func toggle(_ target: RailTarget, title: String) {
      guard destinations.contains(target.destination) else { return }
      if contains(target) {
        pins.removeAll { $0.id == target }
        if request == target { request = nil }
      } else {
        pins.append(RailPin(id: target, title: String(title.prefix(100))))
      }
    }

    func reveal(_ target: RailTarget) {
      guard contains(target), destinations.contains(target.destination) else { return }
      show(target.destination)
      request = target
    }

    func resolve(_ target: RailTarget, available: Bool) {
      guard request == target else { return }
      request = nil
      if !available {
        pins.removeAll { $0.id == target }
        notice = "That pinned item is no longer available. Its shortcut was removed."
      }
    }
  }

  extension EnvironmentValues {
    @Entry var macNavigation: MacNavigation? = nil
  }

  struct MacDockLayout {
    static let railWidth: CGFloat = 50
    let listWidth: CGFloat
    let panelWidth: CGFloat

    init(width: CGFloat, panel: Destination?, requested: CGFloat?, showList: Bool) {
      let available = max(0, width - Self.railWidth - 3 - MacPaneLayout.minimumChatSize.width)
      let list = min(288, max(230, floor(width * 0.21)))
      let minimum: CGFloat = panel == .files ? 260 : 320
      listWidth = showList && available >= list + (panel == nil ? 0 : minimum) ? list : 0
      let preferred: CGFloat = panel == .files ? 280 : panel == .browser || panel == .apps ? 440 : 330
      panelWidth = panel == nil ? 0 : min(available - listWidth, max(minimum, requested ?? preferred))
    }
  }

  struct MacPanelClose: View {
    @Environment(\.macNavigation) private var nav

    var body: some View {
      if let nav {
        Button { nav.show(nil) } label: { Image(systemName: "xmark").actionTarget() }
          .buttonStyle(.borderless).help("Close panel").accessibilityLabel("Close panel")
      }
    }
  }

  struct RailPinButton: View {
    @Environment(\.macNavigation) private var navigation
    let target: RailTarget
    let title: String

    var body: some View {
      if let navigation {
        let pinned = navigation.contains(target)
        let label = pinned ? "Unpin from rail" : "Pin to rail"
        Button { navigation.toggle(target, title: title) } label: {
          Image(systemName: pinned ? "pin.fill" : "pin").actionTarget()
        }
        .buttonStyle(.borderless).help(label).accessibilityLabel(label)
        .accessibilityValue(title)
      }
    }
  }

  struct RailBadge: View {
    let count: Int
    var text: String? { count > 0 ? (count > 99 ? "99+" : String(count)) : nil }

    var body: some View {
      if let text {
        Text(text)
          .font(.caption2.monospacedDigit().weight(.semibold))
          .padding(.horizontal, 4).background(.background, in: Capsule())
          .foregroundStyle(.tint).allowsHitTesting(false).accessibilityHidden(true)
      }
    }
  }

  private struct RailIcon: View {
    let name: String
    let symbol: String
    var selected = false
    let action: () -> Void
    @State private var hover = false
    @Environment(\.accessibilityReduceMotion) private var reduce

    var body: some View {
      Button(action: action) {
        Image(systemName: symbol)
          .font(.system(size: 16, weight: selected ? .medium : .regular))
          .foregroundStyle(selected ? Color.accentColor : hover ? Color.primary : Color.secondary)
          .frame(width: 34, height: 34)
          .background(selected ? Color.accentColor.opacity(0.12) : Color.secondary.opacity(hover ? 0.1 : 0),
            in: RoundedRectangle(cornerRadius: 8))
          .overlay(alignment: .leading) {
            Capsule().fill(Color.accentColor).frame(width: 3, height: selected ? 20 : 0).offset(x: -8)
          }
          .animation(reduce ? nil : .easeOut(duration: 0.14), value: selected)
          .animation(reduce ? nil : .easeOut(duration: 0.1), value: hover)
          .contentShape(Rectangle())
      }
      .buttonStyle(.plain).onHover { hover = $0 }
      .help(name).accessibilityLabel(name).accessibilityAddTraits(selected ? .isSelected : [])
    }
  }

  struct MacRail: View {
    @ObservedObject var model: WorkspaceModel
    let connected: Bool
    let listVisible: Bool
    let toggleList: () -> Void
    let create: () -> Void
    let disconnect: () -> Void
    var alerts: () -> Void = {}
    var unread: Int = 0
    @State private var pinsOpen = false
    @State private var panesOpen = false

    private var nav: MacNavigation { model.navigation }
    private var layout: MacPaneLayout { model.panes.layout }

    var body: some View {
      VStack(spacing: 4) {
        RailIcon(name: listVisible ? "Hide chat list" : "Show chat list", symbol: "sidebar.left", selected: listVisible, action: toggleList)
          .keyboardShortcut("s", modifiers: [.command, .control])
        RailIcon(name: "New chat", symbol: "square.and.pencil", action: create)
          .keyboardShortcut("n", modifiers: [.command, .shift]).disabled(model.creating || !connected)
        RailIcon(name: "Alerts", symbol: unread > 0 ? "bell.fill" : "bell", action: alerts)
          .overlay(alignment: .topTrailing) { RailBadge(count: unread) }
          .accessibilityValue("\(max(0, unread)) unread")
        separator
        RailIcon(name: "Pins", symbol: nav.pins.isEmpty ? "pin" : "pin.fill", selected: pinsOpen) { pinsOpen.toggle() }
          .overlay(alignment: .topTrailing) { RailBadge(count: nav.pins.count) }
          .accessibilityValue("\(nav.pins.count) pinned")
          .popover(isPresented: $pinsOpen, arrowEdge: .trailing) { pins }
        if model.tabs.count > 1 || layout.leaves.count > 1 {
          RailIcon(name: "Panes", symbol: "rectangle.split.2x1", selected: panesOpen) { panesOpen.toggle() }
            .accessibilityValue("\(layout.leaves.count) panes, \(model.tabs.count) chats")
            .popover(isPresented: $panesOpen, arrowEdge: .trailing) { panes }
        }
        separator
        panelsMenu
        ScrollView(.vertical) {
          VStack(spacing: 4) {
            ForEach(nav.groups) { group in
              if group != nav.groups.first { separator }
              VStack(spacing: 4) {
                ForEach(nav.destinations.filter(group.includes)) { item in
                  RailIcon(name: item.rawValue, symbol: item.railSymbol, selected: nav.panel == item) {
                    nav.togglePanel(item)
                  }
                }
              }
              .accessibilityElement(children: .contain)
              .accessibilityLabel(group.rawValue)
            }
          }.frame(maxWidth: .infinity)
        }.scrollIndicators(.hidden).scrollBounceBehavior(.basedOnSize)
        separator
        RailIcon(name: "Disconnect", symbol: "power", action: disconnect)
      }
      .padding(.vertical, 8).frame(width: MacDockLayout.railWidth).background(.bar)
    }

    private var separator: some View {
      Divider().frame(width: 26).padding(.vertical, 3)
    }

    private var panelsMenu: some View {
      Menu {
        ForEach(nav.groups) { group in
          Section(group.rawValue) {
            ForEach(nav.destinations.filter(group.includes)) { item in
              Button { nav.togglePanel(item) } label: {
                Label(nav.panel == item ? "Close \(item.rawValue)" : item.rawValue, systemImage: item.railSymbol)
              }
            }
          }
        }
      } label: {
        Image(systemName: "list.bullet")
          .font(.system(size: 16)).foregroundStyle(.secondary)
          .frame(width: 34, height: 34).contentShape(Rectangle())
      }
      .menuStyle(.button).buttonStyle(.plain).menuIndicator(.hidden)
      .help("Panels").accessibilityLabel("Panels")
    }

    private var pins: some View {
      VStack(alignment: .leading, spacing: 8) {
        Text("Pins").font(.headline)
        if nav.pins.isEmpty {
          Text("Use the pin in a browser tab, app or project file to keep it here until you disconnect.")
            .foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
        } else {
          ScrollView {
            LazyVStack(spacing: 2) {
              ForEach(nav.pins) { pin in
                HStack(spacing: 6) {
                  Button {
                    pinsOpen = false
                    nav.reveal(pin.id)
                  } label: {
                    Label(pin.title, systemImage: pin.id.destination.symbol).lineLimit(1)
                      .frame(maxWidth: .infinity, minHeight: 30, alignment: .leading).contentShape(Rectangle())
                  }.buttonStyle(.plain).help(pin.title)
                  Button { nav.toggle(pin.id, title: pin.title) } label: { Image(systemName: "pin.slash").actionTarget() }
                    .buttonStyle(.borderless).help("Unpin from rail").accessibilityLabel("Unpin \(pin.title)")
                }
              }
            }
          }.frame(height: min(320, CGFloat(nav.pins.count) * 32))
        }
      }.padding(14).frame(width: 272)
    }

    private var panes: some View {
      VStack(alignment: .leading, spacing: 8) {
        Text("Panes").font(.headline)
        ScrollView {
          VStack(alignment: .leading, spacing: 4) {
            ForEach(Array(layout.leaves.enumerated()), id: \.element.id) { index, leaf in
              Button {
                panesOpen = false
                model.panes.focus(leaf.id, in: model)
              } label: {
                HStack {
                  Text("Pane \(index + 1)").font(.subheadline.weight(.medium))
                  if leaf.tabs.isEmpty { Text("Empty").foregroundStyle(.secondary) }
                  Spacer()
                  if layout.focused == leaf.id { Image(systemName: "checkmark") }
                }.frame(height: 28).contentShape(Rectangle())
              }.buttonStyle(.plain).accessibilityLabel("Focus pane \(index + 1)")
              ForEach(leaf.tabs, id: \.self) { chat in
                Button {
                  panesOpen = false
                  model.open(chat)
                } label: {
                  Text(model.title(chat)).lineLimit(1).padding(.horizontal, 8)
                    .frame(maxWidth: .infinity, minHeight: 28, alignment: .leading)
                    .background(Color.secondary.opacity(leaf.active == chat ? 0.1 : 0), in: RoundedRectangle(cornerRadius: 6))
                    .contentShape(Rectangle())
                }.buttonStyle(.plain).accessibilityAddTraits(leaf.active == chat ? .isSelected : [])
              }
            }
          }
        }.frame(height: min(320, CGFloat(layout.leaves.count + model.tabs.count) * 32))
      }.padding(14).frame(width: 272)
    }
  }
#endif
