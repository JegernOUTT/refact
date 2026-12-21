#if os(iOS)
import XCTest

/// Click-through QA for the interactive Apps panel and the project Browser against the synthetic
/// loopback fixture (`fixture.py --interactive` with `surfaces.py`). Nothing leaves the machine: apps are
/// fixture HTML, browser pages are fixture-drawn PNG frames for a fake `fixture.test` site, and no test
/// touches the clipboard or opens external links.
@MainActor
final class SurfaceTests: XCTestCase {
  let app = XCUIApplication()
  static let project =
    ProcessInfo.processInfo.environment["REFACT_SURFACE_FIXTURE"] ?? "http://127.0.0.1:57434/p/fixture/"
  nonisolated static let chat = "5eed0000-0000-4000-8000-000000000001"

  // MARK: Helpers

  func launch(chat: String? = SurfaceTests.chat) {
    continueAfterFailure = false
    app.launchArguments = ["-RefactProject", Self.project]
    if let chat { app.launchArguments += ["-RefactChat", chat] }
    app.launch()
    XCTAssertTrue(app.buttons["Explore"].waitForExistence(timeout: 10))
  }

  func record(_ name: String, tree: Bool = false) {
    if tree { print("VIEW \(name)\n\(app.debugDescription)\nENDVIEW") }
    let image = XCTAttachment(screenshot: app.screenshot())
    image.name = name
    image.lifetime = .keepAlways
    add(image)
  }

  func button(_ label: String) -> XCUIElement {
    app.buttons.matching(NSPredicate(format: "label BEGINSWITH %@", label)).firstMatch
  }

  func hit(_ label: String, file: StaticString = #filePath, line: UInt = #line) {
    let element = button(label)
    XCTAssertTrue(element.waitForExistence(timeout: 6), "missing button \(label)", file: file, line: line)
    XCTAssertTrue(element.isEnabled, "disabled button \(label)", file: file, line: line)
    element.tap()
    print("HIT \(label)")
  }

  func any(_ text: String, in root: XCUIElement? = nil) -> XCUIElement {
    (root ?? app).descendants(matching: .any)
      .matching(NSPredicate(format: "label CONTAINS[c] %@ OR value CONTAINS[c] %@", text, text)).firstMatch
  }

  func see(_ text: String, in root: XCUIElement? = nil, timeout: TimeInterval = 8,
           file: StaticString = #filePath, line: UInt = #line) {
    XCTAssertTrue(any(text, in: root).waitForExistence(timeout: timeout), "missing \(text)", file: file, line: line)
  }

  func gone(_ element: XCUIElement, timeout: TimeInterval = 6, _ what: String,
            file: StaticString = #filePath, line: UInt = #line) {
    let done = expectation(for: NSPredicate(format: "exists == false"), evaluatedWith: element)
    XCTAssertEqual(XCTWaiter().wait(for: [done], timeout: timeout), .completed, "still present: \(what)",
                   file: file, line: line)
  }

  func explore(_ name: String) {
    hit("Explore")
    hit(name)
  }

  /// Polls until `check` holds; returns whether it did.
  func eventually(_ timeout: TimeInterval = 8, _ check: () -> Bool) -> Bool {
    let end = Date().addingTimeInterval(timeout)
    repeat {
      if check() { return true }
      RunLoop.current.run(until: Date().addingTimeInterval(0.25))
    } while Date() < end
    return check()
  }

  // MARK: Apps

  var web: XCUIElement { app.webViews.firstMatch }

  /// The counter's big number: the only purely numeric text in the Counter app.
  func counter() -> String? {
    let numbers = web.staticTexts.matching(NSPredicate(format: "label MATCHES %@", "^-?[0-9]+$"))
    return numbers.count == 0 ? nil : numbers.firstMatch.label
  }

  func expectCount(_ value: Int, file: StaticString = #filePath, line: UInt = #line) {
    let ok = eventually { counter() == String(value) }
    XCTAssertTrue(ok, "counter shows \(counter() ?? "nothing"), expected \(value)", file: file, line: line)
  }

