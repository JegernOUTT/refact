import SwiftUI

@MainActor final class ReadingPosition {
  struct Sample: Equatable {
    let rect: CGRect
    let contentY: CGFloat
    let viewportHeight: CGFloat
  }

  #if os(macOS)
    weak var scrollView: NSScrollView?
  #elseif os(iOS)
    weak var scrollView: UIScrollView?
  #endif
  private var samples: [String: Sample] = [:]
  private(set) var target: (id: String, y: CGFloat)?
  private var correction: Task<Void, Never>?
  private var recovery: Task<Void, Never>?
  private var remaining = 0
  private var expires: ContinuousClock.Instant = .now
  private var incoming: Range<Int> = 0..<0
  private var arrival: ContinuousClock.Instant = .now
  private var seen = Set<String>()

  func begin(_ range: Range<Int>, following: Bool, now: ContinuousClock.Instant = .now) {
    cancel()
    incoming = range
    arrival = now
    seen.removeAll(keepingCapacity: true)
    if !following { capture() }
  }

  func shouldReveal(_ index: Int, id: String, now: ContinuousClock.Instant = .now) -> Bool {
    incoming.contains(index) && now - arrival < .milliseconds(750) && !seen.contains(id)
  }

  func markRevealed(_ id: String) {
    seen.insert(id)
  }

  func cancel() {
    target = nil
    recovery?.cancel()
    recovery = nil
    correction?.cancel()
    correction = nil
  }

  private func capture() {
    let visible = samples.filter { $0.value.rect.maxY > 0 && $0.value.rect.minY < $0.value.viewportHeight }
    guard let first = visible.min(by: { abs($0.value.rect.minY) < abs($1.value.rect.minY) }) else { return }
    target = (first.key, first.value.rect.minY)
    remaining = 6
    expires = .now + .seconds(2)
  }

  func reconcile(_ rows: TranscriptSnapshot) {
    guard let target, target.id.hasPrefix("run:"), .now < expires else { return }
    let memberID = String(target.id.dropFirst(4))
    for row in rows {
      guard case .run(let run) = row, run.members.contains(where: { $0.key == memberID }) else { continue }
      if run.id != target.id {
        self.target = (run.id, target.y)
        seen.insert(run.id)
      }
      return
    }
  }

  var missingAnchor: String? {
    guard let target, .now < expires, samples[target.id] == nil else { return nil }
    return target.id
  }

  #if os(iOS)
    func restoreIfEvicted(_ position: Binding<ScrollPosition>) {
      guard target != nil else { return }
      recovery?.cancel()
      recovery = Task { @MainActor [weak self] in
        do { try await Task.sleep(for: .milliseconds(80)) } catch { return }
        guard let self, let id = self.missingAnchor else { return }
        position.wrappedValue.scrollTo(id: id, anchor: .top)
      }
    }
  #endif

  func remove(_ id: String) { samples[id] = nil }

  func reset() {
    cancel()
    incoming = 0..<0
    samples.removeAll()
    seen.removeAll()
  }

  func measure(_ id: String, _ sample: Sample, position: Binding<ScrollPosition>) {
    guard sample.rect.minY.isFinite, sample.contentY.isFinite else { return }
    if target?.id != id && (sample.rect.maxY < 0 || sample.rect.minY > sample.viewportHeight) {
      samples[id] = nil
      return
    }
    samples[id] = sample
    guard target?.id == id, correction == nil, remaining > 0, .now < expires else { return }
    correction = Task { @MainActor [weak self] in
      // Let native anchoring settle before applying only the remaining offset.
      try? await Task.sleep(for: .milliseconds(16))
      guard !Task.isCancelled, let self else { return }
      self.correction = nil
      guard let target = self.target, let current = self.samples[target.id],
        abs(current.rect.minY - target.y) > 1 else { return }
      self.remaining -= 1
      #if os(macOS)
        if let scroll = self.scrollView {
          let clip = scroll.contentView
          var bounds = clip.bounds
          bounds.origin.y += current.rect.minY - target.y
          clip.scroll(to: clip.constrainBoundsRect(bounds).origin)
          scroll.reflectScrolledClipView(clip)
          return
        }
      #elseif os(iOS)
        if let scroll = self.scrollView {
          guard !scroll.isTracking, !scroll.isDragging, !scroll.isDecelerating else { return }
          let lower = -scroll.adjustedContentInset.top
          let upper = scroll.contentSize.height - scroll.bounds.height + scroll.adjustedContentInset.bottom
          let next = scroll.contentOffset.y + current.rect.minY - target.y
          scroll.setContentOffset(CGPoint(x: scroll.contentOffset.x, y: max(lower, min(upper, next))), animated: false)
          return
        }
      #endif
      let offset = max(0, current.contentY - target.y)
      position.wrappedValue.scrollTo(y: offset)
    }
  }
}

