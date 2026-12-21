import SwiftUI

/// The last validated base URL the picker handed to the host, kept in memory only so it can be
/// prefilled if the picker is rebuilt after a failed verification. Never raw text, chat ids or
/// tokens.
@MainActor private enum ConnectDraft {
  static var address = ""
}

/// Chooses a Refact server or project and reports it through `onConnect(baseURL, token, chatID)`:
/// a validated project root (or standalone-engine root), the bearer typed into the secure field,
/// and the chat id from a pasted chat link. Editing the address clears the token. Nearby Bonjour
/// services only ever fill the address field.
struct ServerPicker: View {
  let onConnect: @MainActor (URL, String?, String?) -> Void

  init(onConnect: @escaping @MainActor (URL, String?, String?) -> Void) {
    self.onConnect = onConnect
  }

  @State private var fields = ServerFields(address: ConnectDraft.address)
  @State private var issue: String?
  @State private var pendingHTTP: ConnectRequest?
  @State private var note: String?
  @State private var recents: [SavedServer] = []
  @FocusState private var focus: ServerEntry.Field?
  @Environment(\.accessibilityReduceMotion) private var reduceMotion
  #if !os(watchOS)
    @StateObject private var nearby = NearbyBrowser()
    @AppStorage(NearbyBrowser.enabledKey) private var nearbyEnabled = false
    @State private var resolving: NearbyServer.ID?
  #endif
  private let history = ConnectHistory()
  #if os(iOS) || os(watchOS)
    private let companion = CompanionSync.shared
  #endif

  var body: some View {
    NavigationStack {
      Form {
        ServerEntry(fields: fields, focus: $focus, issue: $issue, note: $note, connect: connect)
        recentSection
        #if os(iOS) || os(watchOS)
          companionSection
        #endif
        #if !os(watchOS)
          nearbySection
        #endif
      }
      .formStyle(.grouped)
      .navigationTitle("Connect to Refact")
      .animation(reduceMotion ? nil : .snappy, value: issue)
      .animation(reduceMotion ? nil : .snappy, value: note)
    }
    .onAppear {
      recents = history.load()
      #if !os(watchOS)
        if nearbyEnabled { nearby.start() }
      #endif
    }
    #if !os(watchOS)
      .onDisappear { nearby.stop() }
      .onChange(of: nearbyEnabled) { _, on in on ? nearby.start() : nearby.stop() }
    #endif
    .alert("Use unencrypted HTTP?", isPresented: Binding(
      get: { pendingHTTP != nil }, set: { if !$0 { pendingHTTP = nil } }
    ), presenting: pendingHTTP) { request in
      Button("Cancel", role: .cancel) { pendingHTTP = nil }
      Button("Connect over HTTP", role: .destructive) {
        guard (try? ConnectAddress.parse(fields.address)) == request else { return }
        start(request)
      }
    } message: { request in
      Text("Anyone on the network could read or change traffic to \(ConnectAddress.displayHost(request.baseURL)), including tokens, passwords, and chats. Only continue on a trusted network.")
    }
  }

  // MARK: Sections

  #if os(iOS)
    @ViewBuilder private var companionSection: some View {
      if UIDevice.current.userInterfaceIdiom == .phone {
        Section {
          Toggle("Share recent addresses", isOn: Binding(
            get: { companion.sharesAddresses }, set: companion.setSharesAddresses))
            .accessibilityIdentifier("watch.shareAddresses")
          if companion.syncFailed {
            Label("Couldn’t update Apple Watch.", systemImage: "exclamationmark.triangle")
            Button("Try Again", action: companion.start)
          } else if companion.sharesAddresses && !companion.isAvailable {
            Text("Waiting for Refact on a paired Apple Watch.").foregroundStyle(.secondary)
          }
        } header: {
          Text("Apple Watch")
        } footer: {
          Text("Share recent server and project URLs, including project IDs, with your paired watch. No names, tokens or chat links. Turning this off clears suggestions on the next sync, not addresses you’ve used on the watch.")
        }
      }
    }
  #elseif os(watchOS)
    @ViewBuilder private var companionSection: some View {
      if !companion.suggestions.isEmpty {
        Section {
          ForEach(companion.suggestions) { server in
            Button {
              issue = nil
              pendingHTTP = nil
              fields.fillSuggestion(server)
              focus = nil
              note = "Address filled. Press Connect to continue."
            } label: {
              ConnectRow(title: server.title, subtitle: server.subtitle, icon: "iphone")
            }
            .accessibilityHint("Fills the address and clears the token. Press Connect to continue.")
          }
        } header: {
          Text("From iPhone")
        } footer: {
          Text("Tap to fill the address, then press Connect.")
        }
      }
    }
  #endif

