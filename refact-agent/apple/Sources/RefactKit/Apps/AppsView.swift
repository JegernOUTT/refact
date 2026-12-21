import Foundation
import SwiftUI

// Native Apps panel: project catalog (AppsCatalog.tsx), details and removal,
// opening apps pinned to the current chat (appWorkspacePersistence.ts), agent
// open requests (AppRail.tsx), staged context and Handoff. watchOS shows a
// compact catalog with status and hands apps off to iPhone or Mac.

enum AppsHandoff {
  /// Integrators must list this in NSUserActivityTypes to continue on another device.
  static let activityType = "ai.refact.apps.open"

  static func userInfo(appID: String, chatID: String?) -> [String: String] {
    var info = ["app_id": appID]
    if let chatID, !chatID.isEmpty { info["chat_id"] = chatID }
    return info
  }

  static func appID(from info: [AnyHashable: Any]?) -> String? {
    guard let id = info?["app_id"] as? String, AppsText.isUUID(id) else { return nil }
    return id
  }
}

@MainActor
final class AppsCatalogModel: ObservableObject {
  enum Phase: Equatable {
    case loading
    case ready
    case failed(String)
  }

  @Published private(set) var catalog: AppCatalog?
  @Published private(set) var phase: Phase = .loading
  @Published private(set) var unavailable = false
  @Published private var refreshing = false
  var stale: Bool { unavailable || refreshing }

  func apply(_ event: BusEvent) {
    switch event.type {
    case "snapshot":
      unavailable = false
      refreshing = false
      if let parsed = AppCatalog.parse(event.payload) {
        catalog = parsed
        phase = .ready
      } else {
        phase = .failed("Apps could not be loaded: the server sent an invalid catalog.")
      }
    case "unavailable":
      unavailable = true
    case "refreshing":
      refreshing = true
    case "reset":
      unavailable = false
      catalog = nil
      refreshing = false
      phase = .loading
    default:
      break
    }
  }

  func run(bus: EventBus) async {
    phase = catalog == nil ? .loading : phase
    do {
      for try await event in bus.events("apps.catalog") { apply(event) }
    } catch is CancellationError {
    } catch {
      if !Task.isCancelled {
        phase = .failed("Apps could not be loaded. \(AppsService.describe(error))")
      }
    }
  }
}

enum AppsFormat {
  static func humanize(_ id: String) -> String {
    let words = id.replacingOccurrences(of: "_", with: " ").replacingOccurrences(of: "-", with: " ")
    return words.prefix(1).uppercased() + words.dropFirst()
  }

  /// Origin only; paths, queries and credentials are never displayed.
  static func origin(_ value: String?) -> String? {
    guard let value, let c = URLComponents(string: value), let scheme = c.scheme, let host = c.host,
      !host.isEmpty
    else { return nil }
    return "\(scheme)://\(host)" + (c.port.map { ":\($0)" } ?? "")
  }
}

struct AppsView: View {
  let api: APIClient
  @ObservedObject var bus: EventBus
  let chatID: String?

  @StateObject private var catalog = AppsCatalogModel()
  #if os(macOS)
    @Environment(\.macNavigation) private var navigation
    @Environment(\.macAppSession) private var appSession
  #endif
  @Environment(\.appContextStaging) private var staging
  @Environment(\.accessibilityReduceMotion) private var reduceMotion
  @State private var streamToken = 0
  @State private var details: CatalogApp?
  @State private var removing: CatalogApp?
  @State private var handoff: CatalogApp?
  @State private var banner: String?
  @State private var pinned: [String: String] = [:]
  @State private var pinsError: String?
  @State private var pinning: String?
  @State private var open: AppSurfaceTarget?
  @State private var surfaceToken = 0
  @State private var cursor = AppEventCursor()

  let linkedApp: String?
  @State private var pendingLink: String?
  init(api: APIClient, bus: EventBus, chatID: String?, linkedApp: String? = nil) {
    self.linkedApp = linkedApp
    _pendingLink = State(initialValue: linkedApp)
    self.api = api
    self.bus = bus
    self.chatID = chatID
  }

  private var canManage: Bool { AppsAccess.canManage(api.account) }
  private var apps: [CatalogApp] { catalog.catalog?.apps ?? [] }
  private var chat: String? { chatID.flatMap { $0.isEmpty ? nil : $0 } }

