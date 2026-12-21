import SwiftUI

// Message rows: user, assistant prose and reasoning, plain text and reports, system
// prompt, errors, events, compaction, skills, context files, background results and
// compact rows that load on demand.

struct TranscriptUserView: View {
  let item: TranscriptItem
  @State private var expanded = false

  @Environment(\.followsTranscript) private var followsTranscript
  static let collapsedChars = 4_000

  static func watchText(_ text: String) -> AttributedString {
    let visible = TranscriptWire.visible(text)
    guard visible.utf8.count <= 8_192, let blocks = RichDocumentCache.shared.immediate(visible)?.blocks
    else { return AttributedString(visible) }
    guard blocks.count == 1, case .paragraph(let inlines) = blocks.first else { return AttributedString(visible) }
    let styled = RichAttributed.make(inlines, links: false)
    return styled.characters.allSatisfy(\.isWhitespace) ? AttributedString(visible) : styled
  }

  var body: some View {
    VStack(alignment: .trailing, spacing: 0) {
      #if !os(watchOS)
        HStack(alignment: .bottom, spacing: 4) {
          Spacer(minLength: 0)
          TranscriptMessageActions(item: item, placement: .menu)
          bubble
            #if os(iOS)
              .modifier(TranscriptContextActions(item: item))
            #endif
        }
        TranscriptMessageActions(item: item, placement: .chips)
      #else
        bubble
        TranscriptMessageActions(item: item)
      #endif
    }
    .modifier(TranscriptActionScope())
  }

  @ViewBuilder private var bubble: some View {
    let content = item.message["content"]
    let text = item.messageSource
    let head =
      expanded
      ? (text: text, truncated: false, shownLines: 0)
      : TranscriptWire.head(text, lines: 60, chars: Self.collapsedChars)
    let images = content.array.filter { part in
      part["type"].string == "image_url" || (part["m_type"].string ?? "").hasPrefix("image/")
    }.count
    let attachments = content.array.filter { $0["m_type"].string == "attachment" }.compactMap {
      part in
      (try? JSONDecoder().decode(JSON.self, from: Data((part["m_content"].string ?? "").utf8)))?[
        "name"
      ].string
    }
    let author = item.message.txWire("author")["name"].txNonBlank
    HStack(alignment: .top, spacing: 0) {
      #if os(watchOS)
        Spacer(minLength: 8)
      #endif
      VStack(alignment: .trailing, spacing: 6) {
        if let author {
          Text(TranscriptWire.visible(author)).font(.caption.weight(.medium)).foregroundStyle(.secondary)
        }
        if !head.text.isEmpty {
          #if os(watchOS)
            let styled = Self.watchText(head.text)
            Text(styled)
              .accessibilityLabel("\(TranscriptWire.visible(author ?? "You")) said: \(String(styled.characters))")
          #else
            TranscriptUserMarkdown(source: head.text)
              .multilineTextAlignment(.leading)
          #endif
        }
        if head.truncated || expanded {
          Button {
            if !expanded { followsTranscript?.wrappedValue = false }
            expanded.toggle()
          } label: {
            Text(expanded ? "Show less" : "Show more").font(.caption).actionTarget()
          }
          .buttonStyle(.borderless)
        }
        if images > 0 || !attachments.isEmpty {
          VStack(alignment: .trailing, spacing: 3) {
            if images > 0 {
              Label(TranscriptWire.plural(images, "image", "images"), systemImage: "photo")
            }
            ForEach(attachments.indices, id: \.self) { index in
              Label(TranscriptWire.visible(attachments[index]), systemImage: "paperclip").lineLimit(1)
            }
          }
          .font(.caption)
          .foregroundStyle(.secondary)
        }
      }
      #if os(watchOS)
        .padding(6)
      #elseif os(macOS)
        .padding(.horizontal, 15)
        .padding(.vertical, 11)
      #else
        .padding(.horizontal, 12)
        .padding(.vertical, 9)
      #endif
      .background(
        Color.accentColor.opacity(0.13),
        in: RoundedRectangle(cornerRadius: 16, style: .continuous)
      )
      .fixedSize(horizontal: false, vertical: true)
    }
    .accessibilityElement(children: .contain)
    #if !os(watchOS)
      .accessibilityLabel("\(TranscriptWire.visible(author ?? "You")) said")
    #endif
  }
}

