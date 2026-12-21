import Foundation

/// One frame of the `chat.thread` bus topic, reduced to the fields the chat needs.
typealias ChatFrame = BusEvent

/// A `chat.thread` envelope that passed the checks of web `decodeChatThreadEvent`.
struct ChatEnvelope {
  let type: String
  let seq: UInt64
  let fields: [String: JSON]
  let rosterValid: Bool

  subscript(_ key: String) -> JSON { fields[key] ?? .null }
  func has(_ key: String) -> Bool { fields[key] != nil }
}

/// Wire decoding and pure helpers mirroring `chatSubscription.ts`, `chatCommands.ts` and the
/// chat reducer's message normalization.
enum ChatWire {
  static let topic = "chat.thread"
  private static let maxSafe = 9_007_199_254_740_991.0

  // MARK: - Primitive checks

  static func safeInt(_ value: JSON?) -> Int? {
    guard case .number(let n)? = value, n.isFinite, n.rounded(.towardZero) == n, abs(n) <= maxSafe
    else { return nil }
    return Int(exactly: n)
  }

  private static func wireCount(_ value: JSON?) -> UInt64? {
    guard let n = number(value), n <= maxSafe else { return nil }
    return UInt64(exactly: n)
  }

  static func count(_ value: JSON?) -> Int? {
    guard let n = safeInt(value), n >= 0 else { return nil }
    return n
  }

  static func number(_ value: JSON?) -> Double? {
    if case .number(let n)? = value, n.isFinite { return n }
    return nil
  }

  static func object(_ value: JSON?) -> [String: JSON]? {
    if case .object(let o)? = value { return o }
    return nil
  }

  static func array(_ value: JSON?) -> [JSON]? {
    if case .array(let a)? = value { return a }
    return nil
  }

  static func text(_ value: JSON?) -> String? {
    if case .string(let s)? = value { return s }
    return nil
  }

  static func nonEmpty(_ value: JSON?) -> String? {
    guard let s = text(value), !s.isEmpty else { return nil }
    return s
  }

  static func bool(_ value: JSON?) -> Bool? {
    if case .bool(let b)? = value { return b }
    return nil
  }

  private static func nullOr(_ value: JSON?, _ check: (JSON) -> Bool) -> Bool {
    guard let value, value != .null else { return true }
    return check(value)
  }

  private static func absentOr(_ value: JSON?, _ check: (JSON) -> Bool) -> Bool {
    guard let value else { return true }
    return check(value)
  }

  private static func isStringList(_ value: JSON?) -> Bool {
    guard let list = array(value) else { return false }
    return list.allSatisfy { text($0) != nil }
  }

  /// `normalizeSeq`: a decimal string (trimmed) or a non-negative safe integer.
  static func seq(_ value: JSON?) -> UInt64? {
    switch value {
    case .string(let s)?:
      let t = s.trimmingCharacters(in: .whitespacesAndNewlines)
      guard !t.isEmpty, t.utf8.allSatisfy({ (48...57).contains($0) }) else { return nil }
      return UInt64(t)
    case .number?:
      return wireCount(value)
    default:
      return nil
    }
  }

  static func isHistoryCursor(_ value: JSON?) -> Bool {
    guard let o = object(value) else { return false }
    guard let start = count(o["start"]), start <= Int.max / 2 else { return false }
    return nonEmpty(o["revision"]) != nil
  }

  static func isUsageTotals(_ value: JSON?) -> Bool {
    guard let o = object(value), number(o["prompt_tokens"]) != nil,
      number(o["completion_tokens"]) != nil, number(o["total_tokens"]) != nil
    else { return false }
    if let metering = o["metering_usd"] {
      guard let m = object(metering), number(m["prompt_usd"]) != nil,
        number(m["generated_usd"]) != nil, number(m["total_usd"]) != nil
      else { return false }
    }
    return true
  }

  static func isSettingsRevision(_ value: JSON?) -> Bool {
    guard let s = text(value) else { return false }
    return !s.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
  }

  // MARK: - Recovery and turn progress

  private static func isRecoveryError(_ value: JSON?) -> Bool {
    guard let e = object(value) else { return false }
    return ["category", "title", "explanation", "suggested_action", "raw_error"].allSatisfy {
      text(e[$0]) != nil
    } && bool(e["is_retryable"]) != nil
  }

