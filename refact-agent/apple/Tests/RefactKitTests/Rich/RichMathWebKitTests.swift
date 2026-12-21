#if os(macOS) && canImport(WebKit)
  import Foundation
  import Testing
  import WebKit

  @testable import RefactKit

  /// Real KaTeX from the GUI's locked dependency, real WebKit, no network.
  @Suite(.serialized) @MainActor struct RichMathWebKitTests {
    nonisolated static let dist = URL(fileURLWithPath: #filePath)
      .deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
      .deletingLastPathComponent().deletingLastPathComponent()
      .appendingPathComponent("gui/node_modules/katex/dist")
    nonisolated static var available: Bool {
      FileManager.default.fileExists(atPath: dist.appendingPathComponent("katex.min.js").path)
    }

    @Test(.enabled(if: available)) func typesetsDisplayAndInlineMath() async throws {
      let renderer = RichMathRenderer(scriptURL: Self.dist.appendingPathComponent("katex.min.js"))
      let block = try await renderer.render("\\int_0^1 \\frac{x}{\\sqrt{1+x^2}}\\,dx", display: true)
      #expect(block.contains("katex-display"))
      #expect(block.contains("<math"))
      #expect(block.contains("mfrac"))
      #expect(RichMath.isSafeOutput(block))
      let inline = try await renderer.render("\\begin{pmatrix}1&0\\\\0&1\\end{pmatrix}", display: false)
      #expect(!inline.contains("katex-display"))
      #expect(inline.contains("mtable"))
      let provider = RichMathStyleProvider(
        styleURL: Self.dist.appendingPathComponent("katex.min.css"),
        fontURL: { Self.dist.appendingPathComponent("fonts").appendingPathComponent($0) })
      let page = try provider.document(block, fontSize: 13)
      #expect(page.contains("data:font/woff2;base64,"))
      #expect(!page.contains("fonts/KaTeX"))
    }

    @Test(.enabled(if: available)) func untrustedCommandsAndErrorsStayInert() async throws {
      let renderer = RichMathRenderer(scriptURL: Self.dist.appendingPathComponent("katex.min.js"))
      let href = try await renderer.render("\\href{https://example.com}{x} \\url{https://e.com}", display: false)
      #expect(!href.contains("href="))
      #expect(RichMath.isSafeOutput(href))
      await #expect(throws: RichMathFailure.self) {
        _ = try await renderer.render("\\frac{", display: true)
      }
      await #expect(throws: RichMathFailure.self) {
        _ = try await renderer.render("\\def\\a{\\a\\a}\\a", display: true)
      }
      await #expect(throws: RichMathFailure.tooLarge) {
        _ = try await renderer.render(String(repeating: "x", count: RichMath.maxSourceLength + 1), display: true)
      }
    }

    @Test func missingBundleFallsBack() async {
      let renderer = RichMathRenderer(scriptURL: nil)
      await #expect(throws: RichMathFailure.notBundled) {
        _ = try await renderer.render("x", display: true)
      }
      #expect(throws: RichMathFailure.notBundled) {
        _ = try RichMathStyleProvider(styleURL: nil).document("", fontSize: 13)
      }
    }
  }
#endif