  @ViewBuilder private var recentSection: some View {
    if !recents.isEmpty {
      Section("Recent") {
        ForEach(recents) { server in
          Button {
            fields.address = server.url.absoluteString
            fields.token = ""
            connect()
          } label: {
            ConnectRow(
              title: server.title, subtitle: server.subtitle,
              icon: server.isProject ? "folder" : "server.rack")
          }
          .buttonStyle(.plain)
          .accessibilityHint("Connects to this address.")
          .swipeActions { removeButton(server) }
          #if !os(watchOS)
            .contextMenu { removeButton(server) }
          #endif
          .accessibilityAction(named: "Remove") { recents = history.forget(server.url) }
        }
      }
    }
  }

  private func removeButton(_ server: SavedServer) -> some View {
    Button(role: .destructive) {
      recents = history.forget(server.url)
    } label: {
      Label("Remove", systemImage: "trash")
    }
  }

  #if !os(watchOS)
    private var nearbySection: some View {
      Section {
        Toggle("Find servers on this network", isOn: $nearbyEnabled)
        if nearbyEnabled {
          if case .failed(let message) = nearby.status {
            Label(message, systemImage: "wifi.exclamationmark")
              .foregroundStyle(.secondary)
              .font(.callout)
            Button("Search Again", action: nearby.restart)
          } else if nearby.servers.isEmpty {
            HStack(spacing: 8) {
              ProgressView().controlSize(.small)
              Text("Searching…").foregroundStyle(.secondary)
            }
            .accessibilityElement(children: .combine)
          }
          ForEach(nearby.servers) { server in
            Button {
              choose(server)
            } label: {
              ConnectRow(
                title: server.name, subtitle: server.detail, icon: "dot.radiowaves.left.and.right",
                busy: resolving == server.id)
            }
            .buttonStyle(.plain)
            .disabled(resolving != nil)
            .accessibilityHint("Fills in this server’s address. Nothing is sent until you connect.")
          }
        }
      } header: {
        Text("Nearby")
      } footer: {
        Text(
          "Nearby servers are unverified. Choosing one fills in its address and clears the token; nothing is sent until you press Connect."
        )
      }
    }

    private func choose(_ server: NearbyServer) {
      issue = nil
      note = nil
      resolving = server.id
      Task { @MainActor in
        defer { resolving = nil }
        do {
          let resolved = try await NearbyBrowser.address(of: server)
          fields.address = resolved.text
          fields.token = ""
          note =
            resolved.sameDevice
            ? "“\(server.name)” runs on this device. Press Connect to open it."
            : "“\(server.name)” is on another device. If it doesn’t use HTTPS, change the address to start with http:// before connecting."
          focus = .address
        } catch is CancellationError {
        } catch {
          issue = error.localizedDescription
        }
      }
    }
  #endif

  // MARK: Actions

  private func connect() {
    issue = nil
    note = nil
    do {
      let request = try ConnectAddress.parse(fields.address)
      let typed = fields.token.trimmingCharacters(in: .whitespacesAndNewlines)
      if !typed.isEmpty, !ConnectAddress.isToken(typed) {
        issue = "The access token can’t contain spaces or line breaks."
        focus = .token
        return
      }
      focus = nil
      if ConnectAddress.requiresHTTPConfirmation(request.baseURL) {
        pendingHTTP = request
      } else {
        start(request)
      }
    } catch {
      issue = error.localizedDescription
      focus = .address
    }
  }

  private func start(_ request: ConnectRequest) {
    let typed = fields.token.trimmingCharacters(in: .whitespacesAndNewlines)
    guard typed.isEmpty || ConnectAddress.isToken(typed) else { return }
    let bearer = typed.isEmpty ? nil : typed
    ConnectDraft.address = request.baseURL.absoluteString
    fields.token = ""
    onConnect(request.baseURL, bearer, request.chatID)
  }
}

private struct ServerEntry: View {
  enum Field: Hashable {
    case address
    case token
  }

  @Bindable var fields: ServerFields
  var focus: FocusState<Field?>.Binding
  @Binding var issue: String?
  @Binding var note: String?
  let connect: () -> Void

  #if os(watchOS)
    private let addressPrompt = "Server URL"
    private let tokenPrompt = "Optional token"
  #else
    private let addressPrompt = "https://refact.example.com"
    private let tokenPrompt = "Access token (optional)"
  #endif

  var body: some View {
    Section {
      addressField
      SecureField("Access token", text: $fields.token, prompt: Text(tokenPrompt))
        .focused(focus, equals: .token)
        .autocorrectionDisabled()
        #if os(iOS)
          .textInputAutocapitalization(.never)
          .keyboardType(.asciiCapable)
        #endif
        .submitLabel(.go)
        .onSubmit(connect)
        .accessibilityHint("Sent only to the address above, never saved.")
      if let issue {
        Label(issue, systemImage: "exclamationmark.triangle.fill")
          .foregroundStyle(.red)
          .font(.callout)
          .accessibilityLabel("Error: \(issue)")
      }
      if let note {
        Label(note, systemImage: "info.circle")
          .foregroundStyle(.secondary)
          .font(.callout)
      }
      ConnectButton(fields: fields, connect: connect)
    } header: {
      Text("Server")
    } footer: {
      Text(
        "Enter an engine or daemon URL, or paste a project or chat link. Use http:// for unencrypted servers. Sign in when prompted."
      )
    }
  }

