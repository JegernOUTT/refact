import Foundation

/// State of the chat's terminal drawer (`TerminalPanel.tsx` + `useExecSession.ts`).
///
/// Sessions are created only by `newSession()`. Collapsing keeps every session running and
/// keeps `exec.list` subscribed for the tab strip; the active session's output stream is
/// attached only while the drawer is expanded and resumes from its byte cursor afterwards.
@MainActor final class TerminalController: ObservableObject {
  static let defaultRows = 24
  static let defaultCols = 80
  static let minHeight: Double = 140
  static let maxHeight: Double = 640
  /// Screens kept for sessions that are not on screen; older ones are dropped and replayed.
  static let maxScreens = 8

  enum ListState: Equatable {
    case idle, loading, ready
    case failed(String)
  }

  let chatID: String
  @Published private(set) var tabs = TerminalTabs()
  @Published private(set) var listState = ListState.idle
  @Published private(set) var expanded = false
  @Published private(set) var spawning = false
  /// Terminal access refused for this account or by daemon policy.
  @Published private(set) var disabledReason: String?
  /// Dismissible command failure (spawn, stdin, resize, kill).
  @Published var error: String?
  /// Problem with the active session's output stream.
  @Published private(set) var sessionError: String?
  /// Last session that ended while visible, shown as a dismissible notice.
  @Published var notice: String?
  /// Bumped whenever the visible screen changes.
  @Published private(set) var revision = 0
  @Published var height: Double = 260

  private let commands: TerminalCommands
  private let feed: TerminalFeed
  private var screens: [String: TerminalScreen] = [:]
  private var replays: [String: TerminalReplay] = [:]
  private var screenOrder: [String] = []
  private var cursors: [String: (mode: TerminalOutputMode, next: Int)] = [:]
  private var started: Set<String> = []
  private var admitted: Set<String> = []
  private var closedForWrite: Set<String> = []
  private var resetPending: Set<String> = []
  private var listTask: Task<Void, Never>?
  private var processTask: Task<Void, Never>?
  private(set) var attachedID: String?
  private var generation = 0
  private var pendingInput: [String: String] = [:]
  private var sending: Set<String> = []
  private var synced: [String: [Int]] = [:]
  private var wantedSize: [Int]?
  private var resizing = false
  private(set) var lastFitted: [Int]?
  private nonisolated let lifetime = TerminalLifetime()

  init(chatID: String, commands: TerminalCommands, feed: TerminalFeed) {
    self.chatID = chatID
    self.commands = commands
    self.feed = feed
  }

  convenience init(api: APIClient, bus: EventBus, chatID: String) {
    self.init(chatID: chatID, commands: TerminalAPI(api: api), feed: TerminalBusFeed(bus: bus))
  }

  deinit { lifetime.cancelAll() }

  // MARK: Derived state

  var active: TerminalTab? { tabs.active }
  var activeScreen: TerminalScreen? { tabs.activeID.flatMap { screens[$0] } }
  var connecting: Bool {
    guard let id = attachedID else { return false }
    return !admitted.contains(id) && sessionError == nil
  }

  /// Keystrokes reach the active process (`canSend`): a running PTY whose output stream was
  /// admitted and whose commands were not refused.
  var writable: Bool {
    guard let tab = tabs.active, tab.tty, !tab.status.isFinished, attachedID == tab.id else {
      return false
    }
    return admitted.contains(tab.id) && !closedForWrite.contains(tab.id) && disabledReason == nil
  }

  func screen(_ id: String) -> TerminalScreen? { screens[id] }

  /// Raw output retained for the emulator view of a session.
  func replay(_ id: String) -> TerminalReplay? { replays[id] }
  var activeReplay: TerminalReplay? { tabs.activeID.flatMap { replays[$0] } }

  /// A new emulator page appeared: it must receive the PTY size again.
  func emulatorAttached() {
    if let id = tabs.activeID { synced[id] = nil }
    syncSize()
  }

  // MARK: Lifecycle

  func start() {
    guard listTask == nil, disabledReason == nil else { return }
    listState = .loading
    generation += 1
    let generation = generation
    let stream = feed.list(chatID: chatID)
    listTask = lifetime.track(Task { [weak self] in
      do {
        for try await event in stream {
          guard let self, self.generation == generation else { return }
          self.handleList(event)
        }
      } catch is CancellationError {
      } catch {
        guard let self, self.generation == generation else { return }
        self.listFailed(error)
      }
    })
  }

