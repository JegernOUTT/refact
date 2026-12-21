import Foundation
import SwiftUI

// Stream coalesced updates through the same block tree as the final full parse.
// Only the live tail is reparsed. The writing indicator never participates in layout.

/// Incremental split of streaming Markdown into committed chunks and a live tail.
///
/// A boundary is a line that follows a blank line, starts in column 0 outside
/// any fence or math block, and is not a list marker. A boundary is committed
/// only when the next boundary is already complete and parsing the chunk
/// together with the following block gives exactly the blocks of both parts, so
/// the committed blocks plus the parsed tail always equal a full parse. Link
/// reference definitions (`]:`) affect earlier blocks and disable the split, as
/// on the web.
struct RichStreamSplit: Sendable {
  /// Smallest committed chunk, in UTF-8 bytes (the web's `MIN_BLOCK_CHARS`).
  static let minChunkBytes = 768

  struct Chunk: Sendable, Equatable {
    let text: String
    let blocks: [RichBlock]
  }

  private(set) var source = ""
  private(set) var chunks: [Chunk] = []
  private(set) var committedBlocks: [RichBlock] = []
  /// Text not yet committed; parsed on every render.
  private(set) var tail = ""
  /// The split is off: the whole text is parsed on every render.
  private(set) var disabled = false

  private var tailBytes: [UInt8] = []
  private var scanned = 0
  private var fenceChar: UInt8 = 0
  private var fenceCount = 0
  private var mathCloser: [UInt8] = []
  private var previousBlank = false
  private var candidates: [Int] = []

  init() {}

  /// Advances to `text`. Appended text resumes where the last call stopped;
  /// any other change starts over.
  mutating func advance(_ text: String) {
    if !Self.isAppend(text, to: source) { self = RichStreamSplit() }
    let appended = text.utf8.dropFirst(source.utf8.count)
    let bracket = source.utf8.last == 93
    source = text
    let limit = RichMarkdown.maxCharacters
    if disabled || (text.utf8.count > limit && text.utf16.count > limit)
      || Self.requiresFullParse(appended, afterBracket: bracket)
    {
      self = RichStreamSplit()
      source = text
      tail = text
      disabled = true
      return
    }
    let offset = tailBytes.count
    tailBytes.append(contentsOf: appended)
    scan(tailBytes, from: offset)
    commit(tailBytes)
    tail = chunks.isEmpty ? text : String(decoding: tailBytes, as: UTF8.self)
  }

  // A replacement may be canonically equivalent but differ in byte offsets.
  static func isAppend(_ next: String, to old: String) -> Bool {
    guard !old.isEmpty else { return true }
    guard next.utf8.count >= old.utf8.count else { return false }
    var prior = old
    var current = next
    return prior.withUTF8 { prefix in
      current.withUTF8 { bytes in
        memcmp(bytes.baseAddress!, prefix.baseAddress!, prefix.count) == 0
      }
    }
  }

  /// Blocks for the current text: committed blocks followed by the parsed tail.
  func blocks() -> [RichBlock] {
    if disabled { return RichMarkdown.parse(source).blocks }
    guard tail.contains(where: { !$0.isWhitespace }) else { return committedBlocks }
    return committedBlocks + RichMarkdown.parse(tail).blocks
  }

  // MARK: Scanning

  private mutating func scan(_ b: [UInt8], from offset: Int) {
    for end in offset..<b.count where b[end] == 10 {
      line(b, scanned, end)
      scanned = end + 1
    }
  }

  private mutating func line(_ b: [UInt8], _ start: Int, _ end: Int) {
    let line = b[start..<end]
    if fenceCount > 0 {
      if Self.closesFence(line, char: fenceChar, count: fenceCount) { fenceCount = 0 }
      previousBlank = false
      return
    }
    if !mathCloser.isEmpty {
      if Self.trimmed(line).reversed().starts(with: mathCloser.reversed()) { mathCloser = [] }
      previousBlank = false
      return
    }
    if line.allSatisfy(Self.isSpaceOrTab) {
      previousBlank = true
      return
    }
    if previousBlank, start > 0, !Self.isSpaceOrTab(b[start]), !Self.isListMarker(line) {
      candidates.append(start)
    }
    previousBlank = false
    if let fence = Self.openFence(line) {
      fenceChar = fence.char
      fenceCount = fence.count
    } else if let closer = Self.openMath(line) {
      mathCloser = closer
    }
  }

