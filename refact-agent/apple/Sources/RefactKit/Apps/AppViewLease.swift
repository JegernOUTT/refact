import Foundation

/// View registration lease for one app surface, mirroring the admission and
/// restore rules in AppSurface.tsx. Pure state so it can be tested without a bus.
///
/// - The engine only registers a view while the `apps.views` interest for its
///   exact variant is live, so registration waits for the first snapshot.
/// - A snapshot without this view's row after a new epoch (first frame, bus reset),
///   after the row existed, or while suspended starts a new admission.
/// - Late registration responses from an older admission are ignored.
struct AppViewLease: Equatable {
  enum Step: Equatable {
    case none
    case admit(Int)
    case restore
  }

  private(set) var newEpoch = true
  private(set) var rowGeneration: String?
  private(set) var suspended = false
  private(set) var fresh = false
  private(set) var admission = 0
  private(set) var identity: AppViewIdentity?
  private(set) var lastRegisteredGeneration: String?
  private(set) var registered = false
  var replacementNeedsState = false

  static func row(in projection: AppViewsProjection, viewID: String, appID: String, revision: String)
    -> AppViewRow?
  {
    projection.views.first { $0.viewID == viewID && $0.appID == appID && $0.revision == revision }
  }

  mutating func snapshot(row: AppViewRow?) -> Step {
    let epoch = newEpoch
    newEpoch = false
    if row == nil && (epoch || rowGeneration != nil || suspended) {
      rowGeneration = nil
      suspended = false
      fresh = true
      identity = nil
      admission += 1
      return .admit(admission)
    }
    rowGeneration = row?.generation
    fresh = true
    return .restore
  }

  /// Bus is reconnecting: keep identity but stop using it until a fresh snapshot.
  mutating func reconnecting() {
    suspended = true
    fresh = false
  }

  /// The topic was dropped (`unavailable`): the identity is gone.
  mutating func unavailable() {
    suspended = true
    fresh = false
    identity = nil
    admission += 1
  }

  /// Bus identity or connection changed: treat the next snapshot as a new epoch.
  mutating func reset() {
    newEpoch = true
    suspended = true
    fresh = false
  }

  /// Accepts a registration only for the current admission.
  mutating func accept(_ registered: AppViewIdentity, admission: Int) -> Bool {
    guard admission == self.admission else { return false }
    identity = registered
    return true
  }

  /// `restoreLease`: activates the identity when connected and fresh.
  mutating func restore(connected: Bool) -> Bool {
    guard let identity, connected, fresh, !(suspended && rowGeneration != identity.generation)
    else { return false }
    suspended = false
    if lastRegisteredGeneration != identity.generation {
      replacementNeedsState = lastRegisteredGeneration != nil
      lastRegisteredGeneration = identity.generation
    }
    registered = true
    return true
  }

  func active(connected: Bool) -> AppViewIdentity? {
    connected && !suspended ? identity : nil
  }
}

/// Source envelope ordering per source id (deliverSource in AppSurface.tsx).
struct AppSourceVersions {
  private var versions: [String: (generation: String, seq: Double)] = [:]

  /// Returns true when the envelope is new for this app and should be delivered.
  mutating func accept(_ value: JSON, appID: String) -> Bool {
    guard value.appsIsObject, value["app_id"].string == appID, let source = value["source_id"].string,
      value["channel"].string != nil, let generation = value["generation"].string,
      let seq = value["seq"].double
    else { return false }
    if let previous = versions[source], previous.generation == generation, previous.seq >= seq {
      return false
    }
    versions[source] = (generation, seq)
    return true
  }
}
