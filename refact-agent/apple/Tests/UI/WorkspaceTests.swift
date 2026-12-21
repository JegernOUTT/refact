#if os(iOS)
import XCTest

/// iPhone click-through of the synthetic terminal, worktree, quota and compression surfaces served by
/// `Tests/Support/workspace.py` (fixture port 57431, chat ...0005). Nothing runs a real command.
@MainActor
final class WorkspaceTests: XCTestCase {
  let app = XCUIApplication()

  func launch(_ id: String = "05") {
    continueAfterFailure = false
    app.launchArguments = [
      "-RefactProject", "http://127.0.0.1:57431/p/fixture/",
      "-RefactChat", "5eed0000-0000-4000-8000-0000000000" + id,
    ]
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

  func element(_ id: String) -> XCUIElement { app.descendants(matching: .any)[id].firstMatch }

  func tap(_ id: String) {
    let target = element(id)
    XCTAssertTrue(target.waitForExistence(timeout: 5), id)
    target.tap()
    print("HIT \(id)")
  }

  func hit(_ label: String) {
    let target = app.buttons.matching(NSPredicate(format: "label BEGINSWITH %@", label)).firstMatch
    XCTAssertTrue(target.waitForExistence(timeout: 5), label)
    target.tap()
    print("HIT \(label)")
  }

  func see(_ text: String, timeout: TimeInterval = 5) {
    let target = app.descendants(matching: .any)
      .matching(NSPredicate(format: "label CONTAINS[c] %@ OR value CONTAINS[c] %@", text, text)).firstMatch
    XCTAssertTrue(target.waitForExistence(timeout: timeout), text)
  }

  func testTerminalSessionEchoesWithoutExecuting() {
    launch()
    hit("Chat options")
    hit("Terminal")
    see("No terminal sessions")
    hit("New terminal")
    see("nothing is executed", timeout: 8)
    let input = element("terminal-input")
    XCTAssertTrue(input.waitForExistence(timeout: 5))
    input.tap()
    input.typeText("ls -la\n")
    see("'ls -la' was not executed", timeout: 8)
    record("terminal-echo")
    tap("terminal-interrupt")
    see("^C")
    record("terminal-interrupt")
    hit("Sessions")
    hit("Close Session")
    see("Stop and close")
    record("terminal-confirmation")
    hit("Cancel")
    XCTAssertTrue(input.waitForExistence(timeout: 4))
    XCTAssertTrue(input.isEnabled)
  }

  func testWorktreeScopeOffersOnlyChatCheckouts() {
    launch()
    hit("Chat settings")
    hit("Worktree scope")
    see("release-notes")
    see("old-spike")
    XCTAssertFalse(
      app.buttons.matching(NSPredicate(format: "label CONTAINS %@", "lockfile-audit")).firstMatch.exists,
      "task-managed checkouts are never offered")
    record("worktrees")
    hit("fixture/release-notes")
    hit("Attach fixture/release-notes")
    let updated = app.buttons.matching(NSPredicate(format: "label == 'Worktree scope' AND value CONTAINS 'release-notes'"))
    XCTAssertTrue(updated.firstMatch.waitForExistence(timeout: 5))
  }

  func testCompression() {
    launch()
    hit("Chat settings")
    hit("Compression")
    hit("Rebuild with LLM Summary")
    see("Summarize 2 messages")
    record("compression")
    app.buttons["Compress"].firstMatch.tap()
    see("Context compressed:")
  }

  func testProviderQuotaShowsSyntheticWindows() {
    launch()
    hit("Chat settings")
    hit("Provider usage")
    see("42%")
    record("quota")
  }
}
#endif