  func stop() {
    generation += 1
    listTask?.cancel()
    listTask = nil
    detach()
    if case .loading = listState { listState = .idle }
  }

  /// Retries after a list failure or a policy refusal (`Try again`).
  func retry() {
    disabledReason = nil
    sessionError = nil
    if listTask == nil || listState != .ready {
      listTask?.cancel()
      listTask = nil
      start()
    } else {
      feed.refreshList(chatID: chatID)
    }
    if let id = attachedID { requestReset(id) } else { reconcile() }
  }

  // MARK: Drawer

  func setExpanded(_ open: Bool) {
    expanded = open
    reconcile()
  }

  func toggle() { setExpanded(!expanded) }

  /// Tab press: the active tab of an open drawer collapses it, any other tab opens and focuses.
  func select(_ id: String) {
    if expanded && id == tabs.activeID { return setExpanded(false) }
    tabs.activate(id)
    setExpanded(true)
  }

  func setHeight(_ value: Double) {
    height = min(max(value, Self.minHeight), Self.maxHeight)
  }

  // MARK: Sessions

  /// The only place a terminal process is created.
  func newSession() async {
    guard !spawning, disabledReason == nil else { return }
    setExpanded(true)
    spawning = true
    error = nil
    defer { spawning = false }
    do {
      let size = lastFitted ?? [Self.defaultRows, Self.defaultCols]
      let spawned = try await commands.spawn(chatID: chatID, rows: size[0], cols: size[1])
      tabs.added(
        TerminalTab(id: spawned.id, commandPreview: spawned.commandPreview, status: spawned.status, tty: true))
      reconcile()
    } catch is CancellationError {
    } catch {
      let failure = TerminalFailure.from(error)
      if failure.status == 403, failure.message == "chat worktree is unavailable" {
        self.error = "This chat’s worktree is unavailable. Check the checkout in Chat settings before starting a terminal."
      } else if failure.status == 403 {
        disabledReason = Self.policyMessage
        reconcile()
      } else {
        self.error = failure.message
      }
    }
  }

  static let policyMessage =
    "Terminal access is disabled by the daemon or REFACT_DISABLE_EXEC_HTTP policy. Enable exec HTTP access and try again."

  /// Stops a running session (the view confirms first) and closes its tab.
  func close(_ id: String) async {
    guard let tab = tabs.tabs.first(where: { $0.id == id }) else { return }
    error = nil
    do {
      if !tab.status.isFinished { try await commands.kill(processID: id, chatID: chatID) }
      tabs.removed(id)
      forget(id)
      reconcile()
    } catch is CancellationError {
    } catch {
      self.error = TerminalFailure.from(error).message
    }
  }

  // MARK: Input

  /// Queues raw characters for the active process; order is preserved per process.
  @discardableResult func send(_ chars: String) -> Bool {
    guard !chars.isEmpty, writable, let id = tabs.activeID else { return false }
    pendingInput[id, default: ""] += chars
    flush(id)
    return true
  }

  /// Sends one composed line followed by Return (PTYs expect `CR`).
  @discardableResult func submit(_ line: String) -> Bool { send(line + "\r") }

  /// Ctrl-C: interrupts the foreground program without closing the session.
  @discardableResult func interrupt() -> Bool { send("\u{03}") }

  private func flush(_ id: String) {
    guard !sending.contains(id) else { return }
    sending.insert(id)
    Task { [weak self] in
      while let self, let chars = self.pendingInput.removeValue(forKey: id), !chars.isEmpty {
        guard self.canWrite(id) else { break }
        do {
          try await self.commands.write(processID: id, chatID: self.chatID, chars: chars)
        } catch {
          self.commandFailed(id, error)
          self.pendingInput[id] = nil
          break
        }
      }
      self?.sending.remove(id)
    }
  }

  private func canWrite(_ id: String) -> Bool {
    guard let tab = tabs.tabs.first(where: { $0.id == id }) else { return false }
    return tab.tty && !tab.status.isFinished && admitted.contains(id) && !closedForWrite.contains(id)
  }

  // MARK: Resize

  /// Reports the fitted grid of the visible terminal; the PTY follows when it changed.
  func resize(rows: Int, cols: Int) {
    guard rows > 0, cols > 0 else { return }
    lastFitted = [rows, cols]
    wantedSize = [rows, cols]
    syncSize()
  }

