#if !os(watchOS)
import SwiftUI

/// Nil context is native, display-only Markdown: no API, links, images or web views.
struct RichBlocksView: View {
  let blocks: [RichBlock]
  let context: RichContext?
  var spacing: CGFloat = 10

  var body: some View {
    RichRows(count: blocks.count, spacing: spacing) { index in
      RichBlockView(block: blocks[index], context: context)
    }
  }
}

struct RichBlockView: View {
  let block: RichBlock
  let context: RichContext?

  var body: some View {
    switch block {
    case .heading(let level, let content):
      Text(RichAttributed.make(content, links: context?.inert == false))
        .font(RichAttributed.headingFont(level))
        .fixedSize(horizontal: false, vertical: true)
        .padding(.top, level <= 2 ? 4 : 0)
        .accessibilityAddTraits(.isHeader)
        .textSelection(.enabled)
    case .paragraph(let content):
      if context != nil, RichMathHTML.needsTypesetting(content) {
        RichMathParagraph(content: content, links: context?.inert == false)
      } else {
        Text(RichAttributed.make(content, links: context?.inert == false))
          .fixedSize(horizontal: false, vertical: true)
          .textSelection(.enabled)
      }
    case .code(let language, let code, let closed):
      if context?.inert != false {
        RichCodeBlock(language: language, code: code, incomplete: !closed)
      } else {
        RichFenceView(language: language, code: code, closed: closed)
      }
    case .quote(let children):
      HStack(alignment: .top, spacing: 10) {
        RoundedRectangle(cornerRadius: 1.5, style: .continuous)
          .fill(.quaternary)
          .frame(width: 3)
        RichBlocksView(blocks: children, context: context, spacing: 8)
          .foregroundStyle(.secondary)
      }
      .fixedSize(horizontal: false, vertical: true)
    case .list(let list):
      RichListView(list: list, context: context)
    case .table(let table):
      RichTableView(table: table, links: context?.inert == false)
    case .rule:
      Divider().padding(.vertical, 4)
    case .math(let tex):
      if context == nil {
        RichMathSource(tex: tex)
      } else {
        RichMathBlock(tex: tex)
      }
    case .artifact(let link, let title):
      if let context, !context.inert {
        RichArtifactCard(link: link, title: title, context: context).id(link)
      } else {
        Text(verbatim: TranscriptWire.visible(title.isEmpty ? link.fileName : title))
          .foregroundStyle(.secondary).textSelection(.enabled)
      }
    case .image(let alt, let source, let link):
      if let context, !context.inert {
        RichImageView(alt: alt, source: RichImageSource(source), link: link, context: context)
      } else if context == nil {
        Label(TranscriptWire.visible(alt.isEmpty ? "Image" : alt), systemImage: "photo")
          .foregroundStyle(.secondary).textSelection(.enabled)
      } else {
        Text([alt, "(\(source))"].filter { !$0.isEmpty }.joined(separator: " "))
          .foregroundStyle(.secondary)
          .textSelection(.enabled)
      }
    }
  }
}

// MARK: - Lists

struct RichListView: View {
  let list: RichList
  let context: RichContext?

  var body: some View {
    RichRows(count: list.items.count, spacing: list.tight ? 4 : 8) { index in
      let item = list.items[index]
      HStack(alignment: .firstTextBaseline, spacing: 6) {
        marker(index: index, item: item)
        if item.blocks.count == 1, case .paragraph = item.blocks[0] {
          RichBlockView(block: item.blocks[0], context: context)
        } else {
          RichBlocksView(blocks: item.blocks, context: context, spacing: list.tight ? 4 : 8)
        }
      }
    }
  }

  @ViewBuilder
  private func marker(index: Int, item: RichListItem) -> some View {
    if let done = item.task {
      Image(systemName: done ? "checkmark.square.fill" : "square")
        .foregroundStyle(done ? AnyShapeStyle(.tint) : AnyShapeStyle(.secondary))
        .accessibilityLabel(done ? "Done" : "Not done")
    } else if list.ordered {
      Text("\(list.start + index).")
        .monospacedDigit()
        .foregroundStyle(.secondary)
        .frame(minWidth: 18, alignment: .trailing)
    } else {
      Text("•")
        .foregroundStyle(.secondary)
        .frame(minWidth: 10)
        .accessibilityHidden(true)
    }
  }
}

// MARK: - Tables