  static func isRecoveryRecord(_ value: JSON?) -> Bool {
    guard let v = object(value), let policy = object(v["policy"]), isRecoveryError(v["latest_error"])
    else { return false }
    let states: Set<String> = [
      "waiting", "attempting", "needs_action", "exhausted", "cancelled", "succeeded",
    ]
    let optionalTime: (JSON?) -> Bool = { nullOr($0) { number($0) != nil } }
    guard text(v["operation_id"]) != nil, text(v["run_id"]) != nil, count(v["revision"]) != nil,
      states.contains(text(v["state"]) ?? ""),
      ["global", "project", "thread"].contains(text(v["policy_source"]) ?? ""),
      bool(v["manual"]) != nil, count(v["retries_used"]) != nil,
      ["off", "transient"].contains(text(policy["mode"]) ?? ""),
      count(policy["max_retries"]) != nil, count(policy["delay_ms"]) != nil,
      count(policy["total_timeout_ms"]) != nil,
      optionalTime(v["next_retry_at_ms"]), optionalTime(v["deadline_at_ms"]),
      nullOr(v["terminal_reason"], { text($0) != nil }), let attempts = array(v["attempts"])
    else { return false }
    return attempts.allSatisfy { attempt in
      guard let a = object(attempt) else { return false }
      return wireCount(a["at_ms"]) != nil && count(a["retry_number"]) != nil
        && text(a["outcome"]) != nil && nullOr(a["error"], { isRecoveryError($0) })
    }
  }

  static let turnStages: Set<String> = [
    "queued", "preparing", "waiting_for_startup_model", "explicit_context",
    "automatic_enrichment", "privacy", "hooks", "provider", "first_output", "completed",
    "failed", "cancelled", "blocked",
  ]

  static func isTurnProgress(_ value: JSON?) -> Bool {
    guard let o = object(value), o.count == 3, o["version"] == .number(1),
      let id = wireCount(o["turn_id"]), id > 0, id <= 0xffff_ffff,
      let stage = text(o["stage"]), turnStages.contains(stage)
    else { return false }
    return true
  }

  // MARK: - Python runs and approvals

  private static func pythonNumber(_ value: JSON?) -> Bool { wireCount(value) != nil }

  private static func isChangedFile(_ value: JSON) -> Bool {
    guard let o = object(value), let name = text(o["file_name"]), !name.isEmpty,
      let action = text(o["file_action"]), !action.isEmpty
    else { return false }
    return o["file_name_rename"] == .null || text(o["file_name_rename"]) != nil
  }

  private static func isNativeResult(_ value: JSON?, callID: JSON?, tool: JSON?) -> Bool {
    guard let o = object(value), let id = text(o["tool_call_id"]), let name = text(o["name"]),
      text(o["arguments"]) != nil,
      text(o["content"]) != nil || array(o["content"]) != nil,
      o["extra"] == .null || object(o["extra"]) != nil,
      o["tool_failed"] == .null || bool(o["tool_failed"]) != nil
    else { return false }
    return id == text(callID) && name == text(tool)
  }

  private static let callStatuses: Set<String> = ["running", "ok", "failed", "denied", "cancelled"]
  private static let callApprovals: Set<String> = [
    "not_needed", "auto", "allowed", "allowed_for_chat", "allowed_for_run", "denied", "cancelled",
  ]

  /// `normalizePythonCallRecord`: unknown enum values read as `unknown`; malformed structure fails.
  static func normalizePythonCallRecord(_ value: JSON?) -> JSON? {
    guard var o = object(value), let status = text(o["status"]), let approval = text(o["approval"])
    else { return nil }
    for key in ["line", "col", "tokens_in", "tokens_out"] where o[key] != nil {
      if !pythonNumber(o[key]) { o.removeValue(forKey: key) }
    }
    if o["model"] != nil, text(o["model"]) == nil { o.removeValue(forKey: "model") }
    if let files = array(o["changed_files"]) {
      o["changed_files"] = .array(files.filter(isChangedFile))
    } else {
      o.removeValue(forKey: "changed_files")
    }
    if o["native"] != nil, !isNativeResult(o["native"], callID: o["call_id"], tool: o["tool"]) {
      o.removeValue(forKey: "native")
    }
    o["status"] = .string(callStatuses.contains(status) ? status : "unknown")
    o["approval"] = .string(callApprovals.contains(approval) ? approval : "unknown")
    guard pythonNumber(o["seq"]),
      ["call_id", "tool", "args_preview", "summary"].allSatisfy({ text(o[$0]) != nil }),
      pythonNumber(o["started_at_ms"]),
      o["duration_ms"] == .null || pythonNumber(o["duration_ms"]),
      array(o["diffs"]) != nil
    else { return nil }
    return .object(o)
  }

