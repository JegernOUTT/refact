import Combine
import SwiftUI
import UniformTypeIdentifiers

/// Native chat composer: draft editing, send / queue / stop through `ChatStore`, model and
/// reasoning over the versioned settings contract, goal / runtime / context status, image
/// attachments and guarded decisions the chat is waiting on (web components/ChatForm).
struct ChatComposer: View {
  let api: APIClient
  @ObservedObject var bus: EventBus
  @ObservedObject var store: ChatStore
  let chatID: String
  @Binding var draft: String

  @ObservedObject private var controller: ComposerController
  @State private var confirmUnlock = false
  @Environment(\.appContextStaging) private var staging
  @Environment(\.accessibilityReduceMotion) private var reduceMotion
  #if os(macOS)
    @State private var editorFocus = MacComposerFocus()
    @State private var showingPermissions = false
  #else
    @FocusState private var focused: Bool
  #endif
  #if os(iOS)
    @Environment(\.dynamicTypeSize) private var textSize
    @ScaledMetric(relativeTo: .subheadline) private var modelLabelWidth: CGFloat = 116
  #endif
  @State private var started = false
  @State private var contextCount = 0
  #if !os(watchOS)
    @State private var contextUsage: ComposerContextUsage?
    private var contextKey: ComposerContextKey {
      ComposerContextKey(messages: store.messages, runtime: store.runtime, settings: settings,
        caps: controller.caps, lastAssistant: store.lastAssistant)
    }
    @State private var choosingAttachments = false
    @State private var preferences = false
    @State private var review = false
    @StateObject private var workspace: WorkspaceActionsModel
    @StateObject private var worktrees: WorktreeManagerModel
    @State private var choosingFiles = false
  #endif

  init(api: APIClient, bus: EventBus, store: ChatStore, chatID: String, draft: Binding<String>,
    controller: ComposerController) {
    self.api = api
    self.bus = bus
    self.store = store
    self.chatID = chatID
    self._draft = draft
    #if !os(watchOS)
      _workspace = StateObject(wrappedValue: WorkspaceActionsModel(api: api, chatID: chatID))
      _worktrees = StateObject(wrappedValue: WorktreeManagerModel(api: api, chatID: chatID))
    #endif
    self.controller = controller
  }

  // MARK: Derived state

  private var settings: ComposerSettings {
    ComposerSettings(thread: store.thread, caps: controller.caps, started: started)
  }
  private var pauseIDs: Set<String> {
    Set(store.runtime["pause_reasons"].array.compactMap { $0["tool_call_id"].string }.filter { !$0.isEmpty })
  }
  private var approvals: [ComposerPythonApproval] { ComposerState.pythonApprovals(store.runtime) }
  private var unreadableApprovals: Int { ComposerState.unreadablePythonApprovals(store.runtime) }
  private var permissions: ComposerPermissions {
    ComposerPermissions(thread: store.thread, revision: store.settingsRevision)
  }
  private var questionsForReview: [JSON] {
    #if os(watchOS)
      WatchMessages.questions(store.pendingQuestions)
    #else
      store.pendingQuestions
    #endif
  }
  private var questionSets: [ComposerQuestionSet] { ComposerState.questionSets(questionsForReview) }
  private var webURL: URL? { ComposerCommands.webURL(api.baseURL, chatID: chatID) }
  private var canEditSettings: Bool { store.ready && store.settingsRevision != nil }
  private var imagesBlocked: Bool {
    !controller.images.isEmpty && controller.caps?.models[settings.model]?.multimodal != true
  }
  private var live: Bool {
    store.ready && bus.status == "connected" && store.runtime["stale"].bool != true
  }
  private var canSubmit: Bool {
    live && !imagesBlocked && controller.canSend(text: draft, contexts: contextCount)
  }
  private var showQueueButton: Bool {
    #if os(iOS)
      true
    #else
      !draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || !controller.images.isEmpty
        || contextCount > 0
    #endif
  }
  private var placeholder: String {
    !store.ready ? "Loading chat…" : store.busy ? "Queue a follow-up…" : "Message Refact"
  }
  private var stagingChanges: AnyPublisher<Void, Never> {
    staging?.objectWillChange.map { _ in () }.eraseToAnyPublisher() ?? Empty().eraseToAnyPublisher()
  }
  private var motion: Animation? { reduceMotion ? nil : .snappy(duration: 0.25) }

