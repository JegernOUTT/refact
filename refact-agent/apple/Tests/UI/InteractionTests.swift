import XCTest

@MainActor
final class InteractionTests: XCTestCase {
  let app = XCUIApplication()
  #if os(macOS)
    let port = 57433
  #elseif os(watchOS)
    let port = 57432
  #else
    let port = 57431
  #endif

  func launch(chat: Bool = true) {
    continueAfterFailure = false
    app.launchArguments = ["-RefactProject", "http://127.0.0.1:\(port)/p/fixture/"]
    if chat { app.launchArguments += ["-RefactChat", "5eed0000-0000-4000-8000-000000000001"] }
    app.launch()
  }

  func testHistoryReadingPosition() async throws { try await checkHistory(rich: false) }
  func testRichHistoryReadingPosition() async throws { try await checkHistory(rich: true) }

  private func checkHistory(rich: Bool) async throws {
    continueAfterFailure = false
    let root = "http://127.0.0.1:\(port)/p/fixture/"
    func gate(_ release: Bool) async throws {
      var request = URLRequest(url: try XCTUnwrap(URL(string: root + "v1/test/history-gate")))
      request.httpMethod = "POST"
      request.httpBody = try JSONSerialization.data(withJSONObject: ["release": release])
      let (_, response) = try await URLSession.shared.data(for: request)
      XCTAssertEqual((response as? HTTPURLResponse)?.statusCode, 200)
    }
    func requested() async throws -> Bool {
      let url = try XCTUnwrap(URL(string: root + "v1/test/history-request"))
      let (data, _) = try await URLSession.shared.data(from: url)
      return try JSONDecoder().decode([String: Bool].self, from: data)["requested"] == true
    }
    func line(_ n: Int) -> XCUIElement {
      let text = "Line \(n)."
      return app.staticTexts.matching(NSPredicate(format: "label CONTAINS %@ OR value CONTAINS %@", text, text)).firstMatch
    }
    func move(earlier: Bool) {
      #if os(macOS)
        let viewport = app.scrollViews["conversation-scroll"].firstMatch
        XCTAssertTrue(viewport.exists)
        viewport.scroll(byDeltaX: 0, deltaY: earlier ? 2400 : -120)
      #elseif os(watchOS)
        XCUIDevice.shared.rotateDigitalCrown(delta: earlier ? -6 : 0.35, velocity: .fast)
      #else
        let a = app.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: earlier ? 0.2 : 0.55))
        let b = app.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: earlier ? 0.72 : 0.38))
        a.press(forDuration: 0.06, thenDragTo: b, withVelocity: earlier ? .fast : .slow, thenHoldForDuration: earlier ? 0 : 0.3)
      #endif
    }
    try await gate(false)
    app.launchArguments = ["-RefactProject", root, "-RefactChat", "5eed0000-0000-4000-8000-0000000000" + (rich ? "37" : "36")]
    app.launch()
    XCTAssertTrue(line(2079).wait(for: \.isHittable, toEqual: true, timeout: 8))
    for _ in 0..<5 {
      move(earlier: true)
      if line(2048).wait(for: \.isHittable, toEqual: true, timeout: 1.5) { break }
    }
    let pending = try await requested()
    print("PREFETCH", pending, line(2048).isHittable, line(2079).isHittable)
    XCTAssertTrue(pending)
    XCTAssertTrue(line(2048).isHittable)
    if rich { record("loading-archive") }
    move(earlier: false)
    try await Task.sleep(for: .milliseconds(500))
    XCTAssertFalse(line(2048).isHittable)
    let n = try XCTUnwrap((2049...2078).first { line($0).exists && line($0).isHittable })
    let row = line(n)
    let y = row.frame.minY
    print("ANCHOR before", n, y, "atTop", line(2048).isHittable)
    try await gate(true)
    try await Task.sleep(for: .milliseconds(1500))
    let loadedY = row.exists ? row.frame.minY : -1
    let visible = row.exists && row.isHittable
    print("ANCHOR after", n, loadedY, "visible", visible)
    if !visible || abs(loadedY - y) > 2 { record("anchor-failure") }
    XCTAssertTrue(visible)
    XCTAssertEqual(loadedY, y, accuracy: 2)
    XCTAssertEqual(row.frame.minY, y, accuracy: 2)
    if rich {
      let marker = app.staticTexts.matching(NSPredicate(format: "label CONTAINS 'Batch 127 complete.' OR value CONTAINS 'Batch 127 complete.'")).firstMatch
      #if os(macOS)
        app.scrollViews["conversation-scroll"].firstMatch.scroll(byDeltaX: 0, deltaY: 350)
      #elseif os(watchOS)
        XCUIDevice.shared.rotateDigitalCrown(delta: -0.7, velocity: .fast)
      #else
        let a = app.coordinate(withNormalizedOffset: CGVector(dx: 0.52, dy: 0.3))
        let b = app.coordinate(withNormalizedOffset: CGVector(dx: 0.52, dy: 0.65))
        a.press(forDuration: 0.06, thenDragTo: b, withVelocity: .slow, thenHoldForDuration: 0.3)
      #endif
      XCTAssertTrue(marker.waitForExistence(timeout: 5))
      let firstY = marker.frame.minY
      try await Task.sleep(for: .seconds(2))
      print("RICH stable", firstY, marker.frame.minY)
      XCTAssertEqual(marker.frame.minY, firstY, accuracy: 2)
      #if os(watchOS)
        XCTAssertTrue(app.buttons["SVG drawing"].firstMatch.exists)
        XCTAssertFalse(app.buttons.matching(NSPredicate(format: "label CONTAINS '9 calls'")).firstMatch.exists)
      #else
        for label in ["SVG actions", "HTML actions", "Mermaid actions"] {
          XCTAssertTrue(app.buttons[label].firstMatch.exists || app.menuButtons[label].firstMatch.exists, label)
        }
      #endif
      record("rich-boundary")
      for _ in 0..<3 { move(earlier: true) }
      record("rich-archive")
      hit(app.buttons["Latest"].firstMatch, "Latest")
      let atLatest = line(2079).wait(for: \.isHittable, toEqual: true, timeout: 6)
      if !atLatest { record("latest-failure") }
      XCTAssertTrue(atLatest)
      return
    }
    move(earlier: true)
    let older = app.staticTexts.matching(NSPredicate(format: "label MATCHES '.*Line (19..|20[0-3].|204[0-7])\\..*' OR value MATCHES 'Line (19..|20[0-3].|204[0-7])\\.'")).firstMatch
    XCTAssertTrue(older.waitForExistence(timeout: 5))
  }

  func record(_ name: String) {
    print("VIEW \(name)\n\(app.debugDescription)\nENDVIEW")
    #if os(macOS)
      let image = XCTAttachment(screenshot: app.windows.firstMatch.screenshot())
    #else
      let image = XCTAttachment(screenshot: app.screenshot())
    #endif
    image.name = name
    image.lifetime = .keepAlways
    add(image)
  }

  func hit(_ element: XCUIElement, _ name: String) {
    XCTAssertTrue(element.waitForExistence(timeout: 5), name)
    XCTAssertTrue(element.isEnabled, name)
    #if os(macOS)
      element.click()
    #else
      element.tap()
    #endif
    print("HIT \(name)")
  }

  #if os(macOS)
    func testInlineCode() {
      continueAfterFailure = false
      app.launchArguments = ["-RefactProject", "http://127.0.0.1:57433/p/fixture/",
                             "-RefactChat", "5eed0000-0000-4000-8000-000000000020"]
      app.launch()
      hit(app.buttons["Wrap long lines"].firstMatch, "Wrap long lines")
      XCTAssertTrue(app.buttons["Copy code"].firstMatch.exists)
      XCTAssertTrue(app.buttons["Scroll long lines"].firstMatch.exists)
      XCTAssertTrue(app.buttons["SVG actions"].firstMatch.exists || app.menuButtons["SVG actions"].firstMatch.exists)
      let source = app.staticTexts.matching(NSPredicate(format: "value CONTAINS 'struct Build {' AND value CONTAINS 'let passed = true'")).firstMatch
      XCTAssertTrue(source.waitForExistence(timeout: 5))
      record("mac-code")
      hit(app.buttons["Scroll long lines"].firstMatch, "Scroll long lines")
    }

    func testSequenceDrawing() {
      continueAfterFailure = false
      app.launchArguments = ["-RefactProject", "http://127.0.0.1:57433/p/fixture/",
                             "-RefactChat", "5eed0000-0000-4000-8000-000000000021"]
      app.launch()
      let message = app.images.matching(NSPredicate(format: "label CONTAINS 'Sequence diagram' AND value CONTAINS 'GET v1/event-bus'")).firstMatch
      let painted = message.waitForExistence(timeout: 10)
      record("mac-sequence")
      XCTAssertTrue(painted)
    }

    func testNativeChatControls() {
      launch()
      let settings = app.buttons["Chat settings"].firstMatch
      XCTAssertTrue(settings.waitForExistence(timeout: 8))
      XCTAssertFalse(app.buttons["Mode"].exists)
      let scrolled = app.images.matching(NSPredicate(format: "label CONTAINS 'Sequence diagram' AND value CONTAINS 'subscription_ack'")).firstMatch
      XCTAssertTrue(scrolled.waitForExistence(timeout: 10))
      XCTAssertGreaterThan(scrolled.frame.height, 200)
      record("native-mac")
      hit(settings, "Chat settings")
      record("mac-settings")
      XCTAssertTrue(app.buttons["Model"].firstMatch.waitForExistence(timeout: 4))
      XCTAssertFalse(app.buttons["Mode"].exists)
      hit(app.buttons["Done"].firstMatch, "Close settings")
      hit(app.buttons["Split right"].firstMatch, "Split right")
      let zoom = app.buttons["Zoom pane"].firstMatch
      XCTAssertTrue(zoom.waitForExistence(timeout: 4))
      record("mac-split")
      hit(zoom, "Zoom pane")
      hit(app.buttons["Restore panes"].firstMatch, "Restore panes")
      XCTAssertTrue(zoom.waitForExistence(timeout: 4))
    }
  #endif

  #if os(watchOS)
  func testMessagesWithoutTools() {
    launch()
    let prose = app.staticTexts.matching(NSPredicate(format: "label CONTAINS 'bus tests passed'" )).firstMatch
    XCTAssertTrue(prose.waitForExistence(timeout: 8))
    XCTAssertFalse(app.buttons["2 calls"].exists)
    XCTAssertFalse(app.buttons["Message actions"].exists)
    record("watch-messages")
  }
  #else
  func testToolRun() {
    launch()
    let run = app.buttons.containing(NSPredicate(format: "label CONTAINS '2 calls' OR title CONTAINS '2 calls'")).firstMatch
    _ = run.waitForExistence(timeout: 7)
    record("conversation")
    hit(run, "Show two calls")
    record("tools")
  }
  #endif
}
