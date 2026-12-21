#if os(iOS)
import XCTest

@MainActor
final class PhoneTests: XCTestCase {
  let app = XCUIApplication()

  func launch(_ id: String? = "01") {
    continueAfterFailure = false
    app.launchArguments = ["-RefactProject", "http://127.0.0.1:57431/p/fixture/"]
    if let id { app.launchArguments += ["-RefactChat", "5eed0000-0000-4000-8000-0000000000" + id] }
    app.launch()
    XCTAssertTrue(app.buttons["Explore"].waitForExistence(timeout: 8))
  }

  func record(_ name: String) {
    print("VIEW \(name)\n\(app.debugDescription)\nENDVIEW")
    let image = XCTAttachment(screenshot: app.screenshot())
    image.name = name
    image.lifetime = .keepAlways
    add(image)
  }

  func button(_ label: String) -> XCUIElement {
    if ["Mode", "Model", "Reasoning", "Back", "Stop"].contains(label) {
      return app.buttons[label].firstMatch
    }
    return app.buttons.matching(NSPredicate(format: "label BEGINSWITH %@", label)).firstMatch
  }

  func hit(_ label: String) {
    let element = button(label)
    XCTAssertTrue(element.waitForExistence(timeout: 4), label)
    XCTAssertTrue(element.isEnabled, label)
    element.tap()
    print("HIT \(label)")
  }

  func see(_ text: String) {
    let element = app.descendants(matching: .any).matching(NSPredicate(format: "label CONTAINS[c] %@", text)).firstMatch
    XCTAssertTrue(element.waitForExistence(timeout: 5), text)
  }

  func explore(_ name: String) {
    hit("Explore")
    hit(name)
  }

  func testCancelDangerousPermission() {
    launch("19")
    hit("Chat settings")
    let toggle = app.switches["Auto-approve dangerous commands"].firstMatch
    XCTAssertTrue(toggle.waitForExistence(timeout: 5))
    XCTAssertEqual(toggle.value as? String, "0")
    toggle.coordinate(withNormalizedOffset: CGVector(dx: 0.93, dy: 0.5)).tap()
    XCTAssertTrue(app.alerts.buttons["Turn On"].waitForExistence(timeout: 5))
    record("dangerous-confirmation")
    let cancel = app.alerts.buttons["Cancel"]
    XCTAssertTrue(cancel.exists)
    cancel.tap()
    XCTAssertTrue(app.alerts.firstMatch.waitForNonExistence(timeout: 5))
    XCTAssertEqual(toggle.value as? String, "0")
    record("approval-cancelled")
  }

  func testShowMoreKeepsReadingPosition() {
    launch("25")
    let more = button("Show more")
    XCTAssertTrue(more.wait(for: \.isHittable, toEqual: true, timeout: 5))
    more.tap()
    XCTAssertTrue(button("Latest").wait(for: \.isHittable, toEqual: true, timeout: 5))
    XCTAssertFalse(button("Show less").isHittable)
    hit("Latest")
    XCTAssertTrue(button("Show less").wait(for: \.isHittable, toEqual: true, timeout: 5))
  }

  func testScrollThroughBuildHistory() {
    checkScrolling(chat: "29", marker: "End of report 72.")
  }

  func testScrollLongCode() {
    checkScrolling(chat: "31", marker: "End of listing 24.")
  }

  private func checkScrolling(chat: String, marker: String) {
    launch(chat)
    let latest = button("Latest")
    let end = app.staticTexts.matching(NSPredicate(format: "label CONTAINS %@", marker)).firstMatch
    XCTAssertTrue(end.wait(for: \.isHittable, toEqual: true, timeout: 10))
    let top = app.coordinate(withNormalizedOffset: CGVector(dx: 0.6, dy: 0.22))
    let bottom = app.coordinate(withNormalizedOffset: CGVector(dx: 0.6, dy: 0.73))
    for _ in 0..<5 {
      top.press(forDuration: 0.05, thenDragTo: bottom, withVelocity: XCUIGestureVelocity(rawValue: 2400), thenHoldForDuration: 0)
    }
    XCTAssertTrue(latest.wait(for: \.isHittable, toEqual: true, timeout: 4))
    XCTAssertFalse(end.exists && end.isHittable)
    record("history-above-end-\(chat)")
    for _ in 0..<2 {
      bottom.press(forDuration: 0.05, thenDragTo: top, withVelocity: XCUIGestureVelocity(rawValue: 2400), thenHoldForDuration: 0)
    }
    hit("Latest")
    XCTAssertTrue(end.wait(for: \.isHittable, toEqual: true, timeout: 5))
  }