  // MARK: Body

  var body: some View {
    content
      #if !os(watchOS)
        .task { await controller.watchCatalog(bus) }
      #endif
      .onChange(of: controller.sending) { old, sending in
        guard old, !sending, draft.isEmpty, controller.sendIssue == nil, controller.actionError == nil else { return }
        #if os(watchOS)
          if !reviewing { showingActions = false }
        #elseif os(iOS)
          focused = false
        #endif
      }
      .onDisappear { controller.cancelPermission() }
      .onChange(of: live) { _, connected in
        if !connected { controller.cancelPermission() }
      }
      .onReceive(stagingChanges) { _ in
        Task { @MainActor in refreshContexts() }
      }
      .onAppear(perform: refreshContexts)
      #if !os(watchOS)
        .onChange(of: contextKey, initial: true) { _, _ in refreshUsage() }
        .onChange(of: store.snapshotNumber) { _, _ in refreshUsage() }
      #endif
  }

  #if !os(watchOS)
    private func refreshUsage() {
      started = ComposerState.started(store.messages)
      contextUsage = ComposerState.context(messages: store.messages, thread: store.thread, caps: controller.caps)
    }
  #endif

  private func refreshContexts() {
    contextCount = staging?.sendableIDs(chatID: chatID).count ?? 0
  }

  private var needsReview: Bool {
    #if !os(watchOS)
      if !pauseIDs.isEmpty || !approvals.isEmpty || unreadableApprovals > 0 { return true }
    #endif
    return questionsForReview.contains { $0["status"].string == "pending" }
  }

  #if os(watchOS)
    @State private var showingActions = false
    @State private var reviewing = false

    private var content: some View {
      let review = needsReview
      let title = review ? "Answer" : draft.isEmpty ? "Reply" : "Draft"
      let symbol = review ? "checklist" : draft.isEmpty ? "square.and.pencil" : "pencil.line"
      return HStack(spacing: 4) {
        Button {
          reviewing = review
          showingActions = true
        } label: {
          ViewThatFits(in: .horizontal) {
            HStack(spacing: 5) {
              Image(systemName: symbol)
              Text(title)
            }.padding(.horizontal, 10).fixedSize()
            Text(title).padding(.horizontal, 8).fixedSize()
            Image(systemName: symbol)
          }
          .actionTarget()
          .background((review ? Color.orange : Color.blue).opacity(0.30), in: Capsule())
        }
        .accessibilityLabel(review ? "Answer questions" : draft.isEmpty ? "Reply" : "Edit draft")
        .accessibilityHint(store.busy && !review ? "Queue a follow-up" : "")
      }
      .font(.footnote.weight(.semibold))
      .foregroundStyle(.primary)
      .buttonStyle(.plain)
      .sheet(isPresented: $showingActions) {
        ScrollView {
          VStack(alignment: .leading, spacing: 8) {
            if !store.ready || bus.status != "connected" || store.runtime["stale"].bool == true {
              Text("Waiting for the chat to reconnect…").font(.footnote)
            } else if reviewing {
              if needsReview { attention.disabled(!live) }
            } else if !needsReview {
              TextField(placeholder, text: $draft)
              Button(action: submit) {
                Label(store.busy ? "Queue message" : "Send message", systemImage: store.busy ? "clock" : "arrow.up")
                  .frame(maxWidth: .infinity)
              }
              .disabled(!canSubmit)
            }
            sendRecovery.disabled(!live)
            if let error = visibleActionError {
              Text(error).font(.footnote).foregroundStyle(.red)
            }
          }.fixedSize(horizontal: false, vertical: true)
            .padding(.horizontal, NativeLayout.inset).padding(.bottom, 8)
        }
        .navigationTitle(reviewing ? "Questions" : "Reply")
      }
      .onChange(of: needsReview) { _, _ in showingActions = false }
      .onChange(of: visibleActionError) { _, error in
        if error != nil && !showingActions {
          reviewing = needsReview
          showingActions = true
        }
      }
    }
  #else
    private var showGoalQueue: Bool {
      #if os(macOS)
        ComposerState.queued(store.runtime) > 0 || store.goal != .null
      #else
        ComposerState.queued(store.runtime) > 0
      #endif
    }