  private func syncSize() {
    guard !resizing, let size = wantedSize, let id = tabs.activeID, writable,
      synced[id] != size
    else { return }
    resizing = true
    Task { [weak self] in
      guard let self else { return }
      do {
        try await self.commands.resize(processID: id, chatID: self.chatID, rows: size[0], cols: size[1])
        self.synced[id] = size
      } catch {
        self.commandFailed(id, error)
      }
      self.resizing = false
      if self.wantedSize != size || self.tabs.activeID != id { self.syncSize() }
    }
  }

  private func commandFailed(_ id: String, _ error: Error) {
    if error is CancellationError { return }
    let failure = TerminalFailure.from(error)
    if failure.closesSession {
      closedForWrite.insert(id)
      bump()
    }
    self.error = failure.message
  }

  // MARK: exec.list

  private func handleList(_ event: BusEvent) {
    switch event.type {
    case "snapshot", "delta":
      guard let processes = TerminalWire.list(event.payload) else {
        if event.type == "delta" {
          feed.refreshList(chatID: chatID)
        } else {
          listState = .failed("Invalid terminal sessions snapshot")
        }
        return
      }
      listState = .ready
      tabs.reattached(processes.map(TerminalTab.init))
      prune()
      reconcile()
    case "unavailable":
      listState = .failed(event.payload["message"].string ?? "Terminal sessions are unavailable.")
    case "reset", "refreshing":
      if listState != .ready { listState = .loading }
    default:
      break
    }
  }

  private func listFailed(_ error: Error) {
    listTask = nil
    if let denied = error as? BusDenied {
      disabledReason = denied.errorDescription ?? "Your account cannot use the terminal."
      listState = .idle
      reconcile()
    } else {
      listState = .failed(error.localizedDescription)
    }
  }

  // MARK: exec.process

  /// Attaches the output stream of the active session while expanded; detaches otherwise.
  private func reconcile() {
    let desired = expanded && disabledReason == nil ? tabs.activeID : nil
    if desired != attachedID {
      detach()
      if let desired { attach(desired) }
    }
    syncSize()
    bump()
  }

  private func detach() {
    processTask?.cancel()
    processTask = nil
    if let id = attachedID {
      admitted.remove(id)
      resetPending.remove(id)
    }
    attachedID = nil
    sessionError = nil
  }

  private func attach(_ id: String) {
    attachedID = id
    sessionError = nil
    resetPending.remove(id)
    let mode: TerminalOutputMode = tabs.tabs.first { $0.id == id }?.tty == false ? .transcript : .raw
    let stream = feed.process(chatID: chatID, processID: id, mode: mode)
    processTask = lifetime.track(Task { [weak self] in
      do {
        for try await event in stream {
          guard let self, self.attachedID == id else { return }
          self.handleProcess(id, mode, event)
        }
      } catch is CancellationError {
      } catch {
        guard let self, self.attachedID == id else { return }
        self.admitted.remove(id)
        self.sessionError =
          (error as? BusDenied)?.errorDescription ?? error.localizedDescription
        self.bump()
      }
    })
  }

  private func requestReset(_ id: String) {
    guard !resetPending.contains(id), let tab = tabs.tabs.first(where: { $0.id == id }) else { return }
    resetPending.insert(id)
    feed.refreshProcess(chatID: chatID, processID: id, mode: tab.tty ? .raw : .transcript)
  }

  private func handleProcess(_ id: String, _ requested: TerminalOutputMode, _ event: BusEvent) {
    let payload = event.payload
    switch event.type {
    case "unavailable":
      admitted.remove(id)
      let code = payload["code"].string.map { " (\($0))" } ?? ""
      sessionError = "Process output unavailable\(code)"
    case "snapshot":
      snapshot(id, payload)
    case "delta":
      guard cursors[id] != nil, admitted.contains(id), !resetPending.contains(id) else {
        return requestReset(id)
      }
      delta(id, payload)
    default:
      return
    }
    bump()
  }

