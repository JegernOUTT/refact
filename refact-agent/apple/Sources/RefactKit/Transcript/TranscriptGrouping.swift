import Foundation

// Tool-run grouping: a port of gui/src/components/ChatContent/toolRunGroups.ts.
// Consecutive work (tool calls, notices, context, compaction, past failures) between
// visible prose folds into one summary row. Short histories fold a segment of at least two
// steps that a visible row follows; the live tail (latest assistant after the last request)
// never folds. Long histories (70+ rows or 100+ calls) fold everything except requests,
// final replies, reports, and the streaming/tail reply.

enum TranscriptToolCategory: String, CaseIterable, Equatable {
  case edit, run, script, read, search, browse, analyze, agents, message, check, manage, wait,
    processes, plan, planRead, memory, other, notice
}

struct TranscriptToolRun: Equatable, Identifiable {
  let key: String
  let merged: Bool
  let members: [TranscriptItem]
  var id: String { key }

  /// Every call the members render, in order, with the member that owns it.
  var owners: [(call: TranscriptCall, owner: TranscriptItem)] {
    members.flatMap { member in
      member.kind == .assistant ? member.visibleCalls.map { ($0, member) } : []
    }
  }

  var calls: [TranscriptCall] { owners.map(\.call) }

  var diffsByCall: [String: [JSON]] {
    var diffs: [String: [JSON]] = [:]
    for (call, owner) in owners {
      if let id = call.callID, let chunks = owner.diffsByCall[id] { diffs[id] = chunks }
    }
    return diffs
  }

  var cards: TranscriptRunCards {
    TranscriptRunCards(
      notices: members.filter { $0.kind != .assistant && $0.kind != .diffGroup }.count,
      diffs: members.filter { $0.kind == .diffGroup }.flatMap { $0.parts.flatMap { $0["content"].array } })
  }
}

struct TranscriptRunCards: Equatable {
  var notices = 0
  var diffs: [JSON] = []
}

enum TranscriptRow: Equatable, Identifiable {
  case item(TranscriptItem)
  case run(TranscriptToolRun)

  var id: String {
    switch self {
    case .item(let item): return item.key
    case .run(let run): return run.key
    }
  }
}

enum TranscriptToolRules {
  static let exec: Set<String> = [
    "shell", "exec", "process_start", "shell_service", "process_read", "process_list",
    "process_wait", "process_kill", "process_write_stdin",
  ]
  static let snapshotExec: Set<String> = [
    "process_read", "process_wait", "process_list", "process_write_stdin",
  ]
  static let runTools: Set<String> = ["shell", "process_start", "exec"]
  static let search: Set<String> = [
    "search_pattern", "search_symbol_definition", "glob", "tree", "knowledge",
    "search_trajectories", "get_trajectory_context",
  ]
  static let browse: Set<String> = [
    "web", "web_search", "chrome", "ui_probe", "contrast_audit", "visual_diff", "mark_elements",
    "image_region",
  ]
  static let analyze: Set<String> = [
    "code_health", "codegraph_overview", "git_risk", "pr_blast", "dead_code", "security_scan",
    "code_map", "code_why", "code_duplication", "design_system",
  ]
  static let named: [String: TranscriptToolCategory] = [
    "mv": .edit, "python": .script, "cat": .read, "subagent": .agents, "check_agents": .check,
    "agent_pulse": .check, "agent_diff": .check, "board_discover": .check, "wait": .wait,
    "agent_wait": .wait, "wait_agents": .wait, "sleep": .wait, "tasks_set": .plan,
    "pause_goal": .plan, "snooze_goal": .plan, "get_goal": .planRead, "get_plan": .planRead,
    "create_knowledge": .memory, "task_mem_save": .memory, "agent_peer_grant": .manage,
    "schedule": .other, "pause": .other, "resume": .other, "task_board_authority": .other,
  ]
  /// Agentic tool families (Tools/AgenticTool/agenticFamilies.ts) mapped to categories.
  static let families: [String: TranscriptToolCategory] = {
    var map: [String: TranscriptToolCategory] = [:]
    let table: [(TranscriptToolCategory, [String])] = [
      (.agents, ["spawn_agent", "task_spawn_agent", "spawn_ab", "spawn_agents_batch"]),
      (
        .message,
        [
          "agent_message", "agent_peer_grant", "task_broadcast", "agent_steer", "agent_ask_planner",
          "planner_reply",
        ]
      ),
      (
        .check,
        [
          "agents_overview", "agent_list", "work_overview", "task_overview", "task_questions_list",
          "metrics", "agent_status", "agent_wait", "agent_result", "work_inspect", "wait",
          "wait_agents", "agent_chat_summary", "agent_mailbox", "causal_trace",
        ]
      ),
      (
        .manage,
        [
          "agent_cancel", "agent_approval", "agent_resume", "agent_lifecycle", "schedule", "pause",
          "resume", "pause_goal", "snooze_goal", "task_board_authority", "restart_agent",
          "resume_agent", "pause_agent", "cancel_agent", "assign_agent", "merge_agent",
          "merge_ready_in_order", "pick_ab_winner", "team_role_grant",
        ]
      ),
      (.plan, ["set_goal", "update_goal", "get_goal", "validate_goal", "set_plan", "update_plan", "get_plan"]),
      (.other, [
        "progress_report", "agent_update", "task_state", "board_get", "board_create", "board_update",
        "board_move", "board_delete", "ready_cards", "mark_done", "mark_failed", "agent_complete",
        "agent_fail", "board_create_batch", "mark_done_batch", "mark_failed_batch", "task_start",
        "task_verify_card", "board_claim", "board_discover", "team_seat", "finalize_card",
        "disagreement_file", "disagreement_list", "disagreement_adjudicate", "doc_create",
        "doc_update", "doc_append", "doc_delete", "doc_pin", "doc_history", "task_mem_save",
        "task_mem_get", "task_mem_search", "task_mem_inbox", "task_mem_pin", "task_mem_archive",
        "task_mem_unarchive", "task_mem_triage_done", "claim_record", "claim_list",
      ]),
    ]
    for (category, names) in table { for name in names { map[name] = category } }
    return map
  }()
  static let breakers: Set<String> = ["ask_questions", "task_done", "agent_finish"]
  static let finalReports: Set<String> = ["task_done", "agent_finish"]
  static let specialized: Set<String> = [
    "python", "cat", "tree", "search_pattern", "search_symbol_definition", "glob", "subagent",
    "delegate", "knowledge", "search_trajectories", "get_trajectory_context", "create_knowledge",
    "activate_skill", "web", "web_search", "mv", "rm", "add_workspace_folder", "tasks_set",
    "check_agents", "agent_pulse", "agent_diff", "doc_list", "doc_get", "agent_finish", "task_done",
    "ask_questions", "compress_chat_probe", "compress_chat_apply", "sleep", "chrome",
  ]

