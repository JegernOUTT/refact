import Foundation

// The browser shell event channel and its actions, mirroring `services/refact/browserShellEvents.ts`,
// `browserShellApi.ts` and `browserShell/*.ts` in the web GUI. Parsers reject what the web rejects.

enum BrowserShellWire {
  static let root = "v1/browser/project/"
  static let events = root + "events/subscribe"
  static let dialogRespond = root + "dialog/respond"
  static let authRespond = root + "auth/respond"
  static let chooserCancel = root + "chooser/cancel"
  static let uploadsBegin = root + "uploads/begin"
  static let uploadsChunk = root + "uploads/chunk"
  static let uploadsCommit = root + "uploads/commit"
  static let uploadsAbort = root + "uploads/abort"
  static let downloadsCancel = root + "downloads/cancel"
  static let downloadsRemove = root + "downloads/remove"
  static let downloadsContent = root + "downloads/content"
  static let find = root + "find"
  static let keepaliveSeconds = 30.0
  static let backoffMinSeconds = 0.25
  static let backoffMaxSeconds = 5.0
  static let healthyStreamSeconds = 1.0
  static let maxEventBytes = 16 * 1024 * 1024
  static let permanentStatuses: Set<Int> = [403, 422, 429]
  static let followPauseSeconds = 5.0

  /// `min(max, min * 2^failures)`.
  static func backoff(failures: Int) -> Double {
    min(backoffMaxSeconds, backoffMinSeconds * pow(2, Double(min(failures, 16))))
  }
}

/// A strict field reader over one JSON object: a field read is nil when it is absent or invalid.
struct ShellFields {
  let fields: [String: JSON]

  init?(_ json: JSON) {
    guard case .object(let fields) = json else { return nil }
    self.fields = fields
  }

  func has(_ key: String) -> Bool { fields[key] != nil }
  func string(_ key: String) -> String? { fields[key]?.string }
  func id(_ key: String) -> String? { string(key).flatMap { $0.isEmpty ? nil : $0 } }
  func bool(_ key: String) -> Bool? { fields[key]?.bool }
  func count(_ key: String) -> Int? { fields[key].flatMap(BrowserWire.nonnegativeInteger) }
  func oneOf<T: RawRepresentable>(_ key: String, _ type: T.Type = T.self) -> T? where T.RawValue == String {
    string(key).flatMap(T.init(rawValue:))
  }
  /// A present field that is null (`.some(nil)`) or valid (`.some(value)`); nil when absent or invalid.
  func nullable<T>(_ key: String, _ read: (JSON) -> T?) -> T?? {
    guard let value = fields[key] else { return nil }
    if value == .null { return .some(nil) }
    guard let parsed = read(value) else { return nil }
    return .some(parsed)
  }
  func nullableString(_ key: String) -> String?? { nullable(key) { $0.string } }
  func nullableID(_ key: String) -> String?? { nullable(key) { $0.string.flatMap { $0.isEmpty ? nil : $0 } } }
  func nullableCount(_ key: String) -> Int?? { nullable(key, BrowserWire.nonnegativeInteger) }
}

struct ShellSecurity: Equatable, Sendable {
  enum Level: String, Sendable { case secure, neutral, warning, insecure, unknown }
  enum CertChecks: String, Sendable { case on, ignored }
  enum Source: String, Sendable { case visibleState = "visible_state", response, none }
  var level: Level
  var certChecks: CertChecks
  var mixedContent: Bool
  var source: Source

  init(level: Level = .unknown, certChecks: CertChecks = .on, mixedContent: Bool = false, source: Source = .none) {
    self.level = level
    self.certChecks = certChecks
    self.mixedContent = mixedContent
    self.source = source
  }

  init?(json: JSON) {
    guard let f = ShellFields(json), let level = f.oneOf("level", Level.self),
      let checks = f.oneOf("cert_checks", CertChecks.self), let mixed = f.bool("mixed_content"),
      let source = f.oneOf("source", Source.self)
    else { return nil }
    self.init(level: level, certChecks: checks, mixedContent: mixed, source: source)
  }
}