  var body: some View {
    content
      .task(id: streamToken) { await catalog.run(bus: bus) }
      #if os(macOS)
        .onChange(of: navigation?.request, initial: true) { _, _ in revealPin() }
        .onChange(of: catalog.phase) { _, _ in revealPin() }
        .onChange(of: catalog.stale) { _, _ in revealPin() }
        .onChange(of: bus.status) { _, _ in revealPin() }
      #endif
      .onChange(of: linkedApp) { _, value in if let value { pendingLink = value } }
      .onChange(of: pendingLink) { _, _ in revealLink() }
      .onChange(of: catalog.catalog, initial: true) { _, _ in revealLink() }
      .task(id: chat) { await loadPins() }
      .task(id: "\(chat ?? "")|\(canManage)") { await watchOpenRequests() }
  }

  private func revealLink() {
    guard let value = catalog.catalog, let id = pendingLink else { return }
    banner = nil
    pendingLink = nil
    guard let item = value.apps.first(where: { $0.id == id }) else {
      banner = "This app is unavailable."
      return
    }
    #if os(watchOS)
      handoff = item
    #else
      details = item
    #endif
  }

  #if os(macOS)
    private func revealPin() {
      guard let navigation, case .app(let id) = navigation.request,
        catalog.phase == .ready, !catalog.stale, bus.status == "connected" else { return }
      guard let app = apps.first(where: { $0.id == id }), let revision = app.activeRevision else {
        navigation.resolve(.app(id), available: false)
        return
      }
      navigation.resolve(.app(id), available: true)
      banner = nil
      open = AppSurfaceTarget(appID: id, name: app.name, revision: revision, bindingID: nil,
        chatID: nil, live: canManage)
    }
  #endif

  // MARK: watchOS: compact catalog, status and Handoff

  #if os(watchOS)
    private var content: some View {
      List {
        Section {
          statusLine
        }
        catalogRows
      }
      .navigationTitle("Apps")
      .sheet(item: $handoff) { app in
        AppHandoffCard(app: app, chatID: chat)
      }
    }

    @ViewBuilder private var catalogRows: some View {
      switch catalog.phase {
      case .loading:
        ProgressView("Loading apps…")
      case .failed(let message):
        VStack(alignment: .leading, spacing: 6) {
          Text(message).font(.footnote)
          Button("Retry") { streamToken += 1 }
        }
      case .ready:
        if apps.isEmpty {
          Text(canManage ? "No apps yet." : "No published apps yet.")
            .foregroundStyle(.secondary)
        }
        ForEach(apps) { app in
          Button {
            handoff = app
          } label: {
            HStack(spacing: 8) {
              AppIconView(icon: app.manifest.icon, artwork: app.artwork, size: 22)
              VStack(alignment: .leading, spacing: 1) {
                Text(app.name).lineLimit(2)
                Text(app.isPublished ? "Published" : "Draft")
                  .font(.caption2)
                  .foregroundStyle(.secondary)
              }
            }
          }
          .accessibilityLabel("\(app.name), \(app.isPublished ? "published" : "draft")")
        }
      }
    }
  #else
    private var content: some View {
      ZStack {
        if let open {
          surfacePane(open)
            .transition(reduceMotion ? .opacity : .move(edge: .trailing).combined(with: .opacity))
        } else {
          catalogPane
            .transition(.opacity)
        }
      }
      .animation(reduceMotion ? nil : .easeInOut(duration: 0.22), value: open)
      .sheet(item: $details) { app in
        AppDetailsSheet(app: app, api: api, chatID: chat)
      }
      .sheet(item: $removing) { app in
        AppRemoveSheet(app: app, api: api, chatID: chat) {
          removing = nil
          bus.refresh("apps.catalog")
        }
      }
      .onContinueUserActivity(AppsHandoff.activityType) { activity in
        guard let id = AppsHandoff.appID(from: activity.userInfo),
          let app = apps.first(where: { $0.id == id })
        else { return }
        details = app
      }
      .userActivity(AppsHandoff.activityType, isActive: open != nil) { activity in
        guard let open else { return }
        activity.title = "Open \(open.name)"
        activity.userInfo = AppsHandoff.userInfo(appID: open.appID, chatID: open.chatID)
        activity.isEligibleForHandoff = true
      }
      .onChange(of: catalog.catalog) { _, next in
        // A new published revision remounts the view, like the web surface key.
        guard let current = open, let app = next?.apps.first(where: { $0.id == current.appID }),
          let revision = app.activeRevision, revision != current.revision
        else { return }
        open = AppSurfaceTarget(
          appID: current.appID, name: app.name, revision: revision, bindingID: current.bindingID,
          chatID: current.chatID, live: current.live)
      }
    }