  static func category(_ call: TranscriptCall) -> TranscriptToolCategory {
    let name = call.tool
    if TranscriptSets.edit.contains(name) { return .edit }
    if exec.contains(name) {
      if name == "process_wait" { return .wait }
      if name == "shell_service" {
        return TranscriptBuilder.processStart(name, call.args) ? .run : .processes
      }
      return runTools.contains(name) ? .run : .processes
    }
    if browse.contains(name) || name.hasPrefix("chrome_") { return .browse }
    if search.contains(name) { return .search }
    if analyze.contains(name) { return .analyze }
    if name == "agent_lifecycle" {
      return call.args["action"].string?.trimmingCharacters(in: .whitespaces) == "inspect"
        ? .check : .manage
    }
    if let category = named[name] { return category }
    return families[name] ?? .other
  }

  static func isSubagentLaunch(_ call: TranscriptCall) -> Bool {
    guard call.tool == "subagent", call.rawName.range(of: "delegate", options: .caseInsensitive) == nil
    else { return false }
    let action = call.args["action"]
    let runs: Bool
    switch action {
    case .null: runs = true
    case .string(let text): runs = ["", "run"].contains(text.trimmingCharacters(in: .whitespacesAndNewlines))
    default: runs = false
    }
    return runs && call.args["task"].txNonBlank != nil
  }

  static func deliveryBody(_ name: String, _ args: JSON) -> String? {
    switch name {
    case "agent_message":
      return args["to"].txNonBlank == nil ? nil : args["text"].txNonBlank
    case "agent_steer":
      return args["card_id"].txNonBlank == nil ? nil : args["message"].txNonBlank
    case "task_broadcast":
      return args["message"].txNonBlank
    default:
      return nil
    }
  }

  static func isBreaker(_ call: TranscriptCall) -> Bool {
    breakers.contains(call.tool) || isSubagentLaunch(call)
      || deliveryBody(call.tool, call.args) != nil
  }
}

// MARK: - Event tone (EventRow/eventSubkind.ts)

enum TranscriptTone: String, Equatable {
  case normal, accent, success, warning, danger, muted

  static func of(_ event: TranscriptEvent) -> TranscriptTone {
    payloadTone(event.payload) ?? subkindTone(event.subkind)
  }

  static func subkindTone(_ subkind: String) -> TranscriptTone {
    switch subkind {
    case "cron_fire", "verifier_report", "plan_delta", "goal_delta", "goal_pursuit":
      return .accent
    case "tool_decision", "process_completed": return .success
    case "tick", "summarization_marker": return .muted
    case "cancellation_note": return .warning
    case "ide_callback", "background_result", "system_notice": return .normal
    default: return .muted
    }
  }

  static func payloadTone(_ payload: JSON) -> TranscriptTone? {
    guard payload.txIsObject else { return nil }
    let exit = payload["exit_code"] != .null ? payload["exit_code"] : payload["exitCode"]
    if let code = exit.double { return code == 0 ? .success : .danger }
    if payload["tool_failed"].bool == true || payload["ok"].bool == false { return .danger }
    if payload["accepted"].bool == false { return .warning }
    if payload["ok"].bool == true || payload["accepted"].bool == true { return .success }
    let failure: Set<String> = ["failed", "failure", "error", "errored", "rejected", "denied", "crashed"]
    let caution: Set<String> = [
      "killed", "cancelled", "canceled", "timeout", "timed_out", "aborted", "needs_work", "warning",
      "skipped",
    ]
    let success: Set<String> = [
      "ok", "success", "succeeded", "completed", "exited", "passed", "met", "fired", "accepted",
      "applied",
    ]
    for field in ["status", "verdict", "result", "level", "severity"] {
      guard let value = payload[field].string?.lowercased() else { continue }
      if failure.contains(value) { return .danger }
      if caution.contains(value) { return .warning }
      if success.contains(value) { return .success }
    }
    return nil
  }
}

// MARK: - Call state