  private var addressField: some View {
    HStack {
      TextField("Address", text: $fields.address, prompt: Text(addressPrompt))
        .focused(focus, equals: .address)
        .autocorrectionDisabled()
        #if os(iOS)
          .textInputAutocapitalization(.never)
          .keyboardType(.asciiCapable)
          .textContentType(.URL)
        #endif
        .submitLabel(.go)
        .onSubmit(connect)
        .accessibilityHint("Server address, project link or chat link.")
      #if !os(watchOS)
        PasteButton(payloadType: String.self) { strings in
          guard let text = strings.first else { return }
          Task { @MainActor in
            fields.address = text.trimmingCharacters(in: .whitespacesAndNewlines)
            issue = nil
            note = nil
          }
        }
        .labelStyle(.iconOnly)
        .buttonBorderShape(.capsule)
      #endif
    }
  }
}

@Observable final class ServerFields {
  var address: String {
    didSet {
      guard oldValue != address else { return }
      if !token.isEmpty { token = "" }
      let enabled = Self.usable(address)
      if enabled != canConnect { canConnect = enabled }
    }
  }
  var token = ""
  private(set) var canConnect: Bool

  init(address: String) {
    self.address = address
    canConnect = Self.usable(address)
  }

  func fillSuggestion(_ server: SavedServer) {
    token = ""
    address = server.url.absoluteString
  }

  private static func usable(_ address: String) -> Bool {
    address.contains { !$0.isWhitespace }
  }
}

private struct ConnectButton: View {
  let fields: ServerFields
  let connect: () -> Void

  @ViewBuilder var body: some View {
    let empty = !fields.canConnect
    #if os(macOS)
      HStack {
        Spacer()
        Button("Connect", action: connect)
          .buttonStyle(.borderedProminent)
          .keyboardShortcut(.defaultAction)
          .disabled(empty)
      }
    #else
      Button(action: connect) {
        Text("Connect").bold().frame(maxWidth: .infinity)
      }
      .disabled(empty)
    #endif
  }
}

// MARK: - Daemon projects

struct DaemonProjectsView: View {
  let api: APIClient
  let open: (APIClient, String) -> Void
  let cancel: () -> Void
  @StateObject private var model: DaemonProjectsModel
  @State private var filter = ""
  @State private var issue: String?

  init(api: APIClient, open: @escaping (APIClient, String) -> Void, cancel: @escaping () -> Void) {
    self.api = api
    self.open = open
    self.cancel = cancel
    _model = StateObject(wrappedValue: DaemonProjectsModel(api: api))
  }

  var body: some View {
    NavigationStack {
      Form {
        if ConnectAddress.requiresHTTPConfirmation(api.baseURL) {
          Label("Unencrypted HTTP", systemImage: "lock.open").foregroundStyle(.orange)
        }
        if api.isMember {
          Section {
            Text("Enter the project ID from your project link, or go back and paste the full link.")
            TextField("Project ID", text: $filter).autocorrectionDisabled()
              #if os(iOS)
                .textInputAutocapitalization(.never)
              #endif
            Button("Open project") { choose(filter.trimmingCharacters(in: .whitespacesAndNewlines), name: "") }
              .disabled(filter.isEmpty)
            if let issue { Text(issue).foregroundStyle(.red) }
          }
        } else {
          content
        }
      }
      .formStyle(.grouped)
      .navigationTitle(ConnectAddress.displayHost(api.baseURL))
      .toolbar { ToolbarItem(placement: .cancellationAction) { Button("Cancel", action: cancel) } }
      .task(id: model.attempt) { if !api.isMember { await model.run() } }
    }
  }

  @ViewBuilder private var content: some View {
    switch model.phase {
    case .loading:
      Section {
        HStack(spacing: 8) {
          ProgressView().controlSize(.small)
          Text(model.reconnecting ? "Can’t reach this daemon yet. Retrying…" : "Loading projects…")
            .foregroundStyle(.secondary)
        }
        .accessibilityElement(children: .combine)
      } footer: {
        if model.reconnecting {
          Text("Check the address and that the daemon is running and reachable from this device.")
        }
      }
    case .notDaemon:
      problem("The project list is no longer available at this address.", icon: "server.rack")
    case .ready:
      projectList
    case .unavailable(let message):
      problem(message, icon: "exclamationmark.triangle")
    case .failed(let message):
      problem(message, icon: "wifi.exclamationmark")
    case .denied(let code, let message):
      denied(code: code, message: message)
    }
  }

