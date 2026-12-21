import SwiftUI
import Testing
@testable import RefactKit

@Suite @MainActor struct ReadingPositionTests {
  @Test func onlyNewRowsFadeOnceDuringArrival() {
    let reader = ReadingPosition()
    let now = ContinuousClock.now
    reader.begin(100..<132, following: false, now: now)
    #expect(!reader.shouldReveal(99, id: "before", now: now))
    #expect(!reader.shouldReveal(132, id: "existing", now: now))
    #expect(reader.shouldReveal(100, id: "first", now: now))
    reader.markRevealed("first")
    #expect(!reader.shouldReveal(100, id: "first", now: now))
    #expect(reader.shouldReveal(100, id: "another-piece", now: now))
    #expect(!reader.shouldReveal(131, id: "late", now: now + .seconds(1)))
    reader.reset()
    #expect(!reader.shouldReveal(101, id: "different-chat", now: now))
  }

  @Test func prependedWorkChangesTheRunAnchorWithoutReplayingItsFade() {
    let reader = ReadingPosition()
    let rect = CGRect(x: 0, y: -6, width: 300, height: 40)
    reader.measure("run:a1", .init(rect: rect, contentY: 0, viewportHeight: 120), position: .constant(ScrollPosition()))
    reader.begin(100..<102, following: false)
    let calls = TXCalls()
    let earlier = [calls.call("tree")]
    let newer = [calls.call("cat")]
    let messages = [TXF.assistant("a0", "", earlier)] + TXF.results(earlier)
      + [TXF.assistant("a1", "", newer)] + TXF.results(newer) + [TXF.assistant("end", "Done")]
    reader.reconcile(TranscriptSnapshot(TXF.group(messages, size: 120)))
    #expect(reader.target?.id == "run:a0" && reader.target?.y == -6)
    #expect(!reader.shouldReveal(100, id: "run:a0"))
  }

  @Test func evictedAnchorCanBeRecoveredOnlyUntilRemountOrUserScroll() {
    let reader = ReadingPosition()
    let sample = ReadingPosition.Sample(rect: CGRect(x: 0, y: -20, width: 210, height: 90),
      contentY: 560, viewportHeight: 180)
    reader.measure("line", sample, position: .constant(ScrollPosition()))
    reader.begin(96..<192, following: false)
    #expect(reader.missingAnchor == nil)
    reader.remove("line")
    #expect(reader.missingAnchor == "line")
    reader.measure("line", sample, position: .constant(ScrollPosition()))
    #expect(reader.missingAnchor == nil)
    reader.remove("line")
    reader.cancel()
    #expect(reader.missingAnchor == nil)
  }

  @Test func capturesVisibleRowOnlyAndReleasesOnGesture() {
    let reader = ReadingPosition()
    func sample(_ id: String, _ y: CGFloat) {
      let rect = CGRect(x: 0, y: y, width: 200, height: 44)
      reader.measure(id, .init(rect: rect, contentY: y + 300, viewportHeight: 120), position: .constant(ScrollPosition()))
    }
    sample("offscreen", -80)
    sample("near", -8)
    sample("next", 42)
    reader.begin(0..<96, following: false)
    #expect(reader.target?.id == "near" && reader.target?.y == -8)
    sample("near", 280)
    reader.cancel()
    #expect(reader.target == nil)
    reader.begin(0..<96, following: true)
    #expect(reader.target == nil)
    reader.remove("near")
    reader.begin(0..<96, following: false)
    #expect(reader.target?.id == "next")
    reader.reset()
    reader.begin(0..<96, following: false)
    #expect(reader.target == nil)
  }
}