    private var content: some View {
      VStack(alignment: .leading, spacing: 8) {
        if needsReview {
          Button { review = true } label: {
            Label("Review requests", systemImage: "hand.raised")
              .frame(maxWidth: .infinity, minHeight: 32)
          }
          .buttonStyle(.bordered).tint(.orange)
        }
        if showGoalQueue || store.goalCommand.hasQueueEdit {
          GoalQueue(api: api, store: store) { text in
            draft = draft.isEmpty ? text : draft + "\n" + text
            #if os(macOS)
              editorFocus.focus()
            #else
              focused = true
            #endif
          }
        }
        if let attached = WorkspaceScope.attached(store.thread) {
          Label(attached.label + (attached.stale || attached.deleted ? " · Unavailable" : ""), systemImage: "arrow.triangle.branch")
            .font(.caption).lineLimit(1).truncationMode(.middle).help(attached.root)
        }
        editor
        notes
      }
      .sheet(isPresented: $preferences) { settingsSheet }
      .sheet(isPresented: $review) {
        NavigationStack {
          ScrollView {
            VStack(alignment: .leading, spacing: 16) { attention }.padding().dialogControls()
          }
          .disabled(!live)
          .accessibilityIdentifier("chat-decisions")
          .navigationTitle("Review requests").compactDialogTitle()
          .toolbar {
            ToolbarItem(placement: .cancellationAction) { Button("Done") { review = false } }
          }
        }
        #if os(macOS)
          .frame(width: 560, height: 540)
        #endif
      }
      .onChange(of: needsReview) { _, needed in if !needed { review = false } }
      .task(id: store.chatID) { if !api.isMember { await workspace.watch(bus) } }
      .onChange(of: WorkspaceScope.attached(store.thread)?.id, initial: true) { _, id in
        workspace.observe(attached: id)
      }
      .padding(.horizontal, NativeLayout.inset)
      #if os(iOS)
        .padding(.vertical, 5)
      #else
        .padding(.vertical, 8)
      #endif
      .frame(maxWidth: 920)
      .frame(maxWidth: .infinity)
      .animation(motion, value: pauseIDs)
      .animation(motion, value: approvals)
      .animation(motion, value: questionSets)
    }

  #endif

    // MARK: Waiting decisions

    @ViewBuilder private var attention: some View {
      ForEach(questionsForReview.filter { QuestionResponseSet($0)?.pending == true }, id: \.self) { set in
        NativeQuestions(store: store, api: api, set: set) {
          bus.refresh("chat.thread", chatID: chatID)
        }
      }
      if let set = questionSets.first {
        ComposerQuestionCard(
          set: set, phase: controller.answers,
          submit: { answers in Task { guard live, controller.owns(store) else { return }; await controller.answer(set, answers) } },
          check: { check("answers") }
        )
        .id(set.id)
        .transition(.move(edge: .bottom).combined(with: .opacity))
      } else if ComposerState.unsupportedQuestions(questionsForReview) > 0 {
        ComposerHandoffCard(
          title: "The agent is asking you a question",
          detail: "This question uses a response form the app can't show yet. Answer it in the browser.",
          url: webURL)
      }
      #if !os(watchOS)
      let pauses = ComposerState.pauses(store.runtime, messages: store.messages)
      if !pauses.isEmpty {
        ComposerToolCard(
          pauses: pauses, phase: controller.tools,
          decide: { accepted in Task { guard live, controller.owns(store) else { return }; await controller.decideTools(pauses, accepted: accepted) } },
          check: { check("tools") }
        )
        .transition(.move(edge: .bottom).combined(with: .opacity))
      }
      if let request = approvals.first {
        ComposerPythonCard(
          request: request, waiting: approvals.count - 1 + unreadableApprovals, phase: controller.python,
          decide: { decision in Task { guard live, controller.owns(store) else { return }; await controller.decidePython(request, decision: decision) } },
          check: { check("python") }
        )
        .id(request.requestID)
        .transition(.move(edge: .bottom).combined(with: .opacity))
      } else if unreadableApprovals > 0 {
        ComposerHandoffCard(
          title: "A script needs approval",
          detail: "This approval request can't be read by the app. Review it in the browser.",
          url: webURL)
      }
      #endif
    }

