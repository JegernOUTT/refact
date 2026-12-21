import Foundation

// Display items: a port of gui/src/components/ChatContent/ChatContentDisplayItems.ts.
// Tool results attach to their calls, read-tool context files and edit diffs attach to the
// owning assistant row, folded process/agent completion events attach to the call that
// started them, and hidden rows (plan, review comments, answered question replies,
// activate_skill-only and empty assistant rows) never render.

/// Parsed tool arguments, reused while the raw string is unchanged so streaming deltas
/// do not re-decode every earlier call.
final class TranscriptArgsCache {
  private var entries: [String: (raw: String, parsed: JSON)] = [:]
  private var used = Set<String>()

  func parse(_ raw: String, key: String) -> JSON {
    used.insert(key)
    if let hit = entries[key], hit.raw == raw { return hit.parsed }
    let parsed = TranscriptWire.parseArgs(raw)
    entries[key] = (raw, parsed)
    return parsed
  }

  /// Drops entries the last build did not read, so the cache tracks the loaded window.
  func sweep() {
    if entries.count > used.count { entries = entries.filter { used.contains($0.key) } }
    used.removeAll(keepingCapacity: true)
  }

  var count: Int { entries.count }
}

/// One tool call (client or server-executed), normalized once per projection.
struct TranscriptCall: Equatable, Identifiable {
  let id: String
  let callID: String?
  let rawName: String
  let tool: String
  let arguments: String
  let args: JSON
  let json: JSON
  let server: Bool

  init(_ json: JSON, position: Int, owner: String, server: Bool, cache: TranscriptArgsCache? = nil) {
    let callID = json["id"].txNonBlank
    let id = callID ?? "\(owner)#\(server ? "s" : "c")\(position)"
    let arguments = json["function"]["arguments"].string ?? ""
    self.id = id
    self.callID = callID
    self.rawName = json["function"]["name"].string ?? ""
    self.tool = TranscriptToolNames.normalize(json["function"]["name"].string)
    self.arguments = arguments
    self.args = cache?.parse(arguments, key: id) ?? TranscriptWire.parseArgs(arguments)
    self.json = json
    self.server = server
  }

  var startedAt: Double? { json["started_at_ms"].double }
  var completedAt: Double? { json["completed_at_ms"].double }
  /// Live Python run the chat store attached from the event bus.
  var livePython: JSON { json["live_python"] }
  /// Pending tool confirmation (runtime.pause_reasons entry) for this call.
  var pendingApproval: JSON { json["pending_approval"] }
  /// Pending Python approval requests (runtime.python_approvals) for this call.
  var pythonApprovals: [JSON] { json["python_approvals"].array }
  var needsApproval: Bool { pendingApproval.txIsObject || !pythonApprovals.isEmpty }
}

struct TranscriptAssistantView: Equatable {
  var reasoning = false
  var prose = false
  var sources = false
  var footer = false
  var activeTools = false
  var calls: [TranscriptCall] = []
}

/// Normalized event metadata (web `normalizeEventMessageMetadata`).
struct TranscriptEvent: Equatable {
  let subkind: String
  let source: String
  let payload: JSON
  let text: String

  init?(_ message: JSON) {
    guard message["role"].string == "event" else { return nil }
    let backend: JSON = message["extra"]["event"].txIsObject
      ? message["extra"]["event"] : (message["event"].txIsObject ? message["event"] : .null)
    guard let subkind = backend["subkind"].string ?? message["subkind"].string,
      !subkind.isEmpty
    else { return nil }
    self.subkind = subkind
    self.source = backend["source"].string ?? message["source"].string ?? ""
    let payload = backend["payload"]
    self.payload = payload == .null ? message["payload"] : payload
    self.text = TranscriptWire.text(message["content"])
  }
}

enum TranscriptItemKind: String, Equatable {
  case user, assistant, contextFiles, diffGroup, system, plainText, error, skillActivated,
    skillReport, summarization, event, toolJobResult, deferred
}