  /// `normalizePythonDisplay`: index, kind and path are required; bad optional fields are dropped.
  static func normalizePythonDisplay(_ value: JSON?) -> JSON? {
    guard let o = object(value), let index = count(o["index"]), index >= 1,
      let kind = text(o["kind"]), let path = text(o["path"])
    else { return nil }
    var d: [String: JSON] = [
      "index": .number(Double(index)), "kind": .string(kind),
      "truncated": .bool(o["truncated"] == .bool(true)), "path": .string(path),
    ]
    if let title = text(o["title"]) { d["title"] = .string(title) }
    if isStringList(o["columns"]) { d["columns"] = o["columns"] }
    if let rows = array(o["rows"]), rows.allSatisfy({ array($0) != nil }) {
      d["rows"] = .array(
        rows.map { row in
          .array(
            row.array.map { cell in
              switch cell {
              case .string, .number, .bool, .null: return cell
              default: return .null
              }
            })
        })
    }
    if pythonNumber(o["rows_total"]) { d["rows_total"] = o["rows_total"] }
    if let x = text(o["x"]) { d["x"] = .string(x) }
    if isStringList(o["y"]) { d["y"] = o["y"] }
    if let t = text(o["text"]) { d["text"] = .string(t) }
    return .object(d)
  }

  /// Valid displays in index order, one per index.
  static func normalizePythonDisplays(_ value: JSON?) -> [JSON] {
    var byIndex: [Int: JSON] = [:]
    for item in array(value) ?? [] {
      if let display = normalizePythonDisplay(item), let index = display["index"].int,
        byIndex[index] == nil
      {
        byIndex[index] = display
      }
    }
    return byIndex.keys.sorted().compactMap { byIndex[$0] }
  }

  static let approvalDecisions: Set<String> = [
    "allow_once", "allow_for_run", "allow_for_chat", "deny", "stop",
  ]

  private static let engineToolPrefix = "engine."
  static let unreadableEngineWarning =
    "The details of this engine change could not be read. Deny it unless you know what the script is changing."

