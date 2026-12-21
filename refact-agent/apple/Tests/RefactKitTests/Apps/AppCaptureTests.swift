import Foundation
import Testing

@testable import RefactKit

private let channel = "0123456789abcdef0123456789abcdef"
private let png1x1 = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg=="

private func okCapture(_ overrides: [String: JSON] = [:]) -> JSON {
  var fields: [String: JSON] = [
    "status": .string("ok"), "method": .string("dom-raster"), "trust": .string("app-reported"),
    "format": .string("image/png"), "dataUrl": .string(png1x1), "width": .number(1), "height": .number(1),
    "viewportWidth": .number(800), "viewportHeight": .number(600), "scale": .number(1), "bytes": .number(70),
    "partial": .bool(false), "unsupported": .array([]), "masks": .number(2), "elements": .number(40),
  ]
  fields.merge(overrides) { _, new in new }
  return .object(fields)
}

private func envelope(_ fields: [String: JSON]) -> JSON {
  var base: [String: JSON] = [
    "type": .string("refact-app"), "v": .number(1), "channel": .string(channel), "generation": .number(1),
  ]
  base.merge(fields) { _, new in new }
  return .object(base)
}

@MainActor
private final class Harness {
  var posted: [JSON] = []
  var rejected: [String] = []
  lazy var bridge: AppBridgeHost = {
    let bridge = AppBridgeHost(channel: channel, generation: 1) { [unowned self] env in
      posted.append(env)
      return true
    }
    bridge.handler = { _ in .object([:]) }
    bridge.onRejected = { [unowned self] in rejected.append($0) }
    return bridge
  }()

  func ready() async {
    bridge.attach()
    bridge.receive(
      envelope(["kind": .string("request"), "id": .string("c1"), "method": .string("ready"), "params": .object([:])]))
    for _ in 0..<200 where !bridge.isReady { await Task.yield() }
  }

  func hostRequest() async -> JSON? {
    for _ in 0..<200 {
      if let request = posted.last(where: { $0["id"].string?.hasPrefix("h") == true }) { return request }
      await Task.yield()
    }
    return nil
  }
}

@Suite struct AppCaptureContractTests {
  @Test func paramsAreClampedLikeTheWebClient() {
    let p = AppCaptureParams.normalize(
      .object([
        "maxWidth": .number(2), "maxHeight": .number(99_999.7), "maxBytes": .string("9"),
        "redactSelectors": .array(
          [.string(".secret"), .number(1), .string(String(repeating: "a", count: 257))]
            + (0..<40).map { .string("#s\($0)") }),
      ]))
    #expect(p.maxWidth == 16)
    #expect(p.maxHeight == 4096)
    #expect(p.maxBytes == 6_000_000)
    #expect(p.redactSelectors.count == 32)
    #expect(p.redactSelectors.first == ".secret")
    #expect(AppCaptureParams.normalize(.null) == AppCaptureParams())
  }

  @Test func validCaptureKeepsImageAndMetadataSeparate() throws {
    let capture = try #require(AppCaptureResult.parse(okCapture()))
    #expect(capture.status == .ok)
    #expect(capture.dataURL == png1x1)
    #expect(capture.bytes == 70)
    #expect(!capture.partial)
    let metadata = capture.metadata
    #expect(metadata.object["dataUrl"] == nil)
    #expect(metadata["method"] == .string("dom-raster"))
    #expect(metadata["trust"] == .string("app-reported"))
    #expect(metadata["masks"] == .number(2))
    #expect(metadata.object["reason"] == nil)
  }

  @Test func forgedOrOversizedCapturesAreRejected() {
    #expect(AppCaptureResult.parse(okCapture(["width": .number(2)])) == nil)
    #expect(AppCaptureResult.parse(okCapture(["format": .string("image/jpeg")])) == nil)
    #expect(AppCaptureResult.parse(okCapture(["dataUrl": .string("data:image/svg+xml;base64,PHN2Zz4=")])) == nil)
    #expect(AppCaptureResult.parse(okCapture(["dataUrl": .string(png1x1 + "A")])) == nil)
    #expect(AppCaptureResult.parse(okCapture(["dataUrl": .null])) == nil)
    #expect(AppCaptureResult.parse(okCapture(["scale": .number(1.5)])) == nil)
    #expect(AppCaptureResult.parse(okCapture(["status": .string("done")])) == nil)
    #expect(AppCaptureResult.parse(okCapture(["masks": .number(-1)])) == nil)
    #expect(AppCaptureResult.parse(okCapture(), params: AppCaptureParams(maxBytes: 64)) == nil)
    #expect(AppCaptureResult.parse(.array([])) == nil)
  }