struct TranscriptItem: Equatable, Identifiable {
  var kind: TranscriptItemKind
  var key: String
  /// Position of the head message in the `messages` array given to the transcript.
  var index: Int
  var message: JSON
  var calls: [TranscriptCall] = []
  var view: TranscriptAssistantView?
  var streaming = false
  var results: [String: JSON] = [:]
  var diffsByCall: [String: [JSON]] = [:]
  var filesByCall: [String: [JSON]] = [:]
  var foldedByCall: [String: JSON] = [:]
  /// ask_questions answers: the hidden `[QA:<call>]` reply text by call id.
  var answers: [String: String] = [:]
  /// error: the grouped error rows; diffGroup: diff messages; contextFiles: file entries.
  var parts: [JSON] = []
  var text = ""
  var name = ""
  /// user: last genuine user message; plainText: goal completion report.
  var flag = false
  var voiceSpeaker: String?
  var origin: String?
  var event: TranscriptEvent?
  var id: String { key }

  var role: String { message["role"].string ?? "" }
  var content: String? { message["content"].string }
  var serverCalls: [TranscriptCall] { calls.filter(\.server) }
  var clientCalls: [TranscriptCall] { calls.filter { !$0.server } }
  /// Calls this row renders: its split view, or every call.
  var visibleCalls: [TranscriptCall] { view?.calls ?? calls }
}

enum TranscriptSets {
  static let read: Set<String> = [
    "cat", "tree", "glob", "search_pattern", "search_symbol_definition", "web", "web_search",
    "knowledge", "search_trajectories", "get_trajectory_context", "t_cat", "t_tree", "t_glob",
    "t_search_pattern", "t_search_symbol_definition", "t_web", "t_web_search", "t_knowledge",
    "t_hist_search", "t_hist_get",
  ]
  static let edit: Set<String> = [
    "create_textdoc", "update_textdoc", "replace_textdoc", "update_textdoc_regex",
    "update_textdoc_by_lines", "update_textdoc_anchored", "apply_patch", "undo_textdoc", "rm",
    "t_write", "t_patch", "t_patch_re", "t_patch_ln", "t_patch_at", "t_undo", "t_rm",
  ]
}

enum TranscriptAssistant {
  static func calls(_ message: JSON, owner: String, cache: TranscriptArgsCache? = nil) -> [TranscriptCall] {
    let server = message["server_executed_tools"].array.enumerated().map {
      TranscriptCall($0.element, position: $0.offset, owner: owner, server: true, cache: cache)
    }
    let client = message["tool_calls"].array.enumerated().map {
      TranscriptCall($0.element, position: $0.offset, owner: owner, server: false, cache: cache)
    }
    return server + client
  }

  static func hasThinkingText(_ message: JSON) -> Bool {
    message["thinking_blocks"].array.contains { block in
      block["thinking"].txNonBlank != nil
        || block["summary"].array.contains {
          $0["type"].string == "summary_text" && $0["text"].txNonBlank != nil
        }
    }
  }

  static func reasoningText(_ message: JSON) -> String {
    if let text = message["reasoning_content"].txNonBlank { return text }
    var parts: [String] = []
    for block in message["thinking_blocks"].array {
      if let text = block["thinking"].txNonBlank { parts.append(text) }
      for entry in block["summary"].array where entry["type"].string == "summary_text" {
        if let text = entry["text"].txNonBlank { parts.append(text) }
      }
    }
    return parts.joined(separator: "\n\n")
  }

  static func hasReasoning(_ message: JSON) -> Bool {
    message["reasoning_content"].txNonBlank != nil || hasThinkingText(message)
      || !message["server_content_blocks"].array.isEmpty
  }

  static func compression(_ message: JSON) -> JSON {
    let nested = message["extra"]["compression"]
    if nested["kind"].string == "llm_segment_summary" { return nested }
    let direct = message["compression"]
    return direct["kind"].string == "llm_segment_summary" ? direct : .null
  }

  static func isCompressed(_ message: JSON) -> Bool {
    message["role"].string == "assistant" && compression(message) != .null
  }

  static func isInterrupted(_ message: JSON) -> Bool {
    message.txWire("interrupted").bool == true || message.txWire("_ui_only").bool == true
  }