struct TranscriptCallState: Equatable {
  var failed = false
  var busy = false
  var attention = false
  var python: JSON = .null
  var execStart: Double?
  var execEnd: Double?
}

enum TranscriptCallStates {
  static let processStatuses: Set<String> = [
    "starting", "running", "running_in_background", "exited", "failed", "killed", "timed_out",
  ]

  static func pythonExtra(_ result: JSON?) -> JSON {
    guard let result else { return .null }
    let python = result.txWire("python")
    return python["schema"].int == 1 ? python : .null
  }

  static func serverFailed(_ call: TranscriptCall, _ owner: JSON) -> Bool {
    guard call.server, let id = call.callID else { return false }
    return owner["server_content_blocks"].array.contains { block in
      (block["type"].string ?? "").hasSuffix("_tool_result") && block["tool_use_id"].string == id
        && (block["content"]["type"].string ?? "").hasSuffix("_error")
    }
  }

  static func execName(_ call: TranscriptCall, _ result: JSON?) -> String? {
    if exec(call.tool), call.tool != "exec" { return call.tool }
    if TranscriptToolRules.specialized.contains(call.tool) || call.tool.hasPrefix("openai_") { return nil }
    return result?.txWire("exec").txIsObject == true ? "exec" : nil
  }

  private static func exec(_ name: String) -> Bool { TranscriptToolRules.exec.contains(name) }

  struct Exec: Equatable {
    var status: String
    var snapshot: Bool
    var toolFailed: Bool
    var exitCode: Int?
    var hasOutcome: Bool
    var start: Double?
    var end: Double?
    var busy: Bool { ["starting", "running", "running_in_background"].contains(status) }
  }

  static func execState(_ name: String, _ call: TranscriptCall, _ result: JSON?, _ folded: JSON?) -> Exec {
    let start = TranscriptBuilder.processStart(name, call.args)
    let snapshot = !start
      && (TranscriptToolRules.snapshotExec.contains(name)
        || (name == "shell_service" && call.args["action"].string == "status"))
    let metadata = result?.txWire("exec") ?? .null
    let toolFailed = result?["tool_failed"].bool == true
    var status: String
    var exitCode = metadata["exit_code"].int
    let outcome = folded.flatMap(TranscriptEvent.init)?.payload
    if let outcome, outcome.txIsObject {
      let raw = outcome["status"].string ?? ""
      exitCode = outcome["exit_code"].int ?? exitCode
      status = processStatuses.contains(raw)
        ? raw : (exitCode.map { $0 == 0 ? "exited" : "failed" } ?? "exited")
    } else if let raw = metadata["status"].string, processStatuses.contains(raw) {
      let mode = metadata["mode"].string
      status = raw == "running" && (mode == "background" || mode == "service" || name == "process_start")
        ? "running_in_background" : raw
    } else if result == nil {
      status = "unknown"
    } else {
      status = toolFailed ? "failed" : "exited"
    }
    let startMs = metadata["started_at_ms"].double
    let endMs = metadata["ended_at_ms"].double
    return Exec(
      status: status, snapshot: snapshot, toolFailed: toolFailed, exitCode: exitCode,
      hasOutcome: result != nil || outcome != nil, start: startMs, end: endMs)
  }

  static func state(_ call: TranscriptCall, owner: TranscriptItem) -> TranscriptCallState {
    let result = call.callID.flatMap { owner.results[$0] }
    let folded = call.callID.flatMap { owner.foldedByCall[$0] }
    var state = TranscriptCallState()
    let serverFailed = serverFailed(call, owner.message)
    if let name = execName(call, result) {
      let exec = execState(name, call, result, folded)
      let failedStatus = exec.hasOutcome
        && (exec.toolFailed || (!exec.snapshot && ["failed", "timed_out"].contains(exec.status)))
      let nonZero = (exec.exitCode ?? 0) != 0 && !exec.busy
      state.failed = serverFailed || failedStatus || nonZero
      state.busy = !exec.snapshot && exec.busy
      if exec.start != nil, (start(name, call) || name == "shell" || name == "exec") {
        state.execStart = exec.start
        state.execEnd = exec.end
      }
    } else {
      state.failed = serverFailed || result?["tool_failed"].bool == true
    }
    if call.tool == "python" {
      let extra = pythonExtra(result)
      state.python = extra
      if extra != .null {
        let status = extra["status"].string ?? ""
        if ["failed", "timed_out", "limit_exceeded"].contains(status)
          || extra["calls"].array.contains(where: { ["failed", "denied"].contains($0["status"].string ?? "") })
        {
          state.failed = true
        }
      } else if ["running", "background"].contains(call.livePython["status"].string ?? "") {
        state.busy = true
      }
    }
    if call.tool == "subagent", let folded, let event = TranscriptEvent(folded),
      event.payload["status"].string == "failed"
    {
      state.failed = true
    }
    state.attention = call.needsApproval || state.busy
    return state
  }

  private static func start(_ name: String, _ call: TranscriptCall) -> Bool {
    TranscriptBuilder.processStart(name, call.args)
  }
}

// MARK: - Summary

struct TranscriptSummaryPart: Equatable {
  var category: TranscriptToolCategory
  var verb: String
  var rest: String
  var added: Int?
  var removed: Int?

  var text: String {
    var text = "\(verb) \(rest)"
    if let added, let removed { text += " +\(added) −\(removed)" }
    return text
  }
}