/// Sizes columns to their content up to a cap, wrapping long cells, so wide
/// tables scroll horizontally instead of squeezing.
struct RichTableLayout: Layout {
  let columns: Int
  var maxColumnWidth: CGFloat = 320
  var minColumnWidth: CGFloat = 44

  func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
    let (widths, heights) = measure(subviews)
    return CGSize(width: widths.reduce(0, +), height: heights.reduce(0, +))
  }

  func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
    let (widths, heights) = measure(subviews)
    var y = bounds.minY
    for row in heights.indices {
      var x = bounds.minX
      for column in 0..<columns {
        let index = row * columns + column
        guard index < subviews.count else { break }
        subviews[index].place(
          at: CGPoint(x: x, y: y), anchor: .topLeading,
          proposal: ProposedViewSize(width: widths[column], height: heights[row]))
        x += widths[column]
      }
      y += heights[row]
    }
  }

  private func measure(_ subviews: Subviews) -> ([CGFloat], [CGFloat]) {
    guard columns > 0 else { return ([], []) }
    let rows = (subviews.count + columns - 1) / columns
    var widths = Array(repeating: minColumnWidth, count: columns)
    for (index, view) in subviews.enumerated() {
      let ideal = view.sizeThatFits(.unspecified).width
      widths[index % columns] = max(widths[index % columns], min(ideal.rounded(.up), maxColumnWidth))
    }
    var heights = Array(repeating: CGFloat(0), count: rows)
    for (index, view) in subviews.enumerated() {
      let size = view.sizeThatFits(ProposedViewSize(width: widths[index % columns], height: nil))
      heights[index / columns] = max(heights[index / columns], size.height.rounded(.up))
    }
    return (widths, heights)
  }
}

struct RichTableView: View {
  let table: RichTable
  var links = true

  var body: some View {
    let columns = max(table.alignments.count, 1)
    let rows = [table.header] + table.rows
    ScrollView(.horizontal, showsIndicators: true) {
      RichTableLayout(columns: columns) {
        ForEach(0..<(rows.count * columns), id: \.self) { index in
          let row = index / columns
          let column = index % columns
          cell(rows[row].indices.contains(column) ? rows[row][column] : [], row: row, column: column)
        }
      }
    }
    .accessibilityElement(children: .contain)
    .accessibilityLabel("Table, \(columns) columns, \(table.rows.count) rows")
  }

  private func cell(_ content: [RichInline], row: Int, column: Int) -> some View {
    let alignment = table.alignments.indices.contains(column) ? table.alignments[column] : .none
    let frameAlignment: Alignment = alignment == .center ? .center : alignment == .right ? .trailing : .leading
    let textAlignment: TextAlignment = alignment == .center ? .center : alignment == .right ? .trailing : .leading
    return Text(RichAttributed.make(content, links: links))
      .font(row == 0 ? Font.callout.weight(.semibold) : .callout)
      .multilineTextAlignment(textAlignment)
      .textSelection(.enabled)
      .padding(.horizontal, 10)
      .padding(.vertical, 6)
      .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: frameAlignment)
      .background(row == 0 ? AnyShapeStyle(.quaternary.opacity(0.6)) : row % 2 == 0 ? AnyShapeStyle(.quaternary.opacity(0.25)) : AnyShapeStyle(.clear))
      .overlay(alignment: .bottom) {
        Rectangle().fill(.quaternary).frame(height: 0.5)
      }
  }
}

// MARK: - Block chrome

struct RichPreview<Actions: View, Content: View>: View {
  let title: String
  var subtitle: String?
  var zoom: Double?
  @ViewBuilder var actions: Actions
  @ViewBuilder var content: Content

  var body: some View {
    VStack(alignment: .leading, spacing: 0) {
      HStack(spacing: 8) {
        Text(title).font(.subheadline.weight(.medium)).layoutPriority(1)
        if let subtitle { Text(subtitle).font(.footnote).lineLimit(1) }
        Spacer(minLength: 4)
        if let zoom, zoom != 1 {
          Text("\(Int((zoom * 100).rounded()))%")
            .font(.footnote.monospacedDigit())
            .accessibilityLabel("Zoom \(Int((zoom * 100).rounded())) percent")
        }
        Menu { actions } label: {
          Label("\(title) actions", systemImage: "ellipsis")
            .labelStyle(.iconOnly)
            .frame(width: RichIconButton.target, height: RichIconButton.target)
            .contentShape(Rectangle())
        }
        .menuIndicator(.hidden)
        .menuStyle(.button)
        .buttonStyle(.borderless)
        .accessibilityLabel("\(title) actions")
      }.foregroundStyle(.secondary)
      content
    }
    .frame(maxWidth: .infinity, alignment: .leading)
  }
}

