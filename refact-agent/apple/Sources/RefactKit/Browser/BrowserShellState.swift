import Foundation

struct ShellAgentActivity: Equatable, Sendable {
  var chatID: String
  var rootChatID: String?
  var batchID: String
  var phase: ShellAgentPhase
  var step: ShellAgentStep?
  var ok: Bool?
  var seq: Int

  init(chatID: String, rootChatID: String?, batchID: String, phase: ShellAgentPhase, step: ShellAgentStep?, ok: Bool?, seq: Int) {
    self.chatID = chatID
    self.rootChatID = rootChatID
    self.batchID = batchID
    self.phase = phase
    self.step = step
    self.ok = ok
    self.seq = seq
  }

  init?(tab: ShellTabState, seq: Int) {
    guard let agent = tab.agent else { return nil }
    self.init(
      chatID: agent.chatID, rootChatID: agent.rootChatID, batchID: agent.batchID,
      phase: agent.step == nil ? .start : .step, step: agent.step, ok: nil, seq: seq)
  }

  func follows(chat: String) -> Bool { chatID == chat || rootChatID == chat }
}

struct ShellAgentTarget: Equatable, Sendable {
  var tabID: String
  var activity: ShellAgentActivity
}

struct ShellRuntimeState: Equatable, Sendable {
  var runtimeID: String
  var tabs: [String: ShellTabState] = [:]
  var tabIDs: [String] = []
  var downloads: [String: ShellDownload] = [:]
  var activity: [String: ShellAgentActivity] = [:]
  var find: [String: ShellFindState] = [:]

  var orderedTabs: [ShellTabState] { tabIDs.compactMap { tabs[$0] } }
  var orderedDownloads: [ShellDownload] {
    downloads.values.sorted { ($0.startedMs, $0.id) > ($1.startedMs, $1.id) }
  }

  mutating func forget(_ tabID: String) {
    tabs[tabID] = nil
    activity[tabID] = nil
    find[tabID] = nil
    tabIDs.removeAll { $0 == tabID }
  }

  mutating func reconcileActivity(_ tab: ShellTabState, seq: Int) {
    let current = activity[tab.id]
    guard tab.agent != nil else {
      if let current, current.phase != .end { activity[tab.id] = nil }
      return
    }
    if current == nil || current?.phase == .end || current?.batchID != tab.agent?.batchID {
      activity[tab.id] = ShellAgentActivity(tab: tab, seq: seq)
    }
  }

  mutating func mergeFind(_ tabID: String, _ next: ShellFindState) {
    if let current = find[tabID], next.findSeq < current.findSeq { return }
    find[tabID] = next
  }

  /// `selectAgentTargets`: batches still working, each at the tab it acted on last, oldest move first.
  var agentTargets: [ShellAgentTarget] {
    var latest: [String: ShellAgentTarget] = [:]
    for (tabID, entry) in activity {
      if let known = latest[entry.batchID], known.activity.seq >= entry.seq { continue }
      latest[entry.batchID] = ShellAgentTarget(tabID: tabID, activity: entry)
    }
    return latest.values.filter { $0.activity.phase != .end }.sorted { $0.activity.seq < $1.activity.seq }
  }
}

struct ShellPosition: Equatable, Sendable {
  var runtimeID: String?
  var epoch: Int
  var seq: Int

  var resumeBody: JSON {
    guard let runtimeID else { return .object([:]) }
    return .object([
      "resume": .object([
        "runtime_id": .string(runtimeID), "epoch": .number(Double(epoch)), "seq": .number(Double(seq)),
      ])
    ])
  }
}

/// The shell projection of `browserShellSlice`: one snapshot plus contiguous events of one runtime history.
/// Any gap, foreign runtime or epoch, `runtime_changed` or `resync` asks for a new snapshot.
struct BrowserShellState: Equatable, Sendable {
  var runtime: ShellRuntimeState?
  var position: ShellPosition?
  var resync = false
  var awaitingSnapshot = false

