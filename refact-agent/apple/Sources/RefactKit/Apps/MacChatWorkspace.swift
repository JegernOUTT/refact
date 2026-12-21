#if os(macOS)
  import SwiftUI

  struct RestoreAppWorkspace {
    let session: MacAppSession?
    let ready: Binding<Bool>?

    @MainActor func callAsFunction(_ snapshot: JSON?) {
      if let snapshot { session?.restore(snapshot) }
      ready?.wrappedValue = snapshot != nil
    }
  }

  extension EnvironmentValues {
    @Entry var macAppPaneVisible = true
    @Entry var macAppSession: MacAppSession? = nil
    @Entry var restoreAppWorkspace = RestoreAppWorkspace(session: nil, ready: nil)
  }

  struct MacChatWorkspace<Chat: View>: View {
    let api: APIClient
    let bus: EventBus
    let chatID: String
    let session: MacAppSession
    @ViewBuilder let chat: () -> Chat

    var body: some View {
      MountedWorkspace(api: api, bus: bus, chatID: chatID, chat: chat(), session: session)
        .id(chatID)
        .id(ObjectIdentifier(bus))
    }
  }

  private struct MountedWorkspace<Chat: View>: View {
    let api: APIClient
    let bus: EventBus
    let chatID: String
    let chat: Chat
    @Environment(\.macAppPaneVisible) private var visible
    @Bindable var session: MacAppSession
    @State private var ready = false
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    private var layout: MacAppLayout { ready ? session.layout : MacAppLayout() }
    @Namespace private var space
    private let strip: CGFloat = 36

    var body: some View {
      VStack(spacing: 0) {
        if layout.invalid {
          HStack {
            Label("This saved app layout can’t be opened.", systemImage: "exclamationmark.triangle")
            Spacer()
            Button("Retry") { bus.refresh("chat.thread", chatID: chatID) }
          }
          .padding(8)
          .background(.bar)
        }
        GeometryReader { proxy in
          let bounds = CGRect(origin: .zero, size: proxy.size)
          let panes = layout.presentation(in: bounds)
          let frames = panes.frames(in: bounds, gap: 1)
          let leaf = panes.leaf(containing: MacAppLayout.chat)
          let rect = leaf.flatMap { frames.panes[$0.id] } ?? bounds
          let top = (leaf?.tabs.count ?? 0) > 1 ? strip : 0
          let hidden = leaf?.active != MacAppLayout.chat
          ZStack(alignment: .topLeading) {
            // Keep the store, editor and scroll session mounted across all layout changes.
            chat
              .environment(\.restoreAppWorkspace, RestoreAppWorkspace(session: session, ready: $ready))
              .environment(\.macAppSession, session)
              .simultaneousGesture(TapGesture().onEnded {
                if !hidden && !layout.bindings.isEmpty { session.layout.activate(MacAppLayout.chat) }
              })
              .disabled(hidden)
              .frame(width: rect.width, height: max(0, rect.height - top))
              .clipped()
              .position(x: rect.midX, y: rect.midY + top / 2)
              .opacity(hidden ? 0 : 1)
              .allowsHitTesting(!hidden)
              .accessibilityHidden(hidden)
            if visible && !layout.bindings.isEmpty {
              WorkspaceApps(
                api: api, bus: bus, chatID: chatID, layout: $session.layout,
                leaves: panes.leaves, frames: frames, strip: strip)
              ForEach(frames.dividers) { divider in
                handle(divider, in: bounds)
              }
            }
          }
          .frame(width: bounds.width, height: bounds.height, alignment: .topLeading)
          .coordinateSpace(name: space)
          .animation(reduceMotion ? nil : .easeOut(duration: 0.16), value: layout.folded)
        }
      }
    }

    private func handle(_ divider: MacPaneDivider, in bounds: CGRect) -> some View {
      let vertical = divider.axis == .row
      let edge = layout.panes.boundary(divider.split, divider: divider.index) ?? 0.5
      let step = MacPaneLayout.keyboardStep
      return Rectangle()
        .fill(Color(nsColor: .separatorColor))
        .frame(width: divider.rect.width, height: divider.rect.height)
        .frame(width: vertical ? 9 : nil, height: vertical ? nil : 9)
        .contentShape(Rectangle())
        .gesture(DragGesture(minimumDistance: 1, coordinateSpace: .named(space)).onChanged { drag in
          session.layout.resize(divider, to: divider.boundary(at: drag.location), in: bounds)
        })
        .pointerStyle(vertical ? .columnResize : .rowResize)
        .focusable()
        .onKeyPress(keys: [.leftArrow, .rightArrow, .upArrow, .downArrow]) { press in
          let decrease: KeyEquivalent = vertical ? .leftArrow : .upArrow
          let increase: KeyEquivalent = vertical ? .rightArrow : .downArrow
          guard press.key == decrease || press.key == increase else { return .ignored }
          session.layout.resize(divider, to: edge + (press.key == decrease ? -step : step), in: bounds)
          return .handled
        }
        .accessibilityElement()
        .accessibilityLabel("Resize app panes")
        .accessibilityValue(edge.formatted(.percent))
        .accessibilityAdjustableAction { direction in
          session.layout.resize(divider, to: edge + (direction == .increment ? step : -step), in: bounds)
        }
        .position(x: divider.rect.midX, y: divider.rect.midY)
    }
  }

  private struct WorkspaceApps: View {
    let api: APIClient
    let bus: EventBus
    let chatID: String
    @Binding var layout: MacAppLayout
    let leaves: [MacPaneLeaf]
    let frames: MacPaneFrames
    let strip: CGFloat
    @Environment(\.appContextStaging) private var staging
    @StateObject private var catalog = AppsCatalogModel()
    @State private var attempt = 0
    @State private var reload: [String: Int] = [:]

    private func app(_ binding: String) -> CatalogApp? {
      guard let id = layout.bindings[binding] else { return nil }
      return catalog.catalog?.apps.first { $0.id == id }
    }

    var body: some View {
      ZStack(alignment: .topLeading) {
        ForEach(leaves) { leaf in
          if let rect = frames.panes[leaf.id], leaf.tabs != [MacAppLayout.chat] {
            tabs(leaf)
              .frame(width: rect.width, height: strip)
              .background(.bar)
              .overlay(alignment: .bottom) { Divider() }
              .clipped()
              .position(x: rect.midX, y: rect.minY + strip / 2)
          }
        }
        ForEach(leaves.compactMap(\.active), id: \.self) { binding in
          if binding != MacAppLayout.chat, let leaf = leaves.first(where: { $0.active == binding }),
            let rect = frames.panes[leaf.id]
          {
            surface(binding)
              .frame(width: rect.width, height: max(0, rect.height - strip))
              .background(.background)
              .clipped()
              .position(x: rect.midX, y: rect.midY + strip / 2)
          }
        }
      }
      .task(id: attempt) { await catalog.run(bus: bus) }
    }

    private func tabs(_ leaf: MacPaneLeaf) -> some View {
      HStack(spacing: 6) {
        ScrollViewReader { proxy in
          ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 3) {
              ForEach(leaf.tabs, id: \.self) { tab in
                let item = app(tab)
                let selected = tab == leaf.active
                Button { layout.activate(tab) } label: {
                  HStack(spacing: 6) {
                    if tab == MacAppLayout.chat {
                      Label("Chat", systemImage: "bubble.left").labelStyle(.titleAndIcon)
                    } else {
                      AppIconView(icon: item?.manifest.icon, artwork: item?.artwork, size: 16)
                        .foregroundStyle(.tint)
                      Text(item?.name ?? "Pinned app").lineLimit(1).frame(maxWidth: 180)
                    }
                  }
                  .font(.callout.weight(selected ? .medium : .regular))
                  .padding(.horizontal, 8)
                  .frame(height: 26)
                  .background(.primary.opacity(selected && leaf.tabs.count > 1 ? 0.09 : 0),
                              in: RoundedRectangle(cornerRadius: 6))
                  .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityAddTraits(selected ? .isSelected : [])
                .id(tab)
              }
            }
          }
          .onChange(of: leaf.active, initial: true) { _, active in
            if let active { proxy.scrollTo(active) }
          }
        }
        if layout.folded || leaves.count > 1 {
          Button { layout.toggleFold() } label: {
            Label(layout.folded ? "Restore split" : "Show as tabs",
                  systemImage: layout.folded ? "rectangle.split.2x1" : "rectangle.on.rectangle")
          }
          .help(layout.folded ? "Restore split when space allows" : "Show chat and apps as tabs")
        }
        if let binding = leaf.active, binding != MacAppLayout.chat {
          if !AppsAccess.canManage(api.account) {
            Text("Read-only").font(.caption).foregroundStyle(.secondary)
          }
          Button { reload[binding, default: 0] += 1 } label: {
            Label("Reload app", systemImage: "arrow.clockwise")
          }
          .help("Reload app")
          Button { layout.close(binding) } label: {
            Label("Close app", systemImage: "xmark")
          }
          .help("Close for this session without removing the saved binding")
        }
      }
      .padding(.horizontal, 8)
      .labelStyle(.iconOnly)
      .buttonStyle(.borderless)
    }

    @ViewBuilder private func surface(_ binding: String) -> some View {
      if catalog.unavailable {
        problem("The app catalog is unavailable.")
      } else if case .failed(let message) = catalog.phase {
        problem(message)
      } else if catalog.phase == .loading {
        ProgressView("Loading apps…")
      } else if let target = layout.target(
        for: binding, app: app(binding), chatID: chatID, account: api.account)
      {
        AppSurfaceView(
          target: target, api: api, bus: bus, staging: target.live ? staging : nil,
          onFocus: { layout.activate(binding) }, onClose: { layout.close(binding) },
          onRetry: { reload[binding, default: 0] += 1 }
        )
        .id(target)
        .id(reload[binding, default: 0])
      } else {
        problem(AppSurfaceModel.unavailable)
      }
    }

    private func problem(_ message: String) -> some View {
      VStack(spacing: 10) {
        Text(message).multilineTextAlignment(.center)
        Button("Retry") {
          if case .failed = catalog.phase { attempt += 1 }
          else { bus.refresh("apps.catalog") }
        }
      }
      .padding()
    }
  }
#endif
