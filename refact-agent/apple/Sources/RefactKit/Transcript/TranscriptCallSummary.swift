import Foundation

// One-line native summaries for single tool calls: an SF Symbol, a verb, a target and a
// short meta, built only from recorded arguments and results. Compact history rows carry
// `arguments: "{}"`, so their summary falls back to the tool name instead of inventing a
// target.

enum TranscriptCallStatus: String, Equatable {
  /// Result recorded without a failure.
  case done
  case failed
  case running
  /// A tool confirmation or Python approval is pending.
  case approval
  /// Stopped or cancelled before it finished.
  case stopped
  /// No result is recorded yet.
  case pending

  var label: String {
    switch self {
    case .done: return "Done"
    case .failed: return "Failed"
    case .running: return "Running"
    case .approval: return "Needs approval"
    case .stopped: return "Stopped"
    case .pending: return "No result yet"
    }
  }
}

struct TranscriptCallSummary: Equatable {
  var symbol: String
  var verb: String
  var target: String?
  var meta: String?
  var mono = false
  var status: TranscriptCallStatus
  var durationMs: Int?
  /// Epoch milliseconds a live call started, for an elapsed clock.
  var liveSince: Double?

  /// VoiceOver sentence: "Ran npm test, Failed, exit 1, 1.2s".
  var spoken: String {
    var parts = [[verb, target].compactMap { $0 }.joined(separator: " ")]
    if status != .done { parts.append(status.label) }
    if let meta, !meta.isEmpty { parts.append(meta) }
    if let durationMs { parts.append(TranscriptDurations.format(durationMs)) }
    return parts.joined(separator: ", ")
  }
}

extension TranscriptRunSummary {
  var headline: String {
    // Nested names say more than “Ran a script” or “Used other tools”.
    if parts.allSatisfy({ $0.category == .script || $0.category == .other }),
      let tools, !tools.isEmpty { return tools }
    return parts.isEmpty ? text : partsText
  }

  var spoken: String {
    guard count != nil, !parts.isEmpty else { return text }
    return "\(text), \(partsText)"
  }
}

enum TranscriptScript {
  static let notATitle = [
    "#", "import ", "from ", "def ", "async def ", "class ", "@", "\"\"\"", "\u{27}\u{27}\u{27}",
  ]

  /// Web `codeTitleLine`: a leading comment with text, else the first top-level statement
  /// that is not an import, definition, decorator or docstring, else the first non-comment.
  static func codeTitleLine(_ code: String) -> String? {
    let all = code.split(separator: "\n", omittingEmptySubsequences: false).lazy
      .map { $0.hasSuffix("\r") ? $0.dropLast() : $0 }
      .filter { !$0.trimmingCharacters(in: .whitespaces).isEmpty }
      .prefix(400)
    let lines = Array(all)
    if let first = lines.first?.trimmingCharacters(in: .whitespaces), first.hasPrefix("#"),
      !first.hasPrefix("#!"),
      !first.drop(while: { $0 == "#" }).trimmingCharacters(in: .whitespaces).isEmpty
    {
      return first
    }
    if let statement = lines.first(where: { line in
      guard let head = line.first, !head.isWhitespace else { return false }
      return !notATitle.contains { line.hasPrefix($0) }
    }) {
      return statement.trimmingCharacters(in: .whitespaces)
    }
    return lines.first { !$0.trimmingCharacters(in: .whitespaces).hasPrefix("#") }?
      .trimmingCharacters(in: .whitespaces)
  }

  static func previewTitle(_ preview: String?) -> (text: String, mono: Bool)? {
    guard let line = preview?.trimmingCharacters(in: .whitespacesAndNewlines), !line.isEmpty else {
      return nil
    }
    if line.hasPrefix("#") && !line.hasPrefix("#!") {
      let text = line.drop(while: { $0 == "#" }).trimmingCharacters(in: .whitespaces)
      return text.isEmpty ? nil : (text, false)
    }
    return (line, true)
  }

  /// Web `scriptTitle`: description argument, stored description, code title line, the
  /// engine's code preview, else "Run script".
  static func title(args: JSON, extra: JSON) -> (text: String, mono: Bool) {
    for candidate in [args["description"].string, extra["description"].string] {
      let text = TranscriptWire.clip(candidate ?? "", 200)
      if !text.isEmpty { return (text, false) }
    }
    if let code = args["code"].string, let line = codeTitleLine(code),
      let title = previewTitle(TranscriptWire.clip(line, 120))
    {
      return title
    }
    return previewTitle(extra["code_preview"].string) ?? ("Run script", false)
  }

