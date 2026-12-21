import Foundation

enum PaneRole: Equatable, Sendable { case owner, other, claiming }

/// Who owns a tab's pane among its viewers, mirroring `paneOwnership.ts`. Frames carry the owner's viewer
/// id and the tab's owner epoch; resize answers say whether the pane is owned elsewhere. A view that lost
/// the pane shows frames read-only until the user claims it back.
final class PaneOwnership {
  struct Header: Equatable {
    var paneOwner: Bool?
    var ownerEpoch: Int?
    var spatialInput: Bool?
    var viewport: BrowserFrameViewport
    var spatialRevision: String?
    var url: String?
  }

  typealias Qualifies = (BrowserFrameViewport) -> Bool

  private(set) var role: PaneRole = .owner
  private var claim = 0
  private var confirmed = false
  private var connection = 0
  private var confirmedAfter = 0
  private var sent = 0
  private var confirmedAt = 0
  private var issued: (id: Int, fence: String, viewport: BrowserFrameViewport, qualifies: Qualifies)?
  private var newest: Int?
  private var denied: Int?
  private let onRole: (PaneRole) -> Void
  private let onClaimConfirmed: () -> Void

  init(onRole: @escaping (PaneRole) -> Void = { _ in }, onClaimConfirmed: @escaping () -> Void = {}) {
    self.onRole = onRole
    self.onClaimConfirmed = onClaimConfirmed
  }

  private func fence(_ header: Header) -> String {
    "\(header.spatialRevision ?? "")|\(header.url ?? "")|\(header.viewport.width)|\(header.viewport.height)|\(header.viewport.deviceScaleFactor)"
  }

  private func become(_ next: PaneRole) {
    guard role != next else { return }
    role = next
    onRole(next)
  }

  private func lose() {
    claim += 1
    confirmed = false
    issued = nil
    become(.other)
  }

  private func observe(_ epoch: Int?, owned: Bool) -> Bool {
    guard let epoch else { return true }
    if !owned, denied.map({ epoch > $0 }) ?? true { denied = epoch }
    if let newest, epoch < newest { return false }
    newest = epoch
    return true
  }

  private func issue(_ header: Header, _ qualifies: @escaping Qualifies) -> Int {
    let fence = fence(header)
    if let current = issued, current.fence == fence {
      issued = (current.id, current.fence, current.viewport, qualifies)
    } else {
      if issued != nil { claim += 1 }
      issued = (claim, fence, header.viewport, qualifies)
    }
    return issued!.id
  }

  private func revoke() {
    guard issued != nil else { return }
    issued = nil
    claim += 1
  }

  func reset() {
    claim += 1
    confirmed = false
    issued = nil
    newest = nil
    denied = nil
    become(.owner)
  }

  func startClaim() -> Int? {
    guard role == .other else { return nil }
    claim += 1
    confirmed = false
    issued = nil
    become(.claiming)
    return claim
  }

  func abandonClaim() {
    if role == .claiming { lose() }
  }

  func claimAnswered(_ id: Int, ownedElsewhere: Bool, epoch: Int?) {
    guard role == .claiming, id == claim, !confirmed else { return }
    let current = observe(epoch, owned: !ownedElsewhere)
    if ownedElsewhere || !current {
      lose()
      return
    }
    confirmed = true
    confirmedAfter = connection
    confirmedAt = sent
    onClaimConfirmed()
  }

  func resizeSent() -> Int {
    sent += 1
    return sent
  }

  func resizeAnswered(ownedElsewhere: Bool, request: Int, epoch: Int?) {
    guard observe(epoch, owned: !ownedElsewhere) else { return }
    if ownedElsewhere && (role != .claiming || (confirmed && request > confirmedAt)) { lose() }
  }

  func connectionStarted() -> Int {
    connection += 1
    return connection
  }

  /// What one frame says about the pane. Returns a promotion id when the frame may hand this view the pane
  /// once it is shown (`presented`).
  func header(_ header: Header, from: Int, qualifies: @escaping Qualifies) -> Int? {
    if let owned = header.paneOwner, !observe(header.ownerEpoch, owned: owned) { return nil }
    if role == .owner {
      if header.paneOwner == false { lose() }
      return nil
    }
    let eligible =
      header.paneOwner == true && header.spatialInput != false && qualifies(header.viewport)
    if role == .other {
      if header.paneOwner == false {
        lose()
        return nil
      }
      if let denied, let epoch = header.ownerEpoch, epoch > denied, eligible {
        return issue(header, qualifies)
      }
      revoke()
      return nil
    }
    guard confirmed, from > confirmedAfter else { return nil }
    if header.paneOwner == false {
      lose()
      return nil
    }
    if eligible { return issue(header, qualifies) }
    revoke()
    return nil
  }

  /// The frame that carried promotion `id` is on screen: the view owns the pane again.
  func presented(_ id: Int, epoch: Int?) {
    guard let current = issued, current.id == id else { return }
    if let denied, epoch.map({ $0 <= denied }) ?? true { return }
    guard current.qualifies(current.viewport) else { return }
    if (role == .claiming && confirmed) || role == .other {
      issued = nil
      become(.owner)
    }
  }
}
