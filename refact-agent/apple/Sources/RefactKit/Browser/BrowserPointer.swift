import Foundation

/// Pointer input v2, mirroring `projectBrowserFrame.ts`: samples are batched per display frame, joined
/// while they wait, and reconciled against the presses the page holds before they are posted.
enum PointerPhase: String, Sendable { case move, down, up }
enum PointerButton: String, Sendable, CaseIterable { case none, left, middle, right }

struct BrowserPointerEvent: Equatable, Sendable {
  var phase: PointerPhase
  var x: Double
  var y: Double
  var button: PointerButton
  var buttons: Int
  var clickCount: Int
  var t: Double
  /// The press a down starts and its up ends; never posted.
  var press: Int?

  var wire: JSON {
    .object([
      "phase": .string(phase.rawValue), "x": .number(x), "y": .number(y),
      "button": .string(button.rawValue), "buttons": .number(Double(buttons)),
      "click_count": .number(Double(clickCount)), "t": .number(max(0, t.rounded())),
    ])
  }
}

struct PointerSample: Equatable, Sendable {
  var event: BrowserPointerEvent
  var modifiers: [String]
}

struct PointerBatch: Equatable, Sendable {
  var modifiers: [String]
  var samples: [PointerSample]
}

enum PointerBits {
  static func bit(_ button: PointerButton) -> Int {
    switch button {
    case .none: return 0
    case .left: return 1
    case .right: return 2
    case .middle: return 4
    }
  }

  static func held(_ buttons: Int) -> PointerButton {
    if buttons & 1 != 0 { return .left }
    if buttons & 4 != 0 { return .middle }
    if buttons & 2 != 0 { return .right }
    return .none
  }
}

/// Collects pointer events for one display frame: hover moves coalesce to the latest, the path of a held
/// button is kept (decimated to `minPathDistance`), presses and releases are never dropped. A flush hands
/// the events over in batches of at most 16 with one set of modifiers.
final class PointerBatcher {
  static let minPathDistance = 2.0
  static let pendingMax = 64
  private(set) var pending: [PointerSample] = []
  private var scheduled = false
  private var generation = 0
  private var lastHeld: (x: Double, y: Double)?
  private let deliver: (PointerBatch) -> Void
  private let schedule: (@escaping () -> Void) -> Void

  init(
    deliver: @escaping (PointerBatch) -> Void,
    schedule: @escaping (@escaping () -> Void) -> Void = { work in
      DispatchQueue.main.asyncAfter(deadline: .now() + 1.0 / 60.0, execute: work)
    }
  ) {
    self.deliver = deliver
    self.schedule = schedule
  }

  func push(_ sample: PointerSample) {
    let event = sample.event
    let last = pending.last?.event
    if event.phase == .move && event.buttons == 0 {
      if last?.phase == .move && last?.buttons == 0 {
        pending[pending.count - 1] = sample
      } else {
        pending.append(sample)
      }
    } else if event.phase == .move {
      if let held = lastHeld, hypot(event.x - held.x, event.y - held.y) < Self.minPathDistance {
        return
      }
      lastHeld = (event.x, event.y)
      if pending.count >= Self.pendingMax, last?.phase == .move, last?.buttons != 0 {
        pending[pending.count - 1] = sample
      } else {
        pending.append(sample)
      }
    } else {
      lastHeld = event.buttons != 0 ? (event.x, event.y) : nil
      pending.append(sample)
    }
    if !scheduled {
      scheduled = true
      let token = generation
      schedule { [weak self] in
        guard let self, self.generation == token else { return }
        self.scheduled = false
        self.flush()
      }
    }
  }

  /// Hands every pending event over now (before a key, wheel or menu so the order is kept).
  func flush() {
    generation += 1
    scheduled = false
    while !pending.isEmpty {
      let modifiers = pending[0].modifiers
      var count = 1
      while count < BrowserWire.pointerEventsMax, count < pending.count,
        pending[count].modifiers == modifiers
      {
        count += 1
      }
      let samples = Array(pending.prefix(count))
      pending.removeFirst(count)
      deliver(PointerBatch(modifiers: modifiers, samples: samples))
    }
  }

  /// The frame under the pointer changed: presses and moves seen on the old one are not sent; releases are.
  func discardStale() {
    pending = pending.filter { $0.event.phase == .up }
    lastHeld = nil
  }

  func dispose() {
    generation += 1
    scheduled = false
    pending = []
  }
}

enum PointerPath {
  private static func deviation(
    _ before: BrowserPointerEvent, _ point: BrowserPointerEvent, _ after: BrowserPointerEvent
  ) -> Double {
    let dx = after.x - before.x
    let dy = after.y - before.y
    let length = hypot(dx, dy)
    if length == 0 { return hypot(point.x - before.x, point.y - before.y) }
    return abs(dx * (before.y - point.y) - dy * (before.x - point.x)) / length
  }

