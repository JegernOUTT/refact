import SwiftUI
import UserNotifications

enum AlertKind: String, CaseIterable, Sendable {
  case questions, turns, reports, failures, approvals

  var title: String {
    switch self {
    case .questions: "Question received"
    case .turns: "Turn ended"
    case .reports: "Report ready"
    case .failures: "Turn failed or interrupted"
    case .approvals: "Chat paused for review"
    }
  }

  var symbol: String {
    switch self {
    case .questions: "questionmark.bubble"
    case .turns: "checkmark.circle"
    case .reports: "doc.text"
    case .failures: "exclamationmark.triangle"
    case .approvals: "pause.circle"
    }
  }
}

struct ChatAlert: Identifiable, Equatable {
  struct Key: Hashable {
    let kind: AlertKind
    let chat: String
    let call: String
    let asked: Int?
  }
  let id = UUID().uuidString
  let chat: String
  let kind: AlertKind
  let date = Date()
  var read = false
  var key: Key?

  static func parse(_ json: JSON) -> Key? {
    guard let chat = json["chat_id"].string, valid(chat),
      let call = json["tool_call_id"].txNonBlank, call.utf8.count <= 1024 else { return nil }
    switch json["type"].string {
    case "ask_questions":
      guard !json["questions"].array.isEmpty, json["questions"].array.allSatisfy({
        $0["id"].txNonBlank != nil && $0["text"].string != nil && $0["type"].txNonBlank != nil
      }) else { return nil }
      return Key(kind: call.hasPrefix("agent-approval:") ? .approvals : .questions,
        chat: chat, call: call, asked: ChatWire.count(json["asked_at_ms"]))
    case "task_done" where json["summary"].string != nil:
      return Key(kind: .reports, chat: chat, call: call, asked: nil)
    default: return nil
    }
  }

  static func valid(_ chat: String) -> Bool {
    RichURLPolicy.isTargetID(chat)
  }
}

@MainActor @Observable final class ChatAlerts {
  private(set) var items: [ChatAlert] = []
  private(set) var issue: String?
  private(set) var pendingOpen: String?
  private(set) var retry = 0

  func retryStream(_ bus: EventBus) {
    bus.resume()
    retry += 1
  }

  func requestOpen(_ id: String) {
    if items.contains(where: { $0.id == id }) { pendingOpen = id }
  }

  func resetHistory() {
    states = [:]
    discard { $0.key == nil }
  }

  private var states: [String: String] = [:]
  private var seen: [ChatAlert.Key] = []
  private var initialized = false
  private let enabled: (AlertKind) -> Bool
  private let deliver: (ChatAlert) -> Void
  private let withdraw: ([String]) -> Void
  var unread: Int { items.filter { !$0.read }.count }

  init(enabled: @escaping (AlertKind) -> Bool, deliver: @escaping (ChatAlert) -> Void,
    withdraw: @escaping ([String]) -> Void) {
    self.enabled = enabled
    self.deliver = deliver
    self.withdraw = withdraw
  }

  convenience init() {
    self.init(enabled: { AlertPreferences.shared.enabled.contains($0.rawValue) },
      deliver: { AlertPreferences.shared.deliver($0) }, withdraw: { AlertPreferences.shared.withdraw($0) })
  }

  func watch(_ bus: EventBus) async {
    do {
      for try await frame in bus.events("notifications") {
        if Task.isCancelled { return }
        receive(frame)
      }
    } catch {
      if !Task.isCancelled { unavailable() }
    }
  }

  private func unavailable() {
    initialized = false
    discard { $0.key != nil }
    issue = "Question and report alerts unavailable."
  }

  func receive(_ frame: BusEvent) {
    switch frame.type {
    case "snapshot":
      guard case .array(let events) = frame.payload["notifications"] else { unavailable(); return }
      let keys = events.suffix(256).compactMap(ChatAlert.parse)
      let current = Set(keys)
      discard { $0.key.map { !current.contains($0) } ?? false }
      for key in keys { accept(key, notify: initialized) }
      initialized = true
      issue = nil
    case "delta":
      if initialized, let key = ChatAlert.parse(frame.payload) { accept(key, notify: true) }
    case "reset":
      initialized = false
      seen = []
      discard { $0.key != nil }
    case "unavailable": unavailable()
    default: break
    }
  }

  private func accept(_ key: ChatAlert.Key, notify: Bool) {
    guard !seen.contains(key) else { return }
    seen.append(key)
    if seen.count > 512 { seen.removeFirst() }
    if notify { add(ChatAlert(chat: key.chat, kind: key.kind, key: key)) }
  }

