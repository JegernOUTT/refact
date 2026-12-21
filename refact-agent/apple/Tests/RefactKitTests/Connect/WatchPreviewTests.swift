import Foundation
import Testing
@testable import RefactKit

@Suite struct WatchPreviewTests {
  typealias Request = WatchPreviewRequest
  let id = UUID()

  @Test func binaryRoundTripAndSizeBounds() throws {
    let page = String(repeating: "🌻", count: Request.limit / 4)
    let open = Request(session: id, action: .open, html: page)
    let decoded = try #require(Request.decode(open.encoded()))
    #expect(decoded.session == id && decoded.action == .open && decoded.html == page)
    #expect(!Request(session: id, action: .open, html: page + "x").valid)
    #expect(Request.decode(Data(repeating: 42, count: 60000)) == nil)
    #expect(Request.decode(Data([0, 1])) == nil)
    let mixed = String(repeating: "a", count: Request.limit - 3) + "中"
    let body = try Request(session: id, action: .open, html: mixed).encoded()
    #expect(Request.decode(body)?.html == mixed)
  }

  @Test func rejectsContentOnUpdatesAndMalformedTaps() throws {
    for action in [Request.Action.up, .down, .frame, .close, .tap] {
      let bad = Request(session: id, action: action, sequence: 1, html: "unexpected", x: 0, y: 0)
      #expect(Request.decode(try PropertyListEncoder().encode(bad)) == nil)
    }
    for bad in [Double.nan, -Double.infinity, -0.01, 1, 1.1] {
      #expect(!Request(session: id, action: .tap, sequence: 1, x: bad, y: 0.5).valid)
    }
    #expect(!Request(session: id, action: .tap, sequence: 1, x: 0.5).valid)
    #expect(!Request(session: id, action: .open).valid)
  }

  @Test func noReplayOrCrossPageTaps() throws {
    var order = PreviewSequence()
    func accept(_ request: Request) -> Bool { order.accept(request) }
    let first = Request(session: id, action: .open, html: "A")
    let tap = Request(session: id, action: .tap, sequence: 1, x: 0, y: 0.9999)
    #expect(!accept(tap))
    #expect(accept(first))
    #expect(!accept(first))
    #expect(accept(try #require(Request.decode(tap.encoded()))))
    #expect(!accept(tap))
    #expect(accept(Request(session: UUID(), action: .open, html: "B")))
    #expect(!accept(Request(session: id, action: .down, sequence: 2)))
    #expect(!accept(first))
    let retired = UUID()
    _ = accept(Request(session: retired, action: .close, sequence: 1))
    #expect(!accept(Request(session: retired, action: .open, html: "Ended")))
  }

  @Test func onlyAssistantHTMLFromTheCurrentChat() {
    #expect(WatchHTMLDocument("<head><title>Title</title><body><h1>Visible</h1>").summary == "Visible")
    let link = RichArtifactLink(chatID: "current", relPath: "view.html")
    let reader = RichWatchPresentation(inert: false)
    #expect(reader.canPreview(link, chatID: "current"))
    #expect(!reader.canPreview(link, chatID: "other"))
    #expect(!reader.canPreview(.init(chatID: "current", relPath: "view.html.txt"), chatID: "current"))
    #expect(!RichWatchPresentation(inert: true).canPreview(link, chatID: "current"))
    #expect(RichWatchPresentation(inert: true).fence(language: "html", closed: true) == .code)
    #expect(reader.fence(language: "html", closed: false) == .code)
  }
}