  /// `mergePointerSamples`: joins two waiting batches into one of at most 16 events (hover moves collapse to
  /// the latest). A longer result is refused unless the queue is `full`: then the moves whose removal bends
  /// the path least are dropped. Presses and releases are never dropped; nil when they alone do not fit.
  static func merge(_ first: [PointerSample], _ second: [PointerSample], full: Bool) -> [PointerSample]? {
    var events: [PointerSample] = []
    for sample in first + second {
      if sample.event.phase == .move, sample.event.buttons == 0, let last = events.last,
        last.event.phase == .move, last.event.buttons == 0
      {
        events[events.count - 1] = sample
      } else {
        events.append(sample)
      }
    }
    if events.count <= BrowserWire.pointerEventsMax { return events }
    if !full { return nil }
    while events.count > BrowserWire.pointerEventsMax {
      var flattest = -1
      var least = Double.infinity
      if events.count >= 3 {
        for index in 1..<(events.count - 1) {
          let (a, b, c) = (events[index - 1].event, events[index].event, events[index + 1].event)
          guard a.phase == .move, b.phase == .move, c.phase == .move else { continue }
          let cost = deviation(a, b, c)
          if cost < least {
            least = cost
            flattest = index
          }
        }
      }
      if flattest < 0 { return nil }
      events.remove(at: flattest)
    }
    return events
  }
}

/// The buttons the page holds for one view, by press (`PointerPressLedger`). A release goes out only for the
/// press the page holds, unconfirmed releases are sent again first, and `buttons` masks describe what the
/// page holds.
final class PointerPressLedger {
  static let releaseAttempts = 3

  private struct Held {
    var press: Int
    var x: Double
    var y: Double
    var owed: Bool
    var attempts: Int
  }

  private var held: [PointerButton: Held] = [:]
  private static let order: [PointerButton] = [.left, .middle, .right]

  var owed: Bool { held.values.contains { $0.owed } }
  var pressed: Bool { !held.isEmpty }

  func clear() { held.removeAll() }

  private static func mask(_ held: [PointerButton: Held]) -> Int {
    held.keys.reduce(0) { $0 | PointerBits.bit($1) }
  }

  private static func release(
    _ held: inout [PointerButton: Held], _ button: PointerButton, _ press: Held, _ t: Double
  ) -> BrowserPointerEvent {
    held.removeValue(forKey: button)
    return BrowserPointerEvent(
      phase: .up, x: press.x, y: press.y, button: button, buttons: mask(held), clickCount: 1, t: t,
      press: press.press)
  }

  /// The events to post for `samples`, in order: unconfirmed releases first, then what still applies.
  func reconcile(_ samples: [PointerSample], now: Double) -> [BrowserPointerEvent] {
    var local = held
    var events: [BrowserPointerEvent] = []
    for button in Self.order {
      if let press = local[button], press.owed {
        events.append(Self.release(&local, button, press, now))
      }
    }
    for sample in samples {
      var event = sample.event
      if event.phase == .move {
        let buttons = event.buttons & Self.mask(local)
        event.buttons = buttons
        event.button = PointerBits.held(buttons)
        event.press = nil
        events.append(event)
        continue
      }
      guard event.button != .none, let press = event.press else { continue }
      let current = local[event.button]
      if event.phase == .down {
        if let current { events.append(Self.release(&local, event.button, current, event.t)) }
        local[event.button] = Held(press: press, x: event.x, y: event.y, owed: false, attempts: 0)
        event.buttons = Self.mask(local)
        events.append(event)
      } else if current?.press == press {
        local.removeValue(forKey: event.button)
        event.buttons = Self.mask(local)
        events.append(event)
      }
    }
    return events
  }

  /// The view lets go of every button (blur, hidden window, disappearance): each held press is owed.
  func releaseAll() {
    for key in held.keys { held[key]?.owed = true }
  }

  enum Outcome: Sendable { case sent, refused, failed }

  /// Records how posted events ended: a sent press is held and a sent release ends it; a refused or failed
  /// press is not held; an unconfirmed release stays owed for a few attempts.
  func settle(_ events: [BrowserPointerEvent], _ outcome: Outcome) {
    for event in events {
      guard event.button != .none, let press = event.press else {
        if event.phase == .move && outcome == .sent {
          for key in held.keys where held[key]?.owed == false {
            held[key]?.x = event.x
            held[key]?.y = event.y
          }
        }
        continue
      }
      if event.phase == .down {
        if outcome == .sent {
          held[event.button] = Held(press: press, x: event.x, y: event.y, owed: false, attempts: 0)
        }
        continue
      }
      guard let current = held[event.button], current.press == press else { continue }
      if outcome == .sent {
        held.removeValue(forKey: event.button)
      } else {
        owe(event.button, attempted: true)
      }
    }
  }

  /// Samples that were never posted: their releases are still owed; their presses never happened.
  func unsent(_ samples: [PointerSample]) {
    for sample in samples where sample.event.phase == .up && sample.event.button != .none {
      if let current = held[sample.event.button], current.press == sample.event.press {
        owe(sample.event.button, attempted: false)
      }
    }
  }

  private func owe(_ button: PointerButton, attempted: Bool) {
    guard var press = held[button] else { return }
    press.owed = true
    if attempted { press.attempts += 1 }
    if press.attempts >= Self.releaseAttempts {
      held.removeValue(forKey: button)
    } else {
      held[button] = press
    }
  }
}
