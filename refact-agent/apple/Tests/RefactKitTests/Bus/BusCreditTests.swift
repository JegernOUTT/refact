import Foundation
import Testing

@testable import RefactKit

@Suite("browser.frame credits")
@MainActor struct BusCreditTests {
  typealias F = BusFixtures
  let frameKey = TopicKey(topic: "browser.frame", scope: .project(projectID: "test", resourceID: "tab-a"))
  let statusKey = TopicKey(topic: "browser.status", scope: .project(projectID: "test"))

  func record(_ key: TopicKey, _ type: String, _ seq: String, _ payload: JSON? = nil, revision: Int = 1) -> BusFrame {
    F.record(key, type, seq, revision, payload ?? .object(["seq": .string(seq)]), epoch: "e")
  }

  func chunked(_ seq: String, revision: Int = 1) -> [BusFrame] {
    F.snapshotChunks(frameKey, seq: seq, revision: revision, #"{"seq":"\#(seq)"}"#, parts: 1, epoch: "e")
  }

  @Test("requests one credit for frame interests only when the transport can ack")
  func credits() {
    let credited = BusClientHarness(acks: true)
    credited.connect([frameKey, statusKey], connection: "conn")
    #expect(credited.controls[0].replace == [BusInterest(key: frameKey, credits: 1), BusInterest(key: statusKey)])
    credited.client.stop()

    let relayed = BusClientHarness(acks: false)
    relayed.connect([frameKey, statusKey], connection: "conn")
    #expect(relayed.controls[0].replace?.allSatisfy { $0.credits == nil } == true)
    relayed.send(record(frameKey, "snapshot", "1"))
    #expect(relayed.frames.count == 1)
    #expect(relayed.transport.acks.isEmpty)
    relayed.client.stop()
  }

  @Test("acks a frame snapshot before handing it to the consumer and never acks other topics")
  func ackBeforeDelivery() {
    let h = BusClientHarness(acks: true)
    h.connect([frameKey, statusKey], connection: "conn")
    h.send(record(statusKey, "snapshot", "1"))
    h.send(record(frameKey, "snapshot", "7"))
    #expect(h.transport.acks == [FrameAck(connectionID: "conn", key: frameKey, seq: 7)])
    #expect(h.transport.log.filter { $0 != "frame:1" } == ["ack:7", "frame:7"])
    h.client.stop()
  }

  @Test("acks a chunked frame once, after its last chunk")
  func chunkedAck() {
    let h = BusClientHarness(acks: true)
    h.connect([frameKey], connection: "conn")
    let frames = chunked("3")
    h.send(frames[0])
    h.send(frames[1])
    #expect(h.transport.acks.isEmpty)
    h.send(frames[2])
    #expect(h.transport.acks.map(\.seq) == [3])
    #expect(h.transport.log == ["ack:3", "frame:3"])
    #expect(h.frames.first?.frame.payload == F.json(#"{"seq":"3"}"#))
    h.client.stop()
  }

  @Test("acks a frame from an older subscription revision without delivering it")
  func olderRevisionAck() {
    let h = BusClientHarness(acks: true)
    h.connect([frameKey], connection: "conn")
    h.client.replace([frameKey, statusKey])
    h.settle()
    #expect(h.controls.last?.requestID == 2)
    h.send(F.ack(2))
    h.send(record(frameKey, "snapshot", "8", revision: 1))
    for frame in chunked("9", revision: 1) { h.send(frame) }
    #expect(h.transport.acks.map(\.seq) == [8, 9])
    #expect(h.frames.isEmpty)
    h.send(record(frameKey, "snapshot", "10", revision: 2))
    #expect(h.transport.acks.map(\.seq) == [8, 9, 10])
    #expect(h.seqs == ["10"])
    h.client.stop()
  }

  @Test("keeps at most four acks in flight and sends only the newest unacked frame when a slot frees")
  func ackWindow() {
    let h = BusClientHarness(acks: true)
    h.connect([frameKey], connection: "conn")
    for seq in 1...7 { h.send(record(frameKey, "snapshot", String(seq))) }
    #expect(h.transport.acks.map(\.seq) == [1, 2, 3, 4])
    #expect(h.frames.count == 7)
    h.transport.ackRequests[0].resolve()
    #expect(h.transport.acks.map(\.seq) == [1, 2, 3, 4, 7])
    h.transport.ackRequests[1].resolve(URLError(.networkConnectionLost))
    #expect(h.transport.acks.count == 5)
    #expect(!h.statuses.contains { $0.status == .reconnecting })
    h.client.stop()
  }

  @Test("gives every ack its own five second timeout")
  func ackTimeout() {
    let h = BusClientHarness(acks: true)
    h.connect([frameKey], connection: "conn")
    for seq in 1...5 { h.send(record(frameKey, "snapshot", String(seq))) }
    let first = Array(h.transport.ackRequests.prefix(4))
    #expect(first.count == 4)
    h.scheduler.advance(Double(BusClient.frameAckTimeoutMs - 1))
    #expect(!first.contains { $0.cancelled })
    h.scheduler.advance(1)
    #expect(first.allSatisfy { $0.cancelled })
    for pending in first { pending.resolve(CancellationError()) }
    #expect(h.transport.acks.map(\.seq) == [1, 2, 3, 4, 5])
    #expect(h.transport.ackRequests[4].cancelled == false)
    h.client.stop()
  }
}
