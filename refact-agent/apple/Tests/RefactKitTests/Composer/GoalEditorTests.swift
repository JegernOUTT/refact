import Testing
@testable import RefactKit

struct GoalEditorTests {
  let goal = JSON.object(["content": .string("Release"), "active": .bool(true), "version": .number(1)])

  @Test func installationAndUpdates() throws {
    let thread = JSON.object(["tool_use": .string("agent")])
    #expect(GoalEdit.canCreate(thread, goal: .null))
    #expect(!GoalEdit.canCreate(thread, goal: goal))
    let create = try #require(GoalEdit(goal: .null, outcome: " Release ", plan: "Check"))
    #expect(create.type == "set_goal")
    #expect(create.fields == ["content": .string("Release"), "plan": .object(["content": .string("Check")])])
    #expect(!create.reflected(in: goal, previous: .null))
    var next = goal
    next["plan"] = .object(["content": .string("Check")])
    #expect(create.reflected(in: next, previous: .null))
    let initial = try #require(GoalEdit(goal: goal, outcome: "", plan: "Check"))
    #expect(initial.fields == ["plan": .object(["content": .string("Check")])])
    let update = try #require(GoalEdit(goal: next, outcome: "Linux", plan: "Build"))
    #expect(update.type == "update_goal")
    #expect(update.fields == ["note": .string("Linux"), "plan": .object(["note": .string("Build")])])
    var result = next
    result["content"] = .string("Release\nLinux")
    #expect(!update.reflected(in: result, previous: next))
    result["plan"]["content"] = .string("Check\nBuild")
    #expect(update.reflected(in: result, previous: next))
    result["version"] = .number(2)
    #expect(!update.reflected(in: result, previous: next))
  }

  @Test func rejectedChanges() {
    #expect(GoalEdit(goal: .null, outcome: " ", plan: "Check") == nil)
    #expect(GoalEdit(goal: goal, outcome: " ", plan: "") == nil)
    #expect(GoalEdit(goal: goal, outcome: String(repeating: "x", count: 16_385), plan: "") == nil)
    var copy = goal
    copy["active"] = .bool(false)
    #expect(GoalEdit(goal: copy, outcome: "Edit", plan: "") == nil)
  }
}