struct TranscriptRunSummary: Equatable {
  var parts: [TranscriptSummaryPart] = []
  var tools: String?
  var count: String?
  var start: Double?
  var end: Double?
  var failed = 0
  var durationMs: Int?

  var text: String {
    if let count { return [count, tools].compactMap { $0 }.filter { !$0.isEmpty }.joined(separator: " · ") }
    return parts.map(\.text).joined(separator: " · ")
  }

  var partsText: String { parts.map(\.text).joined(separator: " · ") }
}

enum TranscriptDurations {
  /// Web `validStamp`: a positive safe integer inside the JavaScript Date range.
  static func valid(_ value: Double?) -> Double? {
    guard let value, value.isFinite, value > 0, value == value.rounded(), value <= 8.64e15 else {
      return nil
    }
    return value
  }

  /// Web `formatToolRunDuration`: "400 ms", "1.2s", "2m 14s", "1h 4m".
  static func format(_ ms: Int) -> String {
    if ms < 1000 { return "\(ms) ms" }
    let tenths = (Double(ms) / 100).rounded() / 10
    if tenths < 60 {
      return tenths == tenths.rounded() ? "\(Int(tenths))s" : String(format: "%.1fs", tenths)
    }
    let seconds = Int((Double(ms) / 1000).rounded())
    if seconds < 3600 {
      let minutes = seconds / 60
      let rest = seconds % 60
      return rest == 0 ? "\(minutes)m" : "\(minutes)m \(rest)s"
    }
    let hours = seconds / 3600
    let minutes = (seconds % 3600) / 60
    return minutes == 0 ? "\(hours)h" : "\(hours)h \(minutes)m"
  }
}

enum TranscriptDiffStats {
  static let maxChars = 100_000
  static let maxLines = 2_000
  static let fields = ["lines_before", "lines_remove", "lines_add", "lines_after"]

  static func oversized(_ chunk: JSON) -> Bool {
    var chars = 0
    for field in fields { chars += chunk[field].string?.utf16.count ?? 0 }
    if chars > maxChars { return true }
    var lines = 0
    for field in fields {
      guard let text = chunk[field].string, !text.isEmpty else { continue }
      lines += 1
      let units = Array(text.utf16)
      var index = 0
      while index < units.count {
        if units[index] == 13 || units[index] == 10 {
          if units[index] == 13, index + 1 < units.count, units[index + 1] == 10 { index += 1 }
          if index + 1 < units.count { lines += 1 }
        }
        if lines > maxLines { return true }
        index += 1
      }
    }
    return false
  }

  static func nonEmptyLines(_ text: String) -> Int {
    var count = 0
    var content = false
    for scalar in text.unicodeScalars {
      if scalar == "\n" {
        if content { count += 1 }
        content = false
      } else if scalar != "\r" && scalar != " " && scalar != "\t" {
        content = true
      }
    }
    return content ? count + 1 : count
  }

  /// Added and removed non-empty lines; `limited` when any chunk is too large to count.
  static func of(_ chunks: [JSON]) -> (added: Int, removed: Int, limited: Bool) {
    var added = 0
    var removed = 0
    var limited = false
    for chunk in chunks {
      if oversized(chunk) {
        limited = true
        continue
      }
      added += nonEmptyLines(chunk["lines_add"].string ?? "")
      removed += nonEmptyLines(chunk["lines_remove"].string ?? "")
    }
    return (added, removed, limited)
  }

  /// Paths an edit call names: `path`, or `*** Update File:` / `+++ b/` lines of a patch.
  static func editPaths(_ args: JSON) -> [String] {
    if let path = args["path"].string { return [path] }
    guard let patch = args["patch"].string else { return [] }
    var seen = Set<String>()
    var paths: [String] = []
    for line in patch.split(whereSeparator: \.isNewline) {
      var rest: Substring?
      for prefix in ["*** Update File: ", "*** Add File: ", "*** Delete File: ", "+++ b/", "+++ "] {
        if line.hasPrefix(prefix) {
          rest = line.dropFirst(prefix.count)
          break
        }
      }
      guard let path = rest?.trimmingCharacters(in: .whitespaces), !path.isEmpty, path != "/dev/null",
        !seen.contains(path)
      else { continue }
      seen.insert(path)
      paths.append(path)
    }
    return paths
  }

  static func readPaths(_ args: JSON) -> [String] {
    let value = args["paths"] != .null ? args["paths"] : args["path"]
    func split(_ text: String) -> [String] {
      text.split(separator: ",").map { $0.trimmingCharacters(in: .whitespaces) }.filter { !$0.isEmpty }
    }
    if let text = value.string { return split(text) }
    return value.array.flatMap { $0.string.map(split) ?? [] }
  }
}

enum TranscriptRunSummaries {
  static let labels: [TranscriptToolCategory: (verb: String, noun: (String, String)?)] = [
    .run: ("Ran", ("command", "commands")), .script: ("Ran", ("script", "scripts")),
    .read: ("Read", ("file", "files")), .search: ("Searched", nil), .browse: ("Browsed", nil),
    .analyze: ("Analyzed code", nil), .agents: ("Started", ("agent", "agents")),
    .message: ("Sent", ("message", "messages")), .check: ("Checked agents", nil),
    .manage: ("Managed agents", nil), .wait: ("Waited", nil), .processes: ("Managed processes", nil),
    .plan: ("Updated plan", nil), .planRead: ("Checked plan", nil),
    .memory: ("Saved", ("memory", "memories")), .other: ("Used", ("other tool", "other tools")),
    .notice: ("Received", ("notice", "notices")),
  ]