  func tapWeb(_ label: String, file: StaticString = #filePath, line: UInt = #line) {
    let element = web.buttons[label]
    XCTAssertTrue(element.waitForExistence(timeout: 10), "missing web button \(label)", file: file, line: line)
    element.tap()
    print("WEB \(label)")
  }

  func testAppsCatalogDetailsAndRemoveCancel() {
    launch()
    explore("Apps")
    see("3 apps")
    for name in ["Counter", "Notes", "Release dashboard"] { see(name) }
    see("Interactive counter with host actions")
    see("Published")
    see("Draft")
    record("apps-catalog", tree: true)
    XCTAssertTrue(button("Open Counter").isEnabled)
    XCTAssertTrue(button("Open Notes").isEnabled)
    XCTAssertTrue(button("Open Release dashboard").exists)
    XCTAssertFalse(button("Open Release dashboard").isEnabled, "an unpublished draft must not open")

    hit("Details for Counter")
    see("Details — Counter")
    see("counter-r1")
    see("index.html")
    see("No connectors declared.")
    see("Project inventory complete.")
    record("apps-details")
    hit("Done")
    gone(any("Details — Counter"), "details sheet")

    hit("Details for Release dashboard")
    see("Not published")
    hit("Done")

    hit("Remove Release dashboard")
    see("Remove Release dashboard?")
    see("permanently deletes its app files")
    XCTAssertTrue(button("Confirm removal").waitForExistence(timeout: 4))
    record("apps-remove")
    hit("Cancel")
    gone(any("Remove Release dashboard?"), "remove sheet")
    see("3 apps")

    hit("Refresh apps")
    see("3 apps")
  }

  func testCounterAppPinnedToChat() {
    launch()
    explore("Apps")
    hit("Open Counter")
    see("Pinned to this chat")
    XCTAssertTrue(web.waitForExistence(timeout: 15), "app web view")
    XCTAssertTrue(web.buttons["Increment"].waitForExistence(timeout: 15), "counter page loaded")
    see("Pinned to chat", in: web, timeout: 10)  // the SDK's ready() reported a binding
    see("revision", in: web)
    record("counter-open", tree: true)

    tapWeb("Reset")
    expectCount(0)
    tapWeb("Increment")
    expectCount(1)
    tapWeb("Increment")
    expectCount(2)
    tapWeb("Double on host")
    expectCount(4)
    see("Host doubled to 4", in: web)
    tapWeb("Decrement")
    expectCount(3)
    tapWeb("Send pulse")
    see("Pulse #", in: web, timeout: 10)
    record("counter-used")

    hit("Reload app")
    XCTAssertTrue(web.buttons["Increment"].waitForExistence(timeout: 15), "reloaded")
    expectCount(3)  // state is persisted per chat binding
    record("counter-reloaded")

    hit("Back to apps")
    see("3 apps")
    see("Pinned")
    record("apps-pinned")
  }