  @ViewBuilder private var projectList: some View {
    if model.projects.isEmpty {
      Section {
        ContentUnavailableView(
          "No Projects Yet", systemImage: "folder",
          description: Text("On the daemon’s computer, run “refact projects open .” in a project folder."))
      }
    } else {
      let shown = filtered
      Section {
        if model.projects.count > 8 {
          TextField("Filter", text: $filter, prompt: Text("Filter projects"))
            .autocorrectionDisabled()
            #if os(iOS)
              .textInputAutocapitalization(.never)
            #endif
        }
        ForEach(shown) { project in
          Button {
            choose(project.id, name: project.title)
          } label: {
            ProjectRow(project: project)
          }
          .buttonStyle(.plain)
          .accessibilityHint("Opens this project.")
        }
        if shown.isEmpty {
          Text("No projects match “\(filter)”.").foregroundStyle(.secondary)
        }
        if let issue {
          Label(issue, systemImage: "exclamationmark.triangle.fill").foregroundStyle(.red)
        }
      } header: {
        HStack {
          Text("Projects")
          if model.stale || model.reconnecting {
            Spacer()
            ProgressView().controlSize(.mini)
            Text(model.reconnecting ? "Reconnecting" : "Updating")
          }
        }
      }
    }
  }

  private var filtered: [DaemonProject] {
    let needle = filter.trimmingCharacters(in: .whitespaces)
    guard !needle.isEmpty else { return model.projects }
    return model.projects.filter {
      $0.title.localizedCaseInsensitiveContains(needle)
        || $0.root.localizedCaseInsensitiveContains(needle)
    }
  }

  private func problem(_ message: String, icon: String) -> some View {
    Section {
      Label(message, systemImage: icon).foregroundStyle(.secondary)
      Button("Try Again") { model.retry() }
    }
  }

  @ViewBuilder private func denied(code: String, message: String) -> some View {
    switch code {
    case "unauthorized":
      problem("Reconnect and check your access token or account.", icon: "lock")
    case "forbidden":
      problem(
        "Your account can’t list this daemon’s projects. Go back and paste a project link instead.",
        icon: "lock")
    default:
      problem(
        message.isEmpty ? "Access to this daemon was revoked." : message, icon: "lock.slash")
    }
  }

  private func choose(_ id: String, name: String) {
    do {
      issue = nil
      open(try api.project(id), name)
    } catch {
      issue = error.localizedDescription
    }
  }
}

// MARK: - Rows

private struct ConnectRow: View {
  let title: String
  let subtitle: String
  let icon: String
  var busy = false

  var body: some View {
    HStack(spacing: 10) {
      Image(systemName: icon)
        .foregroundStyle(.tint)
        .frame(width: 22)
        .accessibilityHidden(true)
      VStack(alignment: .leading, spacing: 2) {
        Text(title).lineLimit(1)
        Text(subtitle)
          .font(.caption)
          .foregroundStyle(.secondary)
          .lineLimit(1)
          .truncationMode(.middle)
      }
      Spacer(minLength: 0)
      if busy {
        ProgressView().controlSize(.small)
      }
    }
    .contentShape(Rectangle())
    .accessibilityElement(children: .combine)
  }
}

private struct ProjectRow: View {
  let project: DaemonProject

  var body: some View {
    HStack(alignment: .firstTextBaseline, spacing: 10) {
      Image(systemName: "folder")
        .foregroundStyle(.tint)
        .frame(width: 22)
        .accessibilityHidden(true)
      VStack(alignment: .leading, spacing: 2) {
        HStack(spacing: 4) {
          Text(project.title).font(.headline).lineLimit(1)
          if project.pinned {
            Image(systemName: "pin.fill")
              .font(.caption2)
              .foregroundStyle(.secondary)
              .accessibilityLabel("Pinned")
          }
        }
        if !project.root.isEmpty {
          Text(project.root)
            .font(.caption.monospaced())
            .foregroundStyle(.secondary)
            .lineLimit(1)
            .truncationMode(.middle)
        }
        if project.busy {
          Label("Another Refact engine is using this folder", systemImage: "lock")
            .font(.caption)
            .foregroundStyle(.orange)
        } else if project.suspended {
          Label("Automations paused", systemImage: "pause.circle")
            .font(.caption)
            .foregroundStyle(.secondary)
        }
      }
      Spacer(minLength: 0)
      if let date = project.lastActive {
        Text(date, format: .relative(presentation: .named))
          .font(.caption)
          .foregroundStyle(.secondary)
          .lineLimit(1)
      }
    }
    .contentShape(Rectangle())
    .accessibilityElement(children: .combine)
  }
}
