import Foundation

/// A tool call the engine paused on (`runtime.pause_reasons`, engine `PauseReason`).
struct ComposerToolPause: Identifiable, Equatable, Sendable {
  let toolCallID: String
  let kind: String
  let toolName: String
  let command: String
  let rule: String
  var id: String { "\(kind):\(toolCallID)" }
  var denied: Bool { kind == "denial" }
  var confirmable: Bool {
    kind == "confirmation" && !command.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
  }

  static func eligibleIDs(_ pauses: [Self]) -> Set<String> {
    let blocked = Set(pauses.filter { !$0.confirmable }.map(\.toolCallID))
    return Set(pauses.map(\.toolCallID)).subtracting(blocked)
  }
}

/// A Python nested-call approval (`runtime.python_approvals`, web `isPythonApprovalRequest`).
struct PythonArgRow: Identifiable, Equatable, Sendable {
  let key: String
  let value: String
  var id: String { key }
}

/// Engine-like requests (an `engine` part or an `engine.*` tool) always carry an engine request;
/// an unreadable one reads as a risky change without items.
struct ComposerPythonApproval: Identifiable, Equatable, Sendable {
  let requestID: String
  let toolCallID: String
  var runID = ""
  var callID = ""
  let toolName: String
  let preview: String
  let command: String?
  let rule: String
  let editing: Bool
  var needsPerson = false
  var createdAtMs: Double = 0
  var engine: ComposerEngineRequest? = nil
  var id: String { requestID }

  var protectedChange: Bool { needsPerson }
  var careful: Bool { engine?.careful == true || !readable }
  private var readable: Bool {
    guard !toolName.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return false }
    if let engine { return engine.complete && toolName == PythonApprovalPreview.enginePrefix + engine.function }
    guard !PythonApprovalPreview.isEngineTool(toolName), let args else { return false }
    return !PythonApprovalPreview.containsCut(.object(args)) && command.map(PythonApprovalPreview.isCut) != true
  }

  /// Run and chat permits only for ordinary editing tools: never engine tools or protected changes.
  var permits: Bool {
    readable && editing && !needsPerson && engine == nil
  }

  var decisions: [PythonDecision] {
    guard readable else { return [.deny, .stop] }
    return permits ? PythonDecision.allCases : [.allowOnce, .deny, .stop]
  }

  func allows(_ decision: PythonDecision) -> Bool { decisions.contains(decision) }

  var args: [String: JSON]? { PythonApprovalPreview.args(preview) }
  var shownCommand: String? { PythonApprovalPreview.command(command, tool: toolName, args: args) }

  var commandLabel: String {
    toolName == "skill_enable" || toolName == "skill_install" ? "Staged skill review" : "Command"
  }

  var allowTitle: String {
    let shown = shownCommand ?? ""
    if toolName == "skill_enable", shown.hasPrefix("Enable for this chat only") { return "Enable for this chat" }
    if toolName == "skill_enable", shown.hasPrefix("Read skill pack from") { return "Read skill source" }
    if toolName == "skill_install", shown.hasPrefix("Install these exact files") { return "Install reviewed skill" }
    return "Allow once"
  }

  /// Argument rows without the shown command and the before/after pair shown as a diff.
  var argRows: [PythonArgRow] {
    guard let args else { return [] }
    let command = shownCommand
    let pair = PythonApprovalPreview.editPair(args)
    let preferred = ["path", "file_path", "command"]
    let keys = args.keys.sorted { lhs, rhs in
      let l = preferred.firstIndex(of: lhs) ?? preferred.count
      let r = preferred.firstIndex(of: rhs) ?? preferred.count
      return l == r ? lhs < rhs : l < r
    }
    return keys.compactMap { key in
      guard let value = args[key] else { return nil }
      if let command, key == "command", value.string == command { return nil }
      if let pair, key == pair.beforeKey || key == pair.afterKey { return nil }
      return PythonArgRow(key: key, value: PythonApprovalPreview.text(value))
    }
  }

  var diffPath: String {
    args?["path"]?.string ?? args?["file_path"]?.string ?? toolName
  }

  var rawPreview: String? {
    args == nil && shownCommand == nil && !preview.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
      ? preview : nil
  }

  var announcement: String {
    guard let engine else { return "Approval needed: \(toolName)" }
    var parts = ["Approval needed: script wants to \(engine.title) (\(toolName))"]
    if let warning = engine.shownWarning { parts.append("\(engine.engineClass.label): \(warning)") }
    return parts.joined(separator: ". ")
  }
}