  private mutating func commit(_ b: [UInt8]) {
    guard candidates.count >= 2 else { return }
    var start = 0
    var consumed = 0
    while consumed + 1 < candidates.count {
      let boundary = candidates[consumed]
      let next = candidates[consumed + 1]
      consumed += 1
      guard boundary - start >= Self.minChunkBytes else { continue }
      let chunk = String(decoding: b[start..<boundary], as: UTF8.self)
      let following = String(decoding: b[boundary..<next], as: UTF8.self)
      let chunkBlocks = RichMarkdown.parse(chunk).blocks
      let joint = RichMarkdown.parse(chunk + following).blocks
      guard joint == chunkBlocks + RichMarkdown.parse(following).blocks else { continue }
      chunks.append(Chunk(text: chunk, blocks: chunkBlocks))
      committedBlocks += chunkBlocks
      start = boundary
    }
    candidates.removeFirst(consumed)
    if start > 0 {
      tailBytes.removeFirst(start)
      scanned -= start
      candidates[0] -= start
    }
  }

  // MARK: Line rules (mirroring `RichMarkdown`)

  private static func isSpaceOrTab(_ c: UInt8) -> Bool { c == 32 || c == 9 }

  /// A CR or a possible reference definition, including `]:` split across tokens.
  private static func requiresFullParse(_ bytes: Substring.UTF8View, afterBracket: Bool) -> Bool {
    var bracket = afterBracket
    for byte in bytes {
      if byte == 13 || (bracket && byte == 58) { return true }
      bracket = byte == 93
    }
    return false
  }

  private static func indent(_ line: ArraySlice<UInt8>) -> (cols: Int, index: Int) {
    var cols = 0
    var i = line.startIndex
    while i < line.endIndex, isSpaceOrTab(line[i]) {
      cols += line[i] == 9 ? 4 - cols % 4 : 1
      i += 1
    }
    return (cols, i)
  }

  private static func trimmed(_ line: ArraySlice<UInt8>) -> ArraySlice<UInt8> {
    var lo = line.startIndex
    var hi = line.endIndex
    while lo < hi, isSpaceOrTab(line[lo]) { lo += 1 }
    while hi > lo, isSpaceOrTab(line[hi - 1]) { hi -= 1 }
    return line[lo..<hi]
  }

  private static func openFence(_ line: ArraySlice<UInt8>) -> (char: UInt8, count: Int)? {
    let (cols, i) = indent(line)
    guard cols <= 3, i < line.endIndex, line[i] == 96 || line[i] == 126 else { return nil }
    let char = line[i]
    var j = i
    while j < line.endIndex, line[j] == char { j += 1 }
    guard j - i >= 3 else { return nil }
    if char == 96, line[j...].contains(96) { return nil }
    return (char, j - i)
  }

  private static func closesFence(_ line: ArraySlice<UInt8>, char: UInt8, count: Int) -> Bool {
    let (cols, i) = indent(line)
    guard cols <= 3 else { return false }
    var j = i
    while j < line.endIndex, line[j] == char { j += 1 }
    return j - i >= count && line[j...].allSatisfy(isSpaceOrTab)
  }

  /// Closer of a math block left open by `line`, or `nil`.
  private static func openMath(_ line: ArraySlice<UInt8>) -> [UInt8]? {
    let (cols, i) = indent(line)
    guard cols <= 3 else { return nil }
    let rest = line[i...]
    let closer: [UInt8]
    if rest.starts(with: [36, 36]) {
      closer = [36, 36]
    } else if rest.starts(with: [92, 91]) {
      closer = [92, 93]
    } else {
      return nil
    }
    let first = trimmed(rest.dropFirst(2))
    if first.count >= closer.count, first.reversed().starts(with: closer.reversed()) { return nil }
    return closer
  }

