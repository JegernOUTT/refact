import SwiftUI

// Tool rows: one-line call summaries with lazy details, folded tool runs with pinned
// attention rows, Python runs (live and recorded), questions and approval indicators.
// Approval and answer actions belong to the composer; rows only show what is pending.

struct TranscriptCallRow: View {
  let call: TranscriptCall
  let owner: TranscriptItem
  let context: TranscriptContext
  var pinned = false
  var inlineMenu = false
  @Environment(\.followsTranscript) private var followsTranscript
  private var showInlineApproval: Bool {
    #if os(watchOS)
      true
    #else
      false
    #endif
  }
  @State private var open = false
  @Environment(\.accessibilityReduceMotion) private var reduceMotion

  var body: some View {
    let state = TranscriptCallStates.state(call, owner: owner)
    let summary = TranscriptCallSummaries.of(call, owner: owner, state: state)
    VStack(alignment: .leading, spacing: 6) {
      HStack(spacing: 4) {
        Button {
          if !open { followsTranscript?.wrappedValue = false }
          withAnimation(TranscriptStyle.animation(reduceMotion)) { open.toggle() }
        } label: {
          TranscriptCallHeader(summary: summary, open: open)
        }
        .buttonStyle(.plain)
        .accessibilityLabel(summary.spoken)
        .accessibilityValue(open ? "Expanded" : "Collapsed")
        .accessibilityHint(open ? "Hides details" : "Shows details")
        if inlineMenu { TranscriptMessageActions(item: owner, placement: .menu) }
      }
      if call.needsApproval && (open || showInlineApproval) {
        TranscriptApprovalNote(call: call)
          .padding(.leading, TranscriptStyle.detailInset)
      }
      if open {
        TranscriptCallDetail(call: call, owner: owner, summary: summary, context: context)
          .padding(.leading, TranscriptStyle.detailInset)
          .transition(.opacity)
      }
    }
  }
}

struct TranscriptCallHeader: View {
  let summary: TranscriptCallSummary
  let open: Bool

  var body: some View {
    #if os(watchOS)
      VStack(alignment: .leading, spacing: 2) {
        HStack(spacing: 4) {
          Image(systemName: summary.symbol).accessibilityHidden(true)
          Text(summary.verb).lineLimit(1)
          Spacer(minLength: 0)
          TranscriptStatusBadge(status: summary.status)
          Image(systemName: "chevron.right").font(.caption2)
            .rotationEffect(.degrees(open ? 90 : 0)).accessibilityHidden(true)
        }
        if let target = summary.target {
          Text(TranscriptWire.visible(target)).font(.caption2).foregroundStyle(.secondary)
            .lineLimit(1).truncationMode(.middle)
        }
      }
      .font(.footnote)
      .frame(minHeight: NativeLayout.target)
      .contentShape(Rectangle())
    #else
    HStack(spacing: 6) {
      Image(systemName: summary.symbol)
        .foregroundStyle(
          summary.status == .done ? Color.secondary : TranscriptStyle.tint(summary.status)
        )
        .frame(width: TranscriptStyle.iconWidth)
        .accessibilityHidden(true)
      Text(summary.verb)
        .fontWeight(.medium)
        .lineLimit(1)
        .layoutPriority(2)
      if let target = summary.target {
        Text(TranscriptWire.visible(target))
          .font(summary.mono ? .callout.monospaced() : .callout)
          .foregroundStyle(.secondary)
          .lineLimit(1)
          .truncationMode(.middle)
          .layoutPriority(1)
      }
      if let meta = summary.meta {
        Text(meta)
          .font(.caption)
          .foregroundStyle(.secondary)
          .lineLimit(1)
      }
      Spacer(minLength: 4)
      TranscriptStatusBadge(status: summary.status)
        .lineLimit(1).fixedSize().layoutPriority(3)
      if let since = summary.liveSince {
        TranscriptElapsed(since: since).font(.caption).foregroundStyle(.secondary).lineLimit(1).fixedSize()
      } else if let ms = summary.durationMs {
        Text(TranscriptDurations.format(ms))
          .lineLimit(1).fixedSize().layoutPriority(3)
          .font(.caption.monospacedDigit())
          .foregroundStyle(.secondary)
      }
      Image(systemName: "chevron.right")
        .font(.caption2.weight(.semibold))
        .foregroundStyle(.tertiary)
        .rotationEffect(.degrees(open ? 90 : 0))
        .accessibilityHidden(true)
    }
    .font(.callout)
    #if os(iOS)
      .frame(minHeight: NativeLayout.target + 2)
    #else
      .frame(minHeight: 28)
    #endif
    .contentShape(Rectangle())
    #endif
  }
}

