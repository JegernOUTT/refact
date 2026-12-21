import Foundation
import Testing

@testable import RefactKit

@Suite("Browser session gating")
@MainActor
struct BrowserSessionTests {
  private func api(role: String) throws -> APIClient {
    let whoami = try JSONDecoder().decode(
      JSON.self,
      from: Data(
        #"{"mode":"on","caller":{"kind":"account","account":{"id":"u1","username":"someone","role":"\#(role)"}}}"#.utf8))
    return APIClient(baseURL: try #require(URL(string: "https://example.test/p/demo/")), account: whoami)
  }

  @Test func membersNeverSubscribeToAdminOnlyBrowserTopics() throws {
    let api = try api(role: "user")
    let bus = EventBus(api: api)
    let session = BrowserSession(api: api, bus: bus)
    #expect(!session.permitted)
    session.setVisible(true)
    #expect(bus.status == "idle", "no bus connection is opened for a member")
    #expect(session.status == nil && session.statusError == nil && session.streamKey == nil)
    session.setVisible(false)
  }

  @Test func adminsMayUseTheBrowserAndStayIdleUntilShown() throws {
    let api = try api(role: "admin")
    let bus = EventBus(api: api)
    let session = BrowserSession(api: api, bus: bus)
    #expect(session.permitted)
    #expect(bus.status == "idle", "status is subscribed only when the view is shown")
    #expect(!session.streamEnabled && session.shownFrame == nil)
    #expect(session.viewerID.count == 32)
  }
}
