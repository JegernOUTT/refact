import SwiftUI

/// Compact plain-text renderings of Markdown for watch rows, notifications
/// and accessibility summaries.
enum RichSummary {
  static func compact(_ markdown: String, limit: Int = 160) -> String {
    let document = RichDocumentCache.shared.document(markdown)
    let text = document.blocks.map(describe).filter { !$0.isEmpty }.joined(separator: " ")
    return truncate(collapse(text), limit: limit)
  }

  static func describe(_ block: RichBlock) -> String {
    switch block {
    case .heading(_, let content), .paragraph(let content):
      return RichInline.plainText(content)
    case .code(let language, let code, let closed):
      switch RichFence.kind(language: language, closed: closed) {
      case .mermaid: return "[\(RichMermaidKind.name(code))]"
      case .svg: return "[SVG drawing]"
      case .html: return "[HTML preview]"
      case .code: return "[\(RichHighlighter.displayName(language)) code]"
      }
    case .quote(let children):
      return children.map(describe).joined(separator: " ")
    case .list(let list):
      return list.items.map { item in item.blocks.map(describe).joined(separator: " ") }.joined(separator: "; ")
    case .table(let table):
      return "[Table \(table.alignments.count)×\(table.rows.count)]"
    case .rule:
      return ""
    case .math(let tex):
      return tex
    case .artifact(let link, let title):
      return "📎 " + (title.isEmpty ? link.fileName : title)
    case .image(let alt, _, _):
      return alt.isEmpty ? "[Image]" : "[Image: \(alt)]"
    }
  }

  static func tables(in blocks: [RichBlock]) -> [RichTable] {
    blocks.flatMap { block -> [RichTable] in
      switch block {
      case .table(let table): return [table]
      case .quote(let children): return tables(in: children)
      case .list(let list): return list.items.flatMap { tables(in: $0.blocks) }
      default: return []
      }
    }
  }

  static func collapse(_ text: String) -> String {
    text.split(whereSeparator: { $0.isWhitespace }).joined(separator: " ")
  }

  static func truncate(_ text: String, limit: Int) -> String {
    guard limit > 0, text.count > limit else { return text }
    let cut = text.prefix(max(limit - 1, 1))
    if let space = cut.lastIndex(of: " "), cut.distance(from: cut.startIndex, to: space) > limit / 2 {
      return String(cut[..<space]) + "…"
    }
    return String(cut) + "…"
  }
}

extension RichTeXUnicode {
  static func watchText(_ tex: String) -> String {
    let result = render(tex)
    return result.faithful && !result.text.isEmpty ? result.text : tex
  }
}

/// Display-only user and preview content must never trigger a renderer,
/// navigation, or a fetch, including when nested under a quote or list.
struct RichWatchPresentation {
  let inert: Bool

  func inlines(_ content: [RichInline]) -> AttributedString {
    RichAttributed.make(content, links: !inert)
  }

  func fence(language: String, closed: Bool) -> RichFence {
    inert ? .code : RichFence.kind(language: language, closed: closed)
  }

  func graphic(_ source: String) -> RichImageSource? {
    inert ? nil : RichImageSource(source)
  }

  func canPreview(_ link: RichArtifactLink, chatID: String) -> Bool {
    !inert && link.chatID == chatID && RichArtifactKind(fileName: link.fileName) == .html
  }

  func graphic(_ artifact: RichArtifactLink) -> RichImageSource? {
    guard !inert else { return nil }
    let kind = RichArtifactKind(fileName: artifact.fileName)
    return kind == .image || kind == .svg ? .artifact(artifact) : nil
  }
}

extension RichTable {
  private var watchColumns: Int { max(header.count, alignments.count) }
  var watchFieldCount: Int { watchColumns * max(rows.count, 1) }

  func watchField(at index: Int) -> (row: Int?, column: Int, name: String, value: String?)? {
    guard (0..<watchFieldCount).contains(index) else { return nil }
    let row = index / watchColumns
    let column = index % watchColumns
    let name = header.indices.contains(column) ? RichInline.plainText(header[column]) : ""
    let cells = rows.isEmpty ? [] : rows[row]
    let value = cells.indices.contains(column) ? RichInline.plainText(cells[column]) : ""
    return (
      rows.isEmpty ? nil : row, column,
      name.allSatisfy(\.isWhitespace) ? "Column \(column + 1)" : name,
      rows.isEmpty ? nil : value
    )
  }
}

#if os(watchOS)
struct WatchReader<Content: View>: View {
  let title: String
  @ViewBuilder var content: Content
  @Environment(\.dismiss) private var dismiss

  var body: some View {
    NavigationStack {
      ScrollView {
        LazyVStack(alignment: .leading, spacing: 10) { content }
          .padding(.horizontal, NativeLayout.inset)
          .padding(.bottom)
          .lineLimit(nil)
      }
      .accessibilityIdentifier("watch-reader")
      .navigationTitle(title)
      .toolbar {
        ToolbarItem(placement: .cancellationAction) { Button("Done") { dismiss() } }
      }
    }
  }
}

private struct WatchTable: View {
  let table: RichTable
  @State private var reading = false

