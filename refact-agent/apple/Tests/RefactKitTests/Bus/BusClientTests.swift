import Foundation
import Testing

@testable import RefactKit

@MainActor final class BusClientHarness {
  let scheduler = BusManualScheduler()
  let transport: BusFakeTransport
  var frames: [(id: String, frame: BusDataFrame)] = []
  var statuses: [(status: BusStatus, issue: BusIssue?)] = []
  var invalidations: [String?] = []
  var topicErrors: [(id: String, issue: BusIssue)] = []
  var refreshes: [(id: String, reason: String)] = []
  var hellos: [BusIdentity] = []
  private(set) var client: BusClient!

  init(acks: Bool = false) {
    transport = BusFakeTransport(acknowledgesFrames: acks)
    var observer = BusObserver()
    observer.status = { [weak self] status, issue in self?.statuses.append((status, issue)) }
    observer.hello = { [weak self] identity in self?.hellos.append(identity) }
    observer.frame = { [weak self] id, frame in
      self?.frames.append((id, frame))
      self?.transport.log.append("frame:\(frame.seq)")
    }
    observer.invalidate = { [weak self] id in self?.invalidations.append(id) }
    observer.topicError = { [weak self] id, issue in self?.topicErrors.append((id, issue)) }
    observer.refreshing = { [weak self] id, reason in self?.refreshes.append((id, reason)) }
    client = BusClient(transport: transport, observer: observer, scheduler: scheduler, random: { 0 })
  }

  var controls: [ControlRequest] { transport.controls }
  var seqs: [String] { frames.map { String($0.frame.seq) } }
  var ids: [String] { frames.map(\.id) }

  func send(_ frame: BusFrame) { transport.stream.send(frame) }
  func settle() { scheduler.drain() }

  func connect(_ keys: [TopicKey], connection: String = "connection") {
    client.replace(keys)
    client.start()
    send(BusFixtures.hello(connection))
    settle()
    send(BusFixtures.ack(1))
  }
}

@Suite("Event bus session")
@MainActor struct BusClientTests {
  typealias F = BusFixtures
  let roots = BusFixtures.roots
  let health = BusFixtures.health

  @Test("replaces membership without reopening; waits for the stream ACK and ignores prior revisions")
  func replacesMembership() {
    let h = BusClientHarness()
    h.client.replace([roots])
    h.client.start()
    h.send(F.hello())
    h.settle()
    #expect(!h.statuses.contains { $0.status == .connected })
    h.send(F.ack(1))
    h.send(F.record(roots, "snapshot", "0", 1))
    h.client.replace([roots, health])
    h.settle()
    #expect(h.controls.map(\.requestID) == [1, 2])
    #expect(h.controls[0].replace == [BusInterest(key: roots)])
    #expect(h.controls[1].replace == [BusInterest(key: roots), BusInterest(key: health)])
    h.send(F.record(roots, "delta", "1", 1))
    h.send(F.ack(2))
    h.send(F.record(roots, "delta", "2", 1))
    h.send(F.record(roots, "delta", "1", 2))
    h.send(F.record(health, "snapshot", "0", 2))
    #expect(h.ids == [roots.id, roots.id, health.id])
    #expect(h.seqs == ["0", "1", "0"])
    #expect(h.statuses.last?.status == .connected)
    #expect(h.transport.opens == 1)
    h.client.stop()
  }

  @Test("does not rewind a retained cursor when a replacement replays an old snapshot")
  func noRewind() {
    let h = BusClientHarness()
    h.connect([roots])
    h.send(F.record(roots, "snapshot", "0", 1))
    h.client.replace([roots, health])
    h.settle()
    h.send(F.record(roots, "snapshot", "1", 1))
    h.send(F.record(roots, "delta", "2", 1))
    h.send(F.ack(2))
    h.send(F.record(roots, "snapshot", "1", 2))
    h.send(F.record(roots, "delta", "2", 2))
    h.send(F.record(roots, "delta", "3", 2))
    #expect(h.seqs == ["0", "1", "2", "3"])
    h.client.stop()
  }

  @Test("carries a reset past a rejection for a key removed while the control was in flight")
  func resetPastRejection() {
    let h = BusClientHarness()
    h.connect([roots])
    h.send(F.record(roots, "snapshot", "1", 1))
    h.client.reset(roots)
    h.client.replace([roots, health])
    h.settle()
    #expect(h.controls[1].replace?.map(\.key) == [roots, health])
    #expect(h.controls[1].reset == nil)
    h.client.replace([roots])
    h.send(F.topicError(health, "not_found", request: 2))
    h.settle()
    #expect(h.controls[2] == ControlRequest(connectionID: "connection", requestID: 3, reset: [roots]))
    h.client.stop()
  }

