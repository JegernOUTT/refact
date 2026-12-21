#if os(macOS)
  import AppKit
  import Testing

  @testable import RefactKit

  @Suite struct MacComposerTests {
    @Test func routesReturnWithoutStealingIMEOrPaneShortcuts() {
      func key(
        _ flags: NSEvent.ModifierFlags = [], code: UInt16 = 36, marked: Bool = false, repeating: Bool = false
      ) -> MacComposerKeys.Action {
        MacComposerKeys.action(keyCode: code, modifiers: flags, marked: marked, repeating: repeating)
      }
      #expect(key() == .send)
      #expect(key(.command) == .send)
      #expect(key([.numericPad, .capsLock], code: 76) == .send)
      #expect(key(.shift) == .newline)
      #expect(key(.option) == .newline)
      #expect(key(marked: true) == .system)
      #expect(key(.command, marked: true) == .system)
      #expect(key(.shift, marked: true) == .system)
      #expect(key([.command, .shift]) == .system)
      #expect(key(.control) == .system)
      #expect(key(code: 48) == .system)
      #expect(key(code: 53) == .collapse)
      #expect(key(code: 53, marked: true) == .system)
      #expect(key(.command, code: 53) == .system)
      #expect(key(repeating: true) == .ignore)
      #expect(key(.command, repeating: true) == .ignore)
    }

    @Test func respectsSplitPaneSize() {
      let collapsed = MacComposerLayout.height(expanded: false, limit: 68)
      let expanded = MacComposerLayout.height(expanded: true, limit: 68)
      #expect(collapsed < expanded && expanded <= 68)
      #expect(MacComposerLayout.height(expanded: true, limit: 210) == 210)
      #expect(MacComposerLayout.height(expanded: true, limit: 800) < 400)
      #expect(MacComposerLayout(width: 210).scrollTools)
      let narrow = MacComposerLayout(width: 308)
      #expect(!narrow.scrollTools)
      #expect(!narrow.showPermissionText && !narrow.showUsageText && !narrow.showQuotaText)
      let wide = MacComposerLayout(width: 680)
      #expect(wide.showPermissionText && wide.showUsageText && wide.showQuotaText)
    }

    @MainActor @Test func editorFitsWrappedTextAndTrailingCaretWithinPane() {
      let font = NSFont.systemFont(ofSize: 14)
      func height(_ draft: String, width: CGFloat = 300, limit: CGFloat = 200) -> CGFloat {
        MacComposerLayout.height(expanded: false, limit: limit) {
          MacComposerLayout.measure(draft, font: font, width: width)
        }
      }
      let single = height("Hello")
      #expect(height("") == single)
      #expect(height("Hello\n") > single)
      #expect(height("This text wraps in a narrow split pane", width: 100) > single)
      #expect(height("One\nTwo\nThree\nFour\nFive\nSix") <= 84)
      #expect(height("One\nTwo\nThree", limit: 40) == 40)
    }

    @Test func contextIgnoresTextDeltasButTracksUsageHistoryToolsAndLimits() {
      let caps = ComposerCatalog.caps(ComposerFixtures.standardCaps)
      var thread = JSON.object(["model": .string("openai/gpt-test")])
      var runtime = JSON.object(["streaming": .bool(true)])
      var row = JSON.object(["role": .string("assistant"), "_id": .string("reply")])
      func key() -> ComposerContextKey {
        let settings = ComposerSettings(thread: thread, caps: caps, started: true)
        return ComposerContextKey(messages: [row], runtime: runtime, settings: settings, caps: caps)
      }
      let initial = key()
      row["content"] = .string("partial answer")
      #expect(key() == initial)
      row["usage"] = .object(["prompt_tokens": .number(16000)])
      let usage = key()
      #expect(usage != initial)
      row["tool_calls"] = .array([.object(["id": .string("srvtoolu_1")])])
      let tools = key()
      #expect(tools != usage)
      runtime["history"] = .object(["revision": .string("new")])
      let revision = key()
      #expect(revision != tools)
      runtime["usage"] = .object(["prompt_tokens": .number(90000)])
      let total = key()
      #expect(total != revision)
      thread["context_tokens_cap"] = .number(32000)
      #expect(key() != total)
      #expect(key().limit == 32000)
      let gauge = ComposerState.context(messages: [row], thread: thread, caps: caps)
      #expect(gauge?.tokens == 16000 && gauge?.limit == 32000)
    }

    @Test func contextKeyFollowsAssistantToolsBehindAStableTail() {
      let caps = ComposerCatalog.caps(ComposerFixtures.standardCaps)
      let thread = JSON.object(["model": .string("openai/gpt-test"), "context_tokens_cap": .number(32000)])
      let settings = ComposerSettings(thread: thread, caps: caps, started: true)
      let tool = JSON.object(["role": .string("tool"), "_id": .string("tool")])
      var answer = JSON.object(["role": .string("assistant"), "usage": .object(["prompt_tokens": .number(31000)])])
      let plain = ComposerContextKey(messages: [answer, tool], runtime: .null, settings: settings, caps: caps)
      answer["tool_calls"] = .array([.object(["id": .string("srvtoolu_1")])])
      let rows = [answer, tool]
      let server = ComposerContextKey(messages: rows, runtime: .null, settings: settings, caps: caps)
      #expect(plain != server)
      #expect(!plain.suppressed && server.suppressed)
      #expect(ComposerState.context(messages: rows, thread: thread, caps: caps)?.suppressed == server.suppressed)
    }

    @Test func contextLimitOnlyUsesValidCatalogAndThreadCaps() {
      #expect(ComposerContextKey.limit(window: nil, cap: 12000) == nil)
      #expect(ComposerContextKey.limit(window: 32000, cap: -1) == 32000)
      #expect(ComposerContextKey.limit(window: 32000, cap: 64000) == 32000)
    }

    @Test func resolvesOnlyUnknownToolNamesUsingLatestCall() {
      let reasons: [JSON] = [
        .object(["tool_call_id": .string("one")]),
        .object(["tool_call_id": .string("two"), "tool_name": .string("explicit")]),
      ]
      func message(_ name: String) -> JSON {
        .object(["role": .string("assistant"), "tool_calls": .array(["one", "two"].map {
          .object(["id": .string($0), "function": .object(["name": .string(name)])])
        })])
      }
      let pauses = ComposerState.pauses(
        .object(["pause_reasons": .array(reasons)]), messages: [message("older"), message("newer")])
      #expect(pauses.map(\.toolName) == ["newer", "explicit"])
    }
  }
#endif
