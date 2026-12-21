#if canImport(WebKit) && !os(watchOS)
  import Combine
  import SwiftUI
  #if canImport(AppKit)
    import AppKit
  #endif

  /// One mounted app: registration lease, document, bridge handlers, presence,
  /// live events, sources and host-rendered capture (AppSurface.tsx).
  @MainActor
  final class AppSurfaceModel: ObservableObject {
    enum Phase: Equatable {
      case loading
      case ready
      case failed(String)
    }

    struct Notice: Equatable {
      let text: String
      let reconnect: Bool
    }

    static let unavailable = "This app is unavailable. Its binding is preserved."
    static let connectionLost = "App view connection lost. Reconnect to restore live features."
    static let publishedNotice =
      "Changes stay in this view. Host actions and live sources are unavailable."

    @Published private(set) var phase: Phase = .loading
    @Published var notice: Notice?
    @Published private(set) var frame: AppWebFrame?

    let target: AppSurfaceTarget
    var onFocusRequest: (() -> Void)?
    var onCloseRequest: (() -> Void)?

    private let service: AppsService
    private let bus: EventBus
    private weak var staging: AppContextStaging?
    let viewID = AppsText.newUUID()
    private let channel = AppBridgeProtocol.newChannel()
    private(set) var lease = AppViewLease()
    private var cursor = AppEventCursor()
    private var sources = AppSourceVersions()
    private var latest: AppViewsProjection?
    private var bridge: AppBridgeHost?
    private var state = AppStateRecord(revision: 0, value: .null)
    private var requestedStateRevision = 0
    private var tasks: [Task<Void, Never>] = []
    private var statusWatch: AnyCancellable?
    private var documentRequested = false
    private var appearance = "light"
    private var tokens: [String: String] = [:]
    private var visible = false
    private var focused = false
    private var lastPresence = ""
    private var captureEnabled = false
    private var started = false
    private(set) var stopped = false

    init(target: AppSurfaceTarget, api: APIClient, bus: EventBus, staging: AppContextStaging?) {
      self.target = target
      self.service = AppsService(api: api)
      self.bus = bus
      self.staging = staging
    }

    private var connected: Bool { bus.status == "connected" }

    private func activeIdentity() -> AppViewIdentity? {
      stopped ? nil : lease.active(connected: connected)
    }

    private func fail(_ message: String, _ error: Error? = nil) {
      guard !stopped else { return }
      if let error, !(error is CancellationError) {
        phase = .failed("\(message)\n\(AppsService.describe(error))")
      } else {
        phase = .failed(message)
      }
    }

    // MARK: Lifecycle

    func start(appearance: String, tokens: [String: String]) {
      guard !started, !stopped else { return }
      started = true
      self.appearance = appearance
      self.tokens = tokens
      target.live ? startLive() : startPublished()
    }

    /// Cancels every task, detaches the bridge, tears down WebKit and releases the view.
    func stop() {
      guard !stopped else { return }
      stopped = true
      tasks.forEach { $0.cancel() }
      tasks.removeAll()
      statusWatch = nil
      bridge?.detach()
      bridge = nil
      frame?.tearDown()
      frame = nil
      if let identity = lease.identity {
        let service = service
        let host = target.chatID
        Task.detached {
          _ = try? await service.command(
            [
              "action": .string("view_unregister"), "view_id": .string(identity.viewID),
              "view_token": .string(identity.viewToken),
            ], hostChatID: host)
        }
      }
    }

    func updateTheme(appearance: String, tokens: [String: String]) {
      guard appearance != self.appearance || tokens != self.tokens else { return }
      self.appearance = appearance
      self.tokens = tokens
      guard bridge?.isReady == true else { return }
      bridge?.notify(
        "theme", .object(["appearance": .string(appearance), "tokens": AppTheme.json(tokens)]))
    }

    func setVisible(_ value: Bool) {
      guard visible != value else { return }
      visible = value
      syncPresence()
    }

    func setFocused(_ value: Bool) {
      guard focused != value else { return }
      focused = value
      if value { onFocusRequest?() }
      syncPresence()
    }

    // MARK: Published (read-only) mode

    private func startPublished() {
      tasks.append(
        Task { [weak self] in
          guard let self else { return }
          do {
            let html = try await service.published(appID: target.appID, revision: target.revision)
            try await mount(html: html, initialState: .null)
            notice = Notice(text: Self.publishedNotice, reconnect: false)
          } catch {
            fail("This published app is unavailable.", error)
          }
        })
    }

    // MARK: Live mode

    private func startLive() {
      guard
        let variant = AppsVariant.view(
          viewID: viewID, appID: target.appID, bindingID: target.bindingID)
      else {
        fail(Self.unavailable)
        return
      }
      statusWatch = bus.$status.sink { [weak self] status in
        guard status == "reconnecting" else { return }
        Task { @MainActor in self?.lease.reconnecting() }
      }
      let bus = bus
      let chat = target.chatID
      tasks.append(
        Task { [weak self] in
          do {
            for try await event in bus.events("apps.views", chatID: chat, variant: variant) {
              guard let self, !self.stopped else { return }
              self.handle(event)
            }
            self?.fail(Self.unavailable)
          } catch {
            self?.fail(Self.unavailable, error)
          }
        })
    }

    func handle(_ event: BusEvent) {
      switch event.type {
      case "snapshot":
        guard let projection = AppViewsProjection.parse(event.payload) else {
          lease.reset()
          latest = nil
          notice = Notice(text: "Invalid app view response. Reconnect to try again.", reconnect: true)
          return
        }
        latest = projection
        if notice?.reconnect == true { notice = nil }
        let row = AppViewLease.row(
          in: projection, viewID: viewID, appID: target.appID, revision: target.revision)
        switch lease.snapshot(row: row) {
        case .admit(let admission):
          _ = cursor.take(projection.events)
          register(admission: admission)
        case .restore:
          restoreLease()
        case .none:
          break
        }
      case "unavailable":
        lease.unavailable()
        latest = nil
        notice = Notice(text: Self.connectionLost, reconnect: true)
      case "reset":
        lease.reset()
        latest = nil
      default:
        break
      }
    }

    private func register(admission: Int) {
      var fields: [String: JSON] = [
        "action": .string("view_register"), "view_id": .string(viewID),
        "app_id": .string(target.appID),
      ]
      if let binding = target.bindingID {
        fields["binding_id"] = .string(binding)
        if let chat = target.chatID { fields["chat_id"] = .string(chat) }
      }
      if phase != .ready { notice = nil }
      tasks.append(
        Task { [weak self] in
          guard let self else { return }
          do {
            let response = try await service.command(fields, hostChatID: target.chatID)
            guard let identity = AppViewIdentity.parse(response), identity.viewID == viewID,
              identity.revision == target.revision
            else { throw AppsFailure.invalidResponse("app view registration") }
            guard !stopped, lease.accept(identity, admission: admission) else { return }
            restoreLease()
          } catch {
            guard !stopped, admission == lease.admission else { return }
            fail("App view registration failed.", error)
          }
        })
    }

    private func restoreLease() {
      guard lease.restore(connected: connected) else { return }
      syncPresence()
      if !documentRequested {
        documentRequested = true
        loadDocument()
      }
      if let snapshot = latest { receive(snapshot) }
      refreshReplacementState()
    }

    private func loadDocument() {
      tasks.append(
        Task { [weak self] in
          guard let self else { return }
          do {
            let document = try await service.document(
              appID: target.appID, revision: target.revision, chatID: target.chatID,
              bindingID: target.bindingID)
            state = document.state
            requestedStateRevision = document.state.revision
            try await mount(html: document.html, initialState: document.state.value)
          } catch {
            fail(Self.unavailable, error)
          }
        })
    }

    private func mount(html: String, initialState: JSON) async throws {
      guard !stopped else { return }
      let capture = AppCaptureRuntimeSource.bundled
      let source = try AppDocumentBuilder.build(
        html: html, channel: channel, generation: 1, appearance: appearance, tokens: tokens,
        initialState: initialState, title: target.name, capture: capture)
      let frame = AppWebFrame()
      let bridge = AppBridgeHost(channel: channel, generation: 1) { [weak frame] envelope in
        frame?.deliver(envelope.appsText) ?? false
      }
      bridge.handler = { [weak self] request in
        guard let self else { throw AppBridgeError(code: "detached", message: "app view closed") }
        return try await self.respond(to: request)
      }
      bridge.onReady = { [weak self] in
        guard let self else { return }
        syncPresence()
        if let snapshot = latest { receive(snapshot) }
      }
      bridge.attach()
      frame.onMessage = { [weak bridge] text in bridge?.receive(text: text) }
      frame.onFocusChange = { [weak self] value in self?.setFocused(value) }
      frame.onTerminated = { [weak self] in
        self?.fail("The app stopped unexpectedly. Reload it to start again.")
      }
      frame.onBlockedNavigation = { [weak self] url in
        let host = url?.host().map { " to \($0)" } ?? ""
        self?.notice = Notice(
          text: "Blocked navigation\(host). Apps cannot open pages, windows or downloads.",
          reconnect: false)
      }
      do {
        try await frame.load(source, title: target.name)
      } catch {
        frame.tearDown()
        bridge.detach()
        throw AppsFailure.message(
          "App isolation could not be enabled, so the app was not loaded. \(AppsService.describe(error))"
        )
      }
      guard !stopped else {
        frame.tearDown()
        bridge.detach()
        return
      }
      self.bridge = bridge
      self.frame = frame
      captureEnabled = capture != nil
      phase = .ready
      refreshReplacementState()
    }

    // MARK: Bridge handlers

    private func credentials(_ current: AppViewIdentity?) throws -> [String: JSON] {
      guard let current else {
        throw AppBridgeError(code: "handler_error", message: "App view connection is not ready")
      }
      return ["view_id": .string(current.viewID), "view_token": .string(current.viewToken)]
    }

    private var scope: JSON {
      if let binding = target.bindingID {
        return .object(["type": .string("binding"), "binding_id": .string(binding)])
      }
      return .object(["type": .string("standalone")])
    }

    private func stateFields(_ action: String, _ current: AppViewIdentity?) throws -> [String: JSON]
    {
      var fields = try credentials(current)
      fields["action"] = .string(action)
      fields["app_id"] = .string(target.appID)
      fields["scope"] = scope
      if target.bindingID != nil, let chat = target.chatID { fields["chat_id"] = .string(chat) }
      return fields
    }

    private func command(_ fields: [String: JSON]) async throws -> JSON {
      do {
        return try await service.command(fields, hostChatID: target.chatID)
      } catch let error as AppBridgeError {
        throw error
      } catch {
        throw AppBridgeError(code: "handler_error", message: AppsService.describe(error))
      }
    }

    private var stateResult: JSON {
      .object(["state": state.value, "revision": .number(Double(state.revision))])
    }

    private func accept(state result: JSON, _ current: AppViewIdentity?) throws -> JSON {
      guard result.appsIsObject, let revision = result["revision"].appsSafeCount,
        result.appsHas("value")
      else { throw AppBridgeError(code: "handler_error", message: "Invalid app state response") }
      guard activeIdentity() == current else {
        throw AppBridgeError(code: "handler_error", message: "App view changed")
      }
      if revision >= state.revision {
        let changed = revision > state.revision
        state = AppStateRecord(revision: revision, value: result["value"])
        if changed {
          bridge?.notify(
            "state", .object(["state": state.value, "revision": .number(Double(revision))]))
        }
      }
      return stateResult
    }

    private func readScopedState(_ current: AppViewIdentity?) async throws -> JSON {
      let result = try await command(try stateFields("state_get", current))
      return try accept(state: result, current)
    }

    private func refreshScopedState(_ current: AppViewIdentity) {
      Task { [weak self] in
        guard let self else { return }
        do {
          _ = try await readScopedState(current)
        } catch {
          if activeIdentity() == current {
            notice = Notice(text: "App state refresh failed.", reconnect: false)
          }
        }
      }
    }

    private func refreshReplacementState() {
      guard bridge != nil, let current = activeIdentity(), lease.replacementNeedsState else {
        return
      }
      lease.replacementNeedsState = false
      refreshScopedState(current)
    }

    func respond(to request: AppChildRequest) async throws -> JSON {
      guard target.live else { return try respondPublished(to: request) }
      switch request {
      case .ready:
        var result: [String: JSON] = [
          "app_id": .string(target.appID), "appearance": .string(appearance),
          "tokens": AppTheme.json(tokens), "state": state.value,
          "revision": .number(Double(state.revision)),
        ]
        if let binding = target.bindingID { result["binding_id"] = .string(binding) }
        if let chat = target.chatID { result["chat_id"] = .string(chat) }
        return .object(result)
      case .stateGet:
        return try await readScopedState(activeIdentity())
      case .stateSet(let value):
        let current = activeIdentity()
        var fields = try stateFields("state_set", current)
        fields["expected_revision"] = .number(Double(state.revision))
        fields["value"] = value
        return try accept(state: try await command(fields), current)
      case .eventEmit(let name, let payload):
        var fields = try credentials(activeIdentity())
        fields["action"] = .string("event_emit")
        fields["channel"] = .string(name)
        fields["data"] = payload
        return try await command(fields)
      case .actionRequest(let name, let payload):
        var fields = try credentials(activeIdentity())
        fields["action"] = .string("action_request")
        fields["request_id"] = .string(AppsText.newUUID())
        fields["action_id"] = .string(name)
        fields["payload"] = payload
        return try await command(fields)
      case .contextStage(let text, let label):
        guard let chat = target.chatID, let binding = target.bindingID else {
          throw AppBridgeError(
            code: "handler_error", message: "Attach this app to a chat before staging context")
        }
        guard let staging else {
          throw AppBridgeError(
            code: "unsupported", message: "Staging app context is not available in this client")
        }
        guard AppsText.jsLength(text) <= AppContextPolicy.maxText else {
          throw AppBridgeError(code: "handler_error", message: "Invalid selected context")
        }
        let identity = activeIdentity()
        var fields = try credentials(identity)
        fields["action"] = .string("context_stage")
        fields["text"] = .string(text)
        if let label { fields["label"] = .string(AppsText.jsPrefix(label, 80)) }
        let result = try await command(fields)
        guard activeIdentity() == identity else {
          throw AppBridgeError(code: "detached", message: "App view changed")
        }
        guard
          let context = StagedAppContext.fromStageResponse(
            result, appID: target.appID, bindingID: binding, viewID: viewID)
        else {
          throw AppBridgeError(code: "handler_error", message: "Invalid staged context response")
        }
        guard staging.stage(context, chatID: chat) else {
          throw AppBridgeError(code: "handler_error", message: "Selected app context limit reached")
        }
        return .object(["staged": .bool(true)])
      }
    }

    /// PublishedFrame handlers: state stays in this view only.
    private func respondPublished(to request: AppChildRequest) throws -> JSON {
      switch request {
      case .ready:
        return .object([
          "app_id": .string(target.appID), "state": state.value,
          "revision": .number(Double(state.revision)), "appearance": .string(appearance),
          "tokens": AppTheme.json(tokens),
        ])
      case .stateGet:
        return stateResult
      case .stateSet(let value):
        state = AppStateRecord(revision: state.revision + 1, value: value)
        return stateResult
      default:
        throw AppBridgeError(code: "unsupported", message: "\(request.method) not granted")
      }
    }

    // MARK: Live events

    private func receive(_ snapshot: AppViewsProjection) {
      guard let bridge, bridge.isReady, activeIdentity() != nil else { return }
      for event in cursor.take(snapshot.events) { handle(event: event) }
      for value in snapshot.sources { deliver(source: value) }
    }

    private func deliver(source value: JSON) {
      guard sources.accept(value, appID: target.appID), let name = value["channel"].string else {
        return
      }
      bridge?.notify("data", .object(["name": .string(name), "payload": value]))
    }

    private func handle(event: AppViewEvent) {
      guard let current = activeIdentity(), event.data.appsIsObject else { return }
      let data = event.data
      let mine =
        event.kind == "view_request" && data["view_id"].string == current.viewID
        && data["generation"].string == current.generation
      if mine {
        switch data["method"].string {
        case "focus":
          onFocusRequest?()
          focusFrame()
          syncPresence()
        case "close":
          onCloseRequest?()
        case "capture":
          if let request = data["request_id"].string { capture(request: request, current) }
        default:
          break
        }
      }
      if event.kind == "source" { deliver(source: data) }
      if event.kind == "state_changed", data["app_id"].string == target.appID,
        data["scope"].appsIsObject, let revision = data["revision"].appsSafeCount,
        revision > max(requestedStateRevision, state.revision)
      {
        let matches =
          target.bindingID.map {
            data["scope"]["type"].string == "binding" && data["scope"]["binding_id"].string == $0
          } ?? (data["scope"]["type"].string == "standalone")
        if matches {
          requestedStateRevision = revision
          lease.replacementNeedsState = false
          refreshScopedState(current)
        }
      }
      if event.kind == "app_event", data["app_id"].string == target.appID,
        data["binding_id"].string == target.bindingID
      {
        bridge?.notify("data", .object(["name": .string("event"), "payload": data]))
      }
    }

    private func focusFrame() {
      guard let webView = frame?.webView else { return }
      #if canImport(AppKit)
        webView.window?.makeFirstResponder(webView)
      #else
        _ = webView.becomeFirstResponder()
      #endif
    }

    private func capture(request: String, _ current: AppViewIdentity) {
      Task { [weak self] in
        guard let self, activeIdentity() == current else { return }
        let fields: [String: JSON]
        do {
          let creds = try credentials(current)
          do {
            guard captureEnabled else {
              throw AppBridgeError(code: "unsupported", message: AppCapturePolicy.unavailable)
            }
            guard let bridge = self.bridge, bridge.isReady else {
              throw AppBridgeError(code: "not_ready", message: "app is not ready")
            }
            let raw = try await bridge.request("capture", .object([:]), timeout: AppCaptureContract.timeout)
            guard activeIdentity() == current else { return }
            guard let capture = AppCaptureResult.parse(raw) else {
              throw AppBridgeError(code: "invalid_capture", message: "invalid app capture")
            }
            fields = AppCapturePolicy.response(request: request, credentials: creds, capture: capture)
          } catch {
            guard activeIdentity() == current else { return }
            let message = (error as? AppBridgeError)?.message ?? "capture failed or is unsupported"
            notice = Notice(text: "Screenshot failed: \(message)", reconnect: false)
            fields = AppCapturePolicy.failure(request: request, credentials: creds, message: message)
          }
          _ = try await service.command(fields, hostChatID: target.chatID)
        } catch {
          if activeIdentity() == current {
            notice = Notice(text: "Screenshot upload failed.", reconnect: false)
          }
        }
      }
    }

    // MARK: Presence

    private func syncPresence() {
      guard let bridge, let current = activeIdentity() else { return }
      let ready = bridge.isReady
      let isFocused = visible && focused
      let key = "\(current.generation)|\(ready)|\(visible)|\(isFocused)"
      guard key != lastPresence else { return }
      lastPresence = key
      let fields: [String: JSON] = [
        "action": .string("view_presence"), "view_id": .string(current.viewID),
        "view_token": .string(current.viewToken), "ready": .bool(ready), "visible": .bool(visible),
        "focused": .bool(isFocused),
      ]
      Task { [weak self] in
        guard let self else { return }
        do {
          _ = try await service.command(fields, hostChatID: target.chatID)
          if activeIdentity() == current, notice?.reconnect == true { notice = nil }
        } catch {
          if activeIdentity() == current {
            lastPresence = ""
            notice = Notice(text: Self.connectionLost, reconnect: true)
          }
        }
      }
    }
  }

  /// Renders one app surface: loading, honest failure with retry, notices and the
  /// isolated WebKit frame. Mounting starts the model; disappearing stops it.
  struct AppSurfaceView: View {
    @StateObject private var model: AppSurfaceModel
    let onRetry: () -> Void
    @Environment(\.colorScheme) private var colorScheme
    @Environment(\.scenePhase) private var scenePhase
    @Environment(\.self) private var environment
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    init(
      target: AppSurfaceTarget, api: APIClient, bus: EventBus, staging: AppContextStaging?,
      onFocus: @escaping () -> Void, onClose: @escaping () -> Void, onRetry: @escaping () -> Void
    ) {
      _model = StateObject(wrappedValue: {
        let model = AppSurfaceModel(target: target, api: api, bus: bus, staging: staging)
        model.onFocusRequest = onFocus
        model.onCloseRequest = onClose
        return model
      }())
      self.onRetry = onRetry
    }

    var body: some View {
      VStack(spacing: 0) {
        if let notice = model.notice {
          noticeBar(notice)
            .transition(reduceMotion ? .opacity : .move(edge: .top).combined(with: .opacity))
        }
        content
          .frame(maxWidth: .infinity, maxHeight: .infinity)
      }
      .animation(reduceMotion ? nil : .easeInOut(duration: 0.2), value: model.notice)
      .onAppear {
        if model.stopped {
          onRetry()
          return
        }
        model.start(
          appearance: AppNativeTheme.appearance(colorScheme),
          tokens: AppNativeTheme.tokens(in: environment))
        model.setVisible(scenePhase == .active)
      }
      .onDisappear {
        model.setVisible(false)
        model.stop()
      }
      .onChange(of: scenePhase) { _, phase in model.setVisible(phase == .active) }
      .onChange(of: colorScheme) { _, scheme in
        model.updateTheme(
          appearance: AppNativeTheme.appearance(scheme),
          tokens: AppNativeTheme.tokens(in: environment))
      }
      .onChange(of: environment.dynamicTypeSize) { _, _ in
        model.updateTheme(
          appearance: AppNativeTheme.appearance(colorScheme),
          tokens: AppNativeTheme.tokens(in: environment))
      }
    }

    @ViewBuilder private var content: some View {
      switch model.phase {
      case .failed(let message):
        VStack(spacing: 10) {
          Image(systemName: "exclamationmark.triangle")
            .font(.title2)
            .foregroundStyle(.orange)
            .accessibilityHidden(true)
          Text(message)
            .multilineTextAlignment(.center)
            .textSelection(.enabled)
          Button("Retry", action: onRetry)
            .keyboardShortcut("r", modifiers: .command)
        }
        .padding()
        .accessibilityElement(children: .contain)
      case .loading:
        ProgressView("Loading app…")
          .accessibilityLabel("Loading app")
      case .ready:
        if let frame = model.frame {
          AppWebViewHost(frame: frame)
            .accessibilityLabel(model.target.name)
        } else {
          ProgressView("Loading app…")
        }
      }
    }

    private func noticeBar(_ notice: AppSurfaceModel.Notice) -> some View {
      HStack(spacing: 8) {
        Image(systemName: notice.reconnect ? "wifi.exclamationmark" : "info.circle")
          .foregroundStyle(notice.reconnect ? .orange : .secondary)
          .accessibilityHidden(true)
        Text(notice.text)
          .font(.footnote)
          .frame(maxWidth: .infinity, alignment: .leading)
          .fixedSize(horizontal: false, vertical: true)
        if notice.reconnect {
          Button("Reconnect", action: onRetry).actionTarget()
        }
        Button {
          model.notice = nil
        } label: {
          Image(systemName: "xmark").actionTarget()
        }
        .buttonStyle(.borderless)
        .accessibilityLabel("Dismiss")
      }
      .padding(.horizontal, 10)
      .padding(.vertical, 6)
      .background(.bar)
      .accessibilityElement(children: .contain)
    }
  }
#endif