  /// Tool and model call counts (web `callCounts`): the engine total minus model calls.
  static func counts(_ python: JSON) -> (tools: Int, models: Int) {
    let calls = python["calls"].array
    let total = python["calls_total"].int ?? calls.count
    let seen = calls.filter { $0["tool"].string == "llm" }.count
    let models = max(python["llm"]["calls"].int ?? seen, seen)
    return (max(0, total - models), models)
  }

  static func statusLabel(_ status: String) -> String {
    switch status {
    case "running": return "Running"
    case "background": return "Background"
    case "completed", "finished": return "Completed"
    case "failed": return "Failed"
    case "cancelled", "interrupted": return "Stopped"
    case "timed_out": return "Timed out"
    case "limit_exceeded": return "Limit exceeded"
    default: return "Unknown status"
    }
  }
}

enum TranscriptCallSummaries {
  static func waitDuration(_ args: JSON) -> String? {
    let duration =
      args["target"]["duration_ms"].double ?? args["duration_ms"].double
      ?? (args["seconds"].double ?? args["duration_s"].double).map { $0 * 1000 }
    guard let duration, duration >= 0, let ms = Int(exactly: duration.rounded(.towardZero)) else {
      return nil
    }
    return TranscriptDurations.format(ms)
  }

  static let primaryKeys = [
    "url", "query", "label", "path", "file_path", "filename", "name", "title", "repo",
  ]

  /// Web `primaryArgument`; object keys are unordered here, so the fallback scans sorted keys.
  static func primaryArgument(_ args: JSON) -> String? {
    for key in primaryKeys {
      if let value = args[key].txNonBlank { return TranscriptWire.clip(value, 80) }
    }
    for key in args.object.keys.sorted() {
      if let value = args[key].string, !value.trimmingCharacters(in: .whitespaces).isEmpty,
        !value.contains("\n"), value.count <= 120
      {
        return TranscriptWire.clip(value, 80)
      }
    }
    return nil
  }

  static func filesTarget(_ paths: [String]) -> String? {
    guard let first = paths.first else { return nil }
    let name = TranscriptWire.basename(first)
    return paths.count > 1 ? "\(name) +\(paths.count - 1)" : name
  }

  static func duration(_ call: TranscriptCall, _ state: TranscriptCallState) -> Int? {
    func span(_ from: Double?, _ to: Double?) -> Int? {
      guard let from = TranscriptDurations.valid(from), let to = TranscriptDurations.valid(to),
        from <= to
      else { return nil }
      return Int(exactly: to - from)
    }
    if state.python != .null,
      let value = span(state.python["started_at_ms"].double, state.python["finished_at_ms"].double)
    {
      return value
    }
    return span(state.execStart, state.execEnd) ?? span(call.startedAt, call.completedAt)
  }

  static func status(_ call: TranscriptCall, _ state: TranscriptCallState, result: JSON?)
    -> TranscriptCallStatus
  {
    if call.needsApproval { return .approval }
    if state.busy { return .running }
    if state.failed { return .failed }
    if state.python != .null,
      ["cancelled", "interrupted"].contains(state.python["status"].string ?? "")
    {
      return .stopped
    }
    if result == nil && !call.server { return .pending }
    return .done
  }

  static func of(_ call: TranscriptCall, owner: TranscriptItem, state: TranscriptCallState)
    -> TranscriptCallSummary
  {
    let result = call.callID.flatMap { owner.results[$0] }
    let diffs = call.callID.flatMap { owner.diffsByCall[$0] } ?? []
    let files = call.callID.flatMap { owner.filesByCall[$0] } ?? []
    var summary = describe(call, diffs: diffs, files: files, result: result, state: state)
    summary.status = status(call, state, result: result)
    summary.durationMs = duration(call, state)
    if summary.status == .running {
      summary.liveSince =
        TranscriptDurations.valid(call.livePython["started_at_ms"].double)
        ?? TranscriptDurations.valid(state.execStart) ?? TranscriptDurations.valid(call.startedAt)
      summary.durationMs = nil
    }
    return summary
  }

