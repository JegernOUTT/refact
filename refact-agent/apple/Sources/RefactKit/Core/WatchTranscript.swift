import Foundation

/// A run can contain real replies, reports and errors. Conversely, several pieces of a
/// split reply share the same message. Keep the member keys, not the run's scrolling ID.
enum WatchMessages {
  static func questions(_ sets: [JSON]) -> [JSON] {
    sets.filter { $0["tool_call_id"].txNonBlank?.hasPrefix("agent-approval:") == false }
  }

  static func items(_ rows: some Sequence<TranscriptRow>) -> [TranscriptItem] {
    var items: [TranscriptItem] = []
    for row in rows {
      switch row {
      case .item(let item):
        if visible(item) { items.append(item) }
      case .run(let run):
        items.append(contentsOf: run.members.lazy.filter(visible))
      }
    }
    return items
  }

  static func resolved(_ full: JSON, for compact: TranscriptItem) -> TranscriptItem? {
    guard !TranscriptBuilder.isDeferred(full), var item = TranscriptBuilder.build([full]).first,
      visible(item) else { return nil }
    item.index = compact.index
    item.key = compact.key
    return item
  }

  private static func visible(_ item: TranscriptItem) -> Bool {
    switch item.kind {
    case .user:
      return TranscriptGrouping.isGenuineRequest(item.message)
    case .assistant:
      if item.view?.prose != false, item.content?.contains(where: { !$0.isWhitespace }) == true { return true }
      if !citations(item).isEmpty { return true }
      if item.view?.footer != false,
        item.streaming || TranscriptAssistant.hasIssue(item.message) || item.message["finish_reason"].string == "length"
      { return true }
      return !answers(item).isEmpty
    case .plainText:
      return item.flag || item.voiceSpeaker != nil || item.message["tool_call_id"].txNonBlank == nil
    case .skillReport, .error: return true
    case .event:
      guard let event = item.event, event.text.contains(where: { !$0.isWhitespace }) else { return false }
      switch event.subkind {
      case "verifier_report", "cancellation_note": return true
      case "system_notice":
        return ["chat.attention_timeout", "chat.recovery", "chat.recovery_settings"].contains(event.source)
      default: return false
      }
    case .deferred:
      return ["user", "assistant", "plain_text", "event", "error"].contains(item.role)
    case .system, .contextFiles, .diffGroup, .skillActivated, .summarization, .toolJobResult:
      return false
    }
  }

  struct Citation: Equatable {
    let title: String
    let url: URL
  }

  static func citations(_ item: TranscriptItem) -> [Citation] {
    guard item.view?.sources != false else { return [] }
    var seen = Set<URL>()
    return item.message["citations"].array.compactMap { citation in
      guard let raw = citation["url"].string, case .external(let url)? = RichURLPolicy.link(raw),
        let host = url.host, url.user == nil, url.password == nil, seen.insert(url).inserted
      else { return nil }
      return Citation(title: TranscriptWire.visible(citation["title"].txNonBlank ?? host), url: url)
    }
  }

  /// The shared projector folds submitted replies into their question. Never turn a
  /// pending question or an approval into a second set of controls in the transcript.
  static func answers(_ item: TranscriptItem) -> [QuestionResponses.Entry] {
    guard !item.answers.isEmpty else { return [] }
    var entries = [QuestionResponses.Entry]()
    for call in item.visibleCalls where call.tool == "ask_questions" {
      guard let id = call.callID, !id.hasPrefix("agent-approval:"), let reply = item.answers[id] else { continue }
      let questions = TranscriptQuestions.questions(call, result: item.results[id])
      let response = TranscriptWire.parseArgs(reply)
      let legacy = response["type"].string == "ask_questions_answer" ? [:]
        : TranscriptQuestions.answers(reply, ids: questions.compactMap { $0["id"].string })
      for question in questions {
        guard let key = question["id"].string, let text = question["text"].string else { continue }
        let answer = response["answers"].array.first { $0["id"].string == key }
        let prefix = answer?["disposition"].string == "defaulted" ? "Default: " : ""
        guard let value = answer.map(QuestionResponses.label) ?? legacy[key], !value.isEmpty else { continue }
        entries.append(.init(id: key, question: text, answer: prefix + value, explanation: answer?["explanation"].string))
      }
      if let comment = QuestionResponses.comments(response) ?? legacy["__additional__"] {
        entries.append(.init(id: "__additional__", question: "Comments", answer: comment, explanation: nil))
      }
    }
    return entries
  }