  /// `selectShellResume`: where a reconnect continues, or nil when a snapshot is needed.
  var resume: ShellPosition? {
    guard let position, position.runtimeID != nil, !resync else { return nil }
    return position
  }

  func tab(runtimeID: String?, tabID: String?) -> ShellTabState? {
    guard let runtimeID, let tabID, let runtime, runtime.runtimeID == runtimeID else { return nil }
    return runtime.tabs[tabID]
  }

  func find(runtimeID: String?, tabID: String?) -> ShellFindState? {
    guard let runtimeID, let tabID, let runtime, runtime.runtimeID == runtimeID else { return nil }
    return runtime.find[tabID]
  }

  mutating func reset() { self = BrowserShellState() }

  /// Applies a batch and returns the envelopes that took effect, in order.
  @discardableResult
  mutating func apply(_ envelopes: [ShellEnvelope]) -> [ShellEnvelope] {
    var applied: [ShellEnvelope] = []
    for envelope in envelopes where apply(envelope) { applied.append(envelope) }
    return applied
  }

  private mutating func apply(_ envelope: ShellEnvelope) -> Bool {
    switch envelope.event {
    case .snapshot(let tabs, let downloads):
      applySnapshot(envelope, tabs: tabs, downloads: downloads)
      return true
    case .runtimeChanged, .resync:
      resync = true
      return false
    default: break
    }
    guard !resync, var position else { return false }
    guard envelope.runtimeID == position.runtimeID, envelope.epoch == position.epoch else {
      resync = true
      return false
    }
    if envelope.seq <= position.seq { return false }
    guard envelope.seq == position.seq + 1 else {
      resync = true
      return false
    }
    position.seq = envelope.seq
    self.position = position
    guard var runtime, runtime.runtimeID == envelope.runtimeID else { return true }
    defer { self.runtime = runtime }
    let seq = envelope.seq
    switch envelope.event {
    case .tabCreated(let tab, _, _, _):
      runtime.tabs[tab.id] = tab
      if !runtime.tabIDs.contains(tab.id) { runtime.tabIDs.append(tab.id) }
      if let current = ShellAgentActivity(tab: tab, seq: seq) { runtime.activity[tab.id] = current }
    case .tabUpdated(let tabID, let patch):
      guard var tab = runtime.tabs[tabID] else { break }
      patch.apply(to: &tab)
      runtime.tabs[tabID] = tab
      if patch.touchesAgent { runtime.reconcileActivity(tab, seq: seq) }
    case .tabClosed(let tabID, _):
      runtime.forget(tabID)
    case .agentActivity(let event):
      if event.phase == .end, let tab = runtime.tabs[event.tabID], let holder = tab.agent,
        holder.batchID != event.batchID
      {
        runtime.reconcileActivity(tab, seq: seq)
        break
      }
      runtime.activity[event.tabID] = ShellAgentActivity(
        chatID: event.chatID, rootChatID: event.rootChatID, batchID: event.batchID, phase: event.phase,
        step: event.step, ok: event.ok, seq: seq)
    case .dialogOpened(let tabID, let dialog):
      runtime.tabs[tabID]?.dialog = dialog
    case .dialogClosed(let tabID, let dialogID, _):
      if runtime.tabs[tabID]?.dialog?.id == dialogID { runtime.tabs[tabID]?.dialog = nil }
    case .chooserOpened(let tabID, let chooser):
      runtime.tabs[tabID]?.chooser = chooser
    case .chooserClosed(let tabID, let chooserID, _):
      if runtime.tabs[tabID]?.chooser?.id == chooserID { runtime.tabs[tabID]?.chooser = nil }
    case .authRequired(let tabID, let auth):
      runtime.tabs[tabID]?.auth = auth
    case .authResolved(let tabID, let authID, _):
      if runtime.tabs[tabID]?.auth?.id == authID { runtime.tabs[tabID]?.auth = nil }
    case .downloadUpdated(let download):
      runtime.downloads[download.id] = download
    case .downloadRemoved(let id):
      runtime.downloads[id] = nil
    case .findUpdated(let tabID, let find):
      runtime.mergeFind(tabID, find)
    case .snapshot, .runtimeChanged, .resync, .unknown:
      break
    }
    return true
  }

