import Foundation
import Testing

@testable import RefactKit

@MainActor final class EventBusHarness {
  let scheduler = BusManualScheduler()
  let transport = BusFakeTransport(acknowledgesFrames: true)
  let bus: EventBus
  var accessLost: [BusFailure] = []

  init(account: BusAccount? = nil, projectID: String = "test", daemon: Bool = false, verifiedProject: String? = nil) {
    bus = EventBus(
      transport: transport, account: account, projectID: projectID, daemon: daemon, verifiedProject: verifiedProject, scheduler: scheduler,
      random: { 0 })
    bus.onAccessLost = { [weak self] failure in self?.accessLost.append(failure) }
  }

  var controls: [ControlRequest] { transport.controls }
  func send(_ frame: BusFrame) { transport.stream.send(frame) }

  func settle() async {
    for _ in 0..<8 {
      scheduler.drain()
      await Task.yield()
    }
  }

  func admit(_ connection: String = "connection", instance: String = "worker", project: String = "test") async {
    await settle()
    send(BusFixtures.hello(connection, instance: instance, project: project))
    await settle()
    if let last = controls.last { send(BusFixtures.ack(last.requestID)) }
    await settle()
  }
}

@MainActor final class BusCollector {
  private(set) var events: [BusEvent] = []
  private(set) var error: Error?
  private(set) var finished = false
  private var task: Task<Void, Never>?

  init(_ stream: AsyncThrowingStream<BusEvent, Error>) {
    task = Task { @MainActor [weak self] in
      do {
        for try await event in stream { self?.events.append(event) }
      } catch {
        self?.error = error
      }
      self?.finished = true
    }
  }

  var types: [String] { events.map(\.type) }
  func cancel() { task?.cancel() }
}

@Suite("Shared event bus")
@MainActor struct EventBusTests {
  typealias F = BusFixtures
  let roots = BusFixtures.roots

  @Test func retiredModeCatalogIsNeverSubscribed() async {
    let h = EventBusHarness()
    let removed = BusCollector(h.bus.events("catalog.modes"))
    h.bus.refresh("catalog.modes")
    #expect(await busEventually(h.scheduler) { removed.finished })
    #expect(removed.error != nil && h.transport.opens == 0 && h.controls.isEmpty)
    h.bus.stop()
  }

  @Test("shares one interest between listeners and delivers snapshot before deltas")
  func sharedInterest() async {
    let h = EventBusHarness()
    let a = BusCollector(h.bus.events("workspace.roots"))
    let b = BusCollector(h.bus.events("workspace.roots"))
    await h.settle()
    #expect(h.bus.status == "connecting")
    #expect(h.controls.isEmpty)
    await h.admit()
    #expect(h.controls.count == 1)
    #expect(h.controls[0].replace == [BusInterest(key: roots)])
    #expect(h.bus.status == "connected")
    h.send(F.record(roots, "snapshot", "0", 1))
    h.send(F.record(roots, "delta", "1", 1))
    #expect(await busEventually(h.scheduler) { a.events.count == 2 && b.events.count == 2 })
    #expect(a.types == ["snapshot", "delta"])
    #expect(b.events == a.events)
    #expect(a.events.dropFirst(1).first?.payload == .object(["value": .string("1")]))
    #expect(h.transport.opens == 1)
    h.bus.stop()
  }

  @Test("gives a late subscriber a fresh server snapshot instead of a cached replay")
  func lateJoiner() async {
    let h = EventBusHarness()
    let a = BusCollector(h.bus.events("workspace.roots"))
    await h.admit()
    h.send(F.record(roots, "snapshot", "0", 1))
    h.send(F.record(roots, "delta", "1", 1))
    #expect(await busEventually(h.scheduler) { a.events.count == 2 })
    let b = BusCollector(h.bus.events("workspace.roots"))
    await h.settle()
    #expect(h.controls.last == ControlRequest(connectionID: "connection", requestID: 2, reset: [roots]))
    h.send(F.record(roots, "delta", "2", 1))
    h.send(F.ack(2))
    h.send(F.record(roots, "snapshot", "2", 2))
    h.send(F.record(roots, "delta", "3", 2))
    #expect(await busEventually(h.scheduler) { b.events.count == 2 && a.events.count == 5 })
    #expect(b.types == ["snapshot", "delta"])
    #expect(b.events.first?.payload == .object(["value": .string("2")]))
    #expect(a.types == ["snapshot", "delta", "refreshing", "snapshot", "delta"])
    #expect(a.events.dropFirst(2).first?.payload == .object(["reason": .string("late_join")]))
    h.bus.stop()
  }