  func testReadingDuringStream() throws {
    launch("30")
    let field = app.textFields["Message"].firstMatch
    field.tap()
    field.typeText("Slow stream please")
    hit("Send message")
    see("Checkpoint 1")
    let start = app.coordinate(withNormalizedOffset: CGVector(dx: 0.58, dy: 0.20))
    let finish = app.coordinate(withNormalizedOffset: CGVector(dx: 0.58, dy: 0.67))
    for _ in 0..<3 {
      start.press(forDuration: 0.05, thenDragTo: finish, withVelocity: XCUIGestureVelocity(rawValue: 2400), thenHoldForDuration: 0)
    }
    XCTAssertTrue(button("Latest").wait(for: \.isHittable, toEqual: true, timeout: 5))
    let reports = app.staticTexts.matching(NSPredicate(
      format: "label BEGINSWITH 'End of report ' OR label BEGINSWITH 'Report ' OR label BEGINSWITH 'The checks passed for Build'"))
    let anchor = try XCTUnwrap(reports.allElementsBoundByIndex.first { $0.isHittable })
    let label = anchor.label
    let y = anchor.frame.minY
    XCTAssertFalse(button("Latest").waitForNonExistence(timeout: 2))
    let same = app.staticTexts[label].firstMatch
    XCTAssertTrue(same.isHittable)
    XCTAssertEqual(same.frame.minY, y, accuracy: 2)
    hit("Latest")
    XCTAssertTrue(button("Latest").waitForNonExistence(timeout: 5))
    hit("Stop generation")
    see("Send message")
    XCTAssertTrue(app.staticTexts.matching(NSPredicate(format: "label CONTAINS 'Checkpoint '"))
      .allElementsBoundByIndex.contains { $0.isHittable })
  }

  func testDeferredScriptRetry() {
    launch("32")
    hit("Script")
    XCTAssertTrue(button("Retry").waitForExistence(timeout: 5))
    XCTAssertFalse(app.staticTexts["Empty result."].exists)
    hit("Retry")
    see("Restored script output")
    XCTAssertFalse(button("Retry").exists)
  }