  static func hasIssue(_ message: JSON) -> Bool {
    isInterrupted(message) || ["abort", "error"].contains(message["finish_reason"].string ?? "")
  }

  /// Web `assistantDisplayClass`: compressed, hidden activate_skill-only, empty, normal.
  static func displayClass(_ message: JSON) -> String {
    if isCompressed(message) { return "compressed" }
    let visible = message["content"].txNonBlank != nil
    let calls = message["tool_calls"].array
    if !calls.isEmpty, !visible,
      calls.allSatisfy({ TranscriptToolNames.normalize($0["function"]["name"].string) == "activate_skill" })
    {
      return "hidden_activate_skill_only"
    }
    if !visible, message["reasoning_content"].txNonBlank == nil, !hasThinkingText(message),
      calls.isEmpty, message["server_executed_tools"].array.isEmpty,
      message["server_content_blocks"].array.isEmpty, message["citations"].array.isEmpty
    {
      return "empty"
    }
    return "normal"
  }
}

enum TranscriptBuilder {
  static let buddyPulseCallID = "buddy_project_memory_pulse"

  /// Stable row key (web `getMessageKey`). The fallback uses the absolute `_index` the
  /// chat store stamps, so keys survive prepending older pages.
  static func key(_ message: JSON, _ position: Int) -> String {
    if let id = message["message_id"].string, !id.isEmpty { return id }
    let index = message["_index"].txSafeInt ?? position
    let role = message["role"].string ?? "message"
    if let callID = message["tool_call_id"].string, !callID.isEmpty {
      return "\(role)-\(callID)-\(index)"
    }
    return "\(role)-\(index)"
  }

  static func isDeferred(_ message: JSON) -> Bool {
    message.txWire("deferred_output").bool == true || message.txWire("deferred_history_row").bool == true
  }

  static func isToolJobResult(_ message: JSON) -> Bool {
    let meta = message.txWire("tool_job_result")
    let delivery = message.txWire("delivery")
    return meta["actor"].string == "tool_completion" && meta["job_id"].txNonBlank != nil
      && meta["tool_name"].txNonBlank != nil && delivery["source"].string == "tool_job.completed"
  }

  static func isContextFiles(_ message: JSON) -> Bool {
    if message["role"].string != "context_file" { return false }
    if case .array = message["content"] { return true }
    return false
  }

  static func contextFilesRenderNothing(_ message: JSON) -> Bool {
    if message["tool_call_id"].string == buddyPulseCallID {
      return !message.txWire("buddy_pulse_payload").txIsObject
    }
    return message["content"].array.isEmpty
  }

  // MARK: Hidden question replies

  /// Web `computeHiddenQaMessageIndices`: the user reply that answers an ask_questions call
  /// (after its tool result) is hidden and shown inside the question card. Index → call id.
  static func questionReplies(_ messages: [JSON]) -> [Int: String] {
    var asks: [(id: String, index: Int)] = []
    for (index, message) in messages.enumerated() where message["role"].string == "assistant" {
      for call in message["tool_calls"].array
      where TranscriptToolNames.normalize(call["function"]["name"].string) == "ask_questions" {
        if let id = call["id"].txNonBlank { asks.append((id, index)) }
      }
    }
    var hidden: [Int: String] = [:]
    for (id, owner) in asks {
      var found = false
      var position = owner + 1
      while position < messages.count {
        let message = messages[position]
        if message["role"].string == "tool", message["tool_call_id"].string == id {
          found = true
        } else if found, message["role"].string == "user" {
          if isQuestionAnswer(TranscriptWire.firstText(message["content"]), callID: id) {
            hidden[position] = id
          }
          break
        }
        position += 1
      }
    }
    return hidden
  }

  static func isQuestionAnswer(_ text: String, callID: String) -> Bool {
    if text.hasPrefix("[QA:\(callID)]") { return true }
    let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
    guard trimmed.hasPrefix("{"),
      let parsed = try? JSONDecoder().decode(JSON.self, from: Data(trimmed.utf8))
    else { return false }
    return parsed["type"].string == "ask_questions_answer" && parsed["tool_call_id"].string == callID
  }