    // MARK: Catalog

    private var catalogPane: some View {
      VStack(alignment: .leading, spacing: 0) {
        header
        if let chat, let staging {
          AppContextTray(chatID: chat, staging: staging)
            .padding(.horizontal, 12)
            .padding(.bottom, 6)
        }
        if let banner {
          bannerView(banner)
        }
        ScrollView {
          catalogBody
            .padding(12)
        }
      }
    }

    private var header: some View {
      HStack(spacing: 8) {
        #if os(iOS)
          Text("Catalog").font(.headline)
        #else
          if navigation == nil { Text("Apps").font(.headline) }
        #endif
        if catalog.phase == .ready {
          Text("\(apps.count)")
            .font(.caption.monospacedDigit())
            .padding(.horizontal, 6)
            .padding(.vertical, 1)
            .background(.quaternary, in: Capsule())
            .accessibilityLabel("\(apps.count) apps")
        }
        Spacer()
        statusLine
        Button {
          if case .failed = catalog.phase { streamToken += 1 } else { bus.refresh("apps.catalog") }
        } label: {
          Image(systemName: "arrow.clockwise")
        }
        .buttonStyle(.borderless)
        .help("Refresh apps")
        .accessibilityLabel("Refresh apps")
        .disabled(catalog.phase == .loading)
      }
      .padding(.horizontal, 12)
      .padding(.vertical, 8)
    }

    @ViewBuilder private var catalogBody: some View {
      switch catalog.phase {
      case .loading:
        ProgressView("Loading apps…")
          .frame(maxWidth: .infinity, minHeight: 120)
      case .failed(let message):
        VStack(spacing: 8) {
          Text(message)
            .multilineTextAlignment(.center)
            .textSelection(.enabled)
          Button("Retry") { streamToken += 1 }
        }
        .frame(maxWidth: .infinity, minHeight: 120)
        .accessibilityElement(children: .contain)
      case .ready:
        if apps.isEmpty {
          Text(
            canManage
              ? "No apps yet. Ask your assistant to create a project app, then find it here."
              : "No published apps yet."
          )
          .foregroundStyle(.secondary)
          .frame(maxWidth: .infinity, minHeight: 120)
        } else {
          VStack(alignment: .leading, spacing: 8) {
            if let pinsError {
              Text("Pinned apps for this chat are unavailable: \(pinsError)")
                .font(.footnote)
                .foregroundStyle(.secondary)
            }
            LazyVGrid(columns: [GridItem(.adaptive(minimum: 230), spacing: 12)], spacing: 12) {
              ForEach(apps) { app in card(app) }
            }
          }
        }
      }
    }