  @Test("unsubscribes one consumer only and retires the key with its last consumer")
  func scopedUnsubscribe() async {
    let h = EventBusHarness()
    let a = BusCollector(h.bus.events("workspace.roots"))
    let b = BusCollector(h.bus.events("workspace.roots"))
    await h.admit()
    h.send(F.record(roots, "snapshot", "4", 1))
    #expect(await busEventually(h.scheduler) { a.events.count == 1 && b.events.count == 1 })
    a.cancel()
    #expect(await busEventually(h.scheduler) { a.finished })
    await h.settle()
    #expect(h.controls.count == 1)
    h.send(F.record(roots, "delta", "5", 1))
    #expect(await busEventually(h.scheduler) { b.events.count == 2 })
    #expect(a.events.count == 1)
    #expect(a.error == nil)
    b.cancel()
    #expect(await busEventually(h.scheduler) { h.controls.count == 2 })
    #expect(h.controls[1].replace == [])
    h.send(F.ack(2))
    let c = BusCollector(h.bus.events("workspace.roots"))
    #expect(await busEventually(h.scheduler) { h.controls.count == 3 })
    #expect(h.controls[2].replace == [BusInterest(key: roots)])
    h.send(F.ack(3))
    h.send(F.record(roots, "snapshot", "5", 3))
    #expect(await busEventually(h.scheduler) { c.events.count == 1 })
    #expect(c.types == ["snapshot"])
    h.bus.stop()
  }

  @Test("detaches when the consumer breaks out of for-await after the first page")
  func breakAfterFirstPage() async throws {
    let h = EventBusHarness()
    let page = TopicKey(topic: "history.list", scope: .project(projectID: "test", variant: "cursor-2"))
    let bus = h.bus
    let reader = Task { @MainActor () -> BusEvent? in
      for try await event in bus.events("history.list", variant: "cursor-2") { return event }
      return nil
    }
    await h.admit()
    #expect(h.controls.first?.replace == [BusInterest(key: page)])
    h.send(F.record(page, "snapshot", "1", 1, .object(["trajectories": .array([])])))
    let first = try await reader.value
    #expect(first?.type == "snapshot")
    #expect(await busEventually(h.scheduler) { h.controls.count == 2 })
    #expect(h.controls[1].replace == [])
    h.bus.stop()
  }