#if !os(watchOS)
struct TranscriptUserMarkdown: View {
  let source: String

  var body: some View {
    let visible = TranscriptWire.visible(source)
    if visible.utf8.count <= Self.maxBytes {
      RichPreparedDocument(text: visible) { document in
        if let markdown = Self.nativeBlocks(visible, document: document) {
          if markdown.blocks.count == 1, case .paragraph = markdown.blocks[0] {
            RichBlockView(block: markdown.blocks[0], context: nil)
          } else {
            markdown
          }
        } else {
          Text(verbatim: visible).textSelection(.enabled)
        }
      }
    } else {
      Text(verbatim: visible).textSelection(.enabled)
    }
  }

  // Very large expanded pastes stay selectable without building a full tree of views.
  static let maxBytes = 32_768

  static func nativeBlocks(_ visible: String, document: RichDocument? = nil) -> RichBlocksView? {
    guard visible.utf8.count <= maxBytes else { return nil }
    let blocks = (document ?? RichDocumentCache.shared.document(visible)).blocks
    guard blocks.contains(where: { block in
      switch block {
      case .paragraph(let content), .heading(_, let content):
        return RichInline.plainText(content).contains { !$0.isWhitespace }
      default: return true
      }
    }) else { return nil }
    return RichBlocksView(blocks: blocks, context: nil, spacing: 7)
  }
}
#endif

struct TranscriptAssistantRow: View {
  #if os(macOS)
    @Environment(\.directMessageActions) private var directActions
  #endif
  let item: TranscriptItem
  let context: TranscriptContext

  var body: some View {
    let message = item.message
    let view = item.view
    let reasoning = (view?.reasoning ?? true) ? TranscriptAssistant.reasoningText(message) : ""
    let prose = (view?.prose ?? true) ? (message["content"].string ?? "") : ""
    let hasProse = prose.contains { !$0.isWhitespace }
    let citations = (view?.sources ?? true) ? message["citations"].array : []
    let calls = item.visibleCalls
    let footer = view?.footer ?? true
    #if os(iOS)
      let inlineMenu = footer && !hasProse && calls.count == 1 && calls.first?.tool != "ask_questions"
    #else
      let inlineMenu = false
    #endif
    VStack(alignment: .leading, spacing: 0) {
      HStack(alignment: .top, spacing: 4) {
        VStack(alignment: .leading, spacing: 8) {
          if !reasoning.isEmpty {
            TranscriptReasoningView(
              text: reasoning, live: item.streaming && !hasProse && calls.isEmpty)
          }
          if hasProse {
            // One view for the live and the finished reply: streaming renders are throttled
            // and parsed off the main thread, and the final text is reconciled in place.
            StreamingRichContent(
              text: prose, streaming: item.streaming,
              api: context.api, chatID: context.chatID
            )
            .frame(maxWidth: .infinity, alignment: .leading)
            #if os(iOS)
              .modifier(TranscriptContextActions(item: item))
            #endif
          }
          if !citations.isEmpty {
            TranscriptCitations(citations: citations)
          }
          ForEach(calls) { call in
            if call.tool == "ask_questions" {
              TranscriptQuestionsCard(call: call, owner: item)
            } else {
              TranscriptCallRow(call: call, owner: item, context: context, inlineMenu: inlineMenu)
            }
          }
          if item.streaming && !hasProse && reasoning.isEmpty && calls.isEmpty {
            TranscriptTypingIndicator()
          }
        }
        #if os(macOS)
          if footer {
            TranscriptMessageActions(item: item, placement: .menu)
              .frame(width: (directActions ? 3 : 1) * NativeLayout.target, alignment: .trailing)
          }
        #endif
      }
      if footer {
        VStack(alignment: .leading, spacing: 0) {
          TranscriptFinishNote(message: message, streaming: item.streaming)
          #if os(macOS)
            TranscriptMessageActions(item: item, placement: .chips)
          #else
            TranscriptMessageActions(item: item, placement: inlineMenu ? .chips : .all)
          #endif
        }
      }
    }
    .frame(maxWidth: .infinity, alignment: .leading)
    .modifier(TranscriptActionScope())
  }
}

