import Foundation
import Testing

@testable import RefactKit

/// TXT keys follow refact-app/src/daemon/mdns.rs and refact-server/src/http.rs.
@Suite("Nearby Bonjour rules")
struct NearbyRulesTests {
  @Test func txtRecordClassifiesService() {
    #expect(NearbyRules.kind(txt: ["app": "refact", "path": "/", "auth": "required"]) == .daemon(authRequired: true))
    #expect(NearbyRules.kind(txt: ["app": "refact", "path": "/", "auth": "none"]) == .daemon(authRequired: false))
    #expect(NearbyRules.kind(txt: ["app": "refact", "path": "/", "id": "abc"]) == .engine)
    #expect(NearbyRules.kind(txt: ["app": "refact"]) == .unknown)
    #expect(NearbyRules.kind(txt: nil) == .unknown)
    #expect(NearbyRules.kind(txt: ["app": "other", "auth": "none"]) == nil)
    #expect(NearbyRules.kind(txt: [:]) == nil)
  }

  @Test func labelMatchesDaemonSanitizer() {
    #expect(NearbyRules.mdnsLabel("Example-Mac.local") == "example-mac-local")
    #expect(NearbyRules.mdnsLabel("--Héllo_World--") == "h-llo-world")
    #expect(NearbyRules.mdnsLabel("") == "")
  }

  @Test func targetsBecomeSafeHostNames() {
    #expect(NearbyRules.hostName(fromTarget: "Mac-Studio.local.") == "mac-studio.local")
    #expect(NearbyRules.hostName(fromTarget: "example-mac-local.local") == "example-mac-local.local")
    for bad in [
      "", ".", "evil.local/x", "user@host.local.", "a..b", "-a.local", "a-.local", "h st.local",
      "h:80.local", String(repeating: "a", count: 64) + ".local",
    ] {
      #expect(NearbyRules.hostName(fromTarget: bad) == nil, "\(bad)")
    }
  }

  @Test func sameDeviceUsesDaemonLabelOrLocalhost() {
    #expect(NearbyRules.isSameDevice(host: "example-mac-local.local", localHostname: "Example-Mac.local"))
    #expect(NearbyRules.isSameDevice(host: "localhost", localHostname: ""))
    #expect(!NearbyRules.isSameDevice(host: "other-mac.local", localHostname: "Example-Mac.local"))
    #expect(!NearbyRules.isSameDevice(host: ".local", localHostname: "---"))
  }

  @Test func chosenServiceFillsAnAcceptedAddress() throws {
    let local = NearbyRules.address(host: "example-mac-local.local", port: 8488, sameDevice: true)
    #expect(local == "http://127.0.0.1:8488/")
    #expect(try ConnectAddress.parse(local).baseURL.absoluteString == local)

    let remote = NearbyRules.address(host: "mac-studio.local", port: 8488, sameDevice: false)
    #expect(remote == "https://mac-studio.local:8488/")
    let request = try ConnectAddress.parse(remote)
    #expect(request.baseURL.scheme == "https")
    #expect(request.chatID == nil)
  }
}