  private mutating func applySnapshot(_ envelope: ShellEnvelope, tabs: [ShellTabState], downloads: [ShellDownload]) {
    let previous = runtime?.runtimeID == envelope.runtimeID ? runtime : nil
    let sameHistory = position?.runtimeID == envelope.runtimeID && position?.epoch == envelope.epoch
    position = ShellPosition(runtimeID: envelope.runtimeID, epoch: envelope.epoch, seq: envelope.seq)
    resync = false
    awaitingSnapshot = false
    guard let runtimeID = envelope.runtimeID else {
      runtime = nil
      return
    }
    var next = ShellRuntimeState(runtimeID: runtimeID)
    for tab in tabs {
      next.tabs[tab.id] = tab
      if let current = ShellAgentActivity(tab: tab, seq: envelope.seq) { next.activity[tab.id] = current }
    }
    let kept = (previous?.tabIDs ?? []).filter { next.tabs[$0] != nil }
    var order = kept
    for tab in tabs where !order.contains(tab.id) { order.append(tab.id) }
    next.tabIDs = order
    for download in downloads { next.downloads[download.id] = download }
    if sameHistory, let previous {
      next.find = previous.find.filter { next.tabs[$0.key] != nil }
    }
    runtime = next
  }
}

/// Follow-agent policy for one native browser view (`useFollowAgent` / `placeAgentTab`): while following
/// and not paused, an agent that starts on or moves to a tab shows that tab. A tab announced before it
/// exists is remembered by batch until it is created. `chatID` limits following to one chat tree.
struct ShellAgentFollower: Equatable, Sendable {
  var enabled = false
  var pausedUntil: Date?
  var chatID: String?
  private var history: ShellPosition?
  private var waiting: [String: String] = [:]

  init(enabled: Bool = false, chatID: String? = nil) {
    self.enabled = enabled
    self.chatID = chatID
  }

  func isFollowing(at now: Date) -> Bool {
    guard enabled else { return false }
    if let pausedUntil, now < pausedUntil { return false }
    return true
  }

  mutating func pause(at now: Date) {
    guard enabled else { return }
    pausedUntil = now.addingTimeInterval(BrowserShellWire.followPauseSeconds)
  }

  /// The tab to show after a batch, if any.
  mutating func move(after applied: [ShellEnvelope], state: BrowserShellState, now: Date) -> String? {
    guard let position = state.position, position.runtimeID != nil, let runtime = state.runtime else {
      history = nil
      waiting = [:]
      return nil
    }
    if history?.runtimeID != position.runtimeID || history?.epoch != position.epoch {
      history = ShellPosition(runtimeID: position.runtimeID, epoch: position.epoch, seq: 0)
      waiting = [:]
    }
    if applied.contains(where: { if case .snapshot = $0.event { return true } else { return false } }) {
      waiting = [:]
    }
    guard !state.resync else { return nil }
    var target: String?
    for envelope in applied {
      switch envelope.event {
      case .agentActivity(let event):
        if let chatID, event.chatID != chatID && event.rootChatID != chatID { continue }
        if event.phase == .end {
          waiting[event.batchID] = nil
        } else if event.phase == .start || event.phase == .tab {
          if runtime.tabs[event.tabID] != nil {
            waiting[event.batchID] = nil
            target = event.tabID
          } else {
            waiting[event.batchID] = event.tabID
          }
        }
      case .tabCreated(let tab, _, _, _):
        if let batch = waiting.first(where: { $0.value == tab.id })?.key {
          waiting[batch] = nil
          target = tab.id
        }
      case .tabClosed(let tabID, _):
        if target == tabID { target = nil }
      default: break
      }
    }
    guard let target, runtime.tabs[target] != nil, isFollowing(at: now) else { return nil }
    return target
  }
}