  #if !os(watchOS)
    // MARK: Editor

    private var editor: some View {
      VStack(alignment: .leading, spacing: 6) {
        #if os(macOS)
          macEditor
        #else
          if !controller.images.isEmpty || controller.importing > 0 { imageTray }
          phoneEditor
          if permissions.dangerous {
            Label("Dangerous commands run without asking", systemImage: "exclamationmark.triangle")
              .font(.footnote).foregroundStyle(.red)
          }
        #endif
      }
    }

    #if os(macOS)
      private var macEditor: some View {
        MacComposer(draft: $draft, placeholder: placeholder, focus: editorFocus, submit: submit) {
          modelControl(compact: true).disabled(controller.sending)
          reasoningControl.layoutPriority(1).disabled(controller.sending)
          if controller.settings.working { ProgressView().controlSize(.mini) }
        } attachments: {
          if !controller.images.isEmpty || controller.importing > 0 { imageTray }
        } actions: { layout in
          HStack(spacing: 4) {
            if layout.scrollTools {
              ScrollView(.horizontal) { HStack(spacing: 4) { macTools(layout) } }
                .scrollBounceBehavior(.basedOnSize)
            } else {
              macTools(layout)
            }
            sendControls.fixedSize()
          }
          .buttonStyle(.plain)
        }
      }

      @ViewBuilder private func macTools(_ layout: MacComposerLayout) -> some View {
        attachmentButton
        Button { preferences = true } label: {
          Label("Chat settings", systemImage: "slider.horizontal.3").labelStyle(.iconOnly).actionTarget()
        }
        .help("Chat settings")
        if permissions.availability != .hidden { permissionButton(layout).disabled(controller.sending) }
        Spacer(minLength: 0)
        if let usage = contextUsage {
          ComposerContextGauge(usage: usage, detailed: layout.showUsageText, inline: true)
        }
        if store.ready && !api.isMember {
          WorkspaceQuotaControl(
            bus: bus, model: workspace, currentModel: settings.model, inline: true, showsValue: layout.showQuotaText)
        }
      }

      private func permissionButton(_ layout: MacComposerLayout) -> some View {
        let title = permissions.dangerous ? "Auto commands" : permissions.editing ? "Auto edits" : "Ask first"
        return Button { showingPermissions = true } label: {
          HStack(spacing: 4) {
            Image(systemName: permissions.dangerous ? "exclamationmark.shield.fill" : "checkmark.shield")
            if layout.showPermissionText { Text(title).font(.callout).lineLimit(1) }
          }
          .actionTarget()
        }
        .foregroundStyle(permissions.dangerous ? Color.red : Color.secondary)
        .accessibilityLabel("Permissions")
        .accessibilityValue(title)
        .help(permissions.dangerous ? "Dangerous commands run without asking. Review permissions." : "Permissions: \(title)")
        .popover(isPresented: $showingPermissions) {
          withPermissionConfirmation {
            VStack(alignment: .leading, spacing: 10) {
              Text("Permissions").font(.headline)
              permissionsControl
            }
            .disabled(!live)
            .padding().frame(width: 310)
          }
        }
      }
    #endif