struct ComposerQuestion: Identifiable, Equatable, Sendable {
  enum Kind: String, Sendable { case yesNo = "yes_no", single = "single_select", multi = "multi_select", text = "free_text" }
  let id: String
  let kind: Kind
  let text: String
  let options: [String]
}

/// A native pending question set (snapshot `pending_questions`, protocol v1 only).
struct ComposerQuestionSet: Identifiable, Equatable, Sendable {
  let toolCallID: String
  let askedAtMs: Double
  let questions: [ComposerQuestion]
  var id: String { "\(toolCallID)@\(askedAtMs)" }
}

enum ComposerAnswer: Equatable, Sendable {
  case yesNo(Bool)
  case choice(String)
  case choices([String])
  case text(String)
}

struct ComposerContextUsage: Equatable, Sendable {
  enum Pressure: Sendable { case normal, warning, full }
  let tokens: Int
  let limit: Int
  let suppressed: Bool
  var fraction: Double { limit > 0 ? min(1, Double(tokens) / Double(limit)) : 0 }
  /// Web `selectContextPressureById`: 85% warns, 97% is full; server tools suppress warnings.
  var pressure: Pressure {
    let percent = suppressed || limit <= 0 ? 0 : Double(tokens) / Double(limit) * 100
    return percent >= 97 ? .full : percent >= 85 ? .warning : .normal
  }
}

struct ComposerGoalSummary: Equatable, Sendable {
  let title: String
  let status: String
  let active: Bool
  let done: Int
  let total: Int
}

/// Streamed response text does not change the context window. Runtime usage is cumulative;
/// it invalidates the projection but is never displayed as the latest input.
struct ComposerContextKey: Equatable {
  let count: Int
  let history: JSON
  let total: JSON
  let latestRole: JSON
  let latestID: JSON
  let latestUsage: JSON
  let streaming: Bool
  let suppressed: Bool
  let window: Int?
  let cap: Int?

  var limit: Int? { Self.limit(window: window, cap: cap) }

  static func limit(window: Int?, cap: Int?) -> Int? {
    guard let window, window > 0 else { return nil }
    guard let cap, cap > 0 else { return window }
    return min(cap, window)
  }

  init(messages: [JSON], runtime: JSON, settings: ComposerSettings, caps: ComposerCaps?, lastAssistant: JSON? = nil) {
    let last = messages.last ?? .null
    let assistant = lastAssistant ?? messages.last { $0["role"].string == "assistant" } ?? .null
    count = messages.count
    history = runtime["history"]
    total = runtime["usage"]
    latestRole = last["role"]
    latestID = last["_id"]
    latestUsage = assistant["usage"]
    streaming = runtime["streaming"].bool == true
    suppressed = ComposerState.serverTools(assistant)
    window = caps?.models[settings.model]?.contextWindow
    cap = settings.contextCap
  }
}

enum ComposerState {
  static func pauses(_ runtime: JSON, messages: [JSON]) -> [ComposerToolPause] {
    let reasons = runtime["pause_reasons"].array
    guard !reasons.isEmpty else { return [] }
    var missing = Set(reasons.compactMap { reason in
      (reason["tool_name"].string ?? "").isEmpty ? reason["tool_call_id"].string : nil
    })
    var names = [String: String]()
    for message in messages.reversed() {
      if missing.isEmpty { break }
      guard message["role"].string == "assistant" else { continue }
      for call in message["tool_calls"].array.reversed() {
        if let id = call["id"].string, let name = call["function"]["name"].string,
          missing.remove(id) != nil
        {
          names[id] = name
        }
      }
    }
    return reasons.compactMap { reason in
      guard let id = reason["tool_call_id"].string, !id.isEmpty else { return nil }
      let command = reason["command"].string ?? ""
      var name = reason["tool_name"].string ?? ""
      if name.isEmpty { name = names[id] ?? "" }
      if name.isEmpty, let first = command.split(whereSeparator: \.isWhitespace).first,
        first.allSatisfy({ $0 == "_" || ("a"..."z").contains($0) })
      {
        name = String(first)
      }
      return ComposerToolPause(
        toolCallID: id, kind: reason["type"].string ?? "unknown",
        toolName: name.isEmpty ? "unknown" : name, command: command,
        rule: reason["rule"].string ?? "")
    }
  }

