import Foundation
import Testing

@testable import RefactKit

/// Payloads follow `ProjectView` in refact-app/src/daemon/projects.rs (flattened `ProjectEntry`
/// plus optional `workspace_busy`), as published on `daemon.projects`.
@Suite("Daemon project list")
struct DaemonProjectTests {
  private static let alpha = String(repeating: "a1", count: 32)
  private static let beta = String(repeating: "b2", count: 32)
  private static let gamma = String(repeating: "c3", count: 32)

  private func row(
    _ id: String, slug: String, active: Double, busy: Bool = false, pinned: Bool = false
  ) -> JSON {
    var fields: [String: JSON] = [
      "id": .string(id), "slug": .string(slug), "root": .string("/work/\(slug)"),
      "pinned": .bool(pinned), "automation_suspended": .bool(false),
      "last_active_ms": .number(active),
      "settings": .object(["ast": .bool(true), "ast_max_files": .number(50000)]),
    ]
    if busy {
      fields["workspace_busy"] = .object([
        "project_id": .string(id), "root": .string("/work/\(slug)"), "holder": .string("engine"),
        "lease_path": .string("/work/\(slug)/.refact/lease"), "observed_at_ms": .number(1),
      ])
    }
    return .object(fields)
  }

  @Test func rowsParseAndSortByRecentActivity() throws {
    let payload: JSON = .array([
      row(Self.alpha, slug: "alpha", active: 1_700_000_000_000),
      row(Self.beta, slug: "beta", active: 1_800_000_000_000, busy: true, pinned: true),
      row(Self.gamma, slug: "gamma", active: 0),
    ])
    let rows = try #require(DaemonProject.rows(payload))
    #expect(rows.map(\.slug) == ["beta", "alpha", "gamma"])
    #expect(rows[0].busy)
    #expect(rows[0].pinned)
    #expect(!rows[1].busy)
    #expect(rows[1].root == "/work/alpha")
    #expect(rows[1].lastActive == Date(timeIntervalSince1970: 1_700_000_000))
    #expect(rows[2].lastActive == nil)
  }

  @Test func equalActivitySortsByName() throws {
    let rows = try #require(
      DaemonProject.rows(
        .array([
          row(Self.alpha, slug: "zeta", active: 5), row(Self.beta, slug: "Alpha", active: 5),
        ])))
    #expect(rows.map(\.slug) == ["Alpha", "zeta"])
  }

  @Test func unusableRowsAreDropped() throws {
    let rows = try #require(
      DaemonProject.rows(
        .array([
          row("../etc", slug: "bad", active: 1), row("", slug: "empty", active: 1),
          .object(["slug": .string("noid")]), .string("junk"),
          row(Self.alpha, slug: "alpha", active: 1), row(Self.alpha, slug: "dup", active: 2),
        ])))
    #expect(rows.map(\.id) == [Self.alpha])
  }

  @Test func titleFallsBackToID() throws {
    let project = try #require(DaemonProject(.object(["id": .string("p1")])))
    #expect(project.title == "p1")
    #expect(!project.pinned)
    #expect(!project.busy)
  }

  @Test func nonListPayloadIsNotRows() {
    #expect(DaemonProject.rows(.object([:])) == nil)
    #expect(DaemonProject.rows(.null) == nil)
  }

  @Test func snapshotReplacesAndMarksReady() {
    var state = DaemonProjectsState()
    let refresh = state.apply(type: "snapshot", payload: .array([row(Self.alpha, slug: "a", active: 1)]))
    #expect(!refresh)
    #expect(state.phase == .ready)
    #expect(state.projects.map(\.id) == [Self.alpha])
    _ = state.apply(type: "snapshot", payload: .array([]))
    #expect(state.projects.isEmpty)
    #expect(state.phase == .ready)
  }

  @Test func refreshingMarksStaleUntilNextSnapshot() {
    var state = DaemonProjectsState()
    _ = state.apply(type: "snapshot", payload: .array([row(Self.alpha, slug: "a", active: 1)]))
    _ = state.apply(type: "refreshing", payload: .null)
    #expect(state.stale)
    #expect(state.projects.count == 1)
    _ = state.apply(type: "snapshot", payload: .array([]))
    #expect(!state.stale)
  }

  @Test func unreadableDeltaRequestsRefresh() {
    var state = DaemonProjectsState()
    _ = state.apply(type: "snapshot", payload: .array([row(Self.alpha, slug: "a", active: 1)]))
    let refresh = state.apply(type: "delta", payload: .object(["op": .string("patch")]))
    #expect(refresh)
    #expect(state.stale)
    #expect(state.projects.count == 1)
  }

  @Test func resetDropsStateImmediately() {
    var state = DaemonProjectsState()
    _ = state.apply(type: "snapshot", payload: .array([row(Self.alpha, slug: "a", active: 1)]))
    _ = state.apply(type: "reset", payload: .null)
    #expect(state == DaemonProjectsState())
  }

  @Test func unavailableClearsRowsAndShowsServerMessage() {
    var state = DaemonProjectsState()
    _ = state.apply(type: "snapshot", payload: .array([row(Self.alpha, slug: "a", active: 1)]))
    _ = state.apply(
      type: "unavailable",
      payload: .object(["code": .string("producer_down"), "message": .string("Daemon is restarting")]))
    #expect(state.projects.isEmpty)
    #expect(state.phase == .unavailable("Daemon is restarting"))
    _ = state.apply(type: "unavailable", payload: .object(["code": .string("producer_down")]))
    #expect(state.phase == .unavailable("producer_down"))
  }

  @Test func openAnswered404MeansNoDaemonBus() {
    let failure = BusFailure(message: "unsupported", code: "unsupported_protocol", status: 404)
    #expect(DaemonProjectsState.phase(for: failure) == .notDaemon)
  }

  @Test func credentialFailuresAskForToken() {
    let missing = BusFailure(message: "expired", code: "unauthorized", status: 401)
    #expect(DaemonProjectsState.phase(for: missing) == .denied(code: "unauthorized", message: "expired"))
    let refused = BusFailure(message: "revoked", code: "unauthorized", status: 403)
    #expect(DaemonProjectsState.phase(for: refused) == .denied(code: "forbidden", message: "revoked"))
  }

  @Test func topicDenialKeepsItsCode() {
    let denied = BusDenied(topic: "daemon.projects", code: "forbidden")
    #expect(
      DaemonProjectsState.phase(for: denied)
        == .denied(code: "forbidden", message: denied.localizedDescription))
  }

  @Test func nonBusAnswersAreReportedHonestly() {
    let html = BusFailure(message: "Live updates stopped: Expected an event bus stream", code: "unsupported_protocol")
    #expect(DaemonProjectsState.phase(for: html) == .failed("This address didn’t answer like a Refact server."))
    let other = BusFailure(message: "Live updates stopped: boom", code: "x", status: 500)
    #expect(DaemonProjectsState.phase(for: other) == .failed("Live updates stopped: boom"))
    #expect(DaemonProjectsState.phase(for: CancellationError()) == nil)
  }
}