    #if os(iOS)
      private var phoneEditor: some View {
        VStack(spacing: 0) {
          TextField(placeholder, text: $draft, axis: .vertical)
            .textFieldStyle(.plain)
            .lineLimit(1...5)
            .focused($focused)
            .padding(.horizontal, 12)
            .frame(minHeight: NativeLayout.target)
            .contentShape(Rectangle())
            .onTapGesture { focused = true }
            .accessibilityLabel("Message")
          if textSize.isAccessibilitySize && !settings.model.isEmpty {
            Text(ComposerFormat.shortModel(settings.model)).font(.caption).lineLimit(1)
              .truncationMode(.middle).frame(maxWidth: .infinity, alignment: .leading)
              .padding(.horizontal, 12).foregroundStyle(.secondary)
          }
          PhoneComposerActions {
            HStack(spacing: 2) {
              if attachAvailable { attachmentButton.fixedSize().dynamicTypeSize(...DynamicTypeSize.xxxLarge) }
              phoneSettings
            }
            HStack(spacing: 2) {
              PhoneGoalProgress(store: store, webURL: webURL, connected: live, queued: showGoalQueue)
              sendControls.fixedSize().dynamicTypeSize(...DynamicTypeSize.xxxLarge)
            }
          }
        }
        .padding(4)
        .background(.fill.tertiary, in: RoundedRectangle(cornerRadius: 22))
        .overlay {
          RoundedRectangle(cornerRadius: 22)
            .strokeBorder(focused ? Color.accentColor.opacity(0.65) : Color.secondary.opacity(0.2))
            .allowsHitTesting(false)
            .animation(reduceMotion ? nil : .easeOut(duration: 0.16), value: focused)
        }
      }

      private var phoneSettings: some View {
        let model = settings.model
        let limit = contextKey.limit
        return Button { preferences = true } label: {
          ViewThatFits(in: .horizontal) {
            HStack(spacing: 6) {
              settingsIcon
              modelLabel(model)
              if let usage = contextUsage {
                ComposerContextRing(usage: usage)
                Text(usage.fraction, format: .percent.precision(.fractionLength(0)))
                  .font(.caption.monospacedDigit()).foregroundStyle(.secondary)
              } else if let limit {
                Text(ComposerFormat.tokens(limit)).font(.caption).foregroundStyle(.secondary)
              }
            }
            .padding(.horizontal, 6).fixedSize()
            HStack(spacing: 6) {
              settingsIcon
              modelLabel(model)
              if let usage = contextUsage { ComposerContextRing(usage: usage) }
            }
            .padding(.horizontal, 6).frame(minWidth: modelLabelWidth, idealWidth: modelLabelWidth)
            if let usage = contextUsage {
              HStack(spacing: 6) {
                settingsIcon
                ComposerContextRing(usage: usage)
              }.padding(.horizontal, 4).fixedSize()
            }
            settingsIcon
          }
          .actionTarget()
        }
        .buttonStyle(.plain)
        .accessibilityLabel("Chat settings")
        .accessibilityValue(phoneSettingsValue(model: model, limit: limit))
        .help("Chat settings")
      }

      private var settingsIcon: some View {
        Image(systemName: permissions.dangerous ? "exclamationmark.shield.fill" : "slider.horizontal.3")
          .foregroundStyle(permissions.dangerous ? Color.red : Color.accentColor)
          .dynamicTypeSize(...DynamicTypeSize.xxxLarge)
      }

      private func modelLabel(_ model: String) -> some View {
        Text(model.isEmpty ? "Settings" : ComposerFormat.shortModel(model))
          .font(.subheadline.weight(.medium))
          .lineLimit(1).truncationMode(.middle)
      }

      private func phoneSettingsValue(model: String, limit: Int?) -> String {
        guard let limit else { return model }
        if let usage = contextUsage { return "\(model), \(usage.tokens) of \(limit) context tokens used" }
        return "\(model), \(limit) token context window"
      }
    #endif

    private var settingsSheet: some View {
      withPermissionConfirmation { settingsForm }
        .fileImporter(isPresented: $choosingFiles, allowedContentTypes: [.image], allowsMultipleSelection: true) {
          importFiles($0)
        }
    }