  @Test("coalesces out-of-band unload and revocation by key without another request")
  func outOfBandErrors() {
    let h = BusClientHarness()
    let a = F.chat("a")
    let b = F.chat("b")
    h.connect([a, b])
    h.send(F.record(a, "snapshot", "0", 1))
    h.send(F.record(b, "snapshot", "0", 1))
    h.send(F.topicError(a, "unavailable"))
    h.send(F.topicError(a, "unavailable"))
    h.send(F.record(a, "delta", "1", 1))
    h.send(F.record(b, "delta", "1", 1))
    h.settle()
    #expect(h.topicErrors.count == 1)
    #expect(h.frames.count == 3)
    #expect(h.controls.count == 1)
    h.send(F.record(a, "snapshot", "0", 1, .object([:]), epoch: "new-epoch"))
    h.send(F.record(a, "delta", "1", 1, .object([:]), epoch: "new-epoch"))
    h.send(F.topicError(b, "revoked"))
    h.send(F.topicError(b, "revoked"))
    h.send(F.record(a, "delta", "2", 1, .object([:]), epoch: "new-epoch"))
    h.send(F.record(b, "delta", "2", 1))
    h.settle()
    #expect(h.topicErrors.count == 2)
    #expect(h.topicErrors.last?.issue == BusIssue(message: "Event bus topic unavailable (revoked)", code: "revoked", status: 403))
    #expect(h.frames.count == 6)
    #expect(h.controls.count == 1)
    #expect(h.transport.opens == 1)
    h.client.stop()
  }

  @Test("finishes a chat chunk across an ACK, then keeps its sibling streaming after revocation")
  func chunkAcrossAck() throws {
    let h = BusClientHarness()
    let a = F.chat("a")
    let b = F.chat("b")
    let json = #"{"chat_id":"a","messages":[]}"#
    let parts = [String(json.prefix(10)), String(json.dropFirst(10))]
    func chunk(_ index: Int, _ revision: Int) -> BusFrame {
      F.record(a, "snapshot_chunk", "3", revision, .object([
        "index": .number(Double(index)), "data": .string(Data(parts[index].utf8).base64EncodedString()),
      ]))
    }
    let siblingSnapshot = F.record(b, "snapshot", "0", 1)
    let siblingDelta = F.record(b, "delta", "1", 2)
    let chatSnapshot = F.record(a, "snapshot", "3", 2, F.json(json))
    h.client.replace([a, b])
    h.client.start()
    h.send(F.hello())
    h.invalidations.removeAll()
    h.settle()
    h.send(F.ack(1))
    h.send(siblingSnapshot)
    h.send(F.record(a, "snapshot_begin", "3", 1, .object([
      "encoding": .string("base64-json"), "byte_length": .number(Double(json.utf8.count)),
      "chunk_count": .number(2),
    ])))
    h.send(chunk(0, 1))
    h.client.replace([a, b, roots])
    h.settle()
    h.send(F.ack(2))
    h.send(chunk(1, 2))
    #expect(h.frames.count == 1)
    h.send(F.record(a, "snapshot_end", "3", 2, .object(["chunk_count": .number(2)])))
    #expect(h.frames.count == 2)
    h.send(F.topicError(a, "revoked"))
    #expect(h.invalidations == [a.id])
    #expect(h.topicErrors.map(\.id) == [a.id])
    #expect(h.topicErrors.first?.issue.status == 403)
    h.send(siblingDelta)
    h.send(F.record(a, "delta", "4", 2))
    h.settle()
    let expected = [(b.id, siblingSnapshot), (a.id, chatSnapshot), (b.id, siblingDelta)]
    #expect(h.frames.count == expected.count)
    for (got, want) in zip(h.frames, expected) {
      #expect(got.id == want.0)
      #expect(BusFrame.data(got.frame) == want.1)
    }
    #expect(h.controls.map { $0.replace?.map(\.key) ?? [] } == [[a, b], [a, b, roots]])
    #expect(h.statuses.last?.status == .connected)
    #expect(h.transport.opens == 1)
    h.client.stop()
  }