  @Test func unsupportedCaptureCarriesNoImage() throws {
    let raw = okCapture([
      "status": .string("unsupported"), "reason": .string(String(repeating: "r", count: 600)),
      "unsupported": .array((0..<70).map { .string(String(repeating: "x", count: 70) + "\($0)") } + [.number(1)]),
    ])
    let capture = try #require(AppCaptureResult.parse(raw))
    #expect(capture.dataURL == nil)
    #expect(capture.format == nil)
    #expect(capture.bytes == 0)
    #expect(capture.partial)
    #expect(capture.unsupported.count == 64)
    #expect(capture.unsupported.allSatisfy { $0.utf16.count == 64 })
    #expect(capture.reason?.utf16.count == 500)
    let reply = AppCapturePolicy.response(request: "r", credentials: ["view_id": .string("v")], capture: capture)
    #expect(reply["data_url"] == .null)
    #expect(reply["metadata"]?["status"] == .string("unsupported"))
  }

  @Test func captureResponseMatchesWebUpload() throws {
    let capture = try #require(AppCaptureResult.parse(okCapture(["unsupported": .array([.string("media")])])))
    let reply = AppCapturePolicy.response(
      request: "r1", credentials: ["view_id": .string("v"), "view_token": .string("t")], capture: capture)
    #expect(reply["action"] == .string("capture_response"))
    #expect(reply["request_id"] == .string("r1"))
    #expect(reply["view_token"] == .string("t"))
    #expect(reply["data_url"] == .string(png1x1))
    #expect(reply["metadata"]?["partial"] == .bool(true))
    #expect(reply["metadata"]?["unsupported"] == .array([.string("media")]))
    #expect(reply["error"] == nil)
    let failed = AppCapturePolicy.failure(request: "r2", credentials: [:], message: String(repeating: "e", count: 300))
    #expect(failed["data_url"] == .null)
    #expect(failed["error"]?.string?.utf16.count == 200)
    #expect(failed["metadata"] == nil)
  }

  @Test func base64AndPNGHeaderAreVerified() {
    #expect(AppCaptureResult.base64Bytes("data:image/png;base64,AAAA") == 3)
    #expect(AppCaptureResult.base64Bytes("data:image/png;base64,AA==") == 1)
    #expect(AppCaptureResult.base64Bytes("data:image/png,AAAA") == nil)
    #expect(AppCaptureResult.base64Bytes("data:image/png;base64,A=AA") == nil)
    #expect(AppCaptureResult.base64Bytes("data:image/png;base64,AAA") == nil)
    let size = AppCaptureResult.pngSize(png1x1)
    #expect(size?.width == 1 && size?.height == 1)
    #expect(AppCaptureResult.pngSize("data:image/png;base64,AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA") == nil)
  }
}