    private var settingsForm: some View {
      NavigationStack {
        Form {
          Section("Response") {
            modelControl(compact: false)
            reasoningControl
            if controller.settings.working { ProgressView("Applying…") }
            if let message = controller.settings.message, !controller.settings.working {
              Text(message).foregroundStyle(.orange)
              Button("Check status") { check("settings") }
            }
          }
          if attachAvailable {
            Section {
              Button("Choose Files…", systemImage: "folder") { choosingFiles = true }
                .disabled(controller.importing > 0)
                .accessibilityHint("Attach image files to this message")
            }
          }
          if permissions.availability != .hidden {
            Section("Permissions") { permissionsControl }
          }
          if let usage = contextUsage {
            Section("Context") { ComposerContextGauge(usage: usage, detailed: true) }
          }
          if store.ready && !api.isMember {
            Section("Workspace") {
              WorkspaceActions(api: api, bus: bus, store: store, controller: controller, model: workspace, manager: worktrees)
            }
          }
        }
        .disabled(!live)
        .formStyle(.grouped)
        .navigationTitle("Chat settings").compactDialogTitle()
        .toolbar {
          ToolbarItem(placement: .confirmationAction) { Button("Done") { preferences = false } }
        }
      }
      #if os(macOS)
        .frame(minWidth: 440, idealWidth: 480, minHeight: 420, idealHeight: 560)
      #endif
    }

    private func withPermissionConfirmation<Content: View>(@ViewBuilder content: () -> Content) -> some View {
      content()
        .onDisappear { controller.cancelPermission() }
        .alert("Auto-approve dangerous commands?", isPresented: confirmingDangerous) {
          Button("Turn On", role: .destructive) {
            guard live else { controller.cancelPermission(); return }
            controller.confirmPermission(current: permissions)
          }
          Button("Cancel", role: .cancel) { controller.cancelPermission() }
        } message: {
          Text(ComposerPermissions.dangerousWarning)
        }
    }

    private var imageTray: some View {
      ScrollView(.horizontal, showsIndicators: false) {
        HStack(spacing: 8) {
          ForEach(Array(controller.images.enumerated()), id: \.element.id) { index, image in
            ComposerThumbnail(image: image, index: index + 1) { controller.removeImage(image.id) }
          }
          if controller.importing > 0 {
            ProgressView()
              .controlSize(.small)
              .frame(width: 48, height: 48)
              .accessibilityLabel("Preparing image")
          }
        }
        .padding(.top, 2)
      }
    }

    // MARK: Approval preferences

    @ViewBuilder private var permissionsControl: some View {
      if permissions.availability != .hidden {
        ComposerPermissionRows(permissions: permissions, phase: controller.settings) { change in
          Task { guard live, controller.owns(store) else { return }; await controller.requestPermission(change, current: permissions) }
        }
      }
    }

    private var confirmingDangerous: Binding<Bool> {
      Binding(
        get: { controller.pendingPermission != nil },
        set: { presented in
          guard !presented else { return }
          Task { @MainActor in
            await Task.yield()
            controller.cancelPermission()
          }
        })
    }

    // MARK: Model and reasoning

    @ViewBuilder private func modelControl(compact: Bool) -> some View {
      let current = settings.model
      let title = ComposerFormat.shortModel(current)
      if let caps = controller.caps, canEditSettings, !current.isEmpty {
        NativeModelPicker(caps: caps, current: current, compact: compact) { id in
          guard !store.busy, !controller.settings.blocked else { return }
          apply(settings.modelPatch(id))
        }
        .disabled(store.busy || controller.settings.blocked)
        .help(store.busy ? "Model changes are available when the response finishes." : "Choose model: \(current)")
      } else if !current.isEmpty {
        Label(title, systemImage: "cpu")
          .lineLimit(1)
          .foregroundStyle(.secondary)
          .help(controller.catalogIssue ?? "Model: \(current)")
          .accessibilityLabel("Model \(current)")
      } else if let issue = controller.catalogIssue {
        Label("Models unavailable", systemImage: "exclamationmark.triangle")
          .foregroundStyle(.secondary)
          .help(issue)
      }
    }