    private func card(_ app: CatalogApp) -> some View {
      VStack(alignment: .leading, spacing: 8) {
        HStack(alignment: .top, spacing: 10) {
          AppIconView(icon: app.manifest.icon, artwork: app.artwork, size: 28)
            .foregroundStyle(.tint)
          VStack(alignment: .leading, spacing: 3) {
            Text(app.name)
              .font(.subheadline.weight(.semibold))
              .lineLimit(2)
            HStack(spacing: 4) {
              badge(app.isPublished ? "Published" : "Draft")
              if pinned[app.id] != nil { badge("Pinned to chat") }
            }
          }
          Spacer(minLength: 0)
        }
        if !app.manifest.description.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
          Text(app.manifest.description)
            .font(.footnote)
            .foregroundStyle(.secondary)
            .lineLimit(3)
        }
        HStack(spacing: 6) {
          Button {
            Task { await openApp(app, in: chat) }
          } label: {
            Label("Open", systemImage: "arrow.up.right")
              .opacity(pinning == app.id ? 0 : 1)
              .overlay {
                if pinning == app.id { ProgressView().controlSize(.small) }
              }
          }
          .buttonStyle(.borderedProminent)
          .dialogControls()
          .disabled(!app.isPublished || pinning != nil)
          .help(app.isPublished ? "Open \(app.name)" : "Publish this app before opening it")
          .accessibilityLabel("Open \(app.name)")
          .accessibilityHint(app.isPublished ? "" : "Publish this app before opening it")
          #if os(macOS)
            if app.isPublished { RailPinButton(target: .app(app.id), title: app.name) }
          #endif
          Spacer(minLength: 0)
          if canManage {
            Button {
              details = app
            } label: {
              Image(systemName: "info.circle")
                #if os(iOS)
                  .frame(minWidth: NativeLayout.target, minHeight: NativeLayout.target)
                  .contentShape(Rectangle())
                #endif
            }
            .buttonStyle(.borderless)
            .help("Details for \(app.name)")
            .accessibilityLabel("Details for \(app.name)")
            Button(role: .destructive) {
              removing = app
            } label: {
              Image(systemName: "trash")
                #if os(iOS)
                  .frame(minWidth: NativeLayout.target, minHeight: NativeLayout.target)
                  .contentShape(Rectangle())
                #endif
            }
            .buttonStyle(.borderless)
            .help("Remove \(app.name)")
            .accessibilityLabel("Remove \(app.name)")
          }
        }
      }
      .padding(12)
      .frame(maxWidth: .infinity, alignment: .leading)
      .background(.background.secondary, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
      .overlay(
        RoundedRectangle(cornerRadius: 10, style: .continuous)
          .strokeBorder(.separator, lineWidth: 0.5)
      )
      .accessibilityElement(children: .contain)
      .accessibilityLabel(app.name)
    }

    private func badge(_ text: String) -> some View {
      Text(text)
        .font(.caption2)
        .padding(.horizontal, 6)
        .padding(.vertical, 1)
        .background(.quaternary, in: Capsule())
    }

    private func bannerView(_ text: String) -> some View {
      HStack(spacing: 8) {
        Image(systemName: "exclamationmark.triangle")
          .foregroundStyle(.orange)
          .accessibilityHidden(true)
        Text(text)
          .font(.footnote)
          .frame(maxWidth: .infinity, alignment: .leading)
          .textSelection(.enabled)
        Button {
          banner = nil
        } label: {
          Image(systemName: "xmark")
        }
        .buttonStyle(.borderless)
        .accessibilityLabel("Dismiss")
      }
      .padding(.horizontal, 12)
      .padding(.vertical, 6)
      .background(.orange.opacity(0.1))
      .accessibilityElement(children: .contain)
    }

    // MARK: Open app

    private func surfacePane(_ target: AppSurfaceTarget) -> some View {
      let app = apps.first(where: { $0.id == target.appID })
      return VStack(spacing: 0) {
        HStack(spacing: 8) {
          Button {
            open = nil
          } label: {
            Label("Apps", systemImage: "chevron.backward")
          }
          .buttonStyle(.borderless)
          .keyboardShortcut(.cancelAction)
          .accessibilityLabel("Back to apps")
          Divider().frame(height: 16)
          AppIconView(icon: app?.manifest.icon, artwork: app?.artwork, size: 18)
            .foregroundStyle(.tint)
          Text(target.name)
            .font(.headline)
            .lineLimit(1)
          if target.bindingID != nil {
            Image(systemName: "pin.fill")
              .imageScale(.small)
              .foregroundStyle(.secondary)
              .help("Pinned to this chat")
              .accessibilityLabel("Pinned to this chat")
          } else if !target.live {
            Text("Read-only")
              .font(.caption)
              .foregroundStyle(.secondary)
          }
          Spacer()
          #if os(macOS)
            RailPinButton(target: .app(target.appID), title: target.name)
          #endif
          Button {
            surfaceToken += 1
          } label: {
            Image(systemName: "arrow.clockwise")
          }
          .buttonStyle(.borderless)
          .help("Reload app")
          .accessibilityLabel("Reload app")
          Button {
            open = nil
          } label: {
            Image(systemName: "xmark")
          }
          .buttonStyle(.borderless)
          .help("Close app")
          .accessibilityLabel("Close app")
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 8)
        if let chat = target.chatID, let staging, target.bindingID != nil {
          AppContextTray(chatID: chat, staging: staging)
            .padding(.horizontal, 12)
            .padding(.bottom, 6)
        }
        if let banner { bannerView(banner) }
        Divider()
        if app?.activeRevision == nil && catalog.phase == .ready {
          VStack(spacing: 8) {
            Text(AppSurfaceModel.unavailable)
            Button("Retry") { bus.refresh("apps.catalog") }
          }
          .frame(maxWidth: .infinity, maxHeight: .infinity)
        } else {
          AppSurfaceView(
            target: target, api: api, bus: bus, staging: staging,
            onFocus: {}, onClose: { open = nil }, onRetry: { surfaceToken += 1 }
          )
          .id("\(target.appID)|\(target.revision)|\(target.bindingID ?? "")|\(surfaceToken)")
        }
      }
    }