  @Test("marks a replacement chunk cut refreshing before the new epoch is decoded")
  func refreshingBeforeDecode() throws {
    let h = BusClientHarness()
    h.connect([roots])
    h.send(F.record(roots, "snapshot", "0", 1, .object([:]), epoch: "old"))
    let chunks = try F.goldenChunks()
    h.send(chunks[0])
    #expect(h.refreshes.map(\.id) == [roots.id])
    #expect(h.frames.count == 1)
    for frame in chunks.dropFirst() { h.send(frame) }
    #expect(h.frames.count == 2)
    h.client.stop()
  }

  @Test("requests a reset for just the gapped key without consuming another key's cursor")
  func gapResetsOneKey() {
    let h = BusClientHarness()
    h.connect([roots, health])
    h.send(F.record(roots, "snapshot", "0", 1))
    h.send(F.record(health, "snapshot", "1", 1))
    h.send(F.record(roots, "delta", "3", 1))
    h.send(F.record(health, "delta", "2", 1))
    h.settle()
    #expect(h.controls[1] == ControlRequest(connectionID: "connection", requestID: 2, reset: [roots]))
    h.send(F.ack(2))
    h.send(F.record(roots, "snapshot", "5", 2, .object([:]), epoch: "b"))
    #expect(h.seqs == ["0", "1", "2", "5"])
    #expect(h.refreshes.map(\.reason) == ["gap"])
    h.client.stop()
  }

  @Test("resynchronizes on a skipped sequence or a delta from another epoch, ignores duplicates")
  func deltaContinuity() {
    let h = BusClientHarness()
    h.connect([roots, health])
    h.send(F.record(roots, "snapshot", "0", 1))
    h.send(F.record(health, "snapshot", "0", 1))
    h.send(F.record(roots, "delta", "1", 1))
    h.send(F.record(roots, "delta", "1", 1))
    h.send(F.record(roots, "delta", "3", 1))
    h.send(F.record(health, "delta", "1", 1, epoch: "other"))
    h.settle()
    #expect(h.seqs == ["0", "0", "1"])
    #expect(h.refreshes.map(\.reason) == ["gap", "epoch"])
    #expect(h.controls[1] == ControlRequest(connectionID: "connection", requestID: 2, reset: [roots, health]))
    h.client.stop()
  }

  @Test("commits chunked snapshots atomically and rejects a mismatching watermark")
  func atomicChunks() throws {
    let h = BusClientHarness()
    h.connect([roots])
    let frames = try F.goldenChunks()
    #expect(frames.count == 4)
    for frame in frames.dropLast() { h.send(frame) }
    #expect(h.frames.isEmpty)
    h.send(frames[3])
    #expect(h.frames.first?.frame.payload == F.json(#"{"workspace_roots":[],"project_root":null}"#))
    #expect(h.frames.first?.frame.type == .snapshot)
    h.send(frames[0])
    guard case .data(let chunk) = frames[1] else { Issue.record("expected data"); return }
    h.send(.data(BusDataFrame(key: chunk.key, epoch: chunk.epoch, seq: 12345, revision: 1, type: chunk.type, payload: chunk.payload)))
    h.settle()
    #expect(h.controls[1].reset == [roots])
    #expect(h.frames.count == 1)
    h.client.stop()
  }

  @Test("retires one review cursor and partial snapshot without dropping a continuing sibling")
  func retireReview() throws {
    let h = BusClientHarness()
    let review = TopicKey(topic: "review.status", scope: .project(projectID: "test", resourceID: "review-a"))
    let reviewFrames = try F.goldenChunks(review, seq: "2")
    let siblingFrames = try F.goldenChunks(roots, seq: "2")
    h.connect([review, roots])
    h.send(F.record(review, "snapshot", "1", 1))
    h.send(F.record(roots, "snapshot", "1", 1))
    h.send(reviewFrames[0])
    h.send(siblingFrames[0])
    h.frames.removeAll()
    h.client.retire(review.id)
    h.client.replace([review, roots])
    h.settle()
    #expect(h.controls[1] == ControlRequest(connectionID: "connection", requestID: 2, reset: [review]))
    for frame in reviewFrames.dropFirst() { h.send(frame) }
    for frame in siblingFrames.dropFirst() { h.send(frame) }
    #expect(h.ids == [roots.id])
    h.send(F.ack(2))
    h.send(F.record(review, "snapshot", "1", 2))
    #expect(h.ids == [roots.id, review.id])
    h.client.stop()
  }