struct TranscriptStatusBadge: View {
  let status: TranscriptCallStatus
  @Environment(\.accessibilityReduceMotion) private var reduceMotion

  var body: some View {
    switch status {
    case .running:
      if reduceMotion {
        Image(systemName: "hourglass").foregroundStyle(Color.accentColor).accessibilityHidden(true)
      } else {
        ProgressView().controlSize(.mini).accessibilityHidden(true)
      }
    case .approval:
      Label("Needs approval", systemImage: "hand.raised.fill")
        .font(.caption.weight(.medium))
        .foregroundStyle(.orange)
        #if os(watchOS)
          .labelStyle(.iconOnly)
        #else
          .labelStyle(.titleAndIcon)
        #endif
    case .failed:
      Label("Failed", systemImage: "xmark.circle.fill")
        .font(.caption.weight(.medium))
        .foregroundStyle(.red)
    case .stopped:
      Image(systemName: "stop.circle").font(.caption).foregroundStyle(.secondary)
    case .pending:
      Image(systemName: "clock").font(.caption).foregroundStyle(.tertiary)
    case .done:
      EmptyView()
    }
  }
}

/// What is pending for this call. The composer owns the decision controls.
struct TranscriptApprovalNote: View {
  let call: TranscriptCall

  var body: some View {
    VStack(alignment: .leading, spacing: 4) {
      if call.pendingApproval.txIsObject {
        let reason = call.pendingApproval
        let command = reason["command"].txNonBlank
        Label {
          Text(command.map { "Waiting for approval to run \($0)" } ?? "Waiting for your approval")
            .lineLimit(2)
        } icon: {
          Image(systemName: "hand.raised")
        }
        if let rule = reason["rule"].txNonBlank {
          Text("Rule: \(rule)").foregroundStyle(.secondary)
        }
      }
      ForEach(Array(call.pythonApprovals.enumerated()), id: \.offset) { _, request in
        let tool = request["tool_name"].string ?? "tool"
        let detail = request["command"].txNonBlank ?? request["args_preview"].txNonBlank
        Label {
          Text(
            "Script wants to call \(tool)\(detail.map { ": \(TranscriptWire.clip($0, 120))" } ?? "")"
          )
          .lineLimit(2)
        } icon: {
          Image(
            systemName: request["needs_person"].bool == true
              ? "person.badge.shield.checkmark" : "hand.raised")
        }
      }
      #if os(watchOS)
        Text("Open Review requests below.").foregroundStyle(.secondary)
      #else
        Text("Review this request below.").foregroundStyle(.secondary)
      #endif
    }
    .font(.caption)
    .foregroundStyle(.orange)
    .accessibilityElement(children: .combine)
  }
}

struct TranscriptCallDetail: View {
  let call: TranscriptCall
  let owner: TranscriptItem
  let summary: TranscriptCallSummary
  let context: TranscriptContext

  var body: some View {
    let result = call.callID.flatMap { owner.results[$0] }
    if let result, result.txWire("deferred_output").bool == true {
      TranscriptDetailLoader(compact: result, position: owner.index, context: context) {
        TranscriptCallContent(call: call, owner: owner, result: result)
      } content: { full in
        details(full)
      }
    } else {
      details(result)
    }
  }

