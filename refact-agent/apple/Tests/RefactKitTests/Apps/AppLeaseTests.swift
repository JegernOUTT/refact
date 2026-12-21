import Foundation
import Testing

@testable import RefactKit

private let identity = AppViewIdentity(viewID: "v", viewToken: "t", generation: "g1", revision: "r")
private let row = AppViewRow(viewID: "v", appID: "a", generation: "g1", revision: "r")

/// Runs the registration steps of a fresh lease and returns it active.
private func activeLease() -> AppViewLease {
  var lease = AppViewLease()
  _ = lease.snapshot(row: nil)
  _ = lease.accept(identity, admission: 1)
  _ = lease.restore(connected: true)
  return lease
}

@Suite struct AppViewLeaseTests {
  @Test func firstSnapshotAdmitsThenRegistrationActivates() {
    var lease = AppViewLease()
    let step = lease.snapshot(row: nil)
    let before = lease.active(connected: true)
    let accepted = lease.accept(identity, admission: 1)
    let restored = lease.restore(connected: true)
    #expect(step == .admit(1))
    #expect(before == nil)
    #expect(accepted)
    #expect(restored)
    #expect(lease.registered)
    #expect(!lease.replacementNeedsState)
    #expect(lease.active(connected: true) == identity)
    #expect(lease.active(connected: false) == nil)

    // A same-epoch snapshot without the row yet does not start another admission.
    var waiting = AppViewLease()
    _ = waiting.snapshot(row: nil)
    let again = waiting.snapshot(row: nil)
    #expect(again == .restore)
  }

  @Test func staleRegistrationsAreIgnored() {
    var lease = AppViewLease()
    _ = lease.snapshot(row: nil)
    lease.unavailable()
    let accepted = lease.accept(identity, admission: 1)
    let step = lease.snapshot(row: nil)
    #expect(!accepted)
    #expect(step == .admit(3))
  }

  @Test func restoreRequiresConnection() {
    var lease = AppViewLease()
    _ = lease.snapshot(row: nil)
    _ = lease.accept(identity, admission: 1)
    let offline = lease.restore(connected: false)
    let online = lease.restore(connected: true)
    #expect(!offline)
    #expect(online)
  }

  @Test func reconnectSuspendsUntilAFreshMatchingSnapshot() {
    var lease = activeLease()
    let first = lease.snapshot(row: row)
    lease.reconnecting()
    let suspended = lease.active(connected: true)
    let early = lease.restore(connected: true)
    let next = lease.snapshot(row: row)
    let restored = lease.restore(connected: true)
    #expect(first == .restore)
    #expect(suspended == nil)
    #expect(!early)
    #expect(next == .restore)
    #expect(restored)
    #expect(lease.active(connected: true) == identity)
  }

  @Test func lostRowReadmitsAndFlagsStateRefreshForTheReplacement() {
    var lease = activeLease()
    _ = lease.snapshot(row: row)
    let step = lease.snapshot(row: nil)
    let replacement = AppViewIdentity(viewID: "v", viewToken: "t2", generation: "g2", revision: "r")
    let accepted = lease.accept(replacement, admission: 2)
    let restored = lease.restore(connected: true)
    #expect(step == .admit(2))
    #expect(accepted)
    #expect(restored)
    #expect(lease.replacementNeedsState)
  }

  @Test func transientUnavailableThenSnapshotRecovers() {
    var lease = AppViewLease()
    lease.unavailable()
    let step = lease.snapshot(row: nil)
    let accepted = lease.accept(identity, admission: 2)
    let restored = lease.restore(connected: true)
    lease.reset()
    let afterReset = lease.active(connected: true)
    let next = lease.snapshot(row: row)
    let recovered = lease.restore(connected: true)
    #expect(step == .admit(2))
    #expect(accepted)
    #expect(restored)
    #expect(afterReset == nil)
    #expect(next == .restore)
    #expect(recovered)
  }

  @Test func rowLookupMatchesViewAppAndRevision() {
    let projection = AppViewsProjection(
      views: [AppViewRow(viewID: "v", appID: "a", generation: "g", revision: "old"), row],
      events: [], sources: [])
    #expect(AppViewLease.row(in: projection, viewID: "v", appID: "a", revision: "r") == row)
    #expect(AppViewLease.row(in: projection, viewID: "v", appID: "b", revision: "r") == nil)
  }
}

@Suite struct AppCapturePolicyTests {
  @Test func neverUploadUnredactedWebViewPixels() {
    let reply = AppCapturePolicy.decline(request: "r", credentials: ["view_id": .string("v")])
    #expect(reply["action"] == .string("capture_response"))
    #expect(reply["view_id"] == .string("v"))
    #expect(reply["request_id"] == .string("r"))
    #expect(reply["data_url"] == .null)
    #expect(reply["error"]?.string?.contains("redaction") == true)
    #expect(reply["metadata"] == nil)
  }
}