  @Test("scopes member subscriptions to the caller's account and refuses other topics")
  func accountScoping() async {
    let h = EventBusHarness(account: BusAccount(id: "u1", role: "user"))
    let history = BusCollector(h.bus.events("history.list"))
    let denied = BusCollector(h.bus.events("daemon.projects"))
    let foreign = BusCollector(h.bus.events("history.list", resourceID: "u2"))
    await h.admit()
    #expect(
      h.controls.first?.replace
        == [BusInterest(key: TopicKey(topic: "history.list", scope: .project(projectID: "test", resourceID: "u1")))])
    #expect(await busEventually(h.scheduler) { denied.finished && foreign.finished })
    #expect(denied.error as? BusDenied == BusDenied(topic: "daemon.projects", code: "forbidden"))
    #expect((denied.error as? LocalizedError)?.errorDescription == "Your account cannot access this live view.")
    #expect((foreign.error as? BusFailure)?.code == "invalid_scope")
    #expect(!history.finished)
    let admin = EventBusHarness(account: BusAccount(id: "a1", role: "admin"))
    let selection = BusCollector(admin.bus.events("browser.selection", resourceID: "tab"))
    let unknown = BusCollector(admin.bus.events("not.a.topic"))
    #expect(await busEventually(admin.scheduler) { selection.finished && unknown.finished })
    #expect((selection.error as? BusDenied)?.code == "forbidden")
    #expect((unknown.error as? BusFailure)?.code == "unsupported_topic")
    h.bus.stop()
    admin.bus.stop()
  }

  @Test("ends only the revoked key's streams with an explicit denial; siblings keep streaming")
  func revocation() async {
    let h = EventBusHarness()
    let a = F.chat("a")
    let b = F.chat("b")
    let first = BusCollector(h.bus.events("chat.thread", chatID: "a"))
    let second = BusCollector(h.bus.events("chat.thread", chatID: "a"))
    let sibling = BusCollector(h.bus.events("chat.thread", chatID: "b"))
    await h.admit()
    h.send(F.record(a, "snapshot", "0", 1))
    h.send(F.record(b, "snapshot", "0", 1))
    h.send(F.topicError(a, "revoked"))
    h.send(F.record(b, "delta", "1", 1))
    #expect(await busEventually(h.scheduler) { first.finished && second.finished && sibling.events.count == 2 })
    #expect(first.types == ["snapshot"])
    #expect(first.error as? BusDenied == BusDenied(topic: "chat.thread", code: "revoked"))
    #expect(second.error as? BusDenied == BusDenied(topic: "chat.thread", code: "revoked"))
    #expect((first.error as? LocalizedError)?.errorDescription == "Access to this item was revoked.")
    #expect(sibling.types == ["snapshot", "delta"])
    #expect(!sibling.finished)
    #expect(h.bus.status == "connected")
    #expect(h.transport.opens == 1)
    h.bus.stop()
  }

  @Test("reports not_found as unavailable and recovers after the chat is opened")
  func notFoundRecovers() async {
    let h = EventBusHarness()
    let chat = F.chat("new")
    let thread = BusCollector(h.bus.events("chat.thread", chatID: "new"))
    await h.settle()
    h.send(F.hello())
    await h.settle()
    h.send(F.topicError(chat, "not_found", request: 1))
    await h.settle()
    #expect(await busEventually(h.scheduler) { thread.events.count == 1 })
    #expect(thread.types == ["unavailable"])
    #expect(thread.events.first?.payload["code"] == .string("not_found"))
    #expect(thread.events.first?.payload["status"] == .number(404))
    #expect(thread.events.first?.payload["message"].string?.isEmpty == false)
    h.send(F.ack(2, 1))
    h.bus.refreshAfterOpen("chat.thread", chatID: "new")
    await h.settle()
    #expect(h.controls.last?.replace == [BusInterest(key: chat)])
    h.send(F.ack(h.controls.last!.requestID, 2))
    h.send(F.record(chat, "snapshot", "0", 2))
    #expect(await busEventually(h.scheduler) { thread.events.count == 2 })
    #expect(thread.types == ["unavailable", "snapshot"])
    #expect(!thread.finished)
    h.bus.stop()
  }

  @Test("drops state on an engine identity change and follows with a fresh snapshot")
  func identityReset() async {
    let h = EventBusHarness()
    let stream = BusCollector(h.bus.events("workspace.roots"))
    await h.admit()
    h.send(F.record(roots, "snapshot", "3", 1))
    h.send(F.closing())
    h.scheduler.advance(200)
    #expect(h.bus.status == "reconnecting")
    #expect(h.bus.error == "Live updates disconnected. Reconnecting…")
    h.send(F.hello("replacement", instance: "restarted"))
    await h.settle()
    #expect(h.controls.last?.replace == [BusInterest(key: roots)])
    h.send(F.ack(1))
    h.send(F.record(roots, "snapshot", "0", 1, epoch: "b"))
    #expect(await busEventually(h.scheduler) { stream.events.count == 3 })
    #expect(stream.types == ["snapshot", "reset", "snapshot"])
    #expect(stream.events.dropFirst(1).first?.payload == .object(["reason": .string("identity")]))
    #expect(h.bus.status == "connected")
    #expect(h.bus.error == nil)
    h.bus.stop()
  }

  @Test("reconnects with the same identity without disturbing consumers")
  func sameIdentityResume() async {
    let h = EventBusHarness()
    let stream = BusCollector(h.bus.events("workspace.roots"))
    await h.admit()
    h.send(F.record(roots, "snapshot", "3", 1))
    h.send(F.closing())
    h.scheduler.advance(200)
    h.send(F.hello("replacement"))
    await h.settle()
    #expect(h.controls.last?.replace == [BusInterest(key: roots, cursor: BusCursor(epoch: "a", seq: 3))])
    h.send(F.ack(1))
    h.send(F.record(roots, "delta", "4", 1))
    #expect(await busEventually(h.scheduler) { stream.events.count == 2 })
    #expect(stream.types == ["snapshot", "delta"])
    h.bus.stop()
  }

  @Test("fails every stream on an expired session, notifies the root once and does not retry")
  func accessLost() async {
    let h = EventBusHarness()
    h.transport.openFailures = [BusTransportError(status: 401, phase: .open)]
    let a = BusCollector(h.bus.events("workspace.roots"))
    let b = BusCollector(h.bus.events("chat.thread", chatID: "a"))
    #expect(await busEventually(h.scheduler) { a.finished && b.finished })
    let failure = a.error as? BusFailure
    #expect(failure?.isAccessLost == true)
    #expect(failure?.status == 401)
    #expect(failure?.errorDescription == "Your session has expired. Sign in again to resume live updates.")
    #expect(b.error as? BusFailure == failure)
    #expect(h.accessLost == [failure!])
    #expect(h.bus.status == "failed")
    #expect(h.bus.error == failure?.message)
    h.scheduler.advance(120_000)
    #expect(h.transport.opens == 1)
    let late = BusCollector(h.bus.events("workspace.roots"))
    #expect(await busEventually(h.scheduler) { late.finished })
    #expect(late.error as? BusFailure == failure)
    #expect(h.transport.opens == 1)
    h.bus.resume()
    #expect(h.bus.status == "idle")
    let retry = BusCollector(h.bus.events("workspace.roots"))
    await h.settle()
    #expect(h.transport.opens == 2)
    #expect(!retry.finished)
    h.bus.stop()
  }

  @Test("treats a revoked session closing frame as access loss")
  func closingRevoked() async {
    let h = EventBusHarness()
    let a = BusCollector(h.bus.events("workspace.roots"))
    await h.admit()
    h.send(F.closing("revoked"))
    #expect(await busEventually(h.scheduler) { a.finished })
    #expect((a.error as? BusFailure)?.status == 403)
    #expect(h.accessLost.count == 1)
    #expect(h.accessLost.first?.message == "Access to live updates was revoked. Sign in again.")
  }

  @Test("refuses a bus that answers for a different project")
  func projectMismatch() async {
    let h = EventBusHarness(projectID: "test")
    let a = BusCollector(h.bus.events("workspace.roots"))
    await h.settle()
    h.send(F.hello(project: "other"))
    #expect(await busEventually(h.scheduler) { a.finished })
    let failure = a.error as? BusFailure
    #expect(failure?.code == "unsupported_protocol")
    #expect(failure?.message.contains("different project") == true)
    #expect(h.accessLost.isEmpty)
    #expect(h.controls.isEmpty)
    #expect(h.bus.status == "failed")
  }

  @Test(arguments: ["reset", "unavailable"]) func pendingBoundarySurvivesSnapshot(_ boundary: String) async throws {
    let sub = BusSubscription(topic: "notifications", chatID: nil, resourceID: nil, variant: nil)
    sub.push("snapshot", .number(1))
    #expect(try await sub.next()?.type == "snapshot")
    sub.push("delta", .number(2))
    sub.push(boundary, .string("identity"))
    sub.push("snapshot", .number(3))
    sub.push("snapshot", .number(4))
    try #require(sub.queuedCount == 2)
    #expect(try await sub.next() == BusEvent(type: boundary, payload: .string("identity")))
    #expect(try await sub.next() == BusEvent(type: "snapshot", payload: .number(4)))
  }

  @Test func verifiedStandaloneRejectsWrongFirstHello() async {
    for wrong in ["other", "local"] {
      let h = EventBusHarness(projectID: "", verifiedProject: "expected")
      let stream = BusCollector(h.bus.events("workspace.roots"))
      await h.admit(project: wrong)
      #expect(await busEventually(h.scheduler) { stream.finished })
      #expect(h.controls.isEmpty && h.accessLost.count == 1)
      h.bus.stop()
    }
    let local = EventBusHarness(projectID: "", verifiedProject: String(repeating: "a1", count: 32))
    let held = BusCollector(local.bus.events("workspace.roots"))
    await local.admit(project: "local")
    #expect(!held.finished && local.controls.count == 1 && local.accessLost.isEmpty)
    local.bus.stop()
  }

  @Test func standaloneDoesNotChangeProjectOnReconnect() async {
    let h = EventBusHarness(projectID: "")
    let stream = BusCollector(h.bus.events("workspace.roots"))
    await h.admit(project: "first")
    h.send(F.closing())
    h.scheduler.advance(200)
    h.send(F.hello("replacement", project: "different"))
    #expect(await busEventually(h.scheduler) { stream.finished })
    #expect(h.accessLost.count == 1 && h.controls.count == 1)
    h.bus.stop()
  }

  @Test("uses the hello project for standalone engines without a mount id")
  func standaloneProject() async {
    let h = EventBusHarness(projectID: "")
    _ = BusCollector(h.bus.events("workspace.roots"))
    await h.admit(project: "engine-project")
    #expect(h.controls.first?.replace == [BusInterest(key: TopicKey(topic: "workspace.roots", scope: .project(projectID: "engine-project")))])
    h.bus.stop()
  }

  @Test("requests one browser.frame credit, acks every frame and keeps only the latest for a slow viewer")
  func browserFrames() async throws {
    let h = EventBusHarness()
    let tab = TopicKey(topic: "browser.frame", scope: .project(projectID: "test", resourceID: "tab-1"))
    let stream = h.bus.events("browser.frame", resourceID: "tab-1")
    await h.admit()
    #expect(h.controls.first?.replace == [BusInterest(key: tab, credits: 1)])
    for seq in 1...4 { h.send(F.record(tab, "snapshot", String(seq), 1, .object(["seq": .string(String(seq))]))) }
    #expect(h.transport.acks.map(\.seq) == [1, 2, 3, 4])
    #expect(h.transport.acks.allSatisfy { $0.connectionID == "connection" && $0.key == tab })
    var iterator = stream.makeAsyncIterator()
    let latest = try await iterator.next()
    #expect(latest == BusEvent(type: "snapshot", payload: .object(["seq": .string("4")])))
    h.bus.stop()
    #expect(try await iterator.next() == nil)
  }

  @Test("replaces overflowing deltas with an explicit reset and resynchronizes the slow consumer")
  func slowConsumer() async throws {
    let h = EventBusHarness()
    let stream = h.bus.events("workspace.roots")
    let fast = BusCollector(h.bus.events("workspace.roots"))
    await h.admit()
    h.send(F.record(roots, "snapshot", "0", 1))
    let limit = BusSubscription.maxQueued
    for seq in 1...limit {
      h.send(F.record(roots, "delta", String(seq), 1))
      #expect(await busEventually { fast.events.count == seq + 1 })
    }
    await h.settle()
    #expect(h.controls.last == ControlRequest(connectionID: "connection", requestID: 2, reset: [roots]))
    #expect(await busEventually(h.scheduler) { fast.events.count == limit + 2 })
    #expect(fast.types.last == "refreshing")
    var iterator = stream.makeAsyncIterator()
    let marker = try await iterator.next()
    #expect(marker == BusEvent(type: "reset", payload: .object(["reason": .string("slow_consumer")])))
    h.send(F.ack(2))
    h.send(F.record(roots, "snapshot", "200", 2))
    h.send(F.record(roots, "delta", "201", 2))
    #expect(try await iterator.next()?.type == "snapshot")
    #expect(try await iterator.next() == BusEvent(type: "delta", payload: .object(["value": .string("201")])))
    #expect(await busEventually(h.scheduler) { fast.events.count == limit + 4 })
    h.bus.stop()
    #expect(try await iterator.next() == nil)
  }

  @Test("finishes every stream normally on stop and closes the connection")
  func stopFinishes() async {
    let h = EventBusHarness()
    let a = BusCollector(h.bus.events("workspace.roots"))
    await h.admit()
    let stream = h.transport.stream
    h.bus.stop()
    #expect(await busEventually(h.scheduler) { a.finished })
    #expect(a.error == nil)
    #expect(stream.isCancelled)
    #expect(h.bus.status == "idle")
    let again = BusCollector(h.bus.events("workspace.roots"))
    await h.settle()
    #expect(h.transport.opens == 2)
    #expect(!again.finished)
    h.bus.stop()
  }

  @Test("reports keys beyond the control capacity instead of dropping them silently")
  func capacity() async {
    let h = EventBusHarness()
    let streams = (0..<140).map { BusCollector(h.bus.events("task.detail", resourceID: "task-\($0)")) }
    await h.admit()
    let accepted = h.controls.first?.replace?.count ?? 0
    #expect(accepted > 100 && accepted < 140)
    #expect(await busEventually(h.scheduler) {
      streams.dropFirst(accepted).allSatisfy { $0.events.count == 1 }
    })
    #expect(streams.dropFirst(accepted).allSatisfy {
      $0.types == ["unavailable"] && $0.events[0].payload["code"] == .string("capacity")
    })
    #expect(streams.prefix(accepted).allSatisfy { $0.events.isEmpty })
    for stream in streams.prefix(20) { stream.cancel() }
    #expect(await busEventually(h.scheduler) { h.controls.count == 2 })
    #expect(h.controls[1].replace?.count == min(accepted, 120))
    h.bus.stop()
  }

  @Test("closes an idle connection after the last consumer leaves")
  func idleClose() async {
    let h = EventBusHarness()
    let a = BusCollector(h.bus.events("workspace.roots"))
    await h.admit()
    let stream = h.transport.stream
    a.cancel()
    #expect(await busEventually(h.scheduler) { h.controls.count == 2 })
    h.send(F.ack(2))
    h.scheduler.advance(Double(EventBus.idleTimeoutMs - 1))
    #expect(!stream.isCancelled)
    h.scheduler.advance(1)
    #expect(stream.isCancelled)
    #expect(h.bus.status == "idle")
    _ = BusCollector(h.bus.events("workspace.roots"))
    await h.settle()
    #expect(h.transport.opens == 2)
    h.bus.stop()
  }

  @Test("subscribes daemon topics on the daemon bus and rejects project topics there")
  func daemonBus() async {
    let h = EventBusHarness(projectID: "", daemon: true)
    let projects = BusCollector(h.bus.events("daemon.projects"))
    let roots = BusCollector(h.bus.events("workspace.roots"))
    await h.settle()
    h.send(F.control("hello", F.json(
      #"{"connection_id":"d","identity":{"kind":"daemon","instance_id":"daemon-1"},"heartbeat_interval_ms":15000,"heartbeat_deadline_ms":45000}"#)))
    await h.settle()
    #expect(h.controls.first?.replace == [BusInterest(key: TopicKey(topic: "daemon.projects", scope: .daemon))])
    #expect(await busEventually(h.scheduler) { roots.finished })
    #expect((roots.error as? BusFailure)?.code == "invalid_scope")
    h.send(F.ack(1))
    h.send(F.record(TopicKey(topic: "daemon.projects", scope: .daemon), "snapshot", "0", 1, .object(["projects": .array([])])))
    #expect(await busEventually(h.scheduler) { projects.events.count == 1 })
    h.bus.stop()
  }
}