  // MARK: Folded completion events (web foldedEventIndex.ts)

  struct Folded: Equatable {
    var indices = Set<Int>()
    var byCall: [String: JSON] = [:]
  }

  static func processStart(_ tool: String, _ args: JSON) -> Bool {
    if tool == "process_start" { return true }
    if tool == "shell" { return truthy(args["run_in_background"]) }
    if tool == "shell_service" {
      let action = args["action"].string?.trimmingCharacters(in: .whitespaces).lowercased() ?? ""
      return ["start", "restart"].contains(action)
    }
    return false
  }

  static func truthy(_ value: JSON) -> Bool {
    if value.bool == true { return true }
    if let text = value.string?.trimmingCharacters(in: .whitespaces).lowercased() {
      return ["true", "1", "yes", "on"].contains(text)
    }
    return value.double == 1
  }

  static let agentStatuses: Set<String> = [
    "queued", "running", "waiting_for_approval", "completed", "failed", "cancelled", "interrupted",
  ]

  static func folded(_ messages: [JSON], cache: TranscriptArgsCache? = nil) -> Folded {
    var kinds: [String: String] = [:]
    var byProcess: [String: String] = [:]
    var byAgent: [String: String] = [:]
    for message in messages {
      let role = message["role"].string
      if role == "assistant" {
        guard !TranscriptAssistant.isCompressed(message) else { continue }
        for call in message["tool_calls"].array {
          guard let id = call["id"].txNonBlank else { continue }
          let tool = TranscriptToolNames.normalize(call["function"]["name"].string)
          if tool == "subagent" {
            kinds[id] = "agent"
            continue
          }
          guard ["process_start", "shell", "shell_service"].contains(tool) else { continue }
          let raw = call["function"]["arguments"].string ?? ""
          let args = cache?.parse(raw, key: id) ?? TranscriptWire.parseArgs(raw)
          if processStart(tool, args) {
            kinds[id] = "process"
          } else if tool == "shell" {
            kinds[id] = "structured"
          }
        }
      } else if role == "tool", let id = message["tool_call_id"].txNonBlank, let kind = kinds[id] {
        if kind == "agent" {
          let agent = message.txWire("background_agent_id").txNonBlank
          if let agent, byAgent[agent] == nil { byAgent[agent] = id }
          continue
        }
        let process = message.txWire("exec")["process_id"].txNonBlank
          ?? (kind == "process" ? startHeaderProcessID(message["content"]) : nil)
        if let process, byProcess[process] == nil { byProcess[process] = id }
      }
    }
    if byProcess.isEmpty, !kinds.values.contains("agent") { return Folded() }
    var result = Folded()
    for (index, message) in messages.enumerated() {
      guard let event = TranscriptEvent(message) else { continue }
      if event.subkind == "process_completed", let process = event.payload["process_id"].txNonBlank,
        let call = byProcess[process]
      {
        result.indices.insert(index)
        result.byCall[call] = message
        continue
      }
      guard event.source == "agents.spawn",
        agentStatuses.contains(event.payload["status"].string ?? "")
      else { continue }
      let parent = event.payload["parent_tool_call_id"].txNonBlank
      let call = parent.flatMap { kinds[$0] == "agent" ? $0 : nil }
        ?? event.payload["agent_id"].txNonBlank.flatMap { byAgent[$0] }
      if let call {
        result.indices.insert(index)
        result.byCall[call] = message
      }
    }
    return result
  }

  /// `process_id: …` from the plain-text header a process start returns.
  static func startHeaderProcessID(_ content: JSON) -> String? {
    guard let text = content.string else { return nil }
    for line in text.split(separator: "\n", maxSplits: 12, omittingEmptySubsequences: true).prefix(12) {
      let parts = line.split(separator: ":", maxSplits: 1)
      guard parts.count == 2 else { continue }
      let name = parts[0].trimmingCharacters(in: .whitespaces).lowercased()
      if name == "process_id" || name == "process id" {
        let value = parts[1].trimmingCharacters(in: .whitespaces)
        return value.isEmpty ? nil : value
      }
    }
    return nil
  }

