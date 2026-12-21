import SwiftUI

extension EnvironmentValues {
  #if os(macOS)
    @Entry var directMessageActions = false
  #endif
  @Entry var transcriptRevision: String? = nil
  @Entry var followsTranscript: Binding<Bool>? = nil
}

/// Projected rows keep the same identity across streaming updates and history prepends.
struct ToolTranscript: View {
  let rows: TranscriptSnapshot
  let context: TranscriptContext
  var reading: ReadingPosition? = nil
  #if os(macOS)
    @State private var directActions = false
  #endif

  var body: some View {
    LazyVStack(alignment: .leading, spacing: NativeLayout.rowGap) {
      ForEach(rows) { row in
        TranscriptRowView(row: row, context: context)
          .equatable()
          .modifier(ReadingRow(id: row.id, index: row.historyIndex, tracker: reading))
          .id(row.id)
      }
    }
    .scrollTargetLayout()
    .frame(maxWidth: .infinity, alignment: .leading)
    #if os(macOS)
      .environment(\.directMessageActions, directActions)
      .onGeometryChange(for: Bool.self) { MessageCommands.fitsDirectActions(width: $0.size.width) } action: {
        directActions = $0
      }
    #endif
  }
}

private extension TranscriptRow {
  var historyIndex: Int {
    switch self {
    case .item(let item): return item.message["_index"].int ?? item.index
    case .run(let run): return run.members.first?.message["_index"].int ?? -1
    }
  }
}

struct TranscriptRowView: View, Equatable {
  let row: TranscriptRow
  let context: TranscriptContext

  var body: some View {
    switch row {
    case .item(let item):
      TranscriptItemView(item: item, context: context)
    case .run(let run):
      TranscriptRunView(run: run, context: context)
    }
  }
}

struct TranscriptItemView: View {
  let item: TranscriptItem
  let context: TranscriptContext

  var body: some View {
    switch item.kind {
    case .user: TranscriptUserView(item: item)
    case .assistant: TranscriptAssistantRow(item: item, context: context)
    case .contextFiles: TranscriptContextFilesRow(item: item)
    case .diffGroup: TranscriptDiffGroupView(diffs: item.parts.flatMap { $0["content"].array })
    case .system: TranscriptSystemRow(text: item.text)
    case .plainText: TranscriptPlainTextRow(item: item, context: context)
    case .error: TranscriptErrorRow(errors: item.parts)
    case .skillActivated: TranscriptSkillRow(item: item)
    case .skillReport: TranscriptSkillReportRow(item: item, context: context)
    case .summarization: TranscriptSummarizationRow(item: item, context: context)
    case .event: TranscriptEventRow(item: item)
    case .toolJobResult: TranscriptToolJobRow(item: item)
    case .deferred: TranscriptDeferredRow(item: item, context: context)
    }
  }
}

// MARK: - Shared parts

enum TranscriptStyle {
  static let corner: CGFloat = 12
  static let iconWidth: CGFloat = 18
  #if os(watchOS)
    static let detailInset: CGFloat = 4
  #else
    static let detailInset = iconWidth + 8
  #endif

  static func tint(_ status: TranscriptCallStatus) -> Color {
    switch status {
    case .failed: return .red
    case .approval: return .orange
    case .running: return .accentColor
    case .done, .stopped, .pending: return .secondary
    }
  }

  static func tint(_ tone: TranscriptTone) -> Color {
    switch tone {
    case .danger: return .red
    case .warning: return .orange
    case .success: return .green
    case .accent: return .accentColor
    case .normal, .muted: return .secondary
    }
  }

  static func animation(_ reduceMotion: Bool) -> Animation? {
    reduceMotion ? nil : .snappy(duration: 0.22)
  }

  static func time(_ ms: Double) -> String {
    Date(timeIntervalSince1970: ms / 1000).formatted(date: .omitted, time: .standard)
  }
}

extension View {
  @ViewBuilder func transcriptSelectable() -> some View {
    #if os(watchOS)
      self
    #else
      self.textSelection(.enabled)
    #endif
  }
}

/// Live elapsed time since `since` (epoch ms), ticking once per second.
struct TranscriptElapsed: View {
  let since: Double

  var body: some View {
    TimelineView(.periodic(from: .now, by: 1)) { timeline in
      let elapsed = max(0, timeline.date.timeIntervalSince1970 * 1000 - since)
      let ms = Int(exactly: elapsed.rounded(.down)) ?? Int.max
      Text(ms < 1000 ? "0s" : TranscriptDurations.format(ms / 1000 * 1000))
        .monospacedDigit()
    }
  }
}

/// A one-line disclosure header: icon, title, trailing accessories, chevron.
struct TranscriptDisclosureLabel<Trailing: View>: View {
  let symbol: String
  let tint: Color
  let title: String
  var detail: String?
  let open: Bool
  var chevron = true
  @ViewBuilder var trailing: Trailing

