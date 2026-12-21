import Combine
import Foundation

/// One row of the daemon's `daemon.projects` bus topic: the stored `ProjectEntry` plus the
/// optional `workspace_busy` lease fact (`refact-app/src/daemon/projects.rs` `ProjectView`).
struct DaemonProject: Identifiable, Hashable, Sendable {
  let id: String
  let slug: String
  let root: String
  let pinned: Bool
  let suspended: Bool
  let lastActive: Date?
  let busy: Bool

  var title: String { slug.isEmpty ? id : slug }

  init?(_ row: JSON) {
    guard let id = row["id"].string, id.wholeMatch(of: #/[A-Za-z0-9_-]+/#) != nil else { return nil }
    self.id = id
    slug = row["slug"].string ?? ""
    root = row["root"].string ?? ""
    pinned = row["pinned"].bool ?? false
    suspended = row["automation_suspended"].bool ?? false
    lastActive = row["last_active_ms"].double.flatMap {
      $0 > 0 ? Date(timeIntervalSince1970: $0 / 1000) : nil
    }
    busy = row["workspace_busy"] != .null
  }

  /// Rows ordered like the web picker: most recently active first, then by name. Returns `nil`
  /// when the payload is not a row list. Rows whose id cannot form a `/p/{id}/` URL are dropped.
  static func rows(_ payload: JSON) -> [DaemonProject]? {
    guard case .array(let items) = payload else { return nil }
    var seen = Set<String>()
    return items.compactMap(DaemonProject.init).filter { seen.insert($0.id).inserted }.sorted {
      let a = $0.lastActive ?? .distantPast
      let b = $1.lastActive ?? .distantPast
      if a != b { return a > b }
      return $0.title.localizedStandardCompare($1.title) == .orderedAscending
    }
  }
}

/// What the project list shows. Pure so the bus record handling can be tested without a daemon.
struct DaemonProjectsState: Equatable {
  enum Phase: Equatable {
    case loading
    case ready
    case unavailable(String)
    case denied(code: String, message: String)
    /// `/daemon/v1/event-bus` answered 404: the root is a standalone engine (or not Refact).
    case notDaemon
    case failed(String)
  }

  var projects: [DaemonProject] = []
  var phase: Phase = .loading
  var stale = false

  /// How a terminal bus error reads in the picker (`Bus/EventBus.swift` semantics): an open
  /// answered 404 means there is no daemon bus at this root; 401/403 on open is a credential
  /// problem; a 403 for the topic is a per-account denial. `nil` for cancellation.
  static func phase(for error: Error) -> Phase? {
    switch error {
    case is CancellationError:
      return nil
    case let denied as BusDenied:
      return .denied(code: denied.code, message: denied.localizedDescription)
    case let failure as BusFailure where failure.status == 404:
      return .notDaemon
    case let failure as BusFailure where failure.isAccessLost:
      return .denied(
        code: failure.status == 403 ? "forbidden" : "unauthorized", message: failure.message)
    case let failure as BusFailure where failure.code == "unsupported_protocol" && failure.status == nil:
      return .failed("This address didn’t answer like a Refact server.")
    default:
      return .failed(error.localizedDescription)
    }
  }

  /// Applies one `EventBus` record for `daemon.projects`. Returns `true` when the topic must be
  /// re-requested because a record could not be applied.
  mutating func apply(type: String, payload: JSON) -> Bool {
    switch type {
    case "snapshot", "delta":
      // The daemon replaces this topic whole (`hub.replace`), so a row list is authoritative.
      guard let rows = DaemonProject.rows(payload) else {
        stale = true
        return true
      }
      projects = rows
      phase = .ready
      stale = false
    case "refreshing":
      stale = true
    case "reset":
      self = DaemonProjectsState()
    case "unavailable":
      projects = []
      stale = false
      phase = .unavailable(
        payload["message"].string ?? payload["code"].string
          ?? "The daemon can’t list projects right now.")
    default:
      break
    }
    return false
  }
}

/// Lists a daemon root's projects over the daemon event bus.
@MainActor
final class DaemonProjectsModel: ObservableObject {
  typealias Phase = DaemonProjectsState.Phase
  static let topic = "daemon.projects"

  let api: APIClient
  @Published private(set) var state = DaemonProjectsState()
  @Published private(set) var attempt = 0
  /// The bus could not reach the daemon and is retrying with backoff (network or TLS failure).
  @Published private(set) var reconnecting = false

  var projects: [DaemonProject] { state.projects }
  var phase: Phase { state.phase }
  var stale: Bool { state.stale }

  init(api: APIClient) { self.api = api }

  func retry() { attempt += 1 }

  /// Runs until cancelled or the bus ends. Restart by calling again (the view keys it on `attempt`).
  func run() async {
    state = DaemonProjectsState()
    reconnecting = false
    let bus = EventBus(api: api, daemon: true)
    let watch = bus.$status.sink { [weak self] status in
      self?.reconnecting = status == "reconnecting"
    }
    defer {
      watch.cancel()
      bus.stop()
      reconnecting = false
    }
    do {
      for try await event in bus.events(Self.topic) {
        if state.apply(type: event.type, payload: event.payload) { bus.refresh(Self.topic) }
      }
      if !Task.isCancelled { end(.failed("The daemon closed the connection.")) }
    } catch {
      guard !Task.isCancelled, let phase = DaemonProjectsState.phase(for: error) else { return }
      end(phase)
    }
  }

  private func end(_ phase: Phase) {
    state = DaemonProjectsState(projects: [], phase: phase, stale: false)
  }
}