    private func openApp(_ app: CatalogApp, in chat: String?, bindingID requested: String? = nil) async {
      guard let revision = app.activeRevision else { return }
      banner = nil
      if let chat, canManage {
        pinning = app.id
        defer { pinning = nil }
        do {
          let binding: String
          let workspaceRevision: Int
          if let requested {
            let workspace = try await AppsService(api: api).workspace(chatID: chat)
            guard
              AppWorkspaceModel.bindings(workspace).contains(where: {
                $0.bindingID == requested && $0.appID == app.id
              })
            else {
              banner =
                "\(app.name) was requested for this chat, but its binding is not available yet."
              return
            }
            binding = requested
            workspaceRevision = AppWorkspaceModel.revision(workspace)
          } else {
            (binding, workspaceRevision) = try await AppsService(api: api).pin(appID: app.id, chatID: chat)
          }
          guard !Task.isCancelled else { return }
          pinned[app.id] = binding
          #if os(macOS)
            if let appSession {
              appSession.open(binding: binding, app: app.id, revision: workspaceRevision)
              open = nil
              return
            }
          #endif
          open = AppSurfaceTarget(
            appID: app.id, name: app.name, revision: revision, bindingID: binding, chatID: chat,
            live: true)
        } catch {
          banner = "Could not pin \(app.name) to this chat. \(AppsService.describe(error))"
        }
      } else {
        open = AppSurfaceTarget(
          appID: app.id, name: app.name, revision: revision, bindingID: nil, chatID: nil,
          live: canManage)
      }
    }
  #endif

  private var statusLine: some View {
    let status = bus.status
    let label: String? =
      switch status {
      case "connected": catalog.stale ? "Updating…" : nil
      case "connecting": "Connecting…"
      case "reconnecting": "Reconnecting…"
      case "failed": "Offline"
      default: nil
      }
    return Group {
      if let label {
        Label(label, systemImage: status == "failed" ? "wifi.slash" : "arrow.triangle.2.circlepath")
          .font(.caption)
          .foregroundStyle(.secondary)
          .labelStyle(.titleAndIcon)
      }
    }
  }

  // MARK: Pins and agent open requests

  private func loadPins() async {
    pinned = [:]
    pinsError = nil
    guard let chat, canManage else { return }
    do {
      let workspace = try await AppsService(api: api).workspace(chatID: chat)
      var map: [String: String] = [:]
      for binding in AppWorkspaceModel.bindings(workspace) where map[binding.appID] == nil {
        map[binding.appID] = binding.bindingID
      }
      pinned = map
    } catch is CancellationError {
    } catch {
      pinsError = AppsService.describe(error)
    }
  }

  /// `AppOpenRequests`: open requests the agent emits through `app_view open`.
  private func watchOpenRequests() async {
    guard canManage else { return }
    let bus = bus
    let chat = chat
    let scopes: [String?] = chat == nil ? [nil] : [nil, chat]
    await withTaskGroup(of: Void.self) { group in
      for scope in scopes {
        group.addTask { @MainActor in
          do {
            for try await event in bus.events("apps.views", chatID: scope) {
              guard event.type == "delta", let request = AppViewEvent.parse(event.payload),
                request.kind == "view_request", request.data["method"].string == "open",
                let appID = request.data["app_id"].string,
                request.data["chat_id"].string == scope
              else { continue }
              await handleOpenRequest(request, appID: appID)
            }
          } catch {}
        }
      }
    }
  }

