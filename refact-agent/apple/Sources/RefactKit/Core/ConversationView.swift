import SwiftUI

struct HistoryDemand: Equatable {
  let before: Int
  let revision: String?
  let nearTop: Bool
  let atTop: Bool
  let following: Bool
  func needsPage(consecutive: Int) -> Bool {
    guard before > 0, revision != nil else { return false }
    return atTop || (!following && nearTop && consecutive < 8)
  }
}

enum ConversationJump: Equatable {
  case row(String)
  case latest
}

struct ConversationView: View {
  let api: APIClient
  @ObservedObject var bus: EventBus
  let id: String
  @Binding var draft: String
  @StateObject private var store: ChatStore
  @Environment(\.accessibilityReduceMotion) private var reduce
  @Environment(\.appContextStaging) private var staging
  @State private var reading = ReadingPosition()
  @State private var projector = TranscriptProjector()
  @State private var follow = true
  @State private var scrolling = false
  @State private var browsingHistory = false
  @State private var awayFromEnd = false
  @State private var jump: ConversationJump?
  @State private var position = ScrollPosition(idType: String.self)
  @State private var nearTop = false
  @State private var atTop = false
  @State private var pages = 0
  @State private var attempt = 0
  @State private var lastDemand: HistoryDemand?
  @State private var request: Task<Void, Never>?
  @State private var pageFailed = false
  @State private var terminalOpen = false
  @State private var titleWidth = NativeLayout.target
  #if os(macOS)
    @State private var paneHeight: CGFloat = 0
    @Environment(\.restoreAppWorkspace) private var restoreAppWorkspace
  #endif

  private let composerController: ComposerController

