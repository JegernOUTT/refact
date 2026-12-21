#if !os(watchOS)
  import SwiftUI

  /// Chat activity and active agents, mirroring web `CHAT_ACTIVITY`/`activityFromSessionState`
  /// and `activeBackgroundAgents`.
  enum ConversationStatus {
    enum Tone: Equatable { case muted, accent, warning, success, danger }

    struct Activity: Equatable {
      let key: String
      let label: String
      let symbol: String
      let tone: Tone
      let inProgress: Bool
      /// Header text: web shows "Working" for every in-progress state.
      var short: String { inProgress ? "Working" : key == "interrupted" ? "Interrupted" : label }
    }

    struct Agent: Equatable, Identifiable {
      let id: String
      let title: String
      let detail: String
      let status: String
    }

    static let idle = Activity(
      key: "idle", label: "Idle", symbol: "circle", tone: .muted, inProgress: false)
    static let activities: [String: Activity] = [
      "idle": idle,
      "working": Activity(
        key: "working", label: "Working", symbol: "waveform.path.ecg", tone: .accent,
        inProgress: true),
      "running_tools": Activity(
        key: "running_tools", label: "Running tools", symbol: "wrench.and.screwdriver",
        tone: .accent, inProgress: true),
      "needs_approval": Activity(
        key: "needs_approval", label: "Needs approval", symbol: "exclamationmark.circle",
        tone: .warning, inProgress: false),
      "waiting_user": Activity(
        key: "waiting_user", label: "Waiting for your answer", symbol: "questionmark.bubble",
        tone: .warning, inProgress: false),
      "waiting_ide": Activity(
        key: "waiting_ide", label: "Waiting for IDE", symbol: "clock", tone: .accent,
        inProgress: true),
      "interrupted": Activity(
        key: "interrupted", label: "Interrupted — recover in planner",
        symbol: "exclamationmark.circle", tone: .danger, inProgress: false),
      "paused": Activity(
        key: "paused", label: "Paused", symbol: "pause.circle", tone: .warning,
        inProgress: false),
      "completed": Activity(
        key: "completed", label: "Completed", symbol: "checkmark.circle", tone: .success,
        inProgress: false),
      "error": Activity(
        key: "error", label: "Error", symbol: "exclamationmark.octagon", tone: .danger,
        inProgress: false),
    ]

    static func sessionKey(_ state: String?) -> String {
      switch state {
      case "generating": return "working"
      case "executing_tools": return "running_tools"
      case "waiting_user_input": return "waiting_user"
      case "waiting_ide", "interrupted", "paused", "completed", "error": return state ?? "idle"
      default: return "idle"
      }
    }

    /// Pending approvals win, then open questions, then the engine session state.
    static func activity(runtime: JSON, pendingQuestions: Int = 0) -> Activity {
      let key: String
      if !runtime["python_approvals"].array.isEmpty || !runtime["pause_reasons"].array.isEmpty {
        key = "needs_approval"
      } else if pendingQuestions > 0 {
        key = "waiting_user"
      } else {
        key = sessionKey(runtime["state"].string)
      }
      return activities[key] ?? idle
    }

    static let terminalAgentStatuses: Set<String> = [
      "completed", "failed", "cancelled", "interrupted",
    ]

    /// Non-terminal `runtime.background_agents`, most recent activity first, then by id.
    static func activeAgents(_ runtime: JSON) -> [Agent] {
      let active: [(agent: Agent, at: Date?)] = runtime["background_agents"].array.compactMap {
        value in
        guard let id = value["agent_id"].string, !id.isEmpty else { return nil }
        let status = value["status"].string ?? ""
        guard !terminalAgentStatuses.contains(status) else { return nil }
        let title = value["title"].string.flatMap { $0.isEmpty ? nil : $0 } ?? id
        let detail = value["current_tool"].string ?? value["progress"].string ?? status
        return (
          Agent(id: id, title: title, detail: detail, status: status),
          date(value["last_activity"].string)
        )
      }
      return active.sorted { left, right in
        switch (left.at, right.at) {
        case (let l?, let r?): return l != r ? l > r : left.agent.id < right.agent.id
        case (.some, nil): return true
        case (nil, .some): return false
        case (nil, nil): return left.agent.id < right.agent.id
        }
      }.map { $0.agent }
    }

    static func date(_ text: String?) -> Date? {
      guard let text, !text.isEmpty else { return nil }
      let plain = ISO8601DateFormatter()
      if let date = plain.date(from: text) { return date }
      let fractional = ISO8601DateFormatter()
      fractional.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
      return fractional.date(from: text)
    }
  }

  /// Read-only thread facts for the "Thread info" panel.
  enum ConversationThreadInfo {
    struct Field: Hashable {
      let label: String
      let value: String
    }

    static let keys: [(key: String, label: String)] = [
      ("title", "Title"), ("model", "Model"), ("tool_use", "Tools"),
      ("boost_reasoning", "Reasoning boost"), ("reasoning_effort", "Reasoning effort"),
      ("context_tokens_cap", "Context cap"),
    ]

    static func fields(thread: JSON, chatID: String) -> [Field] {
      var fields: [Field] = []
      for (key, label) in keys {
        if let value = scalar(thread[key]) { fields.append(Field(label: label, value: value)) }
      }
      fields.append(Field(label: "Chat ID", value: chatID))
      return fields
    }

    static func connection(_ api: APIClient) -> [Field] {
      let url = api.baseURL
      let server: String
      if let scheme = url.scheme?.lowercased(), scheme == "https" || scheme == "http",
        let host = url.host(), !host.isEmpty, !host.contains("%")
      {
        server = "\(scheme)://\(ConnectAddress.displayHost(url))"
      } else {
        server = "Unavailable"
      }
      let project: String
      if let match = url.path(percentEncoded: true).wholeMatch(of: #/\/p\/([A-Za-z0-9_-]+)\/?/#) {
        project = String(match.1)
      } else if url.path.isEmpty || url.path == "/" {
        let id = api.account["projectId"].string ?? ""
        project = id.isEmpty ? "Direct connection" : id.wholeMatch(of: #/[A-Za-z0-9_-]+/#) != nil ? id : "Unavailable"
      } else {
        project = "Unavailable"
      }
      return [Field(label: "Server", value: server), Field(label: "Project", value: project)]
    }

    static func scalar(_ value: JSON) -> String? {
      switch value {
      case .string(let text):
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? nil : trimmed
      case .bool(let flag): return flag ? "On" : "Off"
      case .number(let number):
        if let int = Int(exactly: number) { return String(int) }
        return String(number)
      default: return nil
      }
    }
  }

  extension ConversationStatus.Tone {
    var color: Color {
      switch self {
      case .muted: return .secondary
      case .accent: return .accentColor
      case .warning: return .orange
      case .success: return .green
      case .danger: return .red
      }
    }
  }

  struct ConversationControls: View {
    let api: APIClient
    @ObservedObject var bus: EventBus
    @Binding var terminal: Bool
    let titleWidth: CGFloat
    @Environment(\.dynamicTypeSize) private var titleSize
    @StateObject private var goals: GoalQueueModel
    @ObservedObject var store: ChatStore
    let loadEarlier: () -> Void
    let jump: (ConversationJump) -> Void
    @State private var panel: Panel?
    @State private var pendingJump: (store: ObjectIdentifier, target: ConversationJump)?
    let projector: TranscriptProjector

    enum Panel: String, Identifiable {
      case work, agents, find, info, goal, create
      var id: Self { self }
      var title: String {
        switch self {
        case .work: "Current work"
        case .agents: "Active agents"
        case .info: "Thread info"
        case .find: "Find or jump"
        case .goal: "Goal details"
        case .create: "Set goal"
        }
      }
    }

    init(api: APIClient, bus: EventBus, store: ChatStore, terminal: Binding<Bool>, titleWidth: CGFloat,
      projector: TranscriptProjector, loadEarlier: @escaping () -> Void,
      jump: @escaping (ConversationJump) -> Void) {
      self.api = api
      self.bus = bus
      _terminal = terminal
      self.titleWidth = titleWidth
      self.projector = projector
      _store = ObservedObject(wrappedValue: store)
      _goals = StateObject(wrappedValue: GoalQueueModel(store: store))
      self.loadEarlier = loadEarlier
      self.jump = jump
    }

    private func go(_ rowID: ConversationJump) {
      pendingJump = (ObjectIdentifier(store), rowID)
      panel = nil
    }

    private func completeJump() {
      guard let row = pendingJump else { return }
      pendingJump = nil
      if row.store == ObjectIdentifier(store) { jump(row.target) }
    }

    var body: some View {
      let activity = ConversationStatus.activity(
        runtime: store.runtime, pendingQuestions: store.pendingQuestions.count)
      let agents = ConversationStatus.activeAgents(store.runtime)
      let goal = goals.summary(for: store.goal)
      let menu = Menu {
        #if os(iOS)
          Button("Thread info", systemImage: "info.circle") { panel = .info }
        #endif
        Button("Find or jump", systemImage: "magnifyingglass") { panel = .find }
        Button("Current work: \(activity.label)", systemImage: activity.symbol) { panel = .work }
        Button("Active agents: \(agents.count)", systemImage: "person.2") { panel = .agents }
        if let goal {
          Button("Goal details · \(goal.statusLabel)", systemImage: "target") { panel = .goal }
        } else if GoalEdit.canCreate(store.thread, goal: store.goal) {
          Button("Set goal…", systemImage: "target") { panel = .create }
        }
        if TerminalDrawer.isAvailable(for: api) {
          Button(terminal ? "Hide terminal" : "Terminal", systemImage: "apple.terminal") { terminal.toggle() }
        }
        if store.hasEarlier {
          Button("Load earlier messages", systemImage: "arrow.up.to.line", action: loadEarlier)
            .disabled(store.loadingEarlier || !store.ready)
        }
        #if os(macOS)
          Button("Thread info", systemImage: "info.circle") { panel = .info }
        #endif
      } label: {
        #if os(iOS)
          HStack(spacing: 4) {
            Text(verbatim: TranscriptWire.visible(store.thread["title"].txNonBlank ?? "Chat"))
              .font(.footnote.weight(.semibold))
              .lineLimit(titleSize.isAccessibilitySize ? 1 : 2).truncationMode(.tail).multilineTextAlignment(.center)
              .allowsTightening(true).fixedSize(horizontal: false, vertical: true)
            Image(systemName: "chevron.down").font(.caption2.weight(.semibold))
              .foregroundStyle(.secondary)
          }
          .foregroundStyle(.primary)
          .dynamicTypeSize(...DynamicTypeSize.accessibility2)
          .frame(width: titleWidth, height: NativeLayout.target)
          .contentShape(Rectangle())
        #else
          Label("Chat options", systemImage: "ellipsis.circle").labelStyle(.iconOnly).actionTarget()
        #endif
      }
      .menuIndicator(.hidden)
      .help("Chat options")
      .accessibilityLabel("Chat options")
      .accessibilityValue(TranscriptWire.visible(store.thread["title"].txNonBlank ?? "Chat"))
      Group {
        #if os(macOS)
          HStack(spacing: 6) {
            ViewThatFits(in: .horizontal) {
              HStack(spacing: 6) {
                Button { panel = .work } label: {
                  Label(activity.key == "interrupted" ? activity.short : activity.label, systemImage: activity.symbol)
                    .actionTarget()
                }
                .foregroundStyle(activity.tone.color).lineLimit(1).help(activity.label)
                if !agents.isEmpty {
                  Button { panel = .agents } label: {
                    Label("\(agents.count)", systemImage: "person.2").monospacedDigit().actionTarget()
                  }.help("Active agents").accessibilityLabel("Active agents: \(agents.count)")
                }
                Spacer(minLength: 0)
                if GoalEdit.canCreate(store.thread, goal: store.goal) {
                  Button { panel = .create } label: {
                    ViewThatFits(in: .horizontal) {
                      Label("Set goal", systemImage: "target").fixedSize()
                      Image(systemName: "target").actionTarget()
                    }
                  }
                  .accessibilityLabel("Set goal").help("Set goal")
                  .disabled(bus.status != "connected" || store.runtime["stale"].bool == true)
                }
                Button { panel = .find } label: {
                  Label("Find", systemImage: "magnifyingglass").labelStyle(.iconOnly).actionTarget()
                }.help("Find or jump")
              }
              HStack(spacing: 6) {
                Button { panel = .work } label: {
                  Image(systemName: activity.symbol).actionTarget()
                }
                .foregroundStyle(activity.tone.color)
                .accessibilityLabel(activity.label).help(activity.label)
                Spacer(minLength: 0)
              }
              Color.clear.frame(width: 0, height: 0)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            VoiceCallButton(api: api, bus: bus, chatID: store.chatID)
            menu
          }.buttonStyle(.borderless).padding(.horizontal, NativeLayout.inset).frame(minHeight: 32)
        #else
          menu
        #endif
      }
      .onChange(of: bus.status) { _, status in
        if status != "connected" { terminal = false }
      }
      .onChange(of: store.goal, initial: true) { _, value in
        if store.ready { goals.observe(goal: value) }
      }
      .sheet(item: $panel, onDismiss: completeJump) { choice in
        switch choice {
        case .goal:
          GoalDetailSheet(store: store, model: goals,
            webURL: ComposerCommands.webURL(api.baseURL, chatID: store.chatID), connected: bus.status == "connected")
        case .create: GoalEditor(store: store, connected: bus.status == "connected")
        default:
          NavigationStack {
            Group {
              switch choice {
              case .work: ScrollView { workPanel(activity) }
              case .agents: ScrollView { agentsPanel(agents) }
              case .info: ScrollView { infoPanel }
              default:
                ConversationFindPanel(store: store, projector: projector, loadEarlier: loadEarlier) {
                  go(.row($0))
                }
                .id(ObjectIdentifier(store))
              }
            }
            .navigationTitle(choice.title).compactDialogTitle()
            .toolbar { ToolbarItem(placement: .confirmationAction) { Button("Done") { panel = nil } } }
          }
          #if os(macOS)
            .frame(minWidth: 360, idealWidth: 440, minHeight: 280, idealHeight: 440)
          #else
            .presentationDetents(choice == .find ? [.large] : [.medium, .large])
            .presentationDragIndicator(.visible)
          #endif
        }
      }
    }

    private func workPanel(_ activity: ConversationStatus.Activity) -> some View {
      let rows = projector.rows(for: store.messages)
      return VStack(alignment: .leading, spacing: 10) {
        Label(activity.label, systemImage: activity.symbol)
          .foregroundStyle(activity.tone.color)
        if let error = store.runtime["error"].string, !error.isEmpty {
          Text(error).font(.caption).foregroundStyle(.red).lineLimit(4)
        }
        if let request = ConversationFind.lastRequest(in: rows) {
          Button("Jump to request", systemImage: "chevron.up") { go(.row(request)) }
        }
        if !rows.isEmpty {
          Button("Jump to latest", systemImage: "arrow.down.to.line") { go(.latest) }
        }
      }
      .buttonStyle(.bordered).dialogControls()
      .padding()
      .frame(maxWidth: .infinity, alignment: .leading)
    }

    private func agentsPanel(_ agents: [ConversationStatus.Agent]) -> some View {
      VStack(alignment: .leading, spacing: 8) {
        if agents.isEmpty {
          Text("No active agents").font(.caption).foregroundStyle(.secondary)
        }
        ForEach(agents) { agent in
          VStack(alignment: .leading, spacing: 2) {
            Text(agent.title).font(.callout).lineLimit(2)
            if !agent.detail.isEmpty {
              Text(agent.detail).font(.caption).foregroundStyle(.secondary).lineLimit(2)
            }
          }
          .accessibilityElement(children: .combine)
        }
      }
      .padding()
      .frame(maxWidth: .infinity, alignment: .leading)
    }

    private var infoPanel: some View {
      VStack(alignment: .leading, spacing: 6) {
        let fields = ConversationThreadInfo.fields(thread: store.thread, chatID: store.chatID)
          + ConversationThreadInfo.connection(api)
        ForEach(fields, id: \.self) { field in
          if field.label == "Title" {
            Text(verbatim: TranscriptWire.visible(field.value)).font(.headline)
              .fixedSize(horizontal: false, vertical: true).textSelection(.enabled)
              .padding(.bottom, 6)
          } else {
            HStack(alignment: .firstTextBaseline) {
              Text(field.label).foregroundStyle(.secondary)
              Spacer(minLength: 12)
              Text(verbatim: TranscriptWire.visible(field.value)).multilineTextAlignment(.trailing)
                .textSelection(.enabled)
            }
            .font(.callout)
          }
        }
      }
      .padding()
      .frame(maxWidth: .infinity, alignment: .leading)
    }
  }

  private struct ConversationFindPanel: View {
    @ObservedObject var store: ChatStore
    let projector: TranscriptProjector
    let loadEarlier: () -> Void
    let go: (String) -> Void
    @State private var state = ConversationFind.State()
    @FocusState private var focused: Bool

    var body: some View {
      let results = state.results ?? []
      VStack(alignment: .leading, spacing: 8) {
        TextField("Search the conversation", text: $state.query)
          .textFieldStyle(.roundedBorder)
          .focused($focused)
          .onSubmit { if let target = state.submit() { go(target) } }
        Text(state.status).font(.caption).foregroundStyle(.secondary)
        ScrollView {
          LazyVStack(alignment: .leading, spacing: 0) {
            ForEach(results.prefix(state.limit)) { match in
              Button { go(match.rowID) } label: {
                VStack(alignment: .leading, spacing: 2) {
                  Text(verbatim: TranscriptWire.visible(match.label)).font(.callout.weight(.medium))
                  Text(verbatim: TranscriptWire.visible(match.snippet))
                    .font(.footnote).foregroundStyle(.secondary).lineLimit(2)
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(.vertical, 6)
                .frame(minHeight: NativeLayout.target)
                .contentShape(Rectangle())
              }
              .buttonStyle(.plain)
            }
          }
        }
        .frame(maxHeight: .infinity)
        if state.limit < results.count {
          Button("Show more") { state.showMore() }.font(.caption).buttonStyle(.borderless)
        }
        if store.hasEarlier {
          HStack {
            Text("More history available.").font(.caption).foregroundStyle(.secondary)
            Spacer()
            if store.loadingEarlier {
              ProgressView().controlSize(.small)
            } else {
              Button("Load earlier") { loadEarlier() }
                .font(.caption).buttonStyle(.borderless)
                .disabled(!store.ready)
            }
          }
        }
      }
      .padding()
      .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
      .onAppear { focused = true }
      .task(id: state.needle) { [needle = state.needle] in
        if !needle.isEmpty {
          do { try await Task.sleep(for: .milliseconds(120)) } catch { return }
        }
        let search = TranscriptSearch(query: needle)
        // Coalesce drafts instead of cancelling a long history scan on each token.
        let (updates, signal) = AsyncStream<Void>.makeStream(bufferingPolicy: .bufferingNewest(1))
        let subscription = store.$messages.sink { _ in signal.yield(()) }
        defer { subscription.cancel() }
        var revision: TranscriptSearch.Input.Revision?
        for await _ in updates {
          guard !Task.isCancelled, needle == state.needle else { return }
          let input = TranscriptSearch.Input(projector: projector, messages: store.messages)
          if revision != input.revision {
            state.invalidateHistory()
            revision = input.revision
          }
          guard let hits = await search.matches(in: input), !Task.isCancelled else { return }
          guard input.revision.generation == projector.fullProjectionCount else { continue }
          if let target = state.receive(hits, for: needle) {
            go(target)
            return
          }
        }
      }
    }
  }
#endif