struct ShellAgentStep: Equatable, Sendable {
  var index: Int
  var action: String
  var summary: String

  init?(json: JSON) {
    guard let f = ShellFields(json), let index = f.count("index"), let action = f.string("action"),
      let summary = f.string("summary")
    else { return nil }
    self.index = index
    self.action = action
    self.summary = summary
  }
}

struct ShellTabAgent: Equatable, Sendable {
  var chatID: String
  var rootChatID: String?
  var batchID: String
  var sinceMs: Int
  var step: ShellAgentStep?

  init?(json: JSON) {
    guard let f = ShellFields(json), let chat = f.id("chat_id"), let root = f.nullableString("root_chat_id"),
      let batch = f.id("batch_id"), let since = f.count("since_ms"),
      let step = f.nullable("step", ShellAgentStep.init(json:))
    else { return nil }
    self.chatID = chat
    self.rootChatID = root
    self.batchID = batch
    self.sinceMs = since
    self.step = step
  }
}

struct ShellDialog: Equatable, Sendable, Identifiable {
  enum Kind: String, Sendable { case alert, confirm, prompt, beforeunload }
  var id: String
  var kind: Kind
  var message: String
  var defaultPrompt: String
  var frameOrigin: String
  var duringAgent: Bool
  var openedMs: Int

  init?(json: JSON) {
    guard let f = ShellFields(json), let id = f.id("dialog_id"), let kind = f.oneOf("kind", Kind.self),
      let message = f.string("message"), let prompt = f.string("default_prompt"),
      let origin = f.string("frame_origin"), let agent = f.bool("during_agent"), let opened = f.count("opened_ms")
    else { return nil }
    self.id = id
    self.kind = kind
    self.message = message
    self.defaultPrompt = prompt
    self.frameOrigin = origin
    self.duringAgent = agent
    self.openedMs = opened
  }
}

struct ShellChooser: Equatable, Sendable, Identifiable {
  var id: String
  var multiple: Bool
  var accept: [String]
  var directory: Bool
  var frameOrigin: String
  var openedMs: Int

  init?(json: JSON) {
    guard let f = ShellFields(json), let id = f.id("chooser_id"), let mode = f.string("mode"),
      mode == "single" || mode == "multiple", case .array(let rawAccept)? = f.fields["accept"],
      let directory = f.bool("directory"), let origin = f.string("frame_origin"), let opened = f.count("opened_ms")
    else { return nil }
    var accept: [String] = []
    for item in rawAccept {
      guard let value = item.string else { return nil }
      accept.append(value)
    }
    self.id = id
    self.multiple = mode == "multiple"
    self.accept = accept
    self.directory = directory
    self.frameOrigin = origin
    self.openedMs = opened
  }
}

struct ShellAuthChallenge: Equatable, Sendable, Identifiable {
  var id: String
  var origin: String
  var realm: String
  var scheme: String
  var isProxy: Bool
  var retry: Bool
  var insecure: Bool
  var openedMs: Int

  init?(json: JSON) {
    guard let f = ShellFields(json), let id = f.id("auth_id"), let origin = f.string("origin"),
      let realm = f.string("realm"), let scheme = f.string("scheme"), let proxy = f.bool("is_proxy"),
      let retry = f.bool("retry"), let insecure = f.bool("insecure"), let opened = f.count("opened_ms")
    else { return nil }
    self.id = id
    self.origin = origin
    self.realm = realm
    self.scheme = scheme
    self.isProxy = proxy
    self.retry = retry
    self.insecure = insecure
    self.openedMs = opened
  }
}

struct ShellOwner: Equatable, Sendable {
  var name: String?
  var openedByChat: String?
  var lastChat: String?

  init(name: String? = nil, openedByChat: String? = nil, lastChat: String? = nil) {
    self.name = name
    self.openedByChat = openedByChat
    self.lastChat = lastChat
  }

  init?(json: JSON) {
    guard let f = ShellFields(json), let name = f.nullableString("name"),
      let opened = f.nullableString("opened_by_chat"), let last = f.nullableString("last_chat")
    else { return nil }
    self.init(name: name, openedByChat: opened, lastChat: last)
  }
}