struct RichIconButton: View {
  let label: String
  let systemImage: String
  var disabled = false
  let action: () -> Void

  static let target = NativeLayout.target

  var body: some View {
    Button(action: action) {
      Label(label, systemImage: systemImage)
        .labelStyle(.iconOnly)
        .frame(width: Self.target, height: Self.target)
        .contentShape(Rectangle())
    }
    .buttonStyle(.borderless)
    .disabled(disabled)
    .help(label)
    .accessibilityLabel(label)
  }
}

struct RichCopyButton: View {
  let text: String
  var label = "Copy"
  @State private var copied = false
  @Environment(\.accessibilityReduceMotion) private var reduceMotion

  var body: some View {
    RichIconButton(label: copied ? "Copied" : label, systemImage: copied ? "checkmark" : "doc.on.doc") {
      RichPlatform.copy(text)
      withAnimation(reduceMotion ? nil : .easeOut(duration: 0.15)) { copied = true }
      Task {
        try? await Task.sleep(nanoseconds: 1_500_000_000)
        withAnimation(reduceMotion ? nil : .easeOut(duration: 0.15)) { copied = false }
      }
    }
  }
}

// MARK: - Code

/// Highlighted, selectable, horizontally scrolling code.
struct RichCodeText: View {
  let code: String
  let language: String
  var maxLines: Int?
  var wrap = false
  @Environment(\.colorScheme) private var scheme

  var body: some View {
    let shown = RichHighlighter.excerpt(code, lines: maxLines)
    let text = RichHighlightedText(shown, language: language, dark: scheme == .dark)
      .font(.system(.callout, design: .monospaced))
      .lineSpacing(3)
      .textSelection(.enabled)
      .lineLimit(nil)
      .fixedSize(horizontal: !wrap, vertical: true)
      #if !os(macOS)
      .accessibilityLabel(Text(verbatim: shown))
      #endif
      .padding(.vertical, 4)
    if wrap {
      text.frame(maxWidth: .infinity, alignment: .leading)
    } else {
      ScrollView(.horizontal, showsIndicators: true) { text }
        .accessibilityIdentifier("code-scroll")
    }
  }
}

struct RichCodeBlock: View {
  @Environment(\.followsTranscript) private var followsTranscript
  let language: String
  let code: String
  var incomplete = false
  @State private var expanded = false
  @State private var wrap = false

  var body: some View {
    let lines = code.reduce(into: 1) { count, character in if character.isNewline { count += 1 } }
    let long = lines > 60
    VStack(alignment: .leading, spacing: 4) {
      HStack(spacing: 6) {
        Text(RichHighlighter.displayName(language)).font(.subheadline.weight(.medium)).lineLimit(1)
        if incomplete { Text("Incomplete").font(.footnote) }
        else if lines > 1 { Text("\(lines) lines").font(.footnote).lineLimit(1) }
        Spacer(minLength: 0)
        RichIconButton(label: wrap ? "Scroll long lines" : "Wrap long lines", systemImage: wrap ? "arrow.left.and.right" : "text.wrap") {
          if !wrap { followsTranscript?.wrappedValue = false }
          wrap.toggle()
        }
        if RichPlatform.canCopy, !code.isEmpty { RichCopyButton(text: code, label: "Copy code") }
      }.foregroundStyle(.secondary)
      RichCodeText(code: code, language: language, maxLines: long && !expanded ? 40 : nil, wrap: wrap)
      if long {
        Button(expanded ? "Show fewer lines" : "Show all \(lines) lines") {
          if !expanded { followsTranscript?.wrappedValue = false }
          expanded.toggle()
        }
        .buttonStyle(.borderless).frame(minHeight: RichIconButton.target)
      }
    }
    .frame(maxWidth: .infinity, alignment: .leading)
  }
}

// MARK: - Drawings

/// A sanitized SVG drawn in a script-free sandbox.
struct RichDrawingView: View {
  let document: RichSVGDocument
  var zoom: Double = 1
  let title: String
  var maxHeight: CGFloat = 640
  @State private var measured: Double = 0