  @Test("keeps a remounted review fenced through a replacement that retains it")
  func remountFence() {
    let h = BusClientHarness()
    let review = TopicKey(topic: "review.status", scope: .project(projectID: "test", resourceID: "review-a"))
    h.connect([review, roots])
    h.send(F.record(review, "snapshot", "1", 1))
    h.send(F.record(roots, "snapshot", "1", 1))
    h.frames.removeAll()
    h.client.retire(review.id)
    h.client.replace([review, roots, health])
    h.settle()
    #expect(h.controls[1].replace?.map(\.key) == [review, roots, health])
    #expect(h.controls[1].reset == nil)
    h.send(F.ack(2))
    h.send(F.record(review, "snapshot", "2", 2))
    let siblingDelta = F.record(roots, "delta", "2", 2)
    h.send(siblingDelta)
    #expect(h.ids == [roots.id])
    h.settle()
    #expect(h.controls[2].requestID == 3)
    #expect(h.controls[2].reset == [review])
    h.send(F.ack(3))
    h.send(F.record(review, "snapshot", "1", 3))
    #expect(h.ids == [roots.id, review.id])
    h.client.stop()
  }

  @Test("deduplicates a review source error only within the same mount")
  func reviewErrorDedupe() {
    let h = BusClientHarness()
    let review = TopicKey(topic: "review.deliveries", scope: .project(projectID: "test", resourceID: "review-a"))
    let unavailable = F.topicError(review, "unavailable")
    h.connect([review])
    h.send(unavailable)
    h.send(unavailable)
    #expect(h.topicErrors.count == 1)
    h.client.retire(review.id)
    h.client.replace([review])
    h.settle()
    #expect(h.controls[1].requestID == 2)
    #expect(h.controls[1].reset == [review])
    h.send(F.ack(2))
    h.send(unavailable)
    h.send(unavailable)
    #expect(h.topicErrors.count == 2)
    #expect(h.topicErrors.last?.issue.code == "unavailable")
    h.client.stop()
  }