  // MARK: Compression pairing

  static func reportPairsWith(_ report: JSON, _ assistant: JSON) -> Bool {
    guard report["role"].string == "compression_report" else { return false }
    let meta = report.txWire("compression_report")
    guard meta["compression_kind"].string == "llm_segment_summary" else { return false }
    let summary = TranscriptAssistant.compression(assistant)
    guard summary != .null else { return false }
    if let left = meta["source_hash"].txNonBlank, let right = summary["source_hash"].txNonBlank {
      return left == right
    }
    let left = meta["source_message_ids"].array.compactMap(\.string)
    let right = summary["source_message_ids"].array.compactMap(\.string)
    return !left.isEmpty && left.count == meta["source_message_ids"].array.count && left == right
      && !left.contains("")
  }

  static func pairedWithReport(_ messages: [JSON], _ index: Int) -> Bool {
    index > 0 && TranscriptAssistant.isCompressed(messages[index])
      && reportPairsWith(messages[index - 1], messages[index])
  }

  static func isCompressionFailure(_ event: TranscriptEvent) -> Bool {
    event.subkind == "system_notice" && event.source == "chat.summarizer"
      && event.text.hasPrefix("Context compression failed:")
  }

  // MARK: Build

  static func build(_ messages: [JSON], cache: TranscriptArgsCache? = nil) -> [TranscriptItem] {
    guard !messages.isEmpty else { return [] }
    let replies = questionReplies(messages)
    var answers: [String: String] = [:]
    for (index, callID) in replies { answers[callID] = TranscriptWire.firstText(messages[index]["content"]) }
    let hidden = Set(replies.keys)
    let folded = folded(messages, cache: cache)
    var results: [String: JSON] = [:]
    for (index, message) in messages.enumerated() where message["role"].string == "tool" {
      if let id = message["tool_call_id"].txNonBlank {
        results[id] = TranscriptDetails.request(message, position: index)
      }
    }
    var lastUser = -1
    for index in messages.indices.reversed()
    where messages[index]["role"].string == "user" && !hidden.contains(index)
      && !TranscriptGrouping.isPlannerDelivery(messages[index])
    {
      lastUser = index
      break
    }
    var items: [TranscriptItem] = []
    var i = 0
    while i < messages.count {
      let head = messages[i]
      let role = head["role"].string ?? ""
      defer { i += 1 }
      if isToolJobResult(head) {
        items.append(TranscriptItem(kind: .toolJobResult, key: key(head, i), index: i, message: head))
        continue
      }
      if role == "tool" { continue }
      if isDeferred(head) {
        var item = TranscriptItem(kind: .deferred, key: key(head, i), index: i, message: head)
        for call in head["tool_calls"].array {
          if let id = call["id"].txNonBlank, let result = results[id] { item.results[id] = result }
        }
        items.append(item)
        continue
      }
      if pairedWithReport(messages, i) { continue }
      if let event = TranscriptEvent(head), isCompressionFailure(event) {
        items.append(
          TranscriptItem(kind: .error, key: key(head, i), index: i, message: head, parts: [head]))
        continue
      }
      if TranscriptAssistant.isCompressed(head) {
        var item = TranscriptItem(kind: .summarization, key: key(head, i), index: i, message: head)
        item.text = TranscriptWire.text(head["content"])
        items.append(item)
        continue
      }
      if role == "compression_report" {
        var item = TranscriptItem(kind: .summarization, key: key(head, i), index: i, message: head)
        item.text = TranscriptWire.text(head["content"])
        if i + 1 < messages.count, reportPairsWith(head, messages[i + 1]),
          let paired = messages[i + 1]["content"].txNonBlank
        {
          item.name = paired
        }
        items.append(item)
        continue
      }
      if role == "plan" { continue }
      if let event = TranscriptEvent(head) {
        if event.subkind == "mode_switch" { continue }
        if event.source == "review.comment" || folded.indices.contains(i) { continue }
        if event.source == "skill.activation", event.subkind == "system_notice" {
          let origin = event.payload["origin"].string
          if let id = event.payload["id"].txNonBlank, origin == "slash" || origin == "model" {
            var item = TranscriptItem(kind: .skillActivated, key: key(head, i), index: i, message: head)
            item.name = id
            item.origin = origin
            items.append(item)
          }
          continue
        }
        if TranscriptWire.isBlank(.string(event.text)), !head["content"].array.contains(where: {
          ($0["m_type"].string ?? "text") != "text"
        }), !event.payload.txHasPayload {
          continue
        }
        var item = TranscriptItem(kind: .event, key: key(head, i), index: i, message: head)
        item.event = event
        items.append(item)
        continue
      }
      if role == "event" { continue }
      if role == "error" {
        var errors = [head]
        var next = i + 1
        while next < messages.count, messages[next]["role"].string == "error",
          !isDeferred(messages[next])
        {
          errors.append(messages[next])
          next += 1
        }
        items.append(
          TranscriptItem(kind: .error, key: key(head, i), index: i, message: head, parts: errors))
        i = next - 1
        continue
      }
      if role == "plain_text" {
        if head.txWire("_ui_only").bool == true, let speaker = head.txWire("voice_speaker").string,
          ["user", "assistant"].contains(speaker), let spoken = head.txWire("voice_transcript").txNonBlank {
          var item = TranscriptItem(kind: .plainText, key: key(head, i), index: i, message: head)
          item.voiceSpeaker = speaker
          item.text = spoken
          items.append(item)
          continue
        }
        let text = head["content"].string ?? ""
        if text.hasPrefix("## Skill Report:") {
          var item = TranscriptItem(kind: .skillReport, key: key(head, i), index: i, message: head)
          let body = text.dropFirst("## Skill Report:".count)
          if let newline = body.firstIndex(of: "\n") {
            item.name = body[..<newline].trimmingCharacters(in: .whitespaces)
            item.text = body[body.index(after: newline)...].trimmingCharacters(
              in: .whitespacesAndNewlines)
          } else {
            item.name = body.trimmingCharacters(in: .whitespaces)
          }
          items.append(item)
          continue
        }
        if TranscriptWire.isBlank(head["content"]) { continue }
        var item = TranscriptItem(kind: .plainText, key: key(head, i), index: i, message: head)
        item.text = text
        item.flag = head.txWire("goal_completion").bool == true
        items.append(item)
        continue
      }
      if role == "assistant" {
        let kind = TranscriptAssistant.displayClass(head)
        if kind == "hidden_activate_skill_only" || kind == "empty" { continue }
        let owner = key(head, i)
        let calls = TranscriptAssistant.calls(head, owner: owner, cache: cache)
        let client = calls.filter { !$0.server }
        let readIDs = client.filter { TranscriptSets.read.contains($0.tool) }.compactMap(\.callID)
        let editIDs = Set(
          client.filter { $0.tool == "python" || TranscriptSets.edit.contains($0.tool) }
            .compactMap(\.callID))
        var item = TranscriptItem(kind: .assistant, key: owner, index: i, message: head)
        item.calls = calls
        item.streaming = head["_streaming"].bool == true
        for call in calls {
          guard let id = call.callID else { continue }
          if let result = results[id] { item.results[id] = result }
          if let event = folded.byCall[id] { item.foldedByCall[id] = event }
          if let answer = answers[id] { item.answers[id] = answer }
        }
        var after: [TranscriptItem] = []
        var diffs: [JSON] = []
        var diffStart: Int?
        var next = i + 1
        scan: while next < messages.count {
          let message = messages[next]
          if isToolJobResult(message) { break }
          switch message["role"].string {
          case "tool":
            next += 1
            continue scan
          default:
            break
          }
          if isDeferred(message) { break }
          if isContextFiles(message) {
            let callID = message["tool_call_id"].string ?? ""
            if callID == "knowledge_enrichment" || callID == "project_context" { break }
            let target = !callID.isEmpty && readIDs.contains(callID)
              ? callID : (callID.isEmpty ? readIDs.last : nil)
            if let target {
              item.filesByCall[target, default: []] += message["content"].array
            } else if !contextFilesRenderNothing(message) {
              after.append(
                TranscriptItem(
                  kind: .contextFiles, key: key(message, next), index: next, message: message,
                  parts: message["content"].array))
            }
            next += 1
            continue
          }
          if message["role"].string == "diff" {
            if let callID = message["tool_call_id"].txNonBlank, editIDs.contains(callID) {
              item.diffsByCall[callID, default: []] += message["content"].array
            } else {
              if diffStart == nil { diffStart = next }
              diffs.append(message)
            }
            next += 1
            continue
          }
          break
        }
        items.append(item)
        items.append(contentsOf: after)
        if diffs.contains(where: { !$0["content"].array.isEmpty }) {
          items.append(
            TranscriptItem(
              kind: .diffGroup, key: "diffs-\(owner)", index: diffStart ?? i, message: diffs[0],
              parts: diffs))
        }
        i = next - 1
        continue
      }
      if role == "user", TranscriptGrouping.isPlannerDelivery(head) {
        var event = head
        event["role"] = .string("event")
        event["subkind"] = .string("system_notice")
        event["source"] = head.txWire("delivery")["source"]
        var item = TranscriptItem(kind: .event, key: key(head, i), index: i, message: head)
        item.event = TranscriptEvent(event)
        items.append(item)
        continue
      }
      if role == "user" {
        let content = head["content"]
        let empty = content.string.map { $0.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty }
          ?? content.array.isEmpty
        if hidden.contains(i) || empty { continue }
        var item = TranscriptItem(kind: .user, key: key(head, i), index: i, message: head)
        item.flag = i == lastUser
        items.append(item)
        continue
      }
      if role == "cd_instruction", let text = head["content"].string {
        if let parsed = skillActivated(text) {
          var item = TranscriptItem(kind: .skillActivated, key: key(head, i), index: i, message: head)
          item.name = parsed.name
          item.text = parsed.body
          items.append(item)
        }
        continue
      }
      if role == "summarization" {
        var item = TranscriptItem(kind: .summarization, key: key(head, i), index: i, message: head)
        item.text = TranscriptWire.text(head["content"])
        items.append(item)
        continue
      }
      if isContextFiles(head) {
        if contextFilesRenderNothing(head) { continue }
        items.append(
          TranscriptItem(
            kind: .contextFiles, key: key(head, i), index: i, message: head,
            parts: head["content"].array))
        continue
      }
      if role == "system" {
        if TranscriptWire.isBlank(head["content"]) { continue }
        var item = TranscriptItem(kind: .system, key: key(head, i), index: i, message: head)
        item.text = head["content"].string ?? ""
        items.append(item)
        continue
      }
      if role == "diff" {
        var diffs = [head]
        var next = i + 1
        while next < messages.count {
          let role = messages[next]["role"].string
          if role == "tool" {
            next += 1
          } else if role == "diff" {
            diffs.append(messages[next])
            next += 1
          } else {
            break
          }
        }
        if diffs.contains(where: { !$0["content"].array.isEmpty }) {
          items.append(
            TranscriptItem(
              kind: .diffGroup, key: "diffs-\(key(head, i))", index: i, message: head, parts: diffs))
        }
        i = next - 1
        continue
      }
    }
    return items
  }

  static func skillActivated(_ content: String) -> (name: String, body: String)? {
    let prefix = "💿 SKILL_ACTIVATED "
    let header = content.split(separator: "\n", maxSplits: 1, omittingEmptySubsequences: false)
    guard let first = header.first, first.hasPrefix(prefix) else { return nil }
    let json = first.dropFirst(prefix.count)
    guard let meta = try? JSONDecoder().decode(JSON.self, from: Data(json.utf8)), meta.txIsObject
    else { return nil }
    let body = header.count > 1 ? String(header[1]).trimmingCharacters(in: .whitespacesAndNewlines) : ""
    return (meta["name"].string ?? "", body)
  }
}