    @ViewBuilder private var reasoningControl: some View {
      let info = controller.caps?.models[settings.model]
      if canEditSettings, let info, info.supportsReasoning {
        let enabled = settings.reasoningEnabled(info)
        let options = settings.effortOptions(info)
        let title = enabled ? (options.isEmpty ? "Reasoning" : ComposerFormat.effort(settings.displayedEffort)) : "Off"
        Menu {
          reasoningItems(info)
        } label: {
          ComposerSettingLabel(title: "Reasoning", value: title, symbol: "brain")
        }
        .composerRow()
        .disabled(store.busy || controller.settings.blocked)
        .help("Reasoning: \(title)")
        .accessibilityLabel("Reasoning")
        .accessibilityValue(title)
      }
    }

    @ViewBuilder private func reasoningItems(_ info: ComposerModelInfo) -> some View {
      let enabled = settings.reasoningEnabled(info)
      let options = settings.effortOptions(info)
      Toggle(
        "Reasoning",
        isOn: Binding(get: { enabled }, set: { apply(settings.reasoningPatch($0)) }))
      if enabled && !options.isEmpty {
        Section("Effort") {
          ForEach(options, id: \.self) { level in
            Button {
              apply(settings.effortPatch(level))
            } label: {
              if settings.displayedEffort == level {
                Label(ComposerFormat.effort(level), systemImage: "checkmark")
              } else {
                Text(ComposerFormat.effort(level))
              }
            }
            .disabled(settings.effort == level)
          }
        }
      }
      if enabled && info.thinkingBudget {
        Section("Thinking tokens") {
          ForEach([2048, 4096, 8192, 16384, 24576, 32768], id: \.self) { budget in
            Button {
              apply(settings.budgetPatch(budget))
            } label: {
              if (settings.thinkingBudget ?? ComposerSettings.defaultBudget) == budget {
                Label(ComposerFormat.tokens(budget), systemImage: "checkmark")
              } else {
                Text(ComposerFormat.tokens(budget))
              }
            }
          }
        }
      }
      if settings.started {
        Section {
          Text("Changing reasoning mid-chat may break prompt caching and make the next turn more expensive.")
        }
      }
    }

    // MARK: Attachments

    private var attachmentButton: some View {
      Button { choosingAttachments = true } label: {
        Label("Attach image files", systemImage: "paperclip").labelStyle(.iconOnly).actionTarget()
      }
      .buttonStyle(.plain)
      .disabled(!attachAvailable || controller.importing > 0)
      .help(attachmentHelp)
      .fileImporter(isPresented: $choosingAttachments, allowedContentTypes: [.image], allowsMultipleSelection: true) {
        importFiles($0)
      }
    }

    private var attachmentHelp: String {
      if controller.images.count >= ComposerImages.maxCount { return "Image limit reached" }
      return attachAvailable ? "Attach image files…" : "Choose a model that supports images to attach files."
    }

    private var attachAvailable: Bool {
      controller.caps?.models[settings.model]?.multimodal == true
        && controller.images.count < ComposerImages.maxCount
    }

    private func importFiles(_ result: Result<[URL], Error>) {
      switch result {
      case .failure(let error):
        controller.beginImport()
        controller.finishImport(.failure(error))
      case .success(let urls):
        for url in urls {
          controller.beginImport()
          Task {
            let image = await Task.detached(priority: .userInitiated) { () -> Result<ComposerImage, Error> in
              let scoped = url.startAccessingSecurityScopedResource()
              defer { if scoped { url.stopAccessingSecurityScopedResource() } }
              let size = (try? url.resourceValues(forKeys: [.fileSizeKey]).fileSize) ?? 0
              guard size <= ComposerImages.maxSourceBytes else { return .failure(ComposerImageError.tooLarge) }
              return Result { try ComposerImages.make(Data(contentsOf: url)) }
            }.value
            controller.finishImport(image)
          }
        }
      }
    }

    // MARK: Send / queue / stop