@Suite struct AppCaptureRuntimeTests {
  private static let runtimeURL = URL(fileURLWithPath: #filePath)
    .deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
    .deletingLastPathComponent().appendingPathComponent("Resources/appCapture.js")

  @Test func onlyPlainRuntimeDeclarationsAreAccepted() {
    let body = "async function appCaptureRuntime(rawParams, env) { return {}; }"
    #expect(AppCaptureRuntimeSource.validate("\n" + body + ";\n") == body)
    #expect(AppCaptureRuntimeSource.validate("export " + body) == nil)
    #expect(AppCaptureRuntimeSource.validate(body + "\n//# sourceMappingURL=x.map") == nil)
    #expect(AppCaptureRuntimeSource.validate("async function appCaptureRuntime(p, e) { '</script>' }") == nil)
    #expect(AppCaptureRuntimeSource.validate("async function appCaptureRuntime(p, e) { fetch('x') }") == nil)
    #expect(AppCaptureRuntimeSource.validate("function other() {}") == nil)
  }

  @Test func runtimeLoadsFromTheBundleResource() throws {
    let fm = FileManager.default
    let empty = fm.temporaryDirectory.appendingPathComponent("appcapture-empty-\(UUID().uuidString)")
    let full = fm.temporaryDirectory.appendingPathComponent("appcapture-full-\(UUID().uuidString)")
    try fm.createDirectory(at: empty, withIntermediateDirectories: true)
    try fm.createDirectory(at: full, withIntermediateDirectories: true)
    defer {
      try? fm.removeItem(at: empty)
      try? fm.removeItem(at: full)
    }
    try "async function appCaptureRuntime(rawParams, env) { return null; }\n"
      .write(to: full.appendingPathComponent("appCapture.js"), atomically: true, encoding: .utf8)
    #expect(AppCaptureRuntimeSource.load(bundle: try #require(Bundle(path: empty.path))) == nil)
    let source = AppCaptureRuntimeSource.load(bundle: try #require(Bundle(path: full.path)))
    #expect(source?.hasPrefix(AppCaptureRuntimeSource.signature) == true)
  }

  @Test func sdkInjectsCaptureRuntimeOrFailsClosed() throws {
    let body = "async function appCaptureRuntime(rawParams, env) { return env.contextTypes; }"
    let script = try AppDocumentBuilder.sdkScript(
      channel: channel, generation: 1, appearance: "light", initialState: .null, capture: body)
    #expect(script.hasSuffix(",\(body));"))
    #expect(script.contains("capture(d.params, { contextTypes: contextTypes })"))
    #expect(script.contains("Object.defineProperty(proto, \"getContext\""))
    let closed = try AppDocumentBuilder.sdkScript(
      channel: channel, generation: 1, appearance: "light", initialState: .null, capture: nil)
    #expect(closed.hasSuffix(",null);"))
    #expect(closed.contains("typeof capture === \"function\""))
    let forged = try AppDocumentBuilder.sdkScript(
      channel: channel, generation: 1, appearance: "light", initialState: .null, capture: "alert(1)")
    #expect(forged.hasSuffix(",null);"))
  }

  @Test(.enabled(if: FileManager.default.fileExists(atPath: runtimeURL.path)))
  func bundledWebRuntimeKeepsTheRedactionContract() throws {
    let text = try String(contentsOf: Self.runtimeURL, encoding: .utf8)
    let source = try #require(AppCaptureRuntimeSource.validate(text))
    for marker in [
      "[data-refact-redact],[data-sensitive]", "current-password", "entire document is marked sensitive",
      "embedded-frame", "png-raster-blocked", "contextTypes",
    ] {
      #expect(source.contains(marker), "missing \(marker)")
    }
    let script = try AppDocumentBuilder.sdkScript(
      channel: channel, generation: 1, appearance: "light", initialState: .null, capture: text)
    #expect(script.contains(AppCaptureRuntimeSource.signature))
  }
}

@MainActor
@Suite struct AppHostRequestTests {
  @Test func captureRequestResolvesWithTheAppResult() async throws {
    let h = Harness()
    await h.ready()
    async let result = h.bridge.request("capture", .object([:]), timeout: .seconds(5))
    let request = try #require(await h.hostRequest())
    #expect(request["kind"] == .string("request"))
    #expect(request["method"] == .string("capture"))
    let id = try #require(request["id"].string)
    h.bridge.receive(envelope(["kind": .string("response"), "id": .string(id), "ok": .bool(true), "result": okCapture()]))
    let value = try await result
    #expect(AppCaptureResult.parse(value)?.status == .ok)
    #expect(h.bridge.pendingHostRequests == 0)
  }

  @Test func errorResponsesAndUnknownIDsFailClosed() async throws {
    let h = Harness()
    await h.ready()
    async let result = h.bridge.request("capture", .object([:]), timeout: .seconds(5))
    let id = try #require(await h.hostRequest()?["id"].string)
    h.bridge.receive(envelope(["kind": .string("response"), "id": .string("h999"), "ok": .bool(true), "result": .null]))
    #expect(h.rejected == ["unknown_response"])
    h.bridge.receive(
      envelope([
        "kind": .string("response"), "id": .string(id), "ok": .bool(false),
        "error": .object(["code": .string("capture_failed"), "message": .string("blocked")]),
      ]))
    do {
      _ = try await result
      Issue.record("error response must reject the request")
    } catch {
      #expect(error as? AppBridgeError == AppBridgeError(code: "capture_failed", message: "blocked"))
    }
  }

  @Test func requestsNeedReadinessAndEndOnDetachOrTimeout() async throws {
    let h = Harness()
    h.bridge.attach()
    await #expect(throws: AppBridgeError.self) {
      try await h.bridge.request("capture", .object([:]), timeout: .seconds(1))
    }
    await h.ready()
    await #expect(throws: AppBridgeError(code: "timeout", message: "app did not respond in time")) {
      try await h.bridge.request("capture", .object([:]), timeout: .milliseconds(20))
    }
    async let pending = h.bridge.request("capture", .object([:]), timeout: .seconds(5))
    _ = await h.hostRequest()
    while h.bridge.pendingHostRequests == 0 { await Task.yield() }
    h.bridge.detach()
    do {
      _ = try await pending
      Issue.record("detach must end pending requests")
    } catch {
      #expect(error as? AppBridgeError == AppBridgeError(code: "detached", message: "app view closed"))
    }
  }
}
