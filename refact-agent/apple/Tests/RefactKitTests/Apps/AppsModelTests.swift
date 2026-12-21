import Foundation
import Testing

@testable import RefactKit

private func json(_ text: String) -> JSON {
  guard let value = JSON.appsParse(text) else { fatalError("invalid fixture JSON: \(text)") }
  return value
}

private let appID = "22222222-2222-4222-8222-222222222222"

private func manifest(_ extra: String = "") -> String {
  #"{"schema_version":1,"app_id":"\#(appID)","name":"Weather","description":"Local forecast","entrypoint":"ui/index.html","sources":[],"actions":[],"permissions":[]\#(extra)}"#
}

@Suite struct AppsModelTests {
  @Test func catalogParsesPublishedAndDraftApps() throws {
    let catalog = try #require(
      AppCatalog.parse(
        json(
          #"{"apps":[{"slug":"weather","manifest":\#(manifest(#","icon":"lucide:globe""#)),"revision":"r2","active_revision":"r1"},{"slug":"draft","manifest":\#(manifest()),"revision":"r1","active_revision":null}],"diagnostics":[]}"#
        )))
    #expect(catalog.apps.count == 2)
    #expect(catalog.apps[0].isPublished)
    #expect(catalog.apps[0].activeRevision == "r1")
    #expect(catalog.apps[0].manifest.icon == "lucide:globe")
    #expect(!catalog.apps[1].isPublished)
    #expect(catalog.apps[0].id == appID)
  }

  @Test func catalogRejectsMalformedEntriesWholesale() {
    // Missing active_revision key, wrong schema version, non-array diagnostics, bad icon type.
    #expect(AppCatalog.parse(json(#"{"apps":[{"slug":"a","manifest":\#(manifest()),"revision":"r"}],"diagnostics":[]}"#)) == nil)
    #expect(AppCatalog.parse(json(#"{"apps":[],"diagnostics":{}}"#)) == nil)
    let wrongSchema = manifest().replacingOccurrences(of: "\"schema_version\":1", with: "\"schema_version\":2")
    #expect(AppCatalog.parse(json(#"{"apps":[{"slug":"a","manifest":\#(wrongSchema),"revision":"r","active_revision":null}],"diagnostics":[]}"#)) == nil)
    #expect(AppManifestSummary.parse(json(manifest(#","icon":7"#))) == nil)
    #expect(AppManifestSummary.parse(json(manifest().replacingOccurrences(of: "\"actions\":[]", with: "\"actions\":{}"))) == nil)
  }

  @Test func catalogDropsInvalidArtworkButKeepsApp() throws {
    let catalog = try #require(
      AppCatalog.parse(
        json(
          #"{"apps":[{"slug":"a","manifest":\#(manifest()),"revision":"r","active_revision":"r","icon_artwork":{"view_box":[0,0,24,24],"nodes":[{"tag":"script","attrs":{},"children":[]}]}}],"diagnostics":[]}"#
        )))
    #expect(catalog.apps[0].artwork == nil)
  }

  @Test func documentRequiresMatchingIdentityAndState() throws {
    let valid = json(
      #"{"app_id":"\#(appID)","revision":"r1","html":"<p>hi</p>","files":{"ui/index.html":"<p>hi</p>"},"manifest":\#(manifest()),"state":{"revision":3,"value":{"count":2}},"sources":[]}"#
    )
    let document = try #require(AppDocument.parse(valid, appID: appID, revision: "r1"))
    #expect(document.state.revision == 3)
    #expect(document.state.value["count"].int == 2)
    #expect(AppDocument.parse(valid, appID: appID, revision: "r2") == nil)
    #expect(AppDocument.parse(valid, appID: "other", revision: "r1") == nil)
    var missingValue = valid
    missingValue["state"] = json(#"{"revision":3}"#)
    #expect(AppDocument.parse(missingValue, appID: appID, revision: "r1") == nil)
    var negative = valid
    negative["state"] = json(#"{"revision":-1,"value":null}"#)
    #expect(AppDocument.parse(negative, appID: appID, revision: "r1") == nil)
    var badFiles = valid
    badFiles["files"] = json(#"{"a":1}"#)
    #expect(AppDocument.parse(badFiles, appID: appID, revision: "r1") == nil)
    #expect(
      AppDocument.parsePublished(json(#"{"app_id":"\#(appID)","revision":"r1","html":"x"}"#), appID: appID, revision: "r1")
        == "x")
    #expect(
      AppDocument.parsePublished(json(#"{"app_id":"\#(appID)","revision":"r0","html":"x"}"#), appID: appID, revision: "r1")
        == nil)
  }

  @Test func viewProjectionAndIdentity() throws {
    let identity = try #require(
      AppViewIdentity.parse(json(#"{"view_id":"v","view_token":"t","generation":"g","revision":"r"}"#)))
    #expect(identity.viewToken == "t")
    #expect(AppViewIdentity.parse(json(#"{"view_id":"v","generation":"g","revision":"r"}"#)) == nil)
    let projection = try #require(
      AppViewsProjection.parse(
        json(
          #"{"views":[{"view_id":"v","app_id":"a","generation":"g","revision":"r"},{"view_id":1}],"events":[{"generation":"g","seq":1,"kind":"source","data":{}},{"generation":"g","seq":-1,"kind":"x"}],"sources":[{"x":1}]}"#
        )))
    #expect(projection.views.count == 1)
    #expect(projection.events.count == 1)
    #expect(projection.sources.count == 1)
    #expect(AppViewsProjection.parse(json(#"{"views":[],"events":[]}"#)) == nil)
  }

  @Test func eventCursorDeliversEachGenerationSequenceOnce() {
    var cursor = AppEventCursor()
    let a1 = AppViewEvent(generation: "a", seq: 1, kind: "k", data: .null)
    let a2 = AppViewEvent(generation: "a", seq: 2, kind: "k", data: .null)
    let b1 = AppViewEvent(generation: "b", seq: 1, kind: "k", data: .null)
    let first = cursor.take([a1, a2])
    let second = cursor.take([a1, a2, b1])
    let third = cursor.take([a2])
    #expect(first.count == 2)
    #expect(second == [b1])
    #expect(third.isEmpty)
  }

  @Test func variantMatchesEngineEncoding() {
    let view = "11111111-1111-4111-8111-111111111111"
    let binding = "33333333-3333-4333-8333-333333333333"
    #expect(
      AppsVariant.view(viewID: view, appID: appID, bindingID: nil)
        == "view-eyJ2aWV3X2lkIjoiMTExMTExMTEtMTExMS00MTExLTgxMTEtMTExMTExMTExMTExIiwiYXBwX2lkIjoiMjIyMjIyMjItMjIyMi00MjIyLTgyMjItMjIyMjIyMjIyMjIyIn0"
    )
    #expect(
      AppsVariant.view(viewID: view, appID: appID, bindingID: binding)
        == "view-eyJ2aWV3X2lkIjoiMTExMTExMTEtMTExMS00MTExLTgxMTEtMTExMTExMTExMTExIiwiYXBwX2lkIjoiMjIyMjIyMjItMjIyMi00MjIyLTgyMjItMjIyMjIyMjIyMjIyIiwiYmluZGluZ19pZCI6IjMzMzMzMzMzLTMzMzMtNDMzMy04MzMzLTMzMzMzMzMzMzMzMyJ9"
    )
    // Uppercase UUIDs would not round-trip through the engine's canonical re-encoding.
    let lettered = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee"
    #expect(AppsVariant.view(viewID: lettered, appID: appID, bindingID: nil) != nil)
    #expect(AppsVariant.view(viewID: lettered.uppercased(), appID: appID, bindingID: nil) == nil)
    #expect(AppsVariant.view(viewID: "not-a-uuid", appID: appID, bindingID: nil) == nil)
    #expect(AppsText.isCanonicalUUID(AppsText.newUUID()))
  }

  @Test func accessFollowsWhoamiRole() {
    #expect(AppsAccess.canManage(.null))
    #expect(AppsAccess.canManage(json(#"{"mode":"off","caller":{"kind":"owner","account":null}}"#)))
    #expect(AppsAccess.canManage(json(#"{"mode":"on","caller":{"kind":"owner","account":{"id":"1","username":"a","role":"admin"}}}"#)))
    #expect(!AppsAccess.canManage(json(#"{"mode":"on","caller":{"kind":"account","account":{"id":"2","username":"b","role":"user"}}}"#)))
  }

  @Test func sourceVersionsDropStaleAndForeignEnvelopes() {
    var versions = AppSourceVersions()
    let fixtures = [
      #"{"app_id":"\#(appID)","source_id":"s","channel":"weather","generation":"g1","seq":2}"#,
      #"{"app_id":"\#(appID)","source_id":"s","channel":"weather","generation":"g1","seq":2}"#,
      #"{"app_id":"\#(appID)","source_id":"s","channel":"weather","generation":"g1","seq":1}"#,
      #"{"app_id":"\#(appID)","source_id":"s","channel":"weather","generation":"g2","seq":1}"#,
      #"{"app_id":"other","source_id":"s","channel":"weather","generation":"g3","seq":1}"#,
      #"{"app_id":"\#(appID)","source_id":"s","generation":"g4","seq":1}"#,
    ]
    var accepted: [Bool] = []
    for fixture in fixtures { accepted.append(versions.accept(json(fixture), appID: appID)) }
    #expect(accepted == [true, false, false, true, false, false])
  }

  @Test func jsLengthAndPrefixUseUTF16Units() {
    #expect(AppsText.jsLength("a😀") == 3)
    #expect(AppsText.jsPrefix("a😀b", 2) == "a")
    #expect(AppsText.jsPrefix("abc", 5) == "abc")
  }

  @Test func integralNumbersEncodeAsIntegersForTheEngine() {
    // serde rejects `3.0` for u64 fields such as expected_revision.
    #expect(JSON.number(3).appsText == "3")
  }
}