  static func uniqueCount(_ paths: [String], fallback: Int) -> Int {
    let unique = Set(paths.filter { !$0.isEmpty })
    return unique.isEmpty ? fallback : unique.count
  }

  static func editedPaths(_ call: TranscriptCall, _ diffs: [JSON]) -> [String] {
    if !diffs.isEmpty { return diffs.compactMap { $0["file_name"].string } }
    if call.tool == "mv" { return call.args["destination"].txNonBlank.map { [$0] } ?? [] }
    return TranscriptDiffStats.editPaths(call.args)
  }

  static func summarize(
    _ calls: [TranscriptCall], states: [String: TranscriptCallState] = [:],
    diffs: [String: [JSON]] = [:], cards: TranscriptRunCards = TranscriptRunCards(), run: TranscriptToolRun? = nil
  ) -> TranscriptRunSummary {
    var byCategory: [TranscriptToolCategory: [TranscriptCall]] = [:]
    for call in calls { byCategory[TranscriptToolRules.category(call), default: []].append(call) }
    var parts: [TranscriptSummaryPart] = []
    for category in TranscriptToolCategory.allCases {
      let list = byCategory[category] ?? []
      if category == .edit {
        guard !list.isEmpty || !cards.diffs.isEmpty else { continue }
        let callDiffs = { (call: TranscriptCall) in call.callID.flatMap { diffs[$0] } ?? [] }
        let all = list.flatMap(callDiffs) + cards.diffs
        let files = uniqueCount(
          list.flatMap { editedPaths($0, callDiffs($0)) } + cards.diffs.compactMap { $0["file_name"].string },
          fallback: list.count + (cards.diffs.isEmpty ? 0 : 1))
        var part = TranscriptSummaryPart(category: .edit, verb: "Edited", rest: TranscriptWire.plural(files, "file", "files"))
        if !all.isEmpty {
          let stats = TranscriptDiffStats.of(all)
          if !stats.limited {
            part.added = stats.added
            part.removed = stats.removed
          }
        }
        parts.append(part)
        continue
      }
      let count: Int
      switch category {
      case .read: count = uniqueCount(list.flatMap { TranscriptDiffStats.readPaths($0.args) }, fallback: list.count)
      case .notice: count = cards.notices
      default: count = list.count
      }
      guard count > 0, let label = labels[category] else { continue }
      let rest = label.noun.map { TranscriptWire.plural(count, $0.0, $0.1) } ?? "\(count)×"
      parts.append(TranscriptSummaryPart(category: category, verb: label.verb, rest: rest))
    }
    var summary = TranscriptRunSummary(parts: parts)
    summary.failed = calls.filter { states[$0.id]?.failed == true }.count
    if let run {
      for member in run.members {
        switch member.kind {
        case .error:
          summary.failed += member.parts.reduce(0) { $0 + repeatCount($1) }
        case .deferred where member.role == "error":
          summary.failed += repeatCount(member.message)
        case .event where member.event.map(TranscriptTone.of) == .danger:
          summary.failed += 1
        case .assistant where member.message["finish_reason"].string == "error":
          summary.failed += 1
        case .toolJobResult where member.message["tool_failed"].bool == true:
          summary.failed += 1
        default:
          break
        }
      }
    }
    if let span = interval(calls, states: states, members: run?.members ?? []) {
      summary.start = span.start
      summary.end = span.end
      summary.durationMs = Int(exactly: span.end - span.start)
    }
    if let run { workRow(&summary, run: run, states: states) }
    return summary
  }

  static func repeatCount(_ error: JSON) -> Int {
    max(1, error.txWire("repeat_count").int ?? 1)
  }

  static func interval(
    _ calls: [TranscriptCall], states: [String: TranscriptCallState] = [:], members: [TranscriptItem] = []
  ) -> (start: Double, end: Double)? {
    var start = Double.infinity
    var end = -Double.infinity
    func include(_ from: Double?, _ to: Double?) {
      guard let from = TranscriptDurations.valid(from), let to = TranscriptDurations.valid(to), from <= to else { return }
      start = min(start, from)
      end = max(end, to)
    }
    for call in calls {
      include(call.startedAt, call.completedAt)
      guard let state = states[call.id] else { continue }
      include(state.execStart, state.execEnd)
      let python = state.python
      guard python != .null else { continue }
      include(python["started_at_ms"].double, python["finished_at_ms"].double)
      for nested in python["calls"].array where nested["status"].string != "running" {
        if let duration = nested["duration_ms"].double, let started = nested["started_at_ms"].double {
          include(started, started + duration)
        }
      }
    }
    for member in members {
      let metadata: JSON
      switch member.kind {
      case .event: metadata = member.event?.payload ?? .null
      case .assistant: metadata = member.message["extra"].txIsObject ? member.message["extra"] : member.message
      default: continue
      }
      guard metadata.txIsObject else { continue }
      let finish = [metadata["completed_at_ms"], metadata["finished_at_ms"], metadata["ended_at_ms"]]
        .first { $0 != .null }
      include(metadata["started_at_ms"].double, finish?.double)
    }
    return start.isFinite ? (start, end) : nil
  }