  /// A bullet (`-`, `*`, `+`) or ordered (`1.`, `1)`) marker in column 0.
  private static func isListMarker(_ line: ArraySlice<UInt8>) -> Bool {
    guard let first = line.first else { return false }
    func ends(_ index: Int) -> Bool { index >= line.endIndex || isSpaceOrTab(line[index]) }
    if first == 45 || first == 42 || first == 43 { return ends(line.startIndex + 1) }
    var i = line.startIndex
    while i < line.endIndex, i - line.startIndex < 9, line[i] >= 48, line[i] <= 57 { i += 1 }
    guard i > line.startIndex, i < line.endIndex, line[i] == 46 || line[i] == 41 else { return false }
    return ends(i + 1)
  }
}

/// Owns a split and renders off the main thread.
actor RichStreamRenderer {
  private var split = RichStreamSplit()

  func render(_ text: String) -> [RichBlock] {
    split.advance(text)
    return split.blocks()
  }
}

/// Throttled, off-main rendering state for one streaming message.
@MainActor
final class RichStreamModel: ObservableObject {
  #if os(watchOS)
    nonisolated static let defaultInterval: Duration = .milliseconds(150)
  #else
    nonisolated static let defaultInterval: Duration = .milliseconds(64)
  #endif
  /// Largest first paint parsed synchronously so the row never appears empty.
  nonisolated static let firstPaintBytes = RichDocumentCache.immediateBytes

  @Published private(set) var blocks: [RichBlock] = []
  /// The text `blocks` describe.
  private(set) var shownText = ""
  /// Renders published so far; used by tests to check throttling.
  private(set) var renders = 0

  private var latest: String
  private var streaming: Bool
  private var worker: Task<Void, Never>?
  private let renderer = RichStreamRenderer()
  private let interval: Duration

  init(text: String, streaming: Bool, interval: Duration = RichStreamModel.defaultInterval) {
    self.latest = text
    self.streaming = streaming
    self.interval = interval
    if streaming { paintFirst(text) }
  }

  var isRendering: Bool { worker != nil }

  func update(_ text: String, streaming: Bool) {
    latest = text
    self.streaming = streaming
    guard streaming else {
      worker?.cancel()
      worker = nil
      return
    }
    if !shownText.isEmpty, RichStreamSplit.isAppend(text, to: shownText) {
      if !text.utf8.elementsEqual(shownText.utf8) { schedule(delay: true) }
    } else {
      paintFirst(text)
    }
  }

  func liveDocument(for text: String) -> RichDocument? {
    guard !shownText.isEmpty, RichStreamSplit.isAppend(text, to: shownText) else { return nil }
    return RichDocument(blocks: blocks)
  }

  private func paintFirst(_ text: String) {
    guard Self.visible(text) else { return }
    if text.utf8.count <= Self.firstPaintBytes {
      apply(text, RichMarkdown.parse(text).blocks)
    } else {
      schedule(delay: false)
    }
  }

  private func schedule(delay: Bool) {
    guard worker == nil else { return }
    let interval = interval
    worker = Task { [weak self] in
      var wait = delay
      while true {
        if wait { try? await Task.sleep(for: interval) }
        wait = true
        guard let self, !Task.isCancelled else { return }
        let text = self.latest
        guard self.streaming, !text.utf8.elementsEqual(self.shownText.utf8) else {
          self.worker = nil
          return
        }
        let blocks = await self.renderer.render(text)
        guard !Task.isCancelled else { return }
        if RichStreamSplit.isAppend(self.latest, to: text) { self.apply(text, blocks) }
      }
    }
  }

  private func apply(_ text: String, _ blocks: [RichBlock]) {
    shownText = text
    renders += 1
    self.blocks = blocks
  }

  static func visible(_ text: String) -> Bool { text.contains { !$0.isWhitespace } }
}

/// Assistant prose that may still be streaming.
struct StreamingRichContent: View {
  let text: String
  let streaming: Bool
  let api: APIClient
  let chatID: String
  @StateObject private var model: RichStreamModel

  init(text: String, streaming: Bool, api: APIClient, chatID: String) {
    self.text = text
    self.streaming = streaming
    self.api = api
    self.chatID = chatID
    _model = StateObject(wrappedValue: RichStreamModel(text: text, streaming: streaming))
  }

  var body: some View {
    RichPreparedDocument(text: text, streaming: streaming, live: model.liveDocument(for: text)) { document in
      content(document.blocks)
    }
    .onChange(of: RichSource(text: text)) { _, new in model.update(new.text, streaming: streaming) }
    .onChange(of: streaming) { _, new in model.update(text, streaming: new) }
    .onDisappear { model.update(text, streaming: false) }
    .onAppear { if streaming { model.update(text, streaming: true) } }
  }

