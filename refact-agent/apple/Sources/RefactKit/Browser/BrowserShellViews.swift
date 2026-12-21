#if !os(watchOS)
  import SwiftUI
  import UniformTypeIdentifiers

  extension BrowserSession {
    /// The runtime and tab the shell's prompts, find and agent state are scoped to.
    var shellFence: BrowserFence? {
      guard let runtime = status?.runtimeID, let tab = selectedTabID else { return nil }
      return BrowserFence(runtimeID: runtime, tabID: tab)
    }
  }

  /// Shell controls under the toolbar: channel health, the agent on this tab, follow, find and downloads.
  private enum ShellMetrics {
    #if os(iOS)
      static let target = NativeLayout.target
      static let stripInset: CGFloat = 0
    #else
      static let target: CGFloat = 22
      static let stripInset: CGFloat = 3
    #endif
  }

  struct BrowserShellStrip: View {
    @ObservedObject var shell: BrowserShellController
    let fence: BrowserFence?
    @Binding var finding: Bool
    @State private var showDownloads = false

    var body: some View {
      HStack(spacing: 8) {
        healthLabel
        if let activity = shell.activity(fence) {
          Label(agentText(activity), systemImage: "sparkles")
            .font(.caption)
            .lineLimit(1)
            .foregroundStyle(.secondary)
            .labelStyle(.titleAndIcon)
            .accessibilityLabel("Agent activity: \(agentText(activity))")
        }
        Spacer(minLength: 4)
        Toggle(isOn: Binding(get: { shell.follower.enabled }, set: { shell.setFollow($0) })) {
          Label("Follow Agent", systemImage: "scope")
        }
        .toggleStyle(.button)
        .controlSize(.small)
        .help("Show the tab the agent is working on")
        Button {
          finding.toggle()
        } label: {
          Label("Find in Page", systemImage: "magnifyingglass")
            .frame(minWidth: ShellMetrics.target, minHeight: ShellMetrics.target)
            .contentShape(Rectangle())
        }
        .controlSize(.small)
        .disabled(fence == nil || shell.tab(fence) == nil)
        Button {
          showDownloads = true
        } label: {
          Label(downloadsTitle, systemImage: "arrow.down.circle")
            .frame(minWidth: ShellMetrics.target, minHeight: ShellMetrics.target)
            .contentShape(Rectangle())
        }
        .controlSize(.small)
        .popover(isPresented: $showDownloads) {
          BrowserDownloadsList(shell: shell, runtimeID: fence?.runtimeID)
            .frame(minWidth: 300, minHeight: 160)
            #if os(iOS)
              .presentationDetents([.medium, .large])
              .presentationDragIndicator(.visible)
            #endif
        }
      }
      .labelStyle(.iconOnly)
      .padding(.horizontal, 8)
      .padding(.vertical, ShellMetrics.stripInset)
    }

    private var downloadsTitle: String {
      let active = shell.downloads(fence?.runtimeID).filter { $0.state == .inProgress }.count
      return active > 0 ? "Downloads (\(active) active)" : "Downloads"
    }

    private func agentText(_ activity: ShellAgentActivity) -> String {
      guard let step = activity.step else { return "Agent is using this tab" }
      return step.summary.isEmpty ? step.action : step.summary
    }

    @ViewBuilder private var healthLabel: some View {
      switch shell.health {
      case .live: EmptyView()
      case .connecting, .resyncing:
        HStack(spacing: 4) {
          ProgressView().controlSize(.mini)
          Text(shell.health == .resyncing ? "Resyncing…" : "Connecting…").font(.caption).foregroundStyle(.secondary)
        }
        .labelStyle(.titleAndIcon)
      case .down:
        if let error = shell.channelError {
          HStack(spacing: 4) {
            Label(error, systemImage: "exclamationmark.triangle").font(.caption).lineLimit(1)
              .labelStyle(.titleAndIcon)
            if shell.halted { Button("Retry") { shell.retry() }.controlSize(.mini) }
          }
          .foregroundStyle(.orange)
        }
      }
    }
  }

  /// The page prompt of the selected tab: a JavaScript dialog, an HTTP sign-in or a file chooser.
  struct BrowserShellPrompt: View {
    @ObservedObject var shell: BrowserShellController
    let fence: BrowserFence

    var body: some View {
      Group {
        if let dialog = shell.dialog(fence) {
          BrowserDialogCard(shell: shell, fence: fence, dialog: dialog).id("dialog:" + dialog.id)
        } else if let auth = shell.auth(fence) {
          BrowserAuthCard(shell: shell, fence: fence, challenge: auth).id("auth:" + auth.id)
        } else if let chooser = shell.chooser(fence) {
          BrowserChooserCard(shell: shell, fence: fence, chooser: chooser).id("chooser:" + chooser.id)
        }
      }
      .frame(maxWidth: 420)
    }
  }

  private struct PromptCard<Content: View>: View {
    let title: String
    let origin: String
    @ViewBuilder var content: Content

    var body: some View {
      VStack(alignment: .leading, spacing: 10) {
        Text(title).font(.headline)
        if !origin.isEmpty {
          Text(origin).font(.caption).foregroundStyle(.secondary).lineLimit(1).truncationMode(.middle)
        }
        content
      }
      .padding(16)
      .background(.regularMaterial, in: RoundedRectangle(cornerRadius: 12))
      .shadow(radius: 8)
      .padding()
    }
  }

  private struct BrowserDialogCard: View {
    @ObservedObject var shell: BrowserShellController
    let fence: BrowserFence
    let dialog: ShellDialog
    @State private var text = ""
    @State private var suppress = false

    private var busy: Bool { shell.pending.contains("dialog:" + dialog.id) }

    var body: some View {
      PromptCard(title: title, origin: dialog.frameOrigin) {
        if !dialog.message.isEmpty {
          ScrollView { Text(dialog.message).frame(maxWidth: .infinity, alignment: .leading).textSelection(.enabled) }
            .frame(maxHeight: 160)
        }
        if dialog.duringAgent {
          Label("Opened while the agent was using this tab", systemImage: "sparkles").font(.caption)
            .foregroundStyle(.secondary)
        }
        if dialog.kind == .prompt {
          TextField("Response", text: $text).textFieldStyle(.roundedBorder).onSubmit { if !busy { reply(true) } }
        }
        if dialog.kind != .beforeunload {
          Toggle("Prevent this page from creating more dialogs", isOn: $suppress).font(.caption)
        }
        HStack {
          Spacer()
          if dialog.kind != .alert {
            Button(dialog.kind == .beforeunload ? "Stay" : "Cancel", role: .cancel) { reply(false) }
              .keyboardShortcut(.cancelAction)
          }
          Button(dialog.kind == .beforeunload ? "Leave" : "OK") { reply(true) }
            .keyboardShortcut(.defaultAction)
            .buttonStyle(.borderedProminent)
        }
        .buttonStyle(.bordered)
        .disabled(busy)
      }
      .onAppear { text = dialog.defaultPrompt }
    }

    private var title: String {
      switch dialog.kind {
      case .alert: return "The page says"
      case .confirm: return "The page asks you to confirm"
      case .prompt: return "The page asks for input"
      case .beforeunload: return "Leave this page?"
      }
    }

    private func reply(_ accept: Bool) {
      Task { await shell.respond(to: dialog, on: fence, accept: accept, promptText: text, suppress: suppress) }
    }
  }

  private struct BrowserAuthCard: View {
    @ObservedObject var shell: BrowserShellController
    let fence: BrowserFence
    let challenge: ShellAuthChallenge
    @State private var username = ""
    @State private var password = ""
    @FocusState private var passwordFocused: Bool

    private var busy: Bool { shell.pending.contains("auth:" + challenge.id) }

    var body: some View {
      PromptCard(title: challenge.isProxy ? "Proxy sign-in required" : "Sign in", origin: challenge.origin) {
        if !challenge.realm.isEmpty { Text("Realm: \(challenge.realm)").font(.caption) }
        if challenge.retry {
          Label("The previous credentials were rejected", systemImage: "xmark.octagon").font(.caption)
            .foregroundStyle(.orange)
        }
        if challenge.insecure {
          Label("Your credentials will be sent without encryption", systemImage: "lock.open").font(.caption)
            .foregroundStyle(.red)
        }
        TextField("Username", text: $username).textFieldStyle(.roundedBorder).textContentType(.username)
          #if os(iOS)
            .textInputAutocapitalization(.never)
            .submitLabel(.next)
          #endif
          .autocorrectionDisabled()
          .onSubmit { passwordFocused = true }
        SecureField("Password", text: $password).textFieldStyle(.roundedBorder).textContentType(.password)
          .focused($passwordFocused)
          .onSubmit { if !busy && !username.isEmpty { submit() } }
        HStack {
          Spacer()
          Button("Cancel", role: .cancel) {
            password = ""
            Task { await shell.cancelAuth(challenge, on: fence) }
          }
          .keyboardShortcut(.cancelAction)
          Button("Sign In", action: submit).keyboardShortcut(.defaultAction).disabled(username.isEmpty)
            .buttonStyle(.borderedProminent)
        }
        .buttonStyle(.bordered)
        .disabled(busy)
      }
      .onDisappear { password = "" }
    }

    private func submit() {
      let name = username
      let secret = password
      password = ""
      Task { await shell.provideCredentials(for: challenge, on: fence, username: name, password: secret) }
    }
  }

  private struct BrowserChooserCard: View {
    @ObservedObject var shell: BrowserShellController
    let fence: BrowserFence
    let chooser: ShellChooser
    @State private var picking = false

    private var busy: Bool { shell.pending.contains("chooser:" + chooser.id) }

    var body: some View {
      PromptCard(title: chooser.multiple ? "The page asks for files" : "The page asks for a file", origin: chooser.frameOrigin) {
        if !chooser.accept.isEmpty {
          Text("Accepts: \(chooser.accept.joined(separator: ", "))").font(.caption).foregroundStyle(.secondary)
        }
        if chooser.directory {
          Text(BrowserShellUpload.refusal(for: chooser, count: 0) ?? "").font(.caption).foregroundStyle(.orange)
        }
        if let upload = shell.upload, upload.chooserID == chooser.id {
          ProgressView(value: upload.fraction) { Text(upload.committing ? "Finishing…" : "Uploading…").font(.caption) }
        }
        HStack {
          Spacer()
          Button("Cancel", role: .cancel) { Task { await shell.cancelChooser(chooser, on: fence) } }
            .keyboardShortcut(.cancelAction)
          Button(chooser.multiple ? "Choose Files…" : "Choose File…") { picking = true }
            .keyboardShortcut(.defaultAction)
            .disabled(chooser.directory)
            .buttonStyle(.borderedProminent)
        }
        .buttonStyle(.bordered)
        .disabled(busy)
      }
      .fileImporter(
        isPresented: $picking, allowedContentTypes: BrowserShellUpload.contentTypes(accept: chooser.accept),
        allowsMultipleSelection: chooser.multiple
      ) { result in
        switch result {
        case .success(let urls):
          Task { await shell.upload(urls, to: chooser, on: fence) }
        case .failure(let error):
          shell.reportError(error.localizedDescription)
        }
      }
    }
  }

  /// Find in the selected tab's page (`find`), with counts from the reply or `find_updated`.
  struct BrowserFindBar: View {
    @ObservedObject var shell: BrowserShellController
    let fence: BrowserFence
    let close: () -> Void
    @State private var query = ""
    @State private var matchCase = false
    @State private var wholeWord = false
    @FocusState private var focused: Bool

    var body: some View {
      HStack(spacing: 6) {
        TextField("Find in page", text: $query)
          .textFieldStyle(.roundedBorder)
          .focused($focused)
          .onSubmit { run(.next) }
          .onChange(of: query) { _, _ in run(query.isEmpty ? .clear : .find) }
        Text(counts).font(.caption.monospacedDigit()).foregroundStyle(.secondary).lineLimit(1).fixedSize()
        Menu {
          Toggle("Match case", isOn: $matchCase)
          Toggle("Whole word", isOn: $wholeWord)
        } label: {
          findIcon(matchCase || wholeWord ? "ellipsis.circle.fill" : "ellipsis.circle")
        }
        .accessibilityLabel("Find options")
        .menuIndicator(.hidden)
        .menuStyle(.button)
        .buttonStyle(.borderless)
        .onChange(of: matchCase) { _, _ in if !query.isEmpty { run(.find) } }
        .onChange(of: wholeWord) { _, _ in if !query.isEmpty { run(.find) } }
        Button { run(.prev) } label: { findIcon("chevron.up") }
          .accessibilityLabel("Previous match").disabled(query.isEmpty)
        Button { run(.next) } label: { findIcon("chevron.down") }
          .accessibilityLabel("Next match").disabled(query.isEmpty)
        Button {
          Task { await shell.endFind(on: fence) }
          close()
        } label: {
          findIcon("xmark")
        }
        .accessibilityLabel("Close find").keyboardShortcut(.cancelAction)
      }
      .padding(.horizontal, 8)
      .padding(.vertical, 4)
      .onAppear { focused = true }
      .onChange(of: fence) { old, _ in
        Task { await shell.endFind(on: old) }
        query = ""
      }
    }

    private func findIcon(_ symbol: String) -> some View {
      Image(systemName: symbol)
        .frame(minWidth: ShellMetrics.target, minHeight: ShellMetrics.target)
        .contentShape(Rectangle())
    }

    private var counts: String {
      guard !query.isEmpty, let result = shell.findResult(fence) else { return "" }
      if result.matches == 0 { return "No matches" }
      return "\(result.active) of \(result.matches)\(result.capped ? "+" : "")"
    }

    private func run(_ action: BrowserShellController.FindAction) {
      let text = query
      Task { await shell.find(text, on: fence, matchCase: matchCase, wholeWord: wholeWord, action: action) }
    }
  }

  struct BrowserDownloadDocument: FileDocument {
    static var readableContentTypes: [UTType] { [.data] }
    var data: Data

    init(data: Data) { self.data = data }

    init(configuration: ReadConfiguration) throws {
      data = configuration.file.regularFileContents ?? Data()
    }

    func fileWrapper(configuration: WriteConfiguration) throws -> FileWrapper {
      FileWrapper(regularFileWithContents: data)
    }
  }

  /// Downloads of this runtime. Saving fetches the bytes only after the user asks, into a place they pick.
  struct BrowserDownloadsList: View {
    @ObservedObject var shell: BrowserShellController
    let runtimeID: String?
    @State private var exporting: (doc: BrowserDownloadDocument, name: String, type: UTType)?
    @State private var showExporter = false

    var body: some View {
      let items = shell.downloads(runtimeID)
      VStack(alignment: .leading, spacing: 0) {
        Text("Downloads").font(.headline).padding(10)
        Divider()
        if items.isEmpty {
          Text("No downloads").foregroundStyle(.secondary).frame(maxWidth: .infinity, maxHeight: .infinity)
        } else {
          List(items) { row($0) }
        }
        if let error = shell.actionError {
          Text(error).font(.caption).foregroundStyle(.red).padding(8)
        }
      }
      .fileExporter(
        isPresented: $showExporter, document: exporting?.doc, contentType: exporting?.type ?? .data,
        defaultFilename: exporting?.name
      ) { result in
        if case .failure(let error) = result { shell.reportError(error.localizedDescription) }
        exporting = nil
      }
    }

    private func row(_ download: ShellDownload) -> some View {
      let busy = shell.pending.contains("download:" + download.id)
      return VStack(alignment: .leading, spacing: 4) {
        HStack {
          Text(download.safeFilename).lineLimit(1).truncationMode(.middle)
          if download.actor == .agent {
            Image(systemName: "sparkles").foregroundStyle(.secondary).accessibilityLabel("Started by the agent")
          }
          Spacer()
          if download.state == .inProgress {
            Button("Cancel") { Task { await shell.cancelDownload(download) } }.disabled(busy)
          } else {
            if download.state == .completed && download.available {
              Button("Save…") { save(download) }.disabled(busy)
            }
            Button("Remove", role: .destructive) { Task { await shell.removeDownload(download) } }.disabled(busy)
          }
        }
        .controlSize(.small)
        #if os(iOS)
          .buttonStyle(.borderless)
        #endif
        if download.state == .inProgress {
          if let progress = download.progress { ProgressView(value: progress) } else { ProgressView() }
        }
        Text(detail(download)).font(.caption).foregroundStyle(.secondary).lineLimit(1)
      }
      .padding(.vertical, 2)
    }

    private func detail(_ download: ShellDownload) -> String {
      let size = ByteCountFormatter.string(fromByteCount: Int64(download.receivedBytes), countStyle: .file)
      switch download.state {
      case .inProgress: return "\(size) · \(download.origin)"
      case .completed: return download.available ? "\(size) · \(download.origin)" : "\(size) · no longer available"
      case .canceled: return "Canceled"
      case .interrupted: return download.error.map { "Failed: \($0)" } ?? "Interrupted"
      }
    }

    private func save(_ download: ShellDownload) {
      Task {
        do {
          let data = try await shell.downloadContent(download)
          let type = download.mime.flatMap { UTType(mimeType: $0) } ?? .data
          exporting = (BrowserDownloadDocument(data: data), download.safeFilename, type)
          showExporter = true
        } catch {
          shell.reportError(BrowserShellFailure(error).message)
        }
      }
    }
  }
#endif