  /// The collapsed row text: "3 calls · cat ×2 · tree", counting calls inside scripts.
  static func workRow(_ summary: inout TranscriptRunSummary, run: TranscriptToolRun, states: [String: TranscriptCallState]) {
    var names: [(String, Int)] = []
    func record(_ name: String?) {
      let normalized = TranscriptToolNames.normalize(name).trimmingCharacters(in: .whitespaces)
      let tool = normalized.isEmpty ? "tool" : normalized
      if let index = names.firstIndex(where: { $0.0 == tool }) {
        names[index].1 += 1
      } else {
        names.append((tool, 1))
      }
    }
    var calls = 0
    var models = 0
    var missing = 0
    for (call, _) in run.owners {
      let python = states[call.id]?.python ?? .null
      let nested = python["calls"].array
      let total = python["calls_total"].int ?? 0
      let llm = python["llm"]["calls"].int ?? 0
      if python == .null || (total == 0 && llm == 0 && nested.isEmpty) {
        record(call.rawName)
        calls += 1
        continue
      }
      let seenModels = nested.filter { $0["tool"].string == "llm" }.count
      let modelCount = max(llm, seenModels)
      let toolCount = max(0, (python["calls_total"].int ?? nested.count) - modelCount)
      var known = 0
      for record_ in nested where record_["tool"].string != "llm" {
        record(record_["tool"].string)
        known += 1
      }
      missing += max(0, toolCount - known)
      calls += max(known, toolCount)
      models += modelCount
    }
    var tools = names.enumerated().sorted {
      $0.element.1 != $1.element.1 ? $0.element.1 > $1.element.1 : $0.offset < $1.offset
    }.map { entry -> String in
      let shown = TranscriptWire.visible(entry.element.0)
      let short = shown.count > 120 ? String(shown.prefix(119)) + "…" : shown
      return entry.element.1 > 1 ? "\(short) ×\(entry.element.1)" : short
    }
    if missing > 0 { tools.append(TranscriptWire.plural(missing, "other call", "other calls")) }
    var counts: [String] = []
    if calls > 0 { counts.append(TranscriptWire.plural(calls, "call", "calls")) }
    if models > 0 { counts.append(TranscriptWire.plural(models, "model call", "model calls")) }
    summary.count = counts.isEmpty
      ? TranscriptWire.plural(run.members.count, "entry", "entries") : counts.joined(separator: " · ")
    summary.tools = tools.joined(separator: " · ")
  }

  static func states(for run: TranscriptToolRun) -> [String: TranscriptCallState] {
    var states: [String: TranscriptCallState] = [:]
    for (call, owner) in run.owners { states[call.id] = TranscriptCallStates.state(call, owner: owner) }
    return states
  }
}

// MARK: - Grouping

enum TranscriptGrouping {
  static let minGroupSteps = 2
  static let longHistoryRows = 70
  static let longHistoryCalls = 100

  struct Piece {
    var item: TranscriptItem
    var work: Bool
    var steps: Int
  }

  enum Chunk {
    case work([TranscriptCall])
    case breaker(TranscriptCall)

    var calls: [TranscriptCall] {
      switch self {
      case .work(let calls): return calls
      case .breaker(let call): return [call]
      }
    }
  }

  static func isTerminalJob(_ status: String) -> Bool {
    ["succeeded", "failed", "cancelled"].contains(status)
  }

  /// A tool job receipt the web `parseToolJobReceipt` accepts, as its status.
  static func toolJobStatus(_ value: JSON) -> String? {
    for key in ["job_id", "chat_id", "tool_name", "tool_call_id", "turn_id"] {
      guard value[key].string?.isEmpty == false else { return nil }
    }
    guard let model = value["model"].string, !model.isEmpty || value["tool_name"].string == "review_readiness",
      let status = value["status"].string,
      ["accepted", "running", "cancel_requested", "succeeded", "failed", "cancelled", "unknown"]
        .contains(status)
    else { return nil }
    return status
  }

  static func isPlannerDelivery(_ message: JSON) -> Bool {
    let delivery = message.txWire("delivery")
    guard delivery["id"].txNonBlank != nil, message["content"].txNonBlank != nil else { return false }
    let route = message.txWire("route")["kind"].string
    switch delivery["source"].string {
    case "planner_reply": return route == "planner_reply"
    case "tools.agent_steer": return route == "agent_steer"
    case "tools.task_broadcast": return route == "task_broadcast"
    default: return false
    }
  }

  static func isGenuineRequest(_ message: JSON) -> Bool {
    if isPlannerDelivery(message) { return false }
    if message.txWire("author") != .null { return true }
    guard let status = toolJobStatus(message.txWire("tool_job")) else { return true }
    return !isTerminalJob(status)
  }

  static func isRequest(_ item: TranscriptItem) -> Bool {
    if item.kind == .user { return isGenuineRequest(item.message) }
    return item.kind == .deferred && item.role == "user"
  }

  static func isChildResult(_ message: JSON) -> Bool {
    let receipt = message.txWire("delivery_receipt")
    return receipt["kind"].string == "subagent_finished" && receipt["outcome"].string == "recorded"
  }

  static func isPeerMail(_ event: TranscriptEvent) -> Bool {
    event.source == "chat.mail" && event.payload["mail"]["from_chat"].txNonBlank != nil
  }

  static func mailKind(_ event: TranscriptEvent) -> String? {
    guard isPeerMail(event) else { return nil }
    return event.payload["mail"]["kind"].txNonBlank ?? "note"
  }

