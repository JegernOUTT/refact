import SwiftUI

@MainActor final class Connection: ObservableObject {
  @Published private(set) var daemon: APIClient?
  @Published private(set) var ownerLogin = false
  @Published private(set) var offersAccount = false

  func switchLogin() {
    guard offersAccount, !connecting, pending != nil else { return }
    notice = nil
    ownerLogin.toggle()
  }
  private var pendingName: String?
  private var verifying: APIClient?
  private let history: ConnectHistory

  init(history: ConnectHistory = ConnectHistory()) { self.history = history }
  @Published var workspace: WorkspaceModel?
  @Published var pending: APIClient?
  @Published var connecting = false
  @Published var notice: String?
  private var initialID: String?
  private var verification: Task<Void, Never>?
  private var generation = 0
  enum Access: Equatable { case verified, checking, unavailable(String) }
  @Published private(set) var access: Access = .verified
  private var recheck: Task<Void, Never>?

  func disconnect() {
    generation += 1
    recheck?.cancel()
    recheck = nil
    workspace?.api.holdRequests(true)
    workspace?.alerts.clear()
    access = .verified
    verification?.cancel()
    verification = nil
    verifying?.close()
    verifying = nil
    daemon?.close()
    daemon = nil
    pendingName = nil
    ownerLogin = false
    offersAccount = false
    workspace?.staging.clearAll()
    workspace?.bus.stop()
    workspace?.api.close()
    pending?.close()
    initialID = nil
    connecting = false
    workspace = nil
    pending = nil
    notice = nil
  }
  func connect(url: URL, token: String?, chat: String?) {
    disconnect()
    initialID = chat
    verify(APIClient(baseURL: url, token: token))
  }
  func choose(_ api: APIClient, name: String) {
    guard let daemon, daemon.session === api.session, !api.projectID.isEmpty else { return }
    pendingName = name
    verify(api)
  }

  func verify(_ api: APIClient, credentials: (String, String)? = nil) {
    guard !connecting else { return }
    verifying = api
    generation += 1
    let stamp = generation
    notice = nil
    connecting = true
    verification = Task { [self] in
      defer {
        if stamp == generation {
          connecting = false
          verification = nil
          verifying = nil
        }
      }
      do {
        try Task.checkCancellation()
        let client: APIClient
        if let (name, pass) = credentials {
          if ownerLogin {
            client = try await api.ownerSignIn(username: name, password: pass)
          } else {
            client = try await api.signIn(username: name, password: pass)
          }
        } else {
          client = try await api.verified()
        }
        try Task.checkCancellation()
        let dashboard = try await client.isDaemonRoot()
        guard stamp == generation, !Task.isCancelled else { return }
        if let daemon, client.account["caller"] != daemon.account["caller"] || client.account["mode"] != daemon.account["mode"] {
          throw ClientIssue.identity
        }
        pending = nil
        ownerLogin = false
        history.remember(client.baseURL, name: pendingName)
        if dashboard {
          daemon = client
          return
        }
        daemon = nil
        let bus = EventBus(api: client)
        bus.onAccessLost = { [weak self, weak bus] _ in
          guard let self, self.workspace?.bus === bus else { return }
          self.disconnect()
          self.notice = "Session ended. Reconnect to verify your account."
        }
        workspace = WorkspaceModel(api: client, bus: bus, initial: initialID)
      } catch let issue as ClientIssue where issue == .login || issue == .ownerLogin {
        guard stamp == generation, !Task.isCancelled else { return }
        if daemon != nil {
          disconnect()
          notice = "Your session changed. Reconnect to choose a project."
          return
        }
        if credentials == nil {
          offersAccount = issue == .login
          ownerLogin = issue == .ownerLogin
        }
        pending = api
        if credentials != nil { notice = "Sign-in failed. Check your username and password." }
      } catch {
        guard stamp == generation, !Task.isCancelled else { return }
        notice = (error as? HTTPFailure)?.status == 403 ? ClientIssue.denied.localizedDescription : error.localizedDescription
        if pending == nil && daemon == nil { api.close() }
      }
    }
  }
  @discardableResult func resume() -> Task<Void, Never>? {
    guard let model = workspace else { return nil }
    generation += 1
    let stamp = generation
    recheck?.cancel()
    model.api.holdRequests(true)
    model.bus.holdForVerification()
    access = .checking
    let task = Task { [weak self] in
      do {
        try Task.checkCancellation()
        let fresh = try await model.api.verified()
        guard let self, self.workspace === model, self.generation == stamp else { return }
        guard fresh.account["mode"] == model.api.account["mode"],
          fresh.account["caller"] == model.api.account["caller"],
          fresh.account["projectId"] == model.api.account["projectId"],
          fresh.workspaceCaller == model.api.workspaceCaller else { throw ClientIssue.identity }
        model.api.holdRequests(false)
        model.bus.verifiedAccess()
        self.access = .verified
        self.recheck = nil
      } catch {
        guard let self, self.workspace === model, self.generation == stamp else { return }
        self.recheck = nil
        let status = (error as? HTTPFailure)?.status
        if status == 401 || status == 403 || (error as? ClientIssue).map({
          [.identity, .login, .ownerLogin, .denied].contains($0)
        }) == true {
          self.disconnect()
          self.notice = "Account or project access changed. Reconnect to continue."
        } else {
          self.access = .unavailable(error.localizedDescription)
        }
      }
    }
    recheck = task
    return task
  }
}