struct ShellTabState: Equatable, Sendable, Identifiable {
  enum Initiator: String, Sendable { case user, agent, page, unknown }
  enum AgentAccess: String, Sendable { case shared, userOnly = "user_only" }

  static let fieldKeys = [
    "url", "title", "favicon_rev", "loading", "progress", "can_go_back", "can_go_forward", "security",
    "crashed", "opener_tab_id", "initiator", "owner", "agent_access", "zoom", "agent",
  ]

  var id: String
  var url = ""
  var title = ""
  var faviconRev: Int?
  var loading = false
  var progress = 0.0
  var canGoBack = false
  var canGoForward = false
  var security = ShellSecurity()
  var crashed = false
  var openerTabID: String?
  var initiator = Initiator.unknown
  var owner = ShellOwner()
  var agentAccess = AgentAccess.shared
  var zoom = 1.0
  var agent: ShellTabAgent?
  var dialog: ShellDialog?
  var chooser: ShellChooser?
  var auth: ShellAuthChallenge?

  init(id: String) { self.id = id }

  init?(json: JSON) {
    guard let f = ShellFields(json), let id = f.id("tab_id"),
      Self.fieldKeys.allSatisfy(f.has), let dialog = f.nullable("dialog", ShellDialog.init(json:)),
      let chooser = f.nullable("chooser", ShellChooser.init(json:)),
      let auth = f.nullable("auth", ShellAuthChallenge.init(json:))
    else { return nil }
    var tab = ShellTabState(id: id)
    for key in Self.fieldKeys {
      guard let value = f.fields[key], tab.assign(key, value) else { return nil }
    }
    tab.dialog = dialog
    tab.chooser = chooser
    tab.auth = auth
    self = tab
  }

  /// Sets one patchable field from its wire value; false when the value is invalid. Unknown keys are ignored.
  mutating func assign(_ key: String, _ value: JSON) -> Bool {
    switch key {
    case "url": guard let v = value.string else { return false }; url = v
    case "title": guard let v = value.string else { return false }; title = v
    case "favicon_rev":
      if value == .null { faviconRev = nil } else {
        guard let v = BrowserWire.nonnegativeInteger(value) else { return false }
        faviconRev = v
      }
    case "loading": guard let v = value.bool else { return false }; loading = v
    case "progress": guard let v = value.double, v >= 0, v <= 1 else { return false }; progress = v
    case "can_go_back": guard let v = value.bool else { return false }; canGoBack = v
    case "can_go_forward": guard let v = value.bool else { return false }; canGoForward = v
    case "security": guard let v = ShellSecurity(json: value) else { return false }; security = v
    case "crashed": guard let v = value.bool else { return false }; crashed = v
    case "opener_tab_id":
      if value == .null { openerTabID = nil } else {
        guard let v = value.string else { return false }
        openerTabID = v
      }
    case "initiator": guard let v = value.string.flatMap(Initiator.init(rawValue:)) else { return false }; initiator = v
    case "owner": guard let v = ShellOwner(json: value) else { return false }; owner = v
    case "agent_access":
      guard let v = value.string.flatMap(AgentAccess.init(rawValue:)) else { return false }; agentAccess = v
    case "zoom": guard let v = value.double, v.isFinite, v > 0 else { return false }; zoom = v
    case "agent":
      if value == .null { agent = nil } else {
        guard let v = ShellTabAgent(json: value) else { return false }
        agent = v
      }
    default: break
    }
    return true
  }

  var displayTitle: String {
    let trimmed = title.trimmingCharacters(in: .whitespacesAndNewlines)
    if !trimmed.isEmpty { return trimmed }
    if url.isEmpty || url == "about:blank" { return "New tab" }
    return URLComponents(string: url)?.host ?? url
  }
}

/// A validated `tab_updated` patch: only known keys, each with a valid value.
struct ShellTabPatch: Equatable, Sendable {
  let fields: [String: JSON]