  @ViewBuilder private func details(_ result: JSON?) -> some View {
    #if os(watchOS)
      WatchToolReaderButton(call: call, owner: owner, summary: summary, result: result)
    #endif
    TranscriptCallContent(call: call, owner: owner, result: result)
  }
}

#if os(watchOS)
private struct WatchToolReaderButton: View {
  let call: TranscriptCall
  let owner: TranscriptItem
  let summary: TranscriptCallSummary
  let result: JSON?
  @State private var reading = false

  var body: some View {
    Button { reading = true } label: {
      Label("Open tool details", systemImage: "doc.text.magnifyingglass")
        .font(.caption).frame(maxWidth: .infinity, alignment: .leading).actionTarget()
    }
    .buttonStyle(.plain)
    .foregroundStyle(Color.accentColor)
    .accessibilityLabel("Open tool details")
    .accessibilityValue(summary.spoken)
    .sheet(isPresented: $reading) {
      WatchReader(title: "Tool details") {
        Text(TranscriptWire.visible(summary.spoken))
          .font(.headline).accessibilityAddTraits(.isHeader)
        TranscriptCallContent(call: call, owner: owner, result: result, reader: true)
          .environment(\.followsTranscript, nil)
          .environment(\.richInternalLinkHandler, nil)
      }
    }
  }
}
#endif

private struct TranscriptCallContent: View {
  let call: TranscriptCall
  let owner: TranscriptItem
  let result: JSON?
  var reader = false

  var body: some View {
    let diffs = call.callID.flatMap { owner.diffsByCall[$0] } ?? []
    let files = call.callID.flatMap { owner.filesByCall[$0] } ?? []
    let folded = call.callID.flatMap { owner.foldedByCall[$0] }
    TranscriptPanel {
      if call.tool == "python" {
        TranscriptPythonBody(call: call, result: result, extra: TranscriptCallStates.pythonExtra(result))
        if !diffs.isEmpty { TranscriptDiffGroupView(diffs: diffs) }
      } else {
        if !diffs.isEmpty {
          TranscriptDiffGroupView(diffs: diffs)
        } else if reader, !call.args.object.isEmpty {
          LazyVStack(alignment: .leading, spacing: 6) {
            ForEach(call.args.object.keys.sorted(), id: \.self) { key in
              let value = call.args[key]
              VStack(alignment: .leading, spacing: 2) {
                Text(TranscriptWire.visible(key)).font(.caption.weight(.semibold)).foregroundStyle(.secondary)
                TranscriptOutputText(text: value.string ?? TranscriptJSONText.preview(value), lines: 12)
              }
            }
          }
        } else {
          TranscriptArguments(call: call)
        }
        if !files.isEmpty {
          VStack(alignment: .leading, spacing: 2) {
            ForEach(Array(files.enumerated()), id: \.offset) { _, file in
              Label(file["file_name"].string ?? "file", systemImage: "doc.text")
                .font(.caption.monospaced())
                .lineLimit(reader ? nil : 1)
                .truncationMode(.middle)
            }
          }
        }
        if let folded, let event = TranscriptEvent(folded) {
          Label(
            TranscriptWire.firstLine(event.text, 160).isEmpty
              ? TranscriptEventLook.label(event) : TranscriptWire.firstLine(event.text, 160),
            systemImage: TranscriptEventLook.symbol(event)
          )
          .font(.caption)
          .foregroundStyle(TranscriptStyle.tint(TranscriptTone.of(event)))
        }
        if let result {
          if result.txWire("deferred_output").bool != true {
            if reader { Text("Result").font(.caption.weight(.semibold)).foregroundStyle(.secondary) }
            TranscriptResultText(result: result)
          }
        } else if !call.server {
          Text("No result recorded yet.").font(.caption).foregroundStyle(.secondary)
        }
      }
    }
  }
}