  init(api: APIClient, bus: EventBus, id: String, draft: Binding<String>, composer: ComposerController) {
    composerController = composer
    self.api = api
    self.bus = bus
    self.id = id
    _draft = draft
    _store = StateObject(wrappedValue: ChatStore(api: api, bus: bus, chatID: id, goalCommand: composer.goalCommand))
  }
  private var demand: HistoryDemand {
    let history = store.runtime["history"]
    return HistoryDemand(
      before: store.messages.first?["_index"].int ?? history["start"].int ?? 0,
      revision: history["revision"].string, nearTop: nearTop, atTop: atTop, following: follow)
  }
  private func considerPage(manual: Bool = false) {
    guard store.hasEarlier, store.ready, !store.loadingEarlier, request == nil,
      bus.status == "connected"
    else { return }
    let d = demand
    if !manual {
      guard !pageFailed, store.error == nil, lastDemand != d, d.needsPage(consecutive: pages) else {
        return
      }
    }
    pageFailed = false
    request = Task {
      if pages >= 8 && !manual {
        do { try await Task.sleep(for: .milliseconds(200)) } catch { return }
        guard atTop && demand.before == d.before && demand.revision == d.revision else {
          request = nil
          considerPage()
          return
        }
      }
      lastDemand = d
      await store.loadEarlier()
      guard !Task.isCancelled else { return }
      request = nil
      if demand.before < d.before {
        pages += 1
        considerPage()
      } else if store.hasEarlier && demand.revision == d.revision {
        pageFailed = true
      } else {
        considerPage()
      }
    }
  }
  var body: some View {
    VStack(spacing: 0) {
      #if os(macOS)
        if store.ready { controls }
      #endif
      if let error = store.connectionError {
        HStack {
          Text(error).lineLimit(3)
          Spacer()
          Button("Retry") {
            bus.resume()
            if store.ready { bus.refresh("chat.thread", chatID: id) } else { attempt += 1 }
          }
        }
        .font(.caption).padding(8)
      }
      if !store.ready && store.messages.isEmpty {
        Spacer()
        if store.error == nil { HistoryLoading(label: "Loading chat…") }
        Spacer()
      } else {
        readingPane
          .modifier(HistoryEntrance())
          #if os(macOS)
            .background(Color(nsColor: .windowBackgroundColor))
          #endif
      }
      #if !os(watchOS)
        Divider()
        if store.ready {
          TerminalDrawer(api: api, bus: bus, chatID: id, open: $terminalOpen)
            .disabled(bus.status != "connected" || store.runtime["stale"].bool == true)
            #if os(macOS)
              .environment(\.terminalHeightLimit, max(100, paneHeight * 0.43))
            #endif
        }
        if let staging { AppContextTray(chatID: id, staging: staging) }
        composer
      #endif
    }
    #if os(watchOS) || os(iOS)
      .navigationTitle(store.thread["title"].txNonBlank ?? "Chat")
    #endif
    #if os(iOS)
      .onGeometryChange(for: CGFloat.self) { proxy in
        NativeLayout.titleWidth(for: proxy.size.width)
      } action: { titleWidth = $0 }
      .toolbar {
        ToolbarItem(placement: .principal) {
          if store.ready { controls }
        }
        ToolbarItem(placement: .topBarTrailing) {
          if store.ready { VoiceCallButton(api: api, bus: bus, chatID: id) }
        }
      }
    #endif
    .task(id: attempt) {
      store.willPrepend = { [reading, follow = $follow] range in
        reading.begin(range, following: follow.wrappedValue)
      }
      store.composer = composerController
      await store.run()
    }
    #if os(macOS)
      .onGeometryChange(for: CGFloat.self) { $0.size.height } action: { paneHeight = $0 }
      .onChange(of: store.ready ? store.thread["app_workspace"] : nil, initial: true) { _, value in
        restoreAppWorkspace(value)
      }
    #endif
    .onChange(of: demand, initial: true) { old, new in
      if old.revision != new.revision {
        reading.cancel()
        lastDemand = nil
        pageFailed = false
        pages = 0
      }
      if !new.nearTop { pages = 0 }
      considerPage()
    }
    .onChange(of: store.loadingEarlier) { _, loading in
      guard !loading else { return }
      if follow && !scrolling && !awayFromEnd { reachedEnd(nearTop: nearTop) }
      considerPage()
    }
    .onChange(of: bus.status) { _, _ in considerPage() }
    .onDisappear {
      reading.reset()
      store.willPrepend = nil
      store.setHistoryInteraction(false)
      request?.cancel()
      request = nil
    }
  }
  #if !os(watchOS)
    private var controls: some View {
      ConversationControls(
        api: api, bus: bus, store: store, terminal: $terminalOpen, titleWidth: titleWidth, projector: projector,
        loadEarlier: { considerPage(manual: true) }
      ) { jump = $0 }
    }
  #endif
  private var composer: some View {
    ChatComposer(api: api, bus: bus, store: store, chatID: id, draft: $draft, controller: composerController)
      #if os(macOS)
        .environment(\.composerEditorLimit, max(68, paneHeight * (terminalOpen ? 0.18 : 0.32)))
      #endif
      .disabled(!store.ready || bus.status != "connected" || store.runtime["stale"].bool == true)
  }
  private var readingPane: some View {
    let rows = projector.snapshot(for: store.messages)
    #if !os(watchOS)
      let live = store.ready && bus.status == "connected" && store.runtime["stale"].bool != true
    #endif
    let context = TranscriptContext(api: api, chatID: id, load: { try await store.detail($0) })
    return ScrollViewReader { proxy in
      VStack(spacing: 0) {
        ScrollView {
          VStack(spacing: 8) {
            if store.hasEarlier {
              if pageFailed || store.earlierError != nil {
                if let error = store.earlierError {
                  Text(error).font(.caption).foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
                }
                Button("Retry earlier messages") { considerPage(manual: true) }.font(.caption)
                  .disabled(bus.status != "connected" || !store.ready)
              }
            }
            if store.messages.isEmpty && !store.hasEarlier {
              Text("Start a conversation").foregroundStyle(.secondary).padding()
            }
            #if os(watchOS)
              WatchTranscript(rows: rows, context: context, reading: reading).lineLimit(nil).font(.callout)
            #else
              ToolTranscript(rows: rows, context: context, reading: reading)
            #endif
            Color.clear.frame(height: 1).id("end-of-conversation")
          }
          #if os(watchOS)
            .padding(.horizontal, NativeLayout.inset).padding(.vertical, 4)
          #else
            .padding(.horizontal, NativeLayout.inset).padding(.top, 12).padding(.bottom, 4)
          #endif
          .frame(maxWidth: 920).frame(maxWidth: .infinity)
          .coordinateSpace(name: "transcript-content")
          #if os(macOS) || os(iOS)
            .background { ReadingScrollHost(tracker: reading).allowsHitTesting(false) }
          #endif
          #if !os(macOS)
            .onGeometryChange(for: CGFloat.self) { $0.size.height } action: { _ in
              if follow && !scrolling { proxy.scrollTo("end-of-conversation", anchor: .bottom) }
            }
          #endif
        }
        .accessibilityIdentifier("conversation-scroll")
        .overlay(alignment: .topLeading) {
          if store.loadingEarlier && nearTop {
            HistoryLoading(label: "Loading earlier messages", compact: true).padding(3)
          }
        }
        .scrollPosition($position, anchor: .top)
        .defaultScrollAnchor(.bottom, for: .initialOffset)
        #if os(macOS)
          .defaultScrollAnchor(follow ? .bottom : nil, for: .sizeChanges)
        #endif
        .onChange(of: jump) { _, row in
          guard let row else { return }
          reading.cancel()
          jump = nil
          guard case .row(let row) = row else {
            goToLatest()
            return
          }
          browsingHistory = true
          follow = false
          withAnimation(reduce ? nil : .easeInOut(duration: 0.22)) {
            proxy.scrollTo(row, anchor: .center)
          }
        }
        .onChange(of: demand.before) { old, new in
          if old > new && !follow {
            reading.reconcile(rows)
            #if os(iOS)
              reading.restoreIfEvicted($position)
            #endif
          }
          if follow && !scrolling && new > old {
            position.scrollTo(edge: .bottom)
          }
        }
        .onScrollGeometryChange(for: ScrollSnapshot.self) { g in
          ScrollSnapshot(
            near: g.visibleRect.minY < 480, at: g.visibleRect.minY < 2,
            bottom: g.visibleRect.maxY >= g.contentSize.height - 6)
        } action: { old, v in
          awayFromEnd = !v.bottom
          nearTop = v.near
          atTop = v.at
          if scrolling && !v.bottom { browsingHistory = true }
          if !old.bottom && v.bottom && !scrolling { reachedEnd(nearTop: v.near) }
        }
        .onScrollPhaseChange { _, phase in
          if phase != .idle { reading.cancel() }
          store.setHistoryInteraction(phase != .idle)
          if phase == .interacting || phase == .decelerating {
            scrolling = true
            follow = false
          } else if phase == .animating {
            scrolling = true
          } else if phase == .idle && scrolling {
            scrolling = false
            #if os(iOS)
              if follow && awayFromEnd { proxy.scrollTo("end-of-conversation", anchor: .bottom) }
            #endif
            if !awayFromEnd { reachedEnd(nearTop: nearTop) }
          }
        }
        #if os(iOS)
          .scrollDismissesKeyboard(.interactively)
        #endif
        #if os(watchOS)
          .clipped()
        #else
          .overlay(alignment: .bottomTrailing) {
            latest.padding(8)
              .animation(reduce ? nil : .easeOut(duration: 0.16), value: !follow && awayFromEnd)
          }
        #endif
        #if os(watchOS)
          if store.ready {
            HStack(spacing: 2) {
              if !follow && awayFromEnd {
                latest
              }
              Spacer(minLength: 0)
              composer
            }
            .padding(.horizontal, NativeLayout.inset)
            .padding(.vertical, 2)
            .animation(reduce ? nil : .easeOut(duration: 0.14), value: !follow && awayFromEnd)
          }
        #endif
      }
    }
    .environment(\.historyPosition, $position)
    .environment(\.transcriptRevision, demand.revision)
    .environment(\.followsTranscript, $follow)
    #if !os(watchOS)
      .modifier(TranscriptCollaboration(api: api, chatID: id, bus: bus, enabled: live && !rows.isEmpty))
    #endif
  }

  private func reachedEnd(nearTop: Bool) {
    follow = true
    if browsingHistory && !nearTop && !store.loadingEarlier {
      browsingHistory = false
      store.returnedToLatest()
    }
  }

  private func goToLatest() {
    reading.cancel()
    browsingHistory = true
    follow = true
    if !awayFromEnd && !scrolling { reachedEnd(nearTop: nearTop) }
    withAnimation(reduce ? nil : .easeOut(duration: 0.18)) {
      position.scrollTo(edge: .bottom)
    }
  }

  @ViewBuilder private var latest: some View {
    if !follow && awayFromEnd {
      Button(action: goToLatest) {
        Label("Latest", systemImage: "arrow.down").labelStyle(.iconOnly).actionTarget()
      }
      .buttonStyle(.plain)
      .background(.regularMaterial, in: Circle())
      .contentShape(Circle())
      .transition(reduce ? .opacity : .scale(scale: 0.9).combined(with: .opacity))
    }
  }

  private struct ScrollSnapshot: Equatable {
    let near: Bool
    let at: Bool
    let bottom: Bool
  }
}
