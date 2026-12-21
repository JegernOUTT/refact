import SwiftUI

  /// Buttons stay disabled briefly after the request they answer changes, so a click aimed at
  /// the previous request can't land on its replacement (web PythonApprovalBar swap guard).
  private struct ArmedAfterChange<Key: Equatable>: ViewModifier {
    let key: Key
    @Binding var armed: Bool
    func body(content: Content) -> some View {
      content.task(id: key) {
        armed = false
        try? await Task.sleep(for: .milliseconds(500))
        if !Task.isCancelled { armed = true }
      }
    }
  }

  private struct DecisionCard<Content: View>: View {
    let title: String
    let symbol: String
    let tint: Color
    @ViewBuilder let content: Content

    var body: some View {
      VStack(alignment: .leading, spacing: 8) {
        Label(title, systemImage: symbol)
          .font(.callout.weight(.semibold))
          .foregroundStyle(tint)
          .accessibilityAddTraits(.isHeader)
        content
      }
      .frame(maxWidth: .infinity, alignment: .leading)
      .padding(.vertical, 8)
      .dialogControls()
      .accessibilityElement(children: .contain)
    }
  }

  /// Status, error and "Check status" for a decision request.
  private struct PhaseLine: View {
    let phase: ComposerPhase
    let check: () -> Void

    var body: some View {
      switch phase {
      case .idle:
        EmptyView()
      case .working(let text):
        HStack(spacing: 6) {
          ProgressView().controlSize(.mini)
          Text(text)
        }
        .font(.caption)
        .foregroundStyle(.secondary)
        .accessibilityElement(children: .combine)
      case .failed(let text):
        Text(text).font(.caption).foregroundStyle(.red)
      case .uncertain(let text):
        HStack(alignment: .firstTextBaseline) {
          Text(text).font(.caption).foregroundStyle(.orange)
            .fixedSize(horizontal: false, vertical: true)
          Spacer(minLength: 4)
          Button("Check status", action: check).dialogControls()
        }
      }
    }
  }

  private func preview(_ text: String, limit: Int = 200) -> String {
    text.count > limit ? String(text.prefix(limit)) + "…" : text
  }

  // MARK: Tool confirmation (`runtime.pause_reasons` → `tool_decisions`)

  struct ComposerToolCard: View {
    let pauses: [ComposerToolPause]
    let phase: ComposerPhase
    let decide: (Bool) -> Void
    let check: () -> Void
    @State private var armed = false

    private var eligible: Set<String> { ComposerToolPause.eligibleIDs(pauses) }
    private var allConfirmation: Bool { pauses.allSatisfy { eligible.contains($0.toolCallID) } }
    private var cacheGuard: Bool {
      pauses.count == 1 && allConfirmation && pauses.allSatisfy { $0.toolName == "cache_guard" || $0.toolCallID.hasPrefix("cacheguard_") }
    }
    private var ordered: [ComposerToolPause] { pauses.filter(\.denied) + pauses.filter { !$0.denied } }
    private var disabled: Bool { !armed || phase.blocked }

    var body: some View {
      DecisionCard(
        title: cacheGuard
          ? "Prompt cache may be broken" : allConfirmation ? "Model wants to run" : "Model tried to run",
        symbol: "exclamationmark.triangle.fill", tint: .orange
      ) {
        if cacheGuard {
          Text("Force will allow this request once and refresh the cache snapshot.").font(.caption)
          ScrollView(.horizontal) {
            Text(pauses.first?.command ?? "").font(.caption.monospaced()).transcriptSelectable()
          }
          .frame(maxHeight: 120)
        } else {
          ForEach(Array(ordered.enumerated()), id: \.offset) { _, pause in row(pause) }
          Text(allConfirmation ? ComposerState.pauseSummary(pauses) : "Denied or unreadable commands will not run.")
            .font(.caption)
            .foregroundStyle(.secondary)
        }
        PhaseLine(phase: phase, check: check)
        ViewThatFits(in: .horizontal) {
          #if !os(watchOS)
          HStack { buttons }
          #endif
          VStack(alignment: .leading) { buttons }
        }
      }
      .modifier(ArmedAfterChange(key: pauses, armed: $armed))
    }

    private func row(_ pause: ComposerToolPause) -> some View {
      VStack(alignment: .leading, spacing: 3) {
        HStack(spacing: 6) {
          Text(pause.toolName).font(.caption.weight(.semibold).monospaced())
          Text(pause.denied ? "Denied" : eligible.contains(pause.toolCallID) ? "Needs confirmation" : "Blocked")
            .font(.caption2.weight(.medium))
            .padding(.horizontal, 6)
            .padding(.vertical, 1)
            .background((pause.denied ? Color.red : Color.orange).opacity(0.15), in: Capsule())
            .foregroundStyle(pause.denied ? Color.red : Color.orange)
        }
        if !pause.command.isEmpty, pause.command != pause.toolName {
          Text(TranscriptWire.visible(pause.command))
            .font(.caption.monospaced())
            .fixedSize(horizontal: false, vertical: true)
            .transcriptSelectable()
        }
      }
      .accessibilityElement(children: .combine)
    }

    @ViewBuilder private var buttons: some View {
      if !eligible.isEmpty {
        Button(cacheGuard ? "Force and Continue" : allConfirmation ? "Confirm" : "Confirm \(eligible.count) and decline others") {
          decide(true)
        }
        .buttonStyle(.borderedProminent)
        .disabled(disabled)
      }
      Button(allConfirmation ? "Stop" : "Decline all", role: .destructive) { decide(false) }
        .buttonStyle(.bordered)
        .disabled(disabled)
    }
  }

  // MARK: Python approvals (`runtime.python_approvals` → `python_approval_decision`)

  /// Web PythonApprovalBar: the oldest request with its full preview, engine warnings, permits only
  /// for ordinary editing tools, and Deny emphasized for risky or destructive engine changes.
  struct ComposerPythonCard: View {
    let request: ComposerPythonApproval
    let waiting: Int
    let phase: ComposerPhase
    let decide: (PythonDecision) -> Void
    let check: () -> Void
    @State private var armed = false

    private var disabled: Bool { !armed || phase.blocked }
    private var tint: Color { request.engine?.engineClass == .destructive ? .red : .orange }
    var body: some View {
      DecisionCard(title: title, symbol: "exclamationmark.triangle.fill", tint: tint) {
        if let engine = request.engine { enginePreview(engine) } else { toolPreview }
        hints
        PhaseLine(phase: phase, check: check)
        ViewThatFits(in: .horizontal) {
          #if !os(watchOS)
            HStack { allowButtons; Spacer(minLength: 8); refuseButtons }
          #endif
          VStack(alignment: .leading) { allowButtons; refuseButtons }
        }
      }
      .modifier(ArmedAfterChange(key: request, armed: $armed))
      .accessibilityLabel("Script approval for \(preview(request.toolName, limit: 60))")
      .onAppear { announce() }
      .onChange(of: request.requestID) { announce() }
    }

    private var title: String {
      if let engine = request.engine { return "Script wants to \(preview(TranscriptWire.visible(engine.title), limit: 120))" }
      return "Script wants to run \(preview(request.toolName, limit: 60))"
    }

    private func announce() {
      #if !os(watchOS)
        AccessibilityNotification.Announcement(request.announcement).post()
      #endif
    }

    @ViewBuilder private func enginePreview(_ engine: ComposerEngineRequest) -> some View {
      VStack(alignment: .leading, spacing: 4) {
        Text(request.toolName).font(.caption.monospaced()).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
        if let scope = engine.scope { tag("Scope: \(preview(scope, limit: 160))", .secondary) }
      }
      if let warning = engine.shownWarning {
        Label {
          Text("\(engine.engineClass.label). ").bold() + Text(TranscriptWire.visible(warning.prefix(1).uppercased() + warning.dropFirst()))
        } icon: {
          Image(systemName: engine.engineClass == .destructive ? "trash.fill" : "exclamationmark.shield.fill")
        }
        .font(.caption)
        .foregroundStyle(tint)
        .padding(8)
        .background(tint.opacity(0.12), in: RoundedRectangle(cornerRadius: 8, style: .continuous))
        .accessibilityAddTraits(.isStaticText)
      }
      if engine.items.isEmpty {
        Text("No values listed").font(.caption).foregroundStyle(.secondary)
      } else {
        ForEach(Array(engine.items.enumerated()), id: \.offset) { _, item in engineItem(item) }
      }
      if engine.itemsDropped > 0 {
        Text("\(engine.itemsDropped) more \(engine.itemsDropped == 1 ? "entry" : "entries") could not be read and \(engine.itemsDropped == 1 ? "is" : "are") not shown")
          .font(.caption).foregroundStyle(.secondary)
      }
    }

    private func engineItem(_ item: ComposerEngineItem) -> some View {
      VStack(alignment: .leading, spacing: 2) {
        Text(TranscriptWire.visible(item.label)).font(.caption.weight(.semibold))
        valueLine("From", PythonApprovalPreview.engineValue(item.old, old: true))
        valueLine("To", PythonApprovalPreview.engineValue(item.new, old: false))
        if item.truncated { Text("Value shortened").font(.caption2).foregroundStyle(.secondary) }
      }
      .accessibilityElement(children: .combine)
    }

    @ViewBuilder private func valueLine(_ label: String, _ value: PythonApprovalPreview.Value) -> some View {
      switch value {
      case .absent(let text):
        Text("\(label): \(text)").font(.caption).italic().foregroundStyle(.secondary)
      case .inline(let text):
        Text("\(label): ").font(.caption).foregroundStyle(.secondary)
          + Text(TranscriptWire.visible(text)).font(.caption.monospaced())
      case .block(let text):
        VStack(alignment: .leading, spacing: 1) {
          Text("\(label):").font(.caption).foregroundStyle(.secondary)
          Text(TranscriptWire.visible(text)).font(.caption.monospaced()).fixedSize(horizontal: false, vertical: true).transcriptSelectable()
        }
      }
    }

    @ViewBuilder private var toolPreview: some View {
      let rule = request.rule.trimmingCharacters(in: .whitespaces)
      if !rule.isEmpty, rule != "default" { tag("Rule: \(rule)", .orange) }
      if let command = request.shownCommand {
        VStack(alignment: .leading, spacing: 2) {
          Text(request.commandLabel).font(.caption2).foregroundStyle(.secondary)
          Text(TranscriptWire.visible(command)).font(.caption.monospaced()).fixedSize(horizontal: false, vertical: true).transcriptSelectable()
        }
      }
      ForEach(request.argRows) { row in
        VStack(alignment: .leading, spacing: 1) {
          Text(row.key).font(.caption2.weight(.semibold)).foregroundStyle(.secondary)
          Text(TranscriptWire.visible(row.value)).font(.caption.monospaced()).fixedSize(horizontal: false, vertical: true).transcriptSelectable()
        }
        .accessibilityElement(children: .combine)
      }
      if let pair = PythonApprovalPreview.editPair(request.args) {
        VStack(alignment: .leading, spacing: 2) {
          Text(request.diffPath).font(.caption2.monospaced()).foregroundStyle(.secondary).lineLimit(1)
          diffLines(pair.before, sign: "-", color: .red)
          diffLines(pair.after, sign: "+", color: .green)
        }
        .accessibilityElement(children: .contain)
        .accessibilityLabel("Proposed change")
      }
      if let raw = request.rawPreview {
        Text(TranscriptWire.visible(raw)).font(.caption.monospaced()).fixedSize(horizontal: false, vertical: true).transcriptSelectable()
      }
      if request.shownCommand == nil, request.argRows.isEmpty, PythonApprovalPreview.editPair(request.args) == nil,
        request.rawPreview == nil
      {
        Text("No arguments").font(.caption).foregroundStyle(.secondary)
      }
    }

    private func diffLines(_ text: String, sign: String, color: Color) -> some View {
      Text(TranscriptWire.visible(text.split(separator: "\n", omittingEmptySubsequences: false).map { "\(sign) \($0)" }.joined(separator: "\n")))
        .font(.caption.monospaced())
        .fixedSize(horizontal: false, vertical: true)
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(4)
        .background(color.opacity(0.1), in: RoundedRectangle(cornerRadius: 4))
        .transcriptSelectable()
    }

    @ViewBuilder private var hints: some View {
      if request.permits {
        Text(PythonApprovalPreview.runPermitHint).font(.caption2).foregroundStyle(.secondary)
      }
      if request.protectedChange && request.engine == nil {
        Label(PythonApprovalPreview.protectedHint, systemImage: "lock.fill").font(.caption2).foregroundStyle(.secondary)
      }
      if waiting > 0 {
        Text("+\(waiting) more waiting").font(.caption2).foregroundStyle(.secondary)
      }
    }

    @ViewBuilder private var allowButtons: some View {
      if request.allows(.allowOnce) {
        let allow = Button(request.allowTitle) { decide(.allowOnce) }.disabled(disabled)
        if request.careful { allow.buttonStyle(.bordered) } else { allow.buttonStyle(.borderedProminent) }
      } else {
        Text("Incomplete preview. Approval is unavailable.").font(.caption).foregroundStyle(.secondary)
      }
      if request.allows(.allowForRun) {
        Button("Allow for this run") { decide(.allowForRun) }.buttonStyle(.bordered).disabled(disabled)
      }
      if request.allows(.allowForChat) {
        Button("Allow for this chat") { decide(.allowForChat) }.buttonStyle(.bordered).disabled(disabled)
      }
    }

    @ViewBuilder private var refuseButtons: some View {
      let deny = Button("Deny") { decide(.deny) }.disabled(disabled)
      if request.careful {
        deny.buttonStyle(.borderedProminent).tint(tint)
      } else {
        deny.buttonStyle(.bordered)
      }
      Button("Stop Script", systemImage: "xmark.octagon", role: .destructive) { decide(.stop) }
        .buttonStyle(.bordered)
        .disabled(disabled)
    }

    private func tag(_ text: String, _ color: Color) -> some View {
      Text(text)
        .font(.caption2.weight(.medium))
        .fixedSize(horizontal: false, vertical: true)
        .padding(.horizontal, 6)
        .padding(.vertical, 1)
        .background(color.opacity(0.15), in: Capsule())
        .foregroundStyle(color)
    }
  }

  // MARK: Approval preferences (`auto_approve_editing_tools`, `auto_approve_dangerous_commands`)

  #if !os(watchOS)
    struct ComposerPermissionRows: View {
      let permissions: ComposerPermissions
      let phase: ComposerPhase
      let change: (ComposerPermissions.Change) -> Void

      var body: some View {
        Group {
          Toggle("Auto-approve edits", isOn: binding(\.editing, ComposerPermissions.Change.editing))
          Toggle("Auto-approve dangerous commands", isOn: binding(\.dangerous, ComposerPermissions.Change.dangerous))
            .tint(.red)
          if permissions.availability == .draft {
            Text(ComposerPermissions.draftHint).font(.footnote).foregroundStyle(.secondary)
          }
        }
        .disabled(permissions.availability != .available || phase.blocked)
      }

      private func binding(
        _ key: KeyPath<ComposerPermissions, Bool>, _ make: @escaping (Bool) -> ComposerPermissions.Change
      ) -> Binding<Bool> {
        Binding(get: { permissions[keyPath: key] }, set: { change(make($0)) })
      }
    }

  #endif

  // MARK: Questions (`pending_questions` → `answer_questions`)

  struct ComposerQuestionCard: View {
    let set: ComposerQuestionSet
    let phase: ComposerPhase
    let submit: ([String: ComposerAnswer]) -> Void
    let check: () -> Void
    @State private var chosen: [String: ComposerAnswer] = [:]
    @State private var armed = false

    private var complete: Bool { ComposerState.answers(for: set, chosen) != nil }

    var body: some View {
      DecisionCard(
        title: set.questions.count > 1 ? "The agent has questions" : "The agent has a question",
        symbol: "questionmark.bubble.fill", tint: .accentColor
      ) {
        ForEach(set.questions) { question in
          VStack(alignment: .leading, spacing: 4) {
            Text(question.text).font(.callout).fixedSize(horizontal: false, vertical: true)
            control(question)
          }
        }
        PhaseLine(phase: phase, check: check)
        Button("Send Answers") { submit(chosen) }
          .buttonStyle(.borderedProminent)
          .disabled(!armed || phase.blocked || !complete)
      }
      .modifier(ArmedAfterChange(key: set, armed: $armed))
    }

    @ViewBuilder private func control(_ question: ComposerQuestion) -> some View {
      switch question.kind {
      case .yesNo:
        HStack {
          choice("Yes", selected: chosen[question.id] == .yesNo(true)) { chosen[question.id] = .yesNo(true) }
          choice("No", selected: chosen[question.id] == .yesNo(false)) { chosen[question.id] = .yesNo(false) }
        }
      case .single:
        #if os(watchOS)
          ForEach(question.options, id: \.self) { option in
            choice(option, selected: chosen[question.id] == .choice(option)) {
              chosen[question.id] = .choice(option)
            }
          }
        #else
          Picker(question.text, selection: singleBinding(question)) {
            Text("Choose…").tag(String?.none)
            ForEach(question.options, id: \.self) { Text($0).tag(String?.some($0)) }
          }
          .labelsHidden()
        #endif
      case .multi:
        VStack(alignment: .leading, spacing: 2) {
          ForEach(question.options, id: \.self) { option in
            #if os(watchOS)
              let selected = multiBinding(question, option)
              choice(option, selected: selected.wrappedValue) { selected.wrappedValue.toggle() }
            #else
              Toggle(option, isOn: multiBinding(question, option))
            #endif
          }
        }
      case .text:
        TextField(
          "Answer", text: textBinding(question), axis: .vertical
        )
        .lineLimit(1...4)
        #if !os(watchOS)
          .textFieldStyle(.roundedBorder)
        #endif
      }
    }

    private func choice(_ title: String, selected: Bool, action: @escaping () -> Void) -> some View {
      Button(action: action) {
        Label(title, systemImage: selected ? "checkmark.circle.fill" : "circle")
      }
      .buttonStyle(.bordered)
      .tint(selected ? .accentColor : .secondary)
      .accessibilityAddTraits(selected ? .isSelected : [])
    }

    private func singleBinding(_ question: ComposerQuestion) -> Binding<String?> {
      Binding(
        get: { if case .choice(let value)? = chosen[question.id] { return value } else { return nil } },
        set: { chosen[question.id] = $0.map(ComposerAnswer.choice) })
    }

    private func multiBinding(_ question: ComposerQuestion, _ option: String) -> Binding<Bool> {
      Binding(
        get: {
          if case .choices(let values)? = chosen[question.id] { return values.contains(option) }
          return false
        },
        set: { on in
          var values: [String] = []
          if case .choices(let current)? = chosen[question.id] { values = current }
          values.removeAll { $0 == option }
          if on { values.append(option) }
          chosen[question.id] = .choices(values)
        })
    }

    private func textBinding(_ question: ComposerQuestion) -> Binding<String> {
      Binding(
        get: { if case .text(let value)? = chosen[question.id] { return value } else { return "" } },
        set: { chosen[question.id] = .text($0) })
    }
  }

  struct ComposerHandoffCard: View {
    let title: String
    let detail: String
    let url: URL?

    var body: some View {
      DecisionCard(title: title, symbol: "questionmark.bubble.fill", tint: .accentColor) {
        Text(detail).font(.caption).foregroundStyle(.secondary)
        #if !os(watchOS)
        if let url {
          Link(destination: url) { Label("Open in Browser", systemImage: "safari") }
            .buttonStyle(.borderedProminent)
        }
        #endif
      }
    }
  }