struct TranscriptArguments: View {
  let call: TranscriptCall

  var body: some View {
    let args = call.args
    if let command = args["command"].string ?? args["cmd"].string {
      TranscriptOutputText(text: command, lines: 12)
    } else if call.arguments.trimmingCharacters(in: .whitespaces) != "{}", !args.object.isEmpty {
      VStack(alignment: .leading, spacing: 3) {
        ForEach(args.object.keys.sorted().prefix(12), id: \.self) { key in
          let value = args[key]
          HStack(alignment: .firstTextBaseline, spacing: 6) {
            Text(key).font(.caption.weight(.medium)).foregroundStyle(.secondary)
            Text(TranscriptWire.visible(TranscriptJSONText.preview(value)))
              .font(.caption.monospaced())
              .lineLimit(value.string?.contains("\n") == true ? 6 : 2)
              .transcriptSelectable()
          }
        }
        if args.object.count > 12 {
          Text("\(args.object.count - 12) more arguments").font(.caption).foregroundStyle(
            .secondary)
        }
      }
    } else if !call.arguments.isEmpty, args.object.isEmpty,
      call.arguments.trimmingCharacters(in: .whitespaces) != "{}"
    {
      TranscriptOutputText(text: call.arguments, lines: 8)
    }
  }
}

enum TranscriptJSONText {
  static func preview(_ value: JSON) -> String {
    switch value {
    case .string(let text): return TranscriptWire.head(text, lines: 6, chars: 600).text
    case .number(let number):
      return number == number.rounded() && abs(number) < 1e15 ? String(Int64(number)) : String(number)
    case .bool(let flag): return flag ? "true" : "false"
    case .null: return "null"
    case .array(let items): return "[\(items.count) items]"
    case .object(let fields): return "{\(fields.count) fields}"
    }
  }
}

struct TranscriptResultText: View {
  let result: JSON

  var body: some View {
    let text = TranscriptWire.text(result["content"])
    let images = result["content"].array.filter { ($0["m_type"].string ?? "").hasPrefix("image/") }
      .count
    VStack(alignment: .leading, spacing: 4) {
      if result["tool_failed"].bool == true {
        Label("The tool reported a failure.", systemImage: "xmark.octagon").font(.caption)
          .foregroundStyle(.red)
      }
      if !text.isEmpty {
        TranscriptOutputText(text: text, lines: 24)
      } else if images == 0 {
        Text("Empty result.").font(.caption).foregroundStyle(.secondary)
      }
      if images > 0 {
        Label(TranscriptWire.plural(images, "image", "images"), systemImage: "photo").font(.caption)
          .foregroundStyle(.secondary)
      }
    }
  }
}

// MARK: - Python

struct TranscriptPythonBody: View {
  let call: TranscriptCall
  let result: JSON?
  let extra: JSON