  init?(json: JSON) {
    guard let f = ShellFields(json) else { return nil }
    var probe = ShellTabState(id: "probe")
    var kept: [String: JSON] = [:]
    for key in ShellTabState.fieldKeys {
      guard let value = f.fields[key] else { continue }
      guard probe.assign(key, value) else { return nil }
      kept[key] = value
    }
    fields = kept
  }

  var touchesAgent: Bool { fields["agent"] != nil }

  func apply(to tab: inout ShellTabState) {
    for (key, value) in fields { _ = tab.assign(key, value) }
  }
}

struct ShellDownload: Equatable, Sendable, Identifiable {
  enum State: String, Sendable { case inProgress = "in_progress", completed, canceled, interrupted }
  enum Actor: String, Sendable { case user, agent }
  var id: String
  var tabID: String?
  var url: String
  var origin: String
  var filename: String
  var mime: String?
  var totalBytes: Int?
  var receivedBytes: Int
  var state: State
  var actor: Actor
  var startedMs: Int
  var finishedMs: Int?
  var error: String?
  var available: Bool

  init?(json: JSON) {
    guard let f = ShellFields(json), let id = f.id("download_id"), let tab = f.nullableID("tab_id"),
      let url = f.string("url"), let origin = f.string("origin"), let filename = f.string("filename"),
      let mime = f.nullableString("mime"), let total = f.nullableCount("total_bytes"),
      let received = f.count("received_bytes"), let state = f.oneOf("state", State.self),
      let actor = f.oneOf("actor", Actor.self), let started = f.count("started_ms"),
      let finished = f.nullableCount("finished_ms"), let error = f.nullableString("error"),
      let available = f.bool("available")
    else { return nil }
    self.id = id
    self.tabID = tab
    self.url = url
    self.origin = origin
    self.filename = filename
    self.mime = mime
    self.totalBytes = total
    self.receivedBytes = received
    self.state = state
    self.actor = actor
    self.startedMs = started
    self.finishedMs = finished
    self.error = error
    self.available = available
  }

  /// A local file name for saving: path separators and control characters removed, never empty.
  var safeFilename: String {
    let cleaned = filename.unicodeScalars.filter {
      !CharacterSet.controlCharacters.contains($0) && !"/\\:".unicodeScalars.contains($0)
    }
    let name = String(String.UnicodeScalarView(cleaned)).trimmingCharacters(in: .whitespaces)
    return name.isEmpty || name == "." || name == ".." ? "download" : name
  }

  var progress: Double? {
    guard let totalBytes, totalBytes > 0 else { return nil }
    return min(1, Double(receivedBytes) / Double(totalBytes))
  }
}

struct ShellFindState: Equatable, Sendable {
  var findSeq: Int
  var matches: Int
  var active: Int
  var capped: Bool

  init(findSeq: Int, matches: Int, active: Int, capped: Bool) {
    self.findSeq = findSeq
    self.matches = matches
    self.active = active
    self.capped = capped
  }

  init?(json: JSON) {
    guard let f = ShellFields(json), let seq = f.count("find_seq"), let matches = f.count("matches"),
      let active = f.count("active"), let capped = f.bool("capped")
    else { return nil }
    self.init(findSeq: seq, matches: matches, active: active, capped: capped)
  }
}

enum ShellAgentPhase: String, Sendable { case start, step, tab, end }

struct ShellAgentActivityEvent: Equatable, Sendable {
  var tabID: String
  var chatID: String
  var rootChatID: String?
  var batchID: String
  var phase: ShellAgentPhase
  var step: ShellAgentStep?
  var ok: Bool?
}

enum ShellEvent: Equatable, Sendable {
  case snapshot(tabs: [ShellTabState], downloads: [ShellDownload])
  case tabCreated(ShellTabState, openerTabID: String?, disposition: String, initiator: String)
  case tabUpdated(tabID: String, patch: ShellTabPatch)
  case tabClosed(tabID: String, reason: String)
  case agentActivity(ShellAgentActivityEvent)
  case dialogOpened(tabID: String, dialog: ShellDialog)
  case dialogClosed(tabID: String, dialogID: String, by: String)
  case chooserOpened(tabID: String, chooser: ShellChooser)
  case chooserClosed(tabID: String, chooserID: String, by: String)
  case authRequired(tabID: String, auth: ShellAuthChallenge)
  case authResolved(tabID: String, authID: String, by: String)
  case downloadUpdated(ShellDownload)
  case downloadRemoved(String)
  case findUpdated(tabID: String, find: ShellFindState)
  case runtimeChanged(String?)
  case resync
  case unknown(String)

