#if os(watchOS)
  import XCTest

  /// Watch click-through against the loopback fixture (`fixture.py --interactive` on the Watch port).
  /// Each surface is recorded (accessibility tree + screenshot attachment) and each action asserts
  /// its visible outcome. Dictation, clipboard and accounts are deliberately not touched.
  @MainActor
  final class WatchTests: XCTestCase {
    let app = XCUIApplication()
    let fixture = "http://127.0.0.1:57432/p/fixture/"
    let mainChat = "5eed0000-0000-4000-8000-000000000001"
    let decideChat = "5eed0000-0000-4000-8000-000000000010"

    override func setUp() {
      continueAfterFailure = false
    }

    func launch(chat: String? = nil) {
      app.launchArguments = ["-RefactProject", fixture]
      if let chat { app.launchArguments += ["-RefactChat", chat] }
      app.launch()
    }

    func record(_ name: String) {
      print("VIEW \(name)\n\(app.debugDescription)\nENDVIEW")
      let image = XCTAttachment(screenshot: app.screenshot())
      image.name = name
      image.lifetime = .keepAlways
      add(image)
    }

    func any(_ text: String) -> XCUIElement {
      app.descendants(matching: .any).matching(NSPredicate(format: "label CONTAINS %@", text)).firstMatch
    }

    func button(_ text: String) -> XCUIElement {
      app.buttons.matching(NSPredicate(format: "label CONTAINS %@", text)).firstMatch
    }

    var backButton: XCUIElement { app.buttons["BackButton"] }
    var alertsButton: XCUIElement { app.buttons["Alerts"] }

    func title(_ text: String) -> XCUIElement {
      app.navigationBars.staticTexts.matching(NSPredicate(format: "label == %@", text)).firstMatch
    }

    @discardableResult
    func expect(_ element: XCUIElement, _ name: String, timeout: TimeInterval = 8) -> Bool {
      let ok = element.waitForExistence(timeout: timeout)
      XCTAssertTrue(ok, "missing: \(name)")
      return ok
    }

    /// Lazily loaded watch lists only materialise visible rows: scroll until the element is hittable.
    @discardableResult
    func reveal(_ element: XCUIElement, _ name: String, swipes: Int = 8) -> Bool {
      if element.waitForExistence(timeout: 4) && element.isHittable { return true }
      // Plain `exists` checks: a timed-out wait collects a full debug snapshot on every step.
      for _ in 0..<swipes {
        XCUIDevice.shared.rotateDigitalCrown(delta: 0.25, velocity: .fast)
        usleep(300_000)
        if element.exists && element.isHittable { return true }
      }
      for _ in 0..<(swipes * 2) {
        XCUIDevice.shared.rotateDigitalCrown(delta: -0.25, velocity: .fast)
        usleep(300_000)
        if element.exists && element.isHittable { return true }
      }
      XCTFail("not reachable: \(name)")
      return false
    }

    @discardableResult
    func hit(_ element: XCUIElement, _ name: String) -> Bool {
      guard reveal(element, name) else { return false }
      XCTAssertTrue(element.isEnabled, "disabled: \(name)")
      element.tap()
      print("HIT \(name)")
      return true
    }

    func goBack(_ name: String) {
      if hit(backButton, "Back from \(name)") { print("BACK \(name)") }
    }

    func testChatListOpenAndBack() {
      launch()
      expect(alertsButton, "Alerts")
      expect(title("Chats"), "Chats title")
      expect(app.textFields["Search chats"], "search field")
      expect(button("Approve cleanup"), "first chat row")
      record("chats")
      hit(button("Fix flaky login test"), "open Fix flaky login test")
      expect(title("Fix flaky login test"), "chat title")
      expect(any("Done."), "assistant reply")
      expect(any("You said: Fix flaky login test."), "user message")
      record("chat-fix-flaky")
      goBack("Fix flaky login test")
      expect(title("Chats"), "Chats title after back")
      XCTAssertFalse(app.textFields["Message Refact"].exists, "composer still visible after back")
      record("chats-after-back")
    }

    func testHTMLReader() {
      launch(chat: String(mainChat.dropLast(2)) + "38")
      hit(button("Open Interactive HTML"), "Open HTML")
      expect(any("Trail plan"), "HTML heading")
      expect(any("Route"), "Native progress")
      XCTAssertEqual(app.progressIndicators["Route"].value as? String, "75%")
      let toggle = app.switches["Pack water"].firstMatch
      hit(toggle.switches.firstMatch, "Pack water")
      XCTAssertEqual(toggle.value as? String, "1")
      record("watch-html-controls")
      let distance = app.sliders["Distance"].firstMatch
      reveal(distance, "Range")
      let old = distance.value as? String
      distance.adjust(toNormalizedSliderPosition: 0.8)
      XCTAssertNotEqual(distance.value as? String, old)
      let area = app.scrollViews["watch-reader"]
      let from = area.coordinate(withNormalizedOffset: CGVector(dx: 0.36, dy: 0.76))
      let to = area.coordinate(withNormalizedOffset: CGVector(dx: 0.36, dy: 0.08))
      from.press(forDuration: 0.08, thenDragTo: to, withVelocity: .slow, thenHoldForDuration: 0.4)
      record("watch-html-range")
      XCTAssertTrue(button("Notes").isHittable)
      button("Notes").tap()
      reveal(any("Leave before noon."), "Note body")
      expect(button("Elevation"), "Embedded SVG")
      record("watch-html-notes")
      XCTAssertFalse(any("not part of local controls").exists)
      app.scrollViews["watch-reader"].swipeUp()
      hit(button("Live preview"), "Request live preview")
      expect(any("Use paired iPhone?"), "Explicit disclosure")
      record("watch-html-choice")
      expect(button("Cancel"), "Keep on Watch")
      button("Cancel").tap()
      hit(button("Done"), "Close preview")
      launch(chat: String(mainChat.dropLast(2)) + "39")
      expect(any("Trail plan"), "User markup stays code")
      XCTAssertFalse(button("Open Interactive HTML").exists)
    }

    func testAccessibleUserContent() {
      launch(chat: String(mainChat.dropLast(2)) + "23")
      expect(any("End of request."), "user text beyond the first 400 characters")
      launch(chat: String(mainChat.dropLast(2)) + "24")
      expect(any("report.md"), "attachment without prose")
    }

    func testLiveUpdateWhileReplyOpen() async throws {
      let chat = String(mainChat.dropLast(2)) + "19"
      launch(chat: chat)
      hit(button("Reply"), "open reply")
      let field = app.textFields["Message Refact"]
      expect(field, "reply field")
      let endpoint = try XCTUnwrap(URL(string: fixture + "v1/chats/" + chat + "/commands"))
      var request = URLRequest(url: endpoint)
      request.httpMethod = "POST"
      request.setValue("application/json", forHTTPHeaderField: "Content-Type")
      request.httpBody = try JSONSerialization.data(withJSONObject: [
        "type": "user_message", "client_request_id": UUID().uuidString, "content": "Incoming update",
      ])
      let (_, response) = try await URLSession.shared.data(for: request)
      XCTAssertEqual((response as? HTTPURLResponse)?.statusCode, 202)
      XCTAssertFalse(app.buttons["close-sheet"].waitForNonExistence(timeout: 2))
      hit(app.buttons["close-sheet"], "close reply")
      expect(any("Fixture reply"), "concurrent reply delivered")
      goBack("live reply")
      hit(alertsButton, "alerts")
      hit(button("Turn ended"), "open completed chat")
      expect(title("Build check"), "returned to correct chat")
    }

    func testNestedTable() {
      launch(chat: String(mainChat.dropLast(2)) + "34")
      hit(button("Open table"), "nested table")
      expect(title("Table"), "nested table title")
      expect(app.scrollViews["watch-reader"].staticTexts.matching(NSPredicate(format: "label CONTAINS 'Loaded'")).firstMatch,
        "nested value")
      hit(button("Done"), "close nested table")
    }

    func testReadTableBeyondPreview() {
      launch(chat: String(mainChat.dropLast(2)) + "26")
      let table = button("Open table")
      expect(table, "table preview")
      XCTAssertFalse(any("Needs review").exists)
      if !table.isHittable { XCUIDevice.shared.rotateDigitalCrown(delta: -1, velocity: .fast) }
      hit(table, "table reader")
      expect(title("Table"), "table reader title")
      expect(any("Row 1"), "first row")
      record("table-reader")
      reveal(any("Needs review"), "fourth row result")
      record("table-fourth")
      hit(button("Done"), "close table")
      expect(button("Reply"), "chat restored")
    }

    func testToolOnlyChat() {
      launch(chat: String(mainChat.dropLast(2)) + "27")
      expect(any("No messages to show"), "neutral empty state")
      expect(button("Reply"), "reply")
      XCTAssertFalse(button("Ran swift test").exists)
      XCTAssertFalse(button("Open tool details").exists)
    }

    func testNativeGraphics() {
      launch(chat: String(mainChat.dropLast(2)) + "22")
      let graphic = button("SVG drawing")
      expect(graphic, "native chart")
      XCTAssertTrue((graphic.value as? String)?.contains("Watch, 6") == true)
      XCTAssertGreaterThan(graphic.frame.width, app.frame.width * 0.75)
      XCTAssertGreaterThan(graphic.frame.height, 60)
      XCTAssertLessThanOrEqual(graphic.frame.maxY, button("Reply").frame.minY)
      record("watch-chart")
      hit(graphic, "enlarge chart")
      expect(app.buttons["close-sheet"], "close chart")
      record("watch-chart-large")
      hit(app.buttons["close-sheet"], "close chart")
      expect(button("Reply"), "back in chat")
    }

    func testSequence() {
      launch(chat: String(mainChat.dropLast(2)) + "21")
      let diagram = any("Sequence diagram")
      expect(diagram, "sequence")
      XCTAssertTrue((diagram.value as? String)?.contains("subscription_ack, snapshot") == true)
      record("watch-sequence")
    }

    func testQuestionResponse() {
      launch(chat: String(mainChat.dropLast(2)) + "14")
      hit(button("Answer questions"), "answer")
      expect(any("Notify the team?"), "question")
      hit(app.buttons["No"], "explicit No")
      record("watch-response")
      hit(button("Submit response"), "submit")
      expect(any("every decision is in"), "receipt")
      expect(button("Reply"), "reply restored")
    }

    func testTypedReply() {
      launch(chat: String(mainChat.dropLast(2)) + "04")
      hit(button("Reply"), "open composer")
      let field = app.textFields["Message Refact"]
      hit(field, "activate keyboard")
      app.typeText("Watch reply")
      if app.buttons["Done"].isHittable { app.buttons["Done"].tap() }
      record("watch-draft")
      hit(button("Send message"), "send")
      expect(any("Fixture reply to “Watch reply”"), "server response")
      expect(button("Reply"), "reader restored")
      record("watch-replied")
    }

    func testComposerIdleState() {
      launch(chat: mainChat)
      let field = app.textFields["Message Refact"]
      let reply = button("Reply")
      expect(reply, "reply button")
      XCTAssertFalse(app.buttons["latest-message-actions"].exists)
      XCTAssertFalse(field.exists)
      hit(button("Reply"), "open reply")
      expect(field, "composer field")
      XCTAssertTrue(field.isHittable, "composer field hittable")
      let send = button("Send message")
      expect(send, "send button")
      XCTAssertFalse(send.isEnabled, "send enabled with empty draft")
      XCTAssertGreaterThanOrEqual(send.frame.width, 32, "send target too small")
      record("composer")
      hit(app.buttons["close-sheet"], "close composer")
      expect(button("Reply"), "back to reader")
      XCTAssertFalse(field.exists)
    }

    func testReaderKeepsHistoryFailureOutOfTheWay() {
      launch(chat: String(mainChat.dropLast(2)) + "18")
      let tail = app.staticTexts.matching(NSPredicate(format: "label CONTAINS 'without waiting'")).firstMatch
      expect(tail, "complete last paragraph")
      let retry = button("Retry earlier messages")
      expect(retry, "earlier page failure")
      record("reader-latest")
      XCTAssertFalse(retry.isHittable)
      XCTAssertFalse(app.textFields["Message Refact"].exists)
      XCTAssertGreaterThan(tail.frame.height, 60)
      XCTAssertGreaterThan(tail.frame.width, app.frame.width * 0.80)
      XCTAssertLessThanOrEqual(tail.frame.maxY, button("Reply").frame.minY + 2)
      XCUIDevice.shared.rotateDigitalCrown(delta: -3, velocity: .fast)
      expect(button("Latest"), "jump to latest")
      XCTAssertTrue(retry.isHittable)
      record("reader-earlier")
      hit(button("Latest"), "return to latest")
      XCTAssertTrue(tail.isHittable)
      XCTAssertFalse(retry.isHittable)
    }

    func testChatOnly() {
      launch()
      expect(alertsButton, "alerts")
      for name in ["Explore", "New chat", "Agents", "Files", "Apps", "Browser", "Git", "Python workspace", "Workspaces"] {
        XCTAssertFalse(app.buttons[name].exists, name)
      }
      hit(alertsButton, "alerts")
      expect(any("No new alerts"), "no historical replay")
      record("watch-alerts")
      hit(button("Done"), "close")
      expect(title("Chats"), "chat picker")
    }

    func testDecisionsReviewSheet() {
      launch(chat: decideChat)
      expect(any("go-ahead"), "assistant message")
      XCTAssertFalse(button("Ran rm").exists)
      hit(button("Answer questions"), "answer questions")
      record("decisions-review")
      let beta = app.buttons["beta"]
      hit(beta, "choose beta channel")
      XCTAssertGreaterThanOrEqual(beta.frame.height, 32, "single-choice row crushed: \(beta.frame)")
      XCTAssertTrue(beta.isSelected, "beta not marked selected")
      XCTAssertFalse(app.buttons["stable"].isSelected, "stable selected together with beta")
      let yes = app.buttons["Yes"]
      hit(yes, "answer Yes")
      XCTAssertTrue(yes.isSelected, "Yes not marked selected")
      XCTAssertFalse(app.buttons["No"].isSelected, "No selected together with Yes")
      let ios = app.buttons["iOS"]
      hit(ios, "select iOS sign-off")
      let on = NSPredicate(format: "selected == true")
      let toggled = XCTWaiter().wait(for: [XCTNSPredicateExpectation(predicate: on, object: ios)], timeout: 4)
      record("decisions-review-toggle")
      XCTAssertEqual(toggled, .completed, "iOS sign-off not selected")
      XCTAssertFalse(app.buttons["macOS"].isSelected, "macOS selected without a tap")
      hit(app.buttons["Engine"], "select Engine sign-off")
      XCTAssertTrue(app.buttons["Engine"].isSelected, "Engine sign-off not selected")
      XCTAssertTrue(ios.isSelected, "multi-select dropped iOS when Engine was chosen")
      hit(ios, "deselect iOS sign-off")
      let off = NSPredicate(format: "selected == false")
      let cleared = XCTWaiter().wait(for: [XCTNSPredicateExpectation(predicate: off, object: ios)], timeout: 4)
      XCTAssertEqual(cleared, .completed, "iOS sign-off did not deselect")
      record("decisions-review-answered")
      reveal(app.buttons["Send Answers"], "Send Answers")
      for name in ["Confirm", "Stop Script", "Deny", "Allow once"] { XCTAssertFalse(button(name).exists) }
      hit(app.buttons["Send Answers"], "submit answers")
      expect(button("Reply"), "returned to chat, no approvals")
      XCTAssertFalse(button("Review requests").exists)
    }

    // MARK: Disconnect and picker

    func testDisconnectCancel() {
      launch()
      expect(alertsButton, "chat list")
      hit(button("Disconnect"), "Disconnect")
      expect(any("Disconnect and clear local drafts?"), "confirmation")
      record("disconnect-confirm")
      let cancel = app.buttons.matching(
        NSPredicate(format: "label == 'Cancel' OR identifier == 'AX_ActionContentControllerCancelButton'")
      ).firstMatch
      hit(cancel, "cancel disconnect")
      expect(title("Chats"), "still connected")
      XCTAssertFalse(any("Connect to Refact").exists, "disconnected after cancel")
    }

    func testDisconnectToPicker() {
      launch()
      expect(alertsButton, "chat list")
      hit(button("Disconnect"), "Disconnect")
      expect(any("Disconnect and clear local drafts?"), "confirmation")
      let confirm = app.buttons.matching(NSPredicate(format: "label == 'Disconnect'")).firstMatch
      hit(confirm, "confirm disconnect")
      expect(any("Connect to Refact"), "server picker")
      XCTAssertFalse(alertsButton.exists, "workspace still visible")
      record("server-picker")
      reveal(button("Connect"), "Connect button")
      record("server-picker-scrolled")
    }
  }
#endif