  var body: some View {
    let live = call.livePython
    let recorded = extra != .null
    let calls = recorded ? extra["calls"].array : live["calls"].array
    let total = recorded ? (extra["calls_total"].int ?? calls.count) : calls.count
    let stdout =
      recorded
      ? (extra["stdout_preview"].string ?? "")
      : (live["stdout"].string ?? live["stdout_tail"].string ?? "")
    let resultPreview =
      extra["result_preview"].string?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
    let code = call.args["code"].string ?? ""
    VStack(alignment: .leading, spacing: 8) {
      TranscriptPythonState(
        extra: extra, live: live, result: result, waiting: !call.pythonApprovals.isEmpty)
      if !code.isEmpty {
        #if os(watchOS)
          RichWatchBlock(block: .code(language: "python", code: code, closed: true))
        #else
          RichCodeBlock(language: "python", code: code)
        #endif
      } else if call.arguments.trimmingCharacters(in: .whitespaces) == "{}" {
        Text("Code is not part of this compact history row.").font(.caption).foregroundStyle(
          .secondary)
      }
      if !calls.isEmpty || total > 0 {
        VStack(alignment: .leading, spacing: 3) {
          ForEach(Array(calls.enumerated()), id: \.offset) { _, record in
            TranscriptNestedCallRow(record: record)
          }
          if total > calls.count {
            Text("Showing \(calls.count) of \(TranscriptWire.plural(total, "call", "calls"))")
              .font(.caption)
              .foregroundStyle(.secondary)
          }
        }
      }
      if !stdout.isEmpty {
        Text("Output").font(.caption.weight(.semibold)).foregroundStyle(.secondary)
        TranscriptOutputText(text: recorded ? stdout : String(stdout.suffix(4_000)), lines: 20)
      }
      if !resultPreview.isEmpty, resultPreview != "null", resultPreview != "None" {
        Text("Result").font(.caption.weight(.semibold)).foregroundStyle(.secondary)
        TranscriptOutputText(text: resultPreview, lines: 20)
      }
      if !recorded, live == .null, let result, !TranscriptBuilder.isDeferred(result) {
        TranscriptResultText(result: result)
      }
    }
  }
}

struct TranscriptPythonState: View {
  let extra: JSON
  let live: JSON
  let result: JSON?
  let waiting: Bool

  var body: some View {
    if waiting {
      Label("A call is waiting for your review.", systemImage: "hand.raised")
        .font(.caption).foregroundStyle(.orange)
    } else if extra == .null {
      if live["status"].string == "background" {
        Label(
          "Running in the background. The result appears here when the run finishes.",
          systemImage: "moon.zzz"
        )
        .font(.caption).foregroundStyle(.secondary)
      }
    } else {
      let status = extra["status"].string ?? ""
      let error = extra["error"]
      if status == "cancelled" {
        let pending = extra["calls"].array.contains { $0["approval"].string == "cancelled" }
        Text(
          pending
            ? "Stopped while waiting for approval. The pending call did not run."
            : "Stopped before it finished."
        )
        .font(.caption).foregroundStyle(.secondary)
      } else if status == "limit_exceeded" {
        Label(
          "Run limit exceeded\(error["type"].txNonBlank.map { " (\($0))" } ?? "").",
          systemImage: "gauge.with.dots.needle.100percent"
        )
        .font(.caption).foregroundStyle(.orange)
      } else if error.txIsObject {
        VStack(alignment: .leading, spacing: 2) {
          Text(
            "\(error["type"].string ?? "Error")\(error["message"].txNonBlank.map { ": \($0)" } ?? "")"
          )
          .font(.caption.monospaced())
          .foregroundStyle(.red)
          .lineLimit(6)
          if let hint = error["hint"].txNonBlank {
            Text(hint).font(.caption).foregroundStyle(.secondary)
          }
        }
      } else if status == "timed_out" {
        Text("Timed out before it finished.").font(.caption).foregroundStyle(.red)
      }
      if extra["read_only"].bool == true {
        Label("Read-only: files could be written only under ARTIFACTS_DIR.", systemImage: "lock")
          .font(.caption).foregroundStyle(.secondary)
      }
    }
  }
}

struct TranscriptNestedCallRow: View {
  let record: JSON