  var body: some View {
    let html = RichSandboxDocument.drawing(document)
    if let aspect = document.aspectRatio, zoom == 1 {
      RichWebView(html: html, mode: .drawing, zoom: 1, scrollable: false, measures: false, title: title)
        .aspectRatio(aspect, contentMode: .fit)
        .frame(maxWidth: min(document.width, 4000), maxHeight: maxHeight)
        .frame(maxWidth: .infinity)
    } else {
      RichWebView(
        html: html, mode: .drawing, zoom: zoom, scrollable: true, measures: true, title: title,
        onHeight: { height in measured = height }
      )
      .frame(height: min(max(measured, 80), maxHeight))
    }
  }
}

struct RichZoomControls: View {
  @Binding var zoom: Double

  var body: some View {
    Button("Zoom out", systemImage: "minus.magnifyingglass") {
      zoom = max(0.25, (zoom / 1.4 * 100).rounded() / 100)
    }
    .disabled(zoom <= 0.26)
    Button("Zoom in", systemImage: "plus.magnifyingglass") {
      zoom = min(4, (zoom * 1.4 * 100).rounded() / 100)
    }
    .disabled(zoom >= 4)
    Button("Reset zoom to 100%", systemImage: "arrow.counterclockwise") {
      zoom = 1
    }.disabled(zoom == 1)
  }
}

#if os(macOS)
private struct MacSVGPreview: View {
  let document: RichSVGDocument
  let zoom: Double
  @Environment(\.colorScheme) private var colorScheme
  @State private var image: NSImage?
  @State private var error: String?

  var body: some View {
    Group {
      if zoom != 1 || !MacDiagram.canFreeze(document) {
        RichDrawingView(document: document, zoom: zoom, title: "SVG drawing")
      } else if let image {
        Image(nsImage: image).resizable().scaledToFit()
          .frame(maxWidth: min(document.width, 4000), maxHeight: 640)
          .frame(maxWidth: .infinity)
          .accessibilityLabel("SVG drawing")
          .accessibilityValue(image.accessibilityDescription ?? "")
      } else if let error {
        RichNotice(text: error, systemImage: "exclamationmark.triangle", tone: .warning)
      } else {
        Color.clear.aspectRatio(document.aspectRatio.map { CGFloat($0) }, contentMode: .fit)
          .frame(maxWidth: min(document.width, 4000), maxHeight: 640)
          .overlay { HistoryLoading(label: "Loading SVG", compact: true) }
          .frame(maxWidth: .infinity)
      }
    }
    .task(id: colorScheme) {
      guard MacDiagram.canFreeze(document) else { return }
      image = nil
      error = nil
      do {
        let snapshot = try await MacDiagram.snapshot(document, dark: colorScheme == .dark)
        try Task.checkCancellation()
        image = snapshot
      } catch is CancellationError {
      } catch {
        if !Task.isCancelled { self.error = error.localizedDescription }
      }
    }
  }
}
#endif

struct RichSVGBlock: View {
  let code: String
  @State private var showSource = false
  @State private var zoom: Double = 1

  var body: some View {
    let result = RichSVGCache.shared.sanitized(code)
    RichPreview(title: "SVG", zoom: showSource ? nil : zoom) {
      if case .success = result, !showSource { RichZoomControls(zoom: $zoom) }
      if case .success = result {
        Button(showSource ? "Show drawing" : "Show source", systemImage: showSource ? "eye" : "chevron.left.forwardslash.chevron.right") {
          showSource.toggle()
        }
      }
      if RichPlatform.canCopy { Button("Copy SVG source", systemImage: "doc.on.doc") { RichPlatform.copy(code) } }
    } content: {
      switch result {
      case .success(let document) where !showSource:
        #if os(macOS)
          MacSVGPreview(document: document, zoom: zoom).id(document)
        #else
          RichDrawingView(document: document, zoom: zoom, title: "SVG drawing")
        #endif
      case .success:
        RichCodeText(code: code, language: "svg")
      case .failure(let error):
        RichNotice(text: error.localizedDescription, systemImage: "exclamationmark.triangle", tone: .warning)
        RichCodeText(code: code, language: "svg")
      }
    }
  }
}

final class RichSVGCache: @unchecked Sendable {
  static let shared = RichSVGCache()
  private final class Box {
    let value: Result<RichSVGDocument, RichSVGError>
    init(_ value: Result<RichSVGDocument, RichSVGError>) { self.value = value }
  }
  private let cache: NSCache<NSString, Box> = {
    let cache = NSCache<NSString, Box>()
    cache.countLimit = 64
    return cache
  }()