  var isTerminal: Bool {
    switch self {
    case .runtimeChanged, .resync: return true
    default: return false
    }
  }
}

struct ShellEnvelope: Equatable, Sendable {
  var runtimeID: String?
  var epoch: Int
  var seq: Int
  var event: ShellEvent

  init(runtimeID: String?, epoch: Int, seq: Int, event: ShellEvent) {
    self.runtimeID = runtimeID
    self.epoch = epoch
    self.seq = seq
    self.event = event
  }

  /// `parseShellEnvelope`: nil for a malformed envelope, `.unknown` for an unknown event type.
  init?(json: JSON) {
    guard let f = ShellFields(json), json["v"].double == 1, let runtime = f.nullableID("runtime_id"),
      let epoch = f.count("epoch"), let seq = f.count("seq"), let type = f.id("type"),
      let event = Self.event(type, f)
    else { return nil }
    self.init(runtimeID: runtime, epoch: epoch, seq: seq, event: event)
  }

  private static let closeReasons: [String: Set<String>] = [
    "tab_closed": ["user", "agent", "page", "crashed", "unknown"],
    "dialog_closed": ["user", "agent", "page", "navigation", "timeout", "auto"],
    "file_chooser_closed": ["user", "agent", "navigation", "cancel"],
    "auth_resolved": ["user", "cancel", "timeout", "navigation", "agent"],
  ]

  private static func reason(_ type: String, _ key: String, _ f: ShellFields) -> String? {
    guard let value = f.string(key), closeReasons[type]?.contains(value) == true else { return nil }
    return value
  }

  private static func event(_ type: String, _ f: ShellFields) -> ShellEvent? {
    switch type {
    case "snapshot":
      guard case .array(let rawTabs)? = f.fields["tabs"], case .array(let rawDownloads)? = f.fields["downloads"]
      else { return nil }
      var tabs: [ShellTabState] = []
      for raw in rawTabs {
        guard let tab = ShellTabState(json: raw) else { return nil }
        tabs.append(tab)
      }
      var downloads: [ShellDownload] = []
      for raw in rawDownloads {
        guard let download = ShellDownload(json: raw) else { return nil }
        downloads.append(download)
      }
      return .snapshot(tabs: tabs, downloads: downloads)
    case "tab_created":
      guard let tab = f.fields["tab"].flatMap(ShellTabState.init(json:)), let opener = f.nullableString("opener_tab_id"),
        let disposition = f.string("disposition"), ["foreground", "background", "popup"].contains(disposition),
        let initiator = f.string("initiator"), ["user", "agent", "page"].contains(initiator)
      else { return nil }
      return .tabCreated(tab, openerTabID: opener, disposition: disposition, initiator: initiator)
    case "tab_updated":
      guard let tab = f.id("tab_id"), let patch = f.fields["patch"].flatMap(ShellTabPatch.init(json:)) else { return nil }
      return .tabUpdated(tabID: tab, patch: patch)
    case "tab_closed":
      guard let tab = f.id("tab_id"), let reason = reason(type, "reason", f) else { return nil }
      return .tabClosed(tabID: tab, reason: reason)
    case "agent_activity":
      guard let tab = f.id("tab_id"), let chat = f.id("chat_id"), let root = f.nullableString("root_chat_id"),
        let batch = f.id("batch_id"), let phase = f.oneOf("phase", ShellAgentPhase.self)
      else { return nil }
      var step: ShellAgentStep?
      if let raw = f.fields["step"] {
        guard let parsed = ShellAgentStep(json: raw) else { return nil }
        step = parsed
      }
      var ok: Bool?
      if let raw = f.fields["ok"] {
        guard let parsed = raw.bool else { return nil }
        ok = parsed
      }
      return .agentActivity(
        ShellAgentActivityEvent(
          tabID: tab, chatID: chat, rootChatID: root, batchID: batch, phase: phase, step: step, ok: ok))
    case "dialog_opened":
      guard let tab = f.id("tab_id"), let dialog = f.fields["dialog"].flatMap(ShellDialog.init(json:)) else { return nil }
      return .dialogOpened(tabID: tab, dialog: dialog)
    case "dialog_closed":
      guard let tab = f.id("tab_id"), let id = f.id("dialog_id"), let by = reason(type, "by", f) else { return nil }
      return .dialogClosed(tabID: tab, dialogID: id, by: by)
    case "file_chooser_opened":
      guard let tab = f.id("tab_id"), let chooser = f.fields["chooser"].flatMap(ShellChooser.init(json:))
      else { return nil }
      return .chooserOpened(tabID: tab, chooser: chooser)
    case "file_chooser_closed":
      guard let tab = f.id("tab_id"), let id = f.id("chooser_id"), let by = reason(type, "by", f) else { return nil }
      return .chooserClosed(tabID: tab, chooserID: id, by: by)
    case "auth_required":
      guard let tab = f.id("tab_id"), let auth = f.fields["auth"].flatMap(ShellAuthChallenge.init(json:))
      else { return nil }
      return .authRequired(tabID: tab, auth: auth)
    case "auth_resolved":
      guard let tab = f.id("tab_id"), let id = f.id("auth_id"), let by = reason(type, "by", f) else { return nil }
      return .authResolved(tabID: tab, authID: id, by: by)
    case "download_updated":
      guard let download = f.fields["download"].flatMap(ShellDownload.init(json:)) else { return nil }
      return .downloadUpdated(download)
    case "download_removed":
      guard let id = f.id("download_id") else { return nil }
      return .downloadRemoved(id)
    case "find_updated":
      guard let tab = f.id("tab_id"), let find = ShellFindState(json: .object(f.fields)) else { return nil }
      return .findUpdated(tabID: tab, find: find)
    case "runtime_changed":
      guard let runtime = f.nullableID("new_runtime_id") else { return nil }
      return .runtimeChanged(runtime)
    case "resync":
      return .resync
    default:
      return .unknown(type)
    }
  }
}