  var body: some View {
    let status = record["status"].string ?? "unknown"
    let tool = record["tool"].string ?? "tool"
    let model = tool == "llm"
    let symbol: String = {
      switch status {
      case "running": return "circle.dotted"
      case "ok": return "checkmark.circle"
      case "failed": return "xmark.circle"
      case "denied": return "hand.raised.slash"
      case "cancelled": return "stop.circle"
      default: return "questionmark.circle"
      }
    }()
    let tint: Color =
      status == "failed" || status == "denied"
      ? .red : (status == "running" ? .accentColor : .secondary)
    let detail = record["summary"].txNonBlank ?? record["args_preview"].txNonBlank
    HStack(spacing: 6) {
      Image(systemName: symbol).foregroundStyle(tint).accessibilityHidden(true)
      Text(model ? (record["model"].txNonBlank ?? "Model call") : TranscriptWire.visible(tool))
        .font(.caption.monospaced())
        .lineLimit(1)
      if let detail {
        Text(TranscriptWire.firstLine(detail, 120))
          .font(.caption)
          .foregroundStyle(.secondary)
          .lineLimit(1)
          .truncationMode(.tail)
      }
      Spacer(minLength: 4)
      if let ms = record["duration_ms"].int, status != "running" {
        Text(TranscriptDurations.format(ms)).lineLimit(1).fixedSize().font(.caption2.monospacedDigit()).foregroundStyle(
          .secondary)
      }
    }
    .accessibilityElement(children: .combine)
    .accessibilityLabel(
      "\(model ? "Model call" : tool), \(status)\(detail.map { ", \(TranscriptWire.clip($0, 80))" } ?? "")"
    )
  }
}

// MARK: - Questions

enum TranscriptQuestions {
  /// Web `parseAnswersFromMessage`: `> [id] question` headers followed by the answer.
  static func answers(_ content: String, ids: [String]) -> [String: String] {
    let known = Set(ids + ["__additional__"])
    if let reply = try? JSONDecoder().decode(JSON.self, from: Data(content.utf8)),
      reply["type"].string == "ask_questions_answer"
    {
      var values = [String: String]()
      for answer in reply["answers"].array {
        guard let id = answer["id"].string, known.contains(id) else { continue }
        if answer["disposition"].string == "skipped" {
          values[id] = "Skipped"
          continue
        }
        let item = answer["answer"]
        let text =
          item.txNonBlank ?? item.bool.map { $0 ? "Yes" : "No" }
          ?? item.array.compactMap(\.string).joined(separator: ", ")
        if !text.isEmpty {
          values[id] = answer["disposition"].string == "defaulted" ? "Default: " + text : text
        }
      }
      if let comment = reply["overall_comments"].txNonBlank { values["__additional__"] = comment }
      return values
    }
    let lines = content.components(separatedBy: "\n")
    var result: [String: String] = [:]
    var current: String?
    var buffer: [String] = []
    func flush() {
      guard let id = current else { return }
      var answer = buffer.joined(separator: "\n").trimmingCharacters(in: .whitespacesAndNewlines)
      if answer.hasPrefix("```"), let newline = answer.firstIndex(of: "\n"),
        let fence = answer.range(of: "```", options: .backwards), fence.lowerBound > newline
      {
        answer = String(answer[answer.index(after: newline)..<fence.lowerBound])
          .trimmingCharacters(in: .whitespacesAndNewlines)
      }
      if !answer.isEmpty { result[id] = answer }
    }
    for line in lines {
      if line.hasPrefix("> ["), let close = line.firstIndex(of: "]") {
        let id = String(line[line.index(line.startIndex, offsetBy: 3)..<close])
        if known.contains(id) {
          flush()
          current = id
          buffer = []
          continue
        }
      }
      if current != nil { buffer.append(line) }
    }
    flush()
    return result
  }

  static func questions(_ call: TranscriptCall, result: JSON?) -> [JSON] {
    if let text = result?["content"].string,
      let parsed = try? JSONDecoder().decode(JSON.self, from: Data(text.utf8)),
      !parsed["questions"].array.isEmpty
    {
      return parsed["questions"].array
    }
    return call.args["questions"].array
  }
}

struct TranscriptQuestionsCard: View {
  let call: TranscriptCall
  let owner: TranscriptItem