  func sanitized(_ code: String) -> Result<RichSVGDocument, RichSVGError> {
    if let hit = cache.object(forKey: code as NSString) { return hit.value }
    let value = RichSVG.sanitize(code)
    cache.setObject(Box(value), forKey: code as NSString)
    return value
  }
}

struct RichMermaidBlock: View {
  let code: String
  @Environment(\.colorScheme) private var colorScheme
  @State private var phase: Phase = .rendering
  @Environment(\.historyPosition) private var historyPosition
  @State private var appearedInViewport = false

  private var shouldRender: Bool {
    #if os(iOS)
      historyPosition == nil || appearedInViewport
    #else
      true
    #endif
  }
  #if os(macOS)
    @State private var snapshot: NSImage?
  #endif
  @State private var showSource = false
  @State private var zoom: Double = 1

  enum Phase: Equatable {
    case rendering
    case ready(RichSVGDocument)
    case failed(String)
  }

  var body: some View {
    let kind = RichMermaidKind.name(code)
    RichPreview(title: "Mermaid", subtitle: kind, zoom: showSource ? nil : zoom) {
      if case .ready = phase, !showSource { RichZoomControls(zoom: $zoom) }
      if case .ready = phase {
        Button(showSource ? "Show diagram" : "Show source", systemImage: showSource ? "eye" : "chevron.left.forwardslash.chevron.right") {
          showSource.toggle()
        }
      }
      if RichPlatform.canCopy { Button("Copy Mermaid source", systemImage: "doc.on.doc") { RichPlatform.copy(code) } }
    } content: {
      switch phase {
      case .rendering:
        HistoryLoading(label: "Rendering diagram…")
          .frame(maxWidth: .infinity, minHeight: 80)
      case .ready(let document):
        if showSource {
          RichCodeText(code: code, language: "mermaid")
        } else {
          #if os(macOS)
            if zoom == 1, let snapshot {
              Image(nsImage: snapshot).resizable().scaledToFit()
                .frame(maxWidth: min(document.width, 4000), maxHeight: 640)
                .frame(maxWidth: .infinity)
                .accessibilityLabel("\(kind), Mermaid")
                .accessibilityValue(snapshot.accessibilityDescription ?? "")
            } else {
              RichDrawingView(document: document, zoom: zoom, title: "\(kind), Mermaid")
            }
          #else
            RichDrawingView(document: document, zoom: zoom, title: "\(kind), Mermaid")
          #endif
        }
      case .failed(let message):
        RichNotice(text: message, systemImage: "exclamationmark.triangle", tone: .warning)
        RichCodeText(code: code, language: "mermaid")
      }
    }
    #if os(iOS)
    .onScrollVisibilityChange(threshold: 0.01) { visible in
      if visible { appearedInViewport = true }
    }
    #endif
    .task(id: "\(shouldRender)\(colorScheme == .dark)\u{0}\(code)") {
      guard shouldRender else { return }
      do {
        let document = try await RichMermaidRenderer.shared.render(code.trimmingCharacters(in: .whitespacesAndNewlines), dark: colorScheme == .dark)
        try Task.checkCancellation()
        #if os(macOS)
          let drawing = document.aspectRatio == nil ? nil : try await MacDiagram.snapshot(document, dark: colorScheme == .dark)
          try Task.checkCancellation()
          snapshot = drawing
        #endif
        phase = .ready(document)
      } catch is CancellationError {
      } catch {
        if Task.isCancelled { return }
        phase = .failed(error.localizedDescription)
      }
    }
  }
}

// MARK: - Interactive HTML

struct RichHTMLBlock: View {
  let code: String
  @State private var showSource = false
  @State private var collapsed = false
  @State private var reload = 0

  var body: some View {
    let tooLarge = code.utf8.count > RichSandboxDocument.maxInteractiveBytes
    RichPreview(title: "HTML", subtitle: collapsed ? nil : "Offline preview") {
      if !collapsed {
        Button(showSource ? "Show preview" : "Show source", systemImage: showSource ? "eye" : "chevron.left.forwardslash.chevron.right") {
          showSource.toggle()
        }.disabled(tooLarge)
        Button("Re-run preview", systemImage: "arrow.clockwise") {
          reload += 1
        }.disabled(showSource || tooLarge)
        if RichPlatform.canCopy { Button("Copy HTML source", systemImage: "doc.on.doc") { RichPlatform.copy(code) } }
      }
      Button(collapsed ? "Expand preview" : "Collapse preview", systemImage: collapsed ? "chevron.down" : "chevron.up") {
        collapsed.toggle()
      }
    } content: {
      if !collapsed {
        if showSource || tooLarge {
          if tooLarge {
            RichNotice(text: "This HTML is larger than 1 MB, so only its source is shown.", systemImage: "info.circle", tone: .info)
          }
          RichCodeText(code: code, language: "html")
        } else {
          RichInteractivePreview(html: code, title: "HTML preview", reload: reload)
        }
      }
    }
  }
}