struct TranscriptReasoningView: View {
  @Environment(\.followsTranscript) private var followsTranscript
  let text: String
  let live: Bool
  @State private var open = false
  @Environment(\.accessibilityReduceMotion) private var reduceMotion

  var body: some View {
    VStack(alignment: .leading, spacing: 6) {
      Button {
        if !open { followsTranscript?.wrappedValue = false }
        withAnimation(TranscriptStyle.animation(reduceMotion)) { open.toggle() }
      } label: {
        TranscriptDisclosureLabel(
          symbol: "brain.head.profile", tint: .secondary, title: live ? "Thinking…" : "Reasoning",
          detail: open ? nil : TranscriptWire.firstLine(text, 90), open: open
        ) {
          if live && !reduceMotion { ProgressView().controlSize(.mini) }
        }
        .foregroundStyle(.secondary)
      }
      .buttonStyle(.plain)
      .accessibilityLabel(live ? "Thinking" : "Reasoning")
      .accessibilityValue(open ? "Expanded" : "Collapsed")
      .accessibilityHint(open ? "Hides the reasoning" : "Shows the reasoning")
      if open {
        TranscriptOutputText(text: text, mono: false, lines: 30)
          .foregroundStyle(.secondary)
          .padding(.leading, TranscriptStyle.iconWidth + 8)
          .transition(.opacity)
      }
    }
  }
}

struct TranscriptCitations: View {
  let citations: [JSON]

  var body: some View {
    let links: [(String, URL)] = citations.compactMap { citation in
      guard let raw = citation["url"].string, let url = URL(string: raw),
        ["http", "https"].contains(url.scheme?.lowercased() ?? "")
      else { return nil }
      return (citation["title"].txNonBlank ?? url.host ?? raw, url)
    }
    var seen = Set<URL>()
    let unique = links.filter { seen.insert($0.1).inserted }
    VStack(alignment: .leading, spacing: 4) {
      Text("Sources").font(.caption.weight(.semibold)).foregroundStyle(.secondary)
      ForEach(unique, id: \.1) { title, url in
        Link(destination: url) {
          Label(TranscriptWire.clip(title, 90), systemImage: "link")
            .lineLimit(1)
        }
        .font(.caption)
      }
    }
  }
}

struct TranscriptTypingIndicator: View {
  @Environment(\.accessibilityReduceMotion) private var reduceMotion

  var body: some View {
    HStack(spacing: 6) {
      if reduceMotion {
        Image(systemName: "ellipsis")
      } else {
        Image(systemName: "ellipsis")
          .symbolEffect(.variableColor.iterative, options: .repeating)
      }
      Text("Generating…")
    }
    .font(.callout)
    .foregroundStyle(.secondary)
    .accessibilityElement(children: .combine)
    .accessibilityLabel("Assistant is responding")
  }
}

struct TranscriptFinishNote: View {
  let message: JSON
  let streaming: Bool

  var body: some View {
    let reason = message["finish_reason"].string
    if streaming {
      EmptyView()
    } else if TranscriptAssistant.isInterrupted(message) || reason == "abort" {
      note("stop.circle", "Stopped before the reply finished.", .secondary)
    } else if reason == "length" {
      note(
        "exclamationmark.triangle", "The reply was cut off at the model's length limit.", .orange)
    } else if reason == "error" {
      note("exclamationmark.octagon", "The reply ended with an error.", .red)
    }
  }

  private func note(_ symbol: String, _ text: String, _ tint: Color) -> some View {
    Label(text, systemImage: symbol)
      .font(.caption)
      .foregroundStyle(tint)
  }
}

struct TranscriptPlainTextRow: View {
  let item: TranscriptItem
  let context: TranscriptContext