  static func hasVisibleContent(_ document: RichDocument) -> Bool {
    document.blocks.contains { block in
      switch block {
      case .paragraph(let content), .heading(_, let content):
        return RichInline.plainText(content).contains { !$0.isWhitespace }
      default: return true
      }
    }
  }

  enum Attachment: Equatable {
    case image(RichImageSource)
    case file(String)

    init?(_ part: JSON) {
      let type = part["m_type"].string ?? ""
      if type == "attachment" || part["type"].string == "attachment" {
        let raw = part["m_content"].string ?? ""
        let name = part["name"].txNonBlank
          ?? (raw.utf8.count <= 65_536 ? TranscriptWire.parseArgs(raw)["name"].txNonBlank : nil)
        self = .file(TranscriptWire.visible(name ?? "Attachment"))
      } else if type.hasPrefix("image/") || part["type"].string == "image_url" {
        let raw = part["image_url"]["url"].string ?? part["m_content"].string ?? ""
        guard raw.utf8.count < 2_700_000 else { self = .image(.unsupported); return }
        if raw.hasPrefix("data:image/"), case .raster(let mime, let payload) = RichImageSource(raw) {
          self = .image(.raster(mime: mime, payload: payload))
        } else if RichImageSource.rasterTypes.contains(type), !raw.hasPrefix("data:") {
          self = .image(.raster(mime: type, payload: raw))
        } else {
          self = .image(.unsupported)
        }
      } else { return nil }
    }
  }
}