/// A failed shell request, classified like `browserShellError` / `browserShellErrorMessage`.
struct BrowserShellFailure: Error, Equatable, Sendable {
  var status: Int?
  var code: String?
  var holder: String?
  var detail: String
  var data: JSON

  static let scopeChanged = BrowserShellFailure(
    status: nil, code: "scope_changed", holder: nil, detail: "The browser engine changed; try again", data: .null)

  init(status: Int?, code: String?, holder: String?, detail: String, data: JSON) {
    self.status = status
    self.code = code
    self.holder = holder
    self.detail = detail
    self.data = data
  }

  init(_ error: Error) {
    if let failure = error as? BrowserShellFailure {
      self = failure
      return
    }
    let base = BrowserFailure(error)
    let holder = base.data["holder"].string
    self.init(
      status: base.status, code: base.code, holder: holder == "agent" || holder == "user" ? holder : nil,
      detail: base.message, data: base.data)
  }

  var isStalePrompt: Bool { code == "stale_prompt" }
  var isStaleRuntime: Bool { code == "stale_runtime" }
  var isTabGone: Bool { code == "tab_gone" || (status == 410 && code == nil) }
  var isNotImplemented: Bool { code == "not_implemented" || status == 501 }
  /// `isPromptGone`: nothing is left to answer, the event channel removes the prompt.
  var isPromptGone: Bool { isStalePrompt || isStaleRuntime || isTabGone || code == "not_found" }

  var expectedOffset: Int? {
    code == "bad_offset" ? BrowserWire.nonnegativeInteger(data["expected_offset"]) : nil
  }

  var message: String {
    if code == "tab_busy" && holder == "agent" { return "The agent is using this tab — retry" }
    if isStalePrompt { return "This prompt was already answered or closed" }
    if isStaleRuntime { return "The browser restarted; try again" }
    if isNotImplemented { return "This browser feature is not available yet" }
    return detail
  }
}