  var body: some View {
    VStack(alignment: .leading, spacing: 2) {
      Button { reading = true } label: {
        HStack(spacing: 4) {
          Label("Table · \(table.header.count)×\(table.rows.count)", systemImage: "tablecells")
          Spacer(minLength: 0)
          Image(systemName: "arrow.up.left.and.arrow.down.right").foregroundStyle(Color.accentColor)
        }
        .font(.footnote).lineLimit(1).actionTarget()
      }
      .buttonStyle(.plain)
      .accessibilityLabel("Open table")
      .accessibilityValue("\(table.rows.count) rows, \(table.header.count) columns")
      preview(table.header).fontWeight(.semibold)
      ForEach(Array(table.rows.prefix(3).enumerated()), id: \.offset) { _, row in
        preview(row)
      }
    }
    .sheet(isPresented: $reading) {
      WatchReader(title: "Table") {
        ForEach(0..<table.watchFieldCount, id: \.self) { index in
          VStack(alignment: .leading, spacing: 2) {
            if let field = table.watchField(at: index) {
              if let row = field.row, field.column == 0 {
                if row > 0 { Divider() }
                Text("Row \(row + 1)").font(.headline).accessibilityAddTraits(.isHeader)
              }
              VStack(alignment: .leading, spacing: 2) {
                Text(field.name).font(.caption.weight(.semibold)).foregroundStyle(.secondary)
                if let value = field.value {
                  Text(value.isEmpty ? "—" : value)
                    .accessibilityLabel(value.isEmpty ? "Empty" : value)
                }
              }
              .accessibilityElement(children: .combine)
            }
          }
          .fixedSize(horizontal: false, vertical: true)
        }
      }
    }
  }

  private func preview(_ row: [[RichInline]]) -> some View {
    let cells = row.prefix(4).map { RichSummary.truncate(RichInline.plainText($0), limit: 64) }
    return Text(cells.joined(separator: " · ") + (row.count > cells.count ? " …" : ""))
      .font(.caption2).lineLimit(2).fixedSize(horizontal: false, vertical: true)
  }
}

struct RichWatchBlocks: View {
  let blocks: [RichBlock]
  var context: RichContext?

  var body: some View {
    RichRows(count: blocks.count, spacing: 6) { index in
      RichWatchBlock(block: blocks[index], context: context)
    }
  }
}

struct RichWatchBlock: View {
  @Environment(\.followsTranscript) private var followsTranscript
  @State private var expandedCode = false
  let block: RichBlock
  var context: RichContext?

  var body: some View {
    let presentation = RichWatchPresentation(inert: context?.inert == true)
    switch block {
    case .heading(_, let content):
      Text(presentation.inlines(content)).font(.headline).accessibilityAddTraits(.isHeader)
    case .paragraph(let content):
      Text(presentation.inlines(content))
    case .code(let language, let code, let closed):
      switch presentation.fence(language: language, closed: closed) {
      case .mermaid:
        if let diagram = WatchDiagram(code: code) {
          diagram
        } else {
          label(RichMermaidKind.name(code), "point.3.connected.trianglepath.dotted", note: "View on iPhone or Mac")
        }
      case .svg:
        WatchGraphic(source: .svg(code), title: "SVG drawing")
      case .html:
        WatchHTMLPreview(source: .fence(code)).id(code)
      case .code:
        let excerpt = RichHighlighter.excerpt(code, lines: expandedCode ? nil : 6)
        VStack(alignment: .leading, spacing: 4) {
          Text(RichHighlighter.displayName(language)).font(.caption2).foregroundStyle(.secondary)
          RichHighlightedText(excerpt, language: language, dark: true)
            .font(.system(.caption, design: .monospaced))
            .fixedSize(horizontal: false, vertical: true)
          if expandedCode || excerpt != code {
            Button(expandedCode ? "Show less" : "Show all code") {
              if !expandedCode { followsTranscript?.wrappedValue = false }
              expandedCode.toggle()
            }
          }
        }
      }
    case .quote(let children):
      RichWatchBlocks(blocks: children, context: context)
        .foregroundStyle(.secondary)
        .padding(.leading, 6)
    case .list(let list):
      RichRows(count: list.items.count, spacing: 3) { index in
        let item = list.items[index]
        HStack(alignment: .firstTextBaseline, spacing: 4) {
          Text(item.task.map { $0 ? "☑" : "☐" } ?? (list.ordered ? "\(list.start + index)." : "•"))
            .foregroundStyle(.secondary)
          RichWatchBlocks(blocks: item.blocks, context: context)
        }
      }
    case .table(let table):
      WatchTable(table: table)
    case .rule:
      Divider()
    case .math(let tex):
      Text(verbatim: RichTeXUnicode.watchText(tex)).font(.system(.caption, design: .monospaced))
    case .artifact(let link, let title):
      let name = TranscriptWire.visible(title.isEmpty ? link.fileName : title)
      if let context, presentation.canPreview(link, chatID: context.chatID) {
        WatchHTMLPreview(source: .artifact(link, context), title: name).id(link)
      } else if let source = presentation.graphic(link) {
        WatchGraphic(source: source, title: name, context: context)
      } else {
        label(name, "paperclip", note: RichArtifactKind.typeLabel(link.fileName))
      }
    case .image(let alt, let source, _):
      let name = TranscriptWire.visible(alt.isEmpty ? "Image" : alt)
      if let source = presentation.graphic(source) {
        WatchGraphic(source: source, title: name, context: context)
      } else {
        label(name, "photo", note: nil)
      }
    }
  }

  private func label(_ title: String, _ systemImage: String, note: String?) -> some View {
    VStack(alignment: .leading, spacing: 1) {
      Label(title, systemImage: systemImage).font(.footnote)
      if let note { Text(note).font(.caption2).foregroundStyle(.secondary) }
    }
    .accessibilityElement(children: .combine)
  }
}
#endif