  @Test("extends liveness on heartbeat, then reconnects once after silence with per-topic cursors")
  func heartbeatReconnect() {
    let h = BusClientHarness()
    h.connect([roots])
    h.send(F.record(roots, "snapshot", "9007199254740995", 1))
    h.scheduler.advance(44_000)
    h.send(F.heartbeat)
    h.scheduler.advance(44_999)
    #expect(h.transport.opens == 1)
    #expect(h.controls.count == 1)
    h.scheduler.advance(201)
    #expect(h.transport.opens == 2)
    h.send(F.hello("replacement"))
    h.settle()
    #expect(
      h.controls[1]
        == ControlRequest(
          connectionID: "replacement", requestID: 1,
          replace: [BusInterest(key: roots, cursor: BusCursor(epoch: "a", seq: 9_007_199_254_740_995))]))
    h.client.stop()
  }

  @Test("surfaces a terminal auth failure without falling back or retrying")
  func terminalAuth() async {
    let h = BusClientHarness()
    h.transport.openFailures = [BusTransportError(status: 401, phase: .open)]
    h.client.start()
    #expect(await busEventually(h.scheduler) { h.statuses.last?.status == .failed })
    #expect(h.statuses.last?.issue?.status == 401)
    #expect(h.statuses.last?.issue?.code == "unauthorized")
    #expect(h.invalidations == [nil])
    h.scheduler.advance(120_000)
    #expect(h.transport.opens == 1)
    #expect(!h.client.running)
  }

  @Test("treats incompatible endpoints as terminal, ordinary failures as retryable")
  func terminalProtocol() async {
    for (error, terminal) in [
      (BusTransportError(status: 426, phase: .open) as Error, true),
      (BusProtocolError(message: "Expected an event bus stream", terminal: true), true),
      (BusTransportError(status: 503, phase: .open), false),
      (URLError(.networkConnectionLost), false),
    ] {
      let h = BusClientHarness()
      h.transport.openFailures = [error]
      h.client.start()
      #expect(await busEventually(h.scheduler) { h.statuses.count >= 2 })
      #expect(h.statuses.last?.status == (terminal ? .failed : .reconnecting))
      if terminal { #expect(h.statuses.last?.issue?.code == "unsupported_protocol") }
      h.scheduler.advance(300)
      #expect(h.transport.opens == (terminal ? 1 : 2))
      h.client.stop()
    }
  }

  @Test("retries a replacement rejected for one key without dropping a healthy topic")
  func rejectedReplacement() {
    let h = BusClientHarness()
    h.connect([roots])
    h.client.replace([roots, health])
    h.settle()
    h.send(F.topicError(health, "unauthorized", request: 2))
    h.settle()
    #expect(h.controls.count == 2)
    #expect(h.topicErrors.map(\.id) == [health.id])
    #expect(h.topicErrors.first?.issue.code == "unauthorized")
    #expect(h.transport.opens == 1)
    h.client.stop()
  }

  @Test("aborts a half-open stream when its heartbeat deadline fires")
  func halfOpen() {
    let h = BusClientHarness()
    h.client.start()
    #expect(h.scheduler.delays.first == BusLimits.heartbeatDeadlineMs)
    let stream = h.transport.stream
    #expect(!stream.isCancelled)
    h.scheduler.advance(Double(BusLimits.heartbeatDeadlineMs))
    #expect(stream.isCancelled)
    #expect(h.statuses.last?.status == .reconnecting)
    #expect(h.statuses.last?.issue == BusIssue(message: "Waiting to reconnect to event bus"))
    #expect(h.scheduler.delays.last == 200)
    #expect(h.transport.opens == 1)
    h.client.stop()
  }

  @Test("replays new valid chat interests when one mixed replacement key is denied")
  func mixedDenial() {
    let h = BusClientHarness()
    let thread = F.chat("ready")
    let skills = F.chat("ready", topic: "chat.skills")
    let denied = F.chat("denied", topic: "chat.skills")
    h.connect([roots])
    h.client.replace([roots, thread, denied, skills])
    h.settle()
    #expect(h.controls[1].replace?.map(\.key) == [roots, thread, denied, skills])
    h.send(F.topicError(denied, "unauthorized", request: 2))
    h.settle()
    #expect(h.controls[2].replace?.map(\.key) == [roots, thread, skills])
    h.send(F.ack(3))
    for key in [thread, skills] {
      h.send(F.record(key, "snapshot", "0", 3))
      #expect(h.frames.last?.id == key.id)
    }
    #expect(h.topicErrors.map(\.id) == [denied.id])
    #expect(h.transport.opens == 1)
    h.client.stop()
  }

  @Test(
    "handles authentic closing and pre-hello frames without fabricating identity",
    arguments: ["unauthorized", "revoked", "shutdown", "heartbeat"])
  func closingBeforeHello(code: String) async {
    let h = BusClientHarness()
    h.client.start()
    h.send(code == "heartbeat" ? F.heartbeat : F.closing(code))
    #expect(await busEventually(h.scheduler) { h.statuses.count >= 2 })
    let terminal = code == "unauthorized" || code == "revoked"
    if terminal {
      #expect(h.statuses.last?.status == .failed)
      #expect(h.statuses.last?.issue?.status == 403)
      #expect(h.statuses.last?.issue?.code == "unauthorized")
    } else {
      #expect(h.statuses.last?.status == .reconnecting)
      #expect(h.statuses.last?.issue?.message == "Waiting to reconnect to event bus")
    }
    #expect(h.hellos.isEmpty)
    h.scheduler.advance(500)
    #expect(h.transport.opens == (terminal ? 1 : 2))
    #expect(h.controls.isEmpty)
    h.client.stop()
  }

  @Test("handles an explicit gap even at the previous watermark")
  func gapAtWatermark() {
    let h = BusClientHarness()
    h.connect([roots])
    h.send(F.record(roots, "snapshot", "1", 1))
    h.send(F.record(roots, "gap", "1", 1, .object(["reason": .string("source_lag")])))
    h.send(F.record(roots, "delta", "2", 1))
    h.settle()
    #expect(h.controls[1].reset == [roots])
    #expect(h.refreshes.map(\.id) == [roots.id])
    #expect(h.frames.count == 1)
    h.send(F.ack(2))
    h.send(F.record(roots, "snapshot", "1", 2))
    #expect(h.frames.count == 2)
    h.client.stop()
  }

  @Test("rejects an early snapshot end with the expected watermark and count")
  func earlyEnd() throws {
    let h = BusClientHarness()
    h.connect([roots])
    let frames = try F.goldenChunks()
    h.send(frames[0])
    h.send(frames[1])
    h.send(frames[3])
    h.settle()
    #expect(h.controls[1].reset == [roots])
    #expect(h.frames.isEmpty)
    h.client.stop()
  }

  @Test("keeps another key's chunk assembly across an acknowledgment", arguments: ["replace", "reset"])
  func chunkAcrossOtherAck(action: String) throws {
    let h = BusClientHarness()
    h.connect([roots, health])
    let first = try F.goldenChunks()
    let second = try F.goldenChunks(revision: 2)
    h.send(first[0])
    h.send(first[1])
    if action == "reset" { h.client.reset(health) } else { h.client.replace([roots]) }
    h.settle()
    if action == "reset" {
      #expect(h.controls[1].reset == [health])
    } else {
      #expect(h.controls[1].replace?.map(\.key) == [roots])
    }
    h.send(F.ack(2))
    h.send(second[2])
    #expect(h.frames.isEmpty)
    h.send(second[3])
    #expect(h.ids == [roots.id])
    #expect(h.frames.first?.frame.type == .snapshot)
    #expect(h.frames.first?.frame.revision == 2)
    h.settle()
    #expect(h.controls.count == 2)
    h.client.stop()
  }

  @Test(
    "does not replay a chat on reconnect and discards all cursors after an identity change",
    arguments: ["worker", "different-worker"])
  func identityChange(instance: String) {
    let h = BusClientHarness()
    let chat = F.chat("a")
    h.connect([roots, chat])
    h.send(F.record(roots, "snapshot", "3", 1))
    h.send(F.record(chat, "snapshot", "8", 1))
    h.invalidations.removeAll()
    h.send(F.closing())
    h.scheduler.advance(200)
    h.send(F.hello("replacement", instance: instance))
    h.settle()
    let same = instance == "worker"
    #expect(
      h.controls[1].replace
        == [BusInterest(key: roots, cursor: same ? BusCursor(epoch: "a", seq: 3) : nil), BusInterest(key: chat)])
    #expect(h.invalidations.count == (same ? 0 : 1))
    h.send(F.ack(1))
    #expect(h.refreshes.map { $0.id } == (same ? [chat.id] : []))
    #expect(h.refreshes.map { $0.reason } == (same ? ["reconnect"] : []))
    h.send(F.record(chat, "snapshot", "8", 1))
    #expect(h.frames.count == 3)
    h.client.stop()
  }

  @Test("backs off after repeated short admissions and resets after a full healthy interval")
  func backoff() {
    let h = BusClientHarness()
    h.client.start()
    for (i, delay) in [200.0, 400, 800].enumerated() {
      h.send(F.hello("short-\(i)"))
      h.settle()
      h.send(F.ack(1))
      h.send(F.closing())
      h.scheduler.advance(delay - 1)
      #expect(h.transport.opens == i + 1)
      h.scheduler.advance(1)
      #expect(h.transport.opens == i + 2)
    }
    h.send(F.hello("healthy"))
    h.settle()
    h.send(F.ack(1))
    h.scheduler.advance(15_000)
    h.send(F.heartbeat)
    h.send(F.closing())
    h.scheduler.advance(200)
    #expect(h.transport.opens == 5)
    h.client.stop()
  }

  @Test("re-adds an opened chat after not_found with a single fresh control")
  func reAddAfterNotFound() {
    let h = BusClientHarness()
    let chat = F.chat("a")
    h.transport.controlFailures = [BusTransportError(status: 404, phase: .control)]
    h.client.replace([chat])
    h.client.start()
    h.send(F.hello())
    h.settle()
    h.send(F.topicError(chat, "not_found", request: 1))
    h.settle()
    h.send(F.ack(2, 1))
    #expect(h.topicErrors.map(\.id) == [chat.id])
    #expect(h.topicErrors.first?.issue.status == 404)
    #expect(h.client.canResetAfterOpen(chat))
    h.client.reset(chat, afterOpen: true)
    h.settle()
    #expect(h.controls[2] == ControlRequest(connectionID: "connection", requestID: 3, replace: [BusInterest(key: chat)]))
    h.send(F.ack(3, 2))
    h.send(F.record(chat, "snapshot", "0", 2))
    h.settle()
    #expect(h.controls.count == 3)
    #expect(h.frames.count == 1)
    #expect(h.statuses.last?.status == .connected)
    h.client.stop()
  }

  @Test("fails the session when a frame arrives before its subscription acknowledgment")
  func earlyFrame() async {
    let h = BusClientHarness()
    h.client.replace([roots])
    h.client.start()
    h.send(F.hello())
    h.settle()
    h.send(F.record(roots, "snapshot", "0", 1))
    #expect(await busEventually(h.scheduler) { h.statuses.last?.status == .reconnecting })
    #expect(h.transport.stream.ended)
    h.client.stop()
  }

  @Test("cancels the live stream when stopped")
  func stopCancels() {
    let h = BusClientHarness()
    h.connect([roots])
    let stream = h.transport.stream
    h.client.stop()
    #expect(stream.isCancelled)
    #expect(h.scheduler.pendingTimers == 0)
  }
}