  private func handleOpenRequest(_ request: AppViewEvent, appID: String) async {
    guard !cursor.take([request]).isEmpty else { return }
    guard let app = apps.first(where: { $0.id == appID }) else {
      banner = "The assistant asked to open an app that is not in this project's catalog."
      return
    }
    #if os(watchOS)
      handoff = app
    #else
      guard !Task.isCancelled else { return }
      let scope = request.data["chat_id"].string
      guard scope == nil || scope == chat else { return }
      await openApp(app, in: scope, bindingID: request.data["binding_id"].string)
    #endif
  }
}

#if os(watchOS)
  /// Apps run on iPhone and Mac; the watch advertises a Handoff to continue there.
  private struct AppHandoffCard: View {
    let app: CatalogApp
    let chatID: String?

    var body: some View {
      ScrollView {
        VStack(alignment: .leading, spacing: 8) {
          HStack(spacing: 8) {
            AppIconView(icon: app.manifest.icon, artwork: app.artwork, size: 28)
            Text(app.name).font(.headline)
          }
          Text(app.isPublished ? "Published" : "Draft — publish before opening")
            .font(.footnote)
            .foregroundStyle(.secondary)
          if !app.manifest.description.isEmpty {
            Text(app.manifest.description).font(.footnote)
          }
          Text(
            app.isPublished
              ? "Apps run on iPhone and Mac. Continue there with Handoff."
              : "This app has no published revision to open yet."
          )
          .font(.footnote)
        }
      }
      .userActivity(AppsHandoff.activityType, isActive: app.isPublished) { activity in
        activity.title = "Open \(app.name)"
        activity.userInfo = AppsHandoff.userInfo(appID: app.id, chatID: chatID)
        activity.isEligibleForHandoff = true
      }
    }
  }