  static func describe(
    _ call: TranscriptCall, diffs: [JSON], files: [JSON], result: JSON?,
    state: TranscriptCallState
  ) -> TranscriptCallSummary {
    let args = call.args
    let tool = call.tool
    func make(
      _ symbol: String, _ verb: String, _ target: String? = nil, meta: String? = nil,
      mono: Bool = false
    ) -> TranscriptCallSummary {
      TranscriptCallSummary(
        symbol: symbol, verb: verb, target: target.flatMap { $0.isEmpty ? nil : $0 }, meta: meta,
        mono: mono, status: .done)
    }
    func diffMeta() -> String? {
      guard !diffs.isEmpty else { return nil }
      let stats = TranscriptDiffStats.of(diffs)
      return stats.limited
        ? "Large diff · line counts omitted" : "+\(stats.added) −\(stats.removed)"
    }
    func clipped(_ value: JSON, _ max: Int) -> String? {
      value.string.map { TranscriptWire.clip($0, max) }
    }
    if TranscriptSets.edit.contains(tool) || tool == "mv" {
      let target = filesTarget(TranscriptRunSummaries.editedPaths(call, diffs))
      switch tool {
      case "create_textdoc": return make("doc.badge.plus", "Created", target, meta: diffMeta())
      case "rm": return make("trash", "Deleted", target)
      case "undo_textdoc": return make("arrow.uturn.backward", "Reverted", target, meta: diffMeta())
      case "mv":
        let from = args["source"].string.map(TranscriptWire.basename)
        let to = args["destination"].string.map(TranscriptWire.basename)
        return make(
          "arrow.right.doc.on.clipboard", "Moved",
          [from, to].compactMap { $0 }.joined(separator: " → "))
      default: return make("pencil", "Edited", target, meta: diffMeta())
      }
    }
    if TranscriptToolRules.exec.contains(tool) {
      let command = args["command"].string ?? args["cmd"].string
      let process = args["process_id"].txNonBlank ?? result?.txWire("exec")["process_id"].txNonBlank
      let exec = TranscriptCallStates.execState(tool, call, result, nil)
      var meta: [String] = []
      if let code = exec.exitCode, code != 0, !exec.busy { meta.append("exit \(code)") }
      if exec.status == "running_in_background" { meta.append("in background") }
      if exec.status == "timed_out" { meta.append("timed out") }
      if exec.status == "killed" { meta.append("killed") }
      let joined = meta.isEmpty ? nil : meta.joined(separator: " · ")
      switch tool {
      case "process_read":
        return make("text.alignleft", "Read output", process, meta: joined, mono: true)
      case "process_list": return make("list.bullet.rectangle", "Listed processes")
      case "process_wait": return make("hourglass", "Waited for", process, meta: joined, mono: true)
      case "process_kill": return make("stop.circle", "Stopped", process, mono: true)
      case "process_write_stdin": return make("keyboard", "Sent input", process, mono: true)
      case "shell_service":
        let action = args["action"].txNonBlank ?? "service"
        let name = args["name"].txNonBlank ?? args["service_name"].txNonBlank
        let target = name ?? command.map { TranscriptWire.firstLine($0, 80) }
        return make(
          "server.rack", TranscriptToolNames.humanize(action), target, meta: joined,
          mono: name == nil)
      default:
        return make(
          "terminal", "Ran", command.map { TranscriptWire.firstLine($0, 160) }, meta: joined,
          mono: true)
      }
    }
    switch tool {
    case "python":
      let python = state.python
      let title = TranscriptScript.title(args: args, extra: python)
      let live = call.livePython["calls"].array
      let counts =
        python != .null
        ? TranscriptScript.counts(python)
        : (
          live.filter { $0["tool"].string != "llm" }.count,
          live.filter { $0["tool"].string == "llm" }.count
        )
      var meta: [String] = []
      if counts.tools > 0 { meta.append(TranscriptWire.plural(counts.tools, "call", "calls")) }
      if counts.models > 0 {
        meta.append(TranscriptWire.plural(counts.models, "model call", "model calls"))
      }
      if let status = python["status"].string, !["completed", "finished"].contains(status) {
        meta.append(TranscriptScript.statusLabel(status).lowercased())
      }
      return make(
        "curlybraces", "Script", title.text,
        meta: meta.isEmpty ? nil : meta.joined(separator: " · "), mono: title.mono)
    case "cat":
      let paths = TranscriptDiffStats.readPaths(args)
      return make(
        "doc.text", "Read",
        filesTarget(paths.isEmpty ? files.compactMap { $0["file_name"].string } : paths))
    case "tree":
      return make(
        "folder", "Listed", args["path"].txNonBlank.map(TranscriptWire.basename) ?? "project")
    case "search_pattern":
      return make(
        "magnifyingglass", "Searched", args["pattern"].txNonBlank ?? args["query"].txNonBlank,
        meta: args["scope"].txNonBlank, mono: true)
    case "glob":
      return make(
        "magnifyingglass", "Found files", args["pattern"].txNonBlank ?? args["glob"].txNonBlank,
        mono: true)
    case "search_symbol_definition":
      let symbols =
        args["symbols"].string ?? args["symbols"].array.compactMap(\.string).joined(separator: ", ")
      return make("magnifyingglass", "Found symbol", symbols, mono: true)
    case "knowledge":
      return make(
        "brain", "Searched memory", args["search_key"].txNonBlank ?? args["query"].txNonBlank)
    case "search_trajectories", "get_trajectory_context":
      return make(
        "clock.arrow.circlepath", "Searched history",
        args["query"].txNonBlank ?? args["trajectory_id"].txNonBlank)
    case "web":
      return make("globe", "Fetched", args["url"].txNonBlank.map(shortURL))
    case "web_search":
      return make("globe", "Searched web", args["query"].txNonBlank)
    case "subagent":
      return make("person.2", "Started agent", clipped(args["task"], 100))
    case "agent_message":
      let to = args["to"].txNonBlank
      return make(
        "bubble.left", to.map { "Message to \($0)" } ?? "Message", clipped(args["text"], 100))
    case "agent_steer":
      return make(
        "bubble.left", "Steered", args["card_id"].txNonBlank, meta: clipped(args["message"], 80))
    case "task_broadcast":
      return make("megaphone", "Broadcast", clipped(args["message"], 100))
    case "ask_questions":
      let count = args["questions"].array.count
      return make(
        "questionmark.bubble", "Asked",
        count > 0 ? TranscriptWire.plural(count, "question", "questions") : nil)
    case "task_done", "agent_finish":
      let text = args["summary"].string ?? args["report"].string ?? args["message"].string
      return make("flag.checkered", "Finished", text.map { TranscriptWire.firstLine($0, 100) })
    case "tasks_set":
      let count = args["tasks"].array.count
      return make(
        "checklist", "Updated tasks",
        count > 0 ? TranscriptWire.plural(count, "task", "tasks") : nil)
    case "create_knowledge":
      return make(
        "bookmark", "Saved memory",
        args["title"].txNonBlank ?? args["content"].string.map { TranscriptWire.firstLine($0, 80) })
    case "activate_skill":
      return make("sparkles", "Loaded skill", args["name"].txNonBlank ?? args["skill"].txNonBlank)
    case "wait", "sleep", "agent_wait", "wait_agents":
      return make("hourglass", "Waited", waitDuration(args))
    case "set_trajectory_label":
      return make("tag", "Label", clipped(args["label"], 120))
    default:
      break
    }
    let name = TranscriptToolNames.humanize(tool.isEmpty ? call.rawName : tool)
    switch TranscriptToolRules.category(call) {
    case .plan, .planRead: return make("target", name, primaryArgument(args))
    case .check, .manage, .agents, .message:
      return make("person.3", name, args["agent_id"].txNonBlank ?? primaryArgument(args))
    case .browse:
      return make("macwindow", name, args["url"].txNonBlank.map(shortURL) ?? primaryArgument(args))
    case .analyze: return make("chart.bar.xaxis", name, primaryArgument(args))
    case .memory: return make("bookmark", name, primaryArgument(args))
    default: break
    }
    if tool.hasPrefix("mcp_") {
      let rest = tool.dropFirst(4).split(separator: "_", maxSplits: 1).map(String.init)
      if rest.count == 2 {
        return make(
          "puzzlepiece.extension", TranscriptToolNames.humanize(rest[0]),
          TranscriptToolNames.humanize(rest[1]),
          meta: primaryArgument(args))
      }
    }
    return make("wrench.and.screwdriver", name, primaryArgument(args))
  }

  static func shortURL(_ text: String) -> String {
    guard let url = URL(string: text), let host = url.host else {
      return TranscriptWire.clip(text, 80)
    }
    let path = url.path == "/" ? "" : url.path
    return TranscriptWire.clip(host + path, 80)
  }
}