  /// Web `getConfirmationMessage`.
  static func pauseSummary(_ pauses: [ComposerToolPause]) -> String {
    let rules = Array(Set(pauses.map(\.rule).filter { !$0.trimmingCharacters(in: .whitespaces).isEmpty }))
      .sorted()
    let clause =
      rules.isEmpty
      ? "" : " due to \(rules.map { "`\($0)`" }.joined(separator: ", ")) \(rules.count > 1 ? "rules" : "rule")"
    let denied = pauses.filter(\.denied).map(\.toolName)
    let confirm = pauses.filter { $0.kind == "confirmation" }.map(\.toolName)
    if confirm.count == pauses.count {
      return "\(pauses.count > 1 ? "Commands need" : "Command needs") confirmation\(clause)."
    }
    if denied.count == pauses.count {
      return "\(pauses.count > 1 ? "Commands were" : "Command was") denied\(clause)."
    }
    return
      "\(denied.count > 1 ? "Commands were" : "Command was") denied: \(denied.joined(separator: ", ")). "
      + "\(confirm.count > 1 ? "Following commands need" : "Following command needs") confirmation: "
      + "\(confirm.joined(separator: ", "))."
  }

  static func pythonApprovals(_ runtime: JSON) -> [ComposerPythonApproval] {
    runtime["python_approvals"].array.compactMap(pythonApproval)
  }

  /// Pending requests the app cannot read: never decided natively, handed to the browser.
  static func unreadablePythonApprovals(_ runtime: JSON) -> Int {
    runtime["python_approvals"].array.filter { pythonApproval($0) == nil }.count
  }

  /// Web `normalizePythonApprovalRequest` + `isPythonApprovalRequest`.
  static func pythonApproval(_ request: JSON) -> ComposerPythonApproval? {
    guard case .object(let fields) = request else { return nil }
    let keys = ["request_id", "tool_call_id", "run_id", "call_id", "tool_name", "args_preview", "rule"]
    guard keys.allSatisfy({ fields[$0]?.string != nil }),
      let requestID = fields["request_id"]?.string, !requestID.isEmpty,
      fields["command"] == JSON.null || fields["command"]?.string != nil,
      let editing = fields["editing_tool"]?.bool,
      fields["needs_person"] == nil || fields["needs_person"]?.bool != nil,
      let created = fields["created_at_ms"]?.double, created.isFinite
    else { return nil }
    let tool = fields["tool_name"]?.string ?? ""
    let engine: ComposerEngineRequest?
    if let part = fields["engine"] {
      engine = ComposerEngineRequest(part) ?? ComposerEngineRequest(fallbackFor: tool)
    } else if tool.hasPrefix(PythonApprovalPreview.enginePrefix) {
      engine = ComposerEngineRequest(fallbackFor: tool)
    } else {
      engine = nil
    }
    return ComposerPythonApproval(
      requestID: requestID, toolCallID: fields["tool_call_id"]?.string ?? "",
      runID: fields["run_id"]?.string ?? "", callID: fields["call_id"]?.string ?? "",
      toolName: tool, preview: fields["args_preview"]?.string ?? "",
      command: fields["command"]?.string, rule: fields["rule"]?.string ?? "", editing: editing,
      needsPerson: fields["needs_person"]?.bool == true, createdAtMs: created, engine: engine)
  }

  static func questionSets(_ sets: [JSON]) -> [ComposerQuestionSet] {
    sets.compactMap { set in
      guard set["status"].string == "pending", let tool = set["tool_call_id"].string, !tool.isEmpty,
        let asked = set["asked_at_ms"].double,
        set["response_protocol_version"] == .null || set["response_protocol_version"].int == 1
      else { return nil }
      var questions = [ComposerQuestion]()
      var ids = Set<String>()
      for question in set["questions"].array {
        guard let id = question["id"].string, question["id"].txNonBlank != nil, ids.insert(id).inserted,
          let text = question["text"].string,
          let kind = question["type"].string.flatMap(ComposerQuestion.Kind.init(rawValue:))
        else { return nil }
        let options = question["options"].array.compactMap(\.string)
        if (kind == .single || kind == .multi) && options.isEmpty { return nil }
        questions.append(ComposerQuestion(id: id, kind: kind, text: text, options: options))
      }
      return questions.isEmpty ? nil : ComposerQuestionSet(toolCallID: tool, askedAtMs: asked, questions: questions)
    }
  }