  func testLatestWhilePageLoads() {
    launch("35")
    see("Delayed entry 400.")
    let top = app.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.23))
    let bottom = app.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.74))
    top.press(forDuration: 0.05, thenDragTo: bottom, withVelocity: .fast, thenHoldForDuration: 0)
    hit("Chat options")
    hit("Load earlier messages")
    hit("Latest")
    let tail = app.staticTexts["Delayed entry 400."].firstMatch
    XCTAssertTrue(tail.wait(for: \.isHittable, toEqual: true, timeout: 3))
    XCTAssertFalse(tail.waitForNonExistence(timeout: 6))
    XCTAssertTrue(tail.isHittable)
    hit("Chat options")
    let load = button("Load earlier messages")
    XCTAssertTrue(load.waitForExistence(timeout: 5))
    XCTAssertTrue(load.isEnabled)
  }

  func testHistoryPageRoundTrip() {
    launch("33")
    see("Retained entry 400.")
    hit("Chat options")
    hit("Find or jump")
    hit("Load earlier")
    let field = app.textFields["Search the conversation"]
    field.tap()
    field.typeText("Archived entry 1.")
    let result = app.buttons.matching(NSPredicate(format: "label CONTAINS 'Archived entry 1.'")).firstMatch
    XCTAssertTrue(result.wait(for: \.isHittable, toEqual: true, timeout: 5))
    result.tap()
    XCTAssertTrue(field.waitForNonExistence(timeout: 5))
    XCTAssertTrue(app.staticTexts["Archived entry 1."].firstMatch.wait(for: \.isHittable, toEqual: true, timeout: 5))
    hit("Latest")
    XCTAssertTrue(app.staticTexts["Retained entry 400."].firstMatch.wait(for: \.isHittable, toEqual: true, timeout: 5))
    hit("Chat options")
    see("Load earlier messages")
  }

  func testFindPastTwoHundred() {
    launch("33")
    hit("Chat options")
    hit("Find or jump")
    let field = app.textFields["Search the conversation"]
    field.tap()
    field.typeText("entry")
    see("Showing 60 of 400 matches")
    for _ in 0..<3 { hit("Show more") }
    see("Showing 240 of 400 matches")
    record("phone-find-240")
    field.typeText(String(repeating: XCUIKeyboardKey.delete.rawValue, count: 5))
    field.typeText("Retained entry 231.\n")
    XCTAssertTrue(field.waitForNonExistence(timeout: 5))
    XCTAssertTrue(app.staticTexts["Retained entry 231."].firstMatch.wait(for: \.isHittable, toEqual: true, timeout: 6))
  }

  func testFindOldestReport() {
    launch("29")
    see("End of report 72.")
    hit("Chat options")
    hit("Find or jump")
    let field = app.textFields["Search the conversation"]
    XCTAssertTrue(field.waitForExistence(timeout: 5))
    field.tap()
    field.typeText("End of report 1.")
    let match = app.buttons.matching(NSPredicate(format: "label CONTAINS 'End of report 1.'")).firstMatch
    XCTAssertTrue(match.waitForExistence(timeout: 5))
    match.tap()
    XCTAssertTrue(field.waitForNonExistence(timeout: 5))
    let first = app.scrollViews["code-scroll"].staticTexts.matching(NSPredicate(format: "label CONTAINS 'lookup(1, 11)' ")).firstMatch
    XCTAssertTrue(first.wait(for: \.isHittable, toEqual: true, timeout: 5))
    hit("Latest")
    XCTAssertTrue(app.staticTexts["End of report 72."].firstMatch.wait(for: \.isHittable, toEqual: true, timeout: 5))
  }

  func testLongTitleAndBusyControls() {
    launch("28")
    let options = button("Chat options")
    XCTAssertTrue(options.waitForExistence(timeout: 5))
    let title = "Build observatory · Release verification and simulator diagnostics"
    record("title-layout")
    XCTAssertEqual(options.value as? String, title)
    XCTAssertTrue(options.isHittable)
    XCTAssertGreaterThan(options.frame.width, 110)
    XCTAssertLessThanOrEqual(options.frame.maxX, button("Voice call").frame.minX)
    XCTAssertGreaterThanOrEqual(options.frame.minX, app.navigationBars.buttons["BackButton"].firstMatch.frame.maxX)
    hit("Chat options")
    hit("Thread info")
    see(title)
    hit("Done")
    let field = app.textFields["Message"].firstMatch
    field.tap()
    field.typeText("Slow stream please")
    hit("Send message")
    let queue = button("Queue message")
    XCTAssertTrue(queue.waitForExistence(timeout: 5))
    XCTAssertFalse(queue.isEnabled)
    let stop = button("Stop generation")
    let initial = stop.frame
    field.tap()
    field.typeText("During generation")
    XCTAssertTrue(queue.isEnabled)
    record("compact-busy")
    let buttons = [button("Attach image files"), button("Chat settings"), button("Goal progress"), queue, stop]
    for (i, control) in buttons.enumerated() {
      XCTAssertTrue(control.isHittable, control.label)
      let frame = control.frame
      XCTAssertGreaterThanOrEqual(frame.maxY.nextUp, frame.minY + 44, control.label)
      XCTAssertGreaterThanOrEqual(frame.maxX.nextUp, frame.minX + 44, control.label)
      XCTAssertTrue(app.frame.contains(control.frame), control.label)
      for other in buttons.prefix(i) {
        XCTAssertFalse(control.frame.insetBy(dx: 1, dy: 1).intersects(other.frame), control.label)
      }
    }
    XCTAssertEqual(stop.frame.midX, initial.midX, accuracy: 1)
    hit("Stop generation")
    see("Send message")
    XCTAssertEqual(field.value as? String, "During generation")
  }

  func testNativeReader() {
    launch("19")
    let script = button("Script")
    XCTAssertTrue(script.waitForExistence(timeout: 6))
    record("native-chat")
    XCTAssertTrue(script.label.contains("197 ms"))
    XCTAssertGreaterThanOrEqual(script.frame.height, 44)
    XCTAssertLessThan(script.frame.height, 60)
    let menu = app.buttons.matching(NSPredicate(format: "label == 'Message actions'"))
      .allElementsBoundByIndex.first { abs($0.frame.midY - script.frame.midY) < 2 }
    XCTAssertNotNil(menu)
    if let menu {
      XCTAssertGreaterThanOrEqual(menu.frame.width, 44)
      XCTAssertGreaterThanOrEqual(menu.frame.height, 44)
      XCTAssertGreaterThanOrEqual(menu.frame.minX, script.frame.maxX)
    }
    XCTAssertFalse(app.buttons["Mode"].exists)
    XCTAssertFalse(button("Worktree scope").exists)
    XCTAssertFalse(button("Terminal").exists)
    XCTAssertGreaterThanOrEqual(button("Chat settings").frame.height, 44)
    XCTAssertGreaterThanOrEqual(button("Send message").frame.height, 44)
    hit("Chat options")
    see("Find or jump")
    see("Set goal")
    see("Terminal")
    record("native-menu")
  }

  func testCreateAndUpdateGoal() {
    launch("18")
    hit("Chat options")
    hit("Set goal")
    let field = app.textFields["What should Refact accomplish?"]
    XCTAssertTrue(field.waitForExistence(timeout: 5))
    field.tap()
    field.typeText("Test the reader")
    hit("Save")
    XCTAssertTrue(field.waitForNonExistence(timeout: 5))
    hit("Chat options")
    hit("Goal details")
    see("Test the reader")
    hit("Add goal update")
    let update = app.textFields["Goal update"]
    XCTAssertTrue(update.waitForExistence(timeout: 5))
    update.tap()
    update.typeText("Include large text")
    hit("Save")
    see("Include large text")
    record("goal-updated")
  }

  func testNavigation() {
    launch()
    see("2 calls")
    for (name, marker) in [("Git", "main"), ("Python workspace", "latency.svg"), ("Agents", "Audit the lockfile"), ("Workspaces", "Release review"), ("Active chats", "Nightly dependency audit"), ("Chats", "Event bus walkthrough")] {
      explore(name)
      if name == "Chats" {
        for _ in 0..<3 where !button(marker).isHittable { app.swipeUp() }
        XCTAssertTrue(button(marker).wait(for: \.isHittable, toEqual: true, timeout: 4))
      }
      record(name)
      see(marker)
    }
    hit("Event bus walkthrough")
    see("2 calls")
    record("reopened")
    app.navigationBars.buttons["BackButton"].firstMatch.tap()
    hit("New chat")
    see("Start a conversation")
    record("new")
  }

  func testFiles() {
    launch()
    explore("Files")
    see("Explorer")
    record("tree")
    hit("Refresh")
    if !button("Sources").waitForExistence(timeout: 2) { hit("fixture") }
    hit("Sources")
    hit("Bus.swift")
    see("struct Bus")
    record("swift")
    hit("Edit this file")
    record("editor")
    let edit = app.textViews.firstMatch
    edit.tap()
    edit.typeText("\nlet fixtureEdit = 1\n")
    let edited = edit.value as? String
    XCTAssertTrue(edited?.contains("fixtureEdit") == true)
    hit("Undo")
    XCTAssertNotEqual(edit.value as? String, edited)
    hit("Redo")
    XCTAssertEqual(edit.value as? String, edited)
    hit("Hide keyboard")
    XCTAssertTrue(app.keyboards.firstMatch.waitForNonExistence(timeout: 4))
    hit("Save")
    record("saved")
    see("fixtureEdit")
    hit("Back to files")
    hit("README.md")
    see("Fixture project")
    record("markdown")
    hit("Show Markdown source")
    see("Show rendered Markdown")
    hit("Show rendered Markdown")
    hit("File information")
    record("info")
  }

  func testEditorFind() {
    launch()
    explore("Files")
    see("Explorer")
    if !button("Sources").waitForExistence(timeout: 2) { hit("fixture") }
    hit("Sources")
    hit("Bus.swift")
    see("struct Bus")
    hit("Edit this file")
    hit("Find in file")
    record("find-in-file")
    let search = app.searchFields.firstMatch
    XCTAssertTrue(search.waitForExistence(timeout: 5))
    search.typeText("revision")
    record("found-in-file")
  }

  func testDiscussionAndVoiceEntry() {
    launch("19")
    hit("Chat settings")
    XCTAssertTrue(button("Choose Files").waitForExistence(timeout: 5))
    XCTAssertFalse(button("Photo Library").exists)
    record("files-only")
    hit("Done")
    XCTAssertTrue(button("Chat options").exists)
    hit("Voice call")
    see("Start call")
    record("voice-entry")
    hit("Close")
    hit("Message actions")
    see("Copy message")
    hit("Reply in thread")
    let input = app.textFields["Reply in thread"].firstMatch
    XCTAssertTrue(input.waitForExistence(timeout: 5))
    input.tap()
    input.typeText("Check the latest build")
    hit("Send reply")
    XCTAssertTrue(app.staticTexts["Check the latest build"].firstMatch.waitForExistence(timeout: 5))
    record("thread-reply")
    hit("Done")
    hit("Add reaction")
    hit("React with 🎉")
    see("🎉 1")
    record("reacted")
    hit("🎉 1")
    XCTAssertTrue(button("🎉 1").waitForNonExistence(timeout: 5))
  }

  func testComposer() {
    launch("03")
    XCTAssertFalse(app.buttons["Mode"].exists)
    hit("Chat settings")
    XCTAssertFalse(app.buttons["Mode"].exists)
    record("settings")
    hit("Model")
    record("model-picker")
    let filter = app.searchFields["Search models"]
    XCTAssertTrue(filter.waitForExistence(timeout: 4))
    filter.tap()
    filter.typeText("reasoner")
    record("models")
    XCTAssertFalse(button("fixture/echo").exists)
    hit("fixture/reasoner")
    hit("Reasoning")
    record("effort")
    app.buttons.matching(identifier: "Reasoning").element(boundBy: 1).tap()
    hit("Reasoning")
    record("efforts-on")
    hit("high")
    XCTAssertEqual(button("Reasoning").value as? String, "high")
    hit("Done")
    let input = app.textFields["Message"]
    input.tap()
    input.typeText("What settings are active?")
    hit("Send message")
    see("reasoning high")
  }

  func testDiffNavigation() {
    launch("13")
    let file = "Edited /fixture/Sources/Bus.swift"
    XCTAssertTrue(button(file).waitForExistence(timeout: 5))
    XCTAssertGreaterThanOrEqual(button(file).frame.height, 44)
    hit(file)
    see("revision = -1")
    record("diff")
    see("Removed: var revision = -1")
    see("Added: var revision = 0")
    hit("Open Bus.swift")
    see("struct Bus")
    record("diff-file")
  }

  func testResponse() {
    launch("14")
    hit("Review requests")
    see("Notify the team?")
    XCTAssertFalse(button("Submit response").isEnabled)
    hit("No")
    see("1 answered")
    app.scrollViews["chat-decisions"].swipeUp()
    record("response")
    hit("Submit response")
    see("every decision is in")
    XCTAssertFalse(button("Submit response").exists)
  }

  func testContextUsage() {
    launch("17")
    hit("Chat settings")
    hit("Context usage details")
    see("Latest reported input")
    see("Remaining")
    record("context")
    hit("Done")
  }

  func testGoalControls() {
    launch("16")
    let progress = button("Goal progress")
    XCTAssertTrue(progress.waitForExistence(timeout: 5))
    XCTAssertTrue(progress.isHittable)
    XCTAssertGreaterThanOrEqual(progress.frame.width, 44)
    XCTAssertLessThanOrEqual(progress.frame.maxX, button("Send message").frame.minX)
    hit("Goal progress")
    see("Review release readiness")
    hit("Done")
    hit("Chat options")
    hit("Goal details")
    see("Review release readiness")
    record("goal-details")
    hit("Pause goal")
    hit("Resume goal")
    see("Pause goal")
    hit("Done")
  }

  func testRecoverQueuedEdit() {
    launch("15")
    let field = app.textFields["Message"]
    field.tap()
    field.typeText("Slow stream please")
    hit("Send message")
    see("Stream started")
    field.tap()
    field.typeText("Recover my edit")
    hit("Queue message")
    hit("Show goal and queue")
    let entry = app.buttons.matching(NSPredicate(format: "label CONTAINS 'Recover my edit'")).firstMatch
    XCTAssertTrue(entry.waitForExistence(timeout: 5))
    entry.tap()
    hit("Edit")
    see("Removal not confirmed")
    record("queued-edit-recovery")
    hit("Add to draft")
    XCTAssertEqual(field.value as? String, "Recover my edit")
    hit("Stop generation")
    see("Send message")
    XCTAssertEqual(field.value as? String, "Recover my edit")
  }

  func testFileSaveRecovery() {
    launch()
    explore("Files")
    see("Explorer")
    if !button("Sources").waitForExistence(timeout: 2) { hit("fixture") }
    hit("Sources")
    hit("Bus.swift")
    hit("Edit this file")
    let edit = app.textViews.firstMatch
    edit.tap()
    edit.typeText("fixtureRetry")
    hit("Hide keyboard")
    hit("Save")
    see("Save failed")
    XCTAssertTrue((edit.value as? String)?.contains("fixtureRetry") == true)
    hit("Retry Save")
    see("fixtureRetry")
    hit("Edit this file")
    edit.tap()
    edit.typeText("fixtureConflict")
    hit("Hide keyboard")
    hit("Save")
    see("Save blocked")
    XCTAssertTrue((edit.value as? String)?.contains("fixtureConflict") == true)
    XCTAssertFalse(button("Save").isEnabled)
    record("file-save-conflict")
  }

  func testStreamingQueue() {
    launch("15")
    let input = app.textFields["Message"]
    input.tap()
    input.typeText("Slow stream please")
    hit("Send message")
    see("Stream started")
    see("Checkpoint 1")
    record("streaming")
    input.tap()
    input.typeText("Waiting for delivery")
    hit("Queue message")
    record("queue-created")
    XCTAssertTrue(button("Show goal and queue").wait(for: \.isEnabled, toEqual: true, timeout: 5))
    hit("Show goal and queue")
    see("Waiting for delivery")
    record("queued")
    hit("Queue priority")
    record("prioritized")
    let priority = app.buttons.matching(NSPredicate(format: "label BEGINSWITH 'Queue priority' AND value == 'Send next'"))
    XCTAssertTrue(priority.firstMatch.waitForExistence(timeout: 4))
    hit("Cancel queued message")
    hit("Remove from queue")
    XCTAssertTrue(button("Hide goal and queue").waitForNonExistence(timeout: 4))
    hit("Stop generation")
    see("Send message")
    XCTAssertFalse(button("Stop generation").exists)
    XCTAssertFalse(app.staticTexts["Waiting for delivery"].exists)
    record("stopped")
  }

  func testSending() {
    launch("04")
    let input = app.textFields["Message"]
    input.tap()
    input.typeText("Check this message")
    hit("Send message")
    see("Fixture reply to “Check this message”")
    see("nothing ran")
    record("reply")
  }

  func testAlertRouting() {
    launch("04")
    let field = app.textFields["Message"]
    field.tap()
    field.typeText("Alert smoke")
    hit("Send message")
    record("alert-sent")
    see("Fixture reply to “Alert smoke”")
    explore("Alerts")
    see("Turn ended")
    see("Report ready")
    see("Question received")
    XCTAssertEqual(app.buttons.matching(NSPredicate(format: "label CONTAINS 'Report ready'")).count, 1)
    record("phone-alerts")
    hit("Question received")
    see("go-ahead")
    hit("Review requests")
    see("Which release channel?")
  }

  func testUncertainSendSurvivesNavigation() {
    launch("04")
    let field = app.textFields["Message"]
    field.tap()
    field.typeText("Uncertain delivery")
    hit("Send message")
    see("Delivery not confirmed")
    XCTAssertFalse(button("Send message").isEnabled)
    app.navigationBars.buttons["BackButton"].firstMatch.tap()
    let search = app.searchFields.firstMatch
    XCTAssertTrue(search.waitForExistence(timeout: 4))
    search.tap()
    search.typeText("Draft release")
    hit("Draft release notes")
    see("Delivery not confirmed")
    XCTAssertEqual(field.value as? String, "Uncertain delivery")
    hit("Check status")
    see("Retry same message")
    record("phone-unconfirmed")
    hit("Retry same message")
    see("Fixture reply to “Uncertain delivery”")
    XCTAssertTrue(button("Retry same message").waitForNonExistence(timeout: 4))
    XCTAssertNotEqual(field.value as? String, "Uncertain delivery")
  }

  func testAttention() {
    launch("10")
    record("attention")
    let script = button("Script write_file")
    XCTAssertTrue(script.exists)
    XCTAssertLessThan(script.frame.height, 48, "Status badge should not wrap the summary")
    XCTAssertTrue(app.textFields["Message"].frame.maxY < app.frame.maxY)
    hit("Review requests")
    see("release channel")
    hit("Which release channel?")
    hit("beta")
    hit("No")
    app.switches["iOS"].coordinate(withNormalizedOffset: CGVector(dx: 0.92, dy: 0.5)).tap()
    XCTAssertEqual(app.switches["iOS"].value as? String, "1")
    hit("Send Answers")
    XCTAssertTrue(button("Send Answers").waitForNonExistence(timeout: 4))
    hit("Stop")
    XCTAssertTrue(button("Confirm").waitForNonExistence(timeout: 4))
    hit("Deny")
    XCTAssertTrue(button("Deny").waitForNonExistence(timeout: 4))
    record("decisions-resolved")
  }

  func testInlineCode() {
    launch("20")
    see("Wrap long lines")
    see("Copy code")
    see("All scripts completed successfully")
    XCTAssertTrue(app.scrollViews["code-scroll"].exists)
    hit("Wrap long lines")
    see("Scroll long lines")
    see("14 tests passed")
    record("borderless-code")
    hit("Scroll long lines")
    XCTAssertTrue(app.scrollViews["code-scroll"].exists)
  }

  func testPreviews() {
    launch()
    hit("SVG actions")
    see("Copy SVG source")
    hit("Zoom in")
    see("Zoom 140 percent")
    hit("SVG actions")
    hit("Zoom out")
    hit("SVG actions")
    hit("Zoom in")
    hit("SVG actions")
    hit("Reset zoom to 100%")
    hit("SVG actions")
    XCTAssertFalse(button("Reset zoom to 100%").isEnabled)
    hit("Show source")
    record("svg-source")
    hit("SVG actions")
    hit("Show drawing")
    hit("HTML actions")
    hit("Re-run preview")
    hit("HTML actions")
    hit("Collapse preview")
    hit("HTML actions")
    hit("Expand preview")
    hit("HTML actions")
    hit("Show source")
    hit("HTML actions")
    hit("Show preview")
    app.swipeDown()
    hit("Mermaid actions")
    see("Copy Mermaid source")
    hit("Show source")
    hit("Mermaid actions")
    hit("Show diagram")
    record("mermaid")
    hit("Latest")
    see("2 calls")
  }

  func testFindAndJump() {
    launch()
    hit("Chat options")
    hit("Current work")
    see("Jump to request")
    hit("Jump to latest")
    hit("Chat options")
    hit("Find or jump")
    let field = app.textFields["Search the conversation"]
    XCTAssertTrue(field.waitForExistence(timeout: 5))
    field.tap()
    field.typeText("how does")
    record("search")
    let result = app.buttons.matching(NSPredicate(format: "label CONTAINS[c] 'How does'")).firstMatch
    XCTAssertTrue(result.waitForExistence(timeout: 5))
    result.tap()
    XCTAssertTrue(field.waitForNonExistence(timeout: 5))
    record("jumped")
    XCTAssertTrue(button("3 calls").wait(for: \.isHittable, toEqual: true, timeout: 5))
    hit("3 calls")
    see("Read Bus.swift")
    hit("3 calls")
    hit("Latest")
    hit("Chat options")
    hit("Thread info")
    see("Chat ID")
    record("thread-info")
  }

  func testChangingServerClearsTokenBeforeConnect() {
    continueAfterFailure = false
    app.launch()
    let address = app.textFields.firstMatch
    let token = app.secureTextFields.firstMatch
    XCTAssertTrue(address.waitForExistence(timeout: 6))
    XCTAssertTrue(token.waitForExistence(timeout: 3))
    let empty = token.value as? String
    address.tap()
    address.typeText("http://sample.local:8488/p/test")
    token.tap()
    token.typeText("synthetic")
    XCTAssertNotEqual(token.value as? String, empty)
    address.tap()
    address.typeText("2")
    XCTAssertEqual(token.value as? String, empty)
    hit("Connect")
    XCTAssertTrue(app.alerts.buttons["Cancel"].waitForExistence(timeout: 4))
    app.alerts.buttons["Cancel"].tap()
    XCTAssertTrue(address.isHittable)
  }

  func testConfirmHTTP() {
    continueAfterFailure = false
    app.launch()
    let address = app.textFields.firstMatch
    XCTAssertTrue(address.waitForExistence(timeout: 6))
    address.tap()
    address.typeText("http://127.1:57431/p/fixture/")
    hit("Connect")
    let confirm = app.alerts.buttons["Connect over HTTP"]
    XCTAssertTrue(confirm.waitForExistence(timeout: 5))
    see("127.1:57431")
    record("http-confirmation")
    app.alerts.buttons["Cancel"].tap()
    XCTAssertTrue(confirm.waitForNonExistence(timeout: 4))
    XCTAssertTrue(address.isHittable)
    XCTAssertFalse(app.buttons["Explore"].exists)
    hit("Connect")
    XCTAssertTrue(confirm.waitForExistence(timeout: 4))
    confirm.tap()
    see("Approve cleanup")
  }

  func testStandaloneSignIn() {
    continueAfterFailure = false
    app.launch()
    let address = app.textFields.firstMatch
    XCTAssertTrue(address.waitForExistence(timeout: 6))
    address.tap()
    address.typeText("http://127.0.0.1:57435/")
    hit("Connect")
    see("Refact account")
    XCTAssertFalse(app.buttons["Explore"].exists)
    hit("Sign in as server owner")
    see("Server owner")
    hit("Use a Refact account")
    see("Refact account")
    record("account-login")
    let username = app.textFields["Username"]
    let password = app.secureTextFields["Password"]
    username.tap()
    username.typeText("fixture-user")
    password.tap()
    password.typeText("synthetic+&=")
    hit("Sign in")
    see("Approve cleanup")
    hit("Explore")
    XCTAssertFalse(button("Browser").exists)
  }

  func testServerPicker() {
    continueAfterFailure = false
    app.launch()
    let address = app.textFields.firstMatch
    XCTAssertTrue(address.waitForExistence(timeout: 6))
    address.tap()
    address.typeText("http://127.0.0.1:57431/p/fixture/")
    hit("Connect")
    see("Approve cleanup")
    hit("Explore")
    hit("Disconnect")
    record("disconnect-confirm")
    hit("Cancel")
    see("Approve cleanup")
    hit("Explore")
    hit("Disconnect")
    hit("Disconnect")
    see("Connect to Refact")
    record("picker")
  }

  func testPaths() {
    launch()
    explore("Files")
    let search = app.textFields.firstMatch
    XCTAssertTrue(search.waitForExistence(timeout: 5))
    search.tap()
    search.typeText("Bus.swift")
    see("Bus.swift")
    hit("Clear search")
    hit("More options")
    record("file-menu")
    hit("Open File by Path")
    let field = app.textFields["Absolute path"]
    XCTAssertTrue(field.waitForExistence(timeout: 4))
    field.tap()
    field.typeText("/fixture/Sources/tool.py")
    XCTAssertEqual(field.value as? String, "/fixture/Sources/tool.py")
    record("open-by-path")
    hit("Open")
    XCTAssertTrue(field.waitForNonExistence(timeout: 4))
    see("def greet")
    hit("Back to files")
    hit("More options")
    hit("Browse Folder")
    see("Absolute path")
    hit("Cancel")
    see("Explorer")
  }

  func testDetails() {
    launch()
    hit("2 calls")
    hit("Ran swift test")
    record("command")
    see("Executed 14 tests")
    hit("Ran swift test")
    hit("Read Bus.swift")
    see("struct Bus")
    hit("Read Bus.swift")
    hit("2 calls")
    XCTAssertFalse(button("Ran swift test").exists)
  }
}
#endif
