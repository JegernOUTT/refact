import SwiftUI

struct GoalEdit: Equatable {
  let type: String
  let fields: [String: JSON]

  static func canCreate(_ thread: JSON, goal: JSON) -> Bool {
    goal == .null && thread["tool_use"].string == "agent" && thread["buddy_meta"] == .null
  }

  init?(goal: JSON, outcome: String, plan: String) {
    let creating = goal == .null
    guard creating || (goal["active"].bool == true && goal["version"].int != nil && goal["content"].string != nil)
    else { return nil }
    let text = outcome.trimmingCharacters(in: .whitespacesAndNewlines)
    let method = plan.trimmingCharacters(in: .whitespacesAndNewlines)
    let addingPlan = goal["plan"] == .null
    guard !text.isEmpty || (!creating && !method.isEmpty),
      text.unicodeScalars.count <= (creating ? 96 : 16) * 1024,
      method.unicodeScalars.count <= (addingPlan ? 96 : 16) * 1024,
      addingPlan || goal["plan"]["content"].string != nil else { return nil }
    type = creating ? "set_goal" : "update_goal"
    var body = [String: JSON]()
    if !text.isEmpty { body[creating ? "content" : "note"] = .string(text) }
    if !method.isEmpty { body["plan"] = .object([addingPlan ? "content" : "note": .string(method)]) }
    fields = body
  }

  func reflected(in goal: JSON, previous: JSON) -> Bool {
    guard goal["active"].bool == true, let content = goal["content"].string else { return false }
    if type == "set_goal" {
      guard content == fields["content"]?.string else { return false }
    } else {
      guard goal["version"] == previous["version"] else { return false }
      if let note = fields["note"]?.string,
        content == previous["content"].string || !content.contains(note) { return false }
    }
    if let plan = fields["plan"] {
      guard let actual = goal["plan"]["content"].string, actual != previous["plan"]["content"].string,
        let expected = plan["content"].string ?? plan["note"].string, actual.contains(expected) else { return false }
    }
    return true
  }
}

#if !os(watchOS)
  struct GoalEditor: View {
    @ObservedObject var store: ChatStore
    @Environment(\.dismiss) private var dismiss
    @State private var baseline: JSON
    @State private var outcome = ""
    @State private var plan = ""
    @State private var pending: GoalEdit?
    @State private var problem: String?
    @State private var sending = false

    let connected: Bool

    init(store: ChatStore, connected: Bool = true) {
      self.connected = connected
      self.store = store
      _baseline = State(initialValue: store.goal)
    }

    private var creating: Bool { baseline == .null }
    private var changed: Bool {
      baseline["version"] != store.goal["version"] || baseline["content"] != store.goal["content"]
        || baseline["plan"] != store.goal["plan"] || baseline["active"] != store.goal["active"]
    }
    private var edit: GoalEdit? {
      guard connected, store.ready, store.runtime["stale"].bool != true, !changed, !sending, pending == nil,
        !creating || GoalEdit.canCreate(store.thread, goal: store.goal) else { return nil }
      return GoalEdit(goal: baseline, outcome: outcome, plan: plan)
    }

    var body: some View {
      NavigationStack {
        Form {
          Section {
            TextField(creating ? "What should Refact accomplish?" : "Goal update", text: $outcome, axis: .vertical)
              .lineLimit(3...8)
          } footer: {
            Text(creating ? "Setting a goal can start autonomous work in this chat." : "Updates are appended. The original goal stays intact.")
          }
          Section("Plan") {
            TextField(baseline["plan"] == .null ? "Optional plan" : "Plan update", text: $plan, axis: .vertical)
              .lineLimit(2...8)
          }
          if !connected { Text("Reconnect to save this goal.").foregroundStyle(.secondary) }
          else if let problem { Text(problem).foregroundStyle(.orange) }
          else if pending != nil { ProgressView("Waiting for the updated goal…") }
          else if changed { Text("This goal changed. Close and reopen it before editing.") }
          else if edit == nil && !sending && (!outcome.isEmpty || !plan.isEmpty) {
            Text("Check the goal text and length. New goals and plans allow 96K characters, updates 16K.")
          }
        }
        .disabled(sending || pending != nil)
        .formStyle(.grouped)
        .navigationTitle(creating ? "Set goal" : "Add update").compactDialogTitle()
        .toolbar {
          ToolbarItem(placement: .cancellationAction) { Button(pending == nil ? "Cancel" : "Close") { dismiss() }.disabled(sending) }
          ToolbarItem(placement: .confirmationAction) { Button("Save", action: save).disabled(edit == nil) }
        }
      }
      .interactiveDismissDisabled(sending)
      .onChange(of: store.goal) { _, _ in check() }
      .task(id: pending != nil) {
        guard pending != nil else { return }
        do { try await Task.sleep(for: .seconds(15)) } catch { return }
        if pending != nil { problem = "Not confirmed yet. Check the goal before submitting another update." }
      }
      #if os(macOS)
        .frame(width: 440, height: 400)
      #endif
    }

    private func check() {
      if pending?.reflected(in: store.goal, previous: baseline) == true { dismiss() }
    }

    private func save() {
      guard let edit else { return }
      sending = true
      problem = nil
      Task {
        defer { sending = false }
        do {
          let receipt = try await store.command(edit.type, edit.fields)
          pending = edit
          if receipt["status"].string != "accepted" { problem = "Check whether the change was accepted before retrying." }
        } catch {
          let failure = ComposerCommands.failure(error)
          if !failure.definite { pending = edit }
          problem = failure.message
        }
        check()
      }
    }
  }
#endif