  static func unsupportedQuestions(_ sets: [JSON]) -> Int {
    sets.filter { $0["status"].string == "pending" && QuestionResponseSet($0) == nil }.count
      - questionSets(sets).count
  }

  /// Every yes/no and single choice needs an explicit answer: no default stands in for consent.
  static func answers(for set: ComposerQuestionSet, _ chosen: [String: ComposerAnswer]) -> [JSON]? {
    var result = [JSON]()
    for question in set.questions {
      let value: JSON
      switch (question.kind, chosen[question.id]) {
      case (.yesNo, .yesNo(let yes)?): value = .bool(yes)
      case (.single, .choice(let option)?) where question.options.contains(option): value = .string(option)
      case (.multi, .choices(let options)?):
        value = .array(question.options.filter(options.contains).map(JSON.string))
      case (.multi, nil): value = .array([])
      case (.text, .text(let text)?): value = .string(text)
      case (.text, nil): value = .string("")
      default: return nil
      }
      result.append(.object(["id": .string(question.id), "answer": value]))
    }
    return result
  }

  static func context(messages: [JSON], thread: JSON, caps: ComposerCaps?) -> ComposerContextUsage? {
    guard let caps else { return nil }
    let settings = ComposerSettings(thread: thread, caps: caps, started: false)
    guard let limit = ComposerContextKey.limit(
      window: caps.models[settings.model]?.contextWindow, cap: settings.contextCap
    ) else { return nil }
    var tokens = 0
    for message in messages.reversed() where message["role"].string == "assistant" {
      let usage = message["usage"]
      let counts = [
        usage["prompt_tokens"].int ?? 0,
        usage["cache_creation_input_tokens"].int ?? usage["cache_creation_tokens"].int ?? 0,
        usage["cache_read_input_tokens"].int ?? usage["cache_read_tokens"].int ?? 0,
      ]
      guard counts.allSatisfy({ $0 >= 0 && $0 <= Int.max / 3 }) else { continue }
      let total = counts.reduce(0, +)
      if total > 0 {
        tokens = total
        break
      }
    }
    guard tokens > 0 else { return nil }
    let last = messages.last { $0["role"].string == "assistant" } ?? .null
    return ComposerContextUsage(tokens: tokens, limit: limit, suppressed: serverTools(last))
  }

  static func serverTools(_ message: JSON) -> Bool {
    !message["server_executed_tools"].array.isEmpty
      || message["tool_calls"].array.contains { $0["id"].string?.hasPrefix("srvtoolu_") == true }
  }

  static func goal(_ goal: JSON) -> ComposerGoalSummary? {
    guard let content = goal["content"].string, let status = goal["status"].string else { return nil }
    let title = content.split(whereSeparator: \.isNewline).first.map {
      $0.trimmingCharacters(in: .whitespaces)
    } ?? ""
    guard !title.isEmpty else { return nil }
    let tasks = goal["tasks"].array
    return ComposerGoalSummary(
      title: title, status: status, active: goal["active"].bool ?? false,
      done: tasks.filter { $0["status"].string == "completed" }.count, total: tasks.count)
  }

  static func goalStatus(_ status: String) -> String {
    switch status {
    case "budget_exhausted": return "Budget exhausted"
    case "no_progress": return "No progress"
    default: return status.prefix(1).uppercased() + status.dropFirst()
    }
  }

  /// Engine `SessionState` (snake_case) as a short activity label; nil when idle.
  static func activity(_ runtime: JSON) -> String? {
    if runtime["is_compressing"].bool == true { return "Compressing context…" }
    switch runtime["state"].string {
    case "generating": return "Generating…"
    case "executing_tools": return "Running tools…"
    case "paused": return "Waiting for approval"
    case "waiting_ide": return "Waiting for the IDE…"
    case "waiting_user_input": return "Waiting for your answer"
    case "interrupted": return "Interrupted"
    default: return nil
    }
  }

  static func queued(_ runtime: JSON) -> Int {
    let items = runtime["queued_items"].array.count
    return items > 0 ? items : max(0, runtime["queue_size"].int ?? 0)
  }

  static func started(_ messages: [JSON]) -> Bool {
    messages.reversed().contains { $0["role"].string == "user" || $0["role"].string == "assistant" }
  }
}