  @ViewBuilder private func content(_ blocks: [RichBlock]) -> some View {
    #if os(watchOS)
      RichWatchBlocks(blocks: blocks, context: RichContext(api: api, chatID: chatID))
        .frame(maxWidth: .infinity, alignment: .leading)
    #else
      RichDocumentView(
        document: RichDocument(blocks: blocks), context: RichContext(api: api, chatID: chatID)
      )
      .frame(maxWidth: .infinity, alignment: .leading)
      .overlay(alignment: .bottomLeading) {
        if streaming {
          RichStreamingCaret(block: blocks.last)
            .equatable()
            .allowsHitTesting(false)
            .accessibilityHidden(true)
        }
      }
    #endif
  }
}

/// Timing of the writing caret: `writing-caret` runs over
/// `--rf-motion-spin-duration` (4 × 0.32 s) with `step-end` and dims to 0.26
/// halfway through.
enum RichStreamingCaretStyle {
  static let period: TimeInterval = 1.28
  static let dimmed = 0.26

  static func opacity(at date: Date, reduceMotion: Bool) -> Double {
    if reduceMotion { return 1 }
    let phase = date.timeIntervalSinceReferenceDate.truncatingRemainder(dividingBy: period)
    return phase < period / 2 ? 1 : dimmed
  }
}

/// An invisible copy of the trailing paragraph or heading with a visible caret
/// after its last character. Laid over the real text it lines up exactly and
/// leaves layout, selection and accessibility untouched.
struct RichCaretGhost: Equatable {
  static let caret = "\u{2009}|"

  let sizing: AttributedString
  let caret: AttributedString
  let font: Font?

  init?(block: RichBlock) {
    let content: [RichInline]
    switch block {
    case .paragraph(let inlines):
      content = inlines
      font = nil
    case .heading(let level, let inlines):
      content = inlines
      font = RichAttributed.headingFont(level)
    default:
      return nil
    }
    var clear = RichAttributed.make(content)
    clear.foregroundColor = .clear
    clear.backgroundColor = nil
    clear.strikethroughStyle = nil
    clear.underlineStyle = nil
    clear.link = nil
    var mark = AttributedString(Self.caret)
    mark.foregroundColor = .accentColor
    mark.inlinePresentationIntent = .stronglyEmphasized
    sizing = clear
    caret = clear + mark
  }
}

enum RichStreamIndicator: Equatable {
  case inline(RichCaretGhost)
  case edge

  init(_ block: RichBlock?) {
    guard let block else { self = .edge; return }
    if case .paragraph(let content) = block, RichMathHTML.needsTypesetting(content) {
      self = .edge
    } else if let ghost = RichCaretGhost(block: block) {
      self = .inline(ghost)
    } else {
      self = .edge
    }
  }
}

#if !os(watchOS)
  private struct RichStreamingCaret: View, Equatable {
    let block: RichBlock?

    var body: some View {
      switch RichStreamIndicator(block) {
      case .inline(let ghost):
        Text(ghost.sizing)
          .font(ghost.font)
          .fixedSize(horizontal: false, vertical: true)
          .hidden()
          .frame(maxWidth: .infinity, alignment: .leading)
          .overlay(alignment: .topLeading) {
            Text(ghost.caret)
              .font(ghost.font)
              .fixedSize(horizontal: false, vertical: true)
              .modifier(RichStreamPulse())
          }
      case .edge:
        Capsule().fill(Color.accentColor)
          .frame(width: 21, height: 3)
          .offset(y: 5)
          .modifier(RichStreamPulse())
      }
    }
  }

  private struct RichStreamPulse: ViewModifier {
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    func body(content: Content) -> some View {
      if reduceMotion {
        content
      } else {
        TimelineView(.periodic(from: .now, by: RichStreamingCaretStyle.period / 2)) { timeline in
          let opacity = RichStreamingCaretStyle.opacity(at: timeline.date, reduceMotion: false)
          content.opacity(opacity).animation(.easeInOut(duration: 0.38), value: opacity)
        }
      }
    }
  }
#endif