#else
  /// Details for one app (AppsCatalog.tsx AppDetails): inventory, connectors and chats.
  struct AppDetailsSheet: View {
    let app: CatalogApp
    let api: APIClient
    let chatID: String?
    @Environment(\.dismiss) private var dismiss
    @State private var result: JSON?
    @State private var failure: String?
    @State private var attempt = 0

    static func validate(_ value: JSON, appID: String) -> JSON? {
      guard value.appsIsObject, value["app"].appsIsObject,
        let manifest = AppManifestSummary.parse(value["app"]["manifest"]), manifest.appID == appID,
        value["connectors"].appsIsArray, value["chats"].appsIsArray
      else { return nil }
      return value
    }

    var body: some View {
      NavigationStack {
        Form {
          if let failure {
            Section {
              Text("Details could not be loaded. \(failure)")
              Button("Retry details") { attempt += 1 }
            }
          } else if let result {
            loaded(result)
          } else {
            ProgressView("Loading details…")
          }
        }
        .formStyle(.grouped)
        .navigationTitle("Details — \(app.name)")
        .toolbar {
          ToolbarItem(placement: .confirmationAction) { Button("Done") { dismiss() } }
        }
      }
      #if os(macOS)
        .frame(minWidth: 480, minHeight: 420)
      #endif
      .task(id: attempt) {
        result = nil
        failure = nil
        do {
          let value = try await AppsService(api: api).command(
            ["action": .string("details"), "app_id": .string(app.id)], hostChatID: chatID)
          guard let valid = Self.validate(value, appID: app.id) else {
            failure = "The server sent an invalid response."
            return
          }
          result = valid
        } catch is CancellationError {
        } catch {
          failure = AppsService.describe(error)
        }
      }
    }

    @ViewBuilder private func loaded(_ result: JSON) -> some View {
      let record = result["app"]
      let complete =
        result["coverage"]["complete"].bool == true && result["coverage"]["truncated"].bool != true
      Section {
        LabeledContent("App ID", value: app.id)
        LabeledContent("Draft revision", value: record["revision"].string ?? "Unavailable")
        LabeledContent(
          "Published revision", value: record["active_revision"].string ?? "Not published")
        LabeledContent(
          "Entrypoint",
          value: AppManifestSummary.parse(record["manifest"])?.entrypoint ?? "Unavailable")
      }
      .textSelection(.enabled)
      Section("Files") {
        let files = record["files"].array.compactMap(\.string)
        if files.isEmpty { Text("No files reported.").foregroundStyle(.secondary) }
        ForEach(files, id: \.self) { Text($0).font(.callout.monospaced()) }
      }
      Section("Connectors") {
        let connectors = result["connectors"].array.filter(\.appsIsObject)
        if connectors.isEmpty { Text("No connectors declared.").foregroundStyle(.secondary) }
        ForEach(Array(connectors.enumerated()), id: \.offset) { _, connector in
          let source = connector["source"]
          let driver = source["driver"]
          VStack(alignment: .leading, spacing: 2) {
            Text(source["source_id"].string ?? "Unnamed connector").font(.callout.weight(.semibold))
            Text(
              [
                driver["type"].string.map(AppsFormat.humanize) ?? "Unknown driver",
                source["channel"].string.map { "Channel: \($0)" },
                driver["every_ms"].appsSafeCount.map { "Every \($0) ms" },
                AppsFormat.origin(driver["url"].string).map {
                  "Endpoint: \($0) (path and credentials hidden)"
                },
                connector["runtime"]["status"].string.map(AppsFormat.humanize)
                  ?? "No runtime status",
              ].compactMap { $0 }.joined(separator: " · ")
            )
            .font(.footnote)
            .foregroundStyle(.secondary)
          }
        }
      }
      Section("Connected chats") {
        let chats = result["chats"].array.filter(\.appsIsObject)
        if chats.isEmpty { Text("No connected chats reported.").foregroundStyle(.secondary) }
        ForEach(Array(chats.enumerated()), id: \.offset) { _, chat in
          VStack(alignment: .leading, spacing: 2) {
            Text(chat["title"].string.flatMap { $0.isEmpty ? nil : $0 } ?? "Untitled chat")
            if let id = chat["chat_id"].string {
              Text(id).font(.caption.monospaced()).foregroundStyle(.secondary)
            }
          }
          .textSelection(.enabled)
        }
      }
      Section {
        Text(
          (complete
            ? "Project inventory complete."
            : "Project inventory partial or coverage unknown; some files, connectors or chats may be missing.")
            + " Runtime status is a snapshot; credentials, source payloads and host tokens are not displayed."
        )
        .font(.footnote)
        .foregroundStyle(.secondary)
      }
    }
  }

  /// Revision-checked removal with an explicit consequence statement.
  struct AppRemoveSheet: View {
    let app: CatalogApp
    let api: APIClient
    let chatID: String?
    let onRemoved: () -> Void
    @Environment(\.dismiss) private var dismiss
    @State private var working = false
    @State private var failed = false

    var body: some View {
      ScrollView {
        removalContent
      }
      .scrollBounceBehavior(.basedOnSize)
      #if os(macOS)
        .frame(width: 440, height: 340)
      #else
        .presentationDetents([.medium, .large])
        .presentationDragIndicator(.visible)
      #endif
      .interactiveDismissDisabled(working)
    }

    private var removalContent: some View {
      VStack(alignment: .leading, spacing: 12) {
        Text("Remove \(app.name)?")
          .font(.headline)
        Text(
          "This permanently deletes its app files and saved state. Existing chat bindings are preserved but become unavailable until detached. Chats are not deleted."
        )
        Text(
          "Removal applies only to the draft revision shown when you selected Remove. If the app has changed, cancel and refresh the catalog before trying again."
        )
        .font(.footnote)
        .foregroundStyle(.secondary)
        if failed {
          Text(
            "Removal failed or could not be confirmed. The app has not been removed from this catalog. Retry, or cancel and refresh if its revision changed."
          )
          .font(.footnote)
          .foregroundStyle(.red)
          .accessibilityAddTraits(.isStaticText)
        }
        HStack {
          Spacer()
          Button("Cancel") { dismiss() }
            .keyboardShortcut(.cancelAction)
            .disabled(working)
          Button(role: .destructive) {
            Task { await remove() }
          } label: {
            Text(failed ? "Retry removal" : "Confirm removal")
              .opacity(working ? 0 : 1)
              .overlay {
                if working { ProgressView().controlSize(.small) }
              }
          }
          .buttonStyle(.borderedProminent)
          .tint(.red)
          .disabled(working)
        }
      }
      .padding()
      .dialogControls()
    }

    private func remove() async {
      working = true
      failed = false
      defer { working = false }
      do {
        let result = try await AppsService(api: api).command(
          [
            "action": .string("remove"), "app_id": .string(app.id),
            "expected_revision": .string(app.revision),
          ], hostChatID: chatID)
        guard result["removed"].bool == true else {
          failed = true
          return
        }
        onRemoved()
      } catch {
        failed = true
      }
    }
  }
#endif
