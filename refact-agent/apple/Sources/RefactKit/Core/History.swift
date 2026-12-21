import Combine
import Observation
import Foundation

struct Conversation: Identifiable, Equatable {
  let id: String
  var fields: JSON
  var title: String {
    let text = fields["title"].string?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
    return text.isEmpty ? "Untitled chat" : text
  }
  var subtitle: String {
    if let model = fields["model"].string?.split(separator: "/").last { return String(model) }
    return fields["updated_at"].string.map { String($0.prefix(10)) } ?? ""
  }
  var requiresAttention: Bool {
    ["paused", "waiting_user_input", "waiting_ide", "error"].contains(
      fields["session_state"].string ?? "")
  }
  init?(_ data: JSON) {
    guard let id = data["id"].string, !id.isEmpty else { return nil }
    self.id = id
    fields = data
  }
}

struct HistoryPage {
  let entries: [Conversation]
  let next: String?

  init(_ json: JSON, after: String? = nil) throws {
    let p = json["pagination"]
    guard case .array(let raw) = json["trajectories"], let more = p["has_more"].bool,
      let count = p["total_count"].int, count >= 0,
      raw.allSatisfy({ $0["updated_at"].string != nil })
    else { throw ClientIssue.payload }
    entries = raw.compactMap(Conversation.init)
    guard entries.count == raw.count else { throw ClientIssue.payload }
    next = more ? p["next_cursor"].string : nil
    if more && (next?.isEmpty != false || next == after || entries.isEmpty) {
      throw ClientIssue.payload
    }
  }
}

struct ConversationIndex {
  private(set) var entries: [Conversation] = []
  private(set) var next: String?
  private(set) var generation = 0
  private var visited = Set<String>()
  private var deleted = Set<String>()

  mutating func reset() {
    entries = []
    next = nil
    generation += 1
    visited = []
    deleted = []
  }
  mutating func accept(_ page: HistoryPage, after: String? = nil, at revision: Int? = nil) throws {
    if let after {
      guard revision == generation, next == after else { return }
      if let cursor = page.next, visited.contains(cursor) { throw ClientIssue.payload }
      visited.insert(after)
    } else {
      reset()
    }
    var positions = Dictionary(uniqueKeysWithValues: entries.indices.map { (entries[$0].id, $0) })
    for entry in page.entries where !deleted.contains(entry.id) {
      if let position = positions[entry.id] {
        entries[position].fields = .object(
          entry.fields.object.merging(entries[position].fields.object) { _, new in new })
      } else {
        positions[entry.id] = entries.count
        entries.append(entry)
      }
    }
    next = page.next
  }

  mutating func exclude(_ id: String) {
    deleted.insert(id)
    entries.removeAll { $0.id == id }
  }

  mutating func update(_ change: JSON) throws {
    guard var row = Conversation(change), let type = change["type"].string,
      ["created", "updated", "deleted"].contains(type)
    else { throw ClientIssue.payload }
    let existing = entries.firstIndex { $0.id == row.id }
    if let i = existing {
      let old = entries.remove(at: i)
      row.fields = .object(old.fields.object.merging(change.object) { _, new in new })
    }
    if type == "deleted" {
      deleted.insert(row.id)
    } else {
      if type == "created" { deleted.remove(row.id) }
      guard !deleted.contains(row.id) else { return }
      if let existing, change["updated_at"].string == nil {
        entries.insert(row, at: existing)
      } else {
        entries.insert(row, at: 0)
      }
    }
  }
}

@MainActor @Observable final class ChatDraft {
  private(set) var revision: UInt64 = 0
  var text = "" {
    didSet { if !text.utf8.elementsEqual(oldValue.utf8) { revision &+= 1 } }
  }
}

@MainActor final class ChatDrafts {
  private var values: [String: ChatDraft] = [:]

  func editor(for id: String) -> ChatDraft {
    if let existing = values[id] { return existing }
    let draft = ChatDraft()
    values[id] = draft
    return draft
  }

  subscript(id: String) -> String? {
    get { values[id]?.text }
    set {
      if let newValue { editor(for: id).text = newValue }
      else { values.removeValue(forKey: id)?.text = "" }
    }
  }
}

#if os(macOS)
  @MainActor final class MacChatTab {
    let apps = MacAppSession()
    let composer: ComposerController
    init(composer: ComposerController) { self.composer = composer }
  }
#endif

@MainActor final class WorkspaceModel: ObservableObject {
  let api: APIClient
  let bus: EventBus
  let staging = AppContextStaging()
  lazy var files = FilesExplorerStore(api: api, bus: bus)
  lazy var workspaceSync = WorkspaceSyncModel(api: api)
  @Published var requestedLayout: MacPaneLayout?
  @Published var history = ConversationIndex()
  @Published var active: [Conversation] = []
  @Published var historyError: String?
  @Published var activityError: String?
  @Published var pageError: String?
  @Published var commandError: String?
  @Published var hasSnapshot = false
  @Published var loadingPage = false
  @Published var creating = false
  @Published var selected: String?
  let drafts = ChatDrafts()
  let alerts = ChatAlerts()
  private var controllers: [String: ComposerController] = [:]

  func controller(for id: String) -> ComposerController {
    if let existing = controllers[id] { return existing }
    let controller = ComposerController(api: api, chatID: id)
    controller.editor = drafts.editor(for: id)
    controllers[id] = controller
    return controller
  }