struct ReadingRow: ViewModifier {
  let id: String
  let index: Int
  let tracker: ReadingPosition?
  @Environment(\.accessibilityReduceMotion) private var reduce
  @State private var revealed = false
  @Environment(\.historyPosition) private var position

  func body(content: Content) -> some View {
    let fresh = !reduce && tracker?.shouldReveal(index, id: id) == true
    content
      .opacity(fresh && !revealed ? 0.35 : 1)
      .onAppear {
        guard fresh, !revealed else { return }
        tracker?.markRevealed(id)
        withAnimation(.easeOut(duration: 0.2)) { revealed = true }
      }
      .onGeometryChange(for: ReadingPosition.Sample.self) { proxy in
        ReadingPosition.Sample(rect: proxy.frame(in: .scrollView(axis: .vertical)),
          contentY: proxy.frame(in: .named("transcript-content")).minY,
          viewportHeight: proxy.bounds(of: .scrollView(axis: .vertical))?.height ?? 0)
      } action: { sample in
        if let position { tracker?.measure(id, sample, position: position) }
      }
      .onDisappear { tracker?.remove(id) }
  }
}

extension EnvironmentValues {
  @Entry var historyPosition: Binding<ScrollPosition>? = nil
}

struct HistoryEntrance: ViewModifier {
  var enabled = true
  @Environment(\.accessibilityReduceMotion) private var reduce
  @State private var shown = false

  func body(content: Content) -> some View {
    content.opacity(!enabled || reduce || shown ? 1 : 0.35)
      .onAppear {
        guard !shown else { return }
        withAnimation(reduce || !enabled ? nil : .easeOut(duration: 0.2)) { shown = true }
      }
  }
}

struct HistoryLoading: View {
  let label: String
  var compact = false

  var body: some View {
    Group {
      if compact {
        ProgressView().controlSize(.small).frame(width: 20, height: 20)
          .accessibilityLabel(label)
      } else {
        ProgressView { Text(label) }
      }
    }
    .progressViewStyle(.circular)
    .allowsHitTesting(false)
  }
}

#if os(macOS)
  struct ReadingScrollHost: NSViewRepresentable {
    let tracker: ReadingPosition
    final class Host: NSView {
      weak var tracker: ReadingPosition?
      override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        if window != nil { tracker?.scrollView = enclosingScrollView }
      }
    }
    func makeNSView(context: Context) -> Host {
      let host = Host()
      host.tracker = tracker
      return host
    }
    func updateNSView(_ host: Host, context: Context) {
      if let scroll = host.enclosingScrollView { tracker.scrollView = scroll }
    }
  }
#endif

#if os(iOS)
  struct ReadingScrollHost: UIViewRepresentable {
    let tracker: ReadingPosition
    final class Host: UIView {
      weak var tracker: ReadingPosition?
      override func didMoveToWindow() {
        super.didMoveToWindow()
        var ancestor = superview
        while let view = ancestor {
          if let scroll = view as? UIScrollView {
            tracker?.scrollView = scroll
            return
          }
          ancestor = view.superview
        }
      }
    }
    func makeUIView(context: Context) -> Host {
      let host = Host()
      host.tracker = tracker
      return host
    }
    func updateUIView(_ view: Host, context: Context) { view.tracker = tracker }
  }
#endif