  static func isImportantEvent(_ event: TranscriptEvent) -> Bool {
    let tone = TranscriptTone.of(event)
    if tone == .danger || tone == .warning || event.subkind == "verifier_report" { return true }
    if event.source == "agents.approval" && event.subkind != "tool_decision" { return true }
    if event.source == "agents.notice" || event.source == "chat.task_agent_monitor" { return true }
    if event.source == "agents.spawn", event.payload.txIsObject, event.payload["status"].txHasPayload {
      return true
    }
    let kind = mailKind(event)
    return kind == "request" || kind == "assignment"
  }

  static func isWorkDetail(_ item: TranscriptItem) -> Bool {
    switch item.kind {
    case .contextFiles, .error: return true
    case .deferred: return item.role == "context_file" || item.role == "error"
    case .assistant: return item.message["finish_reason"].string == "error" && !item.streaming
    case .event:
      guard let event = item.event else { return false }
      return TranscriptTone.of(event) == .danger && !isPeerMail(event) && event.source != "agents.approval"
        && event.subkind != "verifier_report"
    default: return false
    }
  }

  static func isWorkCard(_ item: TranscriptItem) -> Bool {
    switch item.kind {
    case .event:
      guard let event = item.event else { return false }
      return !isImportantEvent(event) && !isPeerMail(event)
    case .toolJobResult, .contextFiles, .diffGroup, .summarization: return true
    case .skillActivated: return item.origin != "slash"
    default: return false
    }
  }

  static func chunks(_ item: TranscriptItem) -> [Chunk] {
    var chunks: [Chunk] = []
    var current: [TranscriptCall] = []
    for call in item.calls {
      if TranscriptToolRules.isBreaker(call) {
        if !current.isEmpty { chunks.append(.work(current)) }
        current = []
        chunks.append(.breaker(call))
      } else {
        current.append(call)
      }
    }
    if !current.isEmpty { chunks.append(.work(current)) }
    return chunks
  }

  static func piece(_ item: TranscriptItem, _ chunk: Chunk, key: String, _ view: TranscriptAssistantView) -> Piece {
    var copy = item
    copy.key = key
    var view = view
    view.calls = chunk.calls
    copy.view = view
    if case .work = chunk { return Piece(item: copy, work: true, steps: chunk.calls.count) }
    return Piece(item: copy, work: false, steps: chunk.calls.count)
  }

  /// Web `buildAssistantPieces`: a prose message splits into reasoning, prose and the tool
  /// chunks after it; breaker calls become their own visible pieces.
  static func assistantPieces(_ item: TranscriptItem) -> [Piece] {
    if let view = item.view { return [Piece(item: item, work: !view.prose, steps: 0)] }
    if TranscriptAssistant.hasIssue(item.message) { return [Piece(item: item, work: false, steps: 0)] }
    let prose = item.message["content"].txNonBlank != nil
    let visible = prose || !item.message["citations"].array.isEmpty
    let reasoning = TranscriptAssistant.hasReasoning(item.message)
    let chunks = chunks(item)
    var pieces: [Piece] = []
    if visible {
      if reasoning {
        var pre = item
        pre.key = "\(item.key):pre"
        pre.view = TranscriptAssistantView(reasoning: true)
        pieces.append(Piece(item: pre, work: true, steps: 0))
      }
      var main = item
      main.view = TranscriptAssistantView(prose: true, sources: true, footer: true)
      pieces.append(Piece(item: main, work: false, steps: 0))
      for (index, chunk) in chunks.enumerated() {
        pieces.append(
          piece(
            item, chunk, key: index == 0 ? "\(item.key):post" : "\(item.key):post:\(index)",
            TranscriptAssistantView(activeTools: index == chunks.count - 1)))
      }
    } else {
      let leadsWithWork: Bool
      if case .work = chunks.first { leadsWithWork = true } else { leadsWithWork = false }
      if reasoning && !leadsWithWork {
        var pre = item
        pre.view = TranscriptAssistantView(reasoning: true)
        pieces.append(Piece(item: pre, work: true, steps: 0))
      }
      for (index, chunk) in chunks.enumerated() {
        let keyIndex = pieces.count
        pieces.append(
          piece(
            item, chunk, key: keyIndex == 0 ? item.key : "\(item.key):post:\(keyIndex)",
            TranscriptAssistantView(
              reasoning: index == 0 && reasoning && leadsWithWork, sources: index == 0,
              footer: index == chunks.count - 1, activeTools: index == chunks.count - 1)))
      }
    }
    if pieces.isEmpty { return [Piece(item: item, work: false, steps: 0)] }
    if pieces.count == 1 { return [Piece(item: item, work: pieces[0].work, steps: pieces[0].steps)] }
    return pieces
  }

  static func cardPiece(_ item: TranscriptItem) -> Piece {
    isWorkCard(item) ? Piece(item: item, work: true, steps: 1) : Piece(item: item, work: false, steps: 0)
  }

  /// Group members render prose-free tool views so footers overlay (web `groupMember`).
  static func member(_ item: TranscriptItem) -> TranscriptItem {
    guard item.kind == .assistant, item.view == nil else { return item }
    var copy = item
    copy.view = TranscriptAssistantView(
      reasoning: true, prose: item.message["content"].txNonBlank != nil, sources: true, footer: true,
      activeTools: true, calls: item.calls)
    return copy
  }

  static func isLongHistory(_ items: [TranscriptItem], historySize: Int) -> Bool {
    if historySize >= longHistoryRows { return true }
    var calls = 0
    for item in items where item.kind == .assistant {
      calls += item.calls.count
      if calls >= longHistoryCalls { return true }
    }
    return false
  }