  var body: some View {
    let result = call.callID.flatMap { owner.results[$0] }
    let questions = TranscriptQuestions.questions(call, result: result)
    let reply = call.callID.flatMap { owner.answers[$0] }
    let answers =
      reply.map { TranscriptQuestions.answers($0, ids: questions.compactMap { $0["id"].string }) }
      ?? [:]
    let failed = result?["tool_failed"].bool == true
    let state: (String, String, Color) =
      failed
      ? ("Failed", "xmark.circle.fill", .red)
      : !answers.isEmpty
        ? ("Answered", "checkmark.circle.fill", .green)
        : result != nil
          ? ("Waiting for your answer", "hand.raised.fill", .orange)
          : owner.streaming
            ? ("Asking…", "ellipsis", .secondary)
            : ("No result yet", "clock", .secondary)
    VStack(alignment: .leading, spacing: 10) {
      let header = ViewThatFits(in: .horizontal) {
        HStack(spacing: 8) {
          Label(questions.count == 1 ? "Question" : "Questions", systemImage: "questionmark.bubble")
            .font(.callout.weight(.semibold)).fixedSize()
          Spacer(minLength: 4)
          Label(state.0, systemImage: state.1).font(.caption.weight(.medium)).foregroundStyle(state.2).fixedSize()
        }
        VStack(alignment: .leading, spacing: 4) {
          Label(questions.count == 1 ? "Question" : "Questions", systemImage: "questionmark.bubble")
            .font(.callout.weight(.semibold))
          Label(state.0, systemImage: state.1).font(.caption.weight(.medium)).foregroundStyle(state.2)
        }
      }
      header
      ForEach(Array(questions.enumerated()), id: \.offset) { _, question in
        let id = question["id"].string ?? ""
        VStack(alignment: .leading, spacing: 4) {
          Text(TranscriptWire.visible(question["text"].string ?? ""))
            .font(.callout)
            .frame(maxWidth: .infinity, alignment: .leading)
          let options = question["options"].array.compactMap(\.string)
          if !options.isEmpty && answers[id] == nil {
            Text(options.joined(separator: " · "))
              .font(.caption)
              .foregroundStyle(.secondary)
          } else if question["type"].string == "yes_no" && answers[id] == nil {
            Text("Yes · No").font(.caption).foregroundStyle(.secondary)
          }
          if let answer = answers[id] {
            Label(TranscriptWire.visible(answer), systemImage: "arrowshape.turn.up.left")
              .font(.callout)
              .foregroundStyle(Color.accentColor)
          }
        }
        .accessibilityElement(children: .combine)
      }
      if let comments = answers["__additional__"] {
        Text(comments).font(.caption).foregroundStyle(.secondary)
      }
      if !failed, answers.isEmpty, result != nil {
        Text("Answer in the composer below.").font(.caption).foregroundStyle(.secondary)
      }
    }
    .padding(12)
    .frame(maxWidth: .infinity, alignment: .leading)
    .background(
      .quaternary.opacity(0.5),
      in: RoundedRectangle(cornerRadius: TranscriptStyle.corner, style: .continuous)
    )
    .overlay(
      RoundedRectangle(cornerRadius: TranscriptStyle.corner, style: .continuous)
        .strokeBorder(state.2.opacity(answers.isEmpty && !failed && result != nil ? 0.45 : 0.15))
    )
  }
}

// MARK: - Tool runs

struct TranscriptRunView: View {
  let run: TranscriptToolRun
  let context: TranscriptContext
  @State private var open = false
  @State private var shown = TranscriptRunView.window
  @Environment(\.followsTranscript) private var followsTranscript
  @Environment(\.accessibilityReduceMotion) private var reduceMotion

  static let window = 40