  var body: some View {
    if let speaker = item.voiceSpeaker {
      VStack(alignment: .leading, spacing: 4) {
        Label(speaker == "assistant" ? "Voice" : item.message.txWire("author")["name"].txNonBlank ?? "You",
          systemImage: speaker == "assistant" ? "waveform" : "mic")
          .font(.caption.weight(.medium)).foregroundStyle(.secondary)
        Text(verbatim: TranscriptWire.visible(item.text)).transcriptSelectable()
      }.frame(maxWidth: .infinity, alignment: .leading)
    } else if item.flag {
      VStack(alignment: .leading, spacing: 8) {
        Label("Goal report", systemImage: "flag.checkered")
          .font(.callout.weight(.semibold))
        RichContent(text: item.text, api: context.api, chatID: context.chatID)
      }
      .frame(maxWidth: .infinity, alignment: .leading)
    } else {
      RichContent(text: item.text, api: context.api, chatID: context.chatID)
        .frame(maxWidth: .infinity, alignment: .leading)
    }
  }
}

/// A collapsed row that reveals bounded text.
struct TranscriptCollapsibleRow: View {
  @Environment(\.followsTranscript) private var followsTranscript
  let symbol: String
  var tint: Color = .secondary
  let title: String
  var detail: String?
  let text: String
  var mono = false
  @State private var open = false
  @Environment(\.accessibilityReduceMotion) private var reduceMotion

  var body: some View {
    VStack(alignment: .leading, spacing: 6) {
      if text.isEmpty {
        TranscriptDisclosureLabel(
          symbol: symbol, tint: tint, title: title, detail: detail, open: false, chevron: false
        ) { EmptyView() }
        .accessibilityElement(children: .combine)
      } else {
        Button {
          if !open { followsTranscript?.wrappedValue = false }
          withAnimation(TranscriptStyle.animation(reduceMotion)) { open.toggle() }
        } label: {
          TranscriptDisclosureLabel(
            symbol: symbol, tint: tint, title: title, detail: detail, open: open
          ) {
            EmptyView()
          }
        }
        .buttonStyle(.plain)
        .accessibilityLabel([title, detail].compactMap { $0 }.joined(separator: ", "))
        .accessibilityValue(open ? "Expanded" : "Collapsed")
      }
      if open && !text.isEmpty {
        TranscriptPanel { TranscriptOutputText(text: text, mono: mono, lines: 30) }
          .padding(.leading, TranscriptStyle.iconWidth + 8)
          .transition(.opacity)
      }
    }
  }
}

struct TranscriptSystemRow: View {
  let text: String

  var body: some View {
    TranscriptCollapsibleRow(symbol: "gearshape", title: "System prompt", text: text, mono: true)
  }
}

struct TranscriptErrorRow: View {
  let errors: [JSON]
  @State private var open = false

  var body: some View {
    VStack(alignment: .leading, spacing: 8) {
      ForEach(Array(errors.enumerated()), id: \.offset) { _, error in
        let info = error.txWire("error_info")
        let title = info["title"].txNonBlank ?? "Error"
        let text = TranscriptWire.text(error["content"])
        let count = TranscriptRunSummaries.repeatCount(error)
        VStack(alignment: .leading, spacing: 4) {
          HStack(spacing: 8) {
            Image(systemName: "exclamationmark.triangle.fill").foregroundStyle(.red)
              .accessibilityHidden(true)
            Text(title).font(.callout.weight(.semibold))
            if count > 1 {
              Text("×\(count)").font(.caption.monospacedDigit()).foregroundStyle(.secondary)
            }
          }
          if let explanation = info["explanation"].txNonBlank {
            Text(explanation).font(.callout)
          }
          if !text.isEmpty {
            TranscriptOutputText(text: text, mono: false, lines: 6)
              .font(.callout)
              .foregroundStyle(.secondary)
          } else if TranscriptBuilder.isDeferred(error) {
            Text("Details of this error are not loaded.").font(.caption).foregroundStyle(.secondary)
          }
          if let action = info["suggested_action"].txNonBlank {
            Text(action).font(.caption).foregroundStyle(.secondary)
          }
        }
        .accessibilityElement(children: .combine)
      }
    }
    .padding(10)
    .frame(maxWidth: .infinity, alignment: .leading)
    .background(
      Color.red.opacity(0.08),
      in: RoundedRectangle(cornerRadius: TranscriptStyle.corner, style: .continuous))
  }
}