  func forget(_ id: String) {
    close(id)
    controllers[id] = nil
    drafts[id] = nil
    staging.clear(chatID: id)
    alerts.remove(chat: id)
    active.removeAll { $0.id == id }
  }

  #if os(macOS)
    private var tabSessions: [String: MacChatTab] = [:]
    func session(for id: String) -> MacChatTab {
      if let tab = tabSessions[id] { return tab }
      let tab = MacChatTab(composer: controller(for: id))
      tabSessions[id] = tab
      return tab
    }
    lazy var navigation = MacNavigation(api: api)
    lazy var panes = MacPaneState(tabs: tabs, selected: selected)
  #endif
  @Published var tabs = [String]()
  private var pageTask: Task<Void, Never>?

  init(api: APIClient, bus: EventBus, initial: String?) {
    self.api = api
    self.bus = bus
    bus.onChatDenied = { [weak self] id in
      guard let self else { return }
      self.history.exclude(id)
      self.forget(id)
      self.commandError = "Access to this chat was denied."
      self.bus.refresh("history.list")
    }
    if let initial { open(initial) }
  }

  func resolveAlert() -> String? {
    guard bus.status == "connected", hasSnapshot, let id = alerts.pendingOpen,
      let item = alerts.items.first(where: { $0.id == id }) else { return nil }
    guard item.key != nil || history.entries.contains(where: { $0.id == item.chat }) else { return nil }
    #if os(macOS)
      session(for: item.chat).apps.revealChat()
    #endif
    return alerts.open(id)
  }
  func open(_ id: String) {
    if !tabs.contains(id) { tabs.append(id) }
    if selected != id { selected = id }
  }
  func close(_ id: String) {
    #if os(macOS)
      tabSessions[id] = nil
    #endif
    if controllers[id]?.requiresRetention != true { controllers[id] = nil }
    if tabs.contains(id) { tabs.removeAll { $0 == id } }
    if selected == id { selected = tabs.last }
  }
  func title(_ id: String) -> String {
    history.entries.first { $0.id == id }?.title ?? active.first { $0.id == id }?.title ?? "Chat"
  }
  func create() async throws -> String {
    guard !creating else { throw CancellationError() }
    creating = true
    defer { creating = false }
    let requestID = UUID().uuidString.lowercased()
    let receipt = try await api.json(
      "v1/chats", method: "POST", body: .object(["client_request_id": .string(requestID)]))
    guard receipt["status"].string == "created", receipt["client_request_id"].string == requestID,
      let id = receipt["chat_id"].string, UUID(uuidString: id) != nil,
      receipt["settings_revision"].string?.isEmpty == false
    else { throw ClientIssue.payload }
    open(id)
    return id
  }

  func watchActivity() async {
    activityError = nil
    do {
      for try await event in bus.events("chat.activity") {
        if Task.isCancelled { return }
        switch event.type {
        case "snapshot":
          guard case .array(let rows) = event.payload["chats"] else { throw ClientIssue.payload }
          active = rows.compactMap(Conversation.init)
          activityError = nil
        case "reset": active = []
        case "unavailable":
          active = []
          activityError = "Chat activity is unavailable."
        default: break
        }
      }
    } catch {
      if !Task.isCancelled {
        active = []
        activityError = error.localizedDescription
      }
    }
  }

  private func clearHistory() {
    pageTask?.cancel()
    pageTask = nil
    pageError = nil
    loadingPage = false
    history.reset()
    hasSnapshot = false
  }
  func watchHistory() async {
    defer { pageTask?.cancel() }
    historyError = nil
    do {
      for try await event in bus.events("history.list") {
        if Task.isCancelled { return }
        switch event.type {
        case "snapshot":
          let page = try HistoryPage(event.payload)
          clearHistory()
          try history.accept(page)
          alerts.snapshot(page.entries)
          hasSnapshot = true
          historyError = nil
        case "delta":
          try history.update(event.payload)
          alerts.update(event.payload)
          if event.payload["type"].string == "deleted", let id = event.payload["id"].string {
            forget(id)
          }
        case "reset": clearHistory(); alerts.resetHistory()
        case "unavailable":
          clearHistory()
          alerts.resetHistory()
          historyError = "Chat history is unavailable."
        default: break
        }
      }
    } catch {
      if !Task.isCancelled {
        clearHistory()
        alerts.resetHistory()
        historyError = error.localizedDescription
      }
    }
  }
  func more() {
    guard !loadingPage, let cursor = history.next else { return }
    let generation = history.generation
    pageError = nil
    loadingPage = true
    pageTask = Task { [weak self, bus] in
      defer { if self?.history.generation == generation { self?.loadingPage = false } }
      do {
        for try await e in bus.events("history.list", variant: cursor) {
          guard !Task.isCancelled, self?.history.generation == generation else { return }
          if e.type == "snapshot" {
            let page = try HistoryPage(e.payload, after: cursor)
            try self?.history.accept(page, after: cursor, at: generation)
            self?.pageError = nil
            return
          }
          if e.type == "unavailable" {
            if e.payload["code"].string == "unavailable" { continue }
            throw ClientIssue.payload
          }
        }
      } catch {
        if !Task.isCancelled, self?.history.generation == generation {
          self?.pageError = error.localizedDescription
        }
      }
    }
  }
}