  static func replyBoundaries(_ items: [TranscriptItem], archived: Bool) -> Set<String> {
    var boundaries = Set<String>()
    var needsReply = true
    var tail = !archived
    for item in items.reversed() {
      if isRequest(item) {
        needsReply = true
        tail = false
      } else if item.kind == .assistant {
        if isChildResult(item.message) { continue }
        if tail || item.streaming { boundaries.insert(item.key) }
        tail = false
        if needsReply, item.message["tool_calls"].array.isEmpty, !TranscriptAssistant.hasIssue(item.message),
          item.message["content"].txNonBlank != nil
        {
          boundaries.insert(item.key)
          needsReply = false
        }
      }
    }
    return boundaries
  }

  static func historyPiece(_ item: TranscriptItem, boundaries: Set<String>) -> Piece {
    var work: Bool
    var steps = 1
    switch item.kind {
    case .assistant:
      let calls = item.visibleCalls
      work = !boundaries.contains(item.key) && !TranscriptAssistant.hasIssue(item.message)
        && !calls.contains { TranscriptToolRules.finalReports.contains($0.tool) }
      steps = max(1, calls.count)
    case .deferred:
      work = ["compression_report", "summarization", "event"].contains(item.role)
    case .event, .system, .skillReport, .skillActivated, .toolJobResult:
      work = true
    case .plainText:
      work = !item.flag && item.voiceSpeaker == nil
    case .user:
      work = !isGenuineRequest(item.message)
        && toolJobStatus(item.message.txWire("tool_job")) == "succeeded"
    default:
      work = isWorkCard(item)
    }
    return Piece(item: item, work: work, steps: steps)
  }

  /// Rows for display. `historySize` is the absolute history length (older pages included).
  static func group(_ items: [TranscriptItem], historySize: Int? = nil, archived: Bool = false)
    -> [TranscriptRow]
  {
    let merged = isLongHistory(items, historySize: historySize ?? items.count)
    let boundaries = merged ? replyBoundaries(items, archived: archived) : nil
    var tail: String?
    if !merged && !archived {
      for item in items.reversed() {
        if isRequest(item) { break }
        if item.kind == .assistant {
          tail = item.key
          break
        }
      }
    }
    var output: [TranscriptRow] = []
    var segment: [Piece] = []
    var sources: [String: (item: TranscriptItem, keys: [String])] = [:]
    var pieceSource: [String: String] = [:]

    func close(_ followed: Bool) {
      let steps = segment.reduce(0) { $0 + $1.steps }
      if (followed && steps >= (merged ? 1 : minGroupSteps)) || segment.contains(where: { isWorkDetail($0.item) }) {
        let members = segment.map { member($0.item) }
        output.append(.run(TranscriptToolRun(key: "run:\(members[0].key)", merged: merged, members: members)))
      } else {
        for piece in segment { output.append(.item(piece.item)) }
      }
      segment = []
    }

    for item in items {
      let pieces: [Piece]
      if isWorkDetail(item) {
        pieces = [Piece(item: item, work: true, steps: 1)]
      } else if let boundaries {
        pieces = [historyPiece(item, boundaries: boundaries)]
      } else if item.kind == .assistant {
        pieces = assistantPieces(item)
        if pieces.count > 1 {
          sources[item.key] = (item, pieces.map(\.item.key))
          for piece in pieces { pieceSource[piece.item.key] = item.key }
        }
      } else {
        pieces = [cardPiece(item)]
      }
      if !merged && item.kind == .assistant {
        let prose = item.message["content"].txNonBlank != nil
        if item.key == tail && !prose {
          close(true)
        } else if item.key != tail, !TranscriptAssistant.hasIssue(item.message), prose,
          item.message["citations"].array.isEmpty,
          item.clientCalls.contains(where: { $0.tool == "python" }),
          pieces.allSatisfy({ $0.work || ($0.item.kind == .assistant && $0.item.view?.prose == true) })
        {
          sources[item.key] = nil
          segment.append(Piece(item: item, work: true, steps: item.message["tool_calls"].array.count))
          continue
        }
      }
      for piece in pieces {
        if piece.work {
          segment.append(piece)
        } else {
          close(true)
          output.append(.item(piece.item))
        }
      }
    }
    close(archived || merged)
    return merged ? output : restoreUnsplit(output, sources: sources)
  }

  /// Web `mergeUngroupedPieces`: a split message whose pieces all stayed ungrouped and
  /// adjacent renders whole again.
  static func restoreUnsplit(
    _ output: [TranscriptRow], sources: [String: (item: TranscriptItem, keys: [String])]
  ) -> [TranscriptRow] {
    guard !sources.isEmpty else { return output }
    var byFirstPiece: [String: (item: TranscriptItem, keys: [String])] = [:]
    for source in sources.values {
      if let first = source.keys.first { byFirstPiece[first] = source }
    }
    var rows: [TranscriptRow] = []
    var index = 0
    while index < output.count {
      if case .item(let item) = output[index], let source = byFirstPiece[item.key],
        index + source.keys.count <= output.count,
        source.keys.enumerated().allSatisfy({ offset, key in
          if case .item(let piece) = output[index + offset] { return piece.key == key }
          return false
        })
      {
        rows.append(.item(source.item))
        index += source.keys.count
        continue
      }
      rows.append(output[index])
      index += 1
    }
    return rows
  }
}