#if os(watchOS)
  import SwiftUI

  struct WatchTranscript: View {
    let rows: TranscriptSnapshot
    let context: TranscriptContext
    let reading: ReadingPosition

    private func row(_ item: TranscriptItem) -> some View {
      WatchMessageRow(item: item, context: context)
        .equatable()
        .modifier(ReadingRow(id: item.id, index: item.message["_index"].int ?? item.index, tracker: reading))
        .id(item.id)
    }

    var body: some View {
      let tail = WatchMessages.items(rows.last.map { [$0] } ?? [])
      LazyVStack(alignment: .leading, spacing: 10) {
        if !rows.isEmpty && rows.watchHistory.isEmpty && tail.isEmpty {
          Text("No messages to show").font(.caption).foregroundStyle(.secondary)
        }
        ForEach(rows.watchHistory) { item in row(item) }
        ForEach(tail) { item in row(item) }
      }
      .scrollTargetLayout()
      .frame(maxWidth: .infinity, alignment: .leading)
      .environment(\.openURL, OpenURLAction { url in
        RichLinkRoute(url) == .system ? .systemAction : .discarded
      })
    }
  }

  private struct WatchMessageRow: View, Equatable {
    let item: TranscriptItem
    let context: TranscriptContext

    var body: some View {
      if item.kind == .deferred {
        TranscriptDetailLoader(compact: item.message, position: item.index, context: context) {
          EmptyView()
        } content: { full in
          if let resolved = WatchMessages.resolved(full, for: item) { message(resolved) }
        }
      } else {
        message(item)
      }
    }

    @ViewBuilder private func message(_ item: TranscriptItem) -> some View {
      switch item.kind {
      case .user: WatchUserBubble(item: item, context: context)
      case .assistant: assistant(item)
      case .plainText: TranscriptPlainTextRow(item: item, context: context)
      case .skillReport: TranscriptSkillReportRow(item: item, context: context)
      case .error: TranscriptErrorRow(errors: item.parts)
      case .event:
        if let event = item.event {
          VStack(alignment: .leading, spacing: 4) {
            Label(TranscriptEventLook.label(event), systemImage: TranscriptEventLook.symbol(event))
              .font(.caption.weight(.semibold)).foregroundStyle(TranscriptStyle.tint(TranscriptTone.of(event)))
            RichContent(text: event.text, api: context.api, chatID: context.chatID)
          }
        }
      default: EmptyView()
      }
    }

    private func assistant(_ item: TranscriptItem) -> some View {
      let citations = WatchMessages.citations(item)
      let answers = WatchMessages.answers(item)
      return VStack(alignment: .leading, spacing: 6) {
        if item.view?.prose != false, let text = item.content, text.contains(where: { !$0.isWhitespace }) {
          StreamingRichContent(text: text, streaming: item.streaming, api: context.api, chatID: context.chatID)
        } else if item.streaming && item.view?.footer != false {
          TranscriptTypingIndicator()
        }
        if !citations.isEmpty {
          Text("Sources").font(.caption.weight(.semibold)).foregroundStyle(.secondary)
          ForEach(citations, id: \.url) { citation in
            Link(destination: citation.url) {
              Label(citation.title, systemImage: "link").font(.caption).actionTarget()
            }
            .buttonStyle(.plain)
            .accessibilityValue(citation.url.host ?? "")
          }
        }
        ForEach(answers.indices, id: \.self) { index in
          let entry = answers[index]
          VStack(alignment: .leading, spacing: 4) {
            Text(verbatim: TranscriptWire.visible(entry.question)).font(.callout.weight(.medium))
            Label(TranscriptWire.visible(entry.answer), systemImage: "arrowshape.turn.up.left")
              .foregroundStyle(Color.accentColor)
            if let explanation = entry.explanation, !explanation.isEmpty {
              Text(verbatim: TranscriptWire.visible(explanation)).font(.caption)
            }
          }
          .accessibilityElement(children: .combine)
        }
        if item.view?.footer != false {
          TranscriptFinishNote(message: item.message, streaming: item.streaming)
        }
      }
      .frame(maxWidth: .infinity, alignment: .leading)
    }
  }

  private struct WatchUserBubble: View {
    let item: TranscriptItem
    let context: TranscriptContext
    @Environment(\.followsTranscript) private var followsTranscript
    @State private var expanded = false

    var body: some View {
      let author = item.message.txWire("author")["name"].txNonBlank.map(TranscriptWire.visible)
      let text = item.messageSource
      let head = TranscriptWire.head(text, lines: 60, chars: TranscriptUserView.collapsedChars)
      let attachments = item.message["content"].array.compactMap(WatchMessages.Attachment.init)
      VStack(alignment: .leading, spacing: 6) {
        if let author { Text(verbatim: author).font(.caption.weight(.medium)).foregroundStyle(.secondary) }
        if !text.isEmpty {
          let visible = TranscriptWire.visible(expanded ? text : head.text)
          if visible.utf8.count > 32_768 {
            Text(verbatim: visible)
          } else {
            markdown(visible, author: author ?? "You")
          }
        }
        if head.truncated {
          Button {
            if !expanded { followsTranscript?.wrappedValue = false }
            expanded.toggle()
          } label: {
            Text(expanded ? "Show less" : "Show more").font(.caption).actionTarget()
          }
          .buttonStyle(.borderless)
        }
        ForEach(attachments.indices, id: \.self) { index in
          switch attachments[index] {
          case .file(let name):
            Label(name, systemImage: "paperclip").font(.caption).accessibilityLabel("Attachment: \(name)")
          case .image(let source):
            WatchGraphic(source: source, title: "Attached image")
          }
        }
      }
      .padding(6)
      .background(Color.accentColor.opacity(0.15), in: RoundedRectangle(cornerRadius: 12))
      .frame(maxWidth: .infinity, alignment: .trailing)
      .padding(.leading, 8)
      .accessibilityElement(children: .contain)
    }

    private func markdown(_ visible: String, author: String) -> some View {
      RichPreparedDocument(text: visible) { document in
        if !WatchMessages.hasVisibleContent(document) {
          Text(verbatim: visible).accessibilityLabel("\(author) said: \(visible)")
        } else if document.blocks.count == 1, case .paragraph(let content) = document.blocks.first {
          let styled = RichAttributed.make(content, links: false)
          Text(styled).accessibilityLabel("\(author) said: \(String(styled.characters))")
        } else {
          RichWatchBlocks(
            blocks: document.blocks, context: RichContext(api: context.api, chatID: context.chatID, inert: true)
          )
          .accessibilityElement(children: .contain)
          .accessibilityLabel("\(author) said")
        }
      }
    }
  }
#endif