/// Measured, sandboxed interactive HTML with honest status notes.
struct RichInteractivePreview: View {
  let html: String
  let title: String
  var reload = 0
  var maxHeight: Double = RichHeightPolicy.maxHeight
  @State private var height: Double
  @State private var status = RichWebStatus()
  @State private var localReload = 0
  @Environment(\.historyPosition) private var historyPosition
  @State private var appearedInViewport = false

  init(html: String, title: String, reload: Int = 0, maxHeight: Double = RichHeightPolicy.maxHeight) {
    self.html = html
    self.title = title
    self.reload = reload
    self.maxHeight = maxHeight
    _height = State(initialValue: min(RichHeightMemory.shared.height(for: html) ?? RichHeightPolicy.defaultHeight, maxHeight))
  }

  var body: some View {
    VStack(alignment: .leading, spacing: 0) {
      #if os(iOS)
        if historyPosition != nil && !appearedInViewport {
          HistoryLoading(label: "Loading preview")
            .frame(maxWidth: .infinity).frame(height: height)
            .onScrollVisibilityChange(threshold: 0.01) { visible in
              if visible { appearedInViewport = true }
            }
        } else { interactive }
      #else
        interactive
      #endif
      if status.terminated {
        HStack {
          RichNotice(text: "The preview stopped.", systemImage: "exclamationmark.triangle", tone: .warning)
          Button("Run again") {
            status = RichWebStatus()
            localReload += 1
          }
          .buttonStyle(.borderless)
          .font(.caption)
          .padding(.trailing, 10)
        }
      }
      if let error = status.error {
        RichNotice(text: "JavaScript error: \(error)", systemImage: "exclamationmark.triangle", tone: .error)
      }
      if let target = status.blockedNavigation {
        RichNotice(text: "Blocked navigation to \(target). Previews run offline and can't open pages.", systemImage: "hand.raised", tone: .info)
      }
      if status.blockedRequests > 0 {
        RichNotice(
          text: status.blockedRequests == 1 ? "Blocked 1 network request. Previews run offline." : "Blocked \(status.blockedRequests) network requests. Previews run offline.",
          systemImage: "network.slash", tone: .info)
      }
    }
    .onChange(of: reload) { status = RichWebStatus() }
  }

  private var interactive: some View {
    RichWebView(
      html: RichSandboxDocument.interactive(html), mode: .interactive, reloadToken: reload + localReload,
      scrollable: height >= maxHeight, measures: true, title: title,
      onHeight: { measured in
        if let next = RichHeightPolicy.next(current: height, measured: measured, maxHeight: maxHeight) {
          height = next
          RichHeightMemory.shared.remember(next, for: html)
        }
      },
      onStatus: { status = $0 }
    )
    .frame(height: height)
  }
}

/// Remembers measured preview heights so scrolled-back previews reappear at
/// their real height (`iframeHeightCache`).
@MainActor
final class RichHeightMemory {
  static let shared = RichHeightMemory()
  private var heights: [Int: Double] = [:]
  private var order: [Int] = []

  func height(for html: String) -> Double? { heights[key(html)] }

  func remember(_ height: Double, for html: String) {
    let k = key(html)
    heights[k] = height
    order.removeAll { $0 == k }
    order.append(k)
    while order.count > 50 { heights[order.removeFirst()] = nil }
  }

  private func key(_ html: String) -> Int {
    var hasher = Hasher()
    hasher.combine(html)
    return hasher.finalize()
  }
}

// MARK: - Notices

struct RichNotice: View {
  enum Tone { case info, warning, error }
  let text: String
  let systemImage: String
  var tone: Tone = .info

  var body: some View {
    Label {
      Text(text).textSelection(.enabled)
    } icon: {
      Image(systemName: systemImage)
    }
    .font(.caption)
    .foregroundStyle(tone == .error ? AnyShapeStyle(.red) : tone == .warning ? AnyShapeStyle(.orange) : AnyShapeStyle(.secondary))
    .padding(.horizontal, 10)
    .padding(.vertical, 6)
    .frame(maxWidth: .infinity, alignment: .leading)
  }
}
#endif