  func snapshot(_ entries: [Conversation]) {
    let previous = states
    states = [:]
    for row in entries {
      transition(row.id, from: previous[row.id], to: row.fields["session_state"].string)
    }
    discard { $0.key == nil && states[$0.chat] == nil }
  }

  func update(_ change: JSON) {
    guard let chat = change["id"].string else { return }
    if change["type"].string == "deleted" { remove(chat: chat); return }
    transition(chat, from: states[chat], to: change["session_state"].string)
  }

  private func transition(_ chat: String, from old: String?, to next: String?) {
    guard let next, ChatAlert.valid(chat) else { return }
    states[chat] = next
    guard let old, old != next else { return }
    let running = ["generating", "executing_tools", "waiting_ide"]
    switch next {
    case "completed", "idle":
      if running.contains(old) { add(ChatAlert(chat: chat, kind: .turns)) }
    case "paused": add(ChatAlert(chat: chat, kind: .approvals))
    case "error", "interrupted":
      if old != "error" && old != "interrupted" { add(ChatAlert(chat: chat, kind: .failures)) }
    default: break
    }
  }

  private func add(_ item: ChatAlert) {
    guard enabled(item.kind) else { return }
    items.insert(item, at: 0)
    if items.count > 64, let oldest = items.last { discard { $0.id == oldest.id } }
    deliver(item)
  }

  func open(_ id: String) -> String? {
    guard let i = items.firstIndex(where: { $0.id == id }) else { return nil }
    pendingOpen = nil
    items[i].read = true
    withdraw([id])
    return items[i].chat
  }

  func markRead() {
    withdraw(items.filter { !$0.read }.map(\.id))
    for index in items.indices { items[index].read = true }
  }

  private func discard(_ matches: (ChatAlert) -> Bool) {
    let ids = items.filter(matches).map(\.id)
    guard !ids.isEmpty else { return }
    if let pendingOpen, ids.contains(pendingOpen) { self.pendingOpen = nil }
    withdraw(ids)
    items.removeAll(where: matches)
  }

  func remove(chat: String) {
    states[chat] = nil
    discard { $0.chat == chat }
  }

  func clear() {
    initialized = false
    seen = []
    states = [:]
    discard { _ in true }
  }
}

final class AlertDelegate: NSObject, UNUserNotificationCenterDelegate {
  static let shared = AlertDelegate()
  static let opened = Notification.Name("Refact.alert.opened")

  func userNotificationCenter(_ center: UNUserNotificationCenter,
    willPresent notification: UNNotification, withCompletionHandler completionHandler:
    @escaping (UNNotificationPresentationOptions) -> Void) {
    completionHandler([.banner, .sound])
  }

  func userNotificationCenter(_ center: UNUserNotificationCenter,
    didReceive response: UNNotificationResponse, withCompletionHandler completionHandler: @escaping () -> Void) {
    let id = response.notification.request.identifier
    if response.actionIdentifier == UNNotificationDefaultActionIdentifier {
      DispatchQueue.main.async { NotificationCenter.default.post(name: Self.opened, object: id) }
    }
    completionHandler()
  }
}

@MainActor @Observable final class AlertPreferences {
  static let shared = AlertPreferences()
  private let defaults = UserDefaults.standard
  private let categoriesKey = "refact.alerts.categories"
  private let systemKey = "refact.alerts.system"
  private let shareKey = "refact.alerts.share"
  private var local: Set<String>
  private(set) var system: Bool
  private(set) var share: Bool
  private(set) var problem: String?
  private(set) var requesting = false
  private var requests: [String: Task<Void, Never>] = [:]
  private var delivered = Set<String>()
  private var center: UNUserNotificationCenter?
  private init() {
    local = Set(defaults.stringArray(forKey: categoriesKey) ?? AlertKind.allCases.map(\.rawValue))
    system = defaults.bool(forKey: systemKey)
    share = defaults.bool(forKey: shareKey)
  }

  var synced: Set<String>? {
    #if os(watchOS)
      CompanionSync.shared.notificationCategories
    #else
      nil
    #endif
  }
  var enabled: Set<String> { synced ?? local }

  func start() {
    sync()
    CompanionSync.shared.start()
    if Bundle.main.bundleURL.pathExtension == "app" {
      center = .current()
      center?.delegate = AlertDelegate.shared
    }
  }