  func testNotesAppStagesChatContext() {
    launch()
    explore("Apps")
    hit("Open Notes")
    see("Pinned to this chat")
    XCTAssertTrue(web.waitForExistence(timeout: 15), "app web view")
    let box = web.textViews.firstMatch
    XCTAssertTrue(box.waitForExistence(timeout: 15), "note text area")
    // ready() loaded the binding's state into the text area (seeded or saved by an earlier run).
    XCTAssertTrue(eventually(10) { !((box.value as? String) ?? "").isEmpty }, "note state loaded")
    see("Saved revision", in: web, timeout: 10)
    let marker = "qa\(Int(Date().timeIntervalSince1970) % 100000)"
    box.tap()
    box.typeText(" " + marker)
    XCTAssertTrue(eventually { (box.value as? String)?.contains(marker) == true }, "typed note")
    let revision = any("Saved revision", in: web).label
    tapWeb("Save note")
    XCTAssertTrue(eventually { let now = any("Saved revision", in: web); return now.exists && now.label != revision },
                  "save bumps the revision past \(revision)")
    record("notes-saved")

    tapWeb("Stage as chat context")
    see("Staged for the next message", in: web, timeout: 10)
    see("Preview app context: Fixture note", timeout: 10)
    record("notes-staged", tree: true)

    hit("Reload app")
    let reloaded = web.textViews.firstMatch
    XCTAssertTrue(reloaded.waitForExistence(timeout: 15), "reloaded note")
    XCTAssertTrue(eventually(10) { (reloaded.value as? String)?.contains(marker) == true },
                  "saved note survives reload: \(String(describing: reloaded.value))")

    hit("Preview app context: Fixture note")
    see(marker)
    XCTAssertFalse(any("will not be sent").exists, "staged app context must be sendable (valid host ticket)")
    record("notes-context-preview")
    hit("Remove context")
    gone(button("Preview app context: Fixture note"), "staged context after removal")
    hit("Close app")
    see("3 apps")
  }

  func testStandaloneAppWithoutChat() {
    launch(chat: nil)
    explore("Apps")
    see("3 apps")
    hit("Open Counter")
    XCTAssertTrue(web.waitForExistence(timeout: 15), "app web view")
    XCTAssertTrue(web.buttons["Increment"].waitForExistence(timeout: 15), "counter page loaded")
    see("Standalone view", in: web, timeout: 10)
    XCTAssertFalse(any("Pinned to this chat").exists, "standalone apps are not pinned")
    XCTAssertFalse(any("Read-only").exists, "owners get a live standalone view")
    tapWeb("Reset")
    expectCount(0)
    tapWeb("Increment")
    expectCount(1)
    record("counter-standalone")
    hit("Close app")
    see("3 apps")
    XCTAssertFalse(any("Pinned").exists, "no pins without a chat")
  }

  // MARK: Browser

  var page: XCUIElement {
    app.descendants(matching: .any).matching(NSPredicate(format: "label == %@", "Live browser page")).firstMatch
  }

  func shown(_ title: String, file: StaticString = #filePath, line: UInt = #line) {
    see("Live browser page: \(title)", timeout: 10, file: file, line: line)
  }

  /// Taps the page at CSS-pixel coordinates: the pane sizes the viewport, so points map 1:1.
  func tapPage(_ x: CGFloat, _ y: CGFloat) {
    page.coordinate(withNormalizedOffset: .zero).withOffset(CGVector(dx: x, dy: y)).tap()
    print("PAGE \(x),\(y)")
  }

  func pixels() -> Data { page.screenshot().pngRepresentation }

  func expectRepaint(from before: Data, _ what: String, file: StaticString = #filePath, line: UInt = #line) {
    XCTAssertTrue(eventually(8) { pixels() != before }, "page did not repaint after \(what)", file: file, line: line)
  }

  func go(_ address: String, file: StaticString = #filePath, line: UInt = #line) {
    let field = app.textFields["Address"]
    XCTAssertTrue(field.waitForExistence(timeout: 6), "address field", file: file, line: line)
    field.tap()
    // Put the caret after the current address (it fits the field) and erase it.
    field.coordinate(withNormalizedOffset: CGVector(dx: 0.97, dy: 0.5)).tap()
    if let old = field.value as? String, !old.isEmpty, old != field.placeholderValue {
      field.typeText(String(repeating: XCUIKeyboardKey.delete.rawValue, count: old.count + 2))
    }
    let left = (field.value as? String) ?? ""
    XCTAssertTrue(left.isEmpty || left == field.placeholderValue, "address not cleared: \(left)", file: file, line: line)
    field.typeText(address + "\n")
  }

  func menu(_ item: String) {
    hit("Browser options")
    hit(item)
  }

  func tab(_ title: String) -> XCUIElement {
    app.buttons.matching(NSPredicate(format: "label == %@ OR label ENDSWITH %@", title, ", " + title)).firstMatch
  }