private struct ServerLogin: View {
  let api: APIClient
  let owner: Bool
  let offersAccount: Bool
  let switchLogin: () -> Void
  let notice: String?
  let submit: (String, String) -> Void
  let cancel: () -> Void
  @State private var username = ""
  @State private var password = ""
  @FocusState private var passwordFocused: Bool

  var body: some View {
    NavigationStack {
      Form {
        Section {
          Label(ConnectAddress.displayHost(api.baseURL), systemImage: "server.rack")
          if ConnectAddress.requiresHTTPConfirmation(api.baseURL) {
            Label("HTTP sends your password without encryption.", systemImage: "lock.open")
              .foregroundStyle(.orange)
          }
        }
        Section(owner ? "Server owner" : "Refact account") {
          TextField("Username", text: $username).textContentType(.username)
            .autocorrectionDisabled()
            #if os(iOS)
              .textInputAutocapitalization(.never)
            #endif
            .submitLabel(.next).onSubmit { passwordFocused = true }
          SecureField("Password", text: $password).textContentType(.password)
            .focused($passwordFocused).submitLabel(.go).onSubmit(signIn)
          if let notice { Text(notice).foregroundStyle(.red) }
        }
        Button("Sign in", action: signIn).disabled(username.isEmpty || password.isEmpty)
        if offersAccount {
          Button(owner ? "Use a Refact account" : "Sign in as server owner") {
            password = ""
            username = owner ? "" : "refact"
            switchLogin()
          }
        }
      }
      .formStyle(.grouped).navigationTitle("Sign in")
      .toolbar { ToolbarItem(placement: .cancellationAction) { Button("Cancel", action: cancel) } }
      .onAppear { if owner && username.isEmpty { username = "refact" } }
    }
    #if os(macOS)
      .frame(minWidth: 400, minHeight: 380)
    #endif
  }

  private func signIn() {
    guard !username.isEmpty, !password.isEmpty else { return }
    submit(username, password)
    password = ""
  }
}

public struct RefactRoot: View {
  @StateObject private var connection = Connection()
  @Environment(\.scenePhase) private var phase
  @State private var launched = false
  @State private var confirmDisconnect = false
  public init() {}
  public var body: some View {
    Group {
      if let model = connection.workspace {
        if case .unavailable(let reason) = connection.access {
          ScrollView {
            VStack(spacing: 12) {
              Text("Can't verify access").font(.headline)
              Text(reason).font(.callout)
              Text("Your local work is still here. Retry to continue.").foregroundStyle(.secondary)
              Button("Retry") { connection.resume() }.buttonStyle(.borderedProminent)
              Button("Disconnect", role: .destructive) { confirmDisconnect = true }
            }.multilineTextAlignment(.center).padding()
          }
          .alert("Disconnect and clear local drafts?", isPresented: $confirmDisconnect) {
            Button("Disconnect", role: .destructive, action: connection.disconnect)
            Button("Cancel", role: .cancel) {}
          }
        } else {
          Workspace(model: model, bus: model.bus, disconnect: connection.disconnect)
            .environment(\.appContextStaging, model.staging)
            .id(ObjectIdentifier(model))
            .disabled(connection.access != .verified)
            .accessibilityHidden(connection.access != .verified)
            .overlay {
              if connection.access == .checking {
                ProgressView("Checking access…").frame(maxWidth: .infinity, maxHeight: .infinity).background()
              }
            }
        }
      } else if connection.connecting {
        VStack {
          ProgressView("Connecting…")
          Button("Cancel", action: connection.disconnect)
        }
      } else if let api = connection.pending {
        ServerLogin(api: api, owner: connection.ownerLogin,
          offersAccount: connection.offersAccount, switchLogin: connection.switchLogin, notice: connection.notice,
          submit: { connection.verify(api, credentials: ($0, $1)) }, cancel: connection.disconnect)
      } else if let api = connection.daemon {
        DaemonProjectsView(api: api, open: connection.choose, cancel: connection.disconnect)
          .alert("Project unavailable", isPresented: Binding(
            get: { connection.notice != nil }, set: { if !$0 { connection.notice = nil } }
          )) { Button("OK") { connection.notice = nil } } message: { Text(connection.notice ?? "") }
      } else {
        ServerPicker(onConnect: connection.connect)
          .alert(
            "Connection",
            isPresented: Binding(
              get: { connection.notice != nil }, set: { if !$0 { connection.notice = nil } })
          ) {
            Button("OK") { connection.notice = nil }
          } message: {
            Text(connection.notice ?? "")
          }
      }
    }
    .onReceive(NotificationCenter.default.publisher(for: AlertDelegate.opened)) { notice in
      if let id = notice.object as? String { connection.workspace?.alerts.requestOpen(id) }
    }
    .onAppear { AlertPreferences.shared.start() }
    .onChange(of: phase) { _, new in
      #if os(iOS)
        if new != .active { PhonePreviewRenderer.shared.stop() }
      #endif
      if new == .active {
        AlertPreferences.shared.start()
        connection.resume()
      }
    }
    .onDisappear { connection.disconnect() }
    #if DEBUG
      .onAppear {
        guard !launched else { return }
        launched = true
        let args = ProcessInfo.processInfo.arguments
        guard let index = args.firstIndex(of: "-RefactProject"), args.indices.contains(index + 1),
          let url = try? APIClient.validatedURL(args[index + 1]), url.host == "127.0.0.1"
        else { return }
        let chat = args.firstIndex(of: "-RefactChat").flatMap {
          args.indices.contains($0 + 1) ? args[$0 + 1] : nil
        }
        connection.connect(url: url, token: nil, chat: chat)
      }
    #endif
  }
}