  func set(_ kind: AlertKind, _ value: Bool) {
    if value { local.insert(kind.rawValue) } else { local.remove(kind.rawValue) }
    defaults.set(local.sorted(), forKey: categoriesKey)
    sync()
  }

  func setSharing(_ value: Bool) {
    share = value
    defaults.set(share, forKey: shareKey)
    sync()
  }

  private func sync() {
    #if os(iOS)
      CompanionSync.shared.setNotificationCategories(share ? local : nil)
    #endif
  }

  func setSystem(_ value: Bool) async {
    guard !requesting, let center else { return }
    requesting = true
    defer { requesting = false }
    problem = nil
    do {
      system = value ? try await center.requestAuthorization(options: [.alert, .sound]) : false
      if value && !system { problem = "Allow notifications for Refact in system settings." }
    } catch {
      system = false
      problem = "Could not request notification permission."
    }
    defaults.set(system, forKey: systemKey)
    if !system { withdraw(Array(delivered.union(requests.keys))) }
  }

  func deliver(_ alert: ChatAlert) {
    guard system, let center else { return }
    let id = alert.id
    requests[id] = Task {
      defer { requests[id] = nil }
      guard !Task.isCancelled, system else { return }
      let content = UNMutableNotificationContent()
      content.title = "Refact"
      content.body = alert.kind.title
      content.sound = .default
      do {
        try await center.add(UNNotificationRequest(identifier: id, content: content, trigger: nil))
        if Task.isCancelled || !system { withdraw([id]) } else { delivered.insert(id) }
      } catch {
        if !Task.isCancelled { problem = "Unable to deliver system notifications." }
      }
    }
  }

  func withdraw(_ ids: [String]) {
    guard !ids.isEmpty else { return }
    delivered.subtract(ids)
    for id in ids { requests[id]?.cancel() }
    center?.removePendingNotificationRequests(withIdentifiers: ids)
    center?.removeDeliveredNotifications(withIdentifiers: ids)
  }
}

struct AlertInbox: View {
  @ObservedObject var model: WorkspaceModel
  @ObservedObject var bus: EventBus
  let open: (String) -> Void
  private let preferences = AlertPreferences.shared
  @Environment(\.dismiss) private var dismiss

  var body: some View {
    NavigationStack {
      List {
        Section("Recent") {
          if let issue = model.alerts.issue {
            Text(issue)
            Button("Retry") { model.alerts.retryStream(model.bus) }
          }
          if model.alerts.items.isEmpty { Text("No new alerts").foregroundStyle(.secondary) }
          if model.alerts.unread > 0 { Button("Mark all read") { model.alerts.markRead() } }
          ForEach(model.alerts.items) { item in
            Button { open(item.id) } label: {
              VStack(alignment: .leading) {
                Label(item.kind.title, systemImage: item.kind.symbol).fontWeight(item.read ? .regular : .semibold)
                Text(model.title(item.chat)).lineLimit(2)
                Text(item.date, style: .relative).font(.caption).foregroundStyle(.secondary)
              }
            }.disabled(bus.status != "connected" || !model.hasSnapshot)
          }
        }
        Section("Notify me") {
          ForEach(AlertKind.allCases, id: \.self) { kind in
            Toggle(kind.title, isOn: Binding(get: { preferences.enabled.contains(kind.rawValue) },
              set: { preferences.set(kind, $0) })).disabled(preferences.synced != nil)
          }
          #if os(iOS)
            Toggle("Share alert choices with Watch", isOn: Binding(get: { preferences.share }, set: preferences.setSharing))
            if preferences.share {
              let companion = CompanionSync.shared
              Text(companion.syncFailed ? "Sync failed" : companion.isAvailable ? "Sharing with Watch" : "Waiting for Watch")
            }
          #elseif os(watchOS)
            if preferences.synced != nil { Text("Alert choices from iPhone") }
          #endif
          Toggle("System notifications", isOn: Binding(get: { preferences.system },
            set: { value in Task { await preferences.setSystem(value) } })).disabled(preferences.requesting)
          if let issue = preferences.problem { Text(issue).foregroundStyle(.orange) }
          Text("Alerts arrive during a live connection. A suspended app cannot receive new events. System notifications show only the event type.")
            .font(.footnote).foregroundStyle(.secondary)
        }
      }.navigationTitle("Alerts")
      .toolbar { ToolbarItem(placement: .confirmationAction) { Button("Done") { dismiss() } } }
    }
    #if os(macOS)
      .frame(width: 420, height: 520)
    #endif
  }
}