enum TranscriptEventLook {
  static func symbol(_ event: TranscriptEvent) -> String {
    if TranscriptGrouping.isPeerMail(event) { return "envelope" }
    if event.source == "agents.approval" { return "hand.raised" }
    switch event.subkind {
    case "tool_decision": return "checkmark.circle"
    case "ide_callback": return "desktopcomputer"
    case "process_completed": return "flag"
    case "cron_fire": return "alarm"
    case "tick": return "clock"
    case "summarization_marker": return "doc.text"
    case "cancellation_note": return "xmark.octagon"
    case "verifier_report": return "checkmark.seal"
    case "plan_delta": return "list.clipboard"
    case "goal_delta": return "target"
    case "goal_pursuit": return "safari"
    case "background_result": return "tray.full"
    case "system_notice": return "info.circle"
    default: return "circle.dashed"
    }
  }

  static func label(_ event: TranscriptEvent) -> String {
    if TranscriptGrouping.isPeerMail(event) {
      let mail = event.payload["mail"]
      let from = mail["from_alias"].txNonBlank ?? mail["from_chat"].txNonBlank ?? "another chat"
      let kind = (mail["kind"].txNonBlank ?? "note").capitalized
      return "\(kind) from \(from)"
    }
    switch event.subkind {
    case "tool_decision": return "Tool decision"
    case "ide_callback": return "IDE callback"
    case "process_completed": return "Process finished"
    case "cron_fire": return "Scheduled run"
    case "tick": return "Tick"
    case "summarization_marker": return "Context compacted"
    case "cancellation_note": return "Cancellation"
    case "verifier_report": return "Verifier report"
    case "plan_delta": return "Plan update"
    case "goal_delta": return "Goal update"
    case "goal_pursuit": return "Goal pursuit"
    case "background_result": return "Background result"
    case "system_notice":
      let parts = event.source.split(separator: ".").map {
        TranscriptToolNames.humanize(String($0))
      }
      return parts.isEmpty ? "Notice" : parts.joined(separator: " · ")
    default:
      return event.subkind.isEmpty ? "Event" : TranscriptToolNames.humanize(event.subkind)
    }
  }
}

struct TranscriptEventRow: View {
  let item: TranscriptItem

  var body: some View {
    if let event = item.event {
      let tone = TranscriptTone.of(event)
      let text =
        event.text.hasPrefix("[") && TranscriptGrouping.isPeerMail(event)
        ? String(event.text.drop(while: { $0 != "]" }).dropFirst()).trimmingCharacters(
          in: .whitespaces)
        : event.text
      TranscriptCollapsibleRow(
        symbol: TranscriptEventLook.symbol(event), tint: TranscriptStyle.tint(tone),
        title: TranscriptEventLook.label(event), detail: TranscriptWire.firstLine(text, 140),
        text: text.contains("\n") || text.count > 140 ? text : "")
    }
  }
}

struct TranscriptSummarizationRow: View {
  @Environment(\.followsTranscript) private var followsTranscript
  let item: TranscriptItem
  let context: TranscriptContext
  @State private var open = false
  @Environment(\.accessibilityReduceMotion) private var reduceMotion

  var body: some View {
    let report = item.message.txWire("compression_report")
    var facts: [String] = []
    if let saved = report["estimated_tokens_saved"].int, saved > 0 {
      facts.append("\(saved) tokens saved")
    }
    if let percent = report["reduction_percent"].double, percent > 0, percent <= 100 {
      facts.append("\(Int(percent))% smaller")
    }
    if let estimate = item.message["summarized_token_estimate"].int {
      facts.append("≈\(estimate) tokens")
    }
    let body = item.name.isEmpty ? item.text : item.name
    return VStack(alignment: .leading, spacing: 6) {
      Button {
        if !open { followsTranscript?.wrappedValue = false }
        withAnimation(TranscriptStyle.animation(reduceMotion)) { open.toggle() }
      } label: {
        TranscriptDisclosureLabel(
          symbol: "rectangle.compress.vertical", tint: .secondary, title: "Context compacted",
          detail: facts.joined(separator: " · "), open: open, chevron: !body.isEmpty
        ) { EmptyView() }
      }
      .buttonStyle(.plain)
      .allowsHitTesting(!body.isEmpty)
      .accessibilityValue(body.isEmpty ? "" : (open ? "Expanded" : "Collapsed"))
      if open && !body.isEmpty {
        TranscriptPanel {
          RichContent(text: body, api: context.api, chatID: context.chatID)
        }
        .padding(.leading, TranscriptStyle.iconWidth + 8)
      }
    }
  }
}