  private static func normalizeEngineRequest(_ value: JSON?) -> JSON? {
    guard let o = object(value), let function = text(o["function"]), let title = text(o["title"])
    else { return nil }
    let cls = text(o["class"]).flatMap { ["change", "risky", "destructive"].contains($0) ? $0 : nil }
    var items: [JSON] = []
    for item in array(o["items"]) ?? [] {
      guard let fields = object(item) else {
        items.append(.object(["label": .string("(unnamed)"), "new": item]))
        continue
      }
      let label = text(fields["label"]).flatMap {
        $0.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? nil : $0
      }
      var entry: [String: JSON] = ["label": .string(label ?? "(unnamed)")]
      if let old = fields["old"] { entry["old"] = old }
      if let new = fields["new"] { entry["new"] = new }
      if fields["truncated"] == .bool(true) { entry["truncated"] = .bool(true) }
      items.append(.object(entry))
    }
    var request: [String: JSON] = [
      "function": .string(function), "class": .string(cls ?? "risky"), "title": .string(title),
      "items": .array(items),
    ]
    if let parsed = value.flatMap(ComposerEngineRequest.init) {
      if parsed.itemsDropped > 0 { request["items_dropped"] = .number(Double(parsed.itemsDropped)) }
      if !parsed.complete { request["incomplete"] = .bool(true) }
    }
    for key in ["scope", "warning"] {
      if let s = text(o[key]), !s.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
        request[key] = .string(s)
      }
    }
    return .object(request)
  }

  /// `normalizePythonApprovalRequest`: engine changes never read as ordinary tool requests.
  static func normalizePythonApprovalRequest(_ value: JSON?) -> JSON? {
    guard var o = object(value) else { return nil }
    let engine = o.removeValue(forKey: "engine")
    if let person = o["needs_person"], bool(person) == nil { return nil }
    let toolName = text(o["tool_name"]) ?? ""
    if engine != nil || toolName.hasPrefix(engineToolPrefix) {
      let fallback: JSON = .object([
        "function": .string(
          toolName.hasPrefix(engineToolPrefix)
            ? String(toolName.dropFirst(engineToolPrefix.count)) : toolName),
        "class": .string("risky"), "title": .string("change the engine"), "items": .array([]),
        "warning": .string(unreadableEngineWarning),
      ])
      o["engine"] = normalizeEngineRequest(engine) ?? fallback
    }
    guard
      ["request_id", "tool_call_id", "run_id", "call_id", "tool_name", "args_preview", "rule"]
        .allSatisfy({ text(o[$0]) != nil }),
      o["command"] == .null || text(o["command"]) != nil,
      bool(o["editing_tool"]) != nil, pythonNumber(o["created_at_ms"])
    else { return nil }
    return .object(o)
  }

  static func isPythonRunUpdate(_ value: JSON?) -> Bool {
    guard let o = object(value) else { return false }
    switch text(o["kind"]) {
    case "started": return bool(o["background"]) != nil
    case "call_started", "call_finished": return normalizePythonCallRecord(o["record"]) != nil
    case "stdout": return text(o["text"]) != nil
    case "detached": return true
    case "display": return normalizePythonDisplay(o["display"]) != nil
    case "finished": return text(o["status"]) != nil
    default: return false
    }
  }

  /// `isPythonRunSnapshot` after normalizing calls and displays.
  static func normalizePythonRunSnapshot(_ value: JSON) -> JSON? {
    guard var run = object(value) else { return nil }
    if let calls = array(run["calls"]) {
      run["calls"] = .array(calls.compactMap(normalizePythonCallRecord))
    }
    if run["displays"] != nil { run["displays"] = .array(normalizePythonDisplays(run["displays"])) }
    guard text(run["tool_call_id"]) != nil, text(run["run_id"]) != nil,
      ["running", "background"].contains(text(run["status"]) ?? ""),
      pythonNumber(run["started_at_ms"]), array(run["calls"]) != nil,
      text(run["stdout_tail"]) != nil
    else { return nil }
    return .object(run)
  }

  /// Keeps the newest UTF-8 bytes of live stdout without splitting a character.
  static func stdoutTail(_ text: String, limit: Int = 16384) -> String {
    let bytes = Array(text.utf8)
    guard bytes.count > limit else { return text }
    var start = bytes.count - limit
    while start < bytes.count, bytes[start] & 0xC0 == 0x80 { start += 1 }
    return String(decoding: bytes[start...], as: UTF8.self)
  }

  // MARK: - Background agents

  static func isValidBackgroundAgent(_ value: JSON?) -> Bool {
    guard let o = object(value), text(o["kind"]) != nil, text(o["status"]) != nil else {
      return false
    }
    if o["agent_id"] != nil { return text(o["agent_id"]) != nil && text(o["parent_chat_id"]) != nil }
    return text(o["agentId"]) != nil && text(o["parentChatId"]) != nil
  }

  private static let agentCamelKeys: [String: String] = [
    "agentId": "agent_id", "parentChatId": "parent_chat_id", "childChatId": "child_chat_id",
    "stepCount": "step_count", "lastActivity": "last_activity", "targetFiles": "target_files",
    "editedFiles": "edited_files", "diffSummary": "diff_summary",
    "conflictSummary": "conflict_summary", "resultSummary": "result_summary",
    "startedAt": "started_at", "finishedAt": "finished_at", "changeSeq": "change_seq",
    "modelType": "model_type", "currentTool": "current_tool", "goalSummary": "goal_summary",
    "planPresent": "plan_present", "worktreeBranch": "worktree_branch",
    "mergeStatus": "merge_status", "pendingQuestions": "pending_questions",
    "tokensUsed": "tokens_used", "costUsd": "cost_usd",
    "deliverableStatus": "deliverable_status",
  ]

  /// Snake-case roster entry with the defaults of web `normalizeBackgroundAgentSummary`.
  static func normalizeBackgroundAgent(_ value: JSON) -> JSON {
    var o = object(value) ?? [:]
    if o["agent_id"] == nil {
      for (camel, snake) in agentCamelKeys {
        if let v = o.removeValue(forKey: camel) { o[snake] = v }
      }
    }
    if text(o["title"]) == nil { o["title"] = .string("") }
    for key in ["target_files", "edited_files"] where !isStringList(o[key]) { o[key] = .array([]) }
    for key in ["step_count", "change_seq"] {
      let n = number(o[key]).map { max(0, $0.rounded(.down)) } ?? 0
      o[key] = .number(min(n, maxSafe))
    }
    if bool(o["plan_present"]) == nil { o["plan_present"] = .bool(false) }
    return .object(o)
  }

  static func shouldReplaceAgent(_ existing: JSON?, with incoming: JSON) -> Bool {
    guard let existing else { return true }
    let old = number(existing["change_seq"]) ?? 0
    let new = number(incoming["change_seq"]) ?? 0
    if new != old { return new > old }
    let terminal: Set<String> = ["completed", "failed", "cancelled", "interrupted"]
    return terminal.contains(incoming["status"].string ?? "")
      && !terminal.contains(existing["status"].string ?? "")
  }

  // MARK: - Envelope decoding

  private static func isExecMode(_ value: JSON?) -> Bool {
    ["foreground", "background", "service", "interactive"].contains(text(value) ?? "")
  }

  private static func isExecStatus(_ value: JSON?) -> Bool {
    ["starting", "running", "exited", "failed", "killed", "timed_out"].contains(text(value) ?? "")
  }

  /// Web `decodeChatThreadEvent`: identity, frame kind and per-type schema checks.
  static func decode(_ payload: JSON, chatID: String, snapshot: Bool) -> ChatEnvelope? {
    guard var w = object(payload), text(w["chat_id"]) == chatID, let type = text(w["type"]) else {
      return nil
    }
    let isSnapshot = type == "snapshot"
    guard isSnapshot == snapshot, type != "snapshot_chunk", type != "snapshot_end" else {
      return nil
    }
    if isSnapshot {
      guard w["snapshot_chunked"] != .bool(true),
        w["history"] == nil || isHistoryCursor(w["history"]),
        array(w["messages"]) != nil,
        let thread = object(w["thread"]), text(thread["id"]) == chatID,
        text(thread["model"]) != nil,
        object(w["runtime"]) != nil
      else { return nil }
      if var history = object(w["history"]), let usage = history["usage_before"],
        !isUsageTotals(usage)
      {
        history.removeValue(forKey: "usage_before")
        w["history"] = .object(history)
      }
    }
    if type == "messages_truncated", let usage = w["usage_before"], !isUsageTotals(usage) {
      w.removeValue(forKey: "usage_before")
    }
    switch w["seq"] {
    case .string?, .number?: break
    default: return nil
    }
    switch type {
    case "python_run_update":
      if var update = object(w["update"]) {
        let kind = text(update["kind"])
        if kind == "call_started" || kind == "call_finished", let record = update["record"] {
          update["record"] = normalizePythonCallRecord(record) ?? .null
        }
        if kind == "display", let display = update["display"] {
          update["display"] = normalizePythonDisplay(display) ?? .null
        }
        w["update"] = .object(update)
      }
      guard text(w["tool_call_id"]) != nil, text(w["run_id"]) != nil, isPythonRunUpdate(w["update"])
      else { return nil }
    case "python_approval_requested":
      guard let request = normalizePythonApprovalRequest(w["request"]) else { return nil }
      w["request"] = request
    case "python_approval_resolved":
      guard text(w["request_id"]) != nil, approvalDecisions.contains(text(w["decision"]) ?? "")
      else { return nil }
    case "turn_progress_updated":
      let rawSeq: Bool
      switch w["seq"] {
      case .string(let s)?: rawSeq = !s.isEmpty && s.utf8.allSatisfy { (48...57).contains($0) }
      default: rawSeq = wireCount(w["seq"]) != nil
      }
      guard w.count == 4, rawSeq, isTurnProgress(w["turn_progress"]) else { return nil }
    case "snapshot":
      if let id = text(w["engine_instance_id"]),
        id.wholeMatch(
          of: #/[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}/#) != nil
      {
      } else {
        w.removeValue(forKey: "engine_instance_id")
      }
      if !isTurnProgress(w["turn_progress"]) { w.removeValue(forKey: "turn_progress") }
      var runtime = object(w["runtime"]) ?? [:]
      runtime["python_runs"] = .array((array(runtime["python_runs"]) ?? []).compactMap(normalizePythonRunSnapshot))
      runtime["python_approvals"] = .array(
        (array(runtime["python_approvals"]) ?? []).compactMap(normalizePythonApprovalRequest))
      w["runtime"] = .object(runtime)
    default:
      break
    }
    if type == "recovery_updated", w["recovery"] != .null, !isRecoveryRecord(w["recovery"]) {
      return nil
    }
    if type == "snapshot", let recovery = object(w["runtime"])?["recovery"], recovery != .null,
      !isRecoveryRecord(recovery)
    {
      return nil
    }
    if type == "stream_delta", array(w["ops"]) == nil { return nil }
    guard let seq = seq(w["seq"]) else { return nil }
    w["seq"] = .string(String(seq))
    if type == "exec_process_spawned" {
      guard let process = object(w["process"]) else { return nil }
      let id = process["process_id"] ?? process["processId"]
      let preview = process["command_preview"] ?? process["commandPreview"]
      let started = process["started_at"] ?? process["startedAt"]
      guard let pid = text(id), !pid.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
        let commandPreview = text(preview), isExecMode(process["mode"]),
        bool(process["tty"]) != nil, isExecStatus(process["status"]), let startedAt = wireCount(started)
      else { return nil }
      w["process"] = .object([
        "process_id": .string(pid), "command_preview": .string(commandPreview),
        "mode": process["mode"] ?? .null, "tty": process["tty"] ?? .null,
        "status": process["status"] ?? .null, "started_at": .number(Double(startedAt)),
      ])
    }
    var rosterValid = true
    if type == "background_agent_updated" {
      rosterValid = isValidBackgroundAgent(w["agent"])
      if rosterValid, let agent = w["agent"] { w["agent"] = normalizeBackgroundAgent(agent) }
    } else if type == "snapshot" {
      if let agents = w["background_agents"] {
        let list = array(agents) ?? []
        rosterValid = array(agents) != nil && list.allSatisfy { isValidBackgroundAgent($0) }
        w["background_agents"] = .array(rosterValid ? list.map(normalizeBackgroundAgent) : [])
      } else {
        w["background_agents"] = .array([])
      }
    }
    return ChatEnvelope(type: type, seq: seq, fields: w, rosterValid: rosterValid)
  }

  // MARK: - Settings authority

  private static let toolUses: Set<String> = ["quick", "explore", "agent"]
  private static let reasoningEfforts: Set<String> = [
    "none", "minimal", "low", "medium", "high", "xhigh", "max", "persistent", "ultra",
  ]

  static func isToolUse(_ value: JSON?) -> Bool { toolUses.contains(text(value) ?? "") }

  /// Web `isAuthoritativeSettingsThread`: only a complete, well-typed thread confirms settings.
  static func isAuthoritativeSettingsThread(_ value: JSON, chatID: String) -> Bool {
    guard let t = object(value), text(t["id"]) == chatID, text(t["model"]) != nil,
      isToolUse(t["tool_use"]),
      absentOr(t["boost_reasoning"], { bool($0) != nil }),
      bool(t["include_project_info"]) != nil, bool(t["auto_approve_editing_tools"]) != nil,
      bool(t["auto_approve_dangerous_commands"]) != nil
    else { return false }
    let finite = [
      "temperature", "frequency_penalty", "thinking_budget", "max_tokens", "context_tokens_cap",
      "auto_compression_cap",
    ]
    let flags = ["parallel_tool_calls", "auto_enrichment_enabled", "auto_compact_enabled"]
    return finite.allSatisfy({ nullOr(t[$0]) { number($0) != nil } })
      && flags.allSatisfy({ nullOr(t[$0]) { bool($0) != nil } })
      && nullOr(t["reasoning_effort"], { reasoningEfforts.contains(text($0) ?? "") })
      && nullOr(t["worktree"], { object($0) != nil })
      && nullOr(t["recovery_policy"], { object($0) != nil })
  }

  // MARK: - Messages

  private static func isToolJobReceipt(_ value: JSON) -> Bool {
    guard let o = object(value) else { return false }
    for key in ["job_id", "chat_id", "tool_name", "tool_call_id", "turn_id"] {
      guard nonEmpty(o[key]) != nil else { return false }
    }
    for key in ["result_url", "cancel_url"] where o[key] != nil {
      guard nonEmpty(o[key]) != nil else { return false }
    }
    guard let model = text(o["model"]), !model.isEmpty || text(o["tool_name"]) == "review_readiness"
    else { return false }
    return text(o["status"]) != nil
  }

  /// Web reducer `normalizeMessage`: flattened wire extras are lifted into `extra`.
  static func normalizeMessage(_ message: JSON) -> JSON {
    guard var o = object(message) else { return message }
    let role = text(o["role"])
    if let job = o.removeValue(forKey: "tool_job") {
      var extra = object(o["extra"]) ?? [:]
      if isToolJobReceipt(job) { extra["tool_job"] = job }
      o["extra"] = .object(extra)
    }
    if o["python"] != nil, role != "tool", o["tool_job_result"] == nil {
      o.removeValue(forKey: "python")
    }
    var lift = ["tool_job_result", "delivery"].filter { o[$0] != nil }
    if role == "user", o["history_edit_request_id"] != nil { lift.append("history_edit_request_id") }
    if role == "plain_text", o["goal_completion"] != nil { lift.append("goal_completion") }
    if o["python"] != nil { lift.append("python") }
    if !lift.isEmpty {
      var extra: [String: JSON] = [:]
      for key in lift { if let value = o.removeValue(forKey: key) { extra[key] = value } }
      for (key, value) in object(o["extra"]) ?? [:] { extra[key] = value }
      o["extra"] = .object(extra)
    }
    if role == "assistant" || role == "user", let review = o.removeValue(forKey: "review") {
      var extra = object(o["extra"]) ?? [:]
      extra["review"] = review
      o["extra"] = .object(extra)
    }
    if role == "diff", let content = text(o["content"]),
      let parsed = try? JSONDecoder().decode(JSON.self, from: Data(content.utf8)),
      case .array = parsed
    {
      o["content"] = parsed
    }
    return .object(o)
  }

  /// Web `applyDeltaOps`: chunks accumulate first, then apply once.
  static func applyDeltaOps(_ message: JSON, _ ops: [JSON]) -> JSON {
    guard !ops.isEmpty, var o = object(message) else { return message }
    var content = ""
    var hasContent = false
    var reasoning = ""
    var hasReasoning = false
    var replacement: String?
    var citations: [JSON] = []
    var blocks: [JSON] = []
    var toolCalls: JSON?
    var thinking: JSON?
    var usage: JSON?
    var extra: [String: JSON]?
    for op in ops {
      guard let f = object(op) else { continue }
      switch text(f["op"]) {
      case "append_content":
        content += text(f["text"]) ?? ""
        hasContent = true
      case "append_reasoning":
        reasoning += text(f["text"]) ?? ""
        hasReasoning = true
      case "set_reasoning":
        replacement = text(f["text"]) ?? ""
        reasoning = ""
        hasReasoning = false
      case "set_tool_calls":
        if let value = f["tool_calls"] { toolCalls = value }
      case "set_thinking_blocks":
        if let value = f["blocks"] { thinking = value }
      case "add_citation":
        citations.append(f["citation"] ?? .null)
      case "add_server_content_block":
        blocks.append(f["block"] ?? .null)
      case "set_usage":
        if let value = f["usage"] { usage = value }
      case "merge_extra":
        var merged = extra ?? [:]
        for (key, value) in object(f["extra"]) ?? [:] { merged[key] = value }
        extra = merged
      default:
        break
      }
    }
    if hasContent { o["content"] = .string((text(o["content"]) ?? "") + content) }
    if let replacement {
      o["reasoning_content"] = .string(replacement + reasoning)
    } else if hasReasoning {
      o["reasoning_content"] = .string((text(o["reasoning_content"]) ?? "") + reasoning)
    }
    if let toolCalls { o["tool_calls"] = toolCalls }
    if let thinking { o["thinking_blocks"] = thinking }
    if !citations.isEmpty { o["citations"] = .array((array(o["citations"]) ?? []) + citations) }
    if !blocks.isEmpty {
      o["server_content_blocks"] = .array((array(o["server_content_blocks"]) ?? []) + blocks)
    }
    if let usage { o["usage"] = usage }
    if let extra {
      var merged = object(o["extra"]) ?? [:]
      for (key, value) in extra { merged[key] = value }
      o["extra"] = .object(merged)
    }
    return .object(o)
  }

  /// Web `mergeUsages` (plus summed `metering_usd` when any usage carries it).
  static func mergeUsages(_ usages: [JSON]) -> JSON {
    let valid = usages.compactMap { object($0) }
    guard !valid.isEmpty else { return .null }
    func value(_ o: [String: JSON], _ key: String, _ fallback: String? = nil) -> Double {
      if let n = number(o[key]) { return n }
      if let fallback, let n = number(o[fallback]) { return n }
      return 0
    }
    func merge(_ a: [String: Double]?, _ b: [String: JSON]?, _ keys: [String]) -> [String: Double]? {
      guard let b else { return a }
      let incoming = Dictionary(uniqueKeysWithValues: keys.map { ($0, value(b, $0)) })
      guard let a else { return incoming }
      return Dictionary(uniqueKeysWithValues: keys.map { ($0, (a[$0] ?? 0) + (incoming[$0] ?? 0)) })
    }
    let completionKeys = [
      "accepted_prediction_tokens", "audio_tokens", "reasoning_tokens",
      "rejected_prediction_tokens",
    ]
    let promptKeys = ["audio_tokens", "cached_tokens"]
    var totals: [String: Double] = [:]
    var completion: [String: Double]?
    var prompt: [String: Double]?
    var metering: [String: Double]?
    for usage in valid {
      totals["completion_tokens", default: 0] += value(usage, "completion_tokens")
      totals["prompt_tokens", default: 0] += value(usage, "prompt_tokens")
      totals["total_tokens", default: 0] += value(usage, "total_tokens")
      totals["cache_creation_input_tokens", default: 0] +=
        value(usage, "cache_creation_input_tokens", "cache_creation_tokens")
      totals["cache_read_input_tokens", default: 0] +=
        value(usage, "cache_read_input_tokens", "cache_read_tokens")
      completion = merge(completion, object(usage["completion_tokens_details"]), completionKeys)
      prompt = merge(prompt, object(usage["prompt_tokens_details"]), promptKeys)
      metering = merge(metering, object(usage["metering_usd"]), ["prompt_usd", "generated_usd", "total_usd"])
    }
    var result = totals.mapValues { JSON.number($0) }
    result["completion_tokens_details"] = completion.map { .object($0.mapValues { .number($0) }) } ?? .null
    result["prompt_tokens_details"] = prompt.map { .object($0.mapValues { .number($0) }) } ?? .null
    if let metering { result["metering_usd"] = .object(metering.mapValues { .number($0) }) }
    return .object(result)
  }

  // MARK: - Requests and receipts

  /// Web `buildMessageContent`: plain text, or a text part followed by image parts.
  static func messageContent(_ text: String, images: [String]) -> JSON {
    let parts = images.map {
      JSON.object(["type": .string("image_url"), "image_url": .object(["url": .string($0)])])
    }
    if parts.isEmpty { return .string(text) }
    if text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty { return .array(parts) }
    return .array([.object(["type": .string("text"), "text": .string(text)])] + parts)
  }

  static func isEmptyContent(_ content: JSON) -> Bool {
    switch content {
    case .string(let s): return s.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    case .array(let a): return a.isEmpty
    default: return true
    }
  }

  static func requestID() -> String { UUID().uuidString.lowercased() }

  /// A validated `GET …/history` page.
  struct Page {
    let start: Int
    let messages: [JSON]
    let usageBefore: JSON
  }

  static func page(_ value: JSON, before: Int, revision: String) -> Page? {
    guard isHistoryCursor(value), let o = object(value), let rows = array(o["messages"]),
      text(o["revision"]) == revision, let start = count(o["start"]), start < before,
      before - start == rows.count
    else { return nil }
    return Page(
      start: start, messages: rows,
      usageBefore: isUsageTotals(o["usage_before"]) ? o["usage_before"] ?? .null : .null)
  }

  /// `readOpenReceipt`: the engine must echo the request and a revision of its incarnation.
  static func isOpenReceipt(_ value: JSON, requestID: String) -> Bool {
    guard let o = object(value), text(o["client_request_id"]) == requestID,
      ["created", "existing"].contains(text(o["status"]) ?? ""),
      isSettingsRevision(o["settings_revision"]), let revision = text(o["settings_revision"]),
      let incarnation = text(o["incarnation"]),
      incarnation.wholeMatch(of: #/[0-9a-f]{32}/#) != nil
    else { return false }
    return revision.hasPrefix(incarnation + ".")
  }

  /// `sendCapturedUserMessage` receipt check (HTTP status is checked by the client).
  static func isQueuedReceipt(_ value: JSON, requestID: String) -> Bool {
    guard let o = object(value), text(o["client_request_id"]) == requestID,
      ["queued", "duplicate"].contains(text(o["status"]) ?? "")
    else { return false }
    return o["disposition"] == nil || text(o["disposition"]) != nil
  }

  /// Keys the store adds to published rows; removed before identity comparisons.
  static let projectionKeys = ["_index", "_id", "_streaming"]
  static let callProjectionKeys = ["live_python", "pending_approval", "python_approvals"]

  /// The compact row as the engine sent it, without store projections.
  static func wireRow(_ message: JSON) -> JSON {
    guard var o = object(message) else { return message }
    for key in projectionKeys { o.removeValue(forKey: key) }
    if let calls = array(o["tool_calls"]) {
      o["tool_calls"] = .array(
        calls.map { call in
          guard var c = object(call) else { return call }
          for key in callProjectionKeys { c.removeValue(forKey: key) }
          return .object(c)
        })
    }
    return .object(o)
  }
}
