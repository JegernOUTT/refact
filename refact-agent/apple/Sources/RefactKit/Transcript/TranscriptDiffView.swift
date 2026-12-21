import SwiftUI

// Diff chunks (role "diff" rows and edit-call diffs): file, action and line stats, with a
// bounded line preview like web diffPreview.ts (240 lines, 20k characters per chunk).

struct TranscriptDiffLine: Equatable, Identifiable {
  enum Kind: Equatable { case context, removed, added }
  let id: Int
  let kind: Kind
  let text: String
}

enum TranscriptDiffPreview {
  static let maxLines = 240
  static let maxChars = 20_000

  /// Lines to show for a chunk and whether the preview is cut.
  static func lines(_ chunk: JSON) -> (lines: [TranscriptDiffLine], cut: Bool) {
    var lines: [TranscriptDiffLine] = []
    var chars = 0
    var cut = false
    let fields: [(String, TranscriptDiffLine.Kind)] = [
      ("lines_before", .context), ("lines_remove", .removed), ("lines_add", .added),
      ("lines_after", .context),
    ]
    outer: for (field, kind) in fields {
      guard let text = chunk[field].string, !text.isEmpty else { continue }
      var body = Substring(text.replacingOccurrences(of: "\r\n", with: "\n"))
      if body.hasSuffix("\n") { body = body.dropLast() }
      for line in body.split(separator: "\n", omittingEmptySubsequences: false) {
        if lines.count >= maxLines || chars + line.utf16.count > maxChars {
          cut = true
          break outer
        }
        chars += line.utf16.count
        let clean = line.hasSuffix("\r") ? line.dropLast() : line
        lines.append(TranscriptDiffLine(id: lines.count, kind: kind, text: String(clean)))
      }
    }
    return (lines, cut)
  }

  static func actionLabel(_ action: String) -> String {
    switch action {
    case "add", "create": return "Created"
    case "remove", "delete": return "Deleted"
    case "rename": return "Renamed"
    default: return "Edited"
    }
  }
}

struct TranscriptDiffGroupView: View {
  let diffs: [JSON]

  var body: some View {
    VStack(alignment: .leading, spacing: 8) {
      ForEach(Array(diffs.prefix(30).enumerated()), id: \.offset) { _, chunk in
        TranscriptDiffChunkView(chunk: chunk)
      }
      if diffs.count > 30 {
        Text("\(diffs.count - 30) more changes are not shown.").font(.caption).foregroundStyle(.secondary)
      }
    }
  }
}

struct TranscriptDiffChunkView: View {
  @Environment(\.followsTranscript) private var followsTranscript
  let chunk: JSON
  @State private var open = false
  @Environment(\.richInternalLinkHandler) private var openLink
  @Environment(\.accessibilityReduceMotion) private var reduceMotion

  var body: some View {
    let file = chunk["file_name"].string ?? "file"
    let rename = chunk["file_name_rename"].txNonBlank
    let stats = TranscriptDiffStats.of([chunk])
    let action = TranscriptDiffPreview.actionLabel(chunk["file_action"].string ?? "edit")
    VStack(alignment: .leading, spacing: 6) {
      Button {
        if !open { followsTranscript?.wrappedValue = false }
        withAnimation(TranscriptStyle.animation(reduceMotion)) { open.toggle() }
      } label: {
        HStack(spacing: 6) {
          Image(systemName: "doc.badge.ellipsis").foregroundStyle(.secondary).frame(width: TranscriptStyle.iconWidth)
            .accessibilityHidden(true)
          Text(action).fontWeight(.medium)
          Text(rename.map { "\(TranscriptWire.basename(file)) → \(TranscriptWire.basename($0))" } ?? TranscriptWire.basename(file))
            .font(.callout.monospaced())
            .foregroundStyle(.secondary)
            .lineLimit(1)
            .truncationMode(.middle)
          Spacer(minLength: 4)
          if stats.limited {
            Text("Large diff").font(.caption).foregroundStyle(.secondary)
          } else {
            Text("+\(stats.added)").font(.caption.monospacedDigit()).foregroundStyle(.green)
            Text("−\(stats.removed)").font(.caption.monospacedDigit()).foregroundStyle(.red)
          }
          Image(systemName: "chevron.right")
            .font(.caption2.weight(.semibold))
            .foregroundStyle(.tertiary)
            .rotationEffect(.degrees(open ? 90 : 0))
            .accessibilityHidden(true)
        }
        .font(.callout)
        .frame(minHeight: NativeLayout.target)
        .contentShape(Rectangle())
      }
      .buttonStyle(.plain)
      .accessibilityLabel(
        "\(action) \(file)" + (rename.map { " to \($0)" } ?? "")
          + (stats.limited ? ", large diff" : ", \(stats.added) lines added, \(stats.removed) removed"))
      .accessibilityValue(open ? "Expanded" : "Collapsed")
      if open {
        let path = rename ?? file
        if let openLink, case .ok = FilesPaths.validateAbsolute(path), action != "Deleted",
          let link = URL(string: "refact://file/" + APIClient.segment(path))
        {
          Button {
            _ = openLink(link)
          } label: {
            Label("Open \(FilesPaths.basename(path))", systemImage: "doc.text")
              .lineLimit(1).truncationMode(.middle)
          }
          .font(.caption).buttonStyle(.borderless)
        }
        TranscriptDiffLines(chunk: chunk, limited: stats.limited)
          .transition(.opacity)
      }
    }
  }
}

struct TranscriptDiffLines: View {
  let chunk: JSON
  let limited: Bool

  var body: some View {
    let preview = TranscriptDiffPreview.lines(chunk)
    VStack(alignment: .leading, spacing: 0) {
      if let line = chunk["line1"].int, line > 0 {
        Text("Line \(line)").font(.caption2).foregroundStyle(.secondary).padding(.bottom, 4)
      }
      ForEach(preview.lines) { line in
        let value = TranscriptWire.visible(line.text)
        let kind = line.kind == .added ? "Added" : line.kind == .removed ? "Removed" : "Context"
        HStack(alignment: .firstTextBaseline, spacing: 6) {
          Text(line.kind == .added ? "+" : line.kind == .removed ? "−" : " ")
            .foregroundStyle(line.kind == .added ? Color.green : line.kind == .removed ? Color.red : Color.secondary)
            .accessibilityHidden(true)
          Text(value)
            .foregroundStyle(line.kind == .context ? Color.secondary : Color.primary)
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .accessibilityElement(children: .ignore)
        .accessibilityLabel("\(kind): \(value.trimmingCharacters(in: .whitespaces))")
        .font(.caption.monospaced())
        .padding(.horizontal, 6)
        .background(
          line.kind == .added ? Color.green.opacity(0.12)
            : line.kind == .removed ? Color.red.opacity(0.12) : Color.clear)
      }
      if preview.cut || limited {
        Text(limited ? "Large diff · showing the beginning only." : "Preview cut · the change continues.")
          .font(.caption)
          .foregroundStyle(.secondary)
          .padding(.top, 4)
      }
    }
    .transcriptSelectable()
    .clipShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
  }
}