  private func snapshot(_ id: String, _ payload: JSON) {
    let process = payload["process"]
    guard let row = TerminalProcess.parse(process), row.id == id, let command = process["command"].string,
      let output = TerminalWire.output(payload["output"])
    else {
      sessionError = "Invalid process snapshot"
      return
    }
    let known = cursors[id].flatMap { $0.mode == output.mode ? $0.next : nil }
    let cursor = max(known ?? output.start, output.start)
    guard let chunks = TerminalWire.apply(output.mode, cursor: cursor, output.chunks, next: output.next)
    else {
      sessionError = "Invalid process output offsets"
      return
    }
    var screen = screens[id] ?? TerminalScreen()
    var replay = replays[id] ?? TerminalReplay()
    if let known, known < output.start {
      screen.notice(Self.trimmedNotice)
      replay.append(Self.dimNotice(Self.trimmedNotice))
    }
    cursors[id] = (output.mode, max(cursor, output.next))
    resetPending.remove(id)
    admitted.insert(id)
    sessionError = nil
    if !started.contains(id) {
      started.insert(id)
      if known == nil && output.start > 0 {
        screen.notice(Self.trimmedNotice)
        replay.append(Self.dimNotice(Self.trimmedNotice))
      }
      screen.write(TerminalWire.commandHeader(command))
      replay.append(Self.dimHeader(command))
    }
    for chunk in chunks {
      screen.write(chunk.text)
      replay.append(chunk.text)
    }
    store(id, screen, replay)
    status(id, row)
  }

  private func delta(_ id: String, _ payload: JSON) {
    if payload["type"].string == "status", let row = TerminalProcess.parse(payload["process"]), row.id == id {
      return status(id, row)
    }
    guard payload["type"].string == "output", let current = cursors[id],
      let next = TerminalWire.counter(payload["next"]), let incoming = TerminalWire.chunks(payload["chunks"])
    else {
      sessionError = "Invalid process update"
      return
    }
    guard let chunks = TerminalWire.apply(current.mode, cursor: current.next, incoming, next: next) else {
      return requestReset(id)
    }
    cursors[id] = (current.mode, max(current.next, next))
    var screen = screens[id] ?? TerminalScreen()
    var replay = replays[id] ?? TerminalReplay()
    for chunk in chunks {
      screen.write(chunk.text)
      replay.append(chunk.text)
    }
    store(id, screen, replay)
  }

  static let trimmedNotice = "[earlier output was trimmed by the server]"
  static func dimNotice(_ text: String) -> String { "\r\n\u{1b}[2m\(text)\u{1b}[22m\r\n" }

  /// The web header: the escaped command line dimmed (`commandHeader` in `useExecSession.ts`).
  static func dimHeader(_ command: String) -> String {
    let header = TerminalWire.commandHeader(command).unicodeScalars.dropLast(2)
    return "\u{1b}[2m" + String(String.UnicodeScalarView(header)) + "\u{1b}[22m\r\n"
  }

  private func status(_ id: String, _ row: TerminalProcess) {
    if row.status.isFinished {
      let label = tabs.tabs.first { $0.id == id }?.title ?? String(id.prefix(8))
      notice = "\(label): \(TerminalWire.exitNotice(row.status, exitCode: row.exitCode))"
      tabs.statusChanged(id, row.status)
      forget(id)
      reconcile()
    } else {
      tabs.statusChanged(id, row.status)
      syncSize()
    }
  }

  // MARK: Screens

  private func store(_ id: String, _ screen: TerminalScreen, _ replay: TerminalReplay) {
    screens[id] = screen
    replays[id] = replay
    screenOrder.removeAll { $0 == id }
    screenOrder.append(id)
    while screenOrder.count > Self.maxScreens {
      let old = screenOrder.removeFirst()
      if old == attachedID {
        screenOrder.append(old)
        continue
      }
      dropScreen(old)
    }
  }

  /// A dropped screen restarts from the server's retained output on the next attach.
  private func dropScreen(_ id: String) {
    screens[id] = nil
    replays[id] = nil
    cursors[id] = nil
    started.remove(id)
  }

  private func forget(_ id: String) {
    dropScreen(id)
    screenOrder.removeAll { $0 == id }
    admitted.remove(id)
    closedForWrite.remove(id)
    resetPending.remove(id)
    pendingInput[id] = nil
    synced[id] = nil
  }

  private func prune() {
    let live = Set(tabs.tabs.map(\.id))
    for id in Set(screens.keys).union(cursors.keys) where !live.contains(id) { forget(id) }
  }

  private func bump() { revision &+= 1 }
}

/// Cancels the controller's stream tasks when it is released without `stop()`, so bus
/// subscriptions never outlive the drawer.
final class TerminalLifetime: @unchecked Sendable {
  private let lock = NSLock()
  private var tasks: [Task<Void, Never>] = []

  func track(_ task: Task<Void, Never>) -> Task<Void, Never> {
    lock.lock()
    tasks.removeAll { $0.isCancelled }
    tasks.append(task)
    lock.unlock()
    return task
  }

  func cancelAll() {
    lock.lock()
    let all = tasks
    tasks = []
    lock.unlock()
    for task in all { task.cancel() }
  }
}