    @ViewBuilder private var sendControls: some View {
      HStack(spacing: 4) {
        if store.busy {
          if showQueueButton {
            Button(action: submit) {
              Label("Queue message", systemImage: "clock.arrow.circlepath").labelStyle(.iconOnly)
            }
            .composerIconButton(prominent: false)
            .disabled(!canSubmit)
            #if !os(macOS)
              .keyboardShortcut(.return, modifiers: .command)
            #endif
            .help("Queue message · sends after the current response and tools")
          }
          Button(action: stop) {
            if controller.stopping {
              ProgressView().controlSize(.small)
            } else {
              Label("Stop generation", systemImage: "stop.fill").labelStyle(.iconOnly)
            }
          }
          .composerIconButton(prominent: true)
          .tint(.red)
          .disabled(controller.stopping)
          .keyboardShortcut(".", modifiers: .command)
          .help("Stop generation")
        } else {
          Button(action: submit) {
            if controller.sending {
              ProgressView().controlSize(.small)
            } else {
              Label("Send message", systemImage: "arrow.up").labelStyle(.iconOnly)
            }
          }
          .composerIconButton(prominent: true)
          .disabled(!canSubmit)
          #if !os(macOS)
            .keyboardShortcut(.return, modifiers: .command)
          #endif
          .help("Send")
        }
      }
    }

    // MARK: Inline notes (composer-local only; the chat error is shown above the transcript)

    private var dismissNote: (() -> Void)? {
      if controller.settings.blocked { return nil }
      return { controller.dismissSettingsNote() }
    }

    @ViewBuilder private var notes: some View {
      sendRecovery
      if imagesBlocked {
        ComposerNote(
          text: "The selected model can't read images. Remove them or choose a model that supports images.",
          tone: .warning)
      }
      if let error = visibleActionError {
        ComposerNote(text: error, tone: .error, dismiss: controller.dismissActionError)
      }
      if let message = controller.settings.message, !controller.settings.working {
        ComposerNote(
          text: message, tone: .warning,
          action: ("Check status", { check("settings") }), dismiss: dismissNote)
      }
    }
  #endif

  private var visibleActionError: String? {
    guard let error = controller.actionError else { return nil }
    if let chat = store.error, error.contains(chat) { return nil }
    return error
  }

  // MARK: Actions

  private func apply(_ patch: JSON) {
    guard live, !store.busy else { return }
    Task { guard live, controller.owns(store) else { return }; await controller.applySettings(patch) }
  }

  private func check(_ key: String) {
    guard live, controller.owns(store) else { return }
    controller.checkStatus(key)
    bus.refresh("chat.thread", chatID: chatID)
  }

  private var canRetry: Bool {
    live && !imagesBlocked && controller.canRetry(text: draft, contexts: staging?.sendableIDs(chatID: chatID) ?? [])
  }

  @ViewBuilder private var sendRecovery: some View {
    if let issue = controller.sendIssue {
      VStack(alignment: .leading, spacing: 4) {
        Text(issue).foregroundStyle(.orange).fixedSize(horizontal: false, vertical: true)
        Button("Check status") { check("send") }
        if controller.canRetrySend {
          Button("Retry same message") {
            Task { if canRetry { await controller.retrySend(store: store) } }
          }.disabled(!canRetry)
          Button("Keep draft and unlock") { confirmUnlock = true }
            .alert("Unlock sending?", isPresented: $confirmUnlock) {
              Button("Unlock", role: .destructive) { if live { controller.unlockSend() } }
              Button("Cancel", role: .cancel) {}
            } message: {
              Text("The original may still arrive. Sending again as a new message could duplicate it.")
            }
        }
      }.font(.footnote).buttonStyle(.bordered)
    }
  }

  private func submit() {
    #if os(macOS)
      guard !editorFocus.composing else { return }
    #endif
    guard canSubmit else { return }
    let text = draft
    let editRevision = controller.editor?.revision
    let revision = store.settingsRevision
    let ids = staging?.sendableIDs(chatID: chatID) ?? []
    Task {
      guard canSubmit, store.settingsRevision == revision, controller.editor?.revision == editRevision, draft == text,
        (staging?.sendableIDs(chatID: chatID) ?? []) == ids else { return }
      _ = await controller.send(text, contexts: ids, store: store) { [staging, chatID] sentIDs in
        staging?.consume(chatID: chatID, ids: sentIDs)
      }
    }
  }

  private func stop() {
    Task { guard live, controller.owns(store) else { return }; await controller.stop { try await store.stop() } }
  }
}