struct TranscriptSkillRow: View {
  let item: TranscriptItem

  var body: some View {
    TranscriptCollapsibleRow(
      symbol: "sparkles", tint: .accentColor, title: "Skill activated",
      detail: item.name.isEmpty ? nil : item.name, text: item.text)
  }
}

struct TranscriptSkillReportRow: View {
  let item: TranscriptItem
  let context: TranscriptContext

  var body: some View {
    VStack(alignment: .leading, spacing: 8) {
      Label(
        item.name.isEmpty ? "Skill report" : "Skill report · \(item.name)",
        systemImage: "doc.richtext"
      )
      .font(.callout.weight(.semibold))
      if !item.text.isEmpty {
        RichContent(text: item.text, api: context.api, chatID: context.chatID)
      }
    }
    .frame(maxWidth: .infinity, alignment: .leading)
  }
}

struct TranscriptContextFilesRow: View {
  let item: TranscriptItem

  var body: some View {
    let callID = item.message["tool_call_id"].string
    let title =
      callID == "knowledge_enrichment"
      ? "Recalled memories"
      : callID == "project_context" ? "Project context" : "Attached files"
    let names = item.parts.map { file -> String in
      let name = file["file_name"].string ?? "file"
      let line1 = file["line1"].int ?? 0
      let line2 = file["line2"].int ?? 0
      return line1 > 0 && line2 >= line1 ? "\(name):\(line1)-\(line2)" : name
    }
    TranscriptCollapsibleRow(
      symbol: "doc.on.doc", title: title,
      detail: TranscriptWire.plural(item.parts.count, "file", "files"),
      text: names.joined(separator: "\n"), mono: true)
  }
}

struct TranscriptToolJobRow: View {
  let item: TranscriptItem

  var body: some View {
    let meta = item.message.txWire("tool_job_result")
    let failed = item.message["tool_failed"].bool == true
    TranscriptCollapsibleRow(
      symbol: failed ? "exclamationmark.triangle" : "tray.and.arrow.down",
      tint: failed ? .red : .secondary, title: "Background result",
      detail: meta["tool_name"].string.map {
        TranscriptToolNames.humanize(TranscriptToolNames.normalize($0))
      },
      text: TranscriptWire.text(item.message["content"]))
  }
}

struct TranscriptDeferredRow: View {
  let item: TranscriptItem
  let context: TranscriptContext

  var body: some View {
    TranscriptDetailLoader(compact: item.message, position: item.index, context: context) {
      EmptyView()
    } content: { full in
      TranscriptLoadedRows(full: full, compact: item, context: context)
    }
  }
}

/// The full form of a compact row, rendered with the results the transcript already has.
struct TranscriptLoadedRows: View {
  let full: JSON
  let compact: TranscriptItem
  let context: TranscriptContext

  var body: some View {
    var row = full
    if row["_index"] == .null {
      row["_index"] = .number(Double(compact.message["_index"].txSafeInt ?? compact.index))
    }
    let items = TranscriptBuilder.build([row]).map { item -> TranscriptItem in
      var item = item
      item.index = compact.index
      for (id, result) in compact.results where item.results[id] == nil {
        item.results[id] = result
      }
      return item
    }
    return VStack(alignment: .leading, spacing: 8) {
      if items.isEmpty {
        Text("This entry has nothing to show.").font(.caption).foregroundStyle(.secondary)
      }
      ForEach(items) { item in
        TranscriptItemView(item: item, context: context)
      }
    }
  }
}