  var body: some View {
    let states = TranscriptRunSummaries.states(for: run)
    let summary = TranscriptRunSummaries.summarize(
      run.calls, states: states, diffs: run.diffsByCall, cards: run.cards, run: run)
    let pins =
      open
      ? []
      : run.owners.filter { entry in
        let live = entry.call.livePython["status"].string
        let state = states[entry.call.id]
        return state?.attention == true
          || ((run.merged || live == "running") && (live == "running" || live == "background")
            && state?.python == .null)
      }
    let duration = summary.durationMs.map(TranscriptDurations.format)
    VStack(alignment: .leading, spacing: 6) {
      Button {
        if !open { followsTranscript?.wrappedValue = false }
        withAnimation(TranscriptStyle.animation(reduceMotion)) { open.toggle() }
      } label: {
        HStack(spacing: 8) {
          Image(systemName: "square.stack.3d.up")
            .foregroundStyle(.secondary)
            .frame(width: TranscriptStyle.iconWidth)
            .accessibilityHidden(true)
          #if os(watchOS)
            Text(summary.count ?? summary.text).fontWeight(.medium).lineLimit(1)
          #else
            ViewThatFits(in: .horizontal) {
              Text(summary.headline).fixedSize(horizontal: true, vertical: false)
              Text(summary.count ?? summary.headline).lineLimit(1)
            }.fontWeight(.medium)
          #endif
          Spacer(minLength: 4)
          if summary.failed > 0 {
            Text("\(summary.failed) failed")
              .font(.caption.weight(.semibold))
              .foregroundStyle(.red)
              .padding(.horizontal, 6)
              .padding(.vertical, 1)
              .background(Color.red.opacity(0.12), in: Capsule())
          }
          if let duration {
            Text(duration).lineLimit(1).font(.caption.monospacedDigit()).foregroundStyle(.secondary)
              .layoutPriority(-1)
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
      #if os(macOS)
        .help(summary.spoken)
      #endif
      .accessibilityLabel(
        [summary.spoken, summary.failed > 0 ? "\(summary.failed) failed" : nil, duration]
          .compactMap { $0 }.joined(separator: ", ")
      )
      .accessibilityValue(open ? "Expanded" : "Collapsed")
      .accessibilityHint(
        open
          ? "Hides the steps" : "Shows \(TranscriptWire.plural(run.members.count, "step", "steps"))"
      )
      if !pins.isEmpty {
        VStack(alignment: .leading, spacing: 6) {
          ForEach(pins, id: \.call.id) { entry in
            TranscriptCallRow(call: entry.call, owner: entry.owner, context: context, pinned: true)
          }
        }
        .padding(.leading, TranscriptStyle.detailInset)
      }
      if open {
        VStack(alignment: .leading, spacing: 10) {
          #if os(watchOS)
            Text(details(summary, duration: duration)).font(.caption2).foregroundStyle(.secondary)
          #else
            DisclosureGroup("Run details") {
              Text(details(summary, duration: duration)).frame(maxWidth: .infinity, alignment: .leading)
            }
            .font(.subheadline).foregroundStyle(.secondary)
          #endif
          ForEach(run.members.prefix(shown)) { member in
            TranscriptItemView(item: member, context: context)
          }
          if run.members.count > shown {
            let rest = run.members.count - shown
            Button("Show \(min(Self.window, rest)) more of \(rest)") {
              followsTranscript?.wrappedValue = false
              shown += Self.window
            }
              .font(.caption)
              .buttonStyle(.borderless)
          }
        }
        .padding(.leading, TranscriptStyle.detailInset)
        .transition(.opacity)
      }
    }
    .onChange(of: open) { _, isOpen in if !isOpen { shown = Self.window } }
  }

  private func details(_ summary: TranscriptRunSummary, duration: String?) -> String {
    var parts: [String] = []
    if let start = summary.start, let end = summary.end {
      parts.append("\(TranscriptStyle.time(start)) – \(TranscriptStyle.time(end))")
    }
    parts.append(TranscriptWire.plural(run.members.count, "entry", "entries"))
    if let duration { parts.append("\(duration) elapsed") }
    if !summary.parts.isEmpty { parts.append(summary.partsText) }
    return parts.joined(separator: " · ")
  }
}