  func closers(_ title: String) -> Int {
    app.buttons.matching(NSPredicate(format: "label == %@", "Close " + title)).count
  }

  func testBrowserClickThrough() {
    launch()
    explore("Browser")
    let start = button("Start browser")
    if start.waitForExistence(timeout: 6) {
      see("Browser Not Running")
      record("browser-stopped")
      start.tap()
      print("STARTED browser")
    } else {
      print("BROWSER already running")
    }
    XCTAssertTrue(page.waitForExistence(timeout: 15), "live page")
    see("Opened by an agent, Form - fixture")  // the fixture's agent tab
    record("browser-running", tree: true)

    let blank = closers("New tab")
    menu("New Tab")
    XCTAssertTrue(eventually { closers("New tab") == blank + 1 }, "new blank tab chip")
    go("fixture.test/")  // no scheme: normalized to https
    shown("Fixture home")
    XCTAssertEqual(app.textFields["Address"].value as? String, "https://fixture.test/")
    XCTAssertTrue(any("Secure connection").waitForExistence(timeout: 4))
    record("browser-home")

    tapPage(60, 178)  // "Counter page" link
    shown("Counter - fixture")
    XCTAssertEqual(app.textFields["Address"].value as? String, "https://fixture.test/counter")
    var before = pixels()
    tapPage(180, 227)  // "Reset"
    _ = eventually(3) { pixels() != before }  // already 0 on a fresh tab: no repaint needed
    before = pixels()
    tapPage(106, 227)  // "+1"
    expectRepaint(from: before, "+1")
    before = pixels()
    tapPage(106, 227)
    expectRepaint(from: before, "second +1")
    before = pixels()
    tapPage(48, 227)  // "-1"
    expectRepaint(from: before, "-1")
    record("browser-counter-1")

    tapPage(60, 278)  // "Back to home" link
    shown("Fixture home")
    hit("Back")
    shown("Counter - fixture")
    hit("Forward")
    shown("Fixture home")
    hit("Reload")
    shown("Fixture home")

    go("https://fixture.test/form")
    shown("Form - fixture")
    before = pixels()
    tapPage(35, 222)  // subscribe checkbox
    expectRepaint(from: before, "checkbox")
    before = pixels()
    tapPage(120, 172)  // name field
    expectRepaint(from: before, "focus")
    menu("Show Keyboard")
    XCTAssertTrue(app.keyboards.firstMatch.waitForExistence(timeout: 6), "software keyboard for the page")
    before = pixels()
    app.typeText("Ada")
    expectRepaint(from: before, "typing")
    before = pixels()
    app.typeText("\n")  // Enter submits the focused field
    expectRepaint(from: before, "submit")
    record("browser-form-submitted")
    menu("Hide Keyboard")
    gone(app.keyboards.firstMatch, "keyboard")

    go("https://fixture.test/long")
    shown("Long page - fixture")
    before = pixels()
    page.swipeUp()
    expectRepaint(from: before, "scroll")
    record("browser-long-scrolled")

    menu("Zoom In")
    hit("Browser options")
    see("Zoom 110%")
    record("browser-zoom-menu")
    hit("Actual Size")
    hit("Browser options")
    see("Zoom 100%")
    hit("Reload Ignoring Cache")
    shown("Long page - fixture")

    let agent = tab("Form - fixture")
    XCTAssertTrue(agent.waitForExistence(timeout: 4), "agent tab chip")
    agent.tap()
    shown("Form - fixture")
    let mine = tab("Long page - fixture")
    XCTAssertTrue(mine.waitForExistence(timeout: 4), "my tab chip")
    mine.tap()
    shown("Long page - fixture")
    let open = closers("Long page - fixture")
    hit("Close Long page - fixture")
    XCTAssertTrue(eventually { closers("Long page - fixture") == open - 1 }, "closed tab")
    record("browser-closed-tab")
  }
}
#endif