  var body: some View {
    HStack(spacing: 8) {
      Image(systemName: symbol)
        .foregroundStyle(tint)
        .frame(width: TranscriptStyle.iconWidth)
        .accessibilityHidden(true)
      Text(title)
        .fontWeight(.medium)
        .lineLimit(1)
        .layoutPriority(1)
      if let detail, !detail.isEmpty {
        Text(detail)
          .foregroundStyle(.secondary)
          .lineLimit(1)
          .truncationMode(.tail)
      }
      Spacer(minLength: 4)
      trailing
      if chevron {
        Image(systemName: "chevron.right")
          .font(.caption2.weight(.semibold))
          .foregroundStyle(.tertiary)
          .rotationEffect(.degrees(open ? 90 : 0))
          .accessibilityHidden(true)
      }
    }
    .font(.callout)
    .frame(minHeight: NativeLayout.target)
    .contentShape(Rectangle())
  }
}

/// Bounded text output: long text shows its head with a control to reveal more, so a
/// multi-megabyte tool result never builds one huge text view.
struct TranscriptOutputText: View {
  let text: String
  var mono = true
  var lines = 40
  @State private var expanded = false

  @Environment(\.followsTranscript) private var followsTranscript
  static let expandedLines = 2_000
  static let expandedChars = 200_000

  var body: some View {
    let limit = expanded ? Self.expandedLines : lines
    let chars = expanded ? Self.expandedChars : lines * 200
    let head = TranscriptWire.head(text, lines: limit, chars: chars)
    VStack(alignment: .leading, spacing: 6) {
      Text(TranscriptWire.visible(head.text))
        .font(mono ? .caption.monospaced() : .callout)
        .foregroundStyle(.primary)
        .frame(maxWidth: .infinity, alignment: .leading)
        .transcriptSelectable()
      if head.truncated {
        if expanded {
          Text(
            "Showing the first \(TranscriptWire.plural(head.shownLines, "line", "lines")). The rest is too long to display here."
          )
          .font(.caption)
          .foregroundStyle(.secondary)
        } else {
          Button {
            followsTranscript?.wrappedValue = false
            expanded = true
          } label: {
            Text("Show more").font(.caption).actionTarget()
          }
          .buttonStyle(.borderless)
        }
      }
    }
  }
}

struct TranscriptPanel<Content: View>: View {
  @ViewBuilder var content: Content

  var body: some View {
    VStack(alignment: .leading, spacing: 8) { content }
      .frame(maxWidth: .infinity, alignment: .leading)
  }
}

/// Loads the full row behind a compact one when shown, with visible progress, errors and
/// retry. Caching is the chat store's; this row keeps only the row it displays and drops it
/// when it starts showing a different message.
struct TranscriptDetailLoader<Content: View, Placeholder: View>: View {
  let compact: JSON
  let position: Int
  let context: TranscriptContext
  @ViewBuilder var placeholder: Placeholder
  @ViewBuilder var content: (JSON) -> Content

  @Environment(\.transcriptRevision) private var revision
  @State private var loaded: (key: String, value: JSON)?
  @State private var failure: (key: String, message: String)?
  @State private var attempt = 0

  var body: some View {
    let request = TranscriptDetails.request(compact, position: position)
    let key = (revision ?? "") + ":" + TranscriptDetails.key(chatID: context.chatID, request)
    Group {
      if let loaded, loaded.key == key {
        content(loaded.value)
      } else {
        VStack(alignment: .leading, spacing: 6) {
          placeholder
          if let failure, failure.key == key {
            #if os(watchOS)
              let layout = VStackLayout(alignment: .leading, spacing: 4)
            #else
              let layout = HStackLayout(spacing: 8)
            #endif
            layout {
              Label(failure.message, systemImage: "exclamationmark.triangle")
                .font(.caption)
                .foregroundStyle(.red)
              Button("Retry") {
                self.failure = nil
                attempt += 1
              }
              .font(.caption)
              .buttonStyle(.borderless)
            }
          } else {
            HStack(spacing: 6) {
              ProgressView().controlSize(.small)
              Text("Loading details…").font(.caption).foregroundStyle(.secondary)
            }
            .accessibilityElement(children: .combine)
          }
        }
      }
    }
    .task(id: "\(key)#\(attempt)") {
      guard loaded?.key != key else { return }
      do {
        let full = try TranscriptDetails.validate(
          compact: compact, full: try await context.load(request))
        guard !Task.isCancelled else { return }
        loaded = (key, full)
        failure = nil
      } catch is CancellationError {
        return
      } catch {
        guard !Task.isCancelled else { return }
        failure = (key, error.localizedDescription)
      }
    }
  }
}
